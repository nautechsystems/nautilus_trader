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

#![cfg(feature = "streaming")]

//! Integration tests for `BacktestNode` streaming runs.
//!
//! Tests that arm shutdown-on-error use global logging state. Run with cargo-nextest for process
//! isolation, or use --test-threads=1.

use std::{
    any::Any,
    cell::RefCell,
    fmt::Debug,
    process::Command,
    rc::Rc,
    str::FromStr,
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
    result::BacktestResult,
};
use nautilus_common::{
    actor::{DataActor, DataActorNative},
    component::{Component, component_state},
    enums::ComponentState,
    logging::{
        arm_shutdown_on_error, config::LoggerConfig, logging_clear_bypass, logging_set_bypass,
        logging_shutdown, take_shutdown_on_error_trigger, writer::FileWriterConfig,
    },
    messages::data::{
        DataCommand, DataResponse, DataResponseEnvelope, RequestCommand, RequestQuotes,
    },
    msgbus::{self, BusTap, Endpoint, MStr, Topic, TypedHandler, switchboard::get_quotes_topic},
    runner::{DataCommandSender, SyncDataCommandSender},
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_data::engine::DataEngine;
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    data::{
        Bar, BarSpecification, BarType, BookOrder, Data, DataBatch, FundingRateUpdate,
        IndexPriceUpdate, MarkPriceUpdate, NautilusDataType, NautilusRecordType, OptionGreekValues,
        OptionGreeks, OrderBookDelta, OrderBookDeltas, QuoteTick, TradeTick,
        stubs::{
            quote_ethusdt_binance, stub_bar, stub_delta, stub_depth10, stub_instrument_close,
            stub_instrument_status, stub_trade_ethusdt_buy,
        },
    },
    enums::{
        AccountType, AggregationSource, AggressorSide, BarAggregation, BookAction, BookType,
        GreeksConvention, OmsType, OrderSide, PriceType, RecordFlag,
    },
    identifiers::{InstrumentId, StrategyId, TradeId},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::Order,
    types::{Money, Price, Quantity},
};
use nautilus_persistence::{
    backend::{extend_catalog_factories, parquet::catalog::ParquetDataCatalog},
    catalog::{
        factory::{CatalogFactory, CatalogFactoryRegistry},
        session::DataBatchQueryResult,
        traits::{CatalogReader, CatalogWriter, DataCatalog, RecordBatch},
        types::{CatalogInstrumentQuery, CatalogQuery},
        worker::CatalogReadTimeout,
    },
    config::{CatalogBackendType, DataCatalogConfig},
};
use nautilus_system::config::{RotationConfig, StreamingConfig};
use nautilus_trading::{Strategy, StrategyConfig, StrategyCore, nautilus_strategy};
use rstest::*;
use rust_decimal::Decimal;
use tempfile::TempDir;
use ustr::Ustr;

fn create_catalog_with_quotes(
    instrument: &InstrumentAny,
    count: usize,
    base_ts: u64,
) -> (TempDir, String) {
    let temp_dir = TempDir::new().unwrap();
    let catalog_path = temp_dir.path().to_str().unwrap().to_string();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    catalog.write_instruments(vec![instrument.clone()]).unwrap();

    let instrument_id = instrument.id();
    let quotes: Vec<QuoteTick> = (0..count)
        .map(|i| {
            let mid = 1000.0 + (i as f64 * 0.5);
            QuoteTick::new(
                instrument_id,
                Price::from(format!("{:.2}", mid - 0.05).as_str()),
                Price::from(format!("{:.2}", mid + 0.05).as_str()),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                UnixNanos::from(base_ts + i as u64 * 1_000_000_000),
                UnixNanos::from(base_ts + i as u64 * 1_000_000_000),
            )
        })
        .collect();

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    (temp_dir, catalog_path)
}

fn create_catalog_with_quotes_and_trades(
    instrument: &InstrumentAny,
    quote_count: usize,
    trade_count: usize,
    base_ts: u64,
) -> (TempDir, String) {
    let temp_dir = TempDir::new().unwrap();
    let catalog_path = temp_dir.path().to_str().unwrap().to_string();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    catalog.write_instruments(vec![instrument.clone()]).unwrap();

    let instrument_id = instrument.id();
    let quotes: Vec<QuoteTick> = (0..quote_count)
        .map(|i| {
            let mid = 1000.0 + (i as f64 * 0.5);
            QuoteTick::new(
                instrument_id,
                Price::from(format!("{:.2}", mid - 0.05).as_str()),
                Price::from(format!("{:.2}", mid + 0.05).as_str()),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                UnixNanos::from(base_ts + i as u64 * 1_000_000_000),
                UnixNanos::from(base_ts + i as u64 * 1_000_000_000),
            )
        })
        .collect();

    // Interleave trades at 500ms offsets from quotes
    let trades: Vec<TradeTick> = (0..trade_count)
        .map(|i| {
            let ts = base_ts + i as u64 * 1_000_000_000 + 500_000_000;
            TradeTick::new(
                instrument_id,
                Price::from(format!("{:.2}", 1000.0 + i as f64 * 0.5).as_str()),
                Quantity::from("0.500"),
                AggressorSide::Buy,
                TradeId::from(format!("T{i}").as_str()),
                UnixNanos::from(ts),
                UnixNanos::from(ts),
            )
        })
        .collect();

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();
    catalog.write_to_parquet(&trades, None, None, None).unwrap();

    (temp_dir, catalog_path)
}

