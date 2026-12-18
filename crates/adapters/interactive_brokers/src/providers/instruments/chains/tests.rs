// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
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

use std::{collections::BTreeSet, sync::Arc};

use ibapi::{
    WireTime,
    builder::ValidationError,
    contracts::{ContractDetails, Symbol},
};
use nautilus_common::cache::Cache;
use rstest::rstest;
use tokio::{io::AsyncWriteExt, net::TcpListener};

use super::*;
use crate::{
    historical::HistoricalInteractiveBrokersClient,
    providers::instruments::tests::{
        contract_details_row, proto_varint, read_proto_varint,
        serve_contract_details_without_details,
    },
    stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_double_field,
        proto_frame, proto_varint_field, read_ib_frame,
    },
};

#[rstest]
#[case::held_leg(false)]
#[case::forced_spread_with_other_contract(true)]
#[tokio::test]
async fn test_held_spread_leg_requests_its_qualified_eurex_contract(#[case] force: bool) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let leg = InstrumentId::from("C OESX 20270219 4775.EUREX");
    let contract = parse_contract_with_legs(&serde_json::json!({
        "conId": 9001, "symbol": "ESTX50", "secType": "OPT",
        "lastTradeDateOrContractMonth": "20270219", "strike": 4775.0, "right": "C",
        "multiplier": "10", "exchange": "EUREX", "currency": "EUR",
        "localSymbol": "C OESX 20270219 4775", "tradingClass": "OESX",
    }))
    .unwrap();
    let row = contract_details_row(ContractDetails {
        contract: contract.clone(),
        min_tick: 1.0,
        underlying_symbol: "ESTX50".into(),
        underlying_security_type: Some(SecurityType::Index),
        ..Default::default()
    });
    let definition = provider.parse_contract_detail(&row, leg).unwrap();
    assert_eq!(provider.add_cached_instruments([definition.clone()]), 1);
    let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
        "../../../../test_data/eurex_option_refresh_responses.json"
    ))
    .unwrap();
    crate::stubs::check_ib_request_bodies(&mut exchanges, "eurex_option_refresh");

    if force {
        exchanges[1].responses.remove(0);
        let other = InstrumentId::from("C OESX 20270219 5000.EUREX");
        let spread = create_spread_instrument_id(&[(leg, 1), (other, -1)]).unwrap();
        let error = crate::stubs::with_ib_replay(exchanges, async |client| {
            provider
                .fetch_spread_instrument(&client, spread, true, None)
                .await
                .unwrap_err()
        })
        .await;
        assert_eq!(
            format!("{error:#}"),
            format!(
                "Failed to load leg instrument: {leg}: IB answered {leg} with contract ID 9002, not its held contract ID 9001"
            ),
        );
        assert_eq!(provider.instrument_id_to_ib_contract_details(&leg), None);
        assert_eq!(provider.find(&spread), None);
    } else {
        crate::stubs::with_ib_replay(exchanges, async |client| {
            let held = provider.instrument_id_to_ib_contract(&leg).unwrap();
            provider
                .fetch_held_spread_leg(&client, leg, held, None, false)
                .await
                .unwrap();
        })
        .await;
        let details = provider.instrument_id_to_ib_contract_details(&leg).unwrap();
        assert_eq!(details.contract.contract_id, 9001);
        assert_eq!(details.min_tick, 0.5);
    }
    assert_eq!(provider.find(&leg), Some(definition));
    assert_eq!(provider.instrument_id_to_ib_contract(&leg), Some(contract));
    assert_eq!(provider.get_instrument_id_by_contract_id(9001), Some(leg));
    assert_eq!(provider.get_instrument_id_by_contract_id(9002), None);
}

