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
    any::Any,
    cell::RefCell,
    process::Command,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use ahash::AHashMap;
use log::LevelFilter;
use nautilus_backtest::{
    config::{
        BacktestDataConfig, BacktestEngineConfig, BacktestRunConfig, BacktestVenueConfig,
        SimulatedVenueConfig,
    },
    engine::BacktestEngine,
    modules::{
        AccountAdjustmentOutcome, ExchangeContext, SimulationModule, SimulationModuleHandle,
        SimulationModuleResult,
    },
    node::BacktestNode,
};
use nautilus_common::{
    actor::{DataActor, DataActorNative},
    component::component_state,
    enums::ComponentState,
    logging::{
        arm_shutdown_on_error, config::LoggerConfig, logging_clear_bypass, logging_set_bypass,
        logging_shutdown, take_shutdown_on_error_trigger, writer::FileWriterConfig,
    },
    messages::data::{
        DataCommand, DataResponse, DataResponseEnvelope, RequestCommand, RequestQuotes,
    },
    msgbus::{BusTap, Endpoint, MStr, Topic, switchboard::get_quotes_topic},
    runner::{DataCommandSender, SyncDataCommandSender},
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_data::engine::DataEngine;
use nautilus_execution::{
    engine::stubs::StubExecutionClient,
    models::fee::{FeeModelAny, MakerTakerFeeModel},
};
use nautilus_model::{
    data::{
        Data, DataBatch, NautilusDataType, NautilusRecordType, QuoteTick,
        stubs::quote_ethusdt_binance,
    },
    enums::{AccountType, BookType, OmsType},
    identifiers::{AccountId, ClientId, InstrumentId, StrategyId, Venue},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    types::{Money, Price},
};
use nautilus_persistence::{
    catalog::{
        session::DataBatchQueryResult,
        traits::{CatalogReader, CatalogWriter, DataCatalog, RecordBatch},
        types::{CatalogInstrumentQuery, CatalogQuery},
        worker::CatalogReadTimeout,
    },
    config::DataCatalogConfig,
};
use nautilus_system::config::{RotationConfig, StreamingConfig};
use nautilus_trading::{StrategyConfig, StrategyCore, nautilus_strategy};
use rstest::rstest;
use tempfile::TempDir;
use ustr::Ustr;

use super::*;

#[rstest]
fn test_logging_bypass_resumes_across_node_sessions() {
    const CHILD: &str = "NAUTILUS_TEST_NODE_LOGGING_BYPASS_CHILD";

    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "backtest_node::lifecycle::test_logging_bypass_resumes_across_node_sessions",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let directory = TempDir::new().unwrap();
    let log_path = directory.path().join("sessions.log");
    let second_log_path = directory.path().join("second-session.log");

    let file_config = FileWriterConfig {
        directory: Some(directory.path().to_str().unwrap().to_string()),
        file_name: Some("sessions".to_string()),
        ..Default::default()
    };

    let first_logging = LoggerConfig {
        stdout_level: LevelFilter::Off,
        fileout_level: LevelFilter::Info,
        component_level: [(Ustr::from("SessionFilter"), LevelFilter::Error)].into(),
        file_config: Some(file_config.clone()),
        ..Default::default()
    };

    let second_logging = LoggerConfig {
        component_level: AHashMap::new(),
        file_config: Some(FileWriterConfig {
            file_name: Some("second-session".to_string()),
            ..file_config
        }),
        ..first_logging.clone()
    };

    let run_config = |logging| {
        let engine = BacktestEngineConfig::builder().logging(logging).build();
        BacktestRunConfig::builder()
            .venues(vec![binance_venue_config()])
            .data(Vec::new())
            .engine(engine)
            .raise_exception(true)
            .build()
            .unwrap()
    };

    logging_set_bypass();
    let first_config = run_config(first_logging);
    let mut first = BacktestNode::new(vec![first_config]).unwrap();
    first.build().unwrap();
    arm_shutdown_on_error(true);
    log::error!(target: "SessionError", "First session error");
    let trigger = take_shutdown_on_error_trigger().unwrap();
    first.dispose();

    assert_eq!(trigger.component, Ustr::from("SessionError"));
    assert_eq!(trigger.message, "First session error");
    assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "");
    assert!(logging_clear_bypass());
    assert!(
        logging_clear_bypass(),
        "the same session setting must be repeatable"
    );

    let second_config = run_config(second_logging);
    let mut second = BacktestNode::new(vec![second_config]).unwrap();
    second.build().unwrap();
    log::info!(target: "SessionFilter", "Filtered second session record");
    logging_set_bypass();
    log::info!("Muted second session record");
    assert!(logging_clear_bypass());
    log::info!("Resumed second session record");
    second.dispose();
    logging_shutdown();
    assert!(!logging_clear_bypass());
    log::info!("Record after shutdown");

    let contents = std::fs::read_to_string(log_path).unwrap();
    assert!(!second_log_path.exists());
    assert_eq!(contents.matches("Building system kernel").count(), 1);
    assert_eq!(contents.matches("First session error").count(), 0);
    assert_eq!(
        contents.matches("Filtered second session record").count(),
        0
    );
    assert_eq!(contents.matches("Muted second session record").count(), 0);
    assert_eq!(contents.matches("Resumed second session record").count(), 1);
    assert_eq!(contents.matches("Record after shutdown").count(), 0);
}