fn create_catalog_with_funding_rates(
    instrument: &InstrumentAny,
    base_ts: u64,
) -> (TempDir, String, Vec<FundingRateUpdate>) {
    let temp_dir = TempDir::new().unwrap();
    let catalog_path = temp_dir.path().to_str().unwrap().to_string();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    catalog.write_instruments(vec![instrument.clone()]).unwrap();

    let instrument_id = instrument.id();
    let funding_rates = vec![
        FundingRateUpdate::new(
            instrument_id,
            Decimal::from_str("0.0001").unwrap(),
            Some(480),
            Some(UnixNanos::from(base_ts + 1_000_000_000)),
            UnixNanos::from(base_ts),
            UnixNanos::from(base_ts),
        ),
        FundingRateUpdate::new(
            instrument_id,
            Decimal::from_str("0.0002").unwrap(),
            Some(480),
            Some(UnixNanos::from(base_ts + 2_000_000_000)),
            UnixNanos::from(base_ts + 1_000_000_000),
            UnixNanos::from(base_ts + 1_000_000_000),
        ),
    ];

    catalog
        .write_to_parquet(&funding_rates, None, None, None)
        .unwrap();

    (temp_dir, catalog_path, funding_rates)
}

fn binance_venue_config() -> BacktestVenueConfig {
    BacktestVenueConfig::builder()
        .name(Ustr::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec!["1_000_000 USDT".to_string()])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
        .build()
        .unwrap()
}

fn data_config(catalog_path: &str, instrument_id: InstrumentId) -> BacktestDataConfig {
    catalog_data_config(
        catalog_path,
        instrument_id,
        NautilusDataType::QuoteTick,
        None,
    )
}

fn catalog_data_config(
    catalog_path: &str,
    instrument_id: InstrumentId,
    data_type: NautilusDataType,
    start: Option<UnixNanos>,
) -> BacktestDataConfig {
    BacktestDataConfig::builder()
        .data_type(data_type)
        .catalog(DataCatalogConfig::new(catalog_path.to_string(), None, None))
        .instrument_id(instrument_id)
        .maybe_start_time(start)
        .build()
        .unwrap()
}

fn run_config(
    catalog_path: &str,
    instrument_id: InstrumentId,
    chunk_size: Option<usize>,
) -> BacktestRunConfig {
    BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data_config(catalog_path, instrument_id)])
        .maybe_chunk_size(chunk_size)
        .build()
        .unwrap()
}

#[rstest]
fn test_logging_bypass_resumes_across_node_sessions() {
    const CHILD: &str = "NAUTILUS_TEST_NODE_LOGGING_BYPASS_CHILD";

    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "backtest_node::test_logging_bypass_resumes_across_node_sessions",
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

struct CountingStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    quote_count: usize,
}

impl CountingStrategy {
    fn new(instrument_id: InstrumentId) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("COUNTING-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            quote_count: 0,
        }
    }
}

nautilus_strategy!(CountingStrategy);

impl Debug for CountingStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(CountingStrategy)).finish()
    }
}

impl DataActor for CountingStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.quote_count += 1;
        Ok(())
    }
}

struct FailingStartStrategy {
    core: StrategyCore,
}

impl FailingStartStrategy {
    fn new() -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("FAILING-START-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
        }
    }
}

nautilus_strategy!(FailingStartStrategy);

impl Debug for FailingStartStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(FailingStartStrategy)).finish()
    }
}

impl DataActor for FailingStartStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        anyhow::bail!("simulated backtest strategy start failure")
    }
}

struct MarketOrderStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    submitted: bool,
}

impl MarketOrderStrategy {
    fn new(instrument_id: InstrumentId) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("MARKET-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size: Quantity::from("0.100"),
            submitted: false,
        }
    }
}

nautilus_strategy!(MarketOrderStrategy);

impl Debug for MarketOrderStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(MarketOrderStrategy)).finish()
    }
}

impl DataActor for MarketOrderStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if !self.submitted {
            self.submitted = true;
            let instrument_id = self.instrument_id;
            let trade_size = self.trade_size;
            let order = self.order().market(
                instrument_id,
                OrderSide::Buy,
                trade_size,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            self.submit_order(order, None, None, None)?;
        }
        Ok(())
    }
}

struct ShutdownOnTick {
    core: StrategyCore,
    instrument_id: InstrumentId,
    shutdown_after: usize,
    tick_count: usize,
}

impl ShutdownOnTick {
    fn new(instrument_id: InstrumentId, shutdown_after: usize) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("SHUTDOWN-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            shutdown_after,
            tick_count: 0,
        }
    }
}

nautilus_strategy!(ShutdownOnTick);

impl Debug for ShutdownOnTick {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ShutdownOnTick)).finish()
    }
}