#[rstest]
#[case::same_contract_id(9001)]
#[case::different_contract_id(9002)]
#[tokio::test]
async fn test_forced_spread_refresh_falls_back_after_empty_held_reply(#[case] answer: u64) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_es_contract_requests(
        listener,
        move |con_id, _| match con_id {
            9001 => None,
            0 => Some((answer, "ESU7", "20270917")),
            1002 => Some((1002, "ESZ7", "20271217")),
            other => panic!("unexpected contract ID {other}"),
        },
    ));
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let front = InstrumentId::from("ESU27.XCME");
    let back = InstrumentId::from("ESZ27.XCME");
    let spread = create_spread_instrument_id(&[(front, 1), (back, -1)]).unwrap();
    let definitions = [
        (front, 9001, "ESU7", "20270917"),
        (back, 1002, "ESZ7", "20271217"),
    ]
    .map(|(id, contract_id, local_symbol, expiry)| {
        let row = contract_details_row(ContractDetails {
            contract: Contract {
                contract_id,
                symbol: "ES".into(),
                security_type: Some(SecurityType::Future),
                last_trade_date_or_contract_month: Some(expiry.parse().unwrap()),
                exchange: "CME".into(),
                currency: "USD".into(),
                local_symbol: local_symbol.to_string(),
                ..Default::default()
            },
            min_tick: 0.5,
            underlying_symbol: "ES".to_string(),
            ..Default::default()
        });
        provider.parse_contract_detail(&row, id).unwrap()
    });
    assert_eq!(provider.add_cached_instruments(definitions), 2);
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let result = provider
        .fetch_spread_instrument(&client, spread, true, None)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    if answer == 9001 {
        assert!(result.unwrap());
        assert_eq!(requests, [(9001, false), (0, false), (1002, false)]);
        let details = provider
            .instrument_id_to_ib_contract_details(&front)
            .unwrap();
        assert_eq!(details.contract.contract_id, 9001);
        assert_eq!(details.min_tick, 0.25);
        let contract = provider.resolve_contract_for_instrument(spread).unwrap();
        assert_eq!(
            contract
                .combo_legs
                .iter()
                .map(|leg| leg.contract_id)
                .collect::<Vec<_>>(),
            [9001, 1002],
        );
    } else {
        let error = result.unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!(
                "Failed to load leg instrument: {front}: IB answered {front} with contract ID 9002, not its held contract ID 9001"
            ),
        );
        assert_eq!(requests, [(9001, false), (0, false)]);
        assert_eq!(provider.instrument_id_to_ib_contract_details(&front), None);
        assert_eq!(provider.find(&spread), None);
    }
    assert_eq!(provider.get_instrument_id_by_contract_id(9001), Some(front));
    assert_eq!(provider.get_instrument_id_by_contract_id(9002), None);
}

#[rstest]
#[tokio::test]
async fn test_regression_historical_bag_qualifies_with_one_seeded_leg() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_es_calendars(listener));
    let provider = Arc::new(
        InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap(),
    );
    let front_id = InstrumentId::from("ESZ25.XCME");
    let back_id = InstrumentId::from("ESH26.XCME");
    let spread_id = create_spread_instrument_id(&[(front_id, -1), (back_id, 1)]).unwrap();
    let front = Contract::futures("ES")
        .on_exchange("CME")
        .in_currency("USD")
        .any_month()
        .build();
    let mut details = ContractDetails {
        contract: front,
        min_tick: 0.25,
        price_magnifier: 1,
        underlying_symbol: "ES".to_string(),
        ..Default::default()
    };
    details.contract.contract_id = 1001;
    details.contract.local_symbol = "ESZ5".to_string();
    details.contract.last_trade_date_or_contract_month = "20251219".parse().ok();
    let instrument = provider
        .parse_contract_detail(&contract_details_row(details.clone()), front_id)
        .unwrap();
    assert_eq!(provider.add_cached_instruments([instrument]), 1);
    assert_eq!(
        provider.get_instrument_id_by_contract_id(1001),
        Some(front_id)
    );
    assert!(
        provider
            .instrument_id_to_ib_contract_details(&front_id)
            .is_none()
    );

    let bag = Contract {
        symbol: "ES".into(),
        security_type: Some(SecurityType::Spread),
        exchange: Exchange::from("CME"),
        currency: "USD".into(),
        combo_legs: [(1001, LegAction::Sell), (1002, LegAction::Buy)]
            .into_iter()
            .map(|(contract_id, action)| ibapi::contracts::ComboLeg {
                contract_id,
                ratio: 1,
                action,
                exchange: "CME".to_string(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let historical = HistoricalInteractiveBrokersClient::new(client.clone(), provider.clone());
    let instruments = historical
        .request_instruments(None, Some(vec![bag]))
        .await
        .unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(
        instruments.iter().map(Instrument::id).collect::<Vec<_>>(),
        [spread_id]
    );
    let resolved = provider.resolve_contract_for_instrument(spread_id).unwrap();
    assert_eq!(
        resolved
            .combo_legs
            .iter()
            .map(|leg| leg.contract_id)
            .collect::<Vec<_>>(),
        [1001, 1002]
    );
    assert_eq!(requests, [(1001, false), (1002, false)]);
}

#[rstest]
#[case::contract_zone(None, "2026-09-19T14:30:00Z", "2026-12-18T14:30:00Z")]
#[case::last_trade_zoned(
    Some("20261218 08:30:00 US/Eastern"),
    "2026-09-19T13:30:00Z",
    "2026-12-18T13:30:00Z"
)]
#[case::last_trade_utc(
    Some("20261218-08:30:00"),
    "2026-09-19T08:30:00Z",
    "2026-12-18T08:30:00Z"
)]
#[tokio::test]
async fn test_regression_legacy_cached_calendar_restores_leg_expiry(
    #[case] last_trade: Option<&str>,
    #[case] activation: &str,
    #[case] expiration: &str,
) {
    let config = InteractiveBrokersInstrumentProviderConfig::default();
    let provider = InteractiveBrokersInstrumentProvider::new(config.clone()).unwrap();
    let front_id = InstrumentId::from("ESZ26.XCME");
    let back_id = InstrumentId::from("ESH27.XCME");
    let spread_id = create_spread_instrument_id(&[(front_id, -1), (back_id, 1)]).unwrap();
    let leg = |contract_id, local_symbol: &str, expiry: &str| ContractDetails {
        contract: Contract {
            contract_id,
            symbol: "ES".into(),
            security_type: Some(SecurityType::Future),
            last_trade_date_or_contract_month: Some(expiry.parse().unwrap()),
            exchange: Exchange::from("CME"),
            currency: "USD".into(),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        },
        min_tick: 0.25,
        underlying_symbol: "ES".to_string(),
        time_zone_id: "US/Central".to_string(),
        last_trade_time: "08:30:00".to_string(),
        ..Default::default()
    };
    let front = ContractDetailsWithLastTrade {
        details: leg(1001, "ESZ6", "20261218"),
        last_trade: last_trade.and_then(WireTime::parse),
    };
    let back = contract_details_row(leg(1002, "ESH7", "20270319"));
    let legs = [(front, -1), (back, 1)];

    for ((details, _), id) in legs.iter().zip([front_id, back_id]) {
        provider.contract_details.insert(id, details.clone());
    }
    provider.cache_spread_instrument(spread_id, &legs).unwrap();
    {
        let mut spread = provider.instruments.get_mut(&spread_id).unwrap();
        let InstrumentAny::FuturesSpread(spread) = spread.value_mut() else {
            panic!("Expected a futures spread");
        };
        spread.activation_ns = 0.into();
        spread.expiration_ns = 0.into();
    }

    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("cache.json");
    let path = path.to_str().unwrap();
    provider.save_cache(path).await.unwrap();
    let restored = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    assert!(restored.load_cache(path).await.unwrap());
    let spread = restored.find(&spread_id).unwrap();
    let activation: Timestamp = activation.parse().unwrap();
    let expiration: Timestamp = expiration.parse().unwrap();

    assert_eq!(spread.activation_ns(), Some(activation.into()));
    assert_eq!(spread.expiration_ns(), Some(expiration.into()));
}

