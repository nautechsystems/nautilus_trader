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

//! Tests for Interactive Brokers instrument provider.

use std::collections::HashMap;

use ibapi::contracts::{
    ComboLeg, ComboLegOpenClose, Contract, Currency, Exchange, LegAction, SecurityType, Symbol,
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    enums::AssetClass,
    identifiers::{InstrumentId, Symbol as NautilusSymbol, Venue},
    instruments::{
        Instrument, InstrumentAny, OptionSpread,
        stubs::{audusd_sim, equity_aapl, futures_contract_es, gbpusd_sim},
    },
    types::{Currency as ModelCurrency, Price, Quantity},
};
use rstest::rstest;
use ustr::Ustr;

use crate::{
    common::{
        spreads::{
            create_spread_instrument_id, is_spread_instrument_id,
            parse_spread_instrument_id_to_legs,
        },
        symbology::{Symbology, exchange_to_mic_venue},
    },
    config::{InteractiveBrokersInstrumentProviderConfig, SymbologyMethod},
    providers::instruments::{ContractSource, InteractiveBrokersInstrumentProvider},
};

fn create_test_provider() -> InteractiveBrokersInstrumentProvider {
    let config = InteractiveBrokersInstrumentProviderConfig::default();
    InteractiveBrokersInstrumentProvider::new(config).unwrap()
}

fn create_test_option_spread(instrument_id: InstrumentId) -> OptionSpread {
    OptionSpread::builder()
        .instrument_id(instrument_id)
        .raw_symbol(NautilusSymbol::from(instrument_id.symbol.as_str()))
        .asset_class(AssetClass::Equity)
        .exchange(Ustr::from("XNAS"))
        .underlying(Ustr::from("SPY"))
        .strategy_type(Ustr::from("SPY"))
        .activation_ns(UnixNanos::default())
        .expiration_ns(UnixNanos::default())
        .currency(ModelCurrency::USD())
        .price_precision(2)
        .price_increment(Price::from("0.01"))
        .multiplier(Quantity::from(1))
        .lot_size(Quantity::from(1))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
}

// Note: Tests for load_async, load_with_return_async, load_ids_async, and load_ids_with_return_async
// require a mock IB client with stubbed contract details responses.
// These tests should be added when rust-ibapi stubbing capabilities are available.
// For now, we test the methods that don't require IB client interaction.

#[rstest]
fn test_get_instrument_id_by_contract_id() {
    let provider = create_test_provider();
    let contract_id = 265_598;

    // Before loading, should return None
    assert!(
        provider
            .get_instrument_id_by_contract_id(contract_id)
            .is_none()
    );
}

