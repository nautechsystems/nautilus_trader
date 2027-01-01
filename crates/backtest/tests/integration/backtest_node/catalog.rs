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

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex},
};

use nautilus_backtest::{
    config::{BacktestDataConfig, BacktestRunConfig, BacktestVenueConfig},
    node::BacktestNode,
};
use nautilus_core::{Params, UnixNanos};
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    data::{
        Bar, BarSpecification, BarType, BookOrder, Data, NautilusDataType, OrderBookDelta,
        QuoteTick,
    },
    enums::{
        AccountType, AggregationSource, BarAggregation, BookAction, BookType, OmsType, OrderSide,
        PriceType, RecordFlag,
    },
    identifiers::InstrumentId,
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::Order,
    types::{Price, Quantity},
};
use nautilus_persistence::{
    backend::{extend_catalog_factories, parquet::catalog::ParquetDataCatalog},
    catalog::{
        factory::{CatalogFactory, CatalogFactoryRegistry},
        types::CatalogInstrumentQuery,
    },
    config::{CatalogBackendType, DataCatalogConfig},
};
use rstest::rstest;
use tempfile::TempDir;
use ustr::Ustr;

use super::*;

#[rstest]
#[case::ends_before_update(Some(1_250), Some(1_500), 1_250, false, &[(1_250, "0.01")])]
#[case::spans_update(Some(1_250), Some(2_500), 1_250, true, &[(1_250, "0.01"), (2_000, "0.05"), (2_500, "0.05")])]
#[case::inferred_before_update(None, Some(2_500), 1_250, true, &[(1_250, "0.01"), (2_000, "0.05"), (2_500, "0.05")])]
#[case::inferred_after_update(None, None, 2_500, true, &[(2_500, "0.05")])]
#[case::without_instrument_replay(Some(1_950), None, 1_250, false, &[(2_500, "0.01")])]
#[case::starts_on_update(Some(2_000), None, 1_250, false, &[(2_500, "0.05")])]
fn test_versioned_catalog_instruments(
    instrument_versions: [InstrumentAny; 2],
    #[values(None, Some(1))] chunk_size: Option<usize>,
    #[case] start: Option<u64>,
    #[case] end: Option<u64>,
    #[case] data_start: u64,
    #[case] replay_instruments: bool,
    #[case] expected: &[(u64, &str)],
) {
    let instrument_id = instrument_versions[0].id();
    let (dir, catalog) = create_instrument_catalog(instrument_versions.into());
    let quotes = [1_250, 2_500].map(|ts| quote_at(instrument_id, ts));

    let path = dir.path().to_str().unwrap();
    let data_start = Some(data_start.into());
    let mut data = Vec::new();
    if replay_instruments {
        data.push(catalog_data_config(
            path,
            instrument_id,
            NautilusDataType::Instrument,
            data_start,
        ));
    }

    data.push(catalog_data_config(
        path,
        instrument_id,
        NautilusDataType::QuoteTick,
        data_start,
    ));

    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(data)
        .maybe_chunk_size(chunk_size)
        .maybe_start(start.map(UnixNanos::from))
        .maybe_end(end.map(UnixNanos::from))
        .raise_exception(true)
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();

    let engine = node.get_engine_mut(&config_id).unwrap();
    let build_increment = engine
        .kernel()
        .cache()
        .borrow()
        .instrument(&instrument_id)
        .unwrap()
        .price_increment();
    let observed = observe_price_increments(engine, instrument_id);

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();
    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);

    let build_increment_expected = if start.is_some() {
        expected[0].1
    } else {
        "0.01"
    };

    assert_eq!(build_increment, Price::from(build_increment_expected));
    assert_eq!(
        observed.borrow().as_slice(),
        expected
            .iter()
            .map(|&(ts, increment)| (ts, Price::from(increment)))
            .collect::<Vec<_>>(),
    );
}