#[rstest]
#[case::startup(true)]
#[case::live(false)]
#[tokio::test]
async fn test_regression_futures_chain_carries_explicit_include_expired(#[case] startup: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_es_calendars(listener));
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let spec = serde_json::json!({
        "symbol": "ES", "secType": "FUT", "exchange": "CME", "currency": "USD",
        "includeExpired": true, "build_futures_chain": true
    });
    let contract = parse_contract_with_legs(&spec).unwrap();
    assert!(contract.include_expired);
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let ids = if startup {
        provider
            .load_contract_spec(&client, &contract, Some(&spec))
            .await
            .unwrap()
    } else {
        let load = provider
            .load_contract_spec_with_failures(
                &client,
                &contract,
                Some(&spec),
                false,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(load.failures.is_empty(), "{:?}", load.failures);
        load.instrument_ids
    };
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(requests, [(0, true)]);
    assert_eq!(ids, [InstrumentId::from("ESZ25.XCME")]);
}

async fn serve_es_calendars(listener: TcpListener) -> Vec<(u64, bool)> {
    serve_es_contract_requests(listener, |con_id, include_expired| {
        Some(if con_id == 1002 {
            (1002, "ESH6", "20260320")
        } else if con_id == 1001 || include_expired {
            (1001, "ESZ5", "20251219")
        } else {
            (1003, "ESZ7", "20271217")
        })
    })
    .await
}

async fn serve_es_contract_requests(
    listener: TcpListener,
    reply: impl Fn(u64, bool) -> Option<(u64, &'static str, &'static str)>,
) -> Vec<(u64, bool)> {
    let mut socket = accept_fake_tws(&listener).await;
    let mut requests = Vec::new();

    while let Some(frame) = read_ib_frame(&mut socket).await {
        if frame_message_id(&frame) != 209 {
            continue;
        }
        let mut pos = 5;
        let request_id = read_proto_varint(&frame, &mut pos);
        assert_eq!(frame[pos], 0x12);
        pos += 1;
        let len = read_proto_varint(&frame, &mut pos) as usize;
        let contract = &frame[pos..pos + len];
        let con_id = if contract.first() == Some(&0x08) {
            let mut con_id_pos = 1;
            read_proto_varint(contract, &mut con_id_pos)
        } else {
            0
        };
        // Contract's protobuf include_expired field, tag 18, wire type 0
        let include_expired = contract.windows(3).any(|bytes| bytes == [0x90, 0x01, 1]);
        requests.push((con_id, include_expired));

        let mut body = Vec::new();
        proto_varint_field(&mut body, 1, request_id);
        let Some((con_id, local, expiry)) = reply(con_id, include_expired) else {
            socket.write_all(&proto_frame(252, &body)).await.unwrap();
            continue;
        };
        let mut contract = Vec::new();
        proto_varint_field(&mut contract, 1, con_id);
        proto_string(2, "ES", &mut contract);
        proto_string(3, "FUT", &mut contract);
        proto_string(4, expiry, &mut contract);
        proto_double_field(&mut contract, 7, 50.0);
        proto_string(8, "CME", &mut contract);
        proto_string(10, "USD", &mut contract);
        proto_string(11, local, &mut contract);
        proto_string(12, "ES", &mut contract);
        let mut details = Vec::new();
        proto_string(2, "0.25", &mut details);
        proto_varint_field(&mut details, 5, 1);
        proto_string(19, "ES", &mut details);
        let mut row = body.clone();
        proto_bytes_field(&mut row, 2, &contract);
        proto_bytes_field(&mut row, 3, &details);
        socket.write_all(&proto_frame(210, &row)).await.unwrap();
        socket.write_all(&proto_frame(252, &body)).await.unwrap();
    }
    requests
}

#[rstest]
#[tokio::test]
async fn test_regression_startup_futures_chain_returns_current_rows() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_es_calendars(listener));
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let spec = serde_json::json!({"build_futures_chain": true});
    let mut contract = Contract::futures("ES")
        .on_exchange("CME")
        .in_currency("USD")
        .any_month()
        .build();

    contract.include_expired = true;
    let expired = provider
        .load_contract_spec(&client, &contract, Some(&spec))
        .await
        .unwrap();
    contract.include_expired = false;
    let active = provider
        .load_contract_spec(&client, &contract, Some(&spec))
        .await
        .unwrap();
    let cached = provider
        .load_contract_spec(&client, &contract, Some(&spec))
        .await
        .unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(expired, [InstrumentId::from("ESZ25.XCME")]);
    assert_eq!(active, [InstrumentId::from("ESZ27.XCME")]);
    assert_eq!(cached, active);
    assert_eq!(requests, [(0, true), (0, false), (0, false)]);
}