#[rstest]
fn test_resolve_instrument_id_for_contract_uses_cached_contract_id() {
    let provider = create_test_provider();
    let instrument = equity_aapl();
    let expected_id = instrument.id();
    provider.insert_test_instrument(InstrumentAny::from(instrument), 265_598, 1);

    let contract = Contract {
        contract_id: 265_598,
        symbol: Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let instrument_id = provider
        .resolve_instrument_id_for_contract(&contract, ContractSource::OrderEcho)
        .unwrap();

    assert_eq!(instrument_id, expected_id);
}

#[rstest]
fn test_resolve_instrument_id_for_contract_reuses_cached_stock_venue() {
    let provider = create_test_provider();
    let instrument = equity_aapl();
    let expected_id = instrument.id();
    provider.insert_test_instrument(InstrumentAny::from(instrument), 265_598, 1);

    let contract = Contract {
        contract_id: 0,
        symbol: Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let instrument_id = provider
        .resolve_instrument_id_for_contract(&contract, ContractSource::OrderEcho)
        .unwrap();

    assert_eq!(instrument_id, expected_id);
}

#[rstest]
fn test_resolve_instrument_id_for_bag_contract_uses_cached_combo_legs() {
    let provider = create_test_provider();
    let long_leg = InstrumentId::from("SPY C400.OPRA");
    let short_leg = InstrumentId::from("SPY C410.OPRA");
    let expected_id = create_spread_instrument_id(&[(long_leg, 1), (short_leg, -1)]).unwrap();
    let spread = create_test_option_spread(expected_id);
    provider.insert_test_instrument(InstrumentAny::from(spread), 9000, 1);
    provider.insert_test_contract_id_mapping(1001, long_leg);
    provider.insert_test_contract_id_mapping(1002, short_leg);

    let contract = Contract {
        contract_id: 0,
        symbol: Symbol::from("SPY"),
        security_type: Some(SecurityType::Spread),
        exchange: Exchange::from("SMART"),
        currency: Currency::from("USD"),
        combo_legs: vec![
            ComboLeg {
                contract_id: 1001,
                ratio: 1,
                action: LegAction::Buy,
                exchange: String::from("SMART"),
                open_close: ComboLegOpenClose::Same,
                short_sale_slot: ibapi::orders::ShortSaleSlot::None,
                exempt_code: 0,
            },
            ComboLeg {
                contract_id: 1002,
                ratio: 1,
                action: LegAction::Sell,
                exchange: String::from("SMART"),
                open_close: ComboLegOpenClose::Same,
                short_sale_slot: ibapi::orders::ShortSaleSlot::None,
                exempt_code: 0,
            },
        ],
        ..Default::default()
    };

    let instrument_id = provider
        .resolve_instrument_id_for_contract(&contract, ContractSource::OrderEcho)
        .unwrap();

    assert_eq!(instrument_id, expected_id);
}

// TWS echoes the same placeholder contract ID for every SMART combo, so the legs tell two
// spreads apart even when an earlier session mapped that ID to one of them
#[rstest]
fn test_resolve_instrument_id_for_bag_contracts_sharing_contract_id_uses_legs() {
    let provider = create_test_provider();
    let legs = [
        (1001, InstrumentId::from("SPY C400.OPRA")),
        (1002, InstrumentId::from("SPY C410.OPRA")),
        (1003, InstrumentId::from("SPY C420.OPRA")),
    ];

    for (contract_id, instrument_id) in legs {
        provider.insert_test_contract_id_mapping(contract_id, instrument_id);
    }
    let first_id = create_spread_instrument_id(&[(legs[0].1, 1), (legs[1].1, -1)]).unwrap();
    let second_id = create_spread_instrument_id(&[(legs[1].1, 1), (legs[2].1, -1)]).unwrap();
    for spread_id in [first_id, second_id] {
        provider.insert_test_instrument(
            InstrumentAny::from(create_test_option_spread(spread_id)),
            1,
            1,
        );
    }
    provider.insert_test_contract_id_mapping(28_812_380, first_id);
    let bag = |long: i32, short: i32| Contract {
        contract_id: 28_812_380,
        symbol: Symbol::from("SPY"),
        security_type: Some(SecurityType::Spread),
        exchange: Exchange::from("SMART"),
        currency: Currency::from("USD"),
        combo_legs: [(long, LegAction::Buy), (short, LegAction::Sell)]
            .into_iter()
            .map(|(contract_id, action)| ComboLeg {
                contract_id,
                ratio: 1,
                action,
                exchange: String::from("SMART"),
                open_close: ComboLegOpenClose::Same,
                short_sale_slot: ibapi::orders::ShortSaleSlot::None,
                exempt_code: 0,
            })
            .collect(),
        ..Default::default()
    };

    let first = provider
        .resolve_instrument_id_for_contract(&bag(1001, 1002), ContractSource::OrderEcho)
        .unwrap();
    let second = provider
        .resolve_instrument_id_for_contract(&bag(1002, 1003), ContractSource::OrderEcho)
        .unwrap();

    assert_eq!((first, second), (first_id, second_id));
}

#[rstest]
fn test_instrument_id_to_ib_contract_details() {
    let provider = create_test_provider();
    let instrument_id = InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("NASDAQ"));

    // Before loading, should return None
    assert!(
        provider
            .instrument_id_to_ib_contract_details(&instrument_id)
            .is_none()
    );
}

#[rstest]
fn test_find_all_returns_only_requested_cached_instruments() {
    let provider = create_test_provider();
    let audusd = audusd_sim();
    let gbpusd = gbpusd_sim();
    let aapl = equity_aapl();
    let audusd_id = audusd.id();
    let gbpusd_id = gbpusd.id();
    let aapl_id = aapl.id();
    let missing_id = InstrumentId::from("MSFT.NASDAQ");

    provider.insert_test_instrument(InstrumentAny::from(audusd), 1, 1);
    provider.insert_test_instrument(InstrumentAny::from(gbpusd), 2, 1);
    provider.insert_test_instrument(InstrumentAny::from(aapl), 3, 1);

    let instruments = provider.find_all(&[gbpusd_id, missing_id]);
    let instrument_ids: Vec<InstrumentId> = instruments.iter().map(Instrument::id).collect();

    assert_eq!(instrument_ids, vec![gbpusd_id]);
    assert_eq!(provider.count(), 3);
    assert!(provider.find(&audusd_id).is_some());
    assert!(provider.find(&aapl_id).is_some());
}

#[rstest]
fn test_determine_venue() {
    let provider = create_test_provider();

    let contract = Contract {
        contract_id: 0,
        symbol: Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from("NASDAQ"),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let venue = provider.determine_venue(&contract, None).unwrap();
    // Should use the MIC of primaryExchange when exchange is SMART
    assert_eq!(venue.as_str(), "XNAS");
}

#[rstest]
#[case::exchange_venue(false)]
#[case::mic_venue(true)]
fn test_determine_venue_takes_opra_for_smart_us_option(
    #[case] convert_exchange_to_mic_venue: bool,
) {
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            convert_exchange_to_mic_venue,
            ..Default::default()
        })
        .unwrap();
    let details = ibapi::contracts::ContractDetails {
        contract: Contract {
            contract_id: 692_808_279,
            symbol: Symbol::from("AAPL"),
            security_type: Some(SecurityType::Option),
            exchange: Exchange::from("SMART"),
            currency: Currency::from("USD"),
            local_symbol: "AAPL  261218C00350000".to_string(),
            ..Default::default()
        },
        valid_exchanges: vec!["SMART".to_string(), "AMEX".to_string(), "CBOE".to_string()],
        ..Default::default()
    };

    let venue = provider
        .determine_venue(&details.contract, Some(&details))
        .unwrap();

    assert_eq!(venue.as_str(), "OPRA");
}

