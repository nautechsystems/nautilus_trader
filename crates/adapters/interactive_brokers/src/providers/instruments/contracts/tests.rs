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

use nautilus_model::{
    identifiers::{Symbol, Venue},
    types::Price,
};
use rstest::rstest;

use super::*;
use crate::{
    providers::instruments::tests::{
        SMART_BAG_CONTRACT_ID, contract_details_row, create_test_instrument, proto_varint,
        read_proto_varint, serve_contract_details_without_details, sub_dollar_stock_details,
    },
    stubs::{contract_data_frame, contract_data_frames, default_provider},
};

fn opra_option_contract_details(mut contract: Contract) -> ibapi::contracts::ContractDetails {
    contract.contract_id = 12_345;
    contract.symbol = ibapi::contracts::Symbol::from("AAPL");
    contract.security_type = Some(SecurityType::Option);
    contract.exchange = Exchange::from("SMART");
    contract.currency = ibapi::contracts::Currency::from("USD");
    contract.local_symbol = "AAPL  270115P00155000".to_string();
    contract.last_trade_date_or_contract_month = "20270115".parse().ok();
    contract.strike = Some(155.0);
    contract.right = Some(ibapi::contracts::OptionRight::Put);
    contract.multiplier = Some(100.0);

    ibapi::contracts::ContractDetails {
        contract,
        min_tick: 0.01,
        underlying_symbol: "AAPL".to_string(),
        underlying_security_type: Some(SecurityType::Stock),
        valid_exchanges: vec!["SMART".to_string(), "CBOE".to_string()],
        ..Default::default()
    }
}

#[rstest]
#[case::opra_first("AAPL  270115P00155000.OPRA", "AAPL  270115P00155000.XCBO")]
#[case::listing_first("AAPL  270115P00155000.XCBO", "AAPL  270115P00155000.OPRA")]
fn test_unmarked_occ_listing_uses_the_latest_definition(
    #[case] reported_id: &str,
    #[case] alias_id: &str,
    #[values(false, true)] cache_details: bool,
) {
    let provider = default_provider();
    let reported_id = InstrumentId::from(reported_id);
    let alias_id = InstrumentId::from(alias_id);
    let details = opra_option_contract_details(Contract::default());
    let contract = details.contract.clone();

    assert_eq!(
        provider
            .process_contract_detail(
                &contract_details_row(details.clone()),
                Some(reported_id.venue),
                false
            )
            .unwrap(),
        Some(reported_id)
    );
    provider.cache_instrument(
        alias_id,
        provider
            .parse_contract_detail(&contract_details_row(details.clone()), alias_id)
            .unwrap(),
        cache_details.then_some(contract_details_row(details)),
        (!cache_details).then_some(contract.clone()),
        None,
        false,
    );

    assert_eq!(
        provider.get_instrument_id_by_contract_id(contract.contract_id),
        Some(alias_id)
    );
    assert_eq!(
        provider.resolve_contract_for_instrument(alias_id).unwrap(),
        contract
    );
}

#[rstest]
fn test_occ_listing_seed_and_concurrent_loads_keep_the_reporting_instrument() {
    let provider = default_provider();
    let owner = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let alias = InstrumentId::from("AAPL  270115P00155000.XCBO");
    let row = contract_details_row(opra_option_contract_details(Contract::default()));
    let instrument = provider.parse_contract_detail(&row, owner).unwrap();
    assert_eq!(provider.add_cached_instruments([instrument.clone()]), 1);
    let mut refreshed = row.clone();
    refreshed.details.min_tick = 0.05;
    let mut marked_alias = provider.parse_contract_detail(&row, alias).unwrap();
    mark_occ_listing_by_id(&mut marked_alias);
    let barrier = std::sync::Barrier::new(2);

    std::thread::scope(|scope| {
        let load_owner = scope.spawn(|| {
            barrier.wait();
            provider.process_contract_detail(&refreshed, Some(owner.venue), false)
        });

        let load_alias = scope.spawn(|| {
            barrier.wait();
            provider.add_cached_instruments([marked_alias])
        });
        assert_eq!(load_owner.join().unwrap().unwrap(), Some(owner));
        assert_eq!(load_alias.join().unwrap(), 1);
    });

    assert_eq!(provider.find(&owner), Some(instrument));
    assert_eq!(
        provider.get_instrument_id_by_contract_id(12_345),
        Some(owner)
    );
    assert_eq!(
        provider.instrument_id_to_ib_contract(&alias),
        Some(row.details.contract)
    );
}

#[rstest]
#[case::smart(None, &[12_345], true, "SMART", true)]
#[case::cboe(Some("CBOE"), &[12_345], true, "CBOE", true)]
#[case::ambiguous(Some("CBOE"), &[12_345, 12_346], true, "CBOE", false)]
#[case::incomplete(Some("CBOE"), &[12_345], false, "CBOE", false)]
#[tokio::test]
async fn test_occ_listing_requires_one_complete_qualification(
    #[case] exchange: Option<&str>,
    #[case] replies: &[i32],
    #[case] complete: bool,
    #[case] expected_exchange: &str,
    #[case] qualified: bool,
) {
    let instrument_id = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_occ_qualification(
        listener,
        replies.to_vec(),
        complete,
    ));
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let provider = default_provider();
    let filters = exchange.map(|exchange| HashMap::from([("exchange".into(), exchange.into())]));

    let result = provider
        .load_instrument_with_failures(
            &client,
            instrument_id,
            None,
            filters,
            Duration::from_secs(5),
        )
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(requests.len(), 1);
    let fields = proto_string_fields(&requests[0]);
    assert_eq!(fields[&3], "OPT");
    assert_eq!(fields[&8], expected_exchange);
    assert_eq!(fields[&11], instrument_id.symbol.as_str());
    assert_eq!(fields.get(&2), None);
    assert_eq!(fields.get(&4), None);
    if qualified {
        assert_eq!(result.unwrap().instrument_ids, [instrument_id]);
        assert_eq!(
            provider.get_instrument_id_by_contract_id(12_345),
            Some(instrument_id)
        );
    } else {
        let error = result.unwrap_err();
        let expected = if complete {
            format!("IB returned multiple contracts for {instrument_id}")
        } else {
            format!("Failed to fetch contract details for {instrument_id} on CBOE")
        };
        assert_eq!(error.to_string(), expected);
        assert_eq!(provider.find(&instrument_id), None);
        assert_eq!(provider.get_instrument_id_by_contract_id(12_345), None);
        assert_eq!(provider.get_instrument_id_by_contract_id(12_346), None);
    }
}

async fn serve_occ_qualification(
    listener: tokio::net::TcpListener,
    contract_ids: Vec<i32>,
    complete: bool,
) -> Vec<Vec<u8>> {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, frame_message_id, proto_bytes_field, proto_double_field, proto_frame,
        proto_varint_field, read_ib_frame,
    };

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
        let length = read_proto_varint(&frame, &mut pos) as usize;
        requests.push(frame[pos..pos + length].to_vec());

        let mut request = Vec::new();
        proto_varint_field(&mut request, 1, request_id);

        for id in &contract_ids {
            let mut contract = Vec::new();
            proto_varint_field(&mut contract, 1, *id as u64);
            for (field, value) in [
                (2, "AAPL"),
                (3, "OPT"),
                (4, "20270115"),
                (6, "P"),
                (8, "SMART"),
                (10, "USD"),
                (11, "AAPL  270115P00155000"),
                (12, "AAPL"),
            ] {
                proto_bytes_field(&mut contract, field, value.as_bytes());
            }
            proto_double_field(&mut contract, 5, 155.0);
            proto_double_field(&mut contract, 7, 100.0);
            let mut details = Vec::new();
            proto_bytes_field(&mut details, 2, b"0.01");
            proto_varint_field(&mut details, 5, 1);
            proto_bytes_field(&mut details, 19, b"AAPL");
            let row = contract_data_frame(request_id, &contract, &details);
            socket.write_all(&row).await.unwrap();
        }
        let message_id = if complete { 252 } else { 210 };
        socket
            .write_all(&proto_frame(message_id, &request))
            .await
            .unwrap();
    }
    requests
}

#[rstest]
#[tokio::test]
async fn test_spread_refuses_a_different_contract_id_for_its_held_leg() {
    let provider = default_provider();
    let leg = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let other = InstrumentId::from("AAPL  270115P00160000.OPRA");
    let spread = create_spread_instrument_id(&[(leg, 1), (other, -1)]).unwrap();
    let row = contract_details_row(opra_option_contract_details(Contract::default()));
    let instrument = provider.parse_contract_detail(&row, leg).unwrap();
    let held = row.details.contract;
    assert_eq!(provider.add_cached_instruments([instrument.clone()]), 1);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_occ_qualification(listener, vec![12_346], true));
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();

    let result = provider
        .fetch_spread_instrument(&client, spread, false, None)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(
        format!("{:#}", result.unwrap_err()),
        format!(
            "Failed to load leg instrument: {leg}: IB answered {leg} with contract ID 12346, not its held contract ID 12345"
        )
    );
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0][0], 0x08);
    assert_eq!(read_proto_varint(&requests[0], &mut 1), 12_345);
    assert_eq!(provider.find(&leg), Some(instrument));
    assert_eq!(provider.instrument_id_to_ib_contract(&leg), Some(held));
    assert_eq!(provider.instrument_id_to_ib_contract_details(&leg), None);
    assert_eq!(provider.get_instrument_id_by_contract_id(12_346), None);
    assert_eq!(provider.find(&spread), None);
}