fn create_test_option_leg_details(
    contract_id: i32,
    strike: f64,
) -> ibapi::contracts::ContractDetails {
    ibapi::contracts::ContractDetails {
        contract: Contract {
            contract_id,
            symbol: ibapi::contracts::Symbol::from("AAPL"),
            security_type: Some(SecurityType::Option),
            last_trade_date_or_contract_month: Some("20261218".parse().unwrap()),
            strike: Some(strike),
            multiplier: Some(100.0),
            exchange: Exchange::from("SMART"),
            currency: ibapi::contracts::Currency::from("USD"),
            local_symbol: format!("AAPL  261218C00{strike:.0}000"),
            ..Default::default()
        },
        min_tick: 0.01,
        price_magnifier: 1,
        ..Default::default()
    }
}

#[rstest]
fn test_cache_spread_instrument_builds_bag_from_legs() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let spread_id = create_spread_instrument_id(&[
        (InstrumentId::from("AAPL C300.OPRA"), 1),
        (InstrumentId::from("AAPL C310.OPRA"), -1),
    ])
    .unwrap();
    let legs = [
        (
            contract_details_row(create_test_option_leg_details(1001, 300.0)),
            1,
        ),
        (
            contract_details_row(create_test_option_leg_details(1002, 310.0)),
            -1,
        ),
    ];

    provider.cache_spread_instrument(spread_id, &legs).unwrap();

    let contract = provider.resolve_contract_for_instrument(spread_id).unwrap();
    let combo_legs: Vec<_> = contract
        .combo_legs
        .iter()
        .map(|leg| {
            (
                leg.contract_id,
                leg.ratio,
                leg.action,
                leg.exchange.as_str(),
            )
        })
        .collect();
    assert!(provider.find(&spread_id).is_some());
    assert_eq!(
        (
            contract.contract_id,
            contract.security_type,
            contract.symbol.as_str(),
            contract.currency.as_str(),
            contract.exchange.as_str(),
        ),
        (0, Some(SecurityType::Spread), "AAPL", "USD", "SMART")
    );
    assert_eq!(
        combo_legs,
        vec![
            (1001, 1, ibapi::contracts::LegAction::Buy, "SMART"),
            (1002, 1, ibapi::contracts::LegAction::Sell, "SMART"),
        ]
    );
    assert_eq!(provider.get_instrument_id_by_contract_id(0), None);
}