#[rstest]
#[case::constructor(false)]
#[case::builder(true)]
fn test_node_rejects_empty_configs(#[case] use_builder: bool) {
    let result = if use_builder {
        BacktestNode::builder(vec![]).build()
    } else {
        BacktestNode::new(vec![])
    };

    assert_eq!(
        result.unwrap_err().to_string(),
        "At least one run config is required",
    );
}

#[rstest]
fn test_multiple_run_configs_rejected() {
    let config1 = BacktestRunConfig::builder()
        .id("run-1".to_string())
        .venues(vec![binance_venue_config()])
        .data(vec![])
        .build()
        .unwrap();
    let config2 = BacktestRunConfig::builder()
        .id("run-2".to_string())
        .venues(vec![binance_venue_config()])
        .data(vec![])
        .build()
        .unwrap();

    let result = BacktestNode::new(vec![config1, config2]);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Only one run config")
    );
}

#[rstest]
fn test_build_rejects_venue_without_fee_model() {
    let venue = BacktestVenueConfig::builder()
        .name("SIM")
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec!["1_000_000 USD".to_string()])
        .build()
        .unwrap();
    let config = BacktestRunConfig::builder()
        .venues(vec![venue])
        .data(Vec::new())
        .raise_exception(true)
        .build()
        .unwrap();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    let err = node.build().unwrap_err();
    assert!(
        err.to_string().contains("explicit fee_model"),
        "unexpected error: {err}"
    );
}

#[rstest]
#[case(true)]
#[case(false)]
fn test_build_respects_raise_exception(#[case] raise_exception: bool) {
    let temp_dir = TempDir::new().unwrap();
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(
            temp_dir.path().to_str().unwrap().to_string(),
            None,
            None,
        ))
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .build()
        .unwrap();
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .raise_exception(raise_exception)
        .build()
        .unwrap();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    let result = node.build();

    assert_eq!(result.is_err(), raise_exception);

    if let Err(e) = result {
        assert!(
            e.to_string().contains("No instruments found"),
            "unexpected error: {e:#}"
        );
    }

    assert!(node.get_engines().is_empty());
}

#[rstest]
#[case(true)]
#[case(false)]
fn test_run_respects_raise_exception(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] raise_exception: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 1, 1_000_000_000);
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data_config(&catalog_path, instrument_id)])
        .raise_exception(raise_exception)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    node.get_engine_mut(&config_id)
        .unwrap()
        .add_strategy(FailingStartStrategy::new())
        .unwrap();

    let result = node.run();

    assert_eq!(result.is_err(), raise_exception);

    match result {
        Ok(results) => assert!(results.is_empty()),
        Err(e) => assert!(
            e.to_string()
                .contains("simulated backtest strategy start failure"),
            "unexpected error: {e:#}"
        ),
    }
}

#[rstest]
fn test_run_clears_data_after_suppressed_error(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 1, 1_000_000_000);
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data_config(&catalog_path, instrument_id)])
        .raise_exception(false)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    node.get_engine_mut(&config_id)
        .unwrap()
        .add_strategy(FailingStartStrategy::new())
        .unwrap();

    let failed_results = node.run().unwrap();

    assert!(failed_results.is_empty());

    let engine = node.get_engine_mut(&config_id).unwrap();
    engine.reset().unwrap();
    engine.clear_strategies().unwrap();

    let results = node.run().unwrap();

    let [result] = results.as_slice() else {
        panic!("expected one BacktestResult");
    };

    assert_eq!(result.iterations, 1);
}