#[rstest]
fn test_catalog_reselects_starting_definition_after_reset(
    instrument_versions: [InstrumentAny; 2],
    #[values(None, Some(1))] chunk_size: Option<usize>,
) {
    let [instrument, updated] = instrument_versions;
    let instrument_id = instrument.id();
    let (_dir, path) = create_catalog_with_quotes(&instrument, 1, 2_500);
    let catalog = ParquetDataCatalog::builder().uri(&path).build().unwrap();
    catalog.write_instruments(vec![updated]).unwrap();
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data_config(&path, instrument_id)])
        .maybe_chunk_size(chunk_size)
        .raise_exception(true)
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    let first = node.run().unwrap();
    let engine = node.get_engine_mut(&config_id).unwrap();
    let cache = engine.kernel().cache();
    let first_increment = cache
        .borrow()
        .instrument(&instrument_id)
        .unwrap()
        .price_increment();
    engine.reset().unwrap();

    catalog
        .write_to_parquet(&[quote_at(instrument_id, 1_500)], None, None, None)
        .unwrap();
    let second = node.run().unwrap();
    let second_increment = cache
        .borrow()
        .instrument(&instrument_id)
        .unwrap()
        .price_increment();

    assert_eq!(first[0].backtest_start, Some(2_500.into()));
    assert_eq!(first_increment, Price::from("0.05"));
    assert_eq!(second[0].backtest_start, Some(1_500.into()));
    assert_eq!(second_increment, Price::from("0.01"));
}

#[rstest]
fn test_catalog_reselects_starting_definition_after_failed_startup(
    instrument_versions: [InstrumentAny; 2],
    #[values(None, Some(1))] chunk_size: Option<usize>,
    #[values(false, true)] raise_exception: bool,
) {
    let instrument_id = instrument_versions[0].id();
    let (dir, catalog) = create_instrument_catalog(instrument_versions.into());
    let path = dir.path().to_str().unwrap();
    let quote = quote_at(instrument_id, 2_500);
    let catalog_quote = quote_at(instrument_id, if raise_exception { 3_000 } else { 2_500 });

    catalog
        .write_to_parquet(&[catalog_quote], None, None, None)
        .unwrap();
    let book = catalog_data_config(path, instrument_id, NautilusDataType::OrderBookDelta, None);
    let config = BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(vec![data_config(path, instrument_id), book])
        .maybe_chunk_size(chunk_size)
        .raise_exception(raise_exception)
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();

    if raise_exception {
        node.get_engine_mut(&config_id)
            .unwrap()
            .add_data(vec![Data::Quote(quote)], None, true, true)
            .unwrap();
    }

    let failed = node.run();
    let engine = node.get_engine(&config_id).unwrap();
    let failed_run_id = engine.run_id();
    let cache = engine.kernel().cache();
    let provisional_increment = cache
        .borrow()
        .instrument(&instrument_id)
        .unwrap()
        .price_increment();

    let delta = book_delta(
        instrument_id,
        BookAction::Add,
        OrderSide::Buy,
        "1000.00",
        RecordFlag::F_LAST as u8,
        1,
        1_500,
    );
    catalog
        .write_to_parquet(&[delta], None, None, None)
        .unwrap();

    let retry = node.run().unwrap();
    let retry_increment = cache
        .borrow()
        .instrument(&instrument_id)
        .unwrap()
        .price_increment();

    assert_eq!(failed_run_id, None);
    assert_eq!(provisional_increment, Price::from("0.01"));
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].backtest_start, Some(1_500.into()));
    assert_eq!(retry[0].iterations, if raise_exception { 3 } else { 2 });
    assert_eq!(retry_increment, Price::from("0.01"));

    let expected_quotes = if raise_exception {
        vec![catalog_quote, quote]
    } else {
        vec![catalog_quote]
    };

    assert_eq!(cache.borrow().quotes(&instrument_id), Some(expected_quotes));

    if raise_exception {
        assert!(failed.unwrap_err().to_string().starts_with(&format!(
            "No order book data found for instrument '{instrument_id}'",
        )));
    } else {
        assert!(failed.unwrap().is_empty());
    }
}

#[rstest]
fn test_empty_catalog_retry_discards_failed_catalog_batch(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let (_dir, path) = create_catalog_with_quotes(&instrument, 1, 2_500);
    let mut catalog = ParquetDataCatalog::builder().uri(&path).build().unwrap();
    let book = catalog_data_config(&path, instrument_id, NautilusDataType::OrderBookDelta, None);
    let config = BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(vec![data_config(&path, instrument_id), book])
        .chunk_size(1)
        .raise_exception(true)
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    let error = node.run().unwrap_err();
    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some(instrument_id.to_string().as_str()),
            None,
            None,
        )
        .unwrap();
    let results = node.run().unwrap();

    assert!(error.to_string().starts_with(&format!(
        "No order book data found for instrument '{instrument_id}'",
    )));
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].backtest_start, None);
    assert_eq!(results[0].iterations, 0);
}