impl DataActor for ShutdownOnTick {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.tick_count += 1;
        if self.tick_count == self.shutdown_after {
            self.shutdown_system(Some("shutdown on tick".to_string()));
        }
        Ok(())
    }
}

struct RecordingStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    timestamps: Rc<RefCell<Vec<UnixNanos>>>,
}

impl RecordingStrategy {
    fn new(instrument_id: InstrumentId, timestamps: Rc<RefCell<Vec<UnixNanos>>>) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("RECORDING-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            timestamps,
        }
    }
}

nautilus_strategy!(RecordingStrategy);

impl Debug for RecordingStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(RecordingStrategy)).finish()
    }
}

impl DataActor for RecordingStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        self.subscribe_trades(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.timestamps.borrow_mut().push(quote.ts_init);
        Ok(())
    }

    fn on_trade(&mut self, trade: &TradeTick) -> anyhow::Result<()> {
        self.timestamps.borrow_mut().push(trade.ts_init);
        Ok(())
    }
}

struct LogErrorOnTick {
    core: StrategyCore,
    instrument_id: InstrumentId,
    error_after: usize,
    tick_count: usize,
}

impl LogErrorOnTick {
    fn new(instrument_id: InstrumentId, error_after: usize) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("ERROR-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            error_after,
            tick_count: 0,
        }
    }
}

nautilus_strategy!(LogErrorOnTick);

impl Debug for LogErrorOnTick {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(LogErrorOnTick)).finish()
    }
}

impl DataActor for LogErrorOnTick {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.tick_count += 1;
        if self.tick_count == self.error_after {
            log::error!("BacktestNode shutdown-on-error smoke test");
        }
        Ok(())
    }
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

#[fixture]
fn instrument_versions(mut crypto_perpetual_ethusdt: CryptoPerpetual) -> [InstrumentAny; 2] {
    crypto_perpetual_ethusdt.ts_event = 900.into();
    crypto_perpetual_ethusdt.ts_init = 1_000.into();
    let mut updated = crypto_perpetual_ethusdt.clone();
    updated.price_increment = Price::from("0.05");
    updated.ts_event = 1_900.into();
    updated.ts_init = 2_000.into();

    [
        InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt),
        InstrumentAny::CryptoPerpetual(updated),
    ]
}

fn create_instrument_catalog(instruments: Vec<InstrumentAny>) -> (TempDir, ParquetDataCatalog) {
    let dir = TempDir::new().unwrap();
    let catalog = ParquetDataCatalog::builder()
        .uri(dir.path())
        .build()
        .unwrap();
    catalog.write_instruments(instruments).unwrap();
    (dir, catalog)
}

fn quote_at(instrument_id: InstrumentId, ts: u64) -> QuoteTick {
    QuoteTick::new(
        instrument_id,
        Price::from("1000.00"),
        Price::from("1001.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        ts.into(),
        ts.into(),
    )
}

fn observe_price_increments(
    engine: &mut BacktestEngine,
    instrument_id: InstrumentId,
) -> Rc<RefCell<Vec<(u64, Price)>>> {
    let cache = engine.kernel().cache();
    let clock = engine.kernel().clock();
    let observed = Rc::new(RefCell::new(Vec::new()));
    let increments = Rc::clone(&observed);
    engine.set_replay_observer(Some(Box::new(move || {
        let cache = cache.borrow();
        let increment = cache.instrument(&instrument_id).unwrap().price_increment();
        increments
            .borrow_mut()
            .push((clock.borrow().timestamp_ns().as_u64(), increment));
    })));

    observed
}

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
fn test_data_config_rejects_inverted_time_range(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);

    let result = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .instrument_id(instrument.id())
        .start_time(UnixNanos::from(5_000_000_000_u64))
        .end_time(UnixNanos::from(1_000_000_000_u64))
        .build();

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("start_time"));
}

#[rstest]
fn test_build_creates_engine(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), None);
    let config_id = config.id().to_string();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();

    assert!(node.get_engine(&config_id).is_some());
    assert_eq!(node.get_engines().len(), 1);
}

#[rstest]
fn test_build_is_idempotent(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), None);
    let mut node = BacktestNode::new(vec![config]).unwrap();

    node.build().unwrap();
    assert_eq!(node.get_engines().len(), 1);

    node.build().unwrap();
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
fn test_run_oneshot_with_strategy(crypto_perpetual_ethusdt: CryptoPerpetual) {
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
    assert_eq!(results.len(), 1);
    assert!(results[0].total_orders >= 1);
    assert!(results[0].total_positions >= 1);
}

#[rstest]
fn test_run_streaming(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 20, 1_000_000_000);

    let config = run_config(&catalog_path, instrument.id(), Some(5));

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
#[case::instrument_only(None)]
#[case::with_bar_types(Some(vec!["BTC/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL".to_string()]))]
fn test_data_config_query_identifiers_simple(#[case] bar_types: Option<Vec<String>>) {
    let instrument_id = InstrumentId::from("ETH/USDT.BINANCE");
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .instrument_id(instrument_id)
        .maybe_bar_types(bar_types)
        .build()
        .unwrap();

    let ids = config.query_identifiers().unwrap();
    assert_eq!(ids, vec!["ETH/USDT.BINANCE"]);
    assert_eq!(config.get_instrument_ids().unwrap(), [instrument_id]);
}