#[rstest]
#[case::constructor(false)]
#[case::builder(true)]
fn test_node_validates_venue_exists_for_instruments(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] use_builder: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    // A venue config for a different venue leaves the BINANCE instrument unmatched.
    let other_venue = BacktestVenueConfig::builder()
        .name(Ustr::from("OKX"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec!["1_000_000 USDT".to_string()])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
        .build()
        .unwrap();

    let config = BacktestRunConfig::builder()
        .venues(vec![other_venue])
        .data(vec![data_config(&catalog_path, instrument.id())])
        .build()
        .unwrap();

    let result = if use_builder {
        BacktestNode::builder(vec![config]).build()
    } else {
        BacktestNode::new(vec![config])
    };

    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "No venue config found for venue 'BINANCE' (required by instrument {})",
            instrument.id(),
        ),
    );
}

#[rstest]
fn test_build_creates_engine_and_is_idempotent(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), None);
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    node.build().unwrap();
    assert!(node.get_engine(&config_id).is_some());
    assert_eq!(node.get_engines().len(), 1);

    node.build().unwrap();
    assert!(node.get_engine(&config_id).is_some());
    assert_eq!(node.get_engines().len(), 1);
}

#[rstest]
fn test_run_oneshot(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 10, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), None);
    let config_id = config.id().to_string();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();

    let engine = node.get_engine_mut(&config_id).unwrap();
    engine
        .add_strategy(CountingStrategy::new(instrument.id()))
        .unwrap();

    let results = node.run().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 10);
}

#[rstest]
fn test_run_auto_builds(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), None);

    let mut node = BacktestNode::new(vec![config]).unwrap();

    // Don't call build() - run() should auto-build
    let results = node.run().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 5);
}

#[rstest]
fn test_run_oneshot_with_time_bounds(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let base_ts = 1_000_000_000_u64;
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 10, base_ts);

    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument.id())
        .build()
        .unwrap();

    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .start(UnixNanos::from(base_ts + 3_000_000_000))
        .end(UnixNanos::from(base_ts + 7_000_000_000))
        .build()
        .unwrap();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 5);
}

#[rstest]
fn test_run_oneshot_loads_funding_rates_from_catalog(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path, funding_rates) =
        create_catalog_with_funding_rates(&instrument, 1_000_000_000);

    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::FundingRateUpdate)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument.id())
        .build()
        .unwrap();
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .dispose_on_completion(false)
        .build()
        .unwrap();
    let config_id = config.id().to_string();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();
    let engine = node.get_engine(&config_id).unwrap();
    let cache = engine.kernel().cache.borrow();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, funding_rates.len());
    assert_eq!(
        cache.funding_rate(&instrument.id()),
        Some(funding_rates.last().unwrap())
    );
}

#[rstest]
#[case::even_chunks(5)]
#[case::uneven_chunks(7)]
fn test_run_streaming(crypto_perpetual_ethusdt: CryptoPerpetual, #[case] chunk_size: usize) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 20, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), Some(chunk_size));

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 20);
}