#[rstest]
#[tokio::test]
async fn test_spread_rebuild_keeps_its_seeded_leg_definition_and_route() {
    let provider = default_provider();
    let leg = InstrumentId::from("AAPL  270115P00155000.XCBO");
    let other = InstrumentId::from("AAPL  270115P00160000.XCBO");
    let spread = create_spread_instrument_id(&[(leg, 1), (other, -1)]).unwrap();
    let mut row = contract_details_row(opra_option_contract_details(Contract::default()));
    row.details.contract.exchange = "CBOE".into();
    row.details.min_tick = 0.05;
    let instrument = provider.parse_contract_detail(&row, leg).unwrap();
    assert_eq!(provider.add_cached_instruments([instrument.clone()]), 1);
    let held = row.details.contract.clone();
    row.details.contract.contract_id = 12_346;
    row.details.contract.local_symbol = other.symbol.to_string();
    row.details.contract.strike = Some(160.0);
    row.details.contract.exchange = "SMART".into();
    assert_eq!(
        provider
            .process_contract_detail(&row, Some(other.venue), false)
            .unwrap(),
        Some(other)
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_occ_qualification(listener, vec![12_345], true));
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();

    let result = provider
        .fetch_spread_instrument(&client, spread, false, None)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert!(result.unwrap());
    assert_eq!(requests.len(), 1);
    assert_eq!(proto_string_fields(&requests[0])[&8], "CBOE");
    assert_eq!(
        provider.find(&leg).unwrap().price_increment(),
        Price::from("0.05")
    );
    assert_eq!(provider.instrument_id_to_ib_contract(&leg), Some(held));
    let bag = provider.resolve_contract_for_instrument(spread).unwrap();
    assert_eq!(
        bag.combo_legs,
        [
            ibapi::contracts::ComboLeg {
                contract_id: 12_345,
                ratio: 1,
                action: ibapi::contracts::LegAction::Buy,
                exchange: "CBOE".into(),
                ..Default::default()
            },
            ibapi::contracts::ComboLeg {
                contract_id: 12_346,
                ratio: 1,
                action: ibapi::contracts::LegAction::Sell,
                exchange: "SMART".into(),
                ..Default::default()
            }
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_spread_builds_sharing_a_deadline_stop_waiting_for_held_leg_details() {
    use crate::stubs::{IbExchange, with_ib_replay};

    let provider = default_provider();
    let leg = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let other = InstrumentId::from("AAPL  270115P00160000.OPRA");
    let spreads = [
        create_spread_instrument_id(&[(leg, 1), (other, -1)]).unwrap(),
        create_spread_instrument_id(&[(leg, -1), (other, 1)]).unwrap(),
    ];
    let row = contract_details_row(opra_option_contract_details(Contract::default()));
    let instrument = provider.parse_contract_detail(&row, leg).unwrap();
    let mut second = row;
    second.details.contract.contract_id = 12_346;
    second.details.contract.local_symbol = other.symbol.to_string();
    second.details.contract.strike = Some(160.0);
    assert_eq!(
        provider.add_cached_instruments([
            instrument,
            provider.parse_contract_detail(&second, other).unwrap()
        ]),
        2
    );
    let exchanges = [
        IbExchange {
            request: 271,
            request_body: None,
            responses: vec![
                crate::stubs::proto_frame(209, &[8, 100]),
                crate::stubs::proto_frame(215, &[10, 6, b'D', b'U', b'1', b'2', b'3', b'4']),
            ],
        },
        IbExchange {
            request: 209,
            request_body: None,
            responses: vec![],
        },
    ];
    with_ib_replay(exchanges.into(), async |client| {
        tokio::time::pause();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let first = tokio::time::timeout_at(
            deadline + Duration::from_secs(1),
            provider.fetch_spread_instrument_before(&client, spreads[0], false, None, deadline),
        )
        .await
        .expect("the adapter should stop waiting before the outer deadline");
        assert_eq!(
            first.unwrap_err().to_string(),
            format!("Timed out loading IB spread {}", spreads[0]),
        );
        let timed_out_at = tokio::time::Instant::now();
        let second = provider
            .fetch_spread_instrument_before(&client, spreads[1], false, None, deadline)
            .await
            .unwrap_err();
        assert_eq!(
            second.to_string(),
            format!("Timed out loading IB spread {}", spreads[1])
        );
        assert_eq!(tokio::time::Instant::now(), timed_out_at);
    })
    .await;
    assert_eq!(provider.find(&spreads[0]), None);
    assert_eq!(provider.find(&spreads[1]), None);
}

#[rstest]
#[tokio::test]
async fn test_cached_spread_builds_after_held_leg_deadline() {
    use crate::stubs::{IbExchange, with_ib_replay};

    let provider = default_provider();
    let slow = InstrumentId::from("AAPL  270115P00150000.OPRA");
    let first = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let second = InstrumentId::from("AAPL  270115P00160000.OPRA");
    let slow_spread = create_spread_instrument_id(&[(slow, 1), (first, -1)]).unwrap();
    let cached_spread = create_spread_instrument_id(&[(first, 1), (second, -1)]).unwrap();
    let mut details = opra_option_contract_details(Contract::default());
    for (id, contract_id, strike) in [
        (slow, 12_344, 150.0),
        (first, 12_345, 155.0),
        (second, 12_346, 160.0),
    ] {
        details.contract.contract_id = contract_id;
        details.contract.local_symbol = id.symbol.to_string();
        details.contract.strike = Some(strike);
        let row = contract_details_row(details.clone());

        if id == slow {
            let instrument = provider.parse_contract_detail(&row, id).unwrap();
            assert_eq!(provider.add_cached_instruments([instrument]), 1);
        } else {
            assert_eq!(
                provider
                    .process_contract_detail(&row, Some(id.venue), false)
                    .unwrap(),
                Some(id)
            );
        }
    }

    let mut exchanges: Vec<IbExchange> = serde_json::from_str(include_str!(
        "../../../../test_data/eurex_option_refresh_responses.json"
    ))
    .unwrap();
    exchanges[1].responses.clear();
    with_ib_replay(exchanges, async |client| {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let first_error = provider
            .fetch_spread_instrument_before(&client, slow_spread, false, None, deadline)
            .await
            .unwrap_err();
        assert_eq!(
            first_error.to_string(),
            format!("Timed out loading IB spread {slow_spread}")
        );
        assert!(tokio::time::Instant::now() >= deadline);
        assert!(
            provider
                .fetch_spread_instrument_before(&client, cached_spread, false, None, deadline)
                .await
                .unwrap()
        );
    })
    .await;

    assert_eq!(provider.find(&slow_spread), None);
    let bag = provider
        .resolve_contract_for_instrument(cached_spread)
        .unwrap();
    assert_eq!(
        bag.combo_legs
            .iter()
            .map(|leg| (leg.contract_id, leg.action.clone()))
            .collect::<Vec<_>>(),
        [
            (12_345, ibapi::contracts::LegAction::Buy),
            (12_346, ibapi::contracts::LegAction::Sell)
        ]
    );
}

#[rstest]
#[case::definition_refused(true)]
#[case::transport_error(false)]
#[tokio::test]
async fn test_regression_bag_uses_exact_cached_legs_for_error_200(#[case] refused: bool) {
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    use crate::stubs::{accept_fake_tws, error_frame, frame_message_id, read_ib_frame};

    let provider = default_provider();
    let first = opra_option_contract_details(Contract::default());
    let mut second = first.clone();
    second.contract.contract_id = 12_346;
    second.contract.local_symbol = "AAPL  270115P00160000".to_string();
    second.contract.strike = Some(160.0);
    let spread_id = create_spread_instrument_id(&[
        (
            provider
                .process_contract_detail(&contract_details_row(first.clone()), None, false)
                .unwrap()
                .unwrap(),
            1,
        ),
        (
            provider
                .process_contract_detail(&contract_details_row(second.clone()), None, false)
                .unwrap()
                .unwrap(),
            -1,
        ),
    ])
    .unwrap();
    let bag = Contract {
        security_type: Some(SecurityType::Spread),
        symbol: "AAPL".into(),
        exchange: "SMART".into(),
        currency: "USD".into(),
        combo_legs: [
            ibapi::contracts::LegAction::Buy,
            ibapi::contracts::LegAction::Sell,
        ]
        .into_iter()
        .zip([12_345, 12_346])
        .map(|(action, contract_id)| ibapi::contracts::ComboLeg {
            contract_id,
            ratio: 1,
            action,
            exchange: "SMART".to_string(),
            ..Default::default()
        })
        .collect(),
        ..Default::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut socket = accept_fake_tws(&listener).await;
        let mut queried = Vec::new();

        while let Some(frame) = read_ib_frame(&mut socket).await {
            if frame_message_id(&frame) != 209 {
                continue;
            }
            let mut position = 5;
            let id = read_proto_varint(&frame, &mut position) as i32;
            assert_eq!(frame[position], 0x12);
            position += 1;
            let _ = read_proto_varint(&frame, &mut position);
            assert_eq!(frame[position], 0x08);
            position += 1;
            queried.push(read_proto_varint(&frame, &mut position));

            if !refused {
                socket.shutdown().await.unwrap();
                break;
            }
            socket
                .write_all(&error_frame(id, 200, "No security definition"))
                .await
                .unwrap();
        }
        queried
    });
    let client = ibapi::Client::builder()
        .address(address.to_string())
        .client_id(7)
        .max_reconnect_attempts(0)
        .connect()
        .await
        .unwrap();
    let loaded = provider.fetch_bag_contract(&client, &bag).await;
    client.disconnect().await;
    let queried = server.await.unwrap();

    if refused {
        assert_eq!(loaded.unwrap(), 1);
        assert_eq!(queried, [12_345, 12_346]);
        let restored = provider.resolve_contract_for_instrument(spread_id).unwrap();
        assert_eq!(restored.combo_legs, bag.combo_legs);
        let spec = crate::common::contracts::contract_to_json_with_legs(&bag);
        assert!(provider.cached_contract_matches(spread_id, &bag, Some(&spec)));
        let mut different = bag.clone();
        different.combo_legs[0].ratio = 2;
        assert!(!provider.cached_contract_matches(spread_id, &different, Some(&spec)));
    } else {
        let error = loaded.unwrap_err();
        assert!(
            error
                .downcast_ref::<ibapi::Error>()
                .unwrap()
                .is_connection_lost(),
            "{error:#}"
        );
        assert_eq!(queried, [12_345]);
        assert_eq!(provider.find(&spread_id), None);
    }
}

fn continuous_future_contract() -> Contract {
    Contract {
        contract_id: 515_416_632,
        symbol: "ES".into(),
        security_type: Some(SecurityType::ContinuousFuture),
        exchange: Exchange::from("CME"),
        currency: "USD".into(),
        local_symbol: "ESZ6".to_string(),
        ..Default::default()
    }
}

#[rstest]
fn test_continuous_future_is_not_cached_under_the_front_month_contract_id() {
    let provider = default_provider();
    let continuous_id = InstrumentId::from("ES.XCME");
    let details = ibapi::contracts::ContractDetails {
        contract: continuous_future_contract(),
        ..Default::default()
    };

    provider.cache_instrument(
        continuous_id,
        create_test_instrument(continuous_id),
        Some(contract_details_row(details)),
        None,
        None,
        false,
    );

    assert!(provider.find(&continuous_id).is_some());
    assert_eq!(provider.get_instrument_id_by_contract_id(515_416_632), None);
}

#[rstest]
fn test_continuous_future_resolves_by_symbology_not_front_month_contract_id() {
    let provider = default_provider();
    provider
        .contract_id_to_instrument_id
        .insert(515_416_632, InstrumentId::from("ESZ6.XCME"));

    let instrument_id = provider
        .resolve_instrument_id_for_contract(
            &continuous_future_contract(),
            ContractSource::OrderEcho,
        )
        .unwrap();

    assert_eq!(instrument_id, InstrumentId::from("ES.XCME"));
}

#[rstest]
#[case::known_underlying(265_598, true)]
#[case::unknown_underlying(265_598, false)]
#[case::unset_underlying(0, true)]
fn test_option_underlying_uses_contract_id_mapping(
    #[case] contract_id: i32,
    #[case] known: bool,
    #[values(false, true)] cache: bool,
) {
    let provider = default_provider();
    let underlying_id = InstrumentId::from("AAPL.NASDAQ");

    if known {
        provider
            .contract_id_to_instrument_id
            .insert(contract_id, underlying_id);
    }

    let mut details = opra_option_contract_details(Contract::default());
    details.underlying_contract_id = contract_id;
    let option_id = provider
        .instrument_id_from_contract(&details.contract, Venue::from("OPRA"))
        .unwrap();
    let row = contract_details_row(details);

    let instrument = if cache {
        let cached_id = provider
            .process_contract_detail(&row, Some(option_id.venue), false)
            .unwrap()
            .unwrap();
        assert_eq!(cached_id, option_id);
        provider.find(&cached_id).unwrap()
    } else {
        provider.parse_contract_detail(&row, option_id).unwrap()
    };

    let InstrumentAny::OptionContract(option) = instrument else {
        panic!("expected OptionContract, was {instrument:?}");
    };

    assert_eq!(
        option.underlying_instrument_id,
        (known && contract_id != 0).then_some(underlying_id)
    );
    assert_eq!(option.settlement_type, None);
    assert_eq!(option.id, option_id);
}

#[rstest]
fn test_qualified_opra_details_preserve_canonical_instrument_identity() {
    let provider = default_provider();
    let requested_id = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let request = provider
        .resolve_contract_for_instrument(requested_id)
        .unwrap();

    assert_eq!(request.security_type, Some(SecurityType::Option));
    assert_eq!(request.exchange.as_str(), "SMART");
    assert!(request.symbol.as_str().is_empty());
    assert_eq!(request.currency.as_str(), "USD");
    assert_eq!(request.local_symbol, "AAPL  270115P00155000");
    assert!(request.last_trade_date_or_contract_month.is_none());
    assert!(request.right.is_none());
    assert_eq!(request.strike, None);

    let details = opra_option_contract_details(request);
    let loaded_id = provider
        .process_contract_detail(
            &contract_details_row(details.clone()),
            Some(requested_id.venue),
            false,
        )
        .unwrap()
        .unwrap();

    assert_eq!(loaded_id, requested_id);
    assert_eq!(provider.count(), 1);
    assert_eq!(
        provider.get_instrument_id_by_contract_id(12_345),
        Some(requested_id)
    );
    assert_eq!(
        provider
            .resolve_instrument_id_for_contract(&details.contract, ContractSource::OrderEcho)
            .unwrap(),
        requested_id
    );

    let cached = provider.find(&requested_id).unwrap();

    let InstrumentAny::OptionContract(option) = cached else {
        panic!("expected option contract");
    };

    assert_eq!(option.id, requested_id);
    assert_eq!(option.id.venue.as_str(), "OPRA");
    assert!(
        provider
            .find(&InstrumentId::from("AAPL  270115P00155000.SMART"))
            .is_none()
    );

    let cached_contract = provider
        .instrument_id_to_ib_contract(&requested_id)
        .unwrap();
    assert_eq!(cached_contract.contract_id, 12_345);
    assert_eq!(cached_contract.security_type, Some(SecurityType::Option));
    assert_eq!(cached_contract.exchange.as_str(), "SMART");

    let resolved_contract = provider
        .resolve_contract_for_instrument(requested_id)
        .unwrap();
    assert_eq!(resolved_contract, cached_contract);

    let cached_details = provider
        .instrument_id_to_ib_contract_details(&requested_id)
        .unwrap();
    assert_eq!(cached_details.contract.contract_id, 12_345);
    assert_eq!(
        cached_details.valid_exchanges,
        vec!["SMART".to_string(), "CBOE".to_string()]
    );
}

#[rstest]
#[case::bag(SecurityType::Spread, false)]
#[case::continuous_future(SecurityType::ContinuousFuture, false)]
#[case::option(SecurityType::Option, true)]
fn test_cache_instrument_keys_only_identifying_contract_ids(
    #[case] security_type: SecurityType,
    #[case] keyed: bool,
) {
    let provider = default_provider();
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("SMART"));
    let contract = Contract {
        contract_id: SMART_BAG_CONTRACT_ID,
        security_type: Some(security_type),
        ..Default::default()
    };

    provider.cache_instrument(
        instrument_id,
        create_test_instrument(instrument_id),
        None,
        Some(contract),
        None,
        false,
    );

    assert_eq!(
        provider.get_instrument_id_by_contract_id(SMART_BAG_CONTRACT_ID),
        keyed.then_some(instrument_id)
    );
}

fn proto_string_fields(bytes: &[u8]) -> HashMap<u64, String> {
    let mut fields = HashMap::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let key = read_proto_varint(bytes, &mut pos);
        match key & 7 {
            0 => {
                read_proto_varint(bytes, &mut pos);
            }
            1 => pos += 8,
            2 => {
                let length = read_proto_varint(bytes, &mut pos) as usize;
                fields.insert(
                    key >> 3,
                    String::from_utf8_lossy(&bytes[pos..pos + length]).into_owned(),
                );
                pos += length;
            }
            other => panic!("unexpected wire type {other}"),
        }
    }
    fields
}

// Answers the handshake and each contract details request (209) for AAPL as IB answers it:
// a SMART request comes back on SMART with the primary exchange NASDAQ whatever primary
// exchange it named, a direct request on the exchange asked for (ISLAND as NASDAQ). With
// `mexi_listing`, a SMART request also answers AAPL's MEXI listing in MXN, as IB answers SAP
// on SMART with both its IBIS listing in EUR and its EBS listing in CHF. Returns the
// exchange and primary exchange of each request
async fn serve_aapl_contract_details(
    listener: tokio::net::TcpListener,
    requests: usize,
    mexi_listing: bool,
    mut gate: Option<LookupReplyGate>,
) -> Vec<(String, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn read_frame(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
        let length = socket.read_u32().await.unwrap();
        let mut frame = vec![0; length as usize];
        socket.read_exact(&mut frame).await.unwrap();
        frame
    }

    fn string_field(out: &mut Vec<u8>, field: u64, value: &str) {
        proto_varint((field << 3) | 2, out);
        proto_varint(value.len() as u64, out);
        out.extend_from_slice(value.as_bytes());
    }

    fn frame(message_id: u32, body: &[u8]) -> Vec<u8> {
        let mut frame = (body.len() as u32 + 4).to_be_bytes().to_vec();
        frame.extend_from_slice(&message_id.to_be_bytes());
        frame.extend_from_slice(body);
        frame
    }

    let (mut socket, _) = listener.accept().await.unwrap();
    let mut magic = [0_u8; 4];
    socket.read_exact(&mut magic).await.unwrap();
    let _version = read_frame(&mut socket).await;
    let handshake = b"213\x0020260924 12:03:00 UTC\0";
    socket.write_u32(handshake.len() as u32).await.unwrap();
    socket.write_all(handshake).await.unwrap();
    let start_api = read_frame(&mut socket).await;
    assert_eq!(i32::from_be_bytes(start_api[..4].try_into().unwrap()), 271);
    socket
        .write_all(&[0, 0, 0, 6, 0, 0, 0, 209, 8, 100])
        .await
        .unwrap();
    socket
        .write_all(&[
            0, 0, 0, 11, 0, 0, 0, 215, 10, 5, b'D', b'U', b'1', b'2', b'3',
        ])
        .await
        .unwrap();

    let mut requested = Vec::new();

    for _ in 0..requests {
        let frame_bytes = read_frame(&mut socket).await;
        assert_eq!(
            i32::from_be_bytes(frame_bytes[..4].try_into().unwrap()),
            209
        );
        let body = &frame_bytes[4..];
        let mut pos = 1;
        let request_id = read_proto_varint(body, &mut pos);
        assert_eq!(body[pos], 0x12);
        pos += 1;
        let length = read_proto_varint(body, &mut pos) as usize;
        let fields = proto_string_fields(&body[pos..pos + length]);
        let exchange = fields.get(&8).cloned().unwrap_or_default();
        let primary = fields.get(&9).cloned().unwrap_or_default();
        requested.push((exchange.clone(), primary));

        if let Some(gate) = gate.take() {
            gate.wait().await;
        }

        let answered = if exchange == "ISLAND" {
            "NASDAQ"
        } else {
            &exchange
        };
        let mut listings = vec![(265_598, "NASDAQ", "USD")];
        if mexi_listing && exchange == "SMART" {
            listings.push((38_708_077, "MEXI", "MXN"));
        }

        for (contract_id, primary_exchange, currency) in listings {
            let mut contract = Vec::new();
            proto_varint(1 << 3, &mut contract);
            proto_varint(contract_id, &mut contract);
            string_field(&mut contract, 2, "AAPL");
            string_field(&mut contract, 3, "STK");
            string_field(&mut contract, 8, answered);
            string_field(&mut contract, 9, primary_exchange);
            string_field(&mut contract, 10, currency);
            string_field(&mut contract, 11, "AAPL");
            string_field(&mut contract, 12, "NMS");
            let mut details = Vec::new();
            string_field(&mut details, 1, "NMS");
            string_field(&mut details, 2, "0.01");
            string_field(&mut details, 4, "SMART,NASDAQ,ARCA,IEX");
            proto_varint(5 << 3, &mut details);
            proto_varint(1, &mut details);
            string_field(&mut details, 7, "APPLE INC");
            string_field(&mut details, 12, "US/Eastern");
            string_field(&mut details, 24, "1");
            string_field(&mut details, 25, "1");
            let mut data = vec![0x08];
            proto_varint(request_id, &mut data);
            proto_varint((2 << 3) | 2, &mut data);
            proto_varint(contract.len() as u64, &mut data);
            data.extend_from_slice(&contract);
            proto_varint((3 << 3) | 2, &mut data);
            proto_varint(details.len() as u64, &mut data);
            data.extend_from_slice(&details);
            socket.write_all(&frame(210, &data)).await.unwrap();
        }

        let mut end = vec![0x08];
        proto_varint(request_id, &mut end);
        socket.write_all(&frame(252, &end)).await.unwrap();
    }

    let mut rest = Vec::new();
    socket.read_to_end(&mut rest).await.unwrap();
    requested
}

// Answers contract details requests (209) for Nokia as paper TWS does: its local symbol on
// IB is NOA3, its symbol NOKIA, and its primary exchange HEX. A request names it only by the
// local symbol, and not with HEX as its primary exchange; any other request draws error 200.
// Returns the symbol, local symbol, exchange, and primary exchange of each request.
async fn serve_nokia_contract_details(
    listener: tokio::net::TcpListener,
) -> Vec<(String, String, String, String)> {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_varint_field,
        read_ib_frame,
    };

    let mut socket = accept_fake_tws(&listener).await;
    let mut requested = Vec::new();

    while let Some(frame_bytes) = read_ib_frame(&mut socket).await {
        if frame_message_id(&frame_bytes) != 209 {
            continue;
        }
        let body = &frame_bytes[4..];
        let mut pos = 1;
        let request_id = read_proto_varint(body, &mut pos);
        assert_eq!(body[pos], 0x12);
        pos += 1;
        let length = read_proto_varint(body, &mut pos) as usize;
        let fields = proto_string_fields(&body[pos..pos + length]);
        let field = |number| fields.get(&number).cloned().unwrap_or_default();
        let (symbol, local, exchange, primary) = (field(2), field(11), field(8), field(9));
        requested.push((
            symbol.clone(),
            local.clone(),
            exchange.clone(),
            primary.clone(),
        ));

        let responses = if symbol.is_empty() && local == "NOA3" && primary != "HEX" {
            let mut contract = Vec::new();
            proto_varint_field(&mut contract, 1, 29_816_875);
            proto_bytes_field(&mut contract, 2, b"NOKIA");
            proto_bytes_field(&mut contract, 3, b"STK");
            proto_bytes_field(&mut contract, 8, exchange.as_bytes());
            proto_bytes_field(&mut contract, 9, b"HEX");
            proto_bytes_field(&mut contract, 10, b"EUR");
            proto_bytes_field(&mut contract, 11, b"NOA3");
            proto_bytes_field(&mut contract, 12, b"NOKIA");
            let mut details = Vec::new();
            proto_bytes_field(&mut details, 1, b"NOKIA");
            proto_bytes_field(&mut details, 2, b"0.0005");
            proto_bytes_field(&mut details, 4, b"SMART,FWB,IBIS,HEX");
            proto_varint_field(&mut details, 5, 1);
            proto_bytes_field(&mut details, 7, b"NOKIA OYJ");
            proto_bytes_field(&mut details, 12, b"Europe/Helsinki");
            proto_bytes_field(&mut details, 24, b"1");
            proto_bytes_field(&mut details, 25, b"1");
            contract_data_frames(request_id, &contract, &details).to_vec()
        } else {
            vec![error_frame(
                request_id as i32,
                200,
                "No security definition has been found for the request",
            )]
        };

        for response in responses {
            socket.write_all(&response).await.unwrap();
        }
    }
    requested
}