#[rstest]
#[case::bar_types_absent(None)]
#[case::bar_types_empty(Some(vec![]))]
fn test_data_config_query_identifiers_bar_with_spec(#[case] bar_types: Option<Vec<String>>) {
    let instrument_id = InstrumentId::from("ETH/USDT.BINANCE");
    let bar_spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);

    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::Bar)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .instrument_id(instrument_id)
        .bar_spec(bar_spec)
        .maybe_bar_types(bar_types)
        .build()
        .unwrap();

    let ids = config.query_identifiers().unwrap();
    assert_eq!(ids, vec!["ETH/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL"]);
    assert_eq!(config.get_instrument_ids().unwrap(), [instrument_id]);
}

#[rstest]
fn test_data_config_query_identifiers_explicit_bar_types() {
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::Bar)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .bar_types(vec![
            "ETH/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL".to_string(),
            "BTC/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL".to_string(),
        ])
        .build()
        .unwrap();

    let ids = config.query_identifiers().unwrap();
    assert_eq!(
        ids,
        [
            "ETH/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL",
            "BTC/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL",
        ],
    );
    assert_eq!(
        config.get_instrument_ids().unwrap(),
        [
            InstrumentId::from("ETH/USDT.BINANCE"),
            InstrumentId::from("BTC/USDT.BINANCE"),
        ],
    );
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
fn test_data_config_query_identifiers_multiple_instruments() {
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .instrument_ids(vec![
            InstrumentId::from("ETH/USDT.BINANCE"),
            InstrumentId::from("BTC/USDT.BINANCE"),
        ])
        .build()
        .unwrap();

    let ids = config.query_identifiers().unwrap();
    assert_eq!(ids.len(), 2);
}

#[rstest]
fn test_data_config_requires_identifier() {
    let result = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .build();

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("instrument_id"));
}

#[rstest]
fn test_data_config_get_instrument_ids_from_single() {
    let instrument_id = InstrumentId::from("ETH/USDT.BINANCE");
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .instrument_id(instrument_id)
        .build()
        .unwrap();

    let ids = config.get_instrument_ids().unwrap();
    assert_eq!(ids, vec![instrument_id]);
}

#[rstest]
fn test_data_config_get_instrument_ids_from_multiple() {
    let id1 = InstrumentId::from("ETH/USDT.BINANCE");
    let id2 = InstrumentId::from("BTC/USDT.BINANCE");
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .instrument_ids(vec![id1, id2])
        .build()
        .unwrap();

    let ids = config.get_instrument_ids().unwrap();
    assert_eq!(ids.len(), 2);
}

#[rstest]
fn test_run_config_generates_id() {
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![])
        .build()
        .unwrap();

    assert!(!config.id().is_empty());
}

#[rstest]
fn test_run_config_accepts_custom_id() {
    let config = BacktestRunConfig::builder()
        .id("my-run-001".to_string())
        .venues(vec![binance_venue_config()])
        .data(vec![])
        .build()
        .unwrap();

    assert_eq!(config.id(), "my-run-001");
}

#[rstest]
fn test_venue_config_defaults() {
    let config = binance_venue_config();

    assert_eq!(config.name(), Ustr::from("BINANCE"));
    assert_eq!(config.oms_type(), OmsType::Netting);
    assert_eq!(config.account_type(), AccountType::Margin);
    assert_eq!(config.book_type(), BookType::L1_MBP);
    assert!(!config.routing());
    assert!(!config.frozen_account());
    assert!(config.reject_stop_orders());
    assert!(config.support_gtd_orders());
    assert!(config.support_contingent_orders());
    assert!(config.use_position_ids());
    assert!(!config.use_random_ids());
    assert!(config.use_reduce_only());
    assert!(config.bar_execution());
    assert!(!config.bar_adaptive_high_low_ordering());
    assert!(config.trade_execution());
    assert!(!config.use_market_order_acks());
    assert!(!config.liquidity_consumption());
    assert!(!config.allow_cash_borrowing());
    assert_eq!(config.price_protection_points(), 0);
}

#[rstest]
fn test_dispose_on_completion_true(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 5, 1_000_000_000);

    let data = data_config(&catalog_path, instrument.id());
    let config = BacktestRunConfig::builder()
        .venues(vec![binance_venue_config()])
        .data(vec![data])
        .dispose_on_completion(true)
        .build()
        .unwrap();

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();
    assert_eq!(results.len(), 1);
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

#[rstest]
fn test_run_streaming_uneven_chunks(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let (_temp_dir, catalog_path) = create_catalog_with_quotes(&instrument, 20, 1_000_000_000);

    // chunk_size=7 doesn't divide evenly into 20 (chunks: 7, 7, 6)
    let config = run_config(&catalog_path, instrument.id(), Some(7));

    let mut node = BacktestNode::new(vec![config]).unwrap();
    let results = node.run().unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].iterations, 20);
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
fn test_get_instrument_ids_from_composite_bar_types() {
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::Bar)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .bar_types(vec![
            "ETH/USDT.BINANCE-1-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL".to_string(),
        ])
        .build()
        .unwrap();

    let ids = config.get_instrument_ids().unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0], InstrumentId::from("ETH/USDT.BINANCE"));
}