#[rstest]
fn test_determine_venue_with_direct_exchange() {
    let provider = create_test_provider();

    let contract = Contract {
        contract_id: 0,
        symbol: Symbol::from("SPY"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("ARCA"),
        primary_exchange: Exchange::default(),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let venue = provider.determine_venue(&contract, None).unwrap();
    // Should use the MIC of the exchange when not SMART
    assert_eq!(venue.as_str(), "ARCX");
}

// Contract details of a stock requested on an exchange other than its listing, such as AAPL on
// ARCA, name that exchange, so the ID routes there again rather than taking the listing's ID
// with a contract that routes elsewhere; a cached ID on the listing's MIC does not change that
#[rstest]
#[case::exchange_venue(false, "ARCA")]
#[case::mic_venue(true, "ARCX")]
fn test_determine_stock_venue_takes_direct_exchange_over_primary_exchange(
    #[case] convert_exchange_to_mic_venue: bool,
    #[case] expected: &str,
) {
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            convert_exchange_to_mic_venue,
            ..Default::default()
        })
        .unwrap();
    provider.insert_test_instrument(InstrumentAny::from(equity_aapl()), 265_598, 1);
    let contract = Contract {
        contract_id: 265_598,
        symbol: Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("ARCA"),
        primary_exchange: Exchange::from("NASDAQ"),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let venue = provider.determine_venue(&contract, None).unwrap();

    assert_eq!(venue.as_str(), expected);
}

#[rstest]
fn test_determine_stock_smart_venue_reuses_cached_symbol_venue() {
    let provider = create_test_provider();
    provider.insert_test_instrument(InstrumentAny::from(equity_aapl()), 265_598, 1);

    let contract = Contract {
        contract_id: 0,
        symbol: Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::default(),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let venue = provider.determine_venue(&contract, None).unwrap();

    assert_eq!(venue.as_str(), "XNAS");
}

// A stock contract without a primary exchange takes a cached venue only from equities of its
// symbol that share one venue: not from a continuous future such as ES.CME against the
// Eversource stock ES, and not from AAPL.XNAS and AAPL.IEX at once. SMART, the order router,
// is no venue either, so the contract has none
#[rstest]
#[case::future_of_same_symbol("ES", &["ES.CME"])]
#[case::equities_on_two_venues("AAPL", &["AAPL.XNAS", "AAPL.IEX"])]
fn test_determine_stock_smart_venue_ignores_unusable_cached_symbol_venue(
    #[case] symbol: &str,
    #[case] cached_ids: &[&str],
) {
    let provider = create_test_provider();

    for (contract_id, cached_id) in (1..).zip(cached_ids) {
        let instrument_id = InstrumentId::from(*cached_id);
        let instrument = if instrument_id.venue.as_str() == "CME" {
            let mut future = futures_contract_es(None, None);
            future.id = instrument_id;
            InstrumentAny::from(future)
        } else {
            let mut equity = equity_aapl();
            equity.id = instrument_id;
            InstrumentAny::from(equity)
        };
        provider.insert_test_instrument(instrument, contract_id, 1);
    }
    let contract = Contract {
        contract_id: 0,
        symbol: Symbol::from(symbol),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::default(),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let venue = provider.determine_venue(&contract, None);

    assert_eq!(venue, None);
}

#[rstest]
fn test_determine_stock_venue_uses_symbol_to_mic_venue() {
    let config = InteractiveBrokersInstrumentProviderConfig {
        symbol_to_mic_venue: HashMap::from([("AAPL".to_string(), "EQUS".to_string())]),
        convert_exchange_to_mic_venue: true,
        ..Default::default()
    };

    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();

    let mapped = Contract {
        contract_id: 0,
        symbol: Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from("NASDAQ"),
        currency: Currency::from("USD"),
        ..Default::default()
    };
    let unmapped = Contract {
        symbol: Symbol::from("MSFT"),
        ..mapped.clone()
    };

    assert_eq!(
        provider.determine_venue(&mapped, None).unwrap().as_str(),
        "EQUS"
    );
    assert_eq!(
        provider.determine_venue(&unmapped, None).unwrap().as_str(),
        "XNAS"
    );
}

#[rstest]
fn test_determine_stock_venue_symbol_mapping_wins_over_cached_venue() {
    let config = InteractiveBrokersInstrumentProviderConfig {
        symbol_to_mic_venue: HashMap::from([("AAPL".to_string(), "EQUS".to_string())]),
        ..Default::default()
    };

    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    provider.insert_test_instrument(InstrumentAny::from(equity_aapl()), 265_598, 1);

    let contract = Contract {
        contract_id: 0,
        symbol: Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::default(),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    assert_eq!(
        provider.determine_venue(&contract, None).unwrap().as_str(),
        "EQUS"
    );
}

#[rstest]
fn test_get_price_magnifier_defaults_zero_to_one() {
    let provider = create_test_provider();
    let instrument = equity_aapl();
    let instrument_id = instrument.id();

    provider.insert_test_instrument(InstrumentAny::from(instrument), 265_598, 0);

    assert_eq!(provider.get_price_magnifier(&instrument_id), 1);
}

#[rstest]
fn test_force_instrument_update_caching() {
    // Test that force_instrument_update parameter affects caching behavior
    // This is tested indirectly through the load methods
    // The actual caching logic is in fetch_contract_details
    let provider = create_test_provider();
    let instrument_id = InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("NASDAQ"));

    // Initially, instrument should not be cached
    assert!(provider.find(&instrument_id).is_none());
}

#[rstest]
fn test_is_spread_instrument_id() {
    // Test spread instrument ID detection
    let spread_id = InstrumentId::new(
        NautilusSymbol::from("(1)AAPL___((2))MSFT"),
        Venue::from("NASDAQ"),
    );
    assert!(is_spread_instrument_id(&spread_id));

    // Test non-spread instrument ID
    let regular_id = InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("NASDAQ"));
    assert!(!is_spread_instrument_id(&regular_id));
}

#[rstest]
fn test_parse_spread_instrument_id_to_legs() {
    let leg_tuples = [
        (
            InstrumentId::new(NautilusSymbol::from("MSFT"), Venue::from("NASDAQ")),
            -2,
        ),
        (
            InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("NASDAQ")),
            1,
        ),
    ];
    let spread_id = create_spread_instrument_id(&leg_tuples).unwrap();

    assert_eq!(spread_id.symbol.as_str(), "(1)AAPL___((2))MSFT");

    let result = parse_spread_instrument_id_to_legs(&spread_id);
    assert!(result.is_ok());

    let legs = result.unwrap();
    assert_eq!(legs.len(), 2);

    // Check first leg (positive ratio)
    assert_eq!(legs[0].0.symbol.as_str(), "AAPL");
    assert_eq!(legs[0].1, 1);

    // Check second leg (negative ratio)
    assert_eq!(legs[1].0.symbol.as_str(), "MSFT");
    assert_eq!(legs[1].1, -2);
}

#[rstest]
fn test_share_class_space_names_stock_with_space_both_ways() {
    let config = InteractiveBrokersInstrumentProviderConfig {
        symbol_to_mic_venue: HashMap::from([("BRK".to_string(), "EQUS".to_string())]),
        ..Default::default()
    };
    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    let contract = Contract {
        contract_id: 0,
        symbol: Symbol::from("BRK B"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from("NYSE"),
        currency: Currency::from("USD"),
        local_symbol: "BRK B".to_string(),
        ..Default::default()
    };

    let instrument_id = provider
        .resolve_instrument_id_for_contract(&contract, ContractSource::OrderEcho)
        .unwrap();
    let outbound = provider
        .resolve_contract_for_instrument(instrument_id)
        .unwrap();

    assert_eq!(instrument_id, InstrumentId::from("BRK B.EQUS"));
    assert_eq!(outbound.symbol.as_str(), "BRK B");
    assert_eq!(outbound.security_type, Some(SecurityType::Stock));
}

// Every contract-to-ID path gives a contract on SMART the venue of its market, or no ID when IB
// names none: never SMART, which only routes orders. Valid exchanges do not name a stock's
// primary listing, and a bond IB lists on SMART alone names no market
#[rstest]
#[case::stock(SecurityType::Stock, "USD", "NASDAQ", None)]
#[case::us_option(SecurityType::Option, "USD", "AMEX", Some("OPRA"))]
#[case::non_us_option(SecurityType::Option, "EUR", "EUREX", Some("EUREX"))]
#[case::future(SecurityType::Future, "USD", "CME", Some("CME"))]
#[case::futures_option(SecurityType::FuturesOption, "USD", "CME", Some("CME"))]
#[case::index(SecurityType::Index, "USD", "CBOE", Some("CBOE"))]
#[case::bond(SecurityType::Bond, "USD", "", None)]
#[case::warrant(SecurityType::Warrant, "EUR", "FWB", Some("FWB"))]
#[case::fund(SecurityType::MutualFund, "USD", "FUNDSERV", Some("FUNDSERV"))]
#[case::continuous_future(SecurityType::ContinuousFuture, "USD", "CME", Some("CME"))]
#[case::cfd(SecurityType::CFD, "USD", "", Some("IBCFD"))]
#[case::commodity(SecurityType::Commodity, "USD", "", Some("IBCMDTY"))]
fn test_smart_contract_never_gets_smart_venue(
    #[case] security_type: SecurityType,
    #[case] currency: &str,
    #[case] listing_exchange: &str,
    #[case] expected: Option<&str>,
    #[values(SymbologyMethod::Simplified, SymbologyMethod::Raw)] method: SymbologyMethod,
    #[values(false, true)] convert_exchange_to_mic_venue: bool,
) {
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            symbology_method: method,
            convert_exchange_to_mic_venue,
            ..Default::default()
        })
        .unwrap();
    let contract = Contract {
        contract_id: 1_234,
        symbol: Symbol::from("XYZ"),
        security_type: Some(security_type),
        exchange: Exchange::from("SMART"),
        currency: Currency::from(currency),
        local_symbol: "XYZ".to_string(),
        last_trade_date_or_contract_month: "20261218".parse().ok(),
        ..Default::default()
    };
    let mut valid_exchanges = vec!["SMART".to_string()];
    if !listing_exchange.is_empty() {
        valid_exchanges.push(listing_exchange.to_string());
    }
    let details = ibapi::contracts::ContractDetails {
        contract: contract.clone(),
        valid_exchanges,
        ..Default::default()
    };
    let listed = Contract {
        primary_exchange: Exchange::from(listing_exchange),
        ..contract.clone()
    };

    let with_details = provider
        .determine_venue(&contract, Some(&details))
        .and_then(|venue| provider.instrument_id_from_contract(&contract, venue).ok())
        .map(|id| id.venue);
    let with_primary = provider
        .resolve_instrument_id_for_contract(&listed, ContractSource::OrderEcho)
        .ok()
        .map(|id| id.venue);
    let without_listing = provider
        .resolve_instrument_id_for_contract(&contract, ContractSource::OrderEcho)
        .ok()
        .map(|id| id.venue);
    let symbology = Symbology::new(method);
    let symbology_default = symbology
        .instrument_id(&contract, None)
        .ok()
        .map(|id| id.venue);
    let symbology_listed = symbology
        .instrument_id(&listed, None)
        .ok()
        .map(|id| id.venue);

    let expected = expected.map(|exchange| {
        let venue = if convert_exchange_to_mic_venue {
            exchange_to_mic_venue(exchange).unwrap_or_else(|| exchange.to_string())
        } else {
            exchange.to_string()
        };
        Venue::from(venue.as_str())
    });
    assert_eq!(with_details, expected);

    for venue in [
        with_primary,
        without_listing,
        symbology_default,
        symbology_listed,
    ]
    .into_iter()
    .flatten()
    {
        assert_ne!(venue.as_str(), "SMART");
    }
}