// A stock whose ID takes IB's local symbol, which differs from its symbol, such as NOA3.HEX
// for Nokia, loads back from the ID: when the symbol request finds nothing, the stock is
// requested by its local symbol, without the primary exchange IB does not match it with,
// and only a listing on the ID's exchange is kept
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_requests_stock_by_local_symbol() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_nokia_contract_details(listener));
    let provider = default_provider();
    let instrument_id = InstrumentId::from("NOA3.HEX");

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let loaded = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(loaded.unwrap(), Some(instrument_id));
    let contract = provider
        .instrument_id_to_ib_contract(&instrument_id)
        .unwrap();
    assert_eq!(
        (
            contract.contract_id,
            contract.symbol.as_str(),
            contract.local_symbol.as_str(),
            contract.primary_exchange.as_str(),
            contract.currency.as_str(),
        ),
        (29_816_875, "NOKIA", "NOA3", "HEX", "EUR")
    );
    let last = requests.last().unwrap();
    assert_eq!(
        last,
        &(
            String::new(),
            String::from("NOA3"),
            String::from("SMART"),
            String::new()
        )
    );
}

// A futures contract a fake TWS answers: contract ID, symbol, local symbol, trading class,
// exchange, and currency
type FakeFuture = (
    i32,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

// A contract details request (209) a fake TWS received: security type, symbol, local symbol,
// trading class, exchange, and contract month
type FakeRequest = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

// The rows a fake TWS answers a futures request with, by the request's local symbol, trading
// class, and exchange
type FakeAnswer = ((&'static str, &'static str, &'static str), Vec<FakeFuture>);

// Answers each contract details request (209) for a future with the rows of the answer whose
// local symbol, trading class, and exchange it names, whatever its contract month. A request by
// contract ID draws error 322, as when TWS cannot reach IB, and any other request error
// `refusal`. Returns each request's security type, symbol, local symbol, trading class,
// exchange, and contract month
async fn serve_futures_contract_details(
    listener: tokio::net::TcpListener,
    answers: Vec<FakeAnswer>,
    refusal: i32,
) -> Vec<(String, String, String, String, String, String)> {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_double_field,
        proto_frame, proto_varint_field, read_ib_frame,
    };

    let mut socket = accept_fake_tws(&listener).await;
    let mut requested = Vec::new();

    while let Some(frame_bytes) = read_ib_frame(&mut socket).await {
        if frame_message_id(&frame_bytes) != 209 {
            continue;
        }
        let body = &frame_bytes[4..];
        let mut pos = 1;
        let request_id = read_proto_varint(body, &mut pos);
        assert_eq!(body[pos], 0x12);
        pos += 1;
        let length = read_proto_varint(body, &mut pos) as usize;
        let by_contract_id = body[pos] == 0x08;
        let fields = proto_string_fields(&body[pos..pos + length]);
        let field = |number| fields.get(&number).cloned().unwrap_or_default();
        let request = (field(3), field(2), field(11), field(12), field(8), field(4));
        let rows = answers
            .iter()
            .find(|(key, _)| {
                request.0 == "FUT"
                    && !by_contract_id
                    && (request.2.as_str(), request.3.as_str(), request.4.as_str()) == *key
            })
            .map(|(_, rows)| rows);
        requested.push(request);

        let mut responses = Vec::new();

        if let Some(rows) = rows {
            for (contract_id, symbol, local, class, exchange, currency) in rows {
                let mut contract = Vec::new();
                proto_varint_field(&mut contract, 1, *contract_id as u64);
                proto_bytes_field(&mut contract, 2, symbol.as_bytes());
                proto_bytes_field(&mut contract, 3, b"FUT");
                proto_bytes_field(&mut contract, 4, b"20261218");
                proto_double_field(&mut contract, 7, 1.0);
                proto_bytes_field(&mut contract, 8, exchange.as_bytes());
                proto_bytes_field(&mut contract, 10, currency.as_bytes());
                proto_bytes_field(&mut contract, 11, local.as_bytes());
                proto_bytes_field(&mut contract, 12, class.as_bytes());
                let mut details = Vec::new();
                proto_bytes_field(&mut details, 1, class.as_bytes());
                proto_bytes_field(&mut details, 2, b"1");
                proto_bytes_field(&mut details, 4, exchange.as_bytes());
                proto_bytes_field(&mut details, 19, symbol.as_bytes());
                proto_varint_field(&mut details, 5, 1);
                proto_bytes_field(&mut details, 24, b"1");
                proto_bytes_field(&mut details, 25, b"1");
                responses.push(contract_data_frame(request_id, &contract, &details));
            }
            let mut end = Vec::new();
            proto_varint_field(&mut end, 1, request_id);
            responses.push(proto_frame(252, &end));
        } else {
            responses.push(error_frame(
                request_id as i32,
                if by_contract_id { 322 } else { refusal },
                "No security definition has been found for the request",
            ));
        }

        for response in responses {
            socket.write_all(&response).await.unwrap();
        }
    }
    requested
}

// Loads `instrument_id` once per entry of `filters` from a provider against a fake TWS serving
// `answers` and refusing every other request with `refusal`, and returns the provider, each
// load's result, and the requests TWS received
async fn load_futures_from_fake_tws(
    instrument_id: InstrumentId,
    mic: bool,
    answers: Vec<FakeAnswer>,
    refusal: i32,
    filters: Vec<Option<HashMap<String, String>>>,
) -> (
    InteractiveBrokersInstrumentProvider,
    Vec<anyhow::Result<Option<InstrumentId>>>,
    Vec<(String, String, String, String, String, String)>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_futures_contract_details(listener, answers, refusal));
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            convert_exchange_to_mic_venue: mic,
            ..Default::default()
        })
        .unwrap();

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let mut loaded = Vec::new();
    for filter in filters {
        loaded.push(
            provider
                .load_with_return_async(&client, instrument_id, filter)
                .await,
        );
    }
    client.disconnect().await;
    let requests = server.await.unwrap();
    (provider, loaded, requests)
}

fn fake_requests(
    requests: &[(String, String, String, String, String, String)],
) -> Vec<(&str, &str, &str, &str, &str, &str)> {
    requests
        .iter()
        .map(|(security_type, symbol, local, class, exchange, month)| {
            (
                security_type.as_str(),
                symbol.as_str(),
                local.as_str(),
                class.as_str(),
                exchange.as_str(),
                month.as_str(),
            )
        })
        .collect()
}

const MINI_IBEX: FakeFuture = (534_223_788, "IBEX", "M3FMIXZ6", "MIX", "MEFFRV", "EUR");
const MINI_IBEX_OFF_EXCHANGE: FakeFuture = (1, "IBEX", "M3FMIXZ6", "MIX", "MEFF", "EUR");
const MINI_IBEX_MARCH: FakeFuture = (2, "IBEX", "M3FMIXH7", "MIX", "MEFFRV", "EUR");
const MINI_IBEX_OTHER_CLASS: FakeFuture = (3, "IBEX", "M3FMIXZ6", "M3FMIX", "MEFFRV", "EUR");
const ES: FakeFuture = (515_416_632, "ES", "ESZ6", "ES", "CME", "USD");
const FESX: FakeFuture = (
    673_277_439,
    "ESTX50",
    "FESX 20261218 M",
    "FESX",
    "EUREX",
    "EUR",
);
const CAC40: FakeFuture = (534_220_897, "CAC40", "FCEZ6", "FCE", "MONEP", "EUR");
const CGB: FakeFuture = (840_254_589, "CGB", "CGBZ26", "CGB", "CDE", "CAD");
const IPC: FakeFuture = (841_322_717, "IPC", "DVIPC DC26", "IPC", "MEXDER", "MXN");
const GC: FakeFuture = (532_513_438, "GC", "GCZ6", "GC", "COMEX", "USD");

#[rstest]
#[case::batch(true, false)]
#[case::single(false, false)]
#[case::repeated_row(false, true)]
#[tokio::test]
async fn test_unqualified_future_lookup_cardinality(
    #[case] batch: bool,
    #[case] repeated_row: bool,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let next = (515_416_633, "ES", "ESH7", "ES", "CME", "USD");
    let answers = vec![(
        ("", "", "CME"),
        vec![ES, if repeated_row { ES } else { next }],
    )];

    let server = tokio::spawn(serve_futures_contract_details(listener, answers, 200));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let provider = Arc::new(
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            convert_exchange_to_mic_venue: false,
            ..Default::default()
        })
        .unwrap(),
    );
    let contract = Contract::futures("ES")
        .on_exchange("CME")
        .in_currency("USD")
        .any_month()
        .build();
    let result = if batch {
        crate::historical::HistoricalInteractiveBrokersClient::new(client.clone(), provider.clone())
            .request_instruments(None, Some(vec![contract]))
            .await
    } else {
        provider
            .get_instrument(&client, &contract)
            .await
            .map(|instrument| instrument.into_iter().collect())
    };
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(fake_requests(&requests), [("FUT", "ES", "", "", "CME", "")]);

    if batch || repeated_row {
        let ids: Vec<_> = result.unwrap().iter().map(Instrument::id).collect();
        let mut expected = vec![InstrumentId::from("ESZ26.CME")];
        if batch {
            expected.push(InstrumentId::from("ESH27.CME"));
        }
        assert_eq!(ids, expected);
        assert_eq!(provider.count(), expected.len());
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Ambiguous IB futures contract ES on CME, supply an expiry or conId"
        );
        assert_eq!(provider.count(), 0);
    }
}

const MINI_IBEX_REQUESTS: &[FakeRequest] = &[
    ("FUT", "", "M3FMIXZ6", "M3FMIX", "MEFFRV", "202612"),
    ("FUT", "M3FMIX", "", "M3FMIX", "MEFFRV", "202612"),
    ("CONTFUT", "M3FMIXZ26", "", "", "MEFFRV", ""),
    ("FUT", "", "M3FMIXZ6", "", "MEFFRV", "202612"),
];
const CGB_REQUESTS: &[FakeRequest] = &[
    ("FUT", "", "CGBZ6", "CGB", "CDE", "202612"),
    ("FUT", "CGB", "", "CGB", "CDE", "202612"),
    ("CONTFUT", "CGBZ26", "", "", "CDE", ""),
    ("FUT", "", "CGBZ6", "", "CDE", "202612"),
    ("FUT", "", "CGBZ26", "", "CDE", "202612"),
];

// The mini IBEX future M3FMIXZ6 on MEFFRV has the trading class MIX, not the root of its local
// symbol, so IB finds it only by its local symbol without a trading class, as paper TWS does.
// IB gives the CDE future CGBZ26 a two-digit year and finds it by no one-digit form. Each ID
// loads back by its local symbol and contract month without a trading class or symbol after the
// ID's requests find nothing, and a contract IB answers on another exchange is not taken. A
// future the ID's request finds takes no further request
#[rstest]
#[case::meffrv(
    "M3FMIXZ26.MEFFRV",
    false,
    ("M3FMIXZ6", "", "MEFFRV"),
    vec![MINI_IBEX_OFF_EXCHANGE, MINI_IBEX],
    MINI_IBEX_REQUESTS,
    MINI_IBEX
)]
#[case::meffrv_mic(
    "M3FMIXZ26.XMRV",
    true,
    ("M3FMIXZ6", "", "MEFFRV"),
    vec![MINI_IBEX],
    MINI_IBEX_REQUESTS,
    MINI_IBEX
)]
#[case::cme(
    "ESZ26.CME",
    false,
    ("ESZ6", "ES", "CME"),
    vec![ES],
    &[("FUT", "", "ESZ6", "ES", "CME", "202612")],
    ES
)]
#[case::eurex(
    "FESXZ26.EUREX",
    false,
    ("", "FESX", "EUREX"),
    vec![FESX],
    &[
        ("FUT", "", "FESXZ6", "FESX", "EUREX", "202612"),
        ("FUT", "FESX", "", "FESX", "EUREX", "202612"),
    ],
    FESX
)]
#[case::monep(
    "FCEZ26.MONEP",
    false,
    ("FCEZ6", "FCE", "MONEP"),
    vec![CAC40],
    &[("FUT", "", "FCEZ6", "FCE", "MONEP", "202612")],
    CAC40
)]
#[case::mexder(
    "DVIPC DC26.MEXDER",
    false,
    ("DVIPC DC26", "", "MEXDER"),
    vec![IPC],
    &[("FUT", "", "DVIPC DC26", "", "MEXDER", "")],
    IPC
)]
#[case::cde("CGBZ26.CDE", false, ("CGBZ26", "", "CDE"), vec![CGB], CGB_REQUESTS, CGB)]
#[case::cde_mic("CGBZ26.CDE", true, ("CGBZ26", "", "CDE"), vec![CGB], CGB_REQUESTS, CGB)]
#[case::cde_xmod("CGBZ26.XMOD", true, ("CGBZ26", "", "CDE"), vec![CGB], CGB_REQUESTS, CGB)]
#[tokio::test]
async fn test_fetch_contract_details_requests_future_by_local_symbol_without_class(
    #[case] instrument_id: &str,
    #[case] mic: bool,
    #[case] answered: (&'static str, &'static str, &'static str),
    #[case] rows: Vec<FakeFuture>,
    #[case] expected_requests: &[FakeRequest],
    #[case] expected: FakeFuture,
) {
    let instrument_id = InstrumentId::from(instrument_id);

    let (provider, loaded, requests) =
        load_futures_from_fake_tws(instrument_id, mic, vec![(answered, rows)], 200, vec![None])
            .await;

    assert_eq!(
        loaded.into_iter().next().unwrap().unwrap(),
        Some(instrument_id)
    );
    let contract = provider
        .instrument_id_to_ib_contract(&instrument_id)
        .unwrap();
    assert_eq!(
        (
            contract.contract_id,
            contract.symbol.as_str(),
            contract.local_symbol.as_str(),
            contract.trading_class.as_str(),
            contract.exchange.as_str(),
            contract.currency.as_str(),
        ),
        expected
    );
    assert_eq!(provider.count(), 1);
    assert_eq!(fake_requests(&requests), expected_requests);
}

// IB finds ESZ6 by its local symbol alone whatever the decade, so a reply to ESZ36.CME naming
// the 2026 contract is not loaded, as ESZ26.CME or under the requested ID
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_does_not_load_future_of_another_decade() {
    let instrument_id = InstrumentId::from("ESZ36.CME");

    let (provider, loaded, requests) = load_futures_from_fake_tws(
        instrument_id,
        false,
        vec![(("ESZ6", "", "CME"), vec![ES])],
        200,
        vec![None],
    )
    .await;

    assert_eq!(loaded.into_iter().next().unwrap().unwrap(), None);
    assert_eq!(provider.count(), 0);
    assert_eq!(
        provider
            .find(&InstrumentId::from("ESZ26.CME"))
            .map(|i| i.id()),
        None
    );
    assert_eq!(
        fake_requests(&requests),
        [
            ("FUT", "", "ESZ6", "ES", "CME", "203612"),
            ("FUT", "ES", "", "ES", "CME", "203612"),
            ("CONTFUT", "ESZ36", "", "", "CME", ""),
            ("FUT", "", "ESZ6", "", "CME", "203612"),
            ("FUT", "", "ESZ36", "", "CME", "203612"),
        ]
    );
}

// Each row IB answers by local symbol alone on the ID's exchange takes the ID of its own local
// symbol and expiry: only the row of the requested ID loads, and two trading classes sharing the
// local symbol fail rather than load by IB's order of rows, with no further request on that
// exchange
#[rstest]
#[case::one_matching(vec![MINI_IBEX_MARCH, MINI_IBEX], Ok(534_223_788), 4)]
#[case::two_matching(
    vec![MINI_IBEX, MINI_IBEX_OTHER_CLASS],
    Err("IB lists M3FMIXZ26.MEFFRV under 2 trading classes: MIX, M3FMIX"),
    4
)]
#[case::off_exchange(
    vec![MINI_IBEX_OFF_EXCHANGE],
    Err("No security definition has been found for the request"),
    5
)]
#[tokio::test]
async fn test_fetch_contract_details_keeps_only_classless_rows_of_the_id(
    #[case] rows: Vec<FakeFuture>,
    #[case] expected: Result<i32, &str>,
    #[case] request_count: usize,
) {
    let instrument_id = InstrumentId::from("M3FMIXZ26.MEFFRV");

    let (provider, loaded, requests) = load_futures_from_fake_tws(
        instrument_id,
        false,
        vec![(("M3FMIXZ6", "", "MEFFRV"), rows)],
        200,
        vec![None],
    )
    .await;

    let loaded = loaded.into_iter().next().unwrap();

    match expected {
        Ok(contract_id) => {
            assert_eq!(loaded.unwrap(), Some(instrument_id));
            assert_eq!(provider.count(), 1);
            assert_eq!(
                provider
                    .instrument_id_to_ib_contract(&instrument_id)
                    .map(|contract| contract.contract_id),
                Some(contract_id)
            );
        }
        Err(message) => {
            assert!(
                format!("{:#}", loaded.unwrap_err()).contains(message),
                "expected an error containing {message}"
            );
            assert_eq!(provider.count(), 0);
        }
    }
    assert_eq!(requests.len(), request_count);
}