#[rstest]
#[case::bar_types_only(None)]
#[case::with_instrument(Some(InstrumentId::from("ETH/USDT.BINANCE")))]
fn test_get_instrument_ids_rejects_invalid_bar_types(#[case] instrument_id: Option<InstrumentId>) {
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::Bar)
        .catalog(DataCatalogConfig::new(
            "/tmp/catalog".to_string(),
            None,
            None,
        ))
        .maybe_instrument_id(instrument_id)
        .bar_types(vec!["not-a-valid-bar-type".to_string()])
        .build()
        .unwrap();

    let error = config.get_instrument_ids().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Invalid bar type string: 'not-a-valid-bar-type'"
    );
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

struct BookDeltasRecorder {
    core: StrategyCore,
    instrument_id: InstrumentId,
    received: Rc<RefCell<Vec<OrderBookDeltas>>>,
    bid_price: Option<Price>,
}

impl BookDeltasRecorder {
    fn new(
        instrument_id: InstrumentId,
        received: Rc<RefCell<Vec<OrderBookDeltas>>>,
        bid_price: Option<Price>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("BOOK-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            received,
            bid_price,
        }
    }
}

nautilus_strategy!(BookDeltasRecorder);

impl Debug for BookDeltasRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BookDeltasRecorder)).finish()
    }
}

impl DataActor for BookDeltasRecorder {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_book_deltas(
            self.instrument_id,
            BookType::L2_MBP,
            None,
            None,
            false,
            None,
        );
        Ok(())
    }

    fn on_book_deltas(&mut self, deltas: &OrderBookDeltas) -> anyhow::Result<()> {
        self.received.borrow_mut().push(deltas.clone());

        if let Some(price) = self.bid_price.take() {
            let instrument_id = self.instrument_id;
            let order = self.order().limit(
                instrument_id,
                OrderSide::Buy,
                Quantity::from("1.000"),
                price,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            self.submit_order(order, None, None, None)?;
        }
        Ok(())
    }
}

fn book_delta(
    instrument_id: InstrumentId,
    action: BookAction,
    side: OrderSide,
    price: &str,
    flags: u8,
    sequence: u64,
    ts_init: u64,
) -> OrderBookDelta {
    OrderBookDelta::new(
        instrument_id,
        action,
        BookOrder::new(side, Price::from(price), Quantity::from("1.000"), sequence),
        flags,
        sequence,
        UnixNanos::from(ts_init),
        UnixNanos::from(ts_init),
    )
}

// Writes each slice of deltas to its own catalog file
fn create_catalog_with_deltas(
    instrument: &InstrumentAny,
    files: &[&[OrderBookDelta]],
) -> (TempDir, String) {
    let temp_dir = TempDir::new().unwrap();
    let catalog_path = temp_dir.path().to_str().unwrap().to_string();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    catalog.write_instruments(vec![instrument.clone()]).unwrap();

    for deltas in files {
        catalog.write_to_parquet(deltas, None, None, None).unwrap();
    }

    (temp_dir, catalog_path)
}

fn l2_venue_config() -> BacktestVenueConfig {
    BacktestVenueConfig::builder()
        .name(Ustr::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec!["1_000_000 USDT".to_string()])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
        .build()
        .unwrap()
}

fn deltas_run_config(data: BacktestDataConfig, chunk_size: Option<usize>) -> BacktestRunConfig {
    BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(vec![data])
        .maybe_chunk_size(chunk_size)
        .raise_exception(true)
        .build()
        .unwrap()
}

fn run_with_book_deltas_recorder(
    config: BacktestRunConfig,
    instrument_id: InstrumentId,
    bid_price: Option<Price>,
) -> (anyhow::Result<Vec<BacktestResult>>, Vec<OrderBookDeltas>) {
    let config_id = config.id().to_string();
    let received = Rc::new(RefCell::new(Vec::new()));
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    node.get_engine_mut(&config_id)
        .unwrap()
        .add_strategy(BookDeltasRecorder::new(
            instrument_id,
            Rc::clone(&received),
            bid_price,
        ))
        .unwrap();

    let results = node.run();
    let received = received.borrow().clone();
    (results, received)
}

type BookDeltasCallback = (Vec<OrderBookDelta>, u8, u64, UnixNanos, UnixNanos);

// Lists every field because `OrderBookDeltas` equality compares only instrument and sequence
fn book_deltas_callbacks(received: &[OrderBookDeltas]) -> Vec<BookDeltasCallback> {
    received
        .iter()
        .map(|deltas| {
            (
                deltas.deltas.clone(),
                deltas.flags,
                deltas.sequence,
                deltas.ts_event,
                deltas.ts_init,
            )
        })
        .collect()
}

