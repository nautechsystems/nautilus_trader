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

use std::fs;

use ibapi::contracts::Expiry;
use indexmap::IndexMap;
use nautilus_core::Params;
use nautilus_model::{
    identifiers::{Symbol, Venue},
    types::Price,
};
use rstest::rstest;
use tempfile::TempDir;

use super::*;
use crate::{
    common::contracts::contract_to_json_with_legs,
    providers::instruments::tests::{
        SMART_BAG_CONTRACT_ID, contract_details_row, create_test_instrument,
        create_test_instrument_with_info, sub_dollar_stock_details,
    },
};

fn create_test_provider_with_cache() -> (InteractiveBrokersInstrumentProvider, TempDir) {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir
        .path()
        .join("test_cache.json")
        .to_str()
        .unwrap()
        .to_string();

    let config = InteractiveBrokersInstrumentProviderConfig::builder()
        .cache_path(cache_path)
        .cache_validity_days(7_u32)
        .build();

    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    (provider, temp_dir)
}

fn create_contract_info(contract: &Contract, price_magnifier: Option<i32>) -> Params {
    let mut info = IndexMap::from([(
        String::from("contract"),
        contract_to_json_with_legs(contract),
    )]);

    if let Some(price_magnifier) = price_magnifier {
        info.insert(
            String::from("priceMagnifier"),
            serde_json::Value::from(price_magnifier),
        );
    }

    Params::new(info)
}

#[tokio::test]
async fn test_save_cache() {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = provider.config.cache_path.as_ref().unwrap().clone();

    // Add some test instruments
    let instrument_id1 = InstrumentId::new(Symbol::from("EUR/USD"), Venue::from("IDEALPRO"));
    let instrument_id2 = InstrumentId::new(Symbol::from("GBP/USD"), Venue::from("IDEALPRO"));

    let instrument1 = create_test_instrument(instrument_id1);
    let instrument2 = create_test_instrument(instrument_id2);

    provider.instruments.insert(instrument_id1, instrument1);
    provider.instruments.insert(instrument_id2, instrument2);
    provider
        .contract_id_to_instrument_id
        .insert(100, instrument_id1);
    provider
        .contract_id_to_instrument_id
        .insert(200, instrument_id2);
    provider.price_magnifiers.insert(instrument_id1, 1);
    provider.price_magnifiers.insert(instrument_id2, 1);

    // Save cache
    let result = provider.save_cache(&cache_path).await;
    assert!(result.is_ok(), "save_cache should succeed");

    // Verify file exists
    assert!(Path::new(&cache_path).exists(), "Cache file should exist");

    // Verify file contains JSON
    let contents = fs::read_to_string(&cache_path).unwrap();
    assert!(
        contents.contains("EUR/USD"),
        "Cache should contain instrument data"
    );
    assert!(
        contents.contains("cache_timestamp"),
        "Cache should contain timestamp"
    );
}

// A cache written before the placeholder was known maps it to one spread
#[tokio::test]
async fn test_load_cache_skips_bag_contract_id() {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = provider.config.cache_path.as_ref().unwrap().clone();
    let spread_id = create_spread_instrument_id(&[
        (InstrumentId::from("AAPL C300.OPRA"), 1),
        (InstrumentId::from("AAPL C310.OPRA"), -1),
    ])
    .unwrap();
    provider
        .instruments
        .insert(spread_id, create_test_instrument(spread_id));
    provider.contracts.insert(
        spread_id,
        Contract {
            contract_id: SMART_BAG_CONTRACT_ID,
            security_type: Some(SecurityType::Spread),
            ..Default::default()
        },
    );
    provider
        .contract_id_to_instrument_id
        .insert(SMART_BAG_CONTRACT_ID, spread_id);
    provider.save_cache(&cache_path).await.unwrap();

    let new_provider = InteractiveBrokersInstrumentProvider::new(provider.config.clone()).unwrap();

    assert!(new_provider.load_cache(&cache_path).await.unwrap());
    assert!(new_provider.find(&spread_id).is_some());
    assert_eq!(
        new_provider.get_instrument_id_by_contract_id(SMART_BAG_CONTRACT_ID),
        None
    );
}

