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

use rstest::rstest;

use super::*;
use crate::providers::instruments::tests::contract_details_row;

// AAPL.NASDAQ routes by SMART and AAPL.IEX and AAPL.ARCA to their exchanges, all under
// AAPL's one contract ID, whichever loaded last holding the contract ID mapping
#[rstest]
#[case::smart("SMART", "AAPL.NASDAQ")]
#[case::iex("IEX", "AAPL.IEX")]
#[case::arca("ARCA", "AAPL.ARCA")]
#[case::unrouted("", "AAPL.ARCA")]
fn test_stock_routed_to_exchange_resolves_by_contract_exchange(
    #[case] exchange: &str,
    #[case] expected: InstrumentId,
) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();

    for (instrument_id, route) in [
        ("AAPL.NASDAQ", "SMART"),
        ("AAPL.IEX", "IEX"),
        ("AAPL.ARCA", "ARCA"),
    ] {
        let instrument_id = InstrumentId::from(instrument_id);
        provider.insert_test_contract_id_mapping(265_598, instrument_id);
        provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id: 265_598,
                symbol: ibapi::contracts::Symbol::from("AAPL"),
                security_type: Some(SecurityType::Stock),
                exchange: Exchange::from(route),
                primary_exchange: Exchange::from("NASDAQ"),
                ..Default::default()
            },
        );
    }
    let contract = Contract {
        contract_id: 265_598,
        symbol: ibapi::contracts::Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from(exchange),
        ..Default::default()
    };

    let instrument_id = provider
        .resolve_instrument_id_for_contract(&contract, ContractSource::OrderEcho)
        .unwrap();

    assert_eq!(instrument_id, expected);
}

// An `exchange` order param routes an AAPL.NASDAQ order to IEX or an OPRA option to CBOE,
// and IB echoes that exchange with the contract ID of the instrument's contract
#[rstest]
#[case::stock_smart(265_598, SecurityType::Stock, "SMART", "AAPL.NASDAQ", true)]
#[case::stock_routed_to_loaded_venue(265_598, SecurityType::Stock, "IEX", "AAPL.NASDAQ", true)]
#[case::stock_on_its_venue(265_598, SecurityType::Stock, "IEX", "AAPL.IEX", true)]
#[case::option_routed(
    700_001,
    SecurityType::Option,
    "CBOE",
    "AAPL261218C00200000.OPRA",
    true
)]
#[case::other_contract(700_001, SecurityType::Option, "CBOE", "AAPL.NASDAQ", false)]
fn test_contract_identifies_instrument_by_contract_id(
    #[case] contract_id: i32,
    #[case] security_type: SecurityType,
    #[case] exchange: &str,
    #[case] instrument_id: InstrumentId,
    #[case] expected: bool,
) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();

    for (id, cached_id, cached_type, route) in [
        ("AAPL.NASDAQ", 265_598, SecurityType::Stock, "SMART"),
        ("AAPL.IEX", 265_598, SecurityType::Stock, "IEX"),
        (
            "AAPL261218C00200000.OPRA",
            700_001,
            SecurityType::Option,
            "SMART",
        ),
    ] {
        let id = InstrumentId::from(id);
        provider.insert_test_contract_id_mapping(cached_id, id);
        provider.insert_test_contract(
            id,
            Contract {
                contract_id: cached_id,
                symbol: ibapi::contracts::Symbol::from("AAPL"),
                security_type: Some(cached_type),
                exchange: Exchange::from(route),
                ..Default::default()
            },
        );
    }
    let contract = Contract {
        contract_id,
        symbol: ibapi::contracts::Symbol::from("AAPL"),
        security_type: Some(security_type),
        exchange: Exchange::from(exchange),
        ..Default::default()
    };

    let identifies = provider
        .contract_identifies_instrument(&contract, instrument_id, ContractSource::OrderEcho)
        .unwrap();

    assert_eq!(identifies, expected);
}

fn insert_test_exchange_contract(
    provider: &InteractiveBrokersInstrumentProvider,
    instrument_id: &str,
    exchange: &str,
) {
    provider.contracts.insert(
        InstrumentId::from(instrument_id),
        Contract {
            exchange: Exchange::from(exchange),
            ..Default::default()
        },
    );
}

#[rstest]
#[case::exchange_loaded_under_mic(&[("ESH27.XCME", "CME")], "XCME")]
#[case::other_exchange_loaded(&[("ZCH27.XCBT", "CBOT")], "CME")]
#[case::exchange_loaded_under_two_venues(&[("ESH27.XCME", "CME"), ("NQH27.GLBX", "CME")], "CME")]
#[case::nothing_loaded(&[], "CME")]
fn test_determine_venue_reuses_venue_of_loaded_exchange(
    #[case] loaded: &[(&str, &str)],
    #[case] expected: &str,
) {
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            convert_exchange_to_mic_venue: false,
            ..Default::default()
        })
        .unwrap();

    for (instrument_id, exchange) in loaded {
        insert_test_exchange_contract(&provider, instrument_id, exchange);
    }
    let contract = Contract {
        symbol: ibapi::contracts::Symbol::from("ES"),
        security_type: Some(SecurityType::Future),
        exchange: Exchange::from("CME"),
        local_symbol: "ESZ6".to_string(),
        ..Default::default()
    };

    assert_eq!(
        provider.determine_venue(&contract, None).unwrap().as_str(),
        expected
    );
}

#[rstest]
fn test_determine_venue_symbol_mapping_wins_over_loaded_exchange_venue() {
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            symbol_to_mic_venue: HashMap::from([("ES".to_string(), "GLBX".to_string())]),
            ..Default::default()
        })
        .unwrap();
    insert_test_exchange_contract(&provider, "NQH27.XCME", "CME");
    let contract = Contract {
        symbol: ibapi::contracts::Symbol::from("ES"),
        security_type: Some(SecurityType::Future),
        exchange: Exchange::from("CME"),
        ..Default::default()
    };

    assert_eq!(
        provider.determine_venue(&contract, None).unwrap().as_str(),
        "GLBX"
    );
}

// The contract details of a US Treasury bond carry an empty exchange, which names no venue: the
// venue is none, and loading the details fails with an error instead of panicking
#[rstest]
fn test_contract_without_exchange_has_no_venue() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let details = ibapi::contracts::ContractDetails {
        contract: Contract {
            contract_id: 598_796_519,
            symbol: ibapi::contracts::Symbol::from("912810TM0"),
            security_type: Some(SecurityType::Bond),
            exchange: Exchange::from(""),
            ..Default::default()
        },
        ..Default::default()
    };

    let venue = provider.determine_venue(&details.contract, Some(&details));
    let loaded =
        provider.process_contract_details(vec![contract_details_row(details)], None, false, false);

    assert_eq!(venue, None);
    assert!(loaded.is_empty());
}