#[rstest]
fn test_regression_cached_zc_calendar_restores_market_data_contract() {
    let config = InteractiveBrokersInstrumentProviderConfig::default();
    let provider = InteractiveBrokersInstrumentProvider::new(config.clone()).unwrap();
    let spread_id = create_spread_instrument_id(&[
        (InstrumentId::from("ZCZ26.XCBT"), 2),
        (InstrumentId::from("ZCH27.XCBT"), -1),
    ])
    .unwrap();
    let leg = |contract_id, local_symbol, expiry: &str| ContractDetails {
        contract: Contract {
            contract_id,
            symbol: "ZC".into(),
            security_type: Some(SecurityType::Future),
            last_trade_date_or_contract_month: Some(expiry.parse().unwrap()),
            multiplier: Some(50.0),
            exchange: Exchange::from("CBOT"),
            local_symbol,
            currency: "USD".into(),
            ..Default::default()
        },
        min_tick: 0.0025,
        price_magnifier: 100,
        ..Default::default()
    };
    provider
        .cache_spread_instrument(
            spread_id,
            &[
                (
                    contract_details_row(leg(1001, "ZCZ6".to_string(), "20261214")),
                    2,
                ),
                (
                    contract_details_row(leg(1002, "ZCH7".to_string(), "20270312")),
                    -1,
                ),
            ],
        )
        .unwrap();
    let mut cache = Cache::default();
    cache
        .add_instrument(provider.find(&spread_id).unwrap())
        .unwrap();

    let restored = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    assert_eq!(restored.seed_from_cache(&cache), 1);
    assert_eq!(restored.price_magnifier(&spread_id), Some(100));
    let contract = restored.resolve_contract_for_instrument(spread_id).unwrap();
    assert_eq!(contract.security_type, Some(SecurityType::Spread));
    assert_eq!(
        contract.combo_legs,
        [
            ibapi::contracts::ComboLeg {
                contract_id: 1001,
                action: LegAction::Buy,
                ratio: 2,
                exchange: "CBOT".to_string(),
                ..Default::default()
            },
            ibapi::contracts::ComboLeg {
                contract_id: 1002,
                action: LegAction::Sell,
                ratio: 1,
                exchange: "CBOT".to_string(),
                ..Default::default()
            },
        ]
    );
}

#[rstest]
fn test_cache_spread_instrument_rejects_ratios_with_common_factor() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let spread_id = create_spread_instrument_id(&[
        (InstrumentId::from("AAPL C300.OPRA"), 2),
        (InstrumentId::from("AAPL C310.OPRA"), -2),
    ])
    .unwrap();
    let legs = [
        (
            contract_details_row(create_test_option_leg_details(1001, 300.0)),
            2,
        ),
        (
            contract_details_row(create_test_option_leg_details(1002, 310.0)),
            -2,
        ),
    ];

    let error = provider
        .cache_spread_instrument(spread_id, &legs)
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("Cannot build the BAG contract of {spread_id}")
    );
    let Some(ibapi::Error::Validation(ValidationError::InvalidCombination(reason))) =
        error.downcast_ref::<ibapi::Error>()
    else {
        panic!("Expected a typed spread validation error, was {error:#}");
    };
    assert_eq!(
        reason,
        "leg ratios share the factor 2, which TWS rejects (321 \"Invalid leg ratio\"); \
         divide them by it and multiply the order quantity"
    );
    assert!(provider.find(&spread_id).is_none());
}