const AAPL_OPTION_ID: i32 = 692_808_279;
const SAP_ADR_ID: i32 = 7_490;

// The contract details paper TWS answers by contract ID: AAPL stock routed by SMART and listed
// on NASDAQ, an AAPL option routed by SMART, and the SAP ADR listed on NYSE
fn listed_contract(contract_id: i32) -> Vec<u8> {
    use crate::stubs::{proto_bytes_field, proto_double_field, proto_varint_field};

    let mut contract = Vec::new();
    proto_varint_field(&mut contract, 1, contract_id as u64);
    match contract_id {
        265_598 => {
            proto_bytes_field(&mut contract, 2, b"AAPL");
            proto_bytes_field(&mut contract, 3, b"STK");
            proto_bytes_field(&mut contract, 8, b"SMART");
            proto_bytes_field(&mut contract, 9, b"NASDAQ");
            proto_bytes_field(&mut contract, 10, b"USD");
            proto_bytes_field(&mut contract, 11, b"AAPL");
            proto_bytes_field(&mut contract, 12, b"NMS");
        }
        AAPL_OPTION_ID => {
            proto_bytes_field(&mut contract, 2, b"AAPL");
            proto_bytes_field(&mut contract, 3, b"OPT");
            proto_bytes_field(&mut contract, 4, b"20261218");
            proto_double_field(&mut contract, 5, 350.0);
            proto_bytes_field(&mut contract, 6, b"C");
            proto_double_field(&mut contract, 7, 100.0);
            proto_bytes_field(&mut contract, 8, b"SMART");
            proto_bytes_field(&mut contract, 10, b"USD");
            proto_bytes_field(&mut contract, 11, b"AAPL  261218C00350000");
            proto_bytes_field(&mut contract, 12, b"AAPL");
        }
        SAP_ADR_ID => {
            proto_bytes_field(&mut contract, 2, b"SAP");
            proto_bytes_field(&mut contract, 3, b"STK");
            proto_bytes_field(&mut contract, 8, b"SMART");
            proto_bytes_field(&mut contract, 9, b"NYSE");
            proto_bytes_field(&mut contract, 10, b"USD");
            proto_bytes_field(&mut contract, 11, b"SAP");
            proto_bytes_field(&mut contract, 12, b"SAP");
        }
        other => panic!("unexpected contract ID {other}"),
    }
    contract
}