#[rstest]
#[case::queued_streaming(Some(1), false, false)]
#[case::direct_streaming(Some(1), true, false)]
#[case::queued_oneshot(None, false, false)]
#[case::worker_timeout(Some(1), false, true)]
fn test_run_settles_historical_quotes_before_replay(
    #[case] chunk_size: Option<usize>,
    #[case] direct: bool,
    #[case] fail_with_timeout: bool,
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);
    let start = UnixNanos::from(2_500_000_000);

    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data_config(&catalog_path, instrument.id())])
        .maybe_chunk_size(chunk_size)
        .dispose_on_completion(false)
        .start(start)
        .raise_exception(true)
        .build()
        .unwrap();

    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    let replies = Rc::new(RefCell::new(Vec::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let engine = node.get_engine_mut(&config_id).unwrap();
    let stop_counter = register_stop_counter(engine);
    let catalog = ParquetDataCatalog::builder()
        .uri(&catalog_path)
        .build()
        .unwrap();
    engine.kernel().data_engine.borrow_mut().register_catalog(
        Box::new(HistoricalQuoteCatalog {
            catalog: Box::new(catalog),
            calls: Arc::clone(&calls),
            fork: false,
            fail_with_timeout: Arc::new(AtomicBool::new(fail_with_timeout)),
        }),
        None,
    );

    let direct_engine = direct.then(|| Rc::clone(&engine.kernel().data_engine));
    let strategy_id = StrategyId::from("HISTORICAL-001");
    engine
        .add_strategy(HistoricalQuoteStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                order_id_tag: Some("001".to_owned()),
                manage_stop: fail_with_timeout,
                ..Default::default()
            }),
            instrument_id: instrument.id(),
            request_ids: Vec::new(),
            replies: Rc::clone(&replies),
            direct_engine,
        })
        .unwrap();

    msgbus::set_bus_tap(Rc::new(HistoricalQuoteTrace(Arc::clone(&calls))));
    let results = node.run();
    msgbus::clear_bus_tap();

    if fail_with_timeout {
        let error = results.unwrap_err();
        assert!(error.is::<CatalogReadTimeout>());
        assert!(error.to_string().starts_with("Timed out settling catalog "));
        let engine = node.get_engine_mut(&config_id).unwrap();
        let next_batch = UnixNanos::from(3_000_000_000);
        let resume_error = engine
            .run(Some(next_batch), Some(next_batch), None, true)
            .unwrap_err();

        assert_eq!(resume_error.to_string(), error.to_string());
        assert_eq!(engine.end().unwrap_err().to_string(), error.to_string());
        assert_eq!(stop_counter.stop_count(), 1);
        assert_eq!(engine.iteration(), 0);
        assert_eq!(engine.kernel().clock.borrow().timestamp_ns(), start);
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert!(replies.borrow().is_empty());
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .copied()
                .filter(|call| *call != "worker stopped")
                .collect::<Vec<_>>(),
            ["plan coverage", "worker session"],
        );

        assert_eq!(node.run().unwrap_err().to_string(), error.to_string());
        node.get_engine_mut(&config_id).unwrap().reset().unwrap();
        let replayed = Rc::new(RefCell::new(Vec::new()));
        let captured = Rc::clone(&replayed);
        msgbus::subscribe_quotes(
            get_quotes_topic(instrument.id()).into(),
            TypedHandler::from(move |quote: &QuoteTick| captured.borrow_mut().push(quote.ts_init)),
            None,
        );

        let results = node.run().unwrap();
        assert_eq!(results[0].iterations, 3);
        assert_eq!(
            replayed.borrow().as_slice(),
            [3_000_000_000, 4_000_000_000, 5_000_000_000].map(UnixNanos::from)
        );
        return;
    }

    let results = results.unwrap();

    assert_eq!(results[0].iterations, 3);

    let expected_calls: &[&str] = match (direct, chunk_size) {
        (true, _) => &["plan coverage", "eager read", "terminal reply"],
        (false, Some(_)) => &[
            "plan coverage",
            "worker session",
            "terminal reply",
            "plan coverage",
            "worker session",
            "terminal reply",
            "worker stopped",
        ],
        (false, None) => &[
            "plan coverage",
            "eager read",
            "terminal reply",
            "plan coverage",
            "eager read",
            "terminal reply",
        ],
    };

    assert_eq!(calls.lock().unwrap().as_slice(), expected_calls);
    let replies = replies.borrow();
    assert_eq!(replies.len(), if direct { 1 } else { 2 });

    for (id, ts, reply) in replies.iter() {
        assert_eq!(reply.correlation_id(), id);
        assert_eq!(*ts, start);
        assert!(reply.completed());
        assert_eq!(reply.failure_reason(), None);

        let Some(DataResponse::Quotes(response)) = reply.response() else {
            panic!("Expected a quote response, found {reply:?}");
        };

        assert_eq!(response.instrument_ids, [instrument.id()]);
        assert_eq!(response.start, Some(UnixNanos::from(1_000_000_000)));
        assert_eq!(response.end, Some(UnixNanos::from(2_000_000_000)));
        assert_eq!(
            response
                .data
                .iter()
                .map(|quote| (quote.ts_init, quote.bid_price))
                .collect::<Vec<_>>(),
            [
                (UnixNanos::from(1_000_000_000), Price::from("999.95")),
                (UnixNanos::from(2_000_000_000), Price::from("1000.45")),
            ]
        );
    }
}

