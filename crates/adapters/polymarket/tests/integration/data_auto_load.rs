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

//! Integration tests for Polymarket data-client open-market auto-load and inbound quote routing
//! against mock Gamma and WebSocket endpoints.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nautilus_common::{clients::DataClient, messages::DataEvent};
use nautilus_model::{data::Data as NautilusData, instruments::Instrument, types::Price};
use nautilus_polymarket::filters::PredicateFilter;
use rstest::rstest;
use serde_json::{Value, json};

use crate::harness::data::{
    AutoLoadQuery, ScriptedAutoLoadReply, ScriptedAutoLoadServerState, TEST_CONDITION_ID,
    TEST_TOKEN_ID_YES, collect_events_until, create_test_client, fast_auto_load_config,
    fixture_yes_instrument_id, gamma_market_expired_fixture_value,
    gamma_market_recheck_fixture_value, make_book_ws_value, start_scripted_auto_load_test_server,
    subscribe_quotes,
};

#[rstest]
#[tokio::test]
async fn auto_load_expired_open_instrument_is_cached_and_subscribed() {
    let filter_calls = Arc::new(AtomicUsize::new(0));

    let state = ScriptedAutoLoadServerState::new(
        vec![ScriptedAutoLoadReply::ok(json!([
            gamma_market_expired_fixture_value()
        ]))],
        vec![],
    );

    *state.ws_reply_on_subscribe.lock() =
        Some(make_book_ws_value(TEST_CONDITION_ID, TEST_TOKEN_ID_YES));

    let addr = start_scripted_auto_load_test_server(state.clone()).await;
    let (mut client, mut data_rx) = create_test_client(addr, fast_auto_load_config(3));
    client.connect().await.expect("connect failed");

    let filter_calls_clone = filter_calls.clone();
    client.add_instrument_filter(Arc::new(PredicateFilter::new("count-calls", move |_| {
        filter_calls_clone.fetch_add(1, Ordering::SeqCst);
        true
    })));

    let instrument_id = fixture_yes_instrument_id();
    subscribe_quotes(&mut client, instrument_id);

    let events = collect_events_until(&mut data_rx, Duration::from_secs(5), |events| {
        let has_instrument = events.iter().any(|event| {
            matches!(
                event,
                DataEvent::Data(NautilusData::Instrument(inst)) if inst.id() == instrument_id
            )
        });

        let has_quote = events.iter().any(|event| {
            matches!(
                event,
                DataEvent::Data(NautilusData::Quote(quote)) if quote.instrument_id == instrument_id
            )
        });

        has_instrument && has_quote
    })
    .await;

    let emitted_instrument = events
        .iter()
        .find_map(|event| match event {
            DataEvent::Data(NautilusData::Instrument(inst)) if inst.id() == instrument_id => {
                Some(inst)
            }
            _ => None,
        })
        .expect("expected instrument publication");

    let emitted_quote = events
        .iter()
        .find_map(|event| match event {
            DataEvent::Data(NautilusData::Quote(quote)) if quote.instrument_id == instrument_id => {
                Some(quote)
            }
            _ => None,
        })
        .expect("expected routed quote from inbound book snapshot");

    assert_eq!(
        *state.queries.lock(),
        vec![AutoLoadQuery {
            condition_ids: Some(TEST_CONDITION_ID.to_string()),
            closed: None,
        }],
    );
    assert_eq!(emitted_instrument.raw_symbol().as_str(), TEST_TOKEN_ID_YES);
    assert_eq!(filter_calls.load(Ordering::SeqCst), 2);
    assert_eq!(emitted_quote.bid_price, Price::from("0.49"));
    assert_eq!(emitted_quote.ask_price, Price::from("0.51"));
    assert_eq!(
        *state.market_payloads.lock().await,
        vec![json!({
            "assets_ids": [TEST_TOKEN_ID_YES],
            "type": "market",
            "initial_dump": true,
        })],
    );

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[case::past_end(true, true)]
#[case::future_end(false, true)]
#[case::not_accepting_orders(false, false)]
#[tokio::test]
async fn auto_load_open_outcome_is_independent_of_end_date_and_accepting_orders(
    #[case] past_end: bool,
    #[case] accepting_orders: bool,
) {
    let mut market = if past_end {
        gamma_market_expired_fixture_value()
    } else {
        gamma_market_recheck_fixture_value()
    };

    market["acceptingOrders"] = Value::Bool(accepting_orders);

    let state =
        ScriptedAutoLoadServerState::new(vec![ScriptedAutoLoadReply::ok(json!([market]))], vec![]);

    *state.ws_reply_on_subscribe.lock() =
        Some(make_book_ws_value(TEST_CONDITION_ID, TEST_TOKEN_ID_YES));

    let addr = start_scripted_auto_load_test_server(state.clone()).await;
    let (mut client, mut data_rx) = create_test_client(addr, fast_auto_load_config(0));
    client.connect().await.expect("connect failed");

    let instrument_id = fixture_yes_instrument_id();
    subscribe_quotes(&mut client, instrument_id);

    let events = collect_events_until(&mut data_rx, Duration::from_secs(5), |events| {
        let has_instrument = events.iter().any(|event| {
            matches!(
                event,
                DataEvent::Data(NautilusData::Instrument(inst)) if inst.id() == instrument_id
            )
        });

        let has_quote = events.iter().any(|event| {
            matches!(
                event,
                DataEvent::Data(NautilusData::Quote(quote)) if quote.instrument_id == instrument_id
            )
        });

        has_instrument && has_quote
    })
    .await;

    let emitted_quote = events
        .iter()
        .find_map(|event| match event {
            DataEvent::Data(NautilusData::Quote(quote)) if quote.instrument_id == instrument_id => {
                Some(quote)
            }
            _ => None,
        })
        .expect("expected routed quote from inbound book snapshot");

    assert_eq!(
        state.queries.lock().as_slice(),
        &[AutoLoadQuery {
            condition_ids: Some(TEST_CONDITION_ID.to_string()),
            closed: None,
        }],
    );
    assert_eq!(state.market_payloads.lock().await.len(), 1);
    assert_eq!(emitted_quote.bid_price, Price::from("0.49"));
    assert_eq!(emitted_quote.ask_price, Price::from("0.51"));

    client.disconnect().await.expect("disconnect failed");
}