const UNKNOWN_FUTURE_REQUESTS: &[FakeRequest] = &[
    ("FUT", "", "XXZ6", "XX", "CME", "202612"),
    ("FUT", "XX", "", "XX", "CME", "202612"),
    ("CONTFUT", "XXZ26", "", "", "CME", ""),
    ("FUT", "", "XXZ6", "", "CME", "202612"),
    ("FUT", "", "XXZ26", "", "CME", "202612"),
];

#[rstest]
#[case::venue(None, &["CBOT", "CME", "NYBOT", "NYMEX"])]
#[case::specified_exchange(Some("COMEX"), &["COMEX"])]
fn test_contract_qualification_orders_primary_requests_before_fallbacks(
    #[case] exchange: Option<&str>,
    #[case] exchanges: &[&str],
) {
    let provider = default_provider();
    let plan = contract_qualification(
        provider.symbology,
        InstrumentId::from("GCZ26.GLBX"),
        exchange,
    )
    .unwrap();
    let actual = ordered_contract_requests(&plan)
        .map(|(index, candidate, request, classless)| {
            assert_eq!(request.exchange.as_str(), candidate.exchange);
            (
                index,
                candidate.exchange.as_str(),
                request.security_type.clone(),
                request.symbol.as_str(),
                request.local_symbol.as_str(),
                request.trading_class.as_str(),
                classless,
            )
        })
        .collect::<Vec<_>>();
    let expected = exchanges
        .iter()
        .enumerate()
        .map(|(index, &exchange)| {
            (
                index,
                exchange,
                Some(SecurityType::Future),
                "",
                "GCZ6",
                "GC",
                false,
            )
        })
        .chain(exchanges.iter().enumerate().flat_map(|(index, &exchange)| {
            [
                (
                    index,
                    exchange,
                    Some(SecurityType::Future),
                    "GC",
                    "",
                    "GC",
                    false,
                ),
                (
                    index,
                    exchange,
                    Some(SecurityType::ContinuousFuture),
                    "GCZ26",
                    "",
                    "",
                    false,
                ),
                (
                    index,
                    exchange,
                    Some(SecurityType::Future),
                    "",
                    "GCZ6",
                    "",
                    true,
                ),
                (
                    index,
                    exchange,
                    Some(SecurityType::Future),
                    "",
                    "GCZ26",
                    "",
                    true,
                ),
            ]
        }))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
}

#[rstest]
#[case::cached(false, &[])]
#[case::forced(true, &[("ISLAND", "")])]
#[tokio::test]
async fn test_fetch_contract_details_keeps_cached_contract_priority(
    #[case] force: bool,
    #[case] expected_requests: &[(&str, &str)],
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_aapl_contract_details(
        listener,
        expected_requests.len(),
        false,
        None,
    ));
    let provider = default_provider();
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    provider.insert_test_instrument(create_test_instrument(instrument_id), 265_598, 1);
    provider.insert_test_contract(
        instrument_id,
        Contract {
            contract_id: 265_598,
            security_type: Some(SecurityType::Stock),
            exchange: Exchange::from("ISLAND"),
            ..Default::default()
        },
    );

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        provider.fetch_contract_details(&client, instrument_id, force, None),
    )
    .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    result.unwrap().unwrap();
    assert_eq!(
        requests,
        expected_requests
            .iter()
            .map(|(exchange, primary)| (exchange.to_string(), primary.to_string()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        provider.get_instrument_id_by_contract_id(265_598),
        Some(instrument_id)
    );
}

// An ID IB has no security definition for is requested once until the refusal expires: a later
// load fails without a request, and a forced update requests it again
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_remembers_unknown_instrument_id() {
    let instrument_id = InstrumentId::from("XXZ26.CME");
    let forced = HashMap::from([("force_instrument_update".to_string(), "true".to_string())]);

    let (provider, loaded, requests) = load_futures_from_fake_tws(
        instrument_id,
        false,
        vec![(("", "", ""), Vec::new())],
        200,
        vec![None, None, Some(forced)],
    )
    .await;

    let errors: Vec<String> = loaded
        .into_iter()
        .map(|result| format!("{:#}", result.unwrap_err()))
        .collect();
    assert_eq!(
        errors,
        [
            "Failed to fetch contract details for XXZ26.CME on CME: [200] No security definition has been found for the request",
            "IB has no security definition for XXZ26.CME; retrying after 600s",
            "Failed to fetch contract details for XXZ26.CME on CME: [200] No security definition has been found for the request",
        ]
    );
    assert_eq!(provider.count(), 0);
    assert_eq!(
        fake_requests(&requests),
        [UNKNOWN_FUTURE_REQUESTS, UNKNOWN_FUTURE_REQUESTS].concat()
    );
}

// A lookup that fails without settling, such as on a refusal other than no security
// definition, is requested again only after the retry interval
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_retries_unsettled_instrument_id_after_interval() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_futures_contract_details(listener, Vec::new(), 322));
    let provider = default_provider();
    let instrument_id = InstrumentId::from("XXZ26.CME");

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let first = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    let within_interval = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    tokio::time::pause();
    tokio::time::advance(CONTRACT_LOOKUP_RETRY_INTERVAL).await;
    tokio::time::resume();
    let after_interval = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert!(first.is_err());
    assert_eq!(
        format!("{:#}", within_interval.unwrap_err()),
        "Looking up XXZ26.CME failed; retrying after 60s"
    );
    assert!(after_interval.is_err());
    assert_eq!(
        fake_requests(&requests),
        [UNKNOWN_FUTURE_REQUESTS, UNKNOWN_FUTURE_REQUESTS].concat()
    );
}

// CDE lists no stocks: a symbol of up to three letters is requested as a continuous future, and
// a longer one as a stock, by its local symbol, and as a continuous future
#[rstest]
#[case::short("RY.CDE", &[("CONTFUT", "RY", "", "", "CDE", "")])]
#[case::long(
    "FOOBAR.CDE",
    &[
        ("STK", "FOOBAR", "", "", "SMART", ""),
        ("CONTFUT", "FOOBAR", "", "", "CDE", ""),
        ("STK", "", "FOOBAR", "", "SMART", ""),
    ]
)]
#[tokio::test]
async fn test_fetch_contract_details_requests_unknown_cde_symbol(
    #[case] instrument_id: &str,
    #[case] expected_requests: &[FakeRequest],
) {
    let instrument_id = InstrumentId::from(instrument_id);

    let (provider, loaded, requests) = load_futures_from_fake_tws(
        instrument_id,
        false,
        vec![(("", "", ""), Vec::new())],
        200,
        vec![None, None],
    )
    .await;

    assert!(loaded.iter().all(Result::is_err));
    assert_eq!(provider.count(), 0);
    assert_eq!(fake_requests(&requests), expected_requests);
}

// Each exchange of a venue takes the ID's own request before any takes a fallback.
#[rstest]
#[case::glbx("CLZ26.GLBX", (18, "CL", "CLZ6", "CL", "NYMEX", "USD"), &["CBOT", "CME", "NYBOT", "NYMEX"])]
#[case::xcec("GCZ26.XCEC", GC, &["COMEX"])]
#[tokio::test]
async fn test_fetch_contract_details_asks_each_exchange_before_fallbacks(
    #[case] instrument_id: &str,
    #[case] future: FakeFuture,
    #[case] exchanges: &[&'static str],
) {
    let instrument_id = InstrumentId::from(instrument_id);

    let (_, loaded, requests) = load_futures_from_fake_tws(
        instrument_id,
        false,
        vec![((future.2, future.1, future.4), vec![future])],
        200,
        vec![None],
    )
    .await;

    assert_eq!(
        loaded.into_iter().next().unwrap().unwrap(),
        Some(instrument_id)
    );
    let expected: Vec<FakeRequest> = exchanges
        .iter()
        .map(|exchange| ("FUT", "", future.2, future.1, *exchange, "202612"))
        .collect();
    assert_eq!(fake_requests(&requests), expected);
}

// Answers contract details requests (209) for a stock whose local symbol NESN differs from
// its symbol NESTLE, listed with IBIS as its primary exchange: on SMART when named by the
// local symbol alone, and directly only on SIX; any other request draws error 200. Returns
// the local symbol, exchange, and primary exchange of each request named by local symbol
async fn serve_local_symbol_listing_off_venue(
    listener: tokio::net::TcpListener,
) -> Vec<(String, String, String)> {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_varint_field,
        read_ib_frame,
    };

    let mut socket = accept_fake_tws(&listener).await;
    let mut requested = Vec::new();

    while let Some(frame_bytes) = read_ib_frame(&mut socket).await {
        if frame_message_id(&frame_bytes) != 209 {
            continue;
        }
        let body = &frame_bytes[4..];
        let mut pos = 1;
        let request_id = read_proto_varint(body, &mut pos);
        assert_eq!(body[pos], 0x12);
        pos += 1;
        let length = read_proto_varint(body, &mut pos) as usize;
        let fields = proto_string_fields(&body[pos..pos + length]);
        let field = |number| fields.get(&number).cloned().unwrap_or_default();
        let (symbol, local, exchange, primary) = (field(2), field(11), field(8), field(9));
        if symbol.is_empty() {
            requested.push((local.clone(), exchange.clone(), primary.clone()));
        }

        let listed = symbol.is_empty()
            && local == "NESN"
            && primary.is_empty()
            && matches!(exchange.as_str(), "SMART" | "SIX");
        let responses = if listed {
            let mut contract = Vec::new();
            proto_varint_field(&mut contract, 1, 39_394_687);
            proto_bytes_field(&mut contract, 2, b"NESTLE");
            proto_bytes_field(&mut contract, 3, b"STK");
            proto_bytes_field(&mut contract, 8, exchange.as_bytes());
            proto_bytes_field(&mut contract, 9, b"IBIS");
            proto_bytes_field(&mut contract, 10, b"CHF");
            proto_bytes_field(&mut contract, 11, b"NESN");
            proto_bytes_field(&mut contract, 12, b"NESN");
            let mut details = Vec::new();
            proto_bytes_field(&mut details, 1, b"NESN");
            proto_bytes_field(&mut details, 2, b"0.01");
            proto_bytes_field(&mut details, 4, b"SMART,SIX,IBIS");
            proto_varint_field(&mut details, 5, 1);
            proto_bytes_field(&mut details, 7, b"NESTLE SA");
            proto_bytes_field(&mut details, 12, b"Europe/Zurich");
            proto_bytes_field(&mut details, 24, b"1");
            proto_bytes_field(&mut details, 25, b"1");
            contract_data_frames(request_id, &contract, &details).to_vec()
        } else {
            vec![error_frame(
                request_id as i32,
                200,
                "No security definition has been found for the request",
            )]
        };

        for response in responses {
            socket.write_all(&response).await.unwrap();
        }
    }
    requested
}

// A venue with several IB exchanges, such as XSWX for EBS, SIX, and SWX, tries each in turn.
// When the stock found by its local symbol lists elsewhere and the direct request on one
// exchange finds nothing, the next exchange is still asked
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_tries_next_exchange_after_direct_local_symbol_miss() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_local_symbol_listing_off_venue(listener));
    let provider = default_provider();
    let instrument_id = InstrumentId::from("NESN.XSWX");

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let loaded = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(loaded.unwrap(), Some(instrument_id));
    let contract = provider
        .instrument_id_to_ib_contract(&instrument_id)
        .unwrap();
    assert_eq!(
        (contract.contract_id, contract.exchange.as_str()),
        (39_394_687, "SIX")
    );
    let request = |exchange: &str| (String::from("NESN"), String::from(exchange), String::new());
    assert_eq!(
        requests,
        vec![
            request("SMART"),
            request("EBS"),
            request("SMART"),
            request("SIX")
        ]
    );
}

// A stock ID names its primary listing, routed by SMART; a venue IB does not list as the
// stock's primary exchange can only mean that exchange, so the instrument routes there
#[rstest]
#[case::primary("AAPL.NASDAQ", false, &[("SMART", "NASDAQ")], "SMART")]
#[case::primary_mic("AAPL.XNAS", false, &[("SMART", "NASDAQ")], "SMART")]
#[case::iex("AAPL.IEX", false, &[("SMART", "IEX"), ("IEX", "")], "IEX")]
#[case::arca("AAPL.ARCA", false, &[("SMART", "ARCA"), ("ARCA", "")], "ARCA")]
#[case::island("AAPL.ISLAND", false, &[("SMART", "ISLAND"), ("ISLAND", "")], "NASDAQ")]
#[case::iex_two_listings("AAPL.IEX", true, &[("SMART", "IEX"), ("IEX", "")], "IEX")]
#[case::primary_two_listings("AAPL.NASDAQ", true, &[("SMART", "NASDAQ")], "SMART")]
#[tokio::test]
async fn test_fetch_contract_details_routes_stock_off_its_primary_exchange_directly(
    #[case] instrument_id: &str,
    #[case] mexi_listing: bool,
    #[case] expected_requests: &[(&str, &str)],
    #[case] expected_exchange: &str,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_aapl_contract_details(
        listener,
        expected_requests.len(),
        mexi_listing,
        None,
    ));
    let provider = default_provider();
    let instrument_id = InstrumentId::from(instrument_id);

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    provider
        .fetch_contract_details(&client, instrument_id, false, None)
        .await
        .unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    let expected_requests: Vec<_> = expected_requests
        .iter()
        .map(|(exchange, primary)| ((*exchange).to_string(), (*primary).to_string()))
        .collect();
    assert_eq!(requests, expected_requests);
    assert!(provider.find(&instrument_id).is_some());
    let contract = provider
        .instrument_id_to_ib_contract(&instrument_id)
        .unwrap();
    assert_eq!(contract.exchange.as_str(), expected_exchange);
    assert_eq!(contract.primary_exchange.as_str(), "NASDAQ");
    assert_eq!(contract.contract_id, 265_598);
    assert_eq!(contract.currency.as_str(), "USD");
}

#[rstest]
#[case::unique(&[0, 2], None)]
#[case::same_contract_twice(&[0, 0, 2], None)]
#[case::ambiguous(
    &[0, 1, 2],
    Some("IB lists SPY.ARCA on 2 exchanges: ARCA in USD, MEXI in MXN; use the venue of one of them")
)]
#[case::interrupted(&[0, 3], Some("Failed to fetch contract details for SPY.ARCA on SMART"))]
#[tokio::test]
async fn test_smart_stock_lookup_requires_one_confirmed_listing(
    #[case] responses: &[usize],
    #[case] error: Option<&str>,
) {
    let provider = default_provider();
    let id = InstrumentId::from("SPY.ARCA");
    let filters = HashMap::from([("exchange".to_string(), "SMART".to_string())]);
    let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
        "../../../../test_data/smart_stock_lookup_responses.json"
    ))
    .unwrap();
    let lookup = &mut exchanges[1];
    lookup.responses = responses
        .iter()
        .map(|&index| lookup.responses[index].clone())
        .collect();
    crate::stubs::check_ib_request_bodies(&mut exchanges, "smart_stock_lookup");

    crate::stubs::with_ib_replay(exchanges, async |client| {
        let result = provider
            .fetch_contract_details(&client, id, false, Some(filters))
            .await;

        if let Some(expected) = error {
            assert_eq!(result.unwrap_err().to_string(), expected);
            assert_eq!(provider.count(), 0);
            assert_eq!(provider.instrument_id_to_ib_contract(&id), None);
            assert_eq!(provider.get_instrument_id_by_contract_id(9001), None);
            assert_eq!(provider.get_instrument_id_by_contract_id(9002), None);
        } else {
            result.unwrap();
            let contract = provider.instrument_id_to_ib_contract(&id).unwrap();
            assert_eq!(provider.count(), 1);
            assert_eq!(provider.get_instrument_id_by_contract_id(9001), Some(id));
            assert_eq!(contract.contract_id, 9001);
            assert_eq!(contract.symbol.as_str(), "SPY");
            assert_eq!(contract.security_type, Some(SecurityType::Stock));
            assert_eq!(contract.exchange.as_str(), "SMART");
            assert_eq!(contract.primary_exchange.as_str(), "ARCA");
            assert_eq!(contract.currency.as_str(), "USD");
        }
    })
    .await;
}

// A position contract carries its listing or option exchange; a stock or option is asked
// for on SMART before that exchange, and a future on its exchange alone
#[rstest]
#[case::option(SecurityType::Option, "AMEX", &["SMART", "AMEX"])]
#[case::stock(SecurityType::Stock, "NASDAQ", &["SMART", "NASDAQ"])]
#[case::future(SecurityType::Future, "CME", &["CME"])]
#[tokio::test]
async fn test_get_position_instrument_requests_smart_first(
    #[case] security_type: SecurityType,
    #[case] exchange: &str,
    #[case] requested_exchanges: &[&str],
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_contract_details_without_details(
        listener,
        requested_exchanges.len(),
    ));
    let provider = default_provider();
    let contract = Contract {
        contract_id: 692_808_279,
        symbol: ibapi::contracts::Symbol::from("AAPL"),
        security_type: Some(security_type),
        exchange: Exchange::from(exchange),
        ..Default::default()
    };

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let instrument = provider
        .get_position_instrument(&client, &contract)
        .await
        .unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    let contains = |request: &[u8], text: &str| {
        request
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    };
    assert!(instrument.is_none());
    assert_eq!(requests.len(), requested_exchanges.len());
    for (request, requested_exchange) in requests.iter().zip(requested_exchanges) {
        assert!(contains(request, requested_exchange));
        assert_eq!(contains(request, "SMART"), *requested_exchange == "SMART",);
    }
}