// Expects each group to carry the metadata of its closing delta
fn expected_book_deltas_callbacks(groups: &[Vec<OrderBookDelta>]) -> Vec<BookDeltasCallback> {
    groups
        .iter()
        .map(|group| {
            let last = group.last().unwrap();
            (
                group.clone(),
                last.flags,
                last.sequence,
                last.ts_event,
                last.ts_init,
            )
        })
        .collect()
}

// Writes a complete event at 1s followed by a delta at 2s that no `F_LAST` delta closes
fn unterminated_book_data(instrument: &InstrumentAny) -> (TempDir, BacktestDataConfig) {
    let instrument_id = instrument.id();
    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            RecordFlag::F_LAST as u8,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            0,
            2,
            2_000_000_000,
        ),
    ];
    let (temp_dir, catalog_path) = create_catalog_with_deltas(instrument, &[&deltas]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .build()
        .unwrap();
    (temp_dir, data)
}

fn unterminated_book_data_error(instrument_id: InstrumentId) -> String {
    format!(
        "Order book deltas end without an `F_LAST` delta for {instrument_id} \
         (1 pending, ts_init 2000000000 to 2000000000); \
         set `batch_deltas` to false to replay individual deltas"
    )
}

#[rstest]
#[case::batched_oneshot(true, None)]
#[case::batched_streaming_single(true, Some(1))]
#[case::batched_streaming_pairs(true, Some(2))]
#[case::individual_oneshot(false, None)]
#[case::individual_streaming(false, Some(1))]
fn test_run_replays_book_deltas_per_batching_setting(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] batch_deltas: bool,
    #[case] chunk_size: Option<usize>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let last = RecordFlag::F_LAST as u8;
    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            last,
            2,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Update,
            OrderSide::Buy,
            "1000.00",
            0,
            3,
            2_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "999.90",
            last,
            4,
            2_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.20",
            last,
            5,
            2_000_000_000,
        ),
    ];
    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .batch_deltas(batch_deltas)
        .build()
        .unwrap();

    let (results, received) =
        run_with_book_deltas_recorder(deltas_run_config(data, chunk_size), instrument_id, None);

    // The two events sharing a timestamp stay separate when batched
    let groups: Vec<Vec<OrderBookDelta>> = if batch_deltas {
        vec![
            deltas[0..2].to_vec(),
            deltas[2..4].to_vec(),
            deltas[4..].to_vec(),
        ]
    } else {
        deltas.iter().map(|delta| vec![*delta]).collect()
    };
    assert_eq!(results.unwrap()[0].iterations, groups.len());
    assert_eq!(
        book_deltas_callbacks(&received),
        expected_book_deltas_callbacks(&groups)
    );
}

#[rstest]
#[case::inferred_from_book(None, &[(2_500, "0.05")])]
#[case::definition_before_book(Some(1_250), &[(2_000, "0.05"), (2_500, "0.05")])]
fn test_catalog_versioned_instruments_with_book_replay(
    instrument_versions: [InstrumentAny; 2],
    #[values(None, Some(1))] chunk_size: Option<usize>,
    #[case] start: Option<u64>,
    #[case] expected: &[(u64, &str)],
) {
    let [instrument, updated] = instrument_versions;
    let instrument_id = instrument.id();

    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_250,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            RecordFlag::F_LAST as u8,
            2,
            2_500,
        ),
    ];

    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    ParquetDataCatalog::builder()
        .uri(&catalog_path)
        .build()
        .unwrap()
        .write_instruments(vec![updated])
        .unwrap();
    let mut data = vec![catalog_data_config(
        &catalog_path,
        instrument_id,
        NautilusDataType::OrderBookDelta,
        None,
    )];

    if start.is_some() {
        data.push(catalog_data_config(
            &catalog_path,
            instrument_id,
            NautilusDataType::Instrument,
            None,
        ));
    }

    let config = BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(data)
        .maybe_chunk_size(chunk_size)
        .maybe_start(start.map(UnixNanos::from))
        .raise_exception(true)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    let engine = node.get_engine_mut(&config_id).unwrap();
    let observed = observe_price_increments(engine, instrument_id);

    let results = node.run().unwrap();

    assert_eq!(
        results[0].backtest_start,
        Some(start.unwrap_or(2_500).into())
    );
    assert_eq!(
        observed.borrow().as_slice(),
        expected
            .iter()
            .map(|&(ts, increment)| (ts, Price::from(increment)))
            .collect::<Vec<_>>(),
    );
}

#[rstest]
#[case::file_tables_oneshot(false, None)]
#[case::file_tables_streaming(false, Some(1))]
#[case::directory_tables_oneshot(true, None)]
#[case::directory_tables_streaming(true, Some(1))]
fn test_run_batches_book_deltas_spanning_catalog_files(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] optimize_file_loading: bool,
    #[case] chunk_size: Option<usize>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let opening = book_delta(
        instrument_id,
        BookAction::Add,
        OrderSide::Buy,
        "1000.00",
        0,
        1,
        1_000_000_000,
    );
    let closing = book_delta(
        instrument_id,
        BookAction::Add,
        OrderSide::Sell,
        "1000.10",
        RecordFlag::F_LAST as u8,
        2,
        2_000_000_000,
    );
    let (_temp_dir, catalog_path) =
        create_catalog_with_deltas(&instrument, &[&[opening], &[closing]]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .optimize_file_loading(optimize_file_loading)
        .build()
        .unwrap();

    let (results, received) =
        run_with_book_deltas_recorder(deltas_run_config(data, chunk_size), instrument_id, None);

    assert_eq!(results.unwrap()[0].iterations, 1);
    assert_eq!(
        book_deltas_callbacks(&received),
        expected_book_deltas_callbacks(&[vec![opening, closing]])
    );
}