// The ES calendar's front leg returns no details. The query carries the leg's contract ID
// alone, and the spread is not built from the back leg
#[tokio::test]
async fn test_fetch_bag_contract_fails_on_a_leg_without_details() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_contract_details_without_details(listener, 1));
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let leg = |contract_id, action| ibapi::contracts::ComboLeg {
        contract_id,
        ratio: 1,
        action,
        exchange: String::from("CME"),
        ..Default::default()
    };
    let bag = Contract {
        symbol: ibapi::contracts::Symbol::from("ES"),
        security_type: Some(SecurityType::Spread),
        exchange: Exchange::from("CME"),
        currency: ibapi::contracts::Currency::from("USD"),
        combo_legs: vec![
            leg(495_512_563, ibapi::contracts::LegAction::Sell),
            leg(649_180_695, ibapi::contracts::LegAction::Buy),
        ],
        ..Default::default()
    };

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let error = provider
        .fetch_bag_contract(&client, &bag)
        .await
        .unwrap_err();
    client.disconnect().await;
    let contracts = server.await.unwrap();

    let mut leg_query = vec![0x08];
    proto_varint(495_512_563, &mut leg_query);
    assert_eq!(
        format!("{error:#}"),
        "No contract details returned for BAG leg conId 495512563"
    );
    assert_eq!(contracts, vec![leg_query]);
    assert!(provider.instruments.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_fetch_futures_chain_preserves_contract_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_contract_details_without_details(listener, 2));
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let previous_contract = Contract {
        contract_id: 0,
        symbol: Symbol::from("HSI"),
        security_type: Some(SecurityType::Future),
        last_trade_date_or_contract_month: None,
        strike: Some(f64::MAX),
        right: None,
        multiplier: None,
        exchange: Exchange::from("HKFE"),
        currency: ibapi::contracts::Currency::from("HKD"),
        local_symbol: String::new(),
        primary_exchange: Exchange::from(""),
        trading_class: String::from("HSI-FUT"),
        include_expired: true,
        security_id_type: None,
        security_id: String::new(),
        combo_legs_description: String::new(),
        combo_legs: Vec::new(),
        delta_neutral_contract: None,
        issuer_id: String::new(),
        description: String::new(),
        last_trade_date: None,
    };

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let loaded = provider
        .fetch_futures_chain(
            &client,
            "HSI",
            "HKFE",
            "HKD",
            Some("HSI-FUT"),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    client
        .contract_details(&previous_contract)
        .fetch()
        .await
        .unwrap();
    client.disconnect().await;
    let contracts = server.await.unwrap();

    assert_eq!(loaded, 0);
    assert_eq!(contracts.len(), 2);
    assert_eq!(contracts[0], contracts[1]);
}

#[rstest]
#[case::stock_options(Some("20261127"), "20270115", false, vec![(2026, 11), (2026, 12), (2027, 1)])]
#[case::futures_options(Some("20261201"), "20261224", true, vec![(2026, 12), (2027, 1)])]
#[case::empty_window(Some("20270201"), "20270115", false, vec![])]
fn test_option_query_months(
    #[case] lower: Option<&str>,
    #[case] upper: &str,
    #[case] futures: bool,
    #[case] expected: Vec<(u16, u8)>,
) {
    let months = option_query_months(lower, upper, futures).unwrap();

    let expected: Vec<ContractMonth> = expected
        .into_iter()
        .map(|(year, month)| ContractMonth::new(year, month).unwrap())
        .collect();
    assert_eq!(months, expected);
}

#[rstest]
#[case::stock_month(("SPY", SecurityType::Stock, 756_733, "ARCA"), Some("CBOE"),
    (Some("20261201"), Some("20261231")),
    &[("202612", OptionReply::Contract(1_234, "20261203"))], &["202612"], Ok(&[1_234][..]))]
#[case::index_range(("SPX", SecurityType::Index, 416_904, "CBOE"), Some("SMART"),
    (Some("20261201"), Some("20270108")),
    &[("202612", OptionReply::Contract(936_984_866, "20261203")),
      ("202701", OptionReply::Contract(9_876, "20270115"))],
    &["202612", "202701"], Ok(&[936_984_866][..]))]
#[case::unbounded_index(("SPX", SecurityType::Index, 416_904, "CBOE"), None,
    (None, None), &[], &[""], Ok(&[][..]))]
#[case::stock_without_upper_bound(("SPY", SecurityType::Stock, 756_733, "ARCA"), Some("SMART"),
    (Some("20261201"), None), &[], &[""], Ok(&[][..]))]
#[case::exact_stock_date(("SPY", SecurityType::Stock, 756_733, "ARCA"), Some("SMART"),
    (Some("20261211"), Some("20261211")),
    &[("20261211", OptionReply::Contract(2_345, "20261211"))], &["20261211"], Ok(&[2_345][..]))]
#[case::exact_index_date(("SPX", SecurityType::Index, 416_904, "CBOE"), Some("SMART"),
    (Some("20261217"), Some("20261217")), &[], &["20261217"], Ok(&[][..]))]
#[case::exact_date_error_falls_back_to_month(("SPY", SecurityType::Stock, 756_733, "ARCA"), Some("SMART"),
    (Some("20261211"), Some("20261211")),
    &[("20261211", OptionReply::Error(200)), ("202612", OptionReply::Contract(2_345, "20261211"))],
    &["20261211", "202612"], Ok(&[2_345][..]))]