// HKFE futures and index options share a local symbol layout; an ID of that layout is
// asked for as a futures option, then as an index option
#[rstest]
#[case::monthly("HSI25600L6.HKFE", "HSI25600L6")]
#[case::weekly("HSI25100L6W04.HKFE", "HSI25100L6W04")]
#[tokio::test]
async fn test_fetch_contract_details_requests_hkfe_index_option_after_futures_option(
    #[case] instrument_id: &str,
    #[case] local_symbol: &str,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_contract_details_without_details(listener, 2));
    let provider = default_provider();

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    provider
        .fetch_contract_details(&client, InstrumentId::from(instrument_id), false, None)
        .await
        .unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    let contains = |request: &[u8], text: &str| {
        request
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    };
    assert_eq!(requests.len(), 2);
    for (request, security_type) in requests.iter().zip(["FOP", "OPT"]) {
        assert!(contains(request, security_type));
        assert!(contains(request, local_symbol));
        assert!(contains(request, "HKFE"));
    }
    assert!(provider.instruments.is_empty());
}

// Two listings processed under one ID: the first one loads, and the second neither
// replaces its contract nor maps its contract ID to the ID
#[rstest]
fn test_process_contract_details_keeps_first_listing_contract_for_one_id() {
    let provider = default_provider();
    let usd = sub_dollar_stock_details();
    let mut cad = sub_dollar_stock_details();
    cad.contract.contract_id = 532_640_894;
    cad.contract.primary_exchange = Exchange::from("TSE");
    cad.contract.currency = ibapi::contracts::Currency::from("CAD");
    cad.price_magnifier = 100;
    let instrument_id = InstrumentId::from("SNDL.NASDAQ");

    let loaded = provider.process_contract_details(
        vec![contract_details_row(usd.clone()), contract_details_row(cad)],
        Some(instrument_id.venue),
        false,
        false,
    );

    assert_eq!(loaded, vec![instrument_id, instrument_id]);
    assert_eq!(provider.count(), 1);
    assert_eq!(
        provider
            .find(&instrument_id)
            .unwrap()
            .quote_currency()
            .code
            .as_str(),
        "USD"
    );
    assert_eq!(
        provider.instrument_id_to_ib_contract(&instrument_id),
        Some(usd.contract.clone())
    );
    assert_eq!(
        provider
            .instrument_id_to_ib_contract_details(&instrument_id)
            .unwrap()
            .contract,
        usd.contract
    );
    assert_eq!(
        provider.get_instrument_id_by_contract_id(575_890_378),
        Some(instrument_id)
    );
    assert_eq!(provider.get_instrument_id_by_contract_id(532_640_894), None);
    assert_eq!(provider.price_magnifier(&instrument_id), Some(1));
}

// TWS refuses the currency-unit strike of a magnified contract's details with error 200
#[rstest]
#[case::magnified(100, None)]
#[case::not_magnified(1, Some(4.5))]
fn resolve_contract_for_instrument_unsets_magnified_strike(
    #[case] price_magnifier: i32,
    #[case] expected_strike: Option<f64>,
) {
    let provider = default_provider();
    let instrument_id = InstrumentId::from("OZCF7 C0450.CBOT");
    let contract = Contract {
        contract_id: 896_736_796,
        symbol: ibapi::contracts::Symbol::from("ZC"),
        security_type: Some(SecurityType::FuturesOption),
        exchange: Exchange::from("CBOT"),
        local_symbol: "OZCF7 C0450".to_string(),
        strike: Some(4.5),
        ..Default::default()
    };
    provider.contracts.insert(instrument_id, contract.clone());
    provider.contract_details.insert(
        instrument_id,
        contract_details_row(ibapi::contracts::ContractDetails {
            contract: contract.clone(),
            price_magnifier,
            ..Default::default()
        }),
    );

    let resolved = provider
        .resolve_contract_for_instrument(instrument_id)
        .unwrap();

    assert_eq!(
        resolved,
        Contract {
            strike: expected_strike,
            ..contract
        }
    );
}

// IB answers no security definition also for valid contracts while it cannot reach its servers,
// and lists strikes and futures months during the day, so a refused ID is requested again once
// the refusal expires after 10 minutes
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_requests_refused_instrument_id_after_it_expires() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_futures_contract_details(listener, Vec::new(), 200));
    let provider = default_provider();
    let instrument_id = InstrumentId::from("XXZ26.CME");

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let first = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(590)).await;
    tokio::time::resume();
    let before_expiry = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    let after_expiry = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert!(first.is_err());
    assert_eq!(
        format!("{:#}", before_expiry.unwrap_err()),
        "IB has no security definition for XXZ26.CME; retrying after 600s"
    );
    assert!(after_expiry.is_err());
    assert_eq!(
        fake_requests(&requests),
        [UNKNOWN_FUTURE_REQUESTS, UNKNOWN_FUTURE_REQUESTS].concat()
    );
}

// A request by the held contract ID that fails without IB refusing the contract, as when TWS
// cannot reach IB, leaves the lookup unsettled even when the symbology requests draw no
// security definition, so the ID is requested again after the retry interval
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_failed_held_contract_request_leaves_lookup_unsettled() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_futures_contract_details(listener, Vec::new(), 200));
    let provider = default_provider();
    let instrument_id = InstrumentId::from("XXZ26.CME");
    provider.insert_test_contract(
        instrument_id,
        Contract {
            contract_id: 1_234,
            security_type: Some(SecurityType::Future),
            exchange: Exchange::from("CME"),
            ..Default::default()
        },
    );

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let first = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    let second = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert!(first.is_err());
    assert_eq!(
        format!("{:#}", second.unwrap_err()),
        "Looking up XXZ26.CME failed; retrying after 60s"
    );
    assert_eq!(
        fake_requests(&requests),
        [&[("FUT", "", "", "", "CME", "")], UNKNOWN_FUTURE_REQUESTS,].concat()
    );
}

// A forced load that finds the ID forgets an earlier refusal of it
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_forced_success_forgets_refusal() {
    let refusing = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let refusing_address = refusing.local_addr().unwrap();
    let refusing_server = tokio::spawn(serve_futures_contract_details(refusing, Vec::new(), 200));
    let answering = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let answering_address = answering.local_addr().unwrap();
    let answering_server = tokio::spawn(serve_futures_contract_details(
        answering,
        vec![(("ESZ6", "ES", "CME"), vec![ES])],
        200,
    ));
    let provider = default_provider();
    let instrument_id = InstrumentId::from("ESZ26.CME");
    let forced = HashMap::from([("force_instrument_update".to_string(), "true".to_string())]);

    let refusing_client = ibapi::Client::connect(&refusing_address.to_string(), 7)
        .await
        .unwrap();
    let refused = provider
        .load_with_return_async(&refusing_client, instrument_id, None)
        .await;
    refusing_client.disconnect().await;
    refusing_server.await.unwrap();
    let refusal_remembered = provider
        .lookups
        .lock()
        .instruments_failed
        .contains_key(&instrument_id);
    let answering_client = ibapi::Client::connect(&answering_address.to_string(), 7)
        .await
        .unwrap();
    let loaded = provider
        .load_with_return_async(&answering_client, instrument_id, Some(forced))
        .await;
    answering_client.disconnect().await;
    answering_server.await.unwrap();

    assert!(refused.is_err());
    assert!(refusal_remembered);
    assert_eq!(loaded.unwrap(), Some(instrument_id));
    assert!(
        !provider
            .lookups
            .lock()
            .instruments_failed
            .contains_key(&instrument_id)
    );
}

// A configured ID IB refused at startup, as while it cannot reach its servers, is requested
// again when initialization is retried
#[rstest]
#[tokio::test]
async fn test_initialize_with_client_retry_requests_refused_configured_id_again() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_futures_contract_details(listener, Vec::new(), 200));
    let instrument_id = InstrumentId::from("XXZ26.CME");
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            load_ids: std::collections::HashSet::from([instrument_id]),
            ..Default::default()
        })
        .unwrap();

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let first = provider.initialize_with_client(&client).await;
    let retry = provider.initialize_with_client(&client).await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert!(first.is_err());
    assert!(retry.is_err());
    assert_eq!(
        fake_requests(&requests),
        [UNKNOWN_FUTURE_REQUESTS, UNKNOWN_FUTURE_REQUESTS].concat()
    );
}

// Answers each contract details request (209) as TWS answers the startup loads of a chain: a
// request by contract ID with the contract of that ID, a futures or options query with its row,
// and a futures query for another symbol or exchange with error 200. Returns each request's
// security type, symbol, and exchange
async fn serve_chain_contract_details(
    listener: tokio::net::TcpListener,
    by_id: (i32, &'static str, &'static str, &'static str),
) -> Vec<(String, String, String)> {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_double_field,
        proto_varint_field, read_ib_frame,
    };

    let mut socket = accept_fake_tws(&listener).await;
    let mut requested = Vec::new();

    while let Some(frame_bytes) = read_ib_frame(&mut socket).await {
        if frame_message_id(&frame_bytes) != 209 {
            continue;
        }
        let body = &frame_bytes[4..];
        let mut pos = 1;
        let request_id = read_proto_varint(body, &mut pos);
        assert_eq!(body[pos], 0x12);
        pos += 1;
        let length = read_proto_varint(body, &mut pos) as usize;
        let by_contract_id = body[pos] == 0x08;
        let mut fields = proto_string_fields(&body[pos..pos + length]);
        let mut field = |number| fields.remove(&number).unwrap_or_default();
        let request = (field(3), field(2), field(8));

        let row = match (request.0.as_str(), request.1.as_str(), request.2.as_str()) {
            _ if by_contract_id => Some(by_id),
            ("FUT", "ES", "CME") => Some((515_416_632, "ES", "FUT", "CME")),
            ("OPT", "AAPL", _) => Some((900_001, "AAPL", "OPT", "SMART")),
            ("FOP", "ES", _) => Some((900_002, "ES", "FOP", "CME")),
            _ => None,
        };
        requested.push(request);

        let Some((contract_id, symbol, security_type, exchange)) = row else {
            socket
                .write_all(&error_frame(
                    request_id as i32,
                    200,
                    "No security definition has been found for the request",
                ))
                .await
                .unwrap();
            continue;
        };
        let (local, underlying_id, multiplier) = match security_type {
            "STK" => ("AAPL", 0, 1.0),
            "FUT" | "CONTFUT" => ("ESH7", 0, 50.0),
            "OPT" => ("AAPL  270115P00155000", 265_598, 100.0),
            _ => ("EW3F7 P5000", 515_416_632, 50.0),
        };
        let mut contract = Vec::new();
        proto_varint_field(&mut contract, 1, contract_id as u64);
        proto_bytes_field(&mut contract, 2, symbol.as_bytes());
        proto_bytes_field(&mut contract, 3, security_type.as_bytes());

        if security_type != "STK" {
            proto_bytes_field(&mut contract, 4, b"20270319");
        }

        if matches!(security_type, "OPT" | "FOP") {
            proto_double_field(&mut contract, 5, 155.0);
            proto_bytes_field(&mut contract, 6, b"P");
        }
        proto_double_field(&mut contract, 7, multiplier);
        proto_bytes_field(&mut contract, 8, exchange.as_bytes());

        if security_type == "STK" {
            proto_bytes_field(&mut contract, 9, b"NASDAQ");
        }
        proto_bytes_field(&mut contract, 10, b"USD");
        proto_bytes_field(&mut contract, 11, local.as_bytes());
        proto_bytes_field(&mut contract, 12, symbol.as_bytes());
        let mut details = Vec::new();
        proto_bytes_field(&mut details, 1, symbol.as_bytes());
        proto_bytes_field(&mut details, 2, b"0.01");
        proto_bytes_field(&mut details, 4, exchange.as_bytes());
        proto_varint_field(&mut details, 5, 1);
        proto_varint_field(&mut details, 6, underlying_id);
        proto_bytes_field(&mut details, 19, symbol.as_bytes());
        proto_bytes_field(&mut details, 24, b"1");
        proto_bytes_field(&mut details, 25, b"1");

        for response in contract_data_frames(request_id, &contract, &details) {
            socket.write_all(&response).await.unwrap();
        }
    }
    requested
}

// Startup takes what a configured contract lacks from TWS: a futures chain given by contract ID
// alone is qualified first, and an options chain without an exchange is asked for, and returns
// its IDs, by the underlying's exchange and symbol
#[rstest]
#[case::futures_chain_by_contract_id(
    serde_json::json!({"conId": 515_416_632}),
    true,
    (515_416_632, "ES", "FUT", "CME"),
    &[("", "", ""), ("FUT", "ES", "CME")],
    &[515_416_632],
)]
#[case::options_chain_without_exchange(
    serde_json::json!({"conId": 265_598}),
    false,
    (265_598, "AAPL", "STK", "SMART"),
    &[("", "", ""), ("OPT", "AAPL", "SMART")],
    &[265_598, 900_001],
)]
#[case::options_chain_of_continuous_future_without_exchange(
    serde_json::json!({"conId": 515_416_632, "secType": "CONTFUT"}),
    false,
    (515_416_632, "ES", "CONTFUT", "CME"),
    &[("CONTFUT", "", ""), ("FUT", "ES", "CME"), ("FOP", "ES", "CME")],
    &[900_002],
)]
#[tokio::test]
async fn test_initialize_with_client_completes_chain_contract_from_tws(
    #[case] spec: serde_json::Value,
    #[case] futures_chain: bool,
    #[case] by_id: (i32, &'static str, &'static str, &'static str),
    #[case] expected_requests: &[(&str, &str, &str)],
    #[case] expected_contract_ids: &[i32],
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_chain_contract_details(listener, by_id));
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            load_contracts: vec![ConfiguredContract::from(
                crate::common::contracts::parse_requested_contract(&spec).unwrap(),
            )],
            build_futures_chain: Some(futures_chain),
            build_options_chain: Some(!futures_chain),
            ..Default::default()
        })
        .unwrap();

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let loaded = provider.initialize_with_client(&client).await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    let requests: Vec<_> = requests
        .iter()
        .map(|(kind, symbol, exchange)| (kind.as_str(), symbol.as_str(), exchange.as_str()))
        .collect();
    let mut contract_ids: Vec<_> = loaded
        .unwrap_or_default()
        .iter()
        .map(|id| {
            provider
                .instrument_id_to_ib_contract(id)
                .unwrap()
                .contract_id
        })
        .collect();
    contract_ids.sort_unstable();
    assert_eq!(
        (requests.as_slice(), contract_ids.as_slice()),
        (expected_requests, expected_contract_ids)
    );
}

// An ID that a fallback on an earlier exchange of a venue would find and the ID's own request
// finds on a later exchange loads from the later exchange: CLZ26.GLBX takes NYMEX's CLZ6, not
// a contract CBOT answers by trading class and contract month
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_prefers_own_request_on_later_exchange_to_fallback() {
    const CL_CBOT: FakeFuture = (9, "CL", "CLZ6", "CL", "CBOT", "USD");
    const CL_NYMEX: FakeFuture = (18, "CL", "CLZ6", "CL", "NYMEX", "USD");
    let instrument_id = InstrumentId::from("CLZ26.GLBX");

    let (provider, loaded, requests) = load_futures_from_fake_tws(
        instrument_id,
        false,
        vec![
            (("", "CL", "CBOT"), vec![CL_CBOT]),
            (("CLZ6", "CL", "NYMEX"), vec![CL_NYMEX]),
        ],
        200,
        vec![None],
    )
    .await;

    assert_eq!(
        loaded.into_iter().next().unwrap().unwrap(),
        Some(instrument_id)
    );
    assert_eq!(
        provider
            .instrument_id_to_ib_contract(&instrument_id)
            .map(|contract| contract.contract_id),
        Some(CL_NYMEX.0)
    );
    assert_eq!(
        fake_requests(&requests),
        [
            ("FUT", "", "CLZ6", "CL", "CBOT", "202612"),
            ("FUT", "", "CLZ6", "CL", "CME", "202612"),
            ("FUT", "", "CLZ6", "CL", "NYBOT", "202612"),
            ("FUT", "", "CLZ6", "CL", "NYMEX", "202612"),
        ]
    );
}

// Refusals recorded before a reconnect or a restored link to IB are forgotten, so the next load
// requests the ID again
#[rstest]
#[tokio::test]
async fn test_fetch_contract_details_requests_refused_instrument_id_after_clear() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_futures_contract_details(listener, Vec::new(), 200));
    let provider = default_provider();
    let instrument_id = InstrumentId::from("XXZ26.CME");

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let first = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    provider.clear_lookups_failed();
    let after_clear = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert!(first.is_err());
    assert_eq!(
        format!("{:#}", after_clear.unwrap_err()),
        "Failed to fetch contract details for XXZ26.CME on CME: [200] No security definition has been found for the request"
    );
    assert_eq!(
        fake_requests(&requests),
        [UNKNOWN_FUTURE_REQUESTS, UNKNOWN_FUTURE_REQUESTS].concat()
    );
}