#[rstest]
fn test_reset_settles_streaming_catalog_reads(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);
    let config = run_config(&catalog_path, instrument.id(), Some(1));
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    let engine = node.get_engine_mut(&config_id).unwrap();
    let catalog = ParquetDataCatalog::builder()
        .uri(&catalog_path)
        .build()
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    engine.kernel().data_engine.borrow_mut().register_catalog(
        Box::new(HistoricalQuoteCatalog {
            catalog: Box::new(catalog),
            calls: Arc::clone(&calls),
            fork: false,
            fail_with_timeout: Arc::new(AtomicBool::new(true)),
        }),
        None,
    );

    let start = UnixNanos::from(2_500_000_000);
    engine.run(Some(start), Some(start), None, true).unwrap();

    let request = RequestQuotes::new(
        instrument.id(),
        Some(UnixNanos::from(1_000_000_000).to_datetime_utc()),
        Some(UnixNanos::from(2_000_000_000).to_datetime_utc()),
        None,
        None,
        UUID4::new(),
        start,
        None,
    );

    SyncDataCommandSender.execute(DataCommand::Request(RequestCommand::Quotes(request)));

    assert!(engine.reset().unwrap_err().is::<CatalogReadTimeout>());
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|call| *call != "worker stopped")
            .collect::<Vec<_>>(),
        ["plan coverage", "worker session"]
    );
}

#[rstest]
fn test_final_catalog_timeout_leaves_output_for_reset(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    mut quote_ethusdt_binance: QuoteTick,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_catalog_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);
    let output_dir = TempDir::new().unwrap();
    let instance_id = UUID4::new();

    let mut engine = BacktestEngine::new(BacktestEngineConfig {
        instance_id: Some(instance_id),
        streaming: Some(StreamingConfig::new(
            output_dir.path().to_string_lossy().into_owned(),
            None,
            1_000,
            false,
            RotationConfig::NoRotation,
        )),
        bypass_logging: true,
        run_analysis: false,
        ..Default::default()
    })
    .unwrap();

    let start = UnixNanos::from(2_500_000_000);

    let request = RequestQuotes::new(
        instrument.id(),
        Some(UnixNanos::from(1_000_000_000).to_datetime_utc()),
        Some(UnixNanos::from(2_000_000_000).to_datetime_utc()),
        None,
        None,
        UUID4::new(),
        start,
        None,
    );

    let module = SimulationModuleHandle::new(DiagnosticsQuoteRequest(request));
    let venue = SimulatedVenueConfig::builder()
        .venue(instrument.id().venue)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .modules(vec![module])
        .build()
        .unwrap();
    engine.add_venue(venue).unwrap();
    engine.add_instrument(&instrument).unwrap();
    let stop_counter = register_stop_counter(&engine);
    let catalog = ParquetDataCatalog::builder()
        .uri(&catalog_path)
        .build()
        .unwrap();
    engine.kernel().data_engine.borrow_mut().register_catalog(
        Box::new(HistoricalQuoteCatalog {
            catalog: Box::new(catalog),
            calls: Arc::new(Mutex::new(Vec::new())),
            fork: false,
            fail_with_timeout: Arc::new(AtomicBool::new(true)),
        }),
        None,
    );

    engine.run(Some(start), Some(start), None, true).unwrap();
    quote_ethusdt_binance.instrument_id = instrument.id();
    quote_ethusdt_binance.ts_event = start;
    quote_ethusdt_binance.ts_init = start;
    let topic = get_quotes_topic(instrument.id());
    msgbus::publish_quote(topic, &quote_ethusdt_binance);

    let quotes = output_dir
        .path()
        .join("backtest")
        .join(instance_id.to_string())
        .join("quotes");
    let files: Vec<_> = std::fs::read_dir(quotes)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [partial] = files.try_into().unwrap();
    let destination = partial.with_extension("");
    std::fs::create_dir(&destination).unwrap();

    assert!(engine.end().unwrap_err().is::<CatalogReadTimeout>());
    assert_eq!(stop_counter.stop_count(), 1);
    let seal_error = engine.reset().unwrap_err().to_string();
    assert!(seal_error.contains("Failed to close streaming writer"));

    std::fs::remove_dir(destination).unwrap();
    assert_eq!(engine.reset().unwrap_err().to_string(), seal_error);
    let next = UnixNanos::from(3_000_000_000);
    assert_eq!(
        engine
            .run(Some(next), Some(next), None, true)
            .unwrap_err()
            .to_string(),
        seal_error,
    );
    assert_eq!(engine.kernel().clock.borrow().timestamp_ns(), start);
}