#[case::exact_date_connection_loss_propagates(("SPY", SecurityType::Stock, 756_733, "ARCA"), Some("SMART"),
    (Some("20261211"), Some("20261211")),
    &[("20261211", OptionReply::Disconnect)], &["20261211"], Err("Failed to fetch option contract details"))]
#[case::futures_month(("ES", SecurityType::Future, 495_512_563, "CME"), None,
    (Some("20261201"), Some("20261224")), &[], &["202612", "202701"], Ok(&[][..]))]
#[case::failed_month_keeps_other_months(("SPY", SecurityType::Stock, 756_733, "ARCA"), Some("SMART"),
    (Some("20261201"), Some("20270131")),
    &[("202612", OptionReply::Error(200)), ("202701", OptionReply::Contract(3_456, "20270108"))],
    &["202612", "202701"], Ok(&[3_456][..]))]
#[case::empty_window(("SPY", SecurityType::Stock, 756_733, "ARCA"), Some("SMART"),
    (Some("20270101"), Some("20261231")), &[], &[], Ok(&[][..]))]
#[case::empty_month_without_underlying_id(("SPY", SecurityType::Stock, 0, "ARCA"), Some("SMART"),
    (Some("20261201"), Some("20261231")), &[], &["202612"], Ok(&[][..]))]
#[tokio::test]
async fn test_fetch_option_chain_requests(
    #[case] (symbol, security_type, contract_id, exchange): (&str, SecurityType, i32, &str),
    #[case] exchange_override: Option<&str>,
    #[case] (lower, upper): (Option<&str>, Option<&str>),
    #[case] replies: &[(&'static str, OptionReply)],
    #[case] expiries: &[&str],
    #[case] expected: Result<&[i32], &str>,
) {
    let underlying = Contract {
        contract_id,
        symbol: Symbol::from(symbol),
        security_type: Some(security_type.clone()),
        exchange: Exchange::from(exchange),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_option_contracts(
        listener,
        contract_id,
        replies.to_vec(),
    ));

    let (loaded, requests) = tokio::time::timeout(Duration::from_secs(5), async {
        let client = ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap();
        let loaded = provider
            .fetch_option_chain_by_range(&client, &underlying, lower, upper, exchange_override)
            .await;
        client.disconnect().await;
        (loaded, server.await.unwrap())
    })
    .await
    .unwrap();

    let mut expected_requests = Vec::new();
    let option_type = if security_type == SecurityType::Future {
        "FOP"
    } else {
        "OPT"
    };

    for expiry in expiries {
        let mut contract = Vec::new();
        proto_string(2, symbol, &mut contract);
        proto_string(3, option_type, &mut contract);
        if !expiry.is_empty() {
            proto_string(4, expiry, &mut contract);
        }
        proto_string(8, exchange_override.unwrap_or(exchange), &mut contract);
        proto_string(10, "USD", &mut contract);
        let mut body = Vec::new();
        proto_bytes_field(&mut body, 2, &contract);
        expected_requests.push(body);
    }

    let cached_ids: BTreeSet<_> = provider
        .contract_id_to_instrument_id
        .iter()
        .map(|entry| *entry.key())
        .collect();
    assert_eq!(requests, expected_requests);

    match expected {
        Ok(ids) => {
            assert_eq!(loaded.unwrap(), ids.len());
            assert_eq!(cached_ids, ids.iter().copied().collect());
        }
        Err(context) => {
            let e = loaded.unwrap_err();
            assert_eq!(e.to_string(), context);
            let e = e.downcast_ref::<ibapi::Error>().unwrap();
            assert!(e.is_connection_lost(), "{e}");
            assert!(cached_ids.is_empty());
        }
    }
}