struct LookupReplyGate {
    received: tokio::sync::oneshot::Sender<()>,
    reply: tokio::sync::oneshot::Receiver<()>,
}

impl LookupReplyGate {
    async fn wait(self) {
        self.received.send(()).unwrap();
        self.reply.await.unwrap();
    }
}

// Refuses each contract details request (209) and returns its contract ID, if supplied.
async fn serve_lookup_failures(
    listener: tokio::net::TcpListener,
    code: i32,
    mut gate: Option<LookupReplyGate>,
) -> Vec<Option<i32>> {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_varint_value, read_ib_frame,
    };

    let mut socket = accept_fake_tws(&listener).await;
    let mut requests = Vec::new();

    while let Some(frame) = read_ib_frame(&mut socket).await {
        if frame_message_id(&frame) == 209 {
            let mut pos = 5;
            let request_id = read_proto_varint(&frame, &mut pos) as i32;
            assert_eq!(frame[pos], 0x12);
            pos += 1;
            let len = read_proto_varint(&frame, &mut pos) as usize;
            let contract_id = (len > 0 && frame[pos] == 0x08)
                .then(|| proto_varint_value(&frame[pos + 1..pos + len]));
            requests.push(contract_id);

            if let Some(gate) = gate.take() {
                gate.wait().await;
            }
            socket
                .write_all(&error_frame(request_id, code, "Contract lookup failed"))
                .await
                .unwrap();
        }
    }
    requests
}

fn refused_contract() -> Contract {
    Contract {
        contract_id: 1_234,
        security_type: Some(SecurityType::Future),
        exchange: Exchange::from("CME"),
        ..Default::default()
    }
}

// A contract ID IB has no security definition for, as on a degraded link, is not requested
// again and stays unloadable until the refusal expires after 10 minutes
#[rstest]
#[tokio::test]
async fn test_load_reported_contracts_requests_refused_contract_id_after_it_expires() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_lookup_failures(listener, 200, None));
    let provider = default_provider();
    let contract = refused_contract();
    let timeout = Duration::from_secs(5);

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    provider
        .load_reported_contracts(&client, [&contract], timeout)
        .await;
    let unloadable_after_refusal = provider.contract_id_unloadable(contract.contract_id);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(590)).await;
    tokio::time::resume();
    provider
        .load_reported_contracts(&client, [&contract], timeout)
        .await;
    let unloadable_before_expiry = provider.contract_id_unloadable(contract.contract_id);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    let unloadable_after_expiry = provider.contract_id_unloadable(contract.contract_id);
    provider
        .load_reported_contracts(&client, [&contract], timeout)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert!(unloadable_after_refusal);
    assert!(unloadable_before_expiry);
    assert!(!unloadable_after_expiry);
    assert_eq!(requests, [Some(contract.contract_id); 2]);
}

// Answers each contract details request (209) with error 200 and, on `change`, reports TWS's
// link to IB lost (1100) and then restored with `restored`, or, for `None`, drops the connection
// and accepts the reconnect
async fn serve_refusals_then_link_change(
    listener: tokio::net::TcpListener,
    change: tokio::sync::oneshot::Receiver<()>,
    restored: Option<i32>,
) {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_varint_value, read_ib_frame,
    };

    let mut socket = accept_fake_tws(&listener).await;
    let mut change = Some(change);

    loop {
        let frame = tokio::select! {
            frame = read_ib_frame(&mut socket) => frame,
            Ok(()) = async { change.as_mut().unwrap().await }, if change.is_some() => {
                change = None;
                match restored {
                    Some(code) => {
                        for (code, message) in [
                            (1100, "Connectivity between IB and TWS has been lost."),
                            (code, "Connectivity between IB and TWS has been restored."),
                        ] {
                            socket.write_all(&error_frame(-1, code, message)).await.unwrap();
                        }
                    }
                    None => {
                        drop(socket);
                        socket = accept_fake_tws(&listener).await;
                    }
                }
                continue;
            }
        };
        let Some(frame) = frame else {
            return;
        };

        if frame_message_id(&frame) == 209 {
            let request_id = proto_varint_value(&frame[5..]);
            socket
                .write_all(&error_frame(
                    request_id,
                    200,
                    "No security definition has been found for the request",
                ))
                .await
                .unwrap();
        }
    }
}

// IB answers no security definition for valid contracts while TWS cannot reach it, so the
// refusals of instrument IDs and contract IDs are kept only for the transport session and epoch
// of ibapi's link state they were recorded under: after a 1101 or 1102, or a reconnect, the next
// lookup ignores them without any clearing
#[rstest]
#[case::data_lost(Some(1101))]
#[case::data_kept(Some(1102))]
#[case::reconnect(None)]
#[tokio::test]
async fn test_refusals_end_with_the_link_session_or_epoch(#[case] restored: Option<i32>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (change_tx, change_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_refusals_then_link_change(
        listener, change_rx, restored,
    ));
    let provider = default_provider();
    let contract = refused_contract();
    let instrument_id = InstrumentId::from("XXZ26.CME");
    let timeout = Duration::from_secs(5);
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();

    let first = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    let remembered = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    provider
        .load_reported_contracts(&client, [&contract], timeout)
        .await;
    let unloadable_before = provider.contract_id_unloadable(contract.contract_id);
    let key_before = (client.link_state().session, client.link_state().epoch);
    change_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while (client.link_state().session, client.link_state().epoch) == key_before
            || client.wait_connected().await.is_err()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the link state must change");
    let after = provider
        .load_with_return_async(&client, instrument_id, None)
        .await;
    let unloadable_after = provider.contract_id_unloadable(contract.contract_id);
    client.disconnect().await;
    server.await.unwrap();

    assert!(first.is_err());
    assert_eq!(
        format!("{:#}", remembered.unwrap_err()),
        "IB has no security definition for XXZ26.CME; retrying after 600s"
    );
    assert!(unloadable_before);
    assert!(!unloadable_after);
    assert_eq!(
        format!("{:#}", after.unwrap_err()),
        "Failed to fetch contract details for XXZ26.CME on CME: [200] No security definition has been found for the request"
    );
}

// Clearing the lookup failures, as at connect, makes a refused contract ID loadable and requested
// again
#[rstest]
#[tokio::test]
async fn test_clear_forgets_refused_contract_id() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_lookup_failures(listener, 200, None));
    let provider = default_provider();
    let contract = refused_contract();
    let timeout = Duration::from_secs(5);

    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    provider
        .load_reported_contracts(&client, [&contract], timeout)
        .await;
    let unloadable_after_refusal = provider.contract_id_unloadable(contract.contract_id);
    provider.clear_lookups_failed();
    let unloadable_after_clear = provider.contract_id_unloadable(contract.contract_id);
    provider
        .load_reported_contracts(&client, [&contract], timeout)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert!(unloadable_after_refusal);
    assert!(!unloadable_after_clear);
    assert_eq!(requests, [Some(contract.contract_id); 2]);
}

#[rstest]
#[case::refused(200, true)]
#[case::unsettled(322, false)]
#[tokio::test]
async fn test_load_reported_contracts_shares_failure(#[case] code: i32, #[case] refused: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (received, sent) = tokio::sync::oneshot::channel();
    let (allow_reply, reply) = tokio::sync::oneshot::channel();
    let gate = LookupReplyGate { received, reply };
    let server = tokio::spawn(serve_lookup_failures(listener, code, Some(gate)));
    let provider = default_provider();
    let contract = refused_contract();
    let timeout = Duration::from_secs(5);
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();

    let mut first = std::pin::pin!(provider.load_reported_contracts(&client, [&contract], timeout));
    tokio::select! {
        sent = sent => sent.unwrap(),
        () = &mut first => panic!("lookup ended before IB received the request"),
    }
    let mut second =
        std::pin::pin!(provider.load_reported_contracts(&client, [&contract], timeout));
    assert!(futures_util::poll!(&mut second).is_pending());
    allow_reply.send(()).unwrap();
    tokio::join!(first, second);

    provider
        .load_reported_contracts(&client, [&contract], timeout)
        .await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(requests, [Some(contract.contract_id)]);
    assert_eq!(
        provider.contract_id_unloadable(contract.contract_id),
        refused
    );
}

#[tokio::test]
async fn test_load_reported_contracts_rechecks_failure_mid_list() {
    let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first_address = first_listener.local_addr().unwrap();
    let (received, sent) = tokio::sync::oneshot::channel();
    let (allow_reply, reply) = tokio::sync::oneshot::channel();
    let gate = LookupReplyGate { received, reply };
    let first_server = tokio::spawn(serve_lookup_failures(first_listener, 200, Some(gate)));
    let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second_address = second_listener.local_addr().unwrap();
    let second_server = tokio::spawn(serve_lookup_failures(second_listener, 200, None));
    let provider = default_provider();
    let first_contract = refused_contract();
    let second_contract = Contract {
        contract_id: 1_235,
        ..first_contract.clone()
    };
    let timeout = Duration::from_secs(5);
    let first_client = ibapi::Client::connect(&first_address.to_string(), 7)
        .await
        .unwrap();
    let second_client = ibapi::Client::connect(&second_address.to_string(), 8)
        .await
        .unwrap();

    let mut batch = std::pin::pin!(provider.load_reported_contracts(
        &first_client,
        [&first_contract, &second_contract],
        timeout,
    ));
    tokio::select! {
        sent = sent => sent.unwrap(),
        () = &mut batch => panic!("batch ended before IB received its first request"),
    }
    provider
        .load_reported_contracts(&second_client, [&second_contract], timeout)
        .await;
    allow_reply.send(()).unwrap();
    batch.await;
    first_client.disconnect().await;
    second_client.disconnect().await;

    assert_eq!(
        first_server.await.unwrap(),
        [Some(first_contract.contract_id)]
    );
    assert_eq!(
        second_server.await.unwrap(),
        [Some(second_contract.contract_id)]
    );
    assert!(provider.contract_id_unloadable(second_contract.contract_id));
}

#[rstest]
#[case::refused(200, false)]
#[case::unsettled(322, false)]
#[case::cancelled(200, true)]
#[tokio::test]
async fn test_load_reported_contracts_drops_pre_clear_failure(
    #[case] code: i32,
    #[case] cancel_initializer: bool,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (received, sent) = tokio::sync::oneshot::channel();
    let (allow_reply, reply) = tokio::sync::oneshot::channel();
    let gate = LookupReplyGate { received, reply };
    let server = tokio::spawn(serve_lookup_failures(listener, code, Some(gate)));
    let fresh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fresh_address = fresh_listener.local_addr().unwrap();
    let fresh_code = if code == 200 { 322 } else { 200 };
    let fresh_server = tokio::spawn(serve_lookup_failures(fresh_listener, fresh_code, None));
    let provider = default_provider();
    let contract = refused_contract();
    let timeout = Duration::from_secs(5);
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let fresh_client = ibapi::Client::connect(&fresh_address.to_string(), 8)
        .await
        .unwrap();

    let mut before_clear =
        Box::pin(provider.load_reported_contracts(&client, [&contract], timeout));
    tokio::select! {
        sent = sent => sent.unwrap(),
        () = &mut before_clear => panic!("lookup ended before IB received the request"),
    }
    let mut waiter =
        std::pin::pin!(provider.load_reported_contracts(&client, [&contract], timeout));
    assert!(futures_util::poll!(&mut waiter).is_pending());
    provider.clear_lookups_failed();
    let original = if cancel_initializer {
        drop(before_clear);
        None
    } else {
        Some(before_clear)
    };
    provider
        .load_reported_contracts(&fresh_client, [&contract], timeout)
        .await;
    let fresh_failure = provider
        .lookups
        .lock()
        .contracts_failed
        .get(&contract.contract_id)
        .copied();
    allow_reply.send(()).unwrap();

    if let Some(original) = original {
        tokio::join!(original, waiter);
    } else {
        waiter.await;
    }
    let failure_after_old_reply = provider
        .lookups
        .lock()
        .contracts_failed
        .get(&contract.contract_id)
        .copied();

    client.disconnect().await;
    fresh_client.disconnect().await;
    let requests = server.await.unwrap();
    let fresh_requests = fresh_server.await.unwrap();

    assert_eq!(requests, [Some(contract.contract_id)]);
    assert_eq!(fresh_requests, [Some(contract.contract_id)]);
    assert_eq!(fresh_failure.map(|entry| entry.1), Some(fresh_code == 200));
    assert_eq!(failure_after_old_reply, fresh_failure);
}

#[rstest]
#[case::success_first(true)]
#[case::refusal_first(false)]
#[tokio::test]
async fn test_load_reported_contracts_loaded_id_takes_precedence(#[case] success_first: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (received, success_sent) = tokio::sync::oneshot::channel();
    let (allow_success, reply) = tokio::sync::oneshot::channel();
    let gate = LookupReplyGate { received, reply };
    let server = tokio::spawn(serve_aapl_contract_details(listener, 1, false, Some(gate)));
    let fresh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fresh_address = fresh_listener.local_addr().unwrap();
    let (received, refusal_sent) = tokio::sync::oneshot::channel();
    let (allow_refusal, reply) = tokio::sync::oneshot::channel();
    let gate = LookupReplyGate { received, reply };
    let fresh_server = tokio::spawn(serve_lookup_failures(fresh_listener, 200, Some(gate)));
    let provider = default_provider();
    let contract = Contract {
        contract_id: 265_598,
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        ..Default::default()
    };
    let timeout = Duration::from_secs(5);
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let fresh_client = ibapi::Client::connect(&fresh_address.to_string(), 8)
        .await
        .unwrap();

    let mut success =
        std::pin::pin!(provider.load_reported_contracts(&client, [&contract], timeout));
    tokio::select! {
        sent = success_sent => sent.unwrap(),
        () = &mut success => panic!("lookup ended before IB received the request"),
    }
    provider.clear_lookups_failed();
    let mut refusal =
        std::pin::pin!(provider.load_reported_contracts(&fresh_client, [&contract], timeout));
    tokio::select! {
        sent = refusal_sent => sent.unwrap(),
        () = &mut refusal => panic!("lookup ended before IB received the request"),
    }

    if success_first {
        allow_success.send(()).unwrap();
        success.await;
        allow_refusal.send(()).unwrap();
        refusal.await;
    } else {
        allow_refusal.send(()).unwrap();
        refusal.await;
        assert!(provider.contract_id_unloadable(contract.contract_id));
        allow_success.send(()).unwrap();
        success.await;
    }
    client.disconnect().await;
    fresh_client.disconnect().await;
    let requests = server.await.unwrap();
    let fresh_requests = fresh_server.await.unwrap();

    assert_eq!(requests, [(String::from("SMART"), String::new())]);
    assert_eq!(fresh_requests, [Some(contract.contract_id)]);
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    assert_eq!(
        provider.get_instrument_id_by_contract_id(contract.contract_id),
        Some(instrument_id)
    );
    assert_eq!(
        provider
            .find_by_contract_id(contract.contract_id)
            .map(|instrument| instrument.id()),
        Some(instrument_id)
    );
    assert!(!provider.contract_id_unloadable(contract.contract_id));
}

#[rstest]
#[case::refused(200)]
#[case::unsettled(322)]
#[tokio::test]
async fn test_fetch_contract_details_drops_pre_clear_failure(#[case] code: i32) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (received, sent) = tokio::sync::oneshot::channel();
    let (allow_reply, reply) = tokio::sync::oneshot::channel();
    let gate = LookupReplyGate { received, reply };
    let server = tokio::spawn(serve_lookup_failures(listener, code, Some(gate)));
    let provider = default_provider();
    let instrument_id = InstrumentId::from("ZZZQ.XNAS");
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();

    let lookup = provider.fetch_contract_details(&client, instrument_id, false, None);
    let mut before_clear = std::pin::pin!(tokio::time::timeout(Duration::from_secs(5), lookup));
    tokio::select! {
        sent = sent => sent.unwrap(),
        _ = &mut before_clear => panic!("lookup ended before IB received the request"),
    }
    provider.clear_lookups_failed();
    allow_reply.send(()).unwrap();
    let old_error = before_clear.await.unwrap().unwrap_err();
    let failure_after_clear = provider
        .lookups
        .lock()
        .instruments_failed
        .get(&instrument_id)
        .copied();

    let after_clear = provider.fetch_contract_details(&client, instrument_id, false, None);
    let fresh_error = tokio::time::timeout(Duration::from_secs(5), after_clear)
        .await
        .unwrap()
        .unwrap_err();
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(failure_after_clear, None);
    assert_eq!(requests, [None; 4]);
    assert_eq!(old_error.to_string(), fresh_error.to_string());
    assert_eq!(
        provider
            .lookups
            .lock()
            .instruments_failed
            .get(&instrument_id)
            .map(|entry| entry.1),
        Some(code == 200)
    );
}