#[rstest]
fn test_catalog_retry_after_later_chunk_fails(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let first = crypto_perpetual_ethusdt.clone();
    let mut second = crypto_perpetual_ethusdt;
    second.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let (first_id, second_id) = (first.id, second.id);
    let (dir, catalog) = create_instrument_catalog(vec![
        InstrumentAny::CryptoPerpetual(first),
        InstrumentAny::CryptoPerpetual(second),
    ]);
    let path = dir.path().to_str().unwrap();

    let [first_book, second_book] = [first_id, second_id].map(|id| {
        book_delta(
            id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            RecordFlag::F_LAST as u8,
            1,
            1_500,
        )
    });

    let quote = quote_at(second_id, 2_500);
    catalog
        .write_to_parquet(&[first_book], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&[quote], None, None, None)
        .unwrap();

    let book = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(path.to_string(), None, None))
        .instrument_ids(vec![first_id, second_id])
        .build()
        .unwrap();
    let config = BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(vec![book, data_config(path, second_id)])
        .chunk_size(1)
        .raise_exception(true)
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    let error = node.run().unwrap_err();
    assert!(error.to_string().starts_with(&format!(
        "No order book data found for instrument '{second_id}'",
    )));
    let engine = node.get_engine_mut(&config_id).unwrap();
    assert_eq!(engine.backtest_start(), Some(1_500.into()));
    engine.reset().unwrap();
    let cache = engine.kernel().cache();
    catalog
        .write_to_parquet(&[second_book], None, None, None)
        .unwrap();

    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 3);
    assert_eq!(cache.borrow().quotes(&second_id), Some(vec![quote]));
}

#[rstest]
fn test_standalone_instrument_query_keeps_pre_start_definition(
    instrument_versions: [InstrumentAny; 2],
) {
    let instrument_id = instrument_versions[0].id();
    let (dir, _catalog) = create_instrument_catalog(instrument_versions.into());
    let data = catalog_data_config(
        dir.path().to_str().unwrap(),
        instrument_id,
        NautilusDataType::Instrument,
        None,
    );

    let rows =
        BacktestNode::load_data_config(&data, Some(1_250.into()), Some(1_500.into())).unwrap();

    let [Data::Instrument(definition)] = rows.as_slice() else {
        panic!("Expected one instrument definition, received {rows:?}");
    };

    assert_eq!(definition.id(), instrument_id);
    assert_eq!(
        Instrument::ts_init(definition.as_ref()),
        UnixNanos::from(1_000),
    );
    assert_eq!(definition.price_increment(), Price::from("0.01"));
}

#[rstest]
fn test_catalog_rejects_conflicting_starting_definitions(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument_id = crypto_perpetual_ethusdt.id;
    let mut conflicting = crypto_perpetual_ethusdt.clone();
    conflicting.price_increment = Price::from("0.05");
    let (dir, _catalog) = create_instrument_catalog(vec![
        InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt),
        InstrumentAny::CryptoPerpetual(conflicting),
    ]);

    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data_config(
            dir.path().to_str().unwrap(),
            instrument_id,
        )])
        .raise_exception(true)
        .build()
        .unwrap();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    assert_eq!(
        node.build().unwrap_err().to_string(),
        format!("Instrument {instrument_id} is already registered with a different definition"),
    );
}

#[rstest]
fn test_load_catalog(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let config = data_config(&catalog_path, instrument.id());
    let mut catalog = BacktestNode::load_catalog(&config).unwrap();

    let instruments = catalog.instruments(&CatalogInstrumentQuery::new()).unwrap();
    assert_eq!(instruments.len(), 1);
}