#[rstest]
#[case::oneshot(None)]
#[case::streaming(Some(1))]
fn test_run_rejects_book_deltas_left_without_f_last(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] chunk_size: Option<usize>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let (_temp_dir, data) = unterminated_book_data(&instrument);

    let (results, _received) =
        run_with_book_deltas_recorder(deltas_run_config(data, chunk_size), instrument_id, None);

    assert_eq!(
        results.unwrap_err().to_string(),
        unterminated_book_data_error(instrument_id)
    );
}

#[rstest]
#[case::raised(true)]
#[case::suppressed(false)]
fn test_run_streaming_ends_engine_when_a_later_chunk_fails_to_load(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] raise_exception: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();

    // The first event replays in its own chunk before the unterminated tail fails the query
    let (_temp_dir, data) = unterminated_book_data(&instrument);
    let config = BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(vec![data])
        .chunk_size(1)
        .raise_exception(raise_exception)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    let outcome = node
        .run()
        .map(|results| results.len())
        .map_err(|e| e.to_string());

    // A suppressed failure omits the result, and a raised one surfaces the load error
    let engine = node.get_engine(&config_id).unwrap();
    let expected_outcome = if raise_exception {
        Err(unterminated_book_data_error(instrument_id))
    } else {
        Ok(0)
    };
    assert_eq!(outcome, expected_outcome);
    assert_eq!(engine.iteration(), 1);
    assert!(engine.kernel().trader.borrow().is_stopped());
    assert!(engine.get_result().run_finished.is_some());
}

#[rstest]
fn test_run_streaming_leaves_engine_unstarted_when_the_first_chunk_fails_to_load(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();

    // The unterminated tail fails the query while the first chunk is still filling
    let (_temp_dir, data) = unterminated_book_data(&instrument);
    let config = BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(vec![data])
        .chunk_size(10)
        .raise_exception(true)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    let result = node.run();

    let engine = node.get_engine(&config_id).unwrap();
    assert_eq!(
        result.unwrap_err().to_string(),
        unterminated_book_data_error(instrument_id)
    );
    assert_eq!(engine.iteration(), 0);
    assert!(engine.get_result().run_started.is_none());
    assert!(engine.get_result().run_finished.is_none());
}

#[rstest]
#[case::oneshot(None)]
#[case::streaming(Some(1))]
fn test_run_replays_deltas_without_f_last_when_unbatched(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] chunk_size: Option<usize>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            0,
            2,
            2_000_000_000,
        ),
    ];
    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .batch_deltas(false)
        .build()
        .unwrap();

    let (results, received) =
        run_with_book_deltas_recorder(deltas_run_config(data, chunk_size), instrument_id, None);

    assert_eq!(results.unwrap()[0].iterations, 2);
    assert_eq!(
        book_deltas_callbacks(&received),
        expected_book_deltas_callbacks(&[vec![deltas[0]], vec![deltas[1]]])
    );
}

#[rstest]
#[case::batched(true, 0)]
#[case::individual(false, 1)]
fn test_run_batched_book_deltas_skip_intermediate_book_states(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] batch_deltas: bool,
    #[case] expected_positions: usize,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let last = RecordFlag::F_LAST as u8;

    // The second event briefly crosses the resting bid with an ask it removes in the same event
    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "999.90",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            last,
            2,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "999.95",
            0,
            3,
            2_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Delete,
            OrderSide::Sell,
            "999.95",
            last,
            4,
            2_000_000_000,
        ),
    ];
    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .batch_deltas(batch_deltas)
        .build()
        .unwrap();

    let (results, _received) = run_with_book_deltas_recorder(
        deltas_run_config(data, None),
        instrument_id,
        Some(Price::from("1000.00")),
    );

    let results = results.unwrap();
    assert_eq!(results[0].total_orders, 1);
    assert_eq!(results[0].total_positions, expected_positions);
}

#[rstest]
fn test_load_data_config_batches_book_deltas(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let last = RecordFlag::F_LAST as u8;
    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            last,
            2,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.20",
            last,
            3,
            2_000_000_000,
        ),
    ];
    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .build()
        .unwrap();

    let data = BacktestNode::load_data_config(&config, None, None).unwrap();

    let batches: Vec<OrderBookDeltas> = data
        .into_iter()
        .map(|item| match item {
            Data::BookDeltas(deltas) => *deltas,
            other => panic!("expected `OrderBookDeltas`, was {other:?}"),
        })
        .collect();
    assert!(config.batch_deltas());
    assert_eq!(
        book_deltas_callbacks(&batches),
        expected_book_deltas_callbacks(&[deltas[0..2].to_vec(), deltas[2..].to_vec()])
    );
}