// Answers each contract details request by its contract ID, whatever exchange it names
async fn serve_listed_contracts(
    listener: tokio::net::TcpListener,
    done: tokio::sync::oneshot::Receiver<()>,
) {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, frame_message_id, proto_bytes_field, proto_frame, proto_varint_field,
        proto_varint_value, read_ib_frame,
    };

    let mut socket = accept_fake_tws(&listener).await;
    let mut done = done;

    loop {
        let frame = tokio::select! {
            _ = &mut done => return,
            frame = read_ib_frame(&mut socket) => frame,
        };
        let Some(frame) = frame else {
            let _ = done.await;
            return;
        };

        if frame_message_id(&frame) != 209 {
            continue;
        }

        // ContractDetailsRequest: request ID (field 1), then the contract (field 2) with its
        // length, which opens with its contract ID (field 1)
        let skip_varint = |at: usize| {
            at + frame[at..]
                .iter()
                .position(|byte| byte & 0x80 == 0)
                .unwrap()
                + 1
        };
        assert_eq!(frame[4], 0x08);
        let request_id = proto_varint_value(&frame[5..]) as u64;
        let contract_at = skip_varint(5);
        assert_eq!(frame[contract_at], 0x12);
        let contract_id_at = skip_varint(contract_at + 1);
        assert_eq!(frame[contract_id_at], 0x08);
        let contract_id = proto_varint_value(&frame[contract_id_at + 1..]);
        let mut details = Vec::new();
        proto_bytes_field(&mut details, 1, b"NMS");
        proto_bytes_field(&mut details, 2, b"0.01");
        proto_bytes_field(&mut details, 3, b"LMT,MKT");
        proto_bytes_field(&mut details, 4, b"SMART,NASDAQ,ARCA,CBOE,AMEX");
        proto_varint_field(&mut details, 5, 1);
        proto_bytes_field(&mut details, 12, b"US/Eastern");
        proto_bytes_field(&mut details, 19, b"AAPL");
        proto_bytes_field(&mut details, 24, b"1");
        proto_bytes_field(&mut details, 25, b"1");
        let mut data = Vec::new();
        proto_varint_field(&mut data, 1, request_id);
        proto_bytes_field(&mut data, 2, &listed_contract(contract_id));
        proto_bytes_field(&mut data, 3, &details);
        let mut end = Vec::new();
        proto_varint_field(&mut end, 1, request_id);
        for response in [proto_frame(210, &data), proto_frame(252, &end)] {
            socket.write_all(&response).await.unwrap();
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ReportedBy {
    Details,
    Position,
    OrderEcho,
    Execution,
    ComboLeg,
}

// A contract the node never loaded gets one ID whatever reported it, with the exchange each
// source carries on the wire: a position names the listing (NASDAQ, AMEX for options), an order
// echo the exchange the order went to (SMART), an execution the exchange that filled (IEX, ARCA,
// MX2, BOX), and a combo leg its contract ID and the combo's exchange. A same-symbol listing that
// is loaded, SAP.IBIS for the SAP ADR, names a different contract and is not taken.
#[rstest]
#[case::stock_details(265_598, ReportedBy::Details, "", "AAPL.XNAS")]
#[case::stock_position(265_598, ReportedBy::Position, "NASDAQ", "AAPL.XNAS")]
#[case::stock_order_echo(265_598, ReportedBy::OrderEcho, "SMART", "AAPL.XNAS")]
#[case::stock_execution_iex(265_598, ReportedBy::Execution, "IEX", "AAPL.XNAS")]
#[case::stock_execution_arca(265_598, ReportedBy::Execution, "ARCA", "AAPL.XNAS")]
#[case::stock_combo_leg(265_598, ReportedBy::ComboLeg, "SMART", "AAPL.XNAS")]
#[case::option_details(AAPL_OPTION_ID, ReportedBy::Details, "", "AAPL  261218C00350000.OPRA")]
#[case::option_position(
    AAPL_OPTION_ID,
    ReportedBy::Position,
    "AMEX",
    "AAPL  261218C00350000.OPRA"
)]
#[case::option_order_echo(
    AAPL_OPTION_ID,
    ReportedBy::OrderEcho,
    "SMART",
    "AAPL  261218C00350000.OPRA"
)]
#[case::option_execution_mx2(
    AAPL_OPTION_ID,
    ReportedBy::Execution,
    "MX2",
    "AAPL  261218C00350000.OPRA"
)]
#[case::option_execution_box(
    AAPL_OPTION_ID,
    ReportedBy::Execution,
    "BOX",
    "AAPL  261218C00350000.OPRA"
)]
#[case::option_combo_leg(
    AAPL_OPTION_ID,
    ReportedBy::ComboLeg,
    "SMART",
    "AAPL  261218C00350000.OPRA"
)]
#[case::adr_order_echo(SAP_ADR_ID, ReportedBy::OrderEcho, "SMART", "SAP.XNYS")]
#[case::adr_execution(SAP_ADR_ID, ReportedBy::Execution, "NYSE", "SAP.XNYS")]
#[tokio::test]
async fn test_unloaded_contract_gets_one_id_from_every_source(
    #[case] contract_id: i32,
    #[case] source: ReportedBy,
    #[case] exchange: &str,
    #[case] expected: &str,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_listed_contracts(listener, done_rx));
    let provider = create_test_provider();
    let mut sap = equity_aapl();
    sap.id = InstrumentId::from("SAP.IBIS");
    provider.insert_test_instrument(InstrumentAny::from(sap), 14_204, 1);
    let security_type = if contract_id == AAPL_OPTION_ID {
        SecurityType::Option
    } else {
        SecurityType::Stock
    };
    let symbol = if contract_id == SAP_ADR_ID {
        "SAP"
    } else {
        "AAPL"
    };
    let reported = Contract {
        contract_id,
        symbol: Symbol::from(symbol),
        security_type: Some(security_type),
        exchange: Exchange::from(exchange),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let resolved = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let client = ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap();
        let resolved = match source {
            ReportedBy::Details => {
                let details = client
                    .contract_details(&Contract {
                        exchange: Exchange::from("SMART"),
                        ..reported.clone()
                    })
                    .fetch()
                    .await
                    .unwrap()
                    .remove(0);
                let venue = provider
                    .determine_venue(&details.contract, Some(&details))
                    .unwrap();
                provider
                    .instrument_id_from_contract(&details.contract, venue)
                    .unwrap()
            }
            ReportedBy::Position => provider
                .get_position_instrument(&client, &reported)
                .await
                .unwrap()
                .unwrap()
                .id(),
            ReportedBy::ComboLeg => provider
                .get_instrument(
                    &client,
                    &Contract {
                        contract_id,
                        exchange: Exchange::from(exchange),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .unwrap()
                .id(),
            ReportedBy::OrderEcho | ReportedBy::Execution => {
                provider
                    .load_reported_contracts(
                        &client,
                        [&reported],
                        std::time::Duration::from_secs(2),
                    )
                    .await;
                let source = if matches!(source, ReportedBy::OrderEcho) {
                    ContractSource::OrderEcho
                } else {
                    ContractSource::Execution
                };
                provider
                    .resolve_instrument_id_for_contract(&reported, source)
                    .unwrap()
            }
        };
        client.disconnect().await;
        done_tx.send(()).unwrap();
        server.await.unwrap();
        resolved
    })
    .await
    .unwrap();

    assert_eq!(resolved, InstrumentId::from(expected));
}

// A contract the node never loaded and whose contract details were not looked up gets no ID,
// rather than one built from the exchange IB reported it on or from a loaded listing of its
// symbol
#[rstest]
#[case::execution_venue("IEX", ContractSource::Execution)]
#[case::order_echo_symbol_listing("SMART", ContractSource::OrderEcho)]
fn test_unloaded_contract_without_lookup_gets_no_id(
    #[case] exchange: &str,
    #[case] source: ContractSource,
) {
    let provider = create_test_provider();
    let mut sap = equity_aapl();
    sap.id = InstrumentId::from("SAP.IBIS");
    provider.insert_test_instrument(InstrumentAny::from(sap), 14_204, 1);
    let contract = Contract {
        contract_id: SAP_ADR_ID,
        symbol: Symbol::from("SAP"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from(exchange),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let error = provider
        .resolve_instrument_id_for_contract(&contract, source)
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "IB contract ID 7490 (Stock SAP) is not loaded, and its contract details were not looked up"
    );
}

// Loaded IDs routed to different exchanges share a contract ID, which maps to the last loaded:
// an order echo names the one routed to the echoed exchange, and an execution, whose exchange is
// the one that filled, the one routed by SMART. Positions see both routes.
#[rstest]
#[case::stock_echo_smart(SecurityType::Stock, ContractSource::OrderEcho, "SMART", "AAPL.NASDAQ")]
#[case::stock_echo_direct(SecurityType::Stock, ContractSource::OrderEcho, "ARCA", "AAPL.ARCA")]
#[case::stock_execution_direct(
    SecurityType::Stock,
    ContractSource::Execution,
    "ARCA",
    "AAPL.NASDAQ"
)]
#[case::stock_execution_other(SecurityType::Stock, ContractSource::Execution, "IEX", "AAPL.NASDAQ")]
#[case::option_echo_smart(
    SecurityType::Option,
    ContractSource::OrderEcho,
    "SMART",
    "AAPL  261218C00350000.OPRA"
)]
#[case::option_echo_direct(
    SecurityType::Option,
    ContractSource::OrderEcho,
    "CBOE",
    "AAPL  261218C00350000.CBOE"
)]
#[case::option_execution_direct(
    SecurityType::Option,
    ContractSource::Execution,
    "CBOE",
    "AAPL  261218C00350000.OPRA"
)]
#[case::option_execution_other(
    SecurityType::Option,
    ContractSource::Execution,
    "MX2",
    "AAPL  261218C00350000.OPRA"
)]
fn test_loaded_routes_sharing_contract_id_resolve_by_source(
    #[case] security_type: SecurityType,
    #[case] source: ContractSource,
    #[case] exchange: &str,
    #[case] expected: &str,
) {
    let provider = create_test_provider();
    let (contract_id, routes) = if security_type == SecurityType::Option {
        (
            AAPL_OPTION_ID,
            [
                ("AAPL  261218C00350000.OPRA", "SMART"),
                ("AAPL  261218C00350000.CBOE", "CBOE"),
            ],
        )
    } else {
        (265_598, [("AAPL.NASDAQ", "SMART"), ("AAPL.ARCA", "ARCA")])
    };

    for (id, route) in routes {
        let mut instrument = equity_aapl();
        instrument.id = InstrumentId::from(id);
        provider.insert_test_instrument(InstrumentAny::from(instrument), contract_id, 1);
        provider.insert_test_contract(
            InstrumentId::from(id),
            Contract {
                contract_id,
                symbol: Symbol::from("AAPL"),
                security_type: Some(security_type.clone()),
                exchange: Exchange::from(route),
                currency: Currency::from("USD"),
                ..Default::default()
            },
        );
    }
    provider.insert_test_contract_id_mapping(contract_id, InstrumentId::from(routes[1].0));
    let contract = Contract {
        contract_id,
        symbol: Symbol::from("AAPL"),
        security_type: Some(security_type),
        exchange: Exchange::from(exchange),
        currency: Currency::from("USD"),
        ..Default::default()
    };

    let resolved = provider
        .resolve_instrument_id_for_contract(&contract, source)
        .unwrap();
    let mut routes_seen = provider.routes(&InstrumentId::from(routes[0].0));
    routes_seen.sort_by_key(|(id, _)| id.to_string());

    assert_eq!(resolved, InstrumentId::from(expected));
    let mut expected_routes: Vec<_> = routes
        .iter()
        .map(|(id, route)| (InstrumentId::from(*id), Exchange::from(*route)))
        .collect();
    expected_routes.sort_by_key(|(id, _)| id.to_string());
    assert_eq!(routes_seen, expected_routes);
}