fn register_stop_counter(engine: &BacktestEngine) -> StubExecutionClient {
    let stop_counter = StubExecutionClient::new(
        ClientId::from("STOP-COUNT"),
        AccountId::from("STOP-COUNT-001"),
        Venue::from("STOP-COUNT"),
        OmsType::Netting,
        None,
    );

    engine
        .kernel()
        .exec_engine
        .borrow_mut()
        .register_client(Box::new(stop_counter.clone()))
        .unwrap();
    stop_counter
}

struct DiagnosticsQuoteRequest(RequestQuotes);

impl SimulationModule for DiagnosticsQuoteRequest {
    fn pre_process(&self, _: &Data) -> anyhow::Result<()> {
        Ok(())
    }

    fn process(&self, _: UnixNanos, _: &ExchangeContext) -> anyhow::Result<SimulationModuleResult> {
        Ok(SimulationModuleResult::NotReady)
    }

    fn acknowledge(&self, _: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
        Ok(())
    }

    fn log_diagnostics(&self) -> anyhow::Result<()> {
        SyncDataCommandSender.execute(DataCommand::Request(RequestCommand::Quotes(self.0.clone())));
        Ok(())
    }

    fn reset(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct HistoricalQuoteCatalog {
    catalog: DataCatalog,
    calls: Arc<Mutex<Vec<&'static str>>>,
    fork: bool,
    fail_with_timeout: Arc<AtomicBool>,
}

impl Drop for HistoricalQuoteCatalog {
    fn drop(&mut self) {
        if self.fork {
            self.calls.lock().unwrap().push("worker stopped");
        }
    }
}

impl CatalogReader for HistoricalQuoteCatalog {
    fn fork_query_catalog(&self) -> anyhow::Result<Option<DataCatalog>> {
        Ok(self.catalog.fork_query_catalog()?.map(|catalog| {
            Box::new(Self {
                catalog,
                calls: Arc::clone(&self.calls),
                fork: true,
                fail_with_timeout: Arc::clone(&self.fail_with_timeout),
            }) as DataCatalog
        }))
    }

    fn reset_session(&mut self) {
        self.catalog.reset_session();
    }

    fn instruments(
        &mut self,
        query: &CatalogInstrumentQuery,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        self.catalog.instruments(query)
    }

    fn query_batch(&mut self, query: &CatalogQuery) -> anyhow::Result<DataBatch> {
        self.calls.lock().unwrap().push("eager read");
        self.catalog.query_batch(query)
    }

    fn query_batch_session(
        &mut self,
        query: &CatalogQuery,
        chunk_size: Option<usize>,
    ) -> anyhow::Result<DataBatchQueryResult> {
        self.calls.lock().unwrap().push("worker session");

        if self.fail_with_timeout.swap(false, Ordering::Relaxed) {
            return Err(CatalogReadTimeout.into());
        }

        self.catalog.query_batch_session(query, chunk_size)
    }

    fn get_missing_intervals_for_request(
        &mut self,
        start: UnixNanos,
        end: UnixNanos,
        data_type: NautilusDataType,
        identifier: Option<&str>,
    ) -> anyhow::Result<Vec<(u64, u64)>> {
        self.calls.lock().unwrap().push("plan coverage");
        self.catalog
            .get_missing_intervals_for_request(start, end, data_type, identifier)
    }
}

impl CatalogWriter for HistoricalQuoteCatalog {
    fn write_instruments(&mut self, _: &[InstrumentAny]) -> anyhow::Result<()> {
        anyhow::bail!("Unexpected instrument write")
    }

    fn write_data(
        &mut self,
        _: &[Data],
        _: Option<UnixNanos>,
        _: Option<UnixNanos>,
        _: Option<Params>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("Unexpected data write")
    }

    fn write_records(
        &mut self,
        _: NautilusRecordType,
        _: &[RecordBatch],
        _: Option<Params>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("Unexpected record write")
    }

    fn record_empty_coverage(
        &mut self,
        _: NautilusDataType,
        _: Option<&str>,
        _: UnixNanos,
        _: UnixNanos,
    ) -> anyhow::Result<()> {
        anyhow::bail!("Unexpected coverage write")
    }
}

#[derive(Debug)]
struct HistoricalQuoteStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    request_ids: Vec<UUID4>,
    replies: Rc<RefCell<Vec<(UUID4, UnixNanos, DataResponseEnvelope)>>>,
    direct_engine: Option<Rc<RefCell<DataEngine>>>,
}

nautilus_strategy!(HistoricalQuoteStrategy);

impl DataActor for HistoricalQuoteStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let start = Some(UnixNanos::from(1_000_000_000).to_datetime_utc());
        let end = Some(UnixNanos::from(2_000_000_000).to_datetime_utc());