#[rstest]
#[case::oneshot(None)]
#[case::streaming(Some(2))]
fn test_node_uses_extended_catalog_factories(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] chunk_size: Option<usize>,
) {
    let mut updated = crypto_perpetual_ethusdt.clone();
    updated.ts_init = UnixNanos::from(2_000_000_000);
    updated.price_increment = Price::from("0.05");
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);
    ParquetDataCatalog::builder()
        .uri(&catalog_path)
        .build()
        .unwrap()
        .write_instruments(vec![InstrumentAny::CryptoPerpetual(updated)])
        .unwrap();

    let expected_quotes =
        BacktestNode::load_data_config(&data_config(&catalog_path, instrument.id()), None, None)
            .unwrap()
            .into_iter()
            .rev()
            .map(|data| match data {
                Data::Quote(quote) => quote,
                _ => panic!("Expected a quote"),
            })
            .collect::<Vec<_>>();

    let connections = Arc::new(Mutex::new(Vec::new()));
    let factory_connections = Arc::clone(&connections);
    let factory: CatalogFactory = Arc::new(move |config| {
        factory_connections.lock().unwrap().push(config.uri.clone());
        let catalog = ParquetDataCatalog::builder().uri(&catalog_path).build()?;
        Ok(Box::new(catalog))
    });

    let factories = extend_catalog_factories([("Indexed".to_string(), factory)]).unwrap();

    let catalog = DataCatalogConfig::new(
        "indexed://quotes".to_string(),
        None,
        Some(CatalogBackendType::External("Indexed".to_string())),
    );

    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(catalog)
        .instrument_id(instrument.id())
        .build()
        .unwrap();
    let run = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .maybe_chunk_size(chunk_size)
        .raise_exception(true)
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let run_id = run.id().to_string();
    let mut node = BacktestNode::builder(vec![run])
        .with_catalog_factories(factories)
        .build()
        .unwrap();

    assert!(node.get_engines().is_empty());
    node.build().unwrap();
    assert_eq!(*connections.lock().unwrap(), vec!["indexed://quotes"]);

    let results = node.run().unwrap();
    let engine = node.get_engine(&run_id).unwrap();
    let cache = engine.kernel().cache();
    let cache = cache.borrow();
    let cached_instrument = cache.instrument(&instrument.id()).unwrap();

    assert_eq!(
        *connections.lock().unwrap(),
        vec!["indexed://quotes", "indexed://quotes"],
    );
    assert_eq!(
        serde_json::to_value(cached_instrument).unwrap(),
        serde_json::to_value(&instrument).unwrap(),
    );
    assert_eq!(cache.quotes(&instrument.id()), Some(expected_quotes));
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 5);
}

#[rstest]
fn test_node_rejects_unregistered_builtin_catalog_factory(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let temp_dir = TempDir::new().unwrap();
    let data = data_config(
        temp_dir.path().to_str().unwrap(),
        crypto_perpetual_ethusdt.id(),
    );
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .raise_exception(true)
        .build()
        .unwrap();
    let mut node = BacktestNode::builder(vec![config])
        .with_catalog_factories(CatalogFactoryRegistry::new())
        .build()
        .unwrap();

    let error = node.build().unwrap_err();

    assert_eq!(
        error.to_string(),
        "No catalog factory registered for 'Parquet'",
    );
}

#[rstest]
#[case::params(
    CatalogBackendType::Parquet,
    Some(Params::new(indexmap::IndexMap::from([(
        "unsupported_setting".to_string(), serde_json::json!(7),
    )]))),
    "Unknown Parquet catalog param 'unsupported_setting': this catalog takes no params",
)]
#[case::backend(
    CatalogBackendType::External("Unregistered".to_string()),
    None,
    "No catalog factory registered for 'Unregistered'",
)]
fn test_node_passes_catalog_settings_to_instrument_and_data_loading(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] backend: CatalogBackendType,
    #[case] params: Option<Params>,
    #[case] expected_error: &str,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);
    let catalog = DataCatalogConfig::new(catalog_path, None, Some(backend)).with_params(params);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(catalog)
        .instrument_id(instrument.id())
        .build()
        .unwrap();
    let run = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data.clone()])
        .raise_exception(true)
        .build()
        .unwrap();
    let mut node = BacktestNode::new(vec![run]).unwrap();

    let instrument_error = node.build().unwrap_err().to_string();
    let data_error = BacktestNode::load_data_config(&data, None, None)
        .unwrap_err()
        .to_string();

    assert_eq!(instrument_error, expected_error);
    assert_eq!(data_error, instrument_error);
}

#[rstest]
fn test_load_data_config(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let config = data_config(&catalog_path, instrument.id());
    let data = BacktestNode::load_data_config(&config, None, None).unwrap();

    assert_eq!(data.len(), 5);
}