fn create_contract_info(contract: &Contract, price_magnifier: Option<i32>) -> Params {
    let mut info = indexmap::IndexMap::from([(
        String::from("contract"),
        crate::common::contracts::contract_to_json_with_legs(contract),
    )]);

    if let Some(price_magnifier) = price_magnifier {
        info.insert(
            String::from("priceMagnifier"),
            serde_json::Value::from(price_magnifier),
        );
    }

    Params::new(info)
}

const PUT_LEGS: [(i32, u32); 2] = [(12_345, 155), (12_346, 160)];

fn put_symbol(strike: u32) -> String {
    format!("AAPL  270115P{:08}", strike * 1_000)
}

fn put_details(contract_id: i32, strike: u32) -> ibapi::contracts::ContractDetails {
    let mut details = opra_option_contract_details(Contract::default());
    details.contract.contract_id = contract_id;
    details.contract.strike = Some(f64::from(strike));
    details.contract.local_symbol = put_symbol(strike);
    details
}

// Restores both puts on `venue` as the Nautilus cache does: with an explicit underlying and
// their contract, but no contract details
fn restore_put_legs(
    provider: &InteractiveBrokersInstrumentProvider,
    venue: &str,
) -> Vec<(InstrumentId, i32, u32)> {
    PUT_LEGS
        .iter()
        .map(|&(contract_id, strike)| {
            let details = put_details(contract_id, strike);
            let leg_id = provider
                .instrument_id_from_contract(&details.contract, Venue::from(venue))
                .unwrap();

            let InstrumentAny::OptionContract(mut option) = provider
                .parse_contract_detail(&contract_details_row(details.clone()), leg_id)
                .unwrap()
            else {
                panic!("expected OptionContract");
            };
            option.underlying_instrument_id = Some(InstrumentId::from("AAPL.XNAS"));
            option.info = Some(create_contract_info(&details.contract, Some(1)));
            assert_eq!(provider.add_cached_instruments([option.into()]), 1);
            (leg_id, contract_id, strike)
        })
        .collect()
}

// IB's contract details for the request at `index` after the handshake: one row per
// contract ID and strike, made from the fixture's put, then their end
fn put_details_exchange(index: u8, rows: &[(i32, u32)]) -> crate::stubs::IbExchange {
    let mut exchange = constructed_option_chain_exchanges().remove(2);
    let end = exchange.responses.pop().unwrap();
    let fixture_row = exchange.responses.pop().unwrap();
    exchange.responses = rows
        .iter()
        .map(|&(contract_id, strike)| {
            // The fixture's contract ID 12345 is a two-byte varint and its strike a double
            let mut frame = fixture_row.clone();
            assert_eq!(frame[16..19], [0x08, 0xb9, 0x60]);
            assert!((128..16_384).contains(&contract_id));
            frame[17] = u8::try_from(contract_id & 0x7f).unwrap() | 0x80;
            frame[18] = u8::try_from(contract_id >> 7).unwrap();
            assert_eq!(frame[60], 0x29);
            frame[61..69].copy_from_slice(&f64::from(strike).to_le_bytes());
            let offset = frame
                .windows(21)
                .position(|bytes| bytes == b"AAPL  270115P00155000")
                .unwrap();
            frame[offset..offset + 21].copy_from_slice(put_symbol(strike).as_bytes());
            frame
        })
        .chain([end])
        .collect();

    // Each request takes the next request ID
    for frame in &mut exchange.responses {
        frame[9] = 0x80 + index;
    }

    exchange
}

fn constructed_option_chain_exchanges() -> Vec<crate::stubs::IbExchange> {
    serde_json::from_str(include_str!(
        "../../../../test_data/option_chain_responses_constructed.json"
    ))
    .unwrap()
}

fn put_details_replay(answers: &[Vec<(i32, u32)>]) -> Vec<crate::stubs::IbExchange> {
    let mut exchanges = constructed_option_chain_exchanges();
    exchanges.truncate(1);
    exchanges.extend(
        answers
            .iter()
            .zip(0..)
            .map(|(rows, index)| put_details_exchange(index, rows)),
    );
    exchanges
}

// Each leg's own row, in the order the spread build requests the legs
fn put_spread_answers(
    spread_id: InstrumentId,
    legs: &[(InstrumentId, i32, u32)],
) -> Vec<Vec<(i32, u32)>> {
    parse_spread_instrument_id_to_legs(&spread_id)
        .unwrap()
        .iter()
        .map(|(leg_id, _)| {
            let (_, contract_id, strike) = legs.iter().find(|leg| leg.0 == *leg_id).unwrap();
            vec![(*contract_id, *strike)]
        })
        .collect()
}

fn put_spread_id(legs: &[(InstrumentId, i32, u32)]) -> InstrumentId {
    create_spread_instrument_id(&[(legs[0].0, 1), (legs[1].0, -1)]).unwrap()
}

#[rstest]
#[tokio::test]
async fn test_recovers_uncorrelated_bag_under_remapped_legacy_legs() {
    let provider = default_provider();
    let legacy_legs = restore_put_legs(&provider, "XCBO");
    let legacy_id = put_spread_id(&legacy_legs);
    let mut spread = nautilus_model::instruments::stubs::option_spread();
    spread.id = legacy_id;
    provider.insert_test_instrument(spread.into(), 0, 1);

    let legs = restore_put_legs(&provider, "OPRA");
    let spread_id = put_spread_id(&legs);
    assert_eq!(provider.find(&spread_id), None);
    let contract = Contract {
        security_type: Some(SecurityType::Spread),
        combo_legs: legs
            .iter()
            .zip([
                ibapi::contracts::LegAction::Buy,
                ibapi::contracts::LegAction::Sell,
            ])
            .map(
                |(&(_, contract_id, _), action)| ibapi::contracts::ComboLeg {
                    contract_id,
                    action,
                    ratio: 1,
                    exchange: "SMART".into(),
                    ..Default::default()
                },
            )
            .collect(),
        ..Default::default()
    };
    let id = provider
        .spread_instrument_id_for_contract(&contract)
        .unwrap();
    assert_eq!(id, spread_id);
    let exchanges = put_details_replay(&put_spread_answers(spread_id, &legs));
    let loaded = crate::stubs::with_ib_replay(exchanges, async |client| {
        provider
            .fetch_spread_instrument(&client, id, false, None)
            .await
            .unwrap()
    })
    .await;
    assert!(loaded);
    assert_eq!(
        provider
            .resolve_instrument_id_for_contract(&contract, ContractSource::OrderEcho)
            .unwrap(),
        spread_id,
    );
    assert_eq!(
        provider
            .resolve_contract_for_instrument(spread_id)
            .unwrap()
            .combo_legs,
        contract.combo_legs,
    );
}

#[rstest]
#[case::alias_after_opra(&["OPRA", "XCBO"], &["OPRA"], "OPRA")]
#[case::smart_after_opra(&["OPRA", "SMART"], &["OPRA"], "OPRA")]
#[case::opra_after_alias(&["XCBO", "OPRA"], &["XCBO", "OPRA"], "XCBO")]
#[case::alias_alone(&["XCBO"], &["XCBO"], "XCBO")]
#[tokio::test]
async fn test_occ_option_listing_request_takes_only_an_unheld_contract_id(
    #[case] venues: &[&str],
    #[case] loaded_venues: &[&str],
    #[case] reported_venue: &str,
) {
    let provider = default_provider();
    let symbol = Symbol::from("AAPL  270115P00155000");
    let exchanges = put_details_replay(&vec![vec![PUT_LEGS[0]]; venues.len()]);
    crate::stubs::with_ib_replay(exchanges, async |client| {
        for venue in venues {
            let listing_id = InstrumentId::new(symbol, Venue::from(*venue));
            let result = provider
                .fetch_contract_details(&client, listing_id, false, None)
                .await;

            if loaded_venues.contains(venue) {
                result.unwrap();
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    format!(
                        "IB contract ID 12345 is held by {}, so {listing_id} is not loaded",
                        InstrumentId::new(symbol, Venue::from(venues[0]))
                    )
                );
            }
        }
    })
    .await;

    for venue in venues {
        let listing_id = InstrumentId::new(symbol, Venue::from(*venue));
        let listing = provider.find(&listing_id);
        assert_eq!(
            listing.is_some(),
            loaded_venues.contains(venue),
            "{listing_id}"
        );

        if let Some(listing) = listing {
            assert_eq!(
                listing
                    .info()
                    .and_then(|info| info.get_bool(OCC_LISTING_BY_ID)),
                (*venue != "OPRA").then_some(true),
            );
        }
    }

    assert_eq!(
        provider.get_instrument_id_by_contract_id(12_345),
        Some(InstrumentId::new(symbol, Venue::from(reported_venue)))
    );
}

#[rstest]
#[case::other_contract_only(vec![(12_346, 160)])]
#[case::other_contract_beside_requested(vec![(12_345, 155), (12_346, 160)])]
#[case::requested_option_under_two_contract_ids(vec![(12_345, 155), (12_346, 155)])]
#[tokio::test]
async fn test_occ_option_listing_request_answered_for_another_contract_fails(
    #[case] rows: Vec<(i32, u32)>,
) {
    let provider = default_provider();
    let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");

    let error = crate::stubs::with_ib_replay(put_details_replay(&[rows]), async |client| {
        provider
            .fetch_contract_details(&client, alias_id, false, None)
            .await
            .unwrap_err()
    })
    .await;

    assert_eq!(
        error.to_string(),
        format!("IB returned contract details not matching {alias_id}")
    );
    assert_eq!(provider.count(), 0);
    assert_eq!(provider.get_instrument_id_by_contract_id(12_345), None);
    assert_eq!(provider.get_instrument_id_by_contract_id(12_346), None);
}

#[tokio::test]
async fn test_occ_option_listing_request_refuses_incomplete_qualification() {
    let provider = default_provider();
    let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");
    let mut exchanges = put_details_replay(&[vec![(12_345, 155)]]);
    exchanges[1].responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());

    let error = crate::stubs::with_ib_replay(exchanges, async |client| {
        provider
            .load_instrument_with_failures(
                &client,
                alias_id,
                None,
                Some(HashMap::from([(
                    "exchange".to_string(),
                    "CBOE".to_string(),
                )])),
                Duration::from_secs(5),
            )
            .await
            .unwrap_err()
    })
    .await;

    assert_eq!(
        error.to_string(),
        format!("Failed to fetch contract details for {alias_id} on CBOE"),
    );
    assert!(provider.find(&alias_id).is_none());
    assert_eq!(provider.get_instrument_id_by_contract_id(12_345), None);
}

#[tokio::test]
async fn test_spread_build_refuses_held_leg_answered_with_another_contract() {
    let provider = default_provider();
    let legs = restore_put_legs(&provider, "XCBO");
    let spread_id = put_spread_id(&legs);
    let mut answers = put_spread_answers(spread_id, &legs);

    // IB answers the last leg requested with another contract ID
    let last_leg_id = parse_spread_instrument_id_to_legs(&spread_id).unwrap()[1].0;
    let held_contract_id = answers[1][0].0;
    answers[1][0].0 = 16_000;

    let error = crate::stubs::with_ib_replay(put_details_replay(&answers), async |client| {
        provider
            .fetch_spread_instrument(&client, spread_id, false, None)
            .await
            .unwrap_err()
    })
    .await;

    assert_eq!(
        format!("{error:#}"),
        format!(
            "Failed to load leg instrument: {last_leg_id}: IB answered {last_leg_id} with contract ID 16000, not its held contract ID {held_contract_id}"
        ),
    );
    assert!(provider.find(&spread_id).is_none());
    assert!(
        provider
            .instrument_id_to_ib_contract_details(&last_leg_id)
            .is_none()
    );
    assert_eq!(provider.get_instrument_id_by_contract_id(16_000), None);
}

#[rstest]
#[case::cached(false, Some(InstrumentId::from("AAPL.XNAS")))]
#[case::forced(true, None)]
#[tokio::test]
async fn test_spread_build_keeps_cached_leg_definition(
    #[case] force_instrument_update: bool,
    #[case] expected_underlying: Option<InstrumentId>,
) {
    let provider = default_provider();
    let legs = restore_put_legs(&provider, "XCBO");
    let spread_id = put_spread_id(&legs);
    let exchanges = put_details_replay(&put_spread_answers(spread_id, &legs));

    crate::stubs::with_ib_replay(exchanges, async |client| {
        let loaded = provider
            .fetch_spread_instrument(&client, spread_id, force_instrument_update, None)
            .await
            .unwrap();
        assert!(loaded);
    })
    .await;

    for (leg_id, contract_id, _) in legs {
        let InstrumentAny::OptionContract(option) = provider.find(&leg_id).unwrap() else {
            panic!("expected OptionContract");
        };

        assert_eq!(option.underlying_instrument_id, expected_underlying);
        assert_eq!(
            provider
                .instrument_id_to_ib_contract_details(&leg_id)
                .unwrap()
                .contract
                .contract_id,
            contract_id
        );
    }
}

// A leg restored without details while another listing of its contract holds the contract ID
#[rstest]
#[case::opra_leg_alias_holds("OPRA", "XCBO", false, true, true)]
#[case::alias_leg_opra_holds("XCBO", "OPRA", false, true, true)]
#[case::forced_alias_leg_opra_holds("XCBO", "OPRA", true, true, false)]
#[case::alias_leg_without_contract_opra_holds("XCBO", "OPRA", false, false, false)]
#[tokio::test]
async fn test_restored_leg_details_keep_the_contract_id_mapping(
    #[case] leg_venue: &str,
    #[case] owner_venue: &str,
    #[case] force_instrument_update: bool,
    #[case] leg_holds_contract: bool,
    #[case] position_covered: bool,
) {
    let provider = default_provider();
    let legs = restore_put_legs(&provider, leg_venue);
    let (leg_id, contract_id, _) = legs[0];
    let owner_id = InstrumentId::new(leg_id.symbol, Venue::from(owner_venue));
    provider.insert_test_instrument(create_test_instrument(owner_id), contract_id, 1);
    if !leg_holds_contract {
        provider.contracts.remove(&leg_id);
    }

    let spread_id = put_spread_id(&legs);
    let exchanges = put_details_replay(&put_spread_answers(spread_id, &legs));
    crate::stubs::with_ib_replay(exchanges, async |client| {
        let loaded = provider
            .fetch_spread_instrument(&client, spread_id, force_instrument_update, None)
            .await
            .unwrap();
        assert!(loaded);
    })
    .await;

    assert_eq!(
        provider.has_position_report_coverage(leg_id),
        position_covered
    );
    assert_eq!(
        provider.get_instrument_id_by_contract_id(contract_id),
        Some(owner_id)
    );
    assert_eq!(
        provider
            .instrument_id_to_ib_contract_details(&leg_id)
            .unwrap()
            .contract
            .contract_id,
        contract_id
    );
}

// An instrument as a data client publishes it or the Nautilus cache holds it, with its contract
fn received_instrument(instrument_id: InstrumentId, qualified_by_id: bool) -> InstrumentAny {
    let mut contract = opra_option_contract_details(Contract::default()).contract;
    if !is_canonical_occ_option_symbol(instrument_id.symbol.as_str()) {
        contract.security_type = Some(SecurityType::Stock);
    }
    let info = create_contract_info(&contract, Some(1));
    let mut info = (*info).clone();
    if qualified_by_id {
        info.insert(OCC_LISTING_BY_ID.to_string(), serde_json::Value::Bool(true));
    }

    let mut instrument = if is_canonical_occ_option_symbol(instrument_id.symbol.as_str()) {
        InstrumentAny::from(nautilus_model::instruments::stubs::option_contract_appl())
    } else {
        create_test_instrument(instrument_id)
    };

    match &mut instrument {
        InstrumentAny::OptionContract(option) => {
            option.id = instrument_id;
            option.info = Some(Params::new(info));
        }
        InstrumentAny::CurrencyPair(pair) => pair.info = Some(Params::new(info)),
        _ => unreachable!(),
    }
    instrument
}

// `owner` is how the OPRA listing came to hold the contract ID, if it does
#[rstest]
#[case::published_while_loaded(true, Some(true))]
#[case::seeded_while_loaded(false, Some(true))]
#[case::published_while_seeded(true, Some(false))]
#[case::published_unheld(true, None)]
fn test_received_occ_listing_takes_only_an_unheld_contract_id(
    #[case] published: bool,
    #[case] owner: Option<bool>,
) {
    let provider = default_provider();
    let details = opra_option_contract_details(Contract::default());
    let opra_id = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");

    match owner {
        Some(true) => {
            provider
                .process_contract_detail(&contract_details_row(details), Some(opra_id.venue), false)
                .unwrap();
        }
        Some(false) => {
            provider.add_cached_instruments([received_instrument(opra_id, false)]);
        }
        None => {}
    }

    let alias = received_instrument(alias_id, true);
    if published {
        provider.update_cached_instrument(alias);
    } else {
        provider.add_cached_instruments([alias]);
    }

    assert!(provider.find(&alias_id).is_some());
    assert_eq!(
        provider.get_instrument_id_by_contract_id(12_345),
        Some(if owner.is_some() { opra_id } else { alias_id })
    );
}

