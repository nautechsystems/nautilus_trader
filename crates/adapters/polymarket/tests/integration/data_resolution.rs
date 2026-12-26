// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Integration tests for Polymarket data-client Gamma closure handling, instrument requests,
//! bootstrap reloads, and resolution-subscription reset isolation against mock endpoints.

use std::{collections::HashMap, sync::Arc, time::Duration};

use nautilus_common::{
    clients::DataClient,
    messages::{
        DataEvent, DataResponse,
        data::{RequestBookSnapshot, RequestInstrument, RequestInstruments},
    },
    providers::InstrumentProvider,
};
use nautilus_core::{UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{data::Data as NautilusData, instruments::Instrument, types::Price};
use nautilus_polymarket::{
    config::{PolymarketDataClientConfig, PolymarketInstrumentProviderConfig},
    filters::{PredicateFilter, TagFilter},
};
use nautilus_testkit::events::collect_data_events_until_response;
use parking_lot::{Condvar, Mutex};
use rstest::rstest;
use serde_json::{Value, json};

use crate::harness::data::{
    ScriptedAutoLoadReply, ScriptedAutoLoadServerState, TEST_CONDITION_ID, TEST_TOKEN_ID_YES,
    collect_events_until, create_test_client, fixture_no_instrument_id, fixture_yes_instrument_id,
    gamma_market_expired_fixture_value, gamma_market_recheck_fixture_value,
    make_ask_only_book_ws_value, start_scripted_auto_load_test_server, subscribe_quotes,
    subscribe_test_resolution,
};

#[rstest]
#[tokio::test]
async fn instrument_requests_past_end_honor_gamma_closure(
    #[values(false, true)] multiple: bool,
    #[values(false, true)] closed: bool,
) {
    let mut market = gamma_market_expired_fixture_value();
    market["closed"] = closed.into();

    let state =
        ScriptedAutoLoadServerState::new(vec![ScriptedAutoLoadReply::ok(json!([market]))], vec![]);

    let addr = start_scripted_auto_load_test_server(state).await;
    let (mut client, mut data_rx) = create_test_client(addr, PolymarketDataClientConfig::default());
    let instrument_id = fixture_yes_instrument_id();
    let request_id = UUID4::new();

    if multiple {
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(client.client_id()),
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
    } else {
        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                Some(client.client_id()),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
    }

    let events =
        collect_data_events_until_response(&mut data_rx, request_id, Duration::from_secs(3)).await;

    let response = events
        .iter()
        .find_map(|event| match event {
            DataEvent::Response(response) => Some(response),
            _ => None,
        })
        .expect("instrument response");

    let response_instruments = match response {
        DataResponse::Instruments(response) => {
            assert!(multiple);
            assert_eq!(response.correlation_id, request_id);
            assert_eq!(response.data.len(), 2);
            response.data.iter().collect::<Vec<_>>()
        }
        DataResponse::Instrument(response) => {
            assert!(!multiple);
            assert_eq!(response.correlation_id, request_id);
            assert_eq!(response.instrument_id, instrument_id);
            vec![&response.data]
        }
        other => panic!("expected instrument response, was {other:?}"),
    };

    let expected = if closed {
        0
    } else if multiple {
        2
    } else {
        1
    };

    let published_events: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            DataEvent::Data(NautilusData::Instrument(instrument)) => Some(instrument),
            _ => None,
        })
        .collect();

    assert_eq!(published_events.len(), expected);

    let published: HashMap<_, _> = published_events
        .into_iter()
        .map(|instrument| (instrument.id(), instrument))
        .collect();

    assert_eq!(published.len(), expected);

    let now_ns = get_atomic_clock_realtime().get_time_ns();

    for instrument in response_instruments {
        assert_eq!(
            instrument.info().and_then(|info| info.get_bool("closed")),
            Some(closed)
        );
        assert!(instrument.expiration_ns().is_some_and(|exp| exp <= now_ns));

        let book_request_id = UUID4::new();
        let book_result = client.request_book_snapshot(RequestBookSnapshot::new(
            instrument.id(),
            None,
            Some(client.client_id()),
            book_request_id,
            UnixNanos::default(),
            None,
        ));

        if closed {
            let err = book_result
                .expect_err("closed past-end instrument must not be cached in live instruments");
            assert!(
                err.to_string().contains("not found"),
                "expected cache miss rather than expired cached entry: {err}",
            );
        } else {
            assert_eq!(
                published.get(&instrument.id()).map(|inst| inst.as_ref()),
                Some(instrument)
            );
            book_result.expect("open past-end instrument should be cached for book requests");

            let book_events = collect_data_events_until_response(
                &mut data_rx,
                book_request_id,
                Duration::from_secs(3),
            )
            .await;

            let Some(DataEvent::Response(DataResponse::Book(book_response))) = book_events.last()
            else {
                panic!("expected book response for cached open instrument");
            };

            assert_eq!(book_response.correlation_id, book_request_id);
            assert_eq!(book_response.data.instrument_id, instrument.id());
            assert_eq!(
                book_response.data.best_bid_price(),
                Some(Price::from("0.49"))
            );
        }
    }

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[case::filter_for_gamma_tick("0.001", false)]
#[case::filter_for_cached_tick("0.01", true)]
#[tokio::test]
async fn gamma_recovery_bulk_predicate_matches_returned_tick(
    #[case] tick: &str,
    #[case] yes: bool,
) {
    let replies = [0.01, 0.001]
        .into_iter()
        .map(|tick_val| {
            let mut market = gamma_market_recheck_fixture_value();
            market["orderPriceMinTickSize"] = json!(tick_val);
            ScriptedAutoLoadReply::ok(json!([market]))
        })
        .collect();

    let state = ScriptedAutoLoadServerState::new(replies, vec![]);
    let addr = start_scripted_auto_load_test_server(state).await;
    let (mut client, mut rx) = create_test_client(addr, PolymarketDataClientConfig::default());

    let first_request = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            fixture_yes_instrument_id(),
            None,
            None,
            Some(client.client_id()),
            first_request,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    let first_events =
        collect_data_events_until_response(&mut rx, first_request, Duration::from_secs(3)).await;

    let Some(DataEvent::Response(DataResponse::Instrument(first_response))) = first_events.last()
    else {
        panic!("expected instrument response");
    };

    assert_eq!(first_response.data.price_increment(), Price::from("0.01"));

    client.add_instrument_filter(Arc::new(TagFilter::from_tag_id(84)));
    let wanted = Price::from(tick);
    client.add_instrument_filter(Arc::new(PredicateFilter::new(
        "price increment",
        move |inst| inst.price_increment() == wanted,
    )));

    let request_id = UUID4::new();
    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(client.client_id()),
            None,
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    let events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(3)).await;

    let Some(DataEvent::Response(DataResponse::Instruments(response))) = events.last() else {
        panic!("expected instruments response");
    };

    assert_eq!(response.data.len(), 1);
    let returned = &response.data[0];
    assert_eq!(
        returned.id(),
        if yes {
            fixture_yes_instrument_id()
        } else {
            fixture_no_instrument_id()
        }
    );
    assert_eq!(returned.price_increment(), wanted);

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn reset_bootstrap_reloads_current_tick() {
    let mut first_market = gamma_market_recheck_fixture_value();
    first_market["endDate"] = json!("2099-01-01T00:00:00Z");
    first_market["orderPriceMinTickSize"] = json!(0.01);

    let mut second_market = first_market.clone();
    second_market["orderPriceMinTickSize"] = json!(0.001);

    let id = fixture_yes_instrument_id();

    let state = ScriptedAutoLoadServerState::new(
        vec![
            ScriptedAutoLoadReply::ok(json!([first_market])),
            ScriptedAutoLoadReply::ok(json!([second_market])),
            ScriptedAutoLoadReply::ok(json!([])),
        ],
        vec![],
    );

    let addr = start_scripted_auto_load_test_server(state.clone()).await;

    let config = PolymarketDataClientConfig {
        instrument_config: Some(PolymarketInstrumentProviderConfig {
            load_ids: Some(vec![id]),
            ..Default::default()
        }),
        drop_quotes_missing_side: false,
        ..PolymarketDataClientConfig::default()
    };

    let (mut client, mut rx) = create_test_client(addr, config);

    client.connect().await.unwrap();

    let first_events = collect_events_until(&mut rx, Duration::from_secs(3), |events| {
        events.iter().any(|e| {
            matches!(
                e,
                DataEvent::Data(NautilusData::Instrument(inst)) if inst.id() == id
            )
        })
    })
    .await;

    let first_inst = first_events
        .iter()
        .find_map(|e| match e {
            DataEvent::Data(NautilusData::Instrument(inst)) if inst.id() == id => Some(inst),
            _ => None,
        })
        .expect("first bootstrap instrument");

    assert_eq!(first_inst.price_increment(), Price::from("0.01"));

    // Probe the live cache tick size via a one-sided WS book snapshot whose missing bid
    // falls back to `instrument.price_increment()` from `client.instruments`.
    *state.ws_reply_on_subscribe.lock() = Some(make_ask_only_book_ws_value(
        TEST_CONDITION_ID,
        TEST_TOKEN_ID_YES,
    ));
    subscribe_quotes(&mut client, id);

    let first_quote_events = collect_events_until(&mut rx, Duration::from_secs(5), |events| {
        events.iter().any(|e| {
            matches!(
                e,
                DataEvent::Data(NautilusData::Quote(quote)) if quote.instrument_id == id
            )
        })
    })
    .await;

    let first_quote = first_quote_events
        .iter()
        .find_map(|e| match e {
            DataEvent::Data(NautilusData::Quote(quote)) if quote.instrument_id == id => Some(quote),
            _ => None,
        })
        .expect("expected quote from live cache after first bootstrap");

    assert_eq!(first_quote.bid_price, Price::from("0.01"));

    while rx.try_recv().is_ok() {}

    client.reset().unwrap();
    client.disconnect().await.unwrap();
    client.connect().await.unwrap();

    let second_events = collect_events_until(&mut rx, Duration::from_secs(3), |events| {
        events.iter().any(|e| {
            matches!(
                e,
                DataEvent::Data(NautilusData::Instrument(inst)) if inst.id() == id
            )
        })
    })
    .await;

    let second_inst = second_events
        .iter()
        .find_map(|e| match e {
            DataEvent::Data(NautilusData::Instrument(inst)) if inst.id() == id => Some(inst),
            _ => None,
        })
        .expect("second bootstrap instrument");

    assert_eq!(state.queries.lock().len(), 2);
    assert_eq!(second_inst.price_increment(), Price::from("0.001"));

    *state.ws_reply_on_subscribe.lock() = Some(make_ask_only_book_ws_value(
        TEST_CONDITION_ID,
        TEST_TOKEN_ID_YES,
    ));
    subscribe_quotes(&mut client, id);

    let second_quote_events = collect_events_until(&mut rx, Duration::from_secs(5), |events| {
        events.iter().any(|e| {
            matches!(
                e,
                DataEvent::Data(NautilusData::Quote(quote)) if quote.instrument_id == id
            )
        })
    })
    .await;

    let second_quote = second_quote_events
        .iter()
        .find_map(|e| match e {
            DataEvent::Data(NautilusData::Quote(quote)) if quote.instrument_id == id => Some(quote),
            _ => None,
        })
        .expect("expected quote from updated live cache after second bootstrap");

    assert_eq!(second_quote.bid_price, Price::from("0.001"));

    while rx.try_recv().is_ok() {}

    client.reset().unwrap();
    client.disconnect().await.unwrap();
    client.connect().await.unwrap();

    let book_request_err = client
        .request_book_snapshot(RequestBookSnapshot::new(
            id,
            None,
            Some(client.client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect_err("live instrument cache must not retain definitions after an empty reload");

    assert_eq!(state.queries.lock().len(), 3);
    assert_eq!(client.provider().store().count(), 0);
    assert!(book_request_err.to_string().contains("not found"));
    assert!(rx.try_recv().is_err());

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::open(false, false)]
#[case::closed(true, false)]
#[case::resolved(true, true)]
#[tokio::test]
async fn reset_isolates_auto_load_completion_after_filter(
    #[case] closed: bool,
    #[case] resolved: bool,
) {
    let mut market = gamma_market_recheck_fixture_value();
    market["closed"] = Value::Bool(closed);
    if resolved {
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
    }

    let state =
        ScriptedAutoLoadServerState::new(vec![ScriptedAutoLoadReply::ok(json!([market]))], vec![]);

    let addr = start_scripted_auto_load_test_server(state.clone()).await;

    let config = PolymarketDataClientConfig {
        auto_load_max_retries: 0,
        ..PolymarketDataClientConfig::default()
    };

    let (mut client, mut data_rx) = create_test_client(addr, config);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let filter_entered = entered.clone();
    let filter_release = release.clone();
    client.add_instrument_filter(Arc::new(PredicateFilter::new(
        "reset-during-filter",
        move |_| {
            filter_entered.notify_one();
            let (lock, condition) = &*filter_release;
            let mut released = lock.lock();
            while !*released {
                condition.wait(&mut released);
            }

            true
        },
    )));

    subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .expect("auto-load entered the filter");

    client.reset().expect("reset failed");
    let (lock, condition) = &*release;
    *lock.lock() = true;
    condition.notify_all();
    client.disconnect().await.expect("old tasks drained");

    let book_request_err = client
        .request_book_snapshot(RequestBookSnapshot::new(
            fixture_yes_instrument_id(),
            None,
            Some(client.client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect_err("stale auto-load after reset must not populate live instrument cache");

    assert!(book_request_err.to_string().contains("not found"));
    assert!(state.market_payloads.lock().await.is_empty());
    assert!(data_rx.try_recv().is_err());
}