// The 700.SEHK contract as a cache written at the previous ibapi pin held it on 2026-11-25,
// with ibapi enums such as `security_type` serialized by variant name, in no format version
// or in version 1, whose instruments were built before market rules set their tick schemes,
// or in a later version older than the current one
#[rstest]
#[case::unversioned("")]
#[case::version_1(r#""version": 1,"#)]
#[case::version_2(r#""version": 2,"#)]
#[case::version_3(r#""version": 3,"#)]
#[case::version_4(r#""version": 4,"#)]
#[case::version_5(r#""version": 5,"#)]
#[tokio::test]
async fn test_load_cache_ignores_cache_of_earlier_format(#[case] version: &str) {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = provider.config.cache_path.as_ref().unwrap().clone();
    let json = format!(
        r#"{{
  {version}
  "cache_timestamp": "{}",
  "contract_id_to_instrument_id": [[152791428, "700.SEHK"]],
  "price_magnifiers": [["700.SEHK", 1]],
  "contracts": [["700.SEHK", {{"combo_legs": [], "combo_legs_description": "", "contract_id": 152791428, "currency": "HKD", "delta_neutral_contract": null, "description": "", "exchange": "SEHK", "include_expired": false, "issuer_id": "", "last_trade_date": null, "last_trade_date_or_contract_month": null, "local_symbol": "700", "multiplier": "", "primary_exchange": "SEHK", "right": null, "security_id": "", "security_id_type": null, "security_type": "Stock", "strike": 0.0, "symbol": "700", "trading_class": "700"}}]],
  "contract_details": [],
  "instruments": []
}}"#,
        Timestamp::now()
    );
    fs::write(&cache_path, json).unwrap();

    let loaded = provider.load_cache(&cache_path).await.unwrap();

    assert!(!loaded);
    assert!(provider.contracts.is_empty());
    assert!(provider.contract_id_to_instrument_id.is_empty());
    assert!(provider.price_magnifiers.is_empty());
}

#[tokio::test]
async fn test_cache_round_trip_keeps_fixed_price_increment() {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = provider.config.cache_path.as_ref().unwrap().clone();
    let details = sub_dollar_stock_details();
    let instrument_id = InstrumentId::from("SNDL.NASDAQ");
    let instrument = provider
        .parse_contract_detail(&contract_details_row(details.clone()), instrument_id)
        .unwrap();
    provider.cache_instrument(
        instrument_id,
        instrument.clone(),
        Some(contract_details_row(details)),
        None,
        None,
        false,
    );
    provider.save_cache(&cache_path).await.unwrap();

    let restored = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::builder()
            .cache_path(cache_path.clone())
            .cache_validity_days(7_u32)
            .build(),
    )
    .unwrap();
    let loaded = restored.load_cache(&cache_path).await.unwrap();
    let restored_instrument = restored.find(&instrument_id).unwrap();

    assert!(loaded);
    assert_eq!(restored_instrument, instrument);
    assert_eq!(restored_instrument.tick_scheme(), None);
    assert_eq!(restored_instrument.price_increment(), Price::from("0.0001"));
}

#[tokio::test]
async fn test_load_cache_valid() {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = provider.config.cache_path.as_ref().unwrap().clone();

    // First save a cache
    let instrument_id = InstrumentId::new(Symbol::from("EUR/USD"), Venue::from("IDEALPRO"));
    let instrument = create_test_instrument(instrument_id);

    provider
        .instruments
        .insert(instrument_id, instrument.clone());
    provider
        .contract_id_to_instrument_id
        .insert(100, instrument_id);
    provider.price_magnifiers.insert(instrument_id, 1);

    provider.save_cache(&cache_path).await.unwrap();

    // Create a new provider and load the cache
    let new_config = InteractiveBrokersInstrumentProviderConfig::builder()
        .cache_path(cache_path.clone())
        .cache_validity_days(7_u32)
        .build();

    let new_provider = InteractiveBrokersInstrumentProvider::new(new_config).unwrap();

    let result = new_provider.load_cache(&cache_path).await;
    assert!(result.is_ok(), "load_cache should succeed");
    assert!(
        result.unwrap(),
        "load_cache should return true for valid cache"
    );

    // Verify instrument was loaded
    assert!(
        new_provider.find(&instrument_id).is_some(),
        "Instrument should be loaded from cache"
    );
    assert_eq!(new_provider.count(), 1, "Provider should have 1 instrument");
}