// Answers contract details requests for SAP (14204) as IB would for an execution reported on
// BATEEN: a request on SMART draws error `refusal`, a request on another exchange answers SAP on
// that exchange with its IBIS listing when `answer_direct`, else draws `refusal` too. Returns the
// exchange of each request.
async fn serve_sap_refused_on_smart(
    listener: tokio::net::TcpListener,
    refusal: i32,
    answer_direct: bool,
    done: tokio::sync::oneshot::Receiver<()>,
) -> Vec<String> {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_frame,
        proto_varint_field, proto_varint_value, read_ib_frame,
    };

    let mut socket = accept_fake_tws(&listener).await;
    let mut requested = Vec::new();
    let mut done = done;

    loop {
        let frame = tokio::select! {
            _ = &mut done => return requested,
            frame = read_ib_frame(&mut socket) => frame,
        };
        let Some(frame) = frame else {
            let _ = done.await;
            return requested;
        };

        if frame_message_id(&frame) != 209 {
            continue;
        }
        let request_id = proto_varint_value(&frame[5..]);
        let exchange = if frame.windows(7).any(|bytes| bytes == b"\x42\x05SMART") {
            "SMART"
        } else {
            "BATEEN"
        };
        requested.push(exchange.to_string());
        let responses = if exchange == "SMART" || !answer_direct {
            vec![error_frame(request_id, refusal, "refused")]
        } else {
            let mut contract = Vec::new();
            proto_varint_field(&mut contract, 1, 14_204);
            proto_bytes_field(&mut contract, 2, b"SAP");
            proto_bytes_field(&mut contract, 3, b"STK");
            proto_bytes_field(&mut contract, 8, b"BATEEN");
            proto_bytes_field(&mut contract, 9, b"IBIS");
            proto_bytes_field(&mut contract, 10, b"EUR");
            proto_bytes_field(&mut contract, 11, b"SAP");
            proto_bytes_field(&mut contract, 12, b"XETRA");
            let mut details = Vec::new();
            proto_bytes_field(&mut details, 1, b"XETRA");
            proto_bytes_field(&mut details, 2, b"0.01");
            proto_bytes_field(&mut details, 4, b"SMART,IBIS,BATEEN");
            proto_varint_field(&mut details, 5, 1);
            proto_bytes_field(&mut details, 12, b"MET");
            let mut data = Vec::new();
            proto_varint_field(&mut data, 1, request_id as u64);
            proto_bytes_field(&mut data, 2, &contract);
            proto_bytes_field(&mut data, 3, &details);
            let mut end = Vec::new();
            proto_varint_field(&mut end, 1, request_id as u64);
            vec![proto_frame(210, &data), proto_frame(252, &end)]
        };

        for response in responses {
            socket.write_all(&response).await.unwrap();
        }
    }
}