#[rstest]
fn test_load_data_config_with_time_bounds(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let base_ts = 1_000_000_000_u64;
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 10, base_ts);

    let config = data_config(&catalog_path, instrument.id());
    let data = BacktestNode::load_data_config(
        &config,
        Some(UnixNanos::from(base_ts + 3_000_000_000)),
        Some(UnixNanos::from(base_ts + 6_000_000_000)),
    )
    .unwrap();

    assert_eq!(data.len(), 4);
}

#[rstest]
#[case::conflicting_instrument(Some("BTCUSDT-PERP.BINANCE"), None, true)]
#[case::unconfigured_venue(Some("BTCUSD.BYBIT"), None, true)]
#[case::empty_instruments(None, Some(vec![]), true)]
#[case::bar_spec(Some("ETHUSDT-PERP.BINANCE"), None, false)]
fn test_backtest_bar_instrument_selection(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] instrument_id: Option<&str>,
    #[case] instrument_ids: Option<Vec<InstrumentId>>,
    #[case] explicit: bool,
) {
    let selected = crypto_perpetual_ethusdt;
    let mut other = selected.clone();
    other.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let (selected_id, other_id) = (selected.id, other.id);
    let (dir, catalog) = create_instrument_catalog(vec![
        InstrumentAny::CryptoPerpetual(selected),
        InstrumentAny::CryptoPerpetual(other),
    ]);
    let spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);
    let other_spec = BarSpecification::new(5, BarAggregation::Minute, PriceType::Last);
    let price = Price::from("1000.00");
    let ts = UnixNanos::from(300_000_000_000);

    let bars = [
        (selected_id, spec),
        (other_id, spec),
        (selected_id, other_spec),
    ]
    .map(|(id, spec)| {
        let bar_type = BarType::new(id, spec, AggregationSource::External);

        Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from("1.000"),
            ts,
            ts,
        )
    });

    for bar in &bars {
        catalog
            .write_to_parquet(std::slice::from_ref(bar), None, None, None)
            .unwrap();
    }

    let bar_types = explicit.then(|| vec![bars[0].bar_type.to_string()]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::Bar)
        .catalog(DataCatalogConfig::new(
            dir.path().to_str().unwrap().to_string(),
            None,
            None,
        ))
        .maybe_instrument_id(instrument_id.map(InstrumentId::from))
        .maybe_instrument_ids(instrument_ids)
        .bar_spec(spec)
        .maybe_bar_types(bar_types)
        .build()
        .unwrap();
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .raise_exception(true)
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    let cache = node.get_engine(&config_id).unwrap().kernel().cache();
    let registered_ids: Vec<_> = cache
        .borrow()
        .instrument_ids(None)
        .into_iter()
        .copied()
        .collect();

    let results = node.run().unwrap();

    assert_eq!(registered_ids, [selected_id]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 1);
    assert_eq!(cache.borrow().bars(&bars[0].bar_type), Some(vec![bars[0]]));
}

#[rstest]
fn test_multiple_data_configs_mixed_types(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let base_ts = 1_000_000_000_u64;
    let (_temp_dir, catalog_path) =
        create_catalog_with_quotes_and_trades(&instrument, 10, 10, base_ts);

    let quote_data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(catalog_path.clone(), None, None))
        .instrument_id(instrument.id())
        .build()
        .unwrap();
    let trade_data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::TradeTick)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument.id())
        .build()
        .unwrap();

    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![quote_data, trade_data])
        .build()
        .unwrap();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();

    // Should process both quotes and trades (10 + 10 = 20)
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 20);
}

#[rstest]
fn test_multiple_data_configs_share_one_matching_engine(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) =
        create_catalog_with_quotes_and_trades(&instrument, 10, 10, 1_000_000_000);

    let quote_data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(catalog_path.clone(), None, None))
        .instrument_id(instrument.id())
        .build()
        .unwrap();
    let trade_data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::TradeTick)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument.id())
        .build()
        .unwrap();
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![quote_data, trade_data])
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let config_id = config.id().to_string();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    node.get_engine_mut(&config_id)
        .unwrap()
        .add_strategy(MarketOrderStrategy::new(instrument.id()))
        .unwrap();
    node.run().unwrap();

    // Both configs load the instrument, and its first matching engine (raw ID 1) is kept
    let engine = node.get_engine(&config_id).unwrap();
    let cache = engine.kernel().cache.borrow();
    let venue_order_ids: Vec<String> = cache
        .orders(None, None, None, None, None)
        .iter()
        .filter_map(|order| order.venue_order_id())
        .map(|id| id.to_string())
        .collect();
    assert_eq!(venue_order_ids, vec!["BINANCE-1-1".to_string()]);
}