#[tokio::test]
async fn test_load_cache_reads_chrono_timestamp() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::builder()
            .cache_validity_days(7_u32)
            .build(),
    )
    .unwrap();
    let cache_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test_data/instrument_cache_chrono.json"
    );

    let loaded = provider.load_cache(cache_path).await.unwrap();

    assert!(loaded);
    assert_eq!(provider.count(), 0);
}

#[tokio::test]
async fn test_load_cache_restores_contract_details() {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = provider.config.cache_path.as_ref().unwrap().clone();
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("XNAS"));
    let instrument = create_test_instrument(instrument_id);

    let contract = Contract {
        contract_id: 265_598,
        symbol: ibapi::contracts::Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from("NASDAQ"),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };

    let details = ibapi::contracts::ContractDetails {
        contract: contract.clone(),
        price_magnifier: 1,
        ..Default::default()
    };

    provider.cache_instrument(
        instrument_id,
        instrument,
        Some(contract_details_row(details)),
        Some(contract),
        Some(1),
        false,
    );
    provider.save_cache(&cache_path).await.unwrap();

    let new_provider = InteractiveBrokersInstrumentProvider::new(provider.config.clone()).unwrap();

    assert!(new_provider.load_cache(&cache_path).await.unwrap());
    assert_eq!(
        new_provider
            .resolve_contract_for_instrument(instrument_id)
            .unwrap()
            .contract_id,
        265_598
    );
    assert_eq!(
        new_provider
            .instrument_id_to_ib_contract_details(&instrument_id)
            .unwrap()
            .contract
            .contract_id,
        265_598
    );
}

// The zone of the last trade time TWS sent is stored beside the contract details, so a loaded
// row tells a UTC rendering from a zoned one with the same wall clock
#[rstest]
#[case::utc(Some("20261218-14:30:00"), Some("UTC"))]
#[case::zoned(Some("20261218 08:30:00 US/Central"), Some("US/Central"))]
#[case::date_alone(None, None)]
#[tokio::test]
async fn test_cache_round_trip_keeps_last_trade_zone(
    #[case] tag_4: Option<&str>,
    #[case] stored_zone: Option<&str>,
) {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = provider.config.cache_path.as_ref().unwrap().clone();
    let instrument_id = InstrumentId::from("ESZ6.CME");
    let row = ContractDetailsWithLastTrade {
        details: ibapi::contracts::ContractDetails {
            contract: Contract {
                contract_id: 495_512_563,
                symbol: ibapi::contracts::Symbol::from("ES"),
                security_type: Some(SecurityType::Future),
                last_trade_date_or_contract_month: Some("20261218".parse().unwrap()),
                exchange: Exchange::from("CME"),
                currency: ibapi::contracts::Currency::from("USD"),
                local_symbol: String::from("ESZ6"),
                ..Default::default()
            },
            time_zone_id: String::from("US/Central"),
            last_trade_time: tag_4.map_or_else(String::new, |tag_4| tag_4[9..17].to_string()),
            ..Default::default()
        },
        last_trade: tag_4.and_then(WireTime::parse),
    };
    provider.cache_instrument(
        instrument_id,
        create_test_instrument(instrument_id),
        Some(row.clone()),
        None,
        None,
        false,
    );
    provider.save_cache(&cache_path).await.unwrap();
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();

    let restored = InteractiveBrokersInstrumentProvider::new(provider.config.clone()).unwrap();
    let loaded = restored.load_cache(&cache_path).await.unwrap();

    assert!(loaded);
    assert_eq!(
        saved["contract_details"][0][1].get("last_trade_time_zone"),
        stored_zone.map(serde_json::Value::from).as_ref()
    );
    assert_eq!(
        restored
            .contract_details
            .get(&instrument_id)
            .map(|entry| entry.value().clone()),
        Some(row)
    );
}