#[derive(Clone, Copy)]
enum OptionReply {
    Contract(i32, &'static str),
    Error(i32),
    Disconnect,
}

async fn serve_option_contracts(
    listener: TcpListener,
    underlying_id: i32,
    replies: Vec<(&'static str, OptionReply)>,
) -> Vec<Vec<u8>> {
    let mut socket = accept_fake_tws(&listener).await;
    let mut requests = Vec::new();

    while let Some(frame) = read_ib_frame(&mut socket).await {
        assert_eq!(frame_message_id(&frame), 209);
        assert_eq!(frame[4], 0x08);
        let mut pos = 5;
        let request_id = read_proto_varint(&frame, &mut pos) as i32;
        let request_body = &frame[pos..];
        requests.push(request_body.to_vec());

        let reply = replies.iter().find_map(|(expiry, reply)| {
            let mut field = Vec::new();
            proto_string(4, expiry, &mut field);
            request_body
                .windows(field.len())
                .any(|window| window == field)
                .then_some(*reply)
        });
        let request_id_field = &frame[4..pos];

        match reply {
            Some(OptionReply::Contract(contract_id, expiry)) => {
                let mut body = request_id_field.to_vec();
                option_contract_row(&mut body, underlying_id, contract_id, expiry);
                let response = proto_frame(210, &body);
                socket.write_all(&response).await.unwrap();
            }
            Some(OptionReply::Error(code)) => {
                let response = error_frame(request_id, code, "No security definition");
                socket.write_all(&response).await.unwrap();
                continue;
            }
            Some(OptionReply::Disconnect) => break,
            None => {}
        }

        let end = proto_frame(252, request_id_field);
        socket.write_all(&end).await.unwrap();
    }
    requests
}

fn option_contract_row(row: &mut Vec<u8>, underlying_id: i32, contract_id: i32, expiry: &str) {
    let (symbol, exchange, class, strike, zone, security_type) = match underlying_id {
        416_904 => ("SPX", "CBOE", "SPXW", 6250.0, "US/Central", "IND"),
        _ => ("SPY", "SMART", "SPY", 625.0, "US/Eastern", "STK"),
    };
    let mut contract = Vec::new();
    proto_varint_field(&mut contract, 1, contract_id as u64);
    proto_string(2, symbol, &mut contract);
    proto_string(3, "OPT", &mut contract);
    proto_string(4, expiry, &mut contract);
    proto_double_field(&mut contract, 5, strike);
    proto_string(6, "C", &mut contract);
    proto_double_field(&mut contract, 7, 100.0);
    proto_string(8, exchange, &mut contract);
    proto_string(10, "USD", &mut contract);
    let local_symbol = format!("{class:<6}{}C{:08.0}", &expiry[2..], strike * 1000.0);
    proto_string(11, &local_symbol, &mut contract);
    proto_string(12, class, &mut contract);
    proto_bytes_field(row, 2, &contract);

    let mut details = Vec::new();
    proto_string(2, "0.01", &mut details);
    proto_varint_field(&mut details, 6, underlying_id as u64);
    proto_string(12, zone, &mut details);
    proto_string(19, symbol, &mut details);
    proto_string(20, security_type, &mut details);
    proto_string(22, expiry, &mut details);
    proto_bytes_field(row, 3, &details);
}

fn proto_string(field: u8, value: &str, body: &mut Vec<u8>) {
    proto_bytes_field(body, u64::from(field), value.as_bytes());
}

#[rstest]
#[case::warning(Some(2108), true)]
#[case::rejected_after_row(Some(0), false)]
#[case::channel_closed(None, false)]
#[tokio::test]
async fn test_option_chain_snapshot_completion(
    #[case] notice: Option<i32>,
    #[case] complete: bool,
) {
    let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
        "../../../../test_data/option_chain_responses.json"
    ))
    .unwrap();
    let responses = &mut exchanges[1].responses;
    let first = responses.remove(0);
    let end = responses.remove(0);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut socket = accept_fake_tws(&listener).await;
        let request = read_ib_frame(&mut socket).await.unwrap();
        assert_eq!(frame_message_id(&request), 278);
        let mut position = 5;
        let id = read_proto_varint(&request, &mut position) as i32;
        socket.write_all(&first).await.unwrap();

        if let Some(code) = notice {
            if code > 0 {
                socket
                    .write_all(&error_frame(id, code, "snapshot advisory"))
                    .await
                    .unwrap();
                socket.write_all(&end).await.unwrap();
            } else {
                socket
                    .write_all(&error_frame(id, 200, "chain rejected"))
                    .await
                    .unwrap();
            }
            let _ = read_ib_frame(&mut socket).await;
        } else {
            socket.shutdown().await.unwrap();
        }
    });
    let client = ibapi::Client::builder()
        .address(addr.to_string())
        .client_id(7)
        .max_reconnect_attempts(0)
        .connect()
        .await
        .unwrap();
    let mut contract = Contract::stock("AAPL").build();
    contract.contract_id = 265_598;
    let (rows, completion) =
        option_chain_snapshot(&client, &contract, "SMART", Duration::from_secs(3)).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]
            .expirations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        [
            "20261228", "20261230", "20261231", "20270104", "20270106", "20270108", "20270111",
            "20270115", "20270122", "20270129", "20270205", "20270219", "20270319", "20270416",
            "20270521", "20270617", "20270716", "20270917", "20271217", "20280121", "20280317",
            "20280616", "20281215", "20290119", "20290615",
        ]
    );
    assert_eq!(completion.is_ok(), complete, "{completion:?}");
    client.disconnect().await;
    server.await.unwrap();
}