#[rstest]
fn test_run_streaming_multiple_data_configs(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let base_ts = 1_000_000_000_u64;
    let (_temp_dir, catalog_path) =
        create_catalog_with_quotes_and_trades(&instrument, 10, 10, base_ts);

    let quote_data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(catalog_path.clone(), None, None))
        .instrument_id(instrument.id())
        .build()
        .unwrap();
    let trade_data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::TradeTick)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument.id())
        .build()
        .unwrap();

    // chunk_size=3 spans the 20 events over several chunks
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![quote_data, trade_data])
        .chunk_size(3)
        .build()
        .unwrap();
    let config_id = config.id().to_string();

    let timestamps = Rc::new(RefCell::new(Vec::new()));
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    node.get_engine_mut(&config_id)
        .unwrap()
        .add_strategy(RecordingStrategy::new(
            instrument.id(),
            Rc::clone(&timestamps),
        ))
        .unwrap();

    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 20);

    // Trades sit 500ms after each quote, so both configs must arrive interleaved
    let expected: Vec<UnixNanos> = (0..10_u64)
        .flat_map(|i| {
            let ts = base_ts + i * 1_000_000_000;
            [UnixNanos::from(ts), UnixNanos::from(ts + 500_000_000)]
        })
        .collect();

    assert_eq!(*timestamps.borrow(), expected);
}

#[rstest]
fn test_data_config_time_bounds_intersect_with_run_bounds(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let base_ts = 1_000_000_000_u64;
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 20, base_ts);

    // Data config restricts to [5s, 15s]
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument.id())
        .start_time(UnixNanos::from(base_ts + 5_000_000_000))
        .end_time(UnixNanos::from(base_ts + 15_000_000_000))
        .build()
        .unwrap();

    // Run config restricts to [3s, 10s]
    // Effective range should be max(5,3)=5s to min(15,10)=10s -> 6 data points
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .start(UnixNanos::from(base_ts + 3_000_000_000))
        .end(UnixNanos::from(base_ts + 10_000_000_000))
        .build()
        .unwrap();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 6);
}

#[rstest]
fn test_empty_catalog_data_handled_gracefully(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(None, Some(1))] chunk_size: Option<usize>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let base_ts = 1_000_000_000_u64;
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, base_ts);

    // Query time range with no data (far in the future)
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument.id())
        .start_time(UnixNanos::from(999_000_000_000_u64))
        .end_time(UnixNanos::from(999_999_000_000_u64))
        .build()
        .unwrap();

    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .maybe_chunk_size(chunk_size)
        .build()
        .unwrap();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 0);
    assert_eq!(
        results[0].backtest_start,
        chunk_size.is_none().then_some(UnixNanos::default()),
    );
}

#[rstest]
#[case::inferred_versioned(None, 2_500, 2_000, "0.05")]
#[case::bounded_single_definition(Some(2_250), 2_250, 1_000, "0.01")]
fn test_empty_catalog_replays_preloaded_data(
    instrument_versions: [InstrumentAny; 2],
    #[values(None, Some(1))] chunk_size: Option<usize>,
    #[case] start: Option<u64>,
    #[case] expected_start: u64,
    #[case] expected_definition_ts: u64,
    #[case] expected_increment: &str,
) {
    let [first, second] = instrument_versions;
    let instrument_id = first.id();

    let definitions = if start.is_some() {
        vec![first]
    } else {
        vec![first, second]
    };

    let (dir, _catalog) = create_instrument_catalog(definitions);
    let data = catalog_data_config(
        dir.path().to_str().unwrap(),
        instrument_id,
        NautilusDataType::Instrument,
        Some(2_250.into()),
    );
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .maybe_start(start.map(UnixNanos::from))
        .end(2_750.into())
        .maybe_chunk_size(chunk_size)
        .raise_exception(true)
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    let engine = node.get_engine_mut(&config_id).unwrap();
    let cache = engine.kernel().cache();

    let quote = quote_at(instrument_id, 2_500);
    engine
        .add_data(vec![Data::Quote(quote)], None, true, false)
        .unwrap();

    let results = node.run().unwrap();

    let [result] = results.as_slice() else {
        panic!("Expected one run result, received {results:?}");
    };

    let cache = cache.borrow();
    let definition = cache.instrument(&instrument_id).unwrap();
    assert_eq!(result.backtest_start, Some(UnixNanos::from(expected_start)));
    assert_eq!(result.iterations, 1);
    assert_eq!(cache.quote(&instrument_id), Some(&quote));
    assert_eq!(
        Instrument::ts_init(definition),
        UnixNanos::from(expected_definition_ts)
    );
    assert_eq!(
        definition.price_increment(),
        Price::from(expected_increment)
    );
}