#[rstest]
fn test_add_cached_instruments_only_seeds_ib_contracts() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let ib_instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("XNAS"));
    let non_ib_instrument_id = InstrumentId::new(Symbol::from("BTCUSDT"), Venue::from("BINANCE"));

    let contract = Contract {
        contract_id: 265_598,
        symbol: ibapi::contracts::Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from("NASDAQ"),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };

    let ib_instrument = create_test_instrument_with_info(
        ib_instrument_id,
        Some(create_contract_info(&contract, Some(100))),
    );
    let non_ib_instrument = create_test_instrument(non_ib_instrument_id);

    let count = provider.add_cached_instruments([ib_instrument, non_ib_instrument]);

    assert_eq!(count, 1);
    assert_eq!(provider.count(), 1);
    assert!(provider.find(&ib_instrument_id).is_some());
    assert!(provider.find(&non_ib_instrument_id).is_none());
    assert_eq!(
        provider
            .resolve_contract_for_instrument(ib_instrument_id)
            .unwrap()
            .contract_id,
        265_598
    );
    assert_eq!(provider.get_price_magnifier(&ib_instrument_id), 100);
}

// An instrument a Nautilus cache holds from before SMART stopped naming a venue is not
// seeded, so no order, fill, or position is reported under SMART
#[rstest]
fn test_add_cached_instruments_skips_instruments_on_smart() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let contract = Contract {
        contract_id: 265_598,
        symbol: ibapi::contracts::Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from("NASDAQ"),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };
    let on_smart = InstrumentId::from("AAPL.SMART");
    let on_market = InstrumentId::from("AAPL.NASDAQ");
    let instruments = [on_smart, on_market].map(|instrument_id| {
        create_test_instrument_with_info(
            instrument_id,
            Some(create_contract_info(&contract, Some(1))),
        )
    });

    let count = provider.add_cached_instruments(instruments);

    assert_eq!(count, 1);
    assert!(provider.find(&on_smart).is_none());
    assert!(provider.find(&on_market).is_some());
    assert_eq!(
        provider.get_instrument_id_by_contract_id(265_598),
        Some(on_market)
    );
}

// With MIC venues, an instrument a Nautilus cache holds under an IB exchange the provider now
// converts, such as BTG.AMEX from before AMEX converted to XASE, is not seeded, so it does
// not share its contract ID with the ID the provider gives the stock now
#[rstest]
fn test_add_cached_instruments_skips_converted_exchange_venues_with_mic_venues() {
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            convert_exchange_to_mic_venue: true,
            ..Default::default()
        })
        .unwrap();
    let contract = Contract {
        contract_id: 48_834_358,
        symbol: ibapi::contracts::Symbol::from("BTG"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from("AMEX"),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };
    let stale = InstrumentId::from("BTG.AMEX");
    let current = InstrumentId::from("BTG.XASE");
    let instruments = [stale, current].map(|instrument_id| {
        create_test_instrument_with_info(
            instrument_id,
            Some(create_contract_info(&contract, Some(1))),
        )
    });

    let count = provider.add_cached_instruments(instruments);

    assert_eq!(count, 1);
    assert!(provider.find(&stale).is_none());
    assert!(provider.find(&current).is_some());
    assert_eq!(
        provider.get_instrument_id_by_contract_id(48_834_358),
        Some(current)
    );
}