#[rstest]
fn test_occ_listing_seed_preserves_provenance_and_the_cached_definition() {
    let provider = default_provider();
    let details = opra_option_contract_details(Contract::default());
    let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");
    let owner_id = InstrumentId::new(alias_id.symbol, Venue::from("OPRA"));
    for id in [alias_id, owner_id] {
        provider
            .process_contract_detail(
                &contract_details_row(details.clone()),
                Some(id.venue),
                false,
            )
            .unwrap();
    }

    let InstrumentAny::OptionContract(mut alias) = provider.find(&alias_id).unwrap() else {
        panic!("expected option contract");
    };

    alias.underlying_instrument_id = Some(InstrumentId::from("AAPL.XNAS"));
    let mut incoming = InstrumentAny::from(alias);
    mark_occ_listing_by_id(&mut incoming);
    assert_eq!(provider.add_cached_instruments([incoming]), 0);

    let cached = provider.find(&alias_id).unwrap();
    assert!(is_occ_listing_loaded_by_id(&cached));

    let InstrumentAny::OptionContract(cached) = cached else {
        panic!("expected option contract");
    };

    assert_eq!(cached.underlying_instrument_id, None);
    assert_eq!(
        provider.get_instrument_id_by_contract_id(12_345),
        Some(owner_id)
    );
}

// Develop's latest write, for a received instrument that is not an OCC listing outside OPRA
#[rstest]
#[case::stock_listing("AAPL.NASDAQ", "AAPL.XNAS")]
#[case::opra_after_occ_listing("AAPL  270115P00155000.XCBO", "AAPL  270115P00155000.OPRA")]
#[case::occ_chain_listing("AAPL  270115P00155000.OPRA", "AAPL  270115P00155000.XCBO")]
fn test_received_instrument_takes_the_contract_id_as_the_latest_write(
    #[case] earlier: &str,
    #[case] later: &str,
) {
    let provider = default_provider();
    let (earlier, later) = (InstrumentId::from(earlier), InstrumentId::from(later));
    provider.add_cached_instruments([received_instrument(earlier, false)]);

    provider.update_cached_instrument(received_instrument(later, false));

    assert!(provider.find(&earlier).is_some());
    assert_eq!(
        provider.get_instrument_id_by_contract_id(12_345),
        Some(later)
    );
}

#[rstest]
#[tokio::test]
async fn test_spread_fresh_leg_qualifies_after_held_leg_deadline() {
    let provider = default_provider();
    let [(slow, _, _), (cached, _, _)] = restore_put_legs(&provider, "OPRA").try_into().unwrap();
    let cached_details = contract_details_row(put_details(12_346, 160));
    provider
        .process_contract_detail(&cached_details, Some(cached.venue), true)
        .unwrap();
    let fresh = InstrumentId::from("AAPL  270115P00165000.OPRA");
    let first = create_spread_instrument_id(&[(slow, 1), (cached, -1)]).unwrap();
    let second = create_spread_instrument_id(&[(cached, 1), (fresh, -1)]).unwrap();

    let mut exchanges = put_details_replay(&[vec![], vec![(12_347, 165)]]);
    exchanges[1].responses.clear();
    crate::stubs::with_ib_replay(exchanges, async |client| {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        provider
            .fetch_spread_instrument_before(&client, first, false, None, deadline)
            .await
            .unwrap_err();
        assert!(tokio::time::Instant::now() >= deadline);

        let loaded = provider
            .fetch_spread_instrument_before(&client, second, false, None, deadline)
            .await
            .unwrap();
        assert!(loaded);
    })
    .await;

    assert_eq!(provider.find(&first), None);
    assert_eq!(
        provider.get_instrument_id_by_contract_id(12_347),
        Some(fresh)
    );
    let bag = provider.resolve_contract_for_instrument(second).unwrap();
    let legs: Vec<_> = bag
        .combo_legs
        .iter()
        .map(|leg| (leg.contract_id, leg.ratio, leg.action))
        .collect();
    assert_eq!(
        legs,
        [
            (12_346, 1, ibapi::contracts::LegAction::Buy),
            (12_347, 1, ibapi::contracts::LegAction::Sell)
        ]
    );
}

// The race leaves the first owner in place, including when the ID lookup wins
#[rstest]
fn test_occ_option_listing_racing_an_opra_load_preserves_the_first_owner() {
    let details = contract_details_row(opra_option_contract_details(Contract::default()));
    let opra_id = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");

    for _ in 0..1_000 {
        let provider = default_provider();
        let barrier = std::sync::Barrier::new(2);

        let alias_loaded = std::thread::scope(|scope| {
            let alias = scope.spawn(|| {
                barrier.wait();
                provider
                    .process_contract_detail_with_qualification(
                        &details,
                        Some(alias_id.venue),
                        false,
                        true,
                    )
                    .is_ok()
            });

            barrier.wait();
            provider
                .process_contract_detail(&details, Some(opra_id.venue), false)
                .unwrap();
            alias.join().unwrap()
        });

        assert_eq!(
            provider.get_instrument_id_by_contract_id(12_345),
            Some(if alias_loaded { alias_id } else { opra_id }),
        );
        assert_eq!(provider.find(&alias_id).is_some(), alias_loaded);
    }
}

#[rstest]
#[case::same_owner(false, false)]
#[case::legacy_conflict(true, false)]
#[case::new_occ_conflict(true, true)]
fn test_startup_resolves_bag_from_spread_definition_in_nautilus_cache(
    #[case] conflicting_alias: bool,
    #[case] qualified_by_id: bool,
) {
    let provider = default_provider();
    let legs = restore_put_legs(&provider, "XCBO");
    let (long_leg, long_contract_id, _) = legs[0];
    let (_, short_contract_id, _) = legs[1];

    let owner = if conflicting_alias {
        InstrumentId::new(long_leg.symbol, Venue::from("OPRA"))
    } else {
        long_leg
    };

    if conflicting_alias {
        provider.insert_test_instrument(create_test_instrument(owner), long_contract_id, 1);
    }

    if qualified_by_id {
        mark_occ_listing_by_id(provider.instruments.get_mut(&long_leg).unwrap().value_mut());
    }

    let spread_id = put_spread_id(&legs);
    let contract = Contract {
        security_type: Some(SecurityType::Spread),
        combo_legs: [
            (long_contract_id, ibapi::contracts::LegAction::Buy),
            (short_contract_id, ibapi::contracts::LegAction::Sell),
        ]
        .into_iter()
        .map(|(contract_id, action)| ibapi::contracts::ComboLeg {
            contract_id,
            ratio: 1,
            action,
            exchange: "SMART".into(),
            ..Default::default()
        })
        .collect(),
        ..Default::default()
    };

    let mut spread = nautilus_model::instruments::stubs::option_spread();
    spread.id = spread_id;
    spread.info = Some(create_contract_info(&contract, None));

    let mut cache = Cache::default();
    cache.add_instrument(spread.into()).unwrap();
    assert_eq!(provider.seed_from_cache(&cache), 0);
    let resolved = provider.spread_instrument_id_with_cached_definitions(&contract, Some(&cache));

    if conflicting_alias {
        assert_eq!(
            resolved.unwrap_err().to_string(),
            format!(
                "Cannot reconcile IB BAG {spread_id}: {long_leg} has contract ID {long_contract_id}, reported under {owner}",
            ),
        );
    } else {
        assert_eq!(resolved.unwrap(), spread_id);
    }

    assert!(provider.find(&spread_id).is_none());
    assert_eq!(
        provider.get_instrument_id_by_contract_id(long_contract_id),
        Some(owner)
    );
}

#[rstest]
#[case::forex(Some(SecurityType::ForexPair), false)]
#[case::crypto(Some(SecurityType::Crypto), true)]
#[case::stock(Some(SecurityType::Stock), true)]
#[case::unknown_contract(None, true)]
fn test_position_report_coverage_excludes_forex(
    #[case] security_type: Option<SecurityType>,
    #[case] expected: bool,
) {
    let provider = default_provider();
    let instrument_id = InstrumentId::from("EUR/USD.IDEALPRO");

    if security_type.is_some() {
        provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id: 12_087_792,
                security_type,
                ..Default::default()
            },
        );
    }

    assert_eq!(
        provider.has_position_report_coverage(instrument_id),
        expected
    );
}

// Serves the ES continuous future with the futures ESH7 (501) and ESM7 (502). Each of `months`
// lists a put on both futures, expiring on `expiry`. The first request of `rejected_month` ends
// in error 200 after one row. Returns each request: the underlying's contract ID of an option
// chain request (278), and the security type, symbol, contract month, exchange, and currency of
// a contract details request (209)
async fn serve_es_option_chain(
    listener: tokio::net::TcpListener,
    expiry: String,
    months: [String; 2],
    rejected_month: Option<String>,
) -> Vec<String> {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_double_field,
        proto_frame, proto_varint_field, read_ib_frame,
    };

    let future = |contract_id: u64, sec_type: &str, local: &str| {
        let mut contract = Vec::new();
        proto_varint_field(&mut contract, 1, contract_id);
        proto_bytes_field(&mut contract, 2, b"ES");
        proto_bytes_field(&mut contract, 3, sec_type.as_bytes());
        proto_bytes_field(&mut contract, 4, b"20991217");
        proto_double_field(&mut contract, 7, 50.0);
        proto_bytes_field(&mut contract, 8, b"CME");
        proto_bytes_field(&mut contract, 10, b"USD");
        proto_bytes_field(&mut contract, 11, local.as_bytes());
        proto_bytes_field(&mut contract, 12, b"ES");
        let mut details = Vec::new();
        proto_bytes_field(&mut details, 2, b"0.25");
        proto_varint_field(&mut details, 5, 1);
        proto_bytes_field(&mut details, 19, b"ES");
        (contract, details)
    };
    let option = |contract_id: u64, underlying_id: u64, local: &str, strike: f64| {
        let mut contract = Vec::new();
        proto_varint_field(&mut contract, 1, contract_id);
        proto_bytes_field(&mut contract, 2, b"ES");
        proto_bytes_field(&mut contract, 3, b"FOP");
        proto_bytes_field(&mut contract, 4, expiry.as_bytes());
        proto_double_field(&mut contract, 5, strike);
        proto_bytes_field(&mut contract, 6, b"P");
        proto_double_field(&mut contract, 7, 50.0);
        proto_bytes_field(&mut contract, 8, b"CME");
        proto_bytes_field(&mut contract, 10, b"USD");
        proto_bytes_field(&mut contract, 11, local.as_bytes());
        proto_bytes_field(&mut contract, 12, b"ES");
        let mut details = Vec::new();
        proto_bytes_field(&mut details, 2, b"0.25");
        proto_varint_field(&mut details, 6, underlying_id);
        proto_bytes_field(&mut details, 19, b"ES");
        proto_bytes_field(&mut details, 20, b"FUT");
        proto_bytes_field(&mut details, 22, expiry.as_bytes());
        (contract, details)
    };

    let mut socket = accept_fake_tws(&listener).await;
    let mut requested = Vec::new();
    let mut rejected_month = rejected_month;

    while let Some(frame) = read_ib_frame(&mut socket).await {
        let message_id = frame_message_id(&frame);

        if message_id != 209 && message_id != 278 {
            continue;
        }
        let body = &frame[4..];
        let mut pos = 1;
        let request_id = read_proto_varint(body, &mut pos);
        let mut end = Vec::new();
        proto_varint_field(&mut end, 1, request_id);

        if message_id == 278 {
            let mut underlying_id = 0;

            while pos < body.len() {
                let key = read_proto_varint(body, &mut pos);
                if key & 7 == 2 {
                    let length = read_proto_varint(body, &mut pos) as usize;
                    pos += length;
                } else {
                    underlying_id = read_proto_varint(body, &mut pos);
                }
            }
            requested.push(format!("chain {underlying_id}"));
            socket.write_all(&proto_frame(276, &end)).await.unwrap();
            continue;
        }

        assert_eq!(body[pos], 0x12);
        pos += 1;
        let length = read_proto_varint(body, &mut pos) as usize;
        let fields = proto_string_fields(&body[pos..pos + length]);
        let field = |number| fields.get(&number).cloned().unwrap_or_default();
        let (sec_type, month) = (field(3), field(4));
        requested.push(format!(
            "{sec_type} {} {month} {} {}",
            field(2),
            field(8),
            field(10)
        ));

        let mut rows = match sec_type.as_str() {
            "CONTFUT" => vec![future(500, "CONTFUT", "ES")],
            "FUT" => vec![future(501, "FUT", "ESH7"), future(502, "FUT", "ESM7")],
            _ if month == months[0] => vec![
                option(601, 501, "ESH7 P5000", 5000.0),
                option(602, 502, "ESM7 P5000", 5000.0),
            ],
            _ if month == months[1] => vec![
                option(611, 501, "ESH7 P5100", 5100.0),
                option(612, 502, "ESM7 P5100", 5100.0),
            ],
            _ => panic!("unexpected {sec_type} request for month {month:?}"),
        };
        let last = if rejected_month.as_ref() == Some(&month) {
            rejected_month = None;
            rows.truncate(1);
            error_frame(request_id as i32, 200, "No security definition")
        } else {
            proto_frame(252, &end)
        };

        for (contract, details) in rows {
            let row = contract_data_frame(request_id, &contract, &details);
            socket.write_all(&row).await.unwrap();
        }
        socket.write_all(&last).await.unwrap();
    }
    requested
}

// Returns the contract ID of each loaded instrument, in load order. An instrument ID takes its
// futures year from the option's expiry date, which these tests set to today
fn contract_ids(
    provider: &InteractiveBrokersInstrumentProvider,
    instrument_ids: &[InstrumentId],
) -> Vec<i32> {
    instrument_ids
        .iter()
        .map(|id| {
            provider
                .instrument_id_to_ib_contract(id)
                .unwrap()
                .contract_id
        })
        .collect()
}

// Returns today's date and the two contract months an options window that ends today asks a
// futures chain for
fn es_option_window() -> (String, [String; 2]) {
    let today = Offset::UTC.to_datetime(Timestamp::now()).date();
    let next = today
        .first_of_month()
        .checked_add(Span::new().months(1))
        .unwrap();
    (
        today.strftime("%Y%m%d").to_string(),
        [today, next].map(|date| date.strftime("%Y%m").to_string()),
    )
}

fn es_continuous_future() -> Contract {
    parse_contract_with_legs(&serde_json::json!({
        "conId": 500, "secType": "CONTFUT", "symbol": "ES", "exchange": "CME", "currency": "USD",
    }))
    .unwrap()
}

#[rstest]
#[case::complete(false)]
#[case::rejected_first_month(true)]
#[tokio::test]
async fn test_startup_option_chain_downloads_each_list_once(#[case] rejected: bool) {
    let (expiry, months) = es_option_window();
    let rejected_month = rejected.then(|| months[0].clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_es_option_chain(
        listener,
        expiry,
        months.clone(),
        rejected_month,
    ));
    let provider = default_provider();
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let spec = serde_json::json!({"build_options_chain": true, "max_expiry_days": 0});

    let loaded = provider
        .load_contract_spec(&client, &es_continuous_future(), Some(&spec))
        .await
        .unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    let [first, second] = &months;
    let mut expected_requests = vec![
        "CONTFUT ES  CME USD".to_string(),
        "FUT ES  CME USD".to_string(),
        format!("FOP ES {first} CME USD"),
        format!("FOP ES {second} CME USD"),
    ];
    let loaded = contract_ids(&provider, &loaded);

    if rejected {
        // The future that asks again loads its put of the first month, and the other does not.
        // The order of the futures is not fixed
        expected_requests.push(format!("FOP ES {first} CME USD"));
        assert!(
            loaded == [611, 602, 612] || loaded == [601, 611, 612],
            "{loaded:?}"
        );
    } else {
        assert_eq!(loaded, [601, 611, 602, 612]);
    }
    assert_eq!(requests, expected_requests);
}

#[rstest]
#[case::complete(false)]
#[case::rejected_first_month(true)]
#[tokio::test]
async fn test_requested_option_chain_downloads_each_list_once(#[case] rejected: bool) {
    let (expiry, months) = es_option_window();
    let rejected_month = rejected.then(|| months[0].clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_es_option_chain(
        listener,
        expiry,
        months.clone(),
        rejected_month,
    ));
    let provider = default_provider();
    let client = ibapi::Client::connect(&address.to_string(), 7)
        .await
        .unwrap();
    let spec = serde_json::json!({"build_options_chain": true, "max_expiry_days": 0});

    let load = provider
        .load_contract_spec_with_failures(
            &client,
            &es_continuous_future(),
            Some(&spec),
            false,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    let [first, second] = &months;
    let mut expected_requests = vec![
        "CONTFUT ES  CME USD".to_string(),
        "FUT ES  CME USD".to_string(),
        "chain 501".to_string(),
        format!("FOP ES {first} CME USD"),
        format!("FOP ES {second} CME USD"),
        "chain 502".to_string(),
    ];

    if rejected {
        expected_requests.push(format!("FOP ES {first} CME USD"));
        assert_eq!(load.failures.len(), 1, "{load:?}");
        assert!(load.failures[0].contains(first.as_str()), "{load:?}");
    } else {
        assert!(load.failures.is_empty(), "{load:?}");
    }
    assert_eq!(
        contract_ids(&provider, &load.instrument_ids),
        [601, 611, 602, 612]
    );
    assert_eq!(requests, expected_requests);
}