#[rstest]
fn test_l2_venue_without_book_data_rejected(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let venue_config = BacktestVenueConfig::builder()
        .name(Ustr::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec!["1_000_000 USDT".to_string()])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
        .build()
        .unwrap();

    // QuoteTick data only, no order book data for L2 venue
    let data = data_config(&catalog_path, instrument.id());
    let config = BacktestRunConfig::builder()
        .venues(vec![venue_config])
        .data(vec![data])
        .build()
        .unwrap();

    let result = BacktestNode::new(vec![config]);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("no order book data configured")
    );
}

#[rstest]
#[case(NautilusDataType::OrderBookDelta)]
#[case(NautilusDataType::OrderBookDepth)]
fn test_l2_venue_with_book_data_accepted(#[case] data_type: NautilusDataType) {
    let venue_config = BacktestVenueConfig::builder()
        .name(Ustr::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec!["1_000_000 USDT".to_string()])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
        .build()
        .unwrap();

    let book_data = BacktestDataConfig::builder()
        .data_type(data_type)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .build()
        .unwrap();

    let config = BacktestRunConfig::builder()
        .venues(vec![venue_config])
        .data(vec![book_data])
        .build()
        .unwrap();

    assert!(BacktestNode::new(vec![config]).is_ok());
}

#[rstest]
fn test_l2_streaming_accepts_quote_chunk_after_book_chunk(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let temp_dir = TempDir::new().unwrap();
    let catalog_path = temp_dir.path().to_str().unwrap().to_string();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    let delta = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Buy,
            Price::from("1000.00"),
            Quantity::from("1.000"),
            1,
        ),
        RecordFlag::F_LAST as u8,
        1,
        UnixNanos::from(1_000_000_000),
        UnixNanos::from(1_000_000_000),
    );

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("1000.00"),
        Price::from("1000.10"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(2_000_000_000),
        UnixNanos::from(2_000_000_000),
    );

    catalog.write_instruments(vec![instrument]).unwrap();
    catalog
        .write_to_parquet(&[delta], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&[quote], None, None, None)
        .unwrap();

    let venue = BacktestVenueConfig::builder()
        .name(Ustr::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec!["1_000_000 USDT".to_string()])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
        .build()
        .unwrap();
    let book_data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path.clone(), None, None))
        .instrument_id(instrument_id)
        .build()
        .unwrap();
    let quote_data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .build()
        .unwrap();
    let config = BacktestRunConfig::builder()
        .venues(vec![venue])
        .data(vec![book_data, quote_data])
        .chunk_size(1)
        .build()
        .unwrap();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 2);
}

#[rstest]
fn test_streaming_same_timestamp_events(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let temp_dir = TempDir::new().unwrap();
    let catalog_path = temp_dir.path().to_str().unwrap().to_string();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    catalog.write_instruments(vec![instrument.clone()]).unwrap();

    let instrument_id = instrument.id();
    let base_ts = 1_000_000_000_u64;

    // Create 12 quotes where groups of 3 share the same timestamp,
    // so chunk_size=5 would split a same-ts group without alignment
    let quotes: Vec<QuoteTick> = (0..12)
        .map(|i| {
            let ts = base_ts + (i / 3) as u64 * 1_000_000_000;
            let mid = 1000.0 + (i as f64 * 0.5);

            QuoteTick::new(
                instrument_id,
                Price::from(format!("{:.2}", mid - 0.05).as_str()),
                Price::from(format!("{:.2}", mid + 0.05).as_str()),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                UnixNanos::from(ts),
                UnixNanos::from(ts),
            )
        })
        .collect();

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    let data = data_config(&catalog_path, instrument_id);
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .chunk_size(5)
        .build()
        .unwrap();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 12);
}