#[rstest]
#[case::mic_keeps_canonical(true, "BTG.AMEX", false, "BTG.XASE")]
#[case::exchange_code_keeps_alias(false, "BTG.AMEX", true, "BTG.AMEX")]
#[case::smart_is_skipped(false, "BTG.SMART", false, "BTG.XASE")]
fn test_update_cached_instrument_respects_existing_mic_contract(
    #[case] mic_venues: bool,
    #[case] alias: &str,
    #[case] alias_cached: bool,
    #[case] expected_mapping: &str,
) {
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            convert_exchange_to_mic_venue: mic_venues,
            ..Default::default()
        })
        .unwrap();
    let contract = Contract {
        contract_id: 48_834_358,
        symbol: ibapi::contracts::Symbol::from("BTG"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from("AMEX"),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };
    let canonical = InstrumentId::from("BTG.XASE");
    let alias = InstrumentId::from(alias);
    let canonical_info = create_contract_info(&contract, Some(1));
    let alias_info = create_contract_info(&contract, Some(10));
    let canonical_instrument = create_test_instrument_with_info(canonical, Some(canonical_info));
    let alias_instrument = create_test_instrument_with_info(alias, Some(alias_info));
    assert_eq!(provider.add_cached_instruments([canonical_instrument]), 1);
    provider.update_cached_instrument(alias_instrument);

    assert_eq!(
        provider.find(&alias).map(|instrument| instrument.id()),
        alias_cached.then_some(alias)
    );
    assert_eq!(
        provider
            .instrument_id_to_ib_contract(&alias)
            .map(|cached| cached.contract_id),
        alias_cached.then_some(contract.contract_id)
    );
    assert_eq!(provider.price_magnifier(&alias), alias_cached.then_some(10));
    assert_eq!(provider.price_magnifier(&canonical), Some(1));
    let expected_mapping = InstrumentId::from(expected_mapping);
    assert_eq!(
        provider.get_instrument_id_by_contract_id(contract.contract_id),
        Some(expected_mapping)
    );

    let refreshed_info = create_contract_info(&contract, Some(100));
    let refreshed = create_test_instrument_with_info(expected_mapping, Some(refreshed_info));
    provider.update_cached_instrument(refreshed);

    assert_eq!(provider.price_magnifier(&expected_mapping), Some(100));
    assert_eq!(
        provider.get_instrument_id_by_contract_id(contract.contract_id),
        Some(expected_mapping)
    );
}

// With MIC venues, a provider that holds a contract under its IB exchange, AAPL.NASDAQ, and then
// under its MIC, AAPL.XNAS, refreshes both IDs from later definitions
#[rstest]
fn test_update_cached_instrument_refreshes_exchange_and_mic_ids_of_one_contract() {
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            convert_exchange_to_mic_venue: true,
            ..Default::default()
        })
        .unwrap();
    let contract = Contract {
        contract_id: 265_598,
        symbol: ibapi::contracts::Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from("NASDAQ"),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };
    let exchange_id = InstrumentId::from("AAPL.NASDAQ");
    let mic_id = InstrumentId::from("AAPL.XNAS");
    let instrument = |instrument_id, magnifier| {
        create_test_instrument_with_info(
            instrument_id,
            Some(create_contract_info(&contract, Some(magnifier))),
        )
    };
    assert_eq!(
        provider.add_cached_instruments([instrument(exchange_id, 1)]),
        1
    );
    provider.update_cached_instrument(instrument(mic_id, 2));
    let mapped = provider.get_instrument_id_by_contract_id(contract.contract_id);

    provider.update_cached_instrument(instrument(exchange_id, 10));
    provider.update_cached_instrument(instrument(mic_id, 20));

    assert_eq!(provider.price_magnifier(&exchange_id), Some(10));
    assert_eq!(provider.price_magnifier(&mic_id), Some(20));
    assert_eq!(
        provider.find(&exchange_id).map(|i| i.id()),
        Some(exchange_id)
    );
    assert_eq!(provider.find(&mic_id).map(|i| i.id()), Some(mic_id));
    assert_eq!(
        provider.get_instrument_id_by_contract_id(contract.contract_id),
        mapped
    );
}

// With MIC venues, an ID requested under its IB exchange keeps that venue, such as
// AAPL.NASDAQ or ESZ6.CME. With no ID on the MIC holding its contract ID, the execution
// client's provider seeds it from the cache, so an order on it is sent with the cached
// contract rather than one built from symbology
#[rstest]
#[case::stock("AAPL.NASDAQ", Contract {
    contract_id: 265_598,
    symbol: ibapi::contracts::Symbol::from("AAPL"),
    security_type: Some(SecurityType::Stock),
    exchange: Exchange::from("SMART"),
    primary_exchange: Exchange::from("NASDAQ"),
    currency: ibapi::contracts::Currency::from("USD"),
    ..Default::default()
})]
#[case::future("ESZ6.CME", create_future_contract_with_expiry_time())]
fn test_add_cached_instruments_keeps_requested_exchange_venues_with_mic_venues(
    #[case] instrument_id: &str,
    #[case] contract: Contract,
) {
    let provider =
        InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig {
            convert_exchange_to_mic_venue: true,
            ..Default::default()
        })
        .unwrap();
    let instrument_id = InstrumentId::from(instrument_id);
    let instrument = create_test_instrument_with_info(
        instrument_id,
        Some(create_contract_info(&contract, Some(1))),
    );

    let count = provider.add_cached_instruments([instrument]);

    assert_eq!(count, 1);
    assert_eq!(
        provider
            .resolve_contract_for_instrument(instrument_id)
            .unwrap()
            .contract_id,
        contract.contract_id
    );
    assert_eq!(
        provider.get_instrument_id_by_contract_id(contract.contract_id),
        Some(instrument_id)
    );
}