// An execution names the exchange that filled it, so a lookup that falls back to that exchange
// names the stock by its listing, never by the fill venue
#[rstest]
#[tokio::test]
async fn test_execution_lookup_names_listing_not_fill_venue() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_sap_refused_on_smart(listener, 200, true, done_rx));
    let provider = create_test_provider();
    let execution = sap_execution_contract();

    let resolved = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let client = ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap();
        provider
            .load_reported_contracts(&client, [&execution], std::time::Duration::from_secs(2))
            .await;
        client.disconnect().await;
        done_tx.send(()).unwrap();
        server.await.unwrap();
        provider.resolve_instrument_id_for_contract(&execution, ContractSource::Execution)
    })
    .await
    .unwrap();

    assert_eq!(resolved.unwrap(), InstrumentId::from("SAP.XETR"));
}

// Only error 200, no security definition, settles a contract ID IB refuses; another refusal,
// such as the 322 TWS sends when it cannot reach IB, leaves it to the first lookup a minute later
#[rstest]
#[case::no_definition(200, &["SMART", "BATEEN"])]
#[case::unsettled(322, &["SMART", "BATEEN", "SMART", "BATEEN"])]
#[tokio::test]
async fn test_contract_lookup_remembers_only_no_definition(
    #[case] refusal: i32,
    #[case] expected_requests: &[&str],
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_sap_refused_on_smart(
        listener, refusal, false, done_rx,
    ));
    let provider = create_test_provider();
    let execution = sap_execution_contract();

    let deadline = std::time::Duration::from_secs(10);
    let client = tokio::time::timeout(deadline, async {
        let client = ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap();

        for _ in 0..2 {
            provider
                .load_reported_contracts(&client, [&execution], std::time::Duration::from_secs(2))
                .await;
        }
        client
    })
    .await
    .unwrap();
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    tokio::time::resume();
    let requests = tokio::time::timeout(deadline, async {
        provider
            .load_reported_contracts(&client, [&execution], std::time::Duration::from_secs(2))
            .await;
        client.disconnect().await;
        done_tx.send(()).unwrap();
        server.await.unwrap()
    })
    .await
    .unwrap();

    let expected: Vec<_> = expected_requests.iter().map(ToString::to_string).collect();
    assert_eq!(requests, expected);
}

fn sap_execution_contract() -> Contract {
    Contract {
        contract_id: 14_204,
        symbol: Symbol::from("SAP"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("BATEEN"),
        currency: Currency::from("EUR"),
        ..Default::default()
    }
}
