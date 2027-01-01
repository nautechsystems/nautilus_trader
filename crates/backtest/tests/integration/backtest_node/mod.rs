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

//! Integration tests for `BacktestNode` streaming runs.
//!
//! Tests that arm shutdown-on-error use global logging state. Run with cargo-nextest for process
//! isolation, or use --test-threads=1.

mod book_deltas;
mod catalog;
mod lifecycle;

#[cfg(feature = "high-precision")]
mod itch;

use std::{cell::RefCell, fmt::Debug, rc::Rc, str::FromStr};

use nautilus_backtest::{
    config::{BacktestDataConfig, BacktestRunConfig, BacktestVenueConfig},
    engine::BacktestEngine,
};
use nautilus_common::{
    actor::DataActor,
    msgbus::{self, TypedHandler},
};
use nautilus_core::UnixNanos;
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    data::{BookOrder, FundingRateUpdate, NautilusDataType, OrderBookDelta, QuoteTick, TradeTick},
    enums::{AccountType, AggressorSide, BookAction, BookType, OmsType, OrderSide},
    identifiers::{InstrumentId, StrategyId, TradeId},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    types::{Price, Quantity},
};
use nautilus_persistence::{
    backend::parquet::catalog::ParquetDataCatalog, config::DataCatalogConfig,
};
use nautilus_trading::{Strategy, StrategyConfig, StrategyCore, nautilus_strategy};
use rstest::fixture;
use rust_decimal::Decimal;
use tempfile::TempDir;
use ustr::Ustr;

pub(super) fn create_catalog_with_quotes(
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

pub(super) fn create_catalog_with_quotes_and_trades(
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

pub(super) fn create_catalog_with_funding_rates(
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

pub(super) fn binance_venue_config() -> BacktestVenueConfig {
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

pub(super) fn data_config(catalog_path: &str, instrument_id: InstrumentId) -> BacktestDataConfig {
    catalog_data_config(
        catalog_path,
        instrument_id,
        NautilusDataType::QuoteTick,
        None,
    )
}

pub(super) fn catalog_data_config(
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

pub(super) fn run_config(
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

pub(super) struct CountingStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    quote_count: usize,
}

impl CountingStrategy {
    pub(super) fn new(instrument_id: InstrumentId) -> Self {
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

pub(super) struct FailingStartStrategy {
    core: StrategyCore,
}

impl FailingStartStrategy {
    pub(super) fn new() -> Self {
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

pub(super) struct MarketOrderStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    submitted: bool,
}

impl MarketOrderStrategy {
    pub(super) fn new(instrument_id: InstrumentId) -> Self {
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
            let order = self
                .order()
                .market()
                .instrument_id(instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(trade_size)
                .call();
            self.submit_order(order, None, None, None)?;
        }

        Ok(())
    }
}

pub(super) struct ShutdownOnTick {
    core: StrategyCore,
    instrument_id: InstrumentId,
    shutdown_after: usize,
    tick_count: usize,
}

impl ShutdownOnTick {
    pub(super) fn new(instrument_id: InstrumentId, shutdown_after: usize) -> Self {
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

pub(super) struct RecordingStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    timestamps: Rc<RefCell<Vec<UnixNanos>>>,
}

impl RecordingStrategy {
    pub(super) fn new(
        instrument_id: InstrumentId,
        timestamps: Rc<RefCell<Vec<UnixNanos>>>,
    ) -> Self {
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

pub(super) struct LogErrorOnTick {
    core: StrategyCore,
    instrument_id: InstrumentId,
    error_after: usize,
    tick_count: usize,
}

impl LogErrorOnTick {
    pub(super) fn new(instrument_id: InstrumentId, error_after: usize) -> Self {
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

#[fixture]
pub(super) fn instrument_versions(
    mut crypto_perpetual_ethusdt: CryptoPerpetual,
) -> [InstrumentAny; 2] {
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

pub(super) fn create_instrument_catalog(
    instruments: Vec<InstrumentAny>,
) -> (TempDir, ParquetDataCatalog) {
    let dir = TempDir::new().unwrap();
    let catalog = ParquetDataCatalog::builder()
        .uri(dir.path())
        .build()
        .unwrap();
    catalog.write_instruments(instruments).unwrap();
    (dir, catalog)
}

pub(super) fn quote_at(instrument_id: InstrumentId, ts: u64) -> QuoteTick {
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

pub(super) fn observe_price_increments(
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

pub(super) fn book_delta(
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

pub(super) fn l2_venue_config() -> BacktestVenueConfig {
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