// A Nautilus cache written before MIC venues became the default holds IB-code IDs. Each is
// seeded unless the cache also holds its contract ID under the MIC venue, so instruments,
// orders, and positions keep the IDs they were created with
#[rstest]
fn test_add_cached_instruments_seeds_ib_code_ids_after_mic_default() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let stock = |contract_id: i32, symbol: &str, primary: &str| Contract {
        contract_id,
        symbol: ibapi::contracts::Symbol::from(symbol),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        primary_exchange: Exchange::from(primary),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };
    let cached = [
        ("AAPL.NASDAQ", stock(265_598, "AAPL", "NASDAQ")),
        ("ESZ6.CME", create_future_contract_with_expiry_time()),
        ("BTG.AMEX", stock(48_834_358, "BTG", "AMEX")),
        ("BTG.XASE", stock(48_834_358, "BTG", "AMEX")),
    ];
    let instruments = cached.iter().map(|(instrument_id, contract)| {
        create_test_instrument_with_info(
            InstrumentId::from(*instrument_id),
            Some(create_contract_info(contract, Some(1))),
        )
    });

    let count = provider.add_cached_instruments(instruments);

    let mut seeded: Vec<_> = provider
        .instruments
        .iter()
        .map(|entry| entry.key().to_string())
        .collect();
    seeded.sort();
    assert_eq!(count, 3);
    assert_eq!(seeded, vec!["AAPL.NASDAQ", "BTG.XASE", "ESZ6.CME"]);
    assert_eq!(
        provider.get_instrument_id_by_contract_id(265_598),
        Some(InstrumentId::from("AAPL.NASDAQ"))
    );
}

fn create_future_contract_with_expiry_time() -> Contract {
    Contract {
        contract_id: 515_416_632,
        symbol: ibapi::contracts::Symbol::from("ES"),
        security_type: Some(SecurityType::Future),
        exchange: Exchange::from("CME"),
        currency: ibapi::contracts::Currency::from("USD"),
        local_symbol: String::from("ESZ6"),
        last_trade_date_or_contract_month: Some(Expiry::Unknown(String::from(
            "20261218 08:30:00 US/Central",
        ))),
        ..Default::default()
    }
}

#[rstest]
fn test_add_cached_instruments_cuts_stored_expiry_to_date() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let instrument_id = InstrumentId::new(Symbol::from("ESZ6"), Venue::from("CME"));
    let contract = create_future_contract_with_expiry_time();
    let instrument = create_test_instrument_with_info(
        instrument_id,
        Some(create_contract_info(&contract, Some(1))),
    );

    assert_eq!(provider.add_cached_instruments([instrument]), 1);
    assert_eq!(
        provider
            .resolve_contract_for_instrument(instrument_id)
            .unwrap()
            .last_trade_date_or_contract_month,
        "20261218".parse().ok()
    );
}

#[rstest]
#[tokio::test]
async fn test_load_cache_cuts_expiry_in_embedded_instrument_info_to_date() {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = provider.config.cache_path.as_ref().unwrap().clone();
    let instrument_id = InstrumentId::new(Symbol::from("ESZ6"), Venue::from("CME"));
    let contract = create_future_contract_with_expiry_time();
    let instrument = create_test_instrument_with_info(
        instrument_id,
        Some(create_contract_info(&contract, Some(1))),
    );

    provider.cache_instrument(instrument_id, instrument, None, None, Some(1), false);
    provider.save_cache(&cache_path).await.unwrap();

    let new_provider = InteractiveBrokersInstrumentProvider::new(provider.config.clone()).unwrap();

    assert!(new_provider.load_cache(&cache_path).await.unwrap());
    assert_eq!(
        new_provider
            .resolve_contract_for_instrument(instrument_id)
            .unwrap()
            .last_trade_date_or_contract_month,
        "20261218".parse().ok()
    );
}