#[rstest]
fn test_load_data_config_returns_individual_book_deltas_when_unbatched(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let last = RecordFlag::F_LAST as u8;
    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            last,
            2,
            1_000_000_000,
        ),
    ];
    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .batch_deltas(false)
        .build()
        .unwrap();

    let data = BacktestNode::load_data_config(&config, None, None).unwrap();

    let rows: Vec<OrderBookDelta> = data
        .into_iter()
        .map(|item| match item {
            Data::BookDelta(delta) => delta,
            other => panic!("expected `OrderBookDelta`, was {other:?}"),
        })
        .collect();
    assert_eq!(rows, deltas.to_vec());
}

#[rstest]
#[case::quotes(Data::Quote(quote_ethusdt_binance()))]
#[case::trades(Data::Trade(stub_trade_ethusdt_buy()))]
#[case::bars(Data::Bar(stub_bar()))]
#[case::deltas(Data::BookDelta(stub_delta()))]
#[case::depths(Data::BookDepth(Box::new(stub_depth10())))]
#[case::mark(Data::MarkPrice(MarkPriceUpdate::new(InstrumentId::from("ETHUSDT-PERP.BINANCE"), Price::from("1.23456"), 0.into(), 0.into())))]
#[case::index(Data::IndexPrice(IndexPriceUpdate::new(InstrumentId::from("ETHUSDT-PERP.BINANCE"), Price::from("2.34567"), 0.into(), 0.into())))]
#[case::funding(Data::FundingRate(FundingRateUpdate::new(InstrumentId::from("ETHUSDT-PERP.BINANCE"), Decimal::new(12345, 8), Some(480), Some(100.into()), 0.into(), 0.into())))]
#[case::greeks(Data::OptionGreeks(OptionGreeks {
    instrument_id: InstrumentId::from("OPTION.BINANCE"), convention: GreeksConvention::BlackScholes,
    greeks: OptionGreekValues { delta: 0.51, gamma: 0.012, vega: 1.25, theta: -0.75, rho: 0.03 },
    mark_iv: Some(0.63), bid_iv: Some(0.62), ask_iv: Some(0.64), underlying_price: Some(1234.5),
    open_interest: Some(789.0), ts_event: 0.into(), ts_init: 0.into(),
}))]
#[case::status(Data::InstrumentStatus(stub_instrument_status()))]
#[case::close(Data::InstrumentClose(stub_instrument_close()))]
#[case::instrument(Data::Instrument(Box::new(InstrumentAny::CryptoPerpetual(
    crypto_perpetual_ethusdt()
))))]
fn test_catalog_replay_rows_match_timestamp_aligned_batches(
    #[case] sample: Data,
    #[values(1, 2, 5)] chunk_size: usize,
) {
    let temp = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp.path())
        .build()
        .unwrap();
    let data_type = NautilusDataType::from_data(&sample);
    let ts = 1_700_000_000_000_000_123_u64;

    let rows = (0..4)
        .map(|index| {
            let mut value = serde_json::to_value(&sample).unwrap();
            let payload = match &sample {
                Data::Instrument(_) => value["data"]
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                    .next()
                    .unwrap(),
                _ => &mut value,
            };

            payload["ts_event"] = serde_json::json!(ts - 20 - index);
            payload["ts_init"] = serde_json::json!(ts + index / 2);
            if matches!(sample, Data::BookDelta(_)) {
                payload["flags"] = serde_json::json!(RecordFlag::F_LAST as u8);
            }

            if matches!(sample, Data::BookDepth(_)) {
                value["type"] = serde_json::json!("OrderBookDepth");
            }

            serde_json::from_value::<Data>(value).unwrap()
        })
        .collect::<Vec<_>>();

    CatalogWriter::write_data(&mut catalog, &rows, None, None, None).unwrap();

    let bar_types = match &sample {
        Data::Bar(bar) => Some(vec![bar.bar_type.to_string()]),
        _ => None,
    };

    let config = BacktestDataConfig::builder()
        .data_type(data_type.clone())
        .instrument_id(sample.instrument_id())
        .maybe_bar_types(bar_types)
        .catalog(DataCatalogConfig::new(
            temp.path().to_string_lossy().to_string(),
            None,
            None,
        ))
        .batch_deltas(false)
        .build()
        .unwrap();
    let loaded = BacktestNode::load_data_config(&config, None, None).unwrap();
    let mut session = catalog
        .query_batch_session(&CatalogQuery::new(data_type), Some(chunk_size))
        .unwrap();
    let mut batched = Vec::new();
    while let Some(batch) = session.next_batch().unwrap() {
        batched.extend(batch.to_data_vec_for_compat());
    }

    let expected = rows
        .iter()
        .map(|row| serde_json::to_value(row).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        loaded
            .iter()
            .map(|row| serde_json::to_value(row).unwrap())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        batched
            .iter()
            .map(|row| serde_json::to_value(row).unwrap())
            .collect::<Vec<_>>(),
        expected
    );
}