        if let Some(engine) = &self.direct_engine {
            let id = UUID4::new();
            let replies = Rc::clone(&self.replies);
            let clock = self.clock_rc();
            msgbus::register_response_handler(
                &id,
                TypedHandler::from(move |reply: &DataResponseEnvelope| {
                    replies
                        .borrow_mut()
                        .push((id, clock.borrow().timestamp_ns(), reply.clone()));
                }),
            );

            let mut engine = engine.borrow_mut();
            engine.execute_request(RequestCommand::Quotes(RequestQuotes::new(
                self.instrument_id,
                start,
                end,
                None,
                None,
                id,
                self.clock().timestamp_ns(),
                None,
            )))?;
            anyhow::ensure!(
                engine.request_pipeline_count() == 0,
                "Direct historical request did not settle synchronously"
            );
            self.request_ids.push(id);
        } else {
            for _ in 0..2 {
                let id = self.request_quotes(self.instrument_id, start, end, None, None, None)?;
                self.request_ids.push(id);
            }
        }

        Ok(())
    }

    fn on_data_response(&mut self, reply: &DataResponseEnvelope) -> anyhow::Result<()> {
        let mut replies = self.replies.borrow_mut();
        let id = self
            .request_ids
            .get(replies.len())
            .copied()
            .ok_or_else(|| anyhow::anyhow!("Request ID has not returned"))?;
        replies.push((id, self.clock().timestamp_ns(), reply.clone()));
        Ok(())
    }
}

struct HistoricalQuoteTrace(Arc<Mutex<Vec<&'static str>>>);

impl BusTap for HistoricalQuoteTrace {
    fn on_publish(&self, _: MStr<Topic>, _: &dyn Any) {}

    fn on_send(&self, _: MStr<Endpoint>, _: &dyn Any) {}

    fn on_response(&self, _: &UUID4, message: &dyn Any) {
        if let Some(reply) = message.downcast_ref::<DataResponseEnvelope>()
            && reply.completed()
            && matches!(reply.response(), Some(DataResponse::Quotes(_)))
        {
            self.0.lock().unwrap().push("terminal reply");
        }
    }
}

#[rstest]
fn test_run_streaming_with_strategy(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 20, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), Some(10));
    let config_id = config.id().to_string();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();

    let engine = node.get_engine_mut(&config_id).unwrap();
    engine
        .add_strategy(MarketOrderStrategy::new(instrument.id()))
        .unwrap();

    let results = node.run().unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].total_orders >= 1);
}

#[rstest]
fn test_run_streaming_shutdown_stops_between_chunks(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // Regression for #3920: shutdown_system() during a streaming run must
    // prevent later chunks from being loaded and processed.
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let total = 50_usize;
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, total, 1_000_000_000);

    let chunk_size = 10_usize;
    let config = run_config(&catalog_path, instrument.id(), Some(chunk_size));
    let config_id = config.id().to_string();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();

    let engine = node.get_engine_mut(&config_id).unwrap();
    // Trigger shutdown in the first chunk so at least one later chunk exists
    engine
        .add_strategy(ShutdownOnTick::new(instrument.id(), 3))
        .unwrap();

    let results = node.run().unwrap();
    assert_eq!(results.len(), 1);
    // Shutdown fires at tick 3 inside the first chunk, so the engine must
    // stop at that iteration and not process any data from later chunks
    assert_eq!(
        results[0].iterations, 3,
        "Shutdown must stop streaming at tick 3 of the first chunk, was {}",
        results[0].iterations,
    );
    assert!(
        results[0].iterations < total,
        "Shutdown must stop streaming before all {total} quotes are processed",
    );
}