#[tokio::test]
async fn test_load_cache_missing_file() {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = "/nonexistent/path/cache.json";

    let result = provider.load_cache(cache_path).await;
    assert!(
        result.is_ok(),
        "load_cache should not error on missing file"
    );
    assert!(
        !result.unwrap(),
        "load_cache should return false for missing file"
    );
}

#[tokio::test]
async fn test_load_cache_expired() {
    let (provider, _temp_dir) = create_test_provider_with_cache();
    let cache_path = provider.config.cache_path.as_ref().unwrap().clone();

    // Create an expired cache manually
    let old_timestamp = Timestamp::now() - jiff::SignedDuration::from_hours(24 * (10));

    let expired_cache = InstrumentCache {
        version: INSTRUMENT_CACHE_VERSION,
        cache_timestamp: old_timestamp,
        contract_id_to_instrument_id: vec![],
        price_magnifiers: vec![],
        contracts: vec![],
        contract_details: vec![],
        instruments: vec![],
    };

    let json = serde_json::to_string_pretty(&expired_cache).unwrap();
    fs::write(&cache_path, json).unwrap();

    // Try to load with validity_days = 7
    let result = provider.load_cache(&cache_path).await;
    assert!(
        result.is_ok(),
        "load_cache should not error on expired cache"
    );
    assert!(
        !result.unwrap(),
        "load_cache should return false for expired cache"
    );
}
#[rstest]
fn restored_cache_seeds_provider_with_price_magnifier() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let mut cache = Cache::default();
    assert_eq!(provider.seed_from_cache(&cache), 0);
    let instrument_id = InstrumentId::from("AAPL.NASDAQ");

    let contract = Contract {
        contract_id: 265_598,
        symbol: ibapi::contracts::Symbol::from("AAPL"),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };

    let instrument = create_test_instrument_with_info(
        instrument_id,
        Some(create_contract_info(&contract, Some(100))),
    );
    cache.add_instrument(instrument.clone()).unwrap();
    let seeded = provider.seed_from_cache(&cache);
    assert_eq!(seeded, 1);
    assert_eq!(provider.find(&instrument_id), Some(instrument));
    assert_eq!(provider.get_price_magnifier(&instrument_id), 100);
    assert_eq!(
        provider
            .resolve_contract_for_instrument(instrument_id)
            .unwrap(),
        contract
    );
}

#[rstest]
#[case(None)]
#[case(Some(-1))]
fn cached_instrument_without_valid_magnifier_requires_qualification(
    #[case] magnifier: Option<i32>,
) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let instrument_id = InstrumentId::from("AAPL.NASDAQ");

    let contract = Contract {
        contract_id: 265_598,
        ..Default::default()
    };

    let instrument = create_test_instrument_with_info(
        instrument_id,
        Some(create_contract_info(&contract, magnifier)),
    );
    assert_eq!(provider.add_cached_instruments([instrument]), 0);
    assert_eq!(provider.find(&instrument_id), None);
}

#[rstest]
fn instrument_cached_after_seeding_supplies_its_price_magnifier() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let mut cache = Cache::default();
    let instrument_id = InstrumentId::from("ZCZ6.CBOT");
    assert_eq!(provider.seed_from_cache(&cache), 0);
    assert_eq!(
        provider.seed_price_magnifier_from_cache(&cache, &instrument_id),
        None
    );

    let contract = Contract {
        contract_id: 815_824_252,
        symbol: ibapi::contracts::Symbol::from("ZC"),
        security_type: Some(SecurityType::Future),
        exchange: Exchange::from("CBOT"),
        currency: ibapi::contracts::Currency::from("USD"),
        ..Default::default()
    };
    let instrument = create_test_instrument_with_info(
        instrument_id,
        Some(create_contract_info(&contract, Some(100))),
    );
    cache.add_instrument(instrument).unwrap();

    assert_eq!(
        provider.seed_price_magnifier_from_cache(&cache, &instrument_id),
        Some(100)
    );
    assert_eq!(
        provider
            .resolve_contract_for_instrument(instrument_id)
            .unwrap(),
        contract
    );
}