mod serial_tests {
    use super::*;

    #[rstest]
    fn test_run_streaming_error_log_triggers_shutdown(crypto_perpetual_ethusdt: CryptoPerpetual) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
        let total = 50_usize;
        let (_temp_dir, catalog_path) =
            create_catalog_with_quotes(&instrument, total, 1_000_000_000);

        let chunk_size = 10_usize;

        let config = BacktestRunConfig::builder()
            .venues(vec![binance_venue_config()])
            .data(vec![data_config(&catalog_path, instrument.id())])
            .engine(BacktestEngineConfig {
                shutdown_on_error: true,
                ..Default::default()
            })
            .maybe_chunk_size(Some(chunk_size))
            .dispose_on_completion(false)
            .build()
            .unwrap();

        let config_id = config.id().to_string();

        let mut node = BacktestNode::new(vec![config]).unwrap();
        node.build().unwrap();

        let engine = node.get_engine_mut(&config_id).unwrap();
        engine
            .add_strategy(LogErrorOnTick::new(instrument.id(), 3))
            .unwrap();

        let results = node.run().unwrap();
        let engine = node.get_engine(&config_id).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].iterations, 3);
        assert!(engine.kernel().is_shutdown_requested());
    }
}

#[rstest]
fn test_dispose_clears_engines(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), None);

    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    assert_eq!(node.get_engines().len(), 1);

    node.dispose();
    assert_eq!(node.get_engines().len(), 0);
}

#[rstest]
fn test_run_after_completion_disposal_errors(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);
    let config = run_config(&catalog_path, instrument.id(), None);
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    assert_eq!(node.run().unwrap().len(), 1);
    assert!(node.get_engine(&config_id).is_some());

    let error = node.run().unwrap_err().to_string();
    assert!(error.contains("disposed"), "unexpected error: {error}");
    assert!(
        error.contains("new BacktestNode"),
        "unexpected error: {error}"
    );
    assert!(node.get_engine(&config_id).is_some());
}

#[rstest]
fn test_run_after_node_disposal_errors(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);
    let config = run_config(&catalog_path, instrument.id(), None);
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.dispose();

    let error = node.run().unwrap_err().to_string();
    assert!(error.contains("disposed"), "unexpected error: {error}");
    assert!(
        error.contains("new BacktestNode"),
        "unexpected error: {error}"
    );
    assert!(node.get_engines().is_empty());
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_build_after_disposal_errors(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] dispose_on_completion: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);
    let config = run_config(&catalog_path, instrument.id(), None);
    let mut node = BacktestNode::new(vec![config]).unwrap();
    if dispose_on_completion {
        node.run().unwrap();
    } else {
        node.dispose();
    }

    let error = node.build().unwrap_err().to_string();
    assert!(error.contains("disposed"), "unexpected error: {error}");
    assert!(
        error.contains("new BacktestNode"),
        "unexpected error: {error}"
    );
}

#[rstest]
fn test_dispose_on_completion_false(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let data = data_config(&catalog_path, instrument.id());
    let config = BacktestRunConfig::builder()
        .id("test-keep".to_string())
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .dispose_on_completion(false)
        .build()
        .unwrap();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();
    assert_eq!(results.len(), 1);

    assert!(node.get_engine("test-keep").is_some());
}

#[rstest]
fn test_generates_orders(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 10, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), None);
    let config_id = config.id().to_string();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();

    let engine = node.get_engine_mut(&config_id).unwrap();
    engine
        .add_strategy(MarketOrderStrategy::new(instrument.id()))
        .unwrap();

    let results = node.run().unwrap();

    let result = &results[0];
    assert_eq!(result.run_config_id.as_deref(), Some(config_id.as_str()));
    assert!(result.run_id.is_some());
    assert!(result.run_started.is_some());
    assert!(result.run_finished.is_some());
    assert!(result.backtest_start.is_some());
    assert!(result.backtest_end.is_some());
    assert!(result.total_orders >= 1);
    assert!(result.total_positions >= 1);
}
