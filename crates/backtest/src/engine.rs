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

//! The core `BacktestEngine` for backtesting on historical data.
//!
//! Streaming backtests settle worker-backed catalog reads before dispatching the next data
//! command or advancing simulated time. The backtest runner sets one wall-clock deadline per
//! command and waits for worker replies on synchronous channels. The data engine processes each
//! reply synchronously and defers paging until the runner checks the deadline.

#[cfg(feature = "streaming")]
use std::time::{Duration, Instant};
use std::{
    any::Any,
    cell::{Cell, OnceCell, RefCell},
    fmt::{Debug, Display},
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    rc::{Rc, Weak},
    sync::Arc,
};

use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use nautilus_analysis::{PortfolioStatistics, analyzer::PortfolioAnalyzer};
#[cfg(feature = "streaming")]
use nautilus_common::runner::drain_data_cmd_queue_with;
use nautilus_common::{
    actor::{self, CallbackDispatchError, DataActor, DataActorNative, QueuedCallbackScope},
    cache::Cache,
    clients::ExecutionClient,
    clock::{Clock, VirtualClock},
    component::{Component, component_state, stop_component},
    enums::{ComponentState, LogColor},
    log_info,
    logging::{
        logging_clock_set_realtime_mode, logging_clock_set_static_mode,
        logging_clock_set_static_time,
    },
    msgbus::{self, MessagingSwitchboard},
    runner::{
        SyncDataCommandSender, SyncTradingCommandSender, clear_command_queues,
        data_cmd_queue_is_empty, drain_data_cmd_queue, drain_trading_cmd_queue,
        replace_data_cmd_sender, replace_exec_cmd_sender, trading_cmd_queue_is_empty,
    },
    timer::{TimeEvent, TimeEventCallback, TimeEventHandler},
};
use nautilus_core::{
    DurationNanos, UUID4, UnixNanos, datetime::unix_nanos_to_iso8601,
    string::formatting::Separable, time::nanos_since_unix_epoch,
};
use nautilus_data::client::DataClientAdapter;
use nautilus_execution::models::fill::FillModelHandle;
use nautilus_model::{
    accounts::{Account, AccountAny},
    data::{Data, DataBatch, DataRef, HasTsInit},
    enums::{AccountType, AggregationSource, BarIntervalType, BookType, PriceType},
    identifiers::{AccountId, ClientId, ComponentId, InstrumentId, StrategyId, TraderId, Venue},
    instruments::{Instrument, InstrumentAny},
    position::Position,
};
#[cfg(feature = "streaming")]
use nautilus_persistence::catalog::worker::CatalogReadTimeout;
use nautilus_portfolio::portfolio::is_snapshot_timer;
#[cfg(feature = "python")]
use nautilus_system::trader::Trader;
use nautilus_system::{config::NautilusKernelConfig, kernel::NautilusKernel};
use nautilus_trading::{
    ExecutionAlgorithm, ExecutionAlgorithmNative,
    strategy::{MarketExitStopErrors, Strategy, StrategyNative},
};

use crate::{
    accumulator::{TimeEventAccumulator, compare_time_handlers},
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    data_client::BacktestDataClient,
    data_iterator::BacktestDataIterator,
    exchange::{SettlementScope, SimulatedExchange},
    execution_client::BacktestExecutionClient,
    result::{
        BacktestResult, CanonicalBacktestResult, CanonicalBacktestState, CanonicalDiagnostic,
        CanonicalDiagnosticCode, CanonicalRunOutcome,
    },
};

const CALLBACK_DRAIN_BUDGET: usize = 1024;
const SKIPPED_PRECISION_MISMATCH: &str = "execution.skipped_precision_mismatch";
const SHUTDOWN_REASON: &str = "shutdown.reason";
#[cfg(feature = "streaming")]
const CATALOG_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// Core backtesting engine for running event-driven strategy backtests on historical data.
///
/// The `BacktestEngine` provides a high-fidelity simulation environment that processes
/// historical market data chronologically through an event-driven architecture. It maintains
/// simulated exchanges with realistic order matching and execution, allowing strategies
/// to be tested exactly as they would run in live trading:
///
/// - Event-driven data replay with configurable latency models.
/// - Multi-venue and multi-asset support.
/// - Realistic order matching and execution simulation.
/// - Strategy and portfolio performance analysis.
/// - Transition from backtesting to live trading.
pub struct BacktestEngine {
    kernel: NautilusKernel,
    instance_id: UUID4,
    config: BacktestEngineConfig,
    accumulator: TimeEventAccumulator,
    run_config_id: Option<String>,
    run_id: Option<UUID4>,
    #[cfg(feature = "streaming")]
    replay_mode: ReplayMode,
    venues: IndexMap<Venue, Rc<RefCell<SimulatedExchange>>>,
    exec_clients: Vec<BacktestExecutionClient>,
    initial_instruments: Option<AHashMap<InstrumentId, InitialInstrument>>,
    has_book_processed: AHashSet<InstrumentId>,
    data_iterator: BacktestDataIterator,
    replay_metadata: ReplayDataMetadata,
    replay_observer: Option<Box<dyn FnMut()>>,
    iteration: usize,
    force_stop: bool,
    panicked: bool,
    last_ns: UnixNanos,
    last_module_ns: Option<UnixNanos>,
    last_liquidation_ns: Option<UnixNanos>,
    end_ns: UnixNanos,
    run_started: Option<UnixNanos>,
    run_finished: Option<UnixNanos>,
    backtest_start: Option<UnixNanos>,
    backtest_end: Option<UnixNanos>,
    precision_skip_warned: Cell<bool>,
    funding_error: Option<String>,
    terminal_error: Option<TerminalRunError>,
}

impl Debug for BacktestEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BacktestEngine))
            .field("instance_id", &self.instance_id)
            .field("run_config_id", &self.run_config_id)
            .field("run_id", &self.run_id)
            .finish_non_exhaustive()
    }
}

impl BacktestEngine {
    /// Create a new [`BacktestEngine`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the core `NautilusKernel` fails to initialize.
    pub fn new(mut config: BacktestEngineConfig) -> anyhow::Result<Self> {
        // The engine does not replay `add_instrument` on reset, so reruns rely
        // on the cache retaining instruments regardless of the caller's config.
        let mut cache_config = config.cache.unwrap_or_default();
        cache_config.drop_instruments_on_reset = false;
        config.cache = Some(cache_config);

        let kernel = NautilusKernel::new("BacktestEngine".to_string(), config.clone())?;
        let instance_id = kernel.instance_id;

        #[cfg(feature = "python")]
        if let Some(controller) = config.controller.as_ref() {
            Trader::add_controller_from_importable_config(&kernel.trader, controller)?;
        }
        #[cfg(not(feature = "python"))]
        if let Some(controller) = config.controller.as_ref() {
            anyhow::bail!(
                "BacktestEngineConfig.controller for importable controller '{}' requires the python feature",
                controller.controller_path
            );
        }

        Ok(Self {
            kernel,
            instance_id,
            config,
            accumulator: TimeEventAccumulator::new(),
            run_config_id: None,
            run_id: None,
            #[cfg(feature = "streaming")]
            replay_mode: ReplayMode::OneShot,
            venues: IndexMap::new(),
            exec_clients: Vec::new(),
            initial_instruments: None,
            has_book_processed: AHashSet::new(),
            data_iterator: BacktestDataIterator::new(),
            replay_metadata: ReplayDataMetadata::default(),
            replay_observer: None,
            iteration: 0,
            force_stop: false,
            panicked: false,
            last_ns: UnixNanos::default(),
            last_module_ns: None,
            last_liquidation_ns: None,
            end_ns: UnixNanos::default(),
            run_started: None,
            run_finished: None,
            backtest_start: None,
            backtest_end: None,
            precision_skip_warned: Cell::new(false),
            funding_error: None,
            terminal_error: None,
        })
    }

    /// Returns a reference to the underlying kernel.
    #[must_use]
    pub const fn kernel(&self) -> &NautilusKernel {
        &self.kernel
    }

    /// Returns a mutable reference to the underlying kernel.
    pub fn kernel_mut(&mut self) -> &mut NautilusKernel {
        &mut self.kernel
    }

    /// Returns the trader ID for this engine.
    #[must_use]
    pub fn trader_id(&self) -> TraderId {
        self.kernel.trader_id()
    }

    /// Returns the machine ID for this engine.
    #[must_use]
    pub fn machine_id(&self) -> &str {
        self.kernel.machine_id()
    }

    /// Returns the unique instance ID for this engine.
    #[must_use]
    pub fn instance_id(&self) -> UUID4 {
        self.instance_id
    }

    /// Returns the current iteration count.
    #[must_use]
    pub fn iteration(&self) -> usize {
        self.iteration
    }

    /// Returns the last run config ID, if any.
    #[must_use]
    pub fn run_config_id(&self) -> Option<&str> {
        self.run_config_id.as_deref()
    }

    /// Returns the last run ID, if any.
    #[must_use]
    pub const fn run_id(&self) -> Option<UUID4> {
        self.run_id
    }

    /// Returns when the last run started, if any.
    #[must_use]
    pub const fn run_started(&self) -> Option<UnixNanos> {
        self.run_started
    }

    /// Returns when the last run finished, if any.
    #[must_use]
    pub const fn run_finished(&self) -> Option<UnixNanos> {
        self.run_finished
    }

    pub(crate) const fn catalog_read_timed_out(&self) -> bool {
        matches!(
            self.terminal_error,
            Some(TerminalRunError::CatalogRead(_) | TerminalRunError::CatalogOutputSeal(_))
        )
    }

    /// Returns the last backtest range start, if any.
    #[must_use]
    pub const fn backtest_start(&self) -> Option<UnixNanos> {
        self.backtest_start
    }

    /// Returns the last backtest range end, if any.
    #[must_use]
    pub const fn backtest_end(&self) -> Option<UnixNanos> {
        self.backtest_end
    }

    #[cfg(feature = "streaming")]
    pub(crate) const fn has_replay_data(&self) -> bool {
        self.replay_metadata.len > 0
    }

    pub(crate) fn replay_start(&self, start: Option<UnixNanos>) -> UnixNanos {
        start.unwrap_or_else(|| self.replay_metadata.ts_first.unwrap_or_default())
    }

    /// Sets a callback to run after each processed replay row.
    ///
    /// The callback runs after the data engine and cache borrows are released.
    /// [`Self::reset`] retains it for subsequent runs. [`Self::dispose`] drops it.
    /// Pass `None` to remove it earlier.
    pub fn set_replay_observer(&mut self, observer: Option<Box<dyn FnMut()>>) {
        self.replay_observer = observer;
    }

    /// Returns the list of registered venue identifiers.
    #[must_use]
    pub fn list_venues(&self) -> Vec<Venue> {
        self.venues.keys().copied().collect()
    }

    /// # Errors
    ///
    /// Returns an error if the venue is already registered, initializing the simulated exchange
    /// fails, or registering its execution client fails.
    pub fn add_venue(&mut self, config: SimulatedVenueConfig) -> anyhow::Result<()> {
        // `routing` and `frozen_account` flow to the exec client, so capture
        // them before the config is consumed by the exchange constructor.
        let venue = config.venue;
        if self.venues.contains_key(&venue) {
            anyhow::bail!("Venue {venue} is already registered");
        }

        let routing = Some(config.routing);
        let frozen_account = Some(config.frozen_account);
        let use_message_queue = config.use_message_queue;

        let exchange =
            SimulatedExchange::new(config, self.kernel.cache.clone(), self.kernel.clock.clone())?;
        let exchange = Rc::new(RefCell::new(exchange));

        let account_id = AccountId::from(format!("{venue}-001").as_str());

        let exec_client = BacktestExecutionClient::new(
            self.config.trader_id(),
            account_id,
            &exchange,
            self.kernel.cache.clone(),
            self.kernel.clock.clone(),
            routing,
            frozen_account,
        );

        if !use_message_queue {
            exchange
                .borrow_mut()
                .set_event_handler(exec_client.order_event_handler());
        }

        exchange
            .borrow_mut()
            .register_client(Rc::new(exec_client.clone()));

        {
            let mut exec_engine = self.kernel.exec_engine.borrow_mut();
            let client_id = exec_client.client_id();
            exec_engine.register_client(Box::new(exec_client.clone()))?;
            if let Err(e) = exec_engine.register_venue_routing(client_id, venue) {
                exec_engine.deregister_client(client_id)?;
                return Err(e);
            }
        }

        SimulatedExchange::register_spread_quote_endpoint(&exchange);
        self.venues.insert(venue, exchange);
        self.exec_clients.push(exec_client);

        log::info!("Adding exchange {venue} to engine");

        Ok(())
    }

    /// Changes the fill model for the specified venue.
    pub fn change_fill_model(&mut self, venue: Venue, fill_model: FillModelHandle) {
        if let Some(exchange) = self.venues.get_mut(&venue) {
            exchange.borrow_mut().set_fill_model(fill_model);
        } else {
            log::warn!(
                "BacktestEngine::change_fill_model called for unknown venue {venue}, ignoring"
            );
        }
    }

    /// Adds an instrument to the backtest engine for the specified venue.
    ///
    /// Adding an instrument that is already registered with the same definition is a
    /// no-op. Event timestamps are ignored when comparing definitions.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument's associated venue has not been added via `add_venue`.
    /// - An instrument with the same ID is already registered with a different definition.
    /// - Attempting to add a `CurrencyPair` instrument for a single-currency CASH account.
    pub fn add_instrument(&mut self, instrument: &InstrumentAny) -> anyhow::Result<()> {
        let instrument_id = instrument.id();
        if let Some(exchange) = self.venues.get(&instrument.id().venue) {
            if exchange.borrow().is_instrument_registered(instrument)? {
                log::debug!("Instrument {instrument_id} is already registered");
                return Ok(());
            }

            if matches!(
                instrument,
                InstrumentAny::CurrencyPair(_) | InstrumentAny::TokenizedAsset(_)
            ) && exchange.borrow().account_type != AccountType::Margin
                && exchange.borrow().base_currency.is_some()
            {
                anyhow::bail!(
                    "Cannot add a multi-currency spot instrument {instrument_id} for a venue with a single-currency CASH account"
                )
            }
            exchange.borrow_mut().add_instrument(instrument.clone())?;
            if let Some(expiration_ns) = instrument.expiration_ns() {
                self.set_instrument_expiration_timer(exchange, instrument_id, expiration_ns)?;
            }
        } else {
            anyhow::bail!(
                "Cannot add an `Instrument` object without first adding its associated venue {}",
                instrument.id().venue
            )
        }

        self.add_market_data_client_if_not_exists(instrument.id().venue);

        self.kernel
            .data_engine
            .borrow_mut()
            .process(instrument as &dyn Any);

        if let Some(instruments) = &mut self.initial_instruments {
            instruments.insert(
                instrument_id,
                InitialInstrument {
                    definition: instrument.clone(),
                    venue_registered: true,
                },
            );
        }

        log::info!(
            "Added instrument {} to exchange {}",
            instrument_id,
            instrument_id.venue
        );
        Ok(())
    }

    #[cfg(feature = "streaming")]
    pub(crate) fn add_starting_instruments<'a>(
        &mut self,
        mut instruments: impl Iterator<Item = &'a InstrumentAny>,
    ) -> anyhow::Result<()> {
        // Preserve the cache-only catalog definitions for the next reset
        let initial = self
            .initial_instruments
            .take()
            .unwrap_or_else(|| self.snapshot_instruments());
        let result = instruments.try_for_each(|instrument| self.add_instrument(instrument));
        self.initial_instruments = Some(initial);
        result
    }

    #[cfg(feature = "streaming")]
    pub(crate) fn rollback_catalog_startup(&mut self) -> anyhow::Result<()> {
        if self.initial_instruments.is_none() {
            return Ok(());
        }

        for (&venue, exchange) in &self.venues {
            let mut exchange = exchange.borrow_mut();
            let mut removed_expirations: AHashSet<_> = exchange
                .instrument_expirations()
                .into_iter()
                .map(|(_, expiry)| expiry)
                .collect();
            self.retain_starting_instruments(&mut exchange);

            for (_, expiry) in exchange.instrument_expirations() {
                removed_expirations.remove(&expiry);
            }

            for expiry in removed_expirations {
                let name = Self::instrument_expiration_timer_name(venue, expiry);
                self.kernel.clock.borrow_mut().cancel_timer(&name);
            }
        }

        self.restore_starting_instruments()
    }

    /// Adds data to the engine for replay during the backtest run.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `data` is empty.
    /// - `data` contains DeFi data and this crate is built without its `defi` feature.
    /// - `validate` is `true`, the first element is built-in market data (excluding
    ///   custom and DeFi data), and its instrument has not been added to the cache via
    ///   [`add_instrument`](Self::add_instrument).
    /// - `validate` is `true` and the first element is a [`Data::Bar`] whose
    ///   `aggregation_source` is not [`AggregationSource::External`].
    pub fn add_data(
        &mut self,
        mut data: Vec<Data>,
        client_id: Option<ClientId>,
        validate: bool,
        sort: bool,
    ) -> anyhow::Result<()> {
        if sort {
            data.sort_by_key(HasTsInit::ts_init);
        }

        let stream_name =
            self.register_added_data(data.iter().map(DataRef::from), client_id, validate)?;
        self.data_iterator.add_data(&stream_name, data, true);
        self.replay_metadata.unsorted = !sort;

        Ok(())
    }

    /// Adds a typed data batch to the engine for replay during the backtest run.
    ///
    /// The batch keeps its typed storage through replay, so no per-item [`Data`] value is
    /// constructed. Items are ordered by replay key as the batch is added; `sort` records whether
    /// the engine may run, matching [`add_data`](Self::add_data).
    ///
    /// # Errors
    ///
    /// Returns an error if [`add_data`](Self::add_data) fails.
    pub fn add_data_batch(
        &mut self,
        data: DataBatch,
        client_id: Option<ClientId>,
        validate: bool,
        sort: bool,
    ) -> anyhow::Result<()> {
        let stream_name = self.register_added_data(
            (0..data.len()).filter_map(|index| data.get(index)),
            client_id,
            validate,
        )?;
        self.data_iterator.add_data_batch(&stream_name, data, true);
        self.replay_metadata.unsorted = !sort;

        Ok(())
    }

    fn register_added_data<'a>(
        &mut self,
        items: impl Iterator<Item = DataRef<'a>> + Clone,
        client_id: Option<ClientId>,
        validate: bool,
    ) -> anyhow::Result<String> {
        #[cfg(not(feature = "defi"))]
        let _ = client_id;

        self.validate_added_data(&items, validate)?;

        // Track has_data / has_book_data unconditionally so the depth-vs-data
        // run-time check still fires for callers that pass validate=false
        // (e.g. node.rs run_oneshot loading from a catalog). Time bounds are
        // also tracked here so start/end defaults are correct even when the
        // batch was added with sort=false.
        let mut count = 0;
        let mut batch_min_ts: Option<UnixNanos> = None;
        let mut batch_max_ts: Option<UnixNanos> = None;
        let mut last_instrument = None;

        #[cfg(feature = "defi")]
        if items.clone().any(is_defi) {
            self.add_defi_data_client_if_not_exists(client_id);
        }

        for item in items {
            count += 1;
            let ts = item.ts_init();
            batch_min_ts = Some(batch_min_ts.map_or(ts, |cur| cur.min(ts)));
            batch_max_ts = Some(batch_max_ts.map_or(ts, |cur| cur.max(ts)));

            self.register_data_instrument(item, &mut last_instrument);
        }

        let metadata = &mut self.replay_metadata;
        if let Some(ts) = batch_min_ts
            && metadata.ts_first.is_none_or(|t| ts < t)
        {
            metadata.ts_first = Some(ts);
        }

        if let Some(ts) = batch_max_ts
            && metadata.ts_last.is_none_or(|t| ts > t)
        {
            metadata.ts_last = Some(ts);
        }

        metadata.len += count;
        let stream_name = Self::data_stream_name(metadata.stream_count);
        metadata.stream_count += 1;

        log::info!(
            "Added {count} data element{} to BacktestEngine ({} total)",
            if count == 1 { "" } else { "s" },
            metadata.len,
        );

        Ok(stream_name)
    }

    fn data_stream_name(index: usize) -> String {
        format!("backtest_data_{index}")
    }

    fn validate_added_data<'a>(
        &self,
        items: &(impl Iterator<Item = DataRef<'a>> + Clone),
        validate: bool,
    ) -> anyhow::Result<()> {
        let mut items = items.clone();

        let Some(first) = items.next() else {
            anyhow::bail!("data was empty");
        };

        #[cfg(not(feature = "defi"))]
        anyhow::ensure!(
            !is_defi(first) && !items.any(is_defi),
            "DeFi data requires the nautilus-backtest `defi` feature"
        );

        if !validate || is_defi(first) || matches!(first, DataRef::Custom(_)) {
            return Ok(());
        }

        let first_instrument_id = first.instrument_id();
        anyhow::ensure!(
            self.kernel
                .cache
                .borrow()
                .instrument(&first_instrument_id)
                .is_some(),
            "Instrument {first_instrument_id} for the given data not found in the cache. \
             Add the instrument through `add_instrument()` prior to adding related data."
        );

        if let DataRef::Bar(bar) = first {
            anyhow::ensure!(
                bar.bar_type.aggregation_source() == AggregationSource::External,
                "bar_type.aggregation_source must be External, was {:?}",
                bar.bar_type.aggregation_source(),
            );
        }

        Ok(())
    }

    fn register_data_instrument(
        &mut self,
        item: DataRef<'_>,
        last_instrument: &mut Option<(InstrumentId, bool)>,
    ) {
        if is_defi(item) {
            return;
        }

        if matches!(item, DataRef::Custom(_)) {
            // Custom data routes by DataType and is independent of market venue bookkeeping.
            return;
        }

        let instr_id = item.instrument_id();
        if matches!(item, DataRef::Instrument(_)) {
            self.add_market_data_client_if_not_exists(instr_id.venue);
            return;
        }

        if last_instrument.is_none_or(|(id, _)| id != instr_id) {
            self.add_market_data_client_if_not_exists(instr_id.venue);
            *last_instrument = Some((instr_id, false));
        }

        if let Some((_, has_data @ false)) = last_instrument
            && !is_index_reference(item)
        {
            self.replay_metadata.has_data.insert(instr_id);
            *has_data = true;
        }

        if item.is_order_book_data() {
            self.replay_metadata.has_book_data.insert(instr_id);
        }
    }

    /// Adds an actor to the backtest engine.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is already registered or the trader is in an invalid
    /// state for actor registration.
    pub fn add_actor<T>(&mut self, actor: T) -> anyhow::Result<()>
    where
        T: DataActor + DataActorNative + Component + Debug + 'static,
    {
        self.kernel.trader.borrow_mut().add_actor(actor)
    }

    /// Adds the given actors to the backtest engine. Stops at the first error.
    ///
    /// # Errors
    ///
    /// Returns an error if any actor fails to register; preceding actors remain registered.
    pub fn add_actors<T>(&mut self, actors: Vec<T>) -> anyhow::Result<()>
    where
        T: DataActor + DataActorNative + Component + Debug + 'static,
    {
        for actor in actors {
            self.add_actor(actor)?;
        }
        Ok(())
    }

    /// Adds a strategy to the backtest engine.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is already registered or the trader is in an invalid
    /// state for strategy registration.
    pub fn add_strategy<T>(&mut self, strategy: T) -> anyhow::Result<()>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        self.kernel.trader.borrow_mut().add_strategy(strategy)
    }

    /// Adds the given strategies to the backtest engine. Stops at the first error.
    ///
    /// # Errors
    ///
    /// Returns an error if any strategy fails to register; preceding strategies remain registered.
    pub fn add_strategies<T>(&mut self, strategies: Vec<T>) -> anyhow::Result<()>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        for strategy in strategies {
            self.add_strategy(strategy)?;
        }
        Ok(())
    }

    /// Adds an execution algorithm to the backtest engine.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is already registered or the trader is running.
    pub fn add_exec_algorithm<T>(&mut self, exec_algorithm: T) -> anyhow::Result<()>
    where
        T: ExecutionAlgorithm + ExecutionAlgorithmNative + Component + Debug + 'static,
    {
        self.kernel
            .trader
            .borrow_mut()
            .add_exec_algorithm(exec_algorithm)
    }

    /// Adds the given execution algorithms to the backtest engine. Stops at the first error.
    ///
    /// # Errors
    ///
    /// Returns an error if any execution algorithm fails to register; preceding algorithms remain
    /// registered.
    pub fn add_exec_algorithms<T>(&mut self, exec_algorithms: Vec<T>) -> anyhow::Result<()>
    where
        T: ExecutionAlgorithm + ExecutionAlgorithmNative + Component + Debug + 'static,
    {
        for exec_algorithm in exec_algorithms {
            self.add_exec_algorithm(exec_algorithm)?;
        }
        Ok(())
    }

    /// Run a backtest.
    ///
    /// Processes all data chronologically. When `streaming` is false (default),
    /// finalizes the run via [`end`](Self::end). When `streaming` is true, the
    /// run pauses without finalizing so additional data batches can be loaded.
    /// Timer advancement stops at data exhaustion to avoid producing synthetic
    /// events (e.g. zero-volume bars) past the current batch.
    ///
    /// Each streaming batch must include every data item with its final `ts_init`;
    /// splitting one replay timestamp across calls can finalize timers and venue
    /// modules before later items at that timestamp. [`BacktestNode`](crate::node::BacktestNode)
    /// aligns its chunks to this boundary.
    ///
    /// Streaming workflow:
    /// 1. Add initial data and strategies
    /// 2. Loop: call `run(streaming=true)`, `clear_data()`, `add_data(next_batch)`
    /// 3. After all batches: call `end()` to finalize
    ///
    /// # Errors
    ///
    /// Returns an error if the backtest encounters an unrecoverable state or a trader component
    /// fails to stop. A managed stop failure ends a streaming run and triggers finalization.
    /// Callback dispatch failures abort the run and stop the trader and engines, including when
    /// a failure is already latched before entry. An account rejecting a fill's balance update,
    /// such as a cash balance going negative without borrowing, also aborts the run.
    /// Unsupported liquidation precision and a catalog read timeout abort the run and require a
    /// reset. If a native panic escapes replay or finalization, the engine discards pending
    /// callbacks and propagates the panic. Later calls to `run` or `end` return an error until a
    /// successful reset.
    pub fn run(
        &mut self,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        run_config_id: Option<String>,
        streaming: bool,
    ) -> anyhow::Result<()> {
        self.with_queued_callbacks(|engine, stop_errors| {
            engine.run_batch(start, end, run_config_id, streaming, stop_errors)
        })
    }

    fn with_queued_callbacks(
        &mut self,
        operation: impl FnOnce(&mut Self, &MarketExitStopErrors) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if self.panicked {
            return Err(CallbackDispatchError::RuntimeUnwound.into());
        }

        let _delivery = QueuedCallbackScope::enter();
        let stop_errors = MarketExitStopErrors::enter();
        match catch_unwind(AssertUnwindSafe(|| operation(self, &stop_errors))) {
            Ok(result) => stop_errors.finish(result),
            Err(panic) => {
                self.panicked = true;
                logging_clock_set_realtime_mode();
                actor::fail_callback_runtime();
                self.discard_run_work();
                resume_unwind(panic);
            }
        }
    }

    fn run_batch(
        &mut self,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        run_config_id: Option<String>,
        streaming: bool,
        stop_errors: &MarketExitStopErrors,
    ) -> anyhow::Result<()> {
        if let Some(error) = actor::callback_failure() {
            self.abort_run();
            return Err(error.into());
        }

        if let Some(error) = &self.funding_error {
            anyhow::bail!("{error}");
        }

        if let Some(error) = &self.terminal_error {
            anyhow::bail!("{error}");
        }

        if let Err(e) = self.check_exchange_errors() {
            self.abort_run();
            return Err(e);
        }

        self.check_balance_error()?;

        if let Err(e) = self.run_impl(start, end, run_config_id, streaming) {
            let callback_error = actor::callback_failure();

            if is_catalog_read_timeout(&e) {
                self.abort_catalog_read(&e);
            } else if callback_error.is_some()
                || e.is::<CallbackDispatchError>()
                || self.funding_error.is_some()
                || self.terminal_error.is_some()
                || self.kernel.portfolio.borrow().balance_error().is_some()
                || self
                    .venues
                    .values()
                    .any(|exchange| exchange.borrow().has_callback_error())
            {
                self.abort_run();
            } else {
                return Err(self.settle_replay_error(e, stop_errors));
            }
            return Err(match callback_error {
                Some(callback_error) if !e.is::<CallbackDispatchError>() => {
                    let message = format!("Callback dispatch failed: {callback_error}; {e:#}");
                    e.context(message)
                }
                _ => e,
            });
        }

        // Streaming batches retain deferred commands until finalization. A shutdown request
        // or managed stop failure ends replay and drains those commands before returning.
        if !streaming
            || self.force_stop
            || self.kernel.is_shutdown_requested()
            || stop_errors.has_errors()
        {
            self.finish_run()?;
        }

        Ok(())
    }

    fn run_impl(
        &mut self,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        run_config_id: Option<String>,
        streaming: bool,
    ) -> anyhow::Result<()> {
        self.validate_run_data()?;

        let start_ns = self.replay_start(start);
        let end_ns = end.unwrap_or_else(|| self.replay_metadata.ts_last.unwrap_or(start_ns));
        anyhow::ensure!(start_ns <= end_ns, "start was > end");

        #[cfg(feature = "streaming")]
        {
            self.replay_mode = if streaming {
                ReplayMode::Streaming
            } else {
                ReplayMode::OneShot
            };
        }

        self.end_ns = end_ns;
        self.last_ns = start_ns;
        self.last_module_ns = None;

        let clocks = self.collect_all_clocks();
        Self::set_all_clocks_time(&clocks, start_ns);
        if self.run_id.is_none() {
            self.initialize_run(start_ns, run_config_id, &clocks)?;

            if self.kernel.is_event_store_replay() {
                self.log_pre_run();
                Self::drain_callbacks()?;
                return Ok(());
            }

            self.start_trader()?;
        }

        self.log_run();
        self.replay_data(start_ns, end_ns, streaming)?;
        self.finish_replay(end_ns, streaming)?;
        if streaming {
            Self::drain_callbacks()?;
        }

        Ok(())
    }

    fn validate_run_data(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.replay_metadata.unsorted,
            "Data has been added but not sorted, call `engine.sort_data()` or use \
             `engine.add_data(..., sort=true)` before running"
        );

        for exchange in self.venues.values() {
            let exchange = exchange.borrow();
            let book_type_has_depth = exchange.book_type() as u8 > BookType::L1_MBP as u8;
            if !book_type_has_depth {
                continue;
            }

            for instrument_id in exchange.instrument_ids() {
                let has_data = self.replay_metadata.has_data.contains(instrument_id);
                let missing_book_data = !self.replay_metadata.has_book_data.contains(instrument_id)
                    && !self.has_book_processed.contains(instrument_id);

                if has_data && missing_book_data {
                    anyhow::bail!(
                        "No order book data found for instrument '{instrument_id}' when `book_type` \
                         is '{:?}'. Set the venue `book_type` to 'L1_MBP' (for top-of-book data \
                         like quotes, trades, and bars) or provide order book data for this \
                         instrument.",
                        exchange.book_type()
                    );
                }
            }
        }

        Ok(())
    }

    fn initialize_run(
        &mut self,
        start_ns: UnixNanos,
        run_config_id: Option<String>,
        clocks: &ClockSnapshot,
    ) -> anyhow::Result<()> {
        self.set_instrument_expiration_timers()?;

        if self.initial_instruments.is_none() {
            self.initial_instruments = Some(self.snapshot_instruments());
        }

        self.run_config_id = run_config_id;
        self.run_id = Some(UUID4::new());
        self.run_started = Some(UnixNanos::from(nanos_since_unix_epoch()));
        self.backtest_start = Some(start_ns);

        for exchange in self.venues.values() {
            let mut ex = exchange.borrow_mut();
            ex.initialize_account();
            ex.load_open_orders();
        }

        // Re-set clocks after account init
        Self::set_all_clocks_time(clocks, start_ns);

        // Reset force stop flag
        self.force_stop = false;
        self.kernel.reset_shutdown_flag();

        // Initialize sync command senders (once per thread)
        Self::init_command_senders();

        // Set logging to static clock mode for deterministic timestamps
        logging_clock_set_static_mode();
        logging_clock_set_static_time(start_ns.as_u64());

        // Start kernel, then stop before trader startup for event-store replay
        self.kernel.start();
        Ok(())
    }

    fn snapshot_instruments(&self) -> AHashMap<InstrumentId, InitialInstrument> {
        let cache = self.kernel.cache.borrow();
        cache
            .instrument_ids(None)
            .into_iter()
            .filter_map(|id| {
                let definition = cache.instrument(id)?.clone();
                let venue_registered = self
                    .venues
                    .get(&id.venue)
                    .is_some_and(|exchange| exchange.borrow().get_matching_engine(id).is_some());
                Some((
                    *id,
                    InitialInstrument {
                        definition,
                        venue_registered,
                    },
                ))
            })
            .collect()
    }

    fn start_trader(&mut self) -> anyhow::Result<()> {
        if self.kernel.is_event_store_replay_configured() {
            anyhow::bail!("event-store replay did not start");
        }

        if let Err(e) = self.kernel.start_trader() {
            // Callback failures use run's outer abort path
            if actor::callback_failure().is_none() && !e.is::<CallbackDispatchError>() {
                self.abort_run();
            }

            return Err(e);
        }

        self.drain_startup_data_commands()?;
        self.log_pre_run();
        Ok(())
    }

    fn replay_data(
        &mut self,
        start_ns: UnixNanos,
        end_ns: UnixNanos,
        streaming: bool,
    ) -> anyhow::Result<()> {
        // Skip data before start_ns
        while self
            .data_iterator
            .peek()
            .is_some_and(|data| data.ts_init() < start_ns)
        {
            self.data_iterator.advance();
        }

        // Initialize last_ns before first data point
        if let Some(d) = self.data_iterator.peek() {
            let ts = d.ts_init();
            self.last_ns = ts.saturating_sub(DurationNanos::new(1));
        } else {
            self.last_ns = start_ns;
        }

        let mut ran_pre_data_timers = false;

        while let Some(ts_init) = self.next_replay_timestamp(streaming)? {
            if ts_init > end_ns {
                break;
            }

            if ts_init > self.last_ns {
                self.advance_time_impl(ts_init)?;
                ran_pre_data_timers = self.run_pre_data_bar_timers(ts_init)?;
            }

            // A timer fired during clock advance may have requested shutdown,
            // skip delivering this data point in that case
            if self.kernel.is_shutdown_requested() {
                self.force_stop = true;
                break;
            }

            if !self.replay_data_row(ts_init, ran_pre_data_timers)? {
                continue;
            }

            self.iteration += 1;

            if let Some(observer) = &mut self.replay_observer {
                observer();
            }
        }

        Ok(())
    }

    fn next_replay_timestamp(&mut self, streaming: bool) -> anyhow::Result<Option<UnixNanos>> {
        loop {
            if self.kernel.is_shutdown_requested() {
                log::info!("Shutdown requested via ShutdownSystem, ending backtest");
                self.force_stop = true;
            }

            if self.force_stop {
                log::info!("Force stop triggered, ending backtest");
                return Ok(None);
            }

            let Some(data) = self.data_iterator.peek() else {
                if streaming {
                    // In streaming mode, don't advance timers past the
                    // current batch. The next batch will provide more data
                    // and timers will fire naturally as time advances.
                    return Ok(None);
                }

                let done = self.process_next_timer()?;
                if self.data_iterator.peek().is_none() && done {
                    return Ok(None);
                }
                continue;
            };

            return Ok(Some(data.ts_init()));
        }
    }

    fn replay_data_row(
        &mut self,
        ts_init: UnixNanos,
        ran_pre_data_timers: bool,
    ) -> anyhow::Result<bool> {
        let settlement_scope = {
            let Some(mut data) = self.data_iterator.peek() else {
                return Ok(false);
            };

            let settlement_scope = Self::settlement_scope(data);

            if matches!(data, DataRef::Instrument(_)) {
                self.update_replay_instrument(ts_init)?;

                // Timer updates borrow the engine, so reborrow the current row afterward
                data = self.data_iterator.peek().expect("replay row exists");
            }

            Self::route_data_to_exchange(
                &self.venues,
                &mut self.has_book_processed,
                &self.kernel.clock,
                data,
            )?;
            self.kernel.data_engine.borrow_mut().process_data_ref(data);
            settlement_scope
        };

        self.data_iterator.advance();

        // Deliver the row's callbacks before queued commands and venue settlement
        Self::drain_callbacks()?;

        // Drain deferred commands, then process exchange queues
        self.drain_command_queues()?;
        self.settle_venues(ts_init, settlement_scope)?;

        let prev_last_ns = self.last_ns;

        // If timestamp changed (or exhausted), flush timers then run modules
        if self
            .data_iterator
            .peek()
            .is_none_or(|next| next.ts_init() > prev_last_ns)
        {
            let timer_scope = if ran_pre_data_timers {
                SettlementScope::All
            } else {
                SettlementScope::Data(None)
            };

            self.flush_accumulator_events(prev_last_ns, timer_scope)?;
            let settlement_scope = match timer_scope {
                SettlementScope::All => timer_scope,
                SettlementScope::Data(_) => settlement_scope,
            };

            self.finalize_timestamp(prev_last_ns, settlement_scope)?;
        }

        Ok(true)
    }

    fn update_replay_instrument(&mut self, ts_init: UnixNanos) -> anyhow::Result<()> {
        let Some(DataRef::Instrument(instrument)) = self.data_iterator.peek() else {
            return Ok(());
        };

        let Some(exchange) = self.venues.get(&instrument.id().venue) else {
            return Ok(());
        };

        let instrument_id = instrument.id();
        let mut exchange_ref = exchange.borrow_mut();
        let previous_expiration = exchange_ref
            .get_matching_engine(&instrument_id)
            .and_then(|engine| engine.instrument.expiration_ns());
        exchange_ref.set_clock_time(ts_init);
        exchange_ref.update_instrument(instrument)?;

        if let Some(previous) = previous_expiration
            && Some(previous) != instrument.expiration_ns()
            && !exchange_ref
                .instrument_expirations()
                .iter()
                .any(|(_, ns)| *ns == previous)
        {
            let name = Self::instrument_expiration_timer_name(instrument_id.venue, previous);
            self.kernel.clock.borrow_mut().cancel_timer(&name);
            self.accumulator.cancel_timer(&name);
        }

        if let Some(expiration_ns) = instrument.expiration_ns()
            && expiration_ns >= ts_init
            && let Some(engine) = exchange_ref.get_matching_engine(&instrument_id)
            && !engine.is_expiration_processed()
        {
            self.set_instrument_expiration_timer(exchange, instrument_id, expiration_ns)?;
        }

        Ok(())
    }

    fn finish_replay(&mut self, end_ns: UnixNanos, streaming: bool) -> anyhow::Result<()> {
        if !streaming || self.force_stop || self.kernel.is_shutdown_requested() {
            let ts_now = self.kernel.clock.borrow().timestamp_ns();
            self.finalize_timestamp(ts_now, SettlementScope::All)?;
        }

        // Cap at last_ns when streaming or after shutdown to avoid firing
        // timers past the current batch or the graceful stop
        let flush_ts = if streaming || self.force_stop || self.kernel.is_shutdown_requested() {
            self.last_ns
        } else {
            end_ns
        };

        self.flush_accumulator_events(flush_ts, SettlementScope::Data(None))?;

        Ok(())
    }

    fn settlement_scope(data: DataRef<'_>) -> SettlementScope {
        if is_index_reference(data) {
            return SettlementScope::Data(None);
        }

        match data {
            DataRef::BookDelta(_)
            | DataRef::BookDeltas(_)
            | DataRef::BookDepth(_)
            | DataRef::Quote(_)
            | DataRef::Trade(_)
            | DataRef::Bar(_)
            | DataRef::MarkPrice(_) => SettlementScope::Data(Some(data.instrument_id())),
            DataRef::IndexPrice(_) => SettlementScope::Data(None),
            DataRef::FundingRate(_) => SettlementScope::Data(Some(data.instrument_id())),
            DataRef::OptionGreeks(_) => SettlementScope::Data(None),
            DataRef::InstrumentStatus(_) | DataRef::InstrumentClose(_) => {
                SettlementScope::Data(Some(data.instrument_id()))
            }
            DataRef::Instrument(_) | DataRef::Custom(_) => SettlementScope::Data(None),
            #[cfg(feature = "defi")]
            DataRef::Defi(_) => SettlementScope::Data(None),
            #[cfg(not(feature = "defi"))]
            #[allow(
                unreachable_patterns,
                reason = "DeFi variants can exist without this crate's defi feature"
            )]
            _ => SettlementScope::Data(None),
        }
    }

    fn abort_run(&mut self) {
        self.force_stop = true;
        self.accumulator.clear();
        let failed_before_stop = actor::callback_failure().is_some();
        self.abort_trader();

        if !failed_before_stop && let Some(failure) = actor::callback_failure() {
            log::error!("Callback dispatch failed while aborting backtest: {failure}");
        }

        self.kernel.data_engine.borrow_mut().stop();
        self.kernel.risk_engine.borrow_mut().stop();
        self.kernel.exec_engine.borrow_mut().stop();
        self.discard_run_work();

        if matches!(self.terminal_error, Some(TerminalRunError::Liquidation(_)))
            && let Err(e) = self.kernel.close_streaming_writer()
        {
            log::error!("Failed to seal streaming output after liquidation error: {e}");
        }

        self.run_finished = Some(UnixNanos::from(nanos_since_unix_epoch()));
        self.backtest_end = Some(self.kernel.clock.borrow().timestamp_ns());
        logging_clock_set_realtime_mode();
    }

    fn abort_trader(&mut self) {
        let shutdown = self.kernel.begin_trader_shutdown();
        if let Err(e) = self.kernel.finish_trader_shutdown(shutdown, false) {
            log::error!("Failed to stop trader while aborting backtest: {e:#}");
        }
    }

    fn abort_catalog_read(&mut self, error: &anyhow::Error) {
        self.terminal_error = Some(TerminalRunError::CatalogRead(error.to_string()));

        for strategy_id in self.running_strategy_ids() {
            if let Err(e) = stop_component(&strategy_id.inner()) {
                log::error!("Failed to stop strategy {strategy_id} after catalog timeout: {e}");
            }
        }

        self.abort_run();
    }

    #[cfg_attr(
        not(feature = "streaming"),
        expect(
            clippy::needless_pass_by_ref_mut,
            reason = "Discard also resets replay mode when streaming is enabled"
        )
    )]
    fn discard_run_work(&mut self) {
        #[cfg(feature = "streaming")]
        self.cancel_catalog_reads();
        clear_command_queues();

        // Order events buffered by the aborted run must not reach a later settlement
        for client in &self.exec_clients {
            client.discard_queued_events();
        }

        if let Err(e) = actor::clear_callbacks() {
            log::error!("Failed to clear callback dispatch while discarding backtest work: {e}");
        }
    }

    /// Manually ends the backtest.
    ///
    /// # Errors
    ///
    /// Returns an error if a trader component fails to stop, callback dispatch or ownership
    /// cleanup fails, an account rejects a fill's balance update, collecting component state
    /// fails, the cache backing reports a DeFi currency integrity error, a simulation module
    /// cannot produce its diagnostics, or a value used in liquidation or portfolio analysis
    /// exceeds the supported float precision. Callback errors and balance rejections trigger
    /// abort cleanup. Unsupported liquidation precision and a catalog read timeout also
    /// require a reset.
    pub fn end(&mut self) -> anyhow::Result<()> {
        self.with_queued_callbacks(|engine, _| engine.finish_run())
    }

    fn finish_run(&mut self) -> anyhow::Result<()> {
        if let Some(error) = &self.terminal_error {
            anyhow::bail!("{error}");
        }

        self.end_impl().map_err(|e| {
            if is_catalog_read_timeout(&e) {
                self.abort_catalog_read(&e);
                e
            } else if e.is::<CallbackDispatchError>()
                || self.funding_error.is_some()
                || self.terminal_error.is_some()
                || self.kernel.portfolio.borrow().balance_error().is_some()
                || self
                    .venues
                    .values()
                    .any(|exchange| exchange.borrow().has_callback_error())
            {
                self.abort_run();
                e
            } else {
                self.settle_error_callbacks(e)
            }
        })
    }

    fn settle_error_callbacks(&mut self, error: anyhow::Error) -> anyhow::Error {
        if let Err(dispatch_error) = Self::drain_callbacks() {
            self.abort_run();
            let message = format!("Callback dispatch failed: {dispatch_error}; {error:#}");
            return error.context(message);
        }

        error
    }

    fn settle_replay_error(
        &mut self,
        error: anyhow::Error,
        stop_errors: &MarketExitStopErrors,
    ) -> anyhow::Error {
        let error = self.settle_error_callbacks(error);
        if self.run_finished.is_some() || !stop_errors.has_errors() {
            return error;
        }

        self.force_stop = true;

        if let Err(finalization_error) = self.finish_run() {
            let message =
                format!("{error:#}\nBacktest finalization failed: {finalization_error:#}");
            return error.context(message);
        }

        error
    }

    fn end_impl(&mut self) -> anyhow::Result<()> {
        if let Some(error) = actor::callback_failure() {
            return Err(error.into());
        }

        if let Some(error) = &self.funding_error {
            anyhow::bail!("{error}");
        }
        self.check_balance_error()?;

        self.flush_end_timers()?;

        // Settle commands already due at the final data timestamp while strategies
        // are still running, so callbacks and on_stop observe the final state.
        let mut ts_now = self.kernel.clock.borrow().timestamp_ns();
        self.settle_venues(ts_now, SettlementScope::All)?;

        // A shutdown request can interrupt finalize_timestamp before it settles funding
        if self.kernel.is_shutdown_requested() && self.settle_funding_rates(self.last_ns)? {
            self.settle_venues(ts_now, SettlementScope::All)?;
        }

        let shutdown = self.kernel.begin_trader_shutdown();
        let exit_result = self.settle_strategy_exits(&mut ts_now);
        let stop_result = self
            .kernel
            .finish_trader_shutdown(shutdown, exit_result.is_ok());

        if let Err(e) = stop_result {
            MarketExitStopErrors::record(format_args!("{e}"));
        }

        exit_result?;

        // Settle residual on_stop commands before stopping engines. Venue modules are
        // not re-run; process_modules is once per timestamp.

        // Drain first so latency-deferred commands reach venue inflight queues
        self.drain_command_queues()?;

        // Advance the clock to the latest inflight arrival; otherwise commands deferred
        // by a LatencyModel sit past ts_now and never settle.
        if let Some(max_inflight_ts) = self.max_inflight_command_ts()
            && max_inflight_ts > ts_now
        {
            ts_now = max_inflight_ts;
            let clocks = self.collect_all_clocks();
            Self::set_all_clocks_time(&clocks, ts_now);
        }

        self.settle_venues(ts_now, SettlementScope::All)?;
        self.settle_expired_option_variations(ts_now)?;

        let save_result = self.kernel.save_trader_state();
        let callback_result = self.drain_command_queues();
        let diagnostics_result = self
            .venues
            .values()
            .try_for_each(|exchange| exchange.borrow().log_diagnostics());
        let callback_result = callback_result.and_then(|()| self.drain_command_queues());

        // Leave output sealing to reset after a catalog timeout
        if callback_result.as_ref().is_err_and(is_catalog_read_timeout) {
            return callback_result;
        }

        self.kernel.portfolio.borrow_mut().finalize_equity_curve();

        // Stop engines
        #[cfg(feature = "streaming")]
        self.cancel_catalog_reads();
        self.kernel.data_engine.borrow_mut().stop();
        self.kernel.risk_engine.borrow_mut().stop();
        self.kernel.exec_engine.borrow_mut().stop();

        let streaming_result = self.kernel.close_streaming_writer();

        self.run_finished = Some(UnixNanos::from(nanos_since_unix_epoch()));
        self.backtest_end = Some(self.kernel.clock.borrow().timestamp_ns());

        // Switch logging back to realtime mode
        logging_clock_set_realtime_mode();

        let analysis_result = self.log_post_run();
        callback_result?;
        actor::clear_callbacks()?;
        save_result?;
        diagnostics_result?;
        streaming_result?;
        analysis_result
    }

    fn flush_end_timers(&mut self) -> anyhow::Result<()> {
        // Flush remaining timer events to the backtest end boundary so that
        // tail alerts/expiries scheduled after the last data point still fire.
        // Must run before stopping engines since DataEngine::stop() cancels
        // bar aggregator timers. When a shutdown was requested, cap the flush
        // at the last processed timestamp so timers scheduled past the stop
        // point do not fire extra callbacks after the graceful stop request.
        if self.end_ns.as_u64() > 0 {
            let flush_ts = if self.force_stop || self.kernel.is_shutdown_requested() {
                self.last_ns
            } else {
                self.end_ns
            };

            if let Err(e) = self.flush_accumulator_events(flush_ts, SettlementScope::Data(None)) {
                if self.funding_error.is_some()
                    || self
                        .venues
                        .values()
                        .any(|exchange| exchange.borrow().has_callback_error())
                {
                    self.abort_run();
                }

                return Err(e);
            }
        }

        Ok(())
    }

    fn settle_strategy_exits(&self, now: &mut UnixNanos) -> anyhow::Result<()> {
        let pending = self.running_strategy_ids();
        if pending.is_empty() {
            return Ok(());
        }

        self.settle_venues(*now, SettlementScope::All)?;
        let deadline = now.saturating_add(DurationNanos::try_from(self.kernel.delay_post_stop())?);
        let clocks = self.collect_all_clocks();
        // Only component timers drive cleanup after replay ends
        let components: Vec<_> = self
            .kernel
            .trader
            .borrow()
            .get_component_clocks_with_ids()
            .collect();
        let mut timers = Vec::new();

        let exits_pending = || {
            pending
                .iter()
                .any(|id| matches!(component_state(&id.inner()), Ok(ComponentState::Running)))
        };

        while exits_pending() {
            if self.force_stop || self.kernel.is_shutdown_requested() {
                for (owner, clock) in &components {
                    self.cancel_replay_timers(*owner, &mut *clock.borrow_mut())?;
                }
            }

            let next = Self::next_timer_time(clocks.components.iter())
                .into_iter()
                .chain(self.next_inflight_command_ts())
                .min();

            let Some(next) = next.filter(|time| *time <= deadline) else {
                *now = deadline;
                Self::set_all_clocks_time(&clocks, deadline);
                logging_clock_set_static_time(deadline.as_u64());
                break;
            };

            *now = next.max(*now);
            for (owner, clock) in &components {
                let handlers = Self::advance_clock_handlers(clock, *now);
                timers.extend(handlers.into_iter().map(|handler| (*owner, handler)));
            }

            timers.sort_by(|a, b| compare_time_handlers(&a.1, &b.1));

            Self::set_all_clocks_time(&clocks, *now);
            logging_clock_set_static_time(now.as_u64());
            self.settle_venues(*now, SettlementScope::All)?;

            self.dispatch_exit_timers(timers.drain(..).take_while(|_| exits_pending()))?;
            self.settle_venues(*now, SettlementScope::All)?;
        }

        Ok(())
    }

    fn dispatch_exit_timers(
        &self,
        timers: impl Iterator<Item = (ComponentId, TimeEventHandler)>,
    ) -> anyhow::Result<()> {
        for (owner, handler) in timers {
            if self.kernel.is_shutdown_requested()
                && self
                    .kernel
                    .trader
                    .borrow()
                    .is_replay_timer(owner, handler.event.name)?
            {
                continue;
            }

            handler.run();
            self.drain_command_queues()?;
        }

        Ok(())
    }

    fn cancel_replay_timers(
        &self,
        owner: ComponentId,
        clock: &mut dyn Clock,
    ) -> anyhow::Result<()> {
        let mut cancel = Vec::new();

        for name in clock.timer_names() {
            if self
                .kernel
                .trader
                .borrow()
                .is_replay_timer(owner, name.into())?
            {
                cancel.push(name.to_owned());
            }
        }

        for name in cancel {
            clock.cancel_timer(&name);
        }

        Ok(())
    }

    fn running_strategy_ids(&self) -> Vec<StrategyId> {
        self.kernel
            .trader
            .borrow()
            .strategy_ids()
            .into_iter()
            .filter(|strategy_id| match component_state(&strategy_id.inner()) {
                Ok(state) => matches!(state, ComponentState::Running),
                Err(e) => {
                    log::warn!("Cannot resolve stop state for strategy {strategy_id}: {e}");
                    false
                }
            })
            .collect()
    }

    /// Resets the backtest engine.
    ///
    /// Restores framework-owned runtime state for a new run. Loaded replay data and
    /// instrument registrations persist. The trader must already be initialized.
    ///
    /// # Errors
    ///
    /// Returns an error if ending the run, stopping a strategy, restoring instruments, resetting
    /// a venue or trader, closing or reopening the streaming writer, or clearing callback
    /// ownership fails.
    ///
    /// Release any outstanding clock or order factory borrow and retry. If framework component
    /// state cannot be cleared, component reset hooks are skipped. A failing hook leaves its
    /// component in `Resetting`. If sealing streaming output fails during reset after a catalog
    /// timeout, create a new engine to replay.
    pub fn reset(&mut self) -> anyhow::Result<()> {
        log::debug!("Resetting");

        if let Some(TerminalRunError::CatalogOutputSeal(error)) = &self.terminal_error {
            anyhow::bail!("{error}");
        }

        drop(
            self.kernel
                .clock
                .try_borrow_mut()
                .map_err(|e| anyhow::anyhow!("Cannot reset kernel clock: {e}"))?,
        );
        self.kernel.trader.borrow().check_backtest_reset()?;

        if self.catalog_read_timed_out()
            && let Err(e) = self.kernel.close_streaming_writer()
        {
            let message = format!("{e}. Create a new backtest engine to replay");
            self.terminal_error = Some(TerminalRunError::CatalogOutputSeal(message.clone()));
            anyhow::bail!(message);
        }

        let mut result = self.stop_for_reset();
        #[cfg(feature = "streaming")]
        self.cancel_catalog_reads();

        // Stop and reset engines
        self.kernel.data_engine.borrow_mut().stop();
        self.kernel.data_engine.borrow_mut().reset();

        self.kernel.exec_engine.borrow_mut().stop();

        // Reset exchanges before the exec engine wipes the cache so
        // exchange.reset() can see the prior run's account.
        for exchange in self.venues.values() {
            let mut exchange = exchange.borrow_mut();
            result = result.and(exchange.reset());
            self.retain_starting_instruments(&mut exchange);
        }
        self.kernel.exec_engine.borrow_mut().reset();
        result = result.and(self.restore_starting_instruments());

        self.kernel.risk_engine.borrow_mut().stop();
        self.kernel.risk_engine.borrow_mut().reset();

        self.kernel.order_emulator.reset();

        self.kernel.clock.borrow_mut().reset();
        self.kernel.reset_run_state();

        let trader_reset = self.kernel.trader.borrow_mut().reset_backtest();
        if let Err(e) = &trader_reset {
            log::error!("Error resetting trader: {e:?}");
        }

        result = result.and(trader_reset);
        self.kernel.portfolio.borrow_mut().reset();

        // Clear run state
        self.run_config_id = None;
        self.run_id = None;
        self.run_started = None;
        self.run_finished = None;
        self.backtest_start = None;
        self.backtest_end = None;
        self.precision_skip_warned.set(false);
        self.funding_error = None;
        self.iteration = 0;
        self.force_stop = false;
        self.last_ns = UnixNanos::default();
        self.last_module_ns = None;
        self.last_liquidation_ns = None;
        self.end_ns = UnixNanos::default();
        self.has_book_processed.clear();

        self.accumulator.clear();

        // Reset all iterator cursors to beginning (data persists)
        self.data_iterator.reset_all_cursors();

        result = result.and(self.kernel.reopen_streaming_writer());
        clear_command_queues();
        result = result.and(actor::clear_callbacks().map_err(Into::into));

        log::info!("Reset");

        if result.is_ok() {
            self.terminal_error = None;
            self.panicked = false;
        }

        result
    }

    fn stop_for_reset(&mut self) -> anyhow::Result<()> {
        if self.panicked {
            let result = self.stop_panicked_trader();

            for clock in self.collect_all_clocks().iter() {
                clock.borrow_mut().cancel_timers();
            }

            return result;
        }

        let mut result = Ok(());
        if self.kernel.trader.borrow().is_running() {
            result = self.end();
            if result.is_err() {
                self.abort_trader();
            }
        }

        let shutdown = self.kernel.begin_trader_shutdown();
        result.and(self.kernel.finish_trader_shutdown(shutdown, false))
    }

    fn retain_starting_instruments(&self, exchange: &mut SimulatedExchange) {
        if let Some(instruments) = &self.initial_instruments {
            exchange.retain_instruments(|id| {
                instruments
                    .get(id)
                    .is_some_and(|instrument| instrument.venue_registered)
            });
        }
    }

    fn restore_starting_instruments(&mut self) -> anyhow::Result<()> {
        let Some(instruments) = &self.initial_instruments else {
            return Ok(());
        };

        let mut cache = self.kernel.cache.borrow_mut();
        let replay_only: Vec<_> = cache
            .instrument_ids(None)
            .into_iter()
            .filter(|id| !instruments.contains_key(*id))
            .copied()
            .collect();

        for id in replay_only {
            cache.purge_instrument(id);
        }

        let mut result = Ok(());

        for (id, initial) in instruments {
            let instrument = &initial.definition;

            if cache.instrument(id).is_some_and(|current| {
                Instrument::ts_init(current) == Instrument::ts_init(instrument)
                    && current.ts_event() == instrument.ts_event()
                    && current.same_definition(instrument)
            }) {
                continue;
            }

            result = result.and(cache.add_instrument(instrument.clone()));
        }

        if result.is_ok() {
            self.initial_instruments = None;
        }

        result
    }

    fn stop_panicked_trader(&mut self) -> anyhow::Result<()> {
        actor::fail_callback_runtime();

        // A panic inside a component's own stop leaves it unable to reset
        let can_finish = {
            let trader = self.kernel.trader.borrow();
            trader.state() == ComponentState::Stopping
                && !trader.get_component_clocks_with_ids().any(|(id, _)| {
                    matches!(component_state(&id.inner()), Ok(ComponentState::Stopping))
                })
        };

        if can_finish {
            let shutdown = self.kernel.begin_trader_shutdown();
            return self.kernel.finish_trader_shutdown(shutdown, false);
        }

        let stop_result = self.kernel.stop_trader_after_start_failure();
        // Cancel managed exits and stop components that an interrupted or deferred stop left running
        let residual_result = self.kernel.trader.borrow_mut().stop_components();
        stop_result.and(residual_result)
    }

    /// Sort the engine's internal data stream by timestamp.
    ///
    /// Useful when data has been added with `sort=false` for batch performance,
    /// then sorted once before running.
    pub fn sort_data(&mut self) {
        // Each add call creates its own stream; the iterator merges streams by
        // replay timestamp across streams. Mark the engine as sorted so `run`
        // no longer rejects it.
        self.replay_metadata.unsorted = false;
        log::info!("Data sort requested (iterator merges streams by replay timestamp)");
    }

    /// Clear the engine's internal data stream. Does not clear instruments.
    pub fn clear_data(&mut self) {
        let metadata = &mut self.replay_metadata;
        metadata.has_data.clear();
        metadata.has_book_data.clear();
        self.data_iterator = BacktestDataIterator::new();
        metadata.len = 0;
        metadata.stream_count = 0;
        metadata.ts_first = None;
        metadata.ts_last = None;
        metadata.unsorted = false;
    }

    #[cfg(feature = "streaming")]
    pub(crate) fn checkpoint_replay_data(&self) -> ReplayDataMetadata {
        self.replay_metadata.clone()
    }

    #[cfg(feature = "streaming")]
    pub(crate) fn restore_replay_data(&mut self, checkpoint: ReplayDataMetadata) {
        let added_streams = checkpoint.stream_count..self.replay_metadata.stream_count;
        // A catalog read timeout may have already cleared the streams
        if added_streams.is_empty() {
            return;
        }

        for index in added_streams {
            self.data_iterator
                .remove_data(&Self::data_stream_name(index), true);
        }

        self.replay_metadata = checkpoint;
    }

    #[cfg(feature = "streaming")]
    pub(crate) fn clear_replayed_chunk(&mut self, preloaded: &mut Option<ReplayDataMetadata>) {
        if let Some(checkpoint) = preloaded
            && !self.data_iterator.is_done()
        {
            // Remove the catalog chunk while retaining the caller's stream cursors
            self.restore_replay_data(checkpoint.clone());
        } else {
            self.clear_data();
            *preloaded = None;
        }
    }

    /// Clear all actors from the engine's internal trader.
    ///
    /// # Errors
    ///
    /// Returns an error if any actor fails to dispose.
    pub fn clear_actors(&mut self) -> anyhow::Result<()> {
        self.kernel.trader.borrow_mut().clear_actors()
    }

    /// Clear all trading strategies from the engine's internal trader.
    ///
    /// # Errors
    ///
    /// Returns an error if any strategy fails to dispose.
    pub fn clear_strategies(&mut self) -> anyhow::Result<()> {
        self.kernel.trader.borrow_mut().clear_strategies()
    }

    /// Clear all execution algorithms from the engine's internal trader.
    ///
    /// # Errors
    ///
    /// Returns an error if any execution algorithm fails to dispose.
    pub fn clear_exec_algorithms(&mut self) -> anyhow::Result<()> {
        self.kernel.trader.borrow_mut().clear_exec_algorithms()
    }

    /// Disposes of the backtest engine and releases its resources.
    ///
    /// Logs callback cleanup failures; externally retained callback work can prevent that cleanup.
    pub fn dispose(&mut self) {
        self.replay_observer = None;
        self.clear_data();
        self.accumulator.clear();

        if self.panicked
            && let Err(e) = self.stop_panicked_trader()
        {
            log::error!("Failed to stop remaining backtest components during disposal: {e}");
        }

        self.kernel.dispose();
        clear_command_queues();

        if let Err(e) = actor::clear_callbacks() {
            log::error!("Failed to clear callback dispatch during disposal: {e}");
        }
    }

    /// Return the backtest result from the last run.
    ///
    /// Logs and omits portfolio analysis inputs with unrepresentable balance totals or
    /// unsupported float precision.
    /// Use [`Self::try_get_result`] to receive these errors.
    #[must_use]
    pub fn get_result(&self) -> BacktestResult {
        let stats = self.kernel.portfolio.borrow().statistics();
        self.build_result(stats)
    }

    /// Returns the result from the last run with checked portfolio statistics.
    ///
    /// # Errors
    ///
    /// Returns an error if [`nautilus_portfolio::Portfolio::try_analyzer`] fails.
    pub fn try_get_result(&self) -> anyhow::Result<BacktestResult> {
        let analyzer = self.kernel.portfolio.borrow().try_analyzer()?;
        Ok(self.build_result(analyzer.statistics()))
    }

    fn build_result(&self, stats: PortfolioStatistics) -> BacktestResult {
        let elapsed_time_secs = match (self.backtest_start, self.backtest_end) {
            (Some(start), Some(end)) => end.saturating_duration_since(start).as_secs_f64(),
            _ => 0.0,
        };

        let cache = self.kernel.cache.borrow();
        let orders = cache.orders(None, None, None, None, None);
        let total_events = event_count_as_usize(self.kernel.exec_engine.borrow().event_count());
        let total_orders = orders.len();
        let positions: Vec<Position> = cache
            .positions(None, None, None, None, None)
            .into_iter()
            .map(|p| p.cloned())
            .collect();
        let cached_positions_count = positions.len();
        let snapshot_positions = cache.position_snapshots(None, None).len();
        let total_positions = Self::total_positions_with_snapshots(&cache, cached_positions_count);

        let counts = ResultCounts {
            events: total_events,
            orders: total_orders,
            positions: cached_positions_count,
            position_snapshots: snapshot_positions,
        };

        let summary = self.build_result_summary(&cache, counts);

        let stats_pnls = stats.pnls;
        let stats_returns = stats.returns;
        let stats_general = stats.general;
        let returns_series = stats.returns_series;

        BacktestResult {
            trader_id: self.config.trader_id().to_string(),
            machine_id: self.kernel.machine_id.clone(),
            instance_id: self.instance_id,
            run_config_id: self.run_config_id.clone(),
            run_id: self.run_id,
            run_started: self.run_started,
            run_finished: self.run_finished,
            backtest_start: self.backtest_start,
            backtest_end: self.backtest_end,
            elapsed_time_secs,
            iterations: self.iteration,
            total_events,
            total_orders,
            total_positions,
            summary,
            stats_pnls,
            stats_returns,
            stats_general,
            returns_series,
        }
    }

    /// Returns the versioned deterministic projection of observable state from the last run.
    ///
    /// This projection excludes host, process, random identity, wall-clock, and elapsed-time noise.
    /// It retains deterministic references between domain events and includes the observable cache,
    /// account, portfolio, component, outcome, and diagnostic state available after the run ends.
    ///
    /// # Errors
    ///
    /// Returns an error if liquidation failed, a catalog read timed out, or observable state
    /// cannot be projected into the canonical schema.
    pub fn get_canonical_result(&self) -> anyhow::Result<CanonicalBacktestResult> {
        if let Some(error) = &self.terminal_error {
            anyhow::bail!("{error}");
        }

        let mut result = self.try_get_result()?;
        result.summary.remove(SHUTDOWN_REASON);

        // Keep the execution diagnostic out of the canonical v1 projection
        result.summary.remove(SKIPPED_PRECISION_MISMATCH);
        let cache = self.kernel.cache.borrow();
        let orders = cache
            .orders(None, None, None, None, None)
            .into_iter()
            .map(|order| order.cloned())
            .collect();
        let positions = cache
            .positions(None, None, None, None, None)
            .into_iter()
            .map(|position| position.cloned())
            .collect();
        let position_snapshots = cache.position_snapshots(None, None);
        let accounts = cache.accounts_all_owned();
        drop(cache);

        let portfolio = self.kernel.portfolio.borrow();
        let mut portfolio_snapshots = Vec::new();
        for account in &accounts {
            portfolio_snapshots.extend(portfolio.snapshots(&account.id()));
        }
        drop(portfolio);

        let trader = self.kernel.trader.borrow();
        let trader_state = trader.state().to_string();
        let actor_ids = trader
            .actor_ids()
            .into_iter()
            .map(|id| id.to_string())
            .collect();
        let strategy_ids = trader
            .strategy_ids()
            .into_iter()
            .map(|id| id.to_string())
            .collect();
        let exec_algorithm_ids = trader
            .exec_algorithm_ids()
            .into_iter()
            .map(|id| id.to_string())
            .collect();
        drop(trader);

        let balance_error = self.kernel.portfolio.borrow().balance_error().is_some();
        let outcome = self.canonical_run_outcome(balance_error);
        let diagnostics = [
            self.funding_error
                .as_ref()
                .map(|_| CanonicalDiagnosticCode::FundingSettlementFailed),
            balance_error.then_some(CanonicalDiagnosticCode::AccountBalanceRejected),
        ]
        .into_iter()
        .flatten()
        .map(|code| CanonicalDiagnostic { code })
        .collect();
        let statistics = nautilus_analysis::PortfolioStatistics {
            pnls: result.stats_pnls,
            returns: result.stats_returns,
            general: result.stats_general,
            returns_series: result.returns_series,
        };

        CanonicalBacktestResult::from_state(CanonicalBacktestState {
            trader_id: result.trader_id,
            run_config_id: result.run_config_id,
            backtest_start: result.backtest_start,
            backtest_end: result.backtest_end,
            iterations: result.iterations,
            total_events: result.total_events,
            total_orders: result.total_orders,
            total_positions: result.total_positions,
            outcome,
            diagnostics,
            trader_state,
            actor_ids,
            strategy_ids,
            exec_algorithm_ids,
            summary: result.summary.into_iter().collect(),
            orders,
            positions,
            position_snapshots,
            accounts,
            portfolio_snapshots,
            statistics,
        })
    }

    fn canonical_run_outcome(&self, balance_error: bool) -> CanonicalRunOutcome {
        if self.panicked || self.funding_error.is_some() || balance_error {
            CanonicalRunOutcome::Failed
        } else if self.run_finished.is_none() {
            CanonicalRunOutcome::Incomplete
        } else if self.force_stop || self.kernel.is_shutdown_requested() {
            CanonicalRunOutcome::Stopped
        } else {
            CanonicalRunOutcome::Completed
        }
    }

    fn skipped_precision_mismatch(&self) -> u64 {
        self.venues
            .values()
            .map(|exchange| exchange.borrow().skipped_precision_mismatch())
            .sum()
    }

    fn build_result_summary(
        &self,
        cache: &Cache,
        counts: ResultCounts,
    ) -> AHashMap<String, String> {
        let mut summary = AHashMap::new();
        summary.insert("iterations".to_string(), self.iteration.to_string());
        summary.insert("total_events".to_string(), counts.events.to_string());
        summary.insert("orders.total".to_string(), counts.orders.to_string());
        summary.insert(
            "orders.open".to_string(),
            cache
                .orders_open_count(None, None, None, None, None)
                .to_string(),
        );
        summary.insert(
            "orders.closed".to_string(),
            cache
                .orders_closed_count(None, None, None, None, None)
                .to_string(),
        );
        summary.insert(
            "orders.emulated".to_string(),
            cache
                .orders_emulated_count(None, None, None, None, None)
                .to_string(),
        );
        summary.insert(
            "orders.inflight".to_string(),
            cache
                .orders_inflight_count(None, None, None, None, None)
                .to_string(),
        );
        summary.insert("positions.total".to_string(), counts.positions.to_string());
        summary.insert(
            "positions.open".to_string(),
            cache
                .positions_open_count(None, None, None, None, None)
                .to_string(),
        );
        summary.insert(
            "positions.closed".to_string(),
            cache
                .positions_closed_count(None, None, None, None, None)
                .to_string(),
        );
        summary.insert(
            "positions.snapshots".to_string(),
            counts.position_snapshots.to_string(),
        );
        summary.insert(
            "positions.total_with_snapshots".to_string(),
            (counts.positions + counts.position_snapshots).to_string(),
        );

        let skipped = self.skipped_precision_mismatch();
        if skipped > 0 {
            summary.insert(SKIPPED_PRECISION_MISMATCH.to_string(), skipped.to_string());
        }

        if let Some(reason) = self.kernel.shutdown_reason() {
            summary.insert(SHUTDOWN_REASON.to_string(), reason);
        }

        let mut venues: Vec<Venue> = self.venues.keys().copied().collect();
        venues.sort_by_key(ToString::to_string);
        summary.insert("venues.total".to_string(), venues.len().to_string());

        for venue in venues {
            let Some(account) = cache.account_for_venue(&venue) else {
                continue;
            };

            let venue_key = venue.to_string();
            let account_key = format!("account.{venue_key}");
            summary.insert(format!("{account_key}.id"), account.id().to_string());
            summary.insert(
                format!("{account_key}.type"),
                account.account_type().to_string(),
            );
            summary.insert(
                format!("{account_key}.base_currency"),
                account
                    .base_currency()
                    .map_or_else(|| "None".to_string(), |currency| currency.code.to_string()),
            );
            summary.insert(
                format!("{account_key}.event_count"),
                account.event_count().to_string(),
            );

            let mut balances: Vec<_> = account.balances().into_iter().collect();
            balances.sort_by_key(|(currency, _)| currency.code.to_string());

            for (currency, balance) in balances {
                let balance_key = format!("{account_key}.balance.{}", currency.code);
                summary.insert(format!("{balance_key}.total"), balance.total.to_string());
                summary.insert(format!("{balance_key}.free"), balance.free.to_string());
                summary.insert(format!("{balance_key}.locked"), balance.locked.to_string());
            }
        }

        summary
    }

    fn route_data_to_exchange(
        venues: &IndexMap<Venue, Rc<RefCell<SimulatedExchange>>>,
        has_book_processed: &mut AHashSet<InstrumentId>,
        clock: &Rc<RefCell<dyn Clock>>,
        data: DataRef<'_>,
    ) -> anyhow::Result<()> {
        if matches!(
            data,
            DataRef::Instrument(_) | DataRef::OptionGreeks(_) | DataRef::Custom(_)
        ) || is_index_reference(data)
        {
            return Ok(());
        }

        if is_defi(data) {
            return Ok(());
        }

        let venue = data.instrument_id().venue;
        if let Some(exchange) = venues.get(&venue) {
            let mut exchange_ref = exchange.borrow_mut();
            let mut processed_book_data = false;

            match data {
                DataRef::BookDelta(delta) => {
                    exchange_ref.process_order_book_delta(*delta)?;
                    processed_book_data = true;
                }
                DataRef::BookDeltas(deltas) => {
                    exchange_ref.process_order_book_deltas(deltas)?;
                    processed_book_data = true;
                }
                DataRef::BookDepth(depth) => {
                    exchange_ref.process_order_book_depth(depth)?;
                    processed_book_data = true;
                }
                DataRef::Quote(quote) => exchange_ref.process_quote_tick(quote)?,
                DataRef::Trade(trade) => exchange_ref.process_trade_tick(trade)?,
                DataRef::Bar(bar) => exchange_ref.process_bar(*bar)?,
                DataRef::MarkPrice(mark) => exchange_ref.process_mark_price(mark)?,
                DataRef::IndexPrice(_) => {
                    unreachable!("filtered before exchange routing")
                }
                DataRef::FundingRate(funding) => {
                    let settlement_ns =
                        exchange_ref.process_funding_rate_deferred(*funding, data.ts_init())?;
                    Self::schedule_funding_settlement_if_required(clock, venue, settlement_ns);
                }
                DataRef::OptionGreeks(_) => unreachable!("filtered before exchange routing"),
                DataRef::InstrumentStatus(status) => {
                    exchange_ref.process_instrument_status(*status)?;
                }
                DataRef::InstrumentClose(close) => {
                    exchange_ref.process_instrument_close(*close)?;
                }
                DataRef::Instrument(_) | DataRef::Custom(_) => {
                    unreachable!("filtered before exchange routing")
                }
                #[cfg(feature = "defi")]
                DataRef::Defi(_) => unreachable!("filtered before exchange routing"),
                #[cfg(not(feature = "defi"))]
                #[allow(
                    unreachable_patterns,
                    reason = "DeFi variants can exist without this crate's defi feature"
                )]
                _ => unreachable!("filtered before exchange routing"),
            }

            drop(exchange_ref);

            // A physical option can trade on a different venue from its underlying
            if let DataRef::InstrumentClose(close) = data {
                for (other, exchange) in venues {
                    if *other != venue {
                        exchange.borrow_mut().process_futures_close(*close)?;
                    }
                }
            }

            if processed_book_data {
                has_book_processed.insert(data.instrument_id());
            }
        } else {
            log::warn!("No exchange found for venue {venue}, data not routed");
        }
        Ok(())
    }

    fn check_exchange_errors(&self) -> anyhow::Result<()> {
        for exchange in self.venues.values() {
            exchange.borrow().check_callback_error()?;
        }
        Ok(())
    }

    fn check_balance_error(&self) -> anyhow::Result<()> {
        if let Some(error) = self.kernel.portfolio.borrow().balance_error() {
            anyhow::bail!("{error}");
        }
        Ok(())
    }

    fn advance_time_impl(&mut self, ts_now: UnixNanos) -> anyhow::Result<()> {
        self.accumulate_time_events(ts_now);

        // Process events with ts_event < ts_now
        let ts_before = ts_now.saturating_sub(DurationNanos::new(1));

        let mut shutdown_at: Option<UnixNanos> = None;

        while let Some(ts_event) = self
            .accumulator
            .peek_next_time()
            .filter(|ts_event| *ts_event <= ts_before)
        {
            let settlement_scope =
                self.run_timer_handlers_at(ts_event, SettlementScope::Data(None))?;

            if self.kernel.is_shutdown_requested() {
                self.accumulator.clear();
                shutdown_at = Some(ts_event);
                break;
            }

            self.finalize_timestamp(ts_event, settlement_scope)?;

            if self.kernel.is_shutdown_requested() {
                self.accumulator.clear();
                shutdown_at = Some(ts_event);
                break;
            }

            self.accumulate_time_events(ts_now);
        }

        // On a mid-drain shutdown, anchor state at the firing timer's ts so
        // post-run settlement and backtest_end reflect the graceful stop
        if let Some(ts_event) = shutdown_at {
            self.last_ns = ts_event;
        } else {
            self.last_ns = ts_now;
            Self::set_all_clocks_time(&self.collect_all_clocks(), ts_now);
            logging_clock_set_static_time(ts_now.as_u64());
        }

        Ok(())
    }

    fn flush_accumulator_events(
        &mut self,
        ts_now: UnixNanos,
        scope_at_limit: SettlementScope,
    ) -> anyhow::Result<()> {
        // Bail after shutdown so handler-scheduled alerts do not fire post-stop
        if self.kernel.is_shutdown_requested() {
            self.accumulator.clear();
            return Ok(());
        }

        let last_ns = self.last_ns;

        self.accumulate_time_events(ts_now);
        while let Some(ts_event) = self
            .accumulator
            .peek_next_time()
            .filter(|ts_event| *ts_event <= ts_now)
        {
            let prior_scope = if ts_event == ts_now {
                scope_at_limit
            } else {
                SettlementScope::Data(None)
            };

            let settlement_scope = self.run_timer_handlers_at(ts_event, prior_scope)?;

            if self.kernel.is_shutdown_requested() {
                self.accumulator.clear();
                break;
            }

            self.finalize_timestamp(ts_event, settlement_scope)?;

            if self.kernel.is_shutdown_requested() {
                self.accumulator.clear();
                break;
            }

            self.accumulate_time_events(ts_now);
        }

        if !self.kernel.is_shutdown_requested() {
            self.last_ns = last_ns;
        }

        Ok(())
    }

    fn run_pre_data_bar_timers(&mut self, ts_now: UnixNanos) -> anyhow::Result<bool> {
        if self.kernel.is_shutdown_requested() || self.accumulator.peek_next_time() != Some(ts_now)
        {
            return Ok(false);
        }

        let handlers = {
            let data_engine = self.kernel.data_engine.borrow();
            if data_engine.config().time_bars_interval_type != BarIntervalType::RightOpen {
                return Ok(false);
            }

            let replayed = OnceCell::new();
            self.accumulator.take_at(ts_now, |handler| {
                data_engine.is_time_bar_close_before_data(handler, |bar_type| {
                    replayed
                        .get_or_init(|| self.data_iterator.internal_bar_types_at(ts_now))
                        .contains(&bar_type)
                })
            })
        };

        let ran = !handlers.is_empty();

        for handler in handlers {
            handler.run();

            if self.iteration == 0 {
                self.drain_startup_data_commands()?;
            } else {
                self.drain_command_queues()?;
            }

            if self.kernel.is_shutdown_requested() {
                self.accumulator.clear();
                break;
            }
        }

        Ok(ran)
    }

    fn process_next_timer(&mut self) -> anyhow::Result<bool> {
        self.flush_accumulator_events(self.last_ns, SettlementScope::Data(None))?;

        if self.kernel.is_shutdown_requested() {
            return Ok(true);
        }

        let min_next_time = Self::next_timer_time(self.collect_all_clocks().iter())
            .filter(|time| *time > self.last_ns);

        match min_next_time {
            None => Ok(true),
            Some(t) if t > self.end_ns => Ok(true),
            Some(t) => {
                self.last_ns = t;
                self.flush_accumulator_events(t, SettlementScope::Data(None))?;
                Ok(false)
            }
        }
    }

    fn run_timer_handlers_at(
        &mut self,
        ts_event: UnixNanos,
        mut settlement_scope: SettlementScope,
    ) -> anyhow::Result<SettlementScope> {
        self.last_ns = ts_event;

        while self.accumulator.peek_next_time() == Some(ts_event) {
            let handler = self
                .accumulator
                .pop_next_at_or_before(ts_event)
                .expect("timer exists at timestamp");

            if !is_snapshot_timer(handler.event.name.as_str()) {
                settlement_scope = SettlementScope::All;
            }

            Self::set_all_clocks_time(&self.collect_all_clocks(), ts_event);
            logging_clock_set_static_time(ts_event.as_u64());
            handler.run();
            self.drain_command_queues()?;

            if self.kernel.is_shutdown_requested() {
                return Ok(settlement_scope);
            }

            self.accumulate_time_events(ts_event);
        }

        Ok(settlement_scope)
    }

    fn finalize_timestamp(
        &mut self,
        ts_now: UnixNanos,
        mut settlement_scope: SettlementScope,
    ) -> anyhow::Result<()> {
        loop {
            self.settle_venues(ts_now, settlement_scope)?;

            if self.kernel.is_shutdown_requested() {
                self.accumulator.clear();
                break;
            }

            self.accumulate_time_events(ts_now);
            if self.accumulator.peek_next_time() == Some(ts_now) {
                settlement_scope = self.run_timer_handlers_at(ts_now, settlement_scope)?;
                continue;
            }

            if !self.settle_funding_rates(ts_now)? {
                break;
            }
            settlement_scope = SettlementScope::All;
        }

        self.settle_expired_option_variations(ts_now)?;
        self.run_venue_modules(ts_now, settlement_scope)?;
        self.run_venue_liquidations(ts_now, settlement_scope)?;
        Ok(())
    }

    fn settle_expired_option_variations(&self, ts_now: UnixNanos) -> anyhow::Result<()> {
        if self
            .venues
            .values()
            .any(|exchange| exchange.borrow().option_variation_due(ts_now))
        {
            self.check_balance_error()?;

            for exchange in self.venues.values() {
                exchange
                    .borrow_mut()
                    .settle_expired_option_variations(ts_now)?;
            }
        }

        Ok(())
    }

    fn settle_funding_rates(&mut self, ts_now: UnixNanos) -> anyhow::Result<bool> {
        let mut due = self
            .venues
            .iter()
            .flat_map(|(venue, exchange)| {
                exchange
                    .borrow()
                    .funding_boundaries_due(ts_now)
                    .into_iter()
                    .map(|(boundary, instrument_id)| (boundary, *venue, instrument_id))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        due.sort_unstable();

        if let Some((boundary, venue, instrument_id)) = due
            .iter()
            .copied()
            .find(|(boundary, _, _)| *boundary < ts_now)
        {
            return self.fail_funding(format!(
                "Late funding boundary for {instrument_id} on {venue}: {boundary} < replay timestamp {ts_now}"
            ));
        }

        if due.is_empty() {
            return Ok(false);
        }

        for (boundary, venue, instrument_id) in due {
            if !self.venues[&venue]
                .borrow_mut()
                .settle_funding_boundary(boundary, instrument_id)
            {
                return self.fail_funding(format!(
                    "Funding settlement failed for {instrument_id} on {venue} at {boundary}"
                ));
            }
        }

        let next_boundaries = self
            .venues
            .iter()
            .filter_map(|(venue, exchange)| {
                exchange
                    .borrow()
                    .next_funding_boundary()
                    .map(|boundary| (*venue, boundary))
            })
            .collect::<Vec<_>>();

        for (venue, boundary) in next_boundaries {
            Self::schedule_funding_settlement_if_required(
                &self.kernel.clock,
                venue,
                Some(boundary),
            );
        }

        Ok(true)
    }

    fn fail_funding<T>(&mut self, error: String) -> anyhow::Result<T> {
        if self.funding_error.is_none() {
            self.funding_error = Some(error.clone());
        }
        Err(anyhow::anyhow!(error))
    }

    fn set_instrument_expiration_timers(&self) -> anyhow::Result<()> {
        for exchange in self.venues.values() {
            let expirations = exchange.borrow().instrument_expirations();
            for (instrument_id, expiration_ns) in expirations {
                self.set_instrument_expiration_timer(exchange, instrument_id, expiration_ns)?;
            }
        }

        Ok(())
    }

    fn set_instrument_expiration_timer(
        &self,
        exchange: &Rc<RefCell<SimulatedExchange>>,
        instrument_id: InstrumentId,
        expiration_ns: UnixNanos,
    ) -> anyhow::Result<()> {
        if expiration_ns == UnixNanos::default() {
            return Ok(());
        }

        let timer_name = Self::instrument_expiration_timer_name(instrument_id.venue, expiration_ns);
        let timer_key = ustr::Ustr::from(timer_name.as_str());
        if self.kernel.clock.borrow().timer_exists(&timer_key) {
            return Ok(());
        }

        let exchange: Weak<RefCell<SimulatedExchange>> = Rc::downgrade(exchange);
        let callback: Rc<dyn Fn(TimeEvent)> = Rc::new(move |event: TimeEvent| {
            if let Some(exchange) = exchange.upgrade() {
                exchange
                    .borrow_mut()
                    .process_instrument_expirations(event.ts_event);
            }
        });
        let mut clock = self.kernel.clock.borrow_mut();

        clock.set_time_alert_ns(
            &timer_name,
            expiration_ns,
            Some(TimeEventCallback::from(callback)),
            None,
        )?;

        Ok(())
    }

    fn instrument_expiration_timer_name(venue: Venue, expiration_ns: UnixNanos) -> String {
        format!("INSTRUMENT-EXPIRATION:{venue}:{expiration_ns}")
    }

    fn schedule_funding_settlement_if_required(
        clock: &Rc<RefCell<dyn Clock>>,
        venue: Venue,
        settlement_ns: Option<UnixNanos>,
    ) {
        let Some(settlement_ns) = settlement_ns else {
            return;
        };

        if let Err(e) = Self::set_funding_settlement_timer(clock, venue, settlement_ns) {
            log::error!("Cannot schedule funding settlement for {venue}: {e}");
        }
    }

    fn set_funding_settlement_timer(
        clock: &Rc<RefCell<dyn Clock>>,
        venue: Venue,
        settlement_ns: UnixNanos,
    ) -> anyhow::Result<()> {
        let timer_name = Self::funding_settlement_timer_name(venue);
        let callback: Rc<dyn Fn(TimeEvent)> = Rc::new(|_| {});
        let mut clock = clock.borrow_mut();

        clock.set_time_alert_ns(
            &timer_name,
            settlement_ns,
            Some(TimeEventCallback::from(callback)),
            None,
        )?;

        Ok(())
    }

    fn funding_settlement_timer_name(venue: Venue) -> String {
        format!("FUNDING-SETTLEMENT:{venue}")
    }

    fn collect_all_clocks(&self) -> ClockSnapshot {
        ClockSnapshot {
            clock: self.kernel.clock.clone(),
            components: self.kernel.trader.borrow().get_component_clocks_snapshot(),
        }
    }

    fn max_inflight_command_ts(&self) -> Option<UnixNanos> {
        self.venues
            .values()
            .filter_map(|v| v.borrow().max_inflight_command_ts())
            .max()
    }

    fn next_inflight_command_ts(&self) -> Option<UnixNanos> {
        self.venues
            .values()
            .filter_map(|v| v.borrow().next_inflight_command_ts())
            .min()
    }

    fn settle_venues(
        &self,
        ts_now: UnixNanos,
        settlement_scope: SettlementScope,
    ) -> anyhow::Result<()> {
        // Advance venue clocks so modules and event generators see the
        // correct timestamp even when no commands are pending
        for exchange in self.venues.values() {
            exchange.borrow().set_clock_time(ts_now);
        }

        // Drain commands then iterate matching engines to fill newly added
        // orders. Fills may enqueue further commands (e.g. hedge orders
        // submitted from on_order_filled), so loop until quiescent.
        // Only process and iterate venues that had pending commands each
        // pass, to avoid extra fill-model rolls on untouched venues.
        loop {
            // Drain first so commands buffered in the trading queue (e.g. from
            // on_stop handlers) reach the venues before we check for activity.
            self.drain_command_queues()?;

            let active_venues: Vec<Venue> = self
                .venues
                .iter()
                .filter(|(_, ex)| {
                    ex.borrow()
                        .has_pending_commands_for_scope(ts_now, settlement_scope)
                })
                .map(|(id, _)| *id)
                .collect();

            if active_venues.is_empty() {
                break;
            }

            for venue_id in &active_venues {
                let mut exchange = self.venues[venue_id].borrow_mut();
                exchange.process_for_scope(ts_now, settlement_scope);
            }

            // Deliver each venue pass's callbacks before the commands queued during it
            Self::drain_callbacks()?;
            self.drain_command_queues()?;

            for venue_id in &active_venues {
                self.venues[venue_id]
                    .borrow_mut()
                    .iterate_matching_engines(ts_now);
            }

            Self::drain_callbacks()?;

            // Drain again so fill-triggered commands (e.g. hedge orders
            // from on_order_filled) are visible to has_pending_commands
            self.drain_command_queues()?;
        }
        Ok(())
    }

    fn run_venue_modules(
        &mut self,
        ts_now: UnixNanos,
        settlement_scope: SettlementScope,
    ) -> anyhow::Result<()> {
        if self.last_module_ns == Some(ts_now) {
            return Ok(());
        }
        self.last_module_ns = Some(ts_now);

        if self
            .venues
            .values()
            .all(|exchange| !exchange.borrow().has_modules())
        {
            return Ok(());
        }

        // Pre-settle handler-generated work so modules see final state
        self.drain_command_queues()?;
        self.settle_venues(ts_now, settlement_scope)?;

        for exchange in self.venues.values() {
            exchange.borrow_mut().process_modules(ts_now)?;
        }

        // Post-settle any commands emitted by modules
        self.drain_command_queues()?;
        self.settle_venues(ts_now, settlement_scope)?;
        Ok(())
    }

    fn run_venue_liquidations(
        &mut self,
        ts_now: UnixNanos,
        settlement_scope: SettlementScope,
    ) -> anyhow::Result<()> {
        if self.last_liquidation_ns == Some(ts_now) {
            return Ok(());
        }

        if self
            .venues
            .values()
            .all(|exchange| !exchange.borrow().liquidation_enabled())
        {
            self.last_liquidation_ns = Some(ts_now);
            return Ok(());
        }

        let mut plans = Vec::new();

        for exchange in self.venues.values() {
            match exchange.borrow().plan_liquidations() {
                Ok(Some(plan)) => plans.push((exchange, plan)),
                Ok(None) => (),
                Err(e) => {
                    self.terminal_error = Some(TerminalRunError::Liquidation(e.to_string()));
                    return Err(e);
                }
            }
        }

        self.last_liquidation_ns = Some(ts_now);
        for (exchange, plan) in plans {
            exchange.borrow_mut().execute_liquidations(plan, ts_now);
        }

        self.drain_command_queues()?;
        self.settle_venues(ts_now, settlement_scope)?;
        Ok(())
    }

    // Sends each buffered order event, then delivers its callbacks before the next event
    fn drain_exec_client_events(&self) -> Result<(), CallbackDispatchError> {
        if let Some(e) = actor::callback_failure() {
            return Err(e);
        }

        let endpoint = MessagingSwitchboard::exec_engine_process();

        for client in &self.exec_clients {
            client.try_drain_queued_events(|event| {
                msgbus::send_order_event(endpoint, event);
                Self::drain_callbacks()
            })?;
        }

        Ok(())
    }

    // Callers must release engine, venue, and cache borrows first; commands stay queued
    fn drain_callbacks() -> Result<(), CallbackDispatchError> {
        while actor::drain_callbacks(CALLBACK_DRAIN_BUDGET)? {}
        Ok(())
    }

    fn drain_command_queues(&self) -> anyhow::Result<()> {
        if let Some(error) = actor::callback_failure() {
            return Err(error.into());
        }

        // Drain trading commands, exec client events, data commands, and callbacks
        // until all queues settle. Handles cascading re-entrancy
        // (e.g. strategy submits order from on_order_filled).
        // The command drains stop at a latched callback failure, which the event drain reports
        loop {
            drain_trading_cmd_queue();
            self.drain_data_commands()?;
            self.check_exchange_errors()?;
            self.drain_exec_client_events()?;
            self.check_balance_error()?;

            let callbacks_pending = if actor::can_skip_callback_drain() {
                false
            } else {
                actor::drain_callbacks(CALLBACK_DRAIN_BUDGET)?
            };

            if trading_cmd_queue_is_empty() && data_cmd_queue_is_empty() && !callbacks_pending {
                break;
            }
        }
        Ok(())
    }

    fn drain_startup_data_commands(&self) -> anyhow::Result<()> {
        // Activate subscriptions before the first row and leave startup orders queued
        loop {
            self.drain_data_commands()?;
            let callbacks_pending = actor::drain_callbacks(CALLBACK_DRAIN_BUDGET)?;
            if data_cmd_queue_is_empty() && !callbacks_pending {
                return Ok(());
            }
        }
    }

    #[cfg_attr(
        not(feature = "streaming"),
        expect(
            clippy::unused_self,
            clippy::unnecessary_wraps,
            reason = "Both replay paths call the same command drain"
        )
    )]
    fn drain_data_commands(&self) -> anyhow::Result<()> {
        #[cfg(feature = "streaming")]
        if matches!(self.replay_mode, ReplayMode::Streaming) {
            return drain_data_cmd_queue_with(
                || {
                    self.kernel
                        .data_engine
                        .borrow_mut()
                        .set_backtest_catalog_reads_active(true);
                    Instant::now() + CATALOG_READ_TIMEOUT // dst-ok: wall-clock deadline before dispatch
                },
                |deadline| {
                    let mut engine = self.kernel.data_engine.borrow_mut();

                    let result = engine.settle_backtest_catalog_reads(
                        |worker, query, accept| worker.try_read_batches(query, deadline, accept),
                        || {
                            anyhow::ensure!(Instant::now() < deadline, CatalogReadTimeout); // dst-ok: wall-clock deadline
                            Ok(())
                        },
                    );

                    engine.set_backtest_catalog_reads_active(false);
                    result
                },
            );
        }

        drain_data_cmd_queue();
        Ok(())
    }

    #[cfg(feature = "streaming")]
    fn cancel_catalog_reads(&mut self) {
        self.replay_mode = ReplayMode::OneShot;
        self.kernel
            .data_engine
            .borrow_mut()
            .cancel_backtest_catalog_reads();
    }

    fn init_command_senders() {
        replace_data_cmd_sender(Arc::new(SyncDataCommandSender));
        replace_exec_cmd_sender(Arc::new(SyncTradingCommandSender));
    }

    fn accumulate_time_events(&mut self, until: UnixNanos) {
        let clocks = self.collect_all_clocks();

        loop {
            let Some(next_time) = self
                .accumulator
                .peek_next_time()
                .into_iter()
                .chain(Self::next_timer_time(clocks.iter()))
                .min()
            else {
                return;
            };

            if next_time > until {
                return;
            }

            for clock in clocks.iter() {
                Self::advance_clock_on_accumulator(&mut self.accumulator, clock, next_time);
            }

            if self
                .accumulator
                .peek_next_time()
                .is_some_and(|time| time <= next_time)
            {
                return;
            }
        }
    }

    fn next_timer_time<'a>(
        clocks: impl Iterator<Item = &'a Rc<RefCell<dyn Clock>>>,
    ) -> Option<UnixNanos> {
        clocks
            .filter_map(|clock| {
                clock
                    .borrow()
                    .as_any()
                    .downcast_ref::<VirtualClock>()
                    .expect("BacktestEngine requires VirtualClock")
                    .next_event_time_ns()
            })
            .min()
    }

    fn advance_clock_on_accumulator(
        accumulator: &mut TimeEventAccumulator,
        clock: &Rc<RefCell<dyn Clock>>,
        to_time_ns: UnixNanos,
    ) {
        for handler in Self::advance_clock_handlers(clock, to_time_ns) {
            accumulator.push(handler);
        }
    }

    fn advance_clock_handlers(
        clock: &Rc<RefCell<dyn Clock>>,
        to_time_ns: UnixNanos,
    ) -> Vec<TimeEventHandler> {
        let mut clock_ref = clock.borrow_mut();
        let test_clock = clock_ref
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .expect("BacktestEngine requires VirtualClock");
        let previous_time = test_clock.timestamp_ns();
        let rewind = to_time_ns < previous_time;

        // Timers registered with allow_past can be due before the stored clock time
        if rewind {
            test_clock.set_time(to_time_ns);
        }

        let events = test_clock.advance_time(to_time_ns, false);
        let handlers = test_clock.match_handlers(events);
        if rewind {
            test_clock.set_time(previous_time);
        }

        handlers
    }

    fn set_all_clocks_time(clocks: &ClockSnapshot, time_ns: UnixNanos) {
        for clock in clocks.iter() {
            let mut clock_ref = clock.borrow_mut();
            let test_clock = clock_ref
                .as_any_mut()
                .downcast_mut::<VirtualClock>()
                .expect("BacktestEngine requires VirtualClock");
            test_clock.set_time(time_ns);
        }
    }

    #[rustfmt::skip]
    fn log_pre_run(&self) {
        log_info!("=================================================================", color = LogColor::Cyan);
        log_info!(" BACKTEST PRE-RUN", color = LogColor::Cyan);
        log_info!("=================================================================", color = LogColor::Cyan);

        let cache = self.kernel.cache.borrow();
        for exchange in self.venues.values() {
            let ex = exchange.borrow();
            log_info!("=================================================================", color = LogColor::Cyan);
            log::info!(" SimulatedVenue {} ({})", ex.id, ex.account_type);
            log_info!("-----------------------------------------------------------------", color = LogColor::Cyan);

            if let Some(account) = cache.account_for_venue(&ex.id) {
                log::info!("Balances starting:");
                let account_ref: &dyn Account = match &*account {
                    AccountAny::Margin(margin) => margin,
                    AccountAny::Cash(cash) => cash,
                    AccountAny::Betting(betting) => betting,
                    AccountAny::Wallet(wallet) => wallet,
                };

                for balance in account_ref.starting_balances().values() {
                    log::info!("  {balance}");
                }
            }
        }

        log_info!("-----------------------------------------------------------------", color = LogColor::Cyan);
    }

    #[rustfmt::skip]
    fn log_run(&self) {
        let config_id = self.run_config_id.as_deref().unwrap_or("None");
        let id = format_optional_uuid(self.run_id.as_ref());
        let start = format_optional_nanos(self.backtest_start);

        log_info!("=================================================================", color = LogColor::Cyan);
        log_info!(" BACKTEST RUN", color = LogColor::Cyan);
        log_info!("=================================================================", color = LogColor::Cyan);
        log::info!("Run config ID:  {config_id}");
        log::info!("Run ID:         {id}");
        log::info!("Backtest start: {start}");
        log::info!("Data elements:  {}", self.replay_metadata.len);
        log_info!("-----------------------------------------------------------------", color = LogColor::Cyan);
    }

    #[rustfmt::skip]
    fn log_post_run(&self) -> anyhow::Result<()> {
        let cache = self.kernel.cache.borrow();
        let orders = cache.orders(None, None, None, None, None);
        let total_events = event_count_as_usize(self.kernel.exec_engine.borrow().event_count());
        let total_orders = orders.len();
        let positions: Vec<Position> = cache
            .positions(None, None, None, None, None)
            .into_iter()
            .map(|p| p.cloned())
            .collect();
        let total_positions = Self::total_positions_with_snapshots(&cache, positions.len());

        let config_id = self.run_config_id.as_deref().unwrap_or("None");
        let id = format_optional_uuid(self.run_id.as_ref());
        let started = format_optional_nanos(self.run_started);
        let finished = format_optional_nanos(self.run_finished);
        let elapsed = format_optional_duration(self.run_started, self.run_finished);
        let bt_start = format_optional_nanos(self.backtest_start);
        let bt_end = format_optional_nanos(self.backtest_end);
        let bt_range = format_optional_duration(self.backtest_start, self.backtest_end);
        let iterations = self.iteration.separate_with_underscores();
        let events = total_events.separate_with_underscores();
        let num_orders = total_orders.separate_with_underscores();
        let num_positions = total_positions.separate_with_underscores();

        log_info!("=================================================================", color = LogColor::Cyan);
        log_info!(" BACKTEST POST-RUN", color = LogColor::Cyan);
        log_info!("=================================================================", color = LogColor::Cyan);
        log::info!("Run config ID:  {config_id}");
        log::info!("Run ID:         {id}");
        log::info!("Run started:    {started}");
        log::info!("Run finished:   {finished}");
        log::info!("Elapsed time:   {elapsed}");
        log::info!("Backtest start: {bt_start}");
        log::info!("Backtest end:   {bt_end}");
        log::info!("Backtest range: {bt_range}");
        log::info!("Iterations: {iterations}");
        log::info!("Total events: {events}");
        log::info!("Total orders: {num_orders}");
        log::info!("Total positions: {num_positions}");

        let skipped = self.skipped_precision_mismatch();
        if skipped > 0 && !self.precision_skip_warned.replace(true) {
            log::warn!(
                "Skipped {skipped} market data events due to precision mismatches; \
                 see BacktestResult.summary[\"{SKIPPED_PRECISION_MISMATCH}\"]"
            );
        }

        if self.config.run_analysis {
            let analyzer = self.kernel.portfolio.borrow().try_analyzer().map_err(|e| {
                anyhow::anyhow!(
                    "Backtest completed, but portfolio analysis failed. Disable run_analysis to skip post-run analysis. {e:#}"
                )
            })?;
            log_portfolio_performance(&analyzer);
        }

        Ok(())
    }

    fn total_positions_with_snapshots(cache: &Cache, cached_positions_count: usize) -> usize {
        cached_positions_count + cache.position_snapshots(None, None).len()
    }

    /// Registers a data client for the given `client_id` if one does not already exist.
    pub fn add_data_client_if_not_exists(&mut self, client_id: ClientId) {
        if self
            .kernel
            .data_engine
            .borrow()
            .registered_clients()
            .contains(&client_id)
        {
            return;
        }

        let venue = Venue::from(client_id.as_str());
        let backtest_client = BacktestDataClient::new(client_id, venue, self.kernel.cache.clone());
        let data_client_adapter = DataClientAdapter::new(
            backtest_client.client_id,
            None,
            false,
            false,
            Box::new(backtest_client),
        );

        self.kernel
            .data_engine
            .borrow_mut()
            .register_client(data_client_adapter, None);
    }

    /// Registers a market data client for the given `venue` if one does not already exist.
    pub fn add_market_data_client_if_not_exists(&mut self, venue: Venue) {
        let client_id = ClientId::from(venue.as_str());

        if !self
            .kernel
            .data_engine
            .borrow()
            .registered_clients()
            .contains(&client_id)
        {
            let backtest_client =
                BacktestDataClient::new(client_id, venue, self.kernel.cache.clone());
            let data_client_adapter = DataClientAdapter::new(
                client_id,
                Some(venue),
                false,
                false,
                Box::new(backtest_client),
            );
            self.kernel
                .data_engine
                .borrow_mut()
                .register_client(data_client_adapter, Some(venue));
        }
    }
}

#[cfg(feature = "streaming")]
enum ReplayMode {
    OneShot,
    Streaming,
}

#[cfg_attr(feature = "streaming", derive(Clone))]
#[derive(Default)]
pub(crate) struct ReplayDataMetadata {
    has_data: AHashSet<InstrumentId>,
    has_book_data: AHashSet<InstrumentId>,
    len: usize,
    stream_count: usize,
    ts_first: Option<UnixNanos>,
    ts_last: Option<UnixNanos>,
    unsorted: bool,
}

struct InitialInstrument {
    definition: InstrumentAny,
    venue_registered: bool,
}

#[derive(Clone, Copy, Debug)]
struct ResultCounts {
    events: usize,
    orders: usize,
    positions: usize,
    position_snapshots: usize,
}

#[derive(Debug)]
struct ClockSnapshot {
    clock: Rc<RefCell<dyn Clock>>,
    components: Rc<[Rc<RefCell<dyn Clock>>]>,
}

impl ClockSnapshot {
    fn iter(&self) -> impl Iterator<Item = &Rc<RefCell<dyn Clock>>> {
        std::iter::once(&self.clock).chain(self.components.iter())
    }
}

enum TerminalRunError {
    Liquidation(String),
    CatalogRead(String),
    CatalogOutputSeal(String),
}

impl Display for TerminalRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Liquidation(message)
        | Self::CatalogRead(message)
        | Self::CatalogOutputSeal(message)) = self;
        f.write_str(message)
    }
}

fn is_catalog_read_timeout(error: &anyhow::Error) -> bool {
    #[cfg(feature = "streaming")]
    {
        error.is::<CatalogReadTimeout>()
    }

    #[cfg(not(feature = "streaming"))]
    {
        let _ = error;
        false
    }
}

fn format_optional_nanos(nanos: Option<UnixNanos>) -> String {
    nanos.map_or("None".to_string(), unix_nanos_to_iso8601)
}

fn format_optional_uuid(uuid: Option<&UUID4>) -> String {
    uuid.map_or("None".to_string(), ToString::to_string)
}

fn event_count_as_usize(event_count: u64) -> usize {
    usize::try_from(event_count).expect("execution event count fits usize")
}

fn format_optional_duration(start: Option<UnixNanos>, end: Option<UnixNanos>) -> String {
    match (start, end) {
        (Some(s), Some(e)) => {
            let delta = s.to_datetime_utc().duration_until(e.to_datetime_utc());
            let days = delta.as_hours().abs() / 24;
            let hours = delta.as_hours().abs() % 24;
            let minutes = delta.as_mins().abs() % 60;
            let seconds = delta.as_secs().abs() % 60;
            let micros = delta.subsec_nanos().unsigned_abs() / 1_000;
            format!("{days} days {hours:02}:{minutes:02}:{seconds:02}.{micros:06}")
        }
        _ => "None".to_string(),
    }
}

#[rustfmt::skip]
fn log_portfolio_performance(analyzer: &PortfolioAnalyzer) {
    log_info!("=================================================================", color = LogColor::Cyan);
    log_info!(" PORTFOLIO PERFORMANCE", color = LogColor::Cyan);
    log_info!("=================================================================", color = LogColor::Cyan);

    for currency in analyzer.currencies() {
        log::info!(" PnL Statistics ({})", currency.code);
        log_info!("-----------------------------------------------------------------", color = LogColor::Cyan);

        if let Ok(pnl_lines) = analyzer.get_stats_pnls_formatted(Some(currency), None) {
            for line in &pnl_lines {
                log::info!("{line}");
            }
        }

        log_info!("-----------------------------------------------------------------", color = LogColor::Cyan);
    }

    log::info!(" Returns Statistics");
    log_info!("-----------------------------------------------------------------", color = LogColor::Cyan);

    for line in &analyzer.get_stats_returns_formatted() {
        log::info!("{line}");
    }
    log_info!("-----------------------------------------------------------------", color = LogColor::Cyan);

    log::info!(" General Statistics");
    log_info!("-----------------------------------------------------------------", color = LogColor::Cyan);

    for line in &analyzer.get_stats_general_formatted() {
        log::info!("{line}");
    }
    log_info!("-----------------------------------------------------------------", color = LogColor::Cyan);
}

fn is_defi(data: DataRef<'_>) -> bool {
    match data {
        DataRef::Instrument(_)
        | DataRef::BookDelta(_)
        | DataRef::BookDeltas(_)
        | DataRef::BookDepth(_)
        | DataRef::Quote(_)
        | DataRef::Trade(_)
        | DataRef::Bar(_)
        | DataRef::MarkPrice(_)
        | DataRef::IndexPrice(_)
        | DataRef::FundingRate(_)
        | DataRef::OptionGreeks(_)
        | DataRef::InstrumentStatus(_)
        | DataRef::InstrumentClose(_)
        | DataRef::Custom(_) => false,
        #[cfg(feature = "defi")]
        DataRef::Defi(_) => true,
        #[cfg(not(feature = "defi"))]
        #[allow(
            unreachable_patterns,
            reason = "DeFi variants can exist without this crate's defi feature"
        )]
        _ => true,
    }
}

fn is_index_reference(data: DataRef<'_>) -> bool {
    matches!(data, DataRef::IndexPrice(_))
        || matches!(data, DataRef::Bar(bar) if bar.bar_type.spec().price_type == PriceType::Index)
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use indexmap::IndexMap;
    use nautilus_common::{
        actor::{
            Actor, DataActor, DataActorCore,
            data_actor::DataActorConfig,
            registry::{
                ActorEntry, DetachedCallback, register_actor, reserve_actor_detached,
                try_get_actor_unchecked,
            },
        },
        component::{register_component_actor, reset_component},
        enums::Environment,
        messages::{
            data::{DataCommand, UnsubscribeCommand, UnsubscribeQuotes},
            execution::{
                BatchModifyOrders, CancelAllOrders, ModifyOrder, QueryAccount, SubmitOrder,
                TradingCommand,
            },
            system::ShutdownSystem,
        },
        msgbus::{
            self, MessagingSwitchboard, ShareableMessageHandler, TypedHandler, TypedIntoHandler,
            stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
            switchboard::{get_event_order_topic, get_quotes_topic},
        },
        nautilus_actor,
        runner::{DataCommandSender, TradingCommandMessage, TradingCommandSender},
    };
    #[cfg(feature = "streaming")]
    use nautilus_execution::matching_engine::config::OrderPriorityResetPolicy;
    #[cfg(feature = "python")]
    use nautilus_execution::python::fill::pyobject_to_fill_model_handle;
    use nautilus_execution::{
        engine::{SnapshotAnchorer, stubs::StubExecutionClient},
        models::{
            fee::{FeeModelAny, MakerTakerFeeModel},
            fill::{DefaultFillModel, FillModel, FillModelAny},
            latency::{LatencyModelHandle, StaticLatencyModel},
        },
    };
    #[cfg(feature = "streaming")]
    use nautilus_model::data::stubs::quote_ethusdt_binance;
    #[cfg(feature = "defi")]
    use nautilus_model::{
        accounts::{AccountAny, MarginAccount},
        events::AccountState,
        types::{AccountBalance, MarginBalance},
    };
    use nautilus_model::{
        data::{
            Bar, BarSpecification, BarType, Data, IndexPriceUpdate, InstrumentClose,
            InstrumentStatus, QuoteTick,
        },
        enums::{
            AccountType, BarAggregation, BookType, ContingencyType, InstrumentCloseType,
            LiquiditySide, MarketStatus, MarketStatusAction, OmsType, OrderSide, OrderStatus,
            OrderType, PositionSide, TimeInForce, TriggerType,
        },
        events::{OrderEventAny, order::spec::OrderUpdatedSpec},
        identifiers::{
            AccountId, ActorId, ClientId, ClientOrderId, ExecAlgorithmId, OrderListId, PositionId,
            StrategyId, TraderId, Venue, VenueOrderId,
        },
        instruments::{
            BinaryOption, CryptoPerpetual, Instrument, InstrumentAny,
            stubs::{binary_option, crypto_perpetual_ethusdt},
        },
        orders::{
            Order, OrderAny, OrderTestBuilder,
            stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
        },
        types::{Currency, Money, Price, Quantity},
    };
    use nautilus_system::{Controller, KernelEventStore, RegisteredComponents, trader::Trader};
    use nautilus_testkit::{
        cache::TestCacheDatabaseControl,
        components::{StateActor, StateStrategy},
    };
    #[cfg(feature = "python")]
    use nautilus_trading::python::strategy::PyStrategy;
    use nautilus_trading::{
        algorithm::{ExecutionAlgorithmConfig, ExecutionAlgorithmCore},
        nautilus_execution_algorithm, nautilus_strategy,
        strategy::{config::StrategyConfig, core::StrategyCore},
    };
    #[cfg(feature = "python")]
    use pyo3::{ffi::c_str, prelude::*, types::PyDict};
    use rstest::*;
    #[cfg(feature = "python")]
    use rust_decimal::Decimal;
    use ustr::Ustr;

    use super::*;
    use crate::modules::{
        AccountAdjustmentOutcome, ExchangeContext, SimulationModule, SimulationModuleHandle,
        SimulationModuleResult,
    };
    #[cfg(feature = "python")]
    use crate::python::engine::PyBacktestEngine;
    #[cfg(feature = "streaming")]
    use crate::{
        config::{BacktestRunConfig, BacktestVenueConfig},
        node::BacktestNode,
    };

    #[derive(Debug)]
    struct BacktestReplayKernelEventStore {
        fail_restore: bool,
    }

    impl KernelEventStore for BacktestReplayKernelEventStore {
        fn restore_parent_cache(
            &mut self,
            _instance_id: UUID4,
            _cache: &mut Cache,
        ) -> anyhow::Result<()> {
            if self.fail_restore {
                anyhow::bail!("replay restore failed");
            }

            Ok(())
        }

        fn open(
            &mut self,
            _instance_id: UUID4,
            _components: &RegisteredComponents,
            _environment: Environment,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn snapshot_anchorer(&self) -> Option<SnapshotAnchorer> {
            None
        }

        fn seal(&mut self, _ts_init: UnixNanos) {}

        fn run_id(&self) -> Option<&str> {
            Some("replay-child")
        }

        fn parent_run_id(&self) -> Option<&str> {
            Some("seed-run")
        }

        fn is_event_store_replay_configured(&self) -> bool {
            true
        }

        fn is_halted(&self) -> bool {
            false
        }
    }

    #[derive(Debug)]
    struct TestStrategy {
        core: StrategyCore,
    }

    impl TestStrategy {
        fn new(config: StrategyConfig) -> Self {
            Self {
                core: StrategyCore::new(config),
            }
        }
    }

    impl DataActor for TestStrategy {
        fn on_stop(&mut self) -> anyhow::Result<()> {
            let _ = self.order().generate_client_order_id();
            Ok(())
        }
    }

    nautilus_strategy!(TestStrategy);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ClockCreation {
        Start,
        Quote,
        Timer,
    }

    type ClockEvents = Rc<RefCell<Vec<(u8, &'static str, u64)>>>;

    #[derive(Debug)]
    struct DynamicClockActor {
        core: DataActorCore,
        events: ClockEvents,
        trader: Rc<RefCell<Trader>>,
        instrument_id: InstrumentId,
        creation: ClockCreation,
        generation: u8,
    }

    impl DataActor for DynamicClockActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_quotes(self.instrument_id, None, None);
            let now = self.clock().timestamp_ns().as_u64();

            if self.generation == 0 {
                match self.creation {
                    ClockCreation::Start => self.spawn(1)?,
                    ClockCreation::Quote => {}
                    ClockCreation::Timer => {
                        self.clock().set_time_alert_ns(
                            "create-clock-actor",
                            UnixNanos::from(120),
                            None,
                            Some(false),
                        )?;
                    }
                }
            } else {
                self.events
                    .borrow_mut()
                    .push((self.generation, "start", now));
                let timer_name = format!("dynamic-clock-{}", self.generation);

                let deadline = if self.generation == 1 { now + 20 } else { now };
                self.clock().set_time_alert_ns(
                    &timer_name,
                    UnixNanos::from(deadline),
                    None,
                    Some(false),
                )?;
            }

            Ok(())
        }

        fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
            if self.generation == 0 && self.creation == ClockCreation::Quote && quote.ts_init == 110
            {
                self.spawn(1)?;
            }

            if self.generation == 1 && quote.ts_init == 160 {
                self.events.borrow_mut().push((
                    self.generation,
                    "quote",
                    self.clock().timestamp_ns().as_u64(),
                ));
            }

            Ok(())
        }

        fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
            if self.generation == 0 {
                self.spawn(1)?;
            } else {
                self.events.borrow_mut().push((
                    self.generation,
                    "timer",
                    self.clock().timestamp_ns().as_u64(),
                ));

                if self.generation == 1 {
                    self.spawn(2)?;
                }
            }

            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    impl DynamicClockActor {
        fn spawn(&self, generation: u8) -> anyhow::Result<()> {
            let actor_id = ActorId::from(format!("DynamicClock-{generation}"));

            let actor = Self {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(actor_id),
                    ..Default::default()
                }),
                events: self.events.clone(),
                trader: self.trader.clone(),
                instrument_id: self.instrument_id,
                creation: self.creation,
                generation,
            };

            Controller::new(self.trader.clone(), None).create_actor(actor, true)?;
            Ok(())
        }
    }

    nautilus_actor!(DynamicClockActor);

    #[rstest]
    #[case::incomplete(None, None, false, false, false, CanonicalRunOutcome::Incomplete)]
    #[case::incomplete_before_stop(None, None, false, true, true, CanonicalRunOutcome::Incomplete)]
    #[case::funding_failure(
        None,
        Some("funding failed"),
        false,
        false,
        false,
        CanonicalRunOutcome::Failed
    )]
    #[case::balance_failure(None, None, true, false, false, CanonicalRunOutcome::Failed)]
    #[case::completed(
        Some(UnixNanos::from(10)),
        None,
        false,
        false,
        false,
        CanonicalRunOutcome::Completed
    )]
    #[case::force_stopped(
        Some(UnixNanos::from(10)),
        None,
        false,
        true,
        false,
        CanonicalRunOutcome::Stopped
    )]
    #[case::shutdown(
        Some(UnixNanos::from(10)),
        None,
        false,
        false,
        true,
        CanonicalRunOutcome::Stopped
    )]
    #[case::failure_before_stop(
        Some(UnixNanos::from(10)),
        Some("funding failed"),
        false,
        true,
        true,
        CanonicalRunOutcome::Failed
    )]
    fn test_canonical_run_outcome_precedence(
        #[case] finished: Option<UnixNanos>,
        #[case] funding_error: Option<&str>,
        #[case] balance_error: bool,
        #[case] force_stop: bool,
        #[case] shutdown: bool,
        #[case] expected: CanonicalRunOutcome,
    ) {
        let mut engine = create_engine();
        engine.run_finished = finished;
        engine.funding_error = funding_error.map(str::to_string);
        engine.force_stop = force_stop;
        engine.kernel.shutdown_flag().set(shutdown);

        assert_eq!(engine.canonical_run_outcome(balance_error), expected);
    }

    #[rstest]
    fn test_shutdown_reason_is_excluded_from_canonical_summary() {
        let engine = create_engine();
        let reason = "Traceback from /machine-specific/strategy.py";

        let command = ShutdownSystem::new(
            engine.trader_id(),
            "TestComponent".into(),
            Some(reason.to_string()),
            UUID4::new(),
            UnixNanos::from(1),
            None,
        );

        let topic = MessagingSwitchboard::shutdown_system_topic();
        msgbus::publish_any(topic, command.as_any());

        let result = engine.get_result();
        let canonical = engine.get_canonical_result().unwrap();
        assert_eq!(result.summary[SHUTDOWN_REASON], reason);
        assert_eq!(canonical.as_value()["summary"].get(SHUTDOWN_REASON), None);
    }

    #[rstest]
    fn test_replay_observer_reads_processed_rows_across_reset(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let mut engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let instrument_id = crypto_perpetual_ethusdt.id();
        let data_engine = Rc::clone(&engine.kernel.data_engine);
        let observed = Rc::new(RefCell::new(Vec::new()));
        let quotes = Rc::clone(&observed);

        engine.set_replay_observer(Some(Box::new(move || {
            let engine = data_engine.borrow();
            let quote = *engine.cache().borrow().quote(&instrument_id).unwrap();
            quotes.borrow_mut().push(quote);
        })));

        let expected = [
            (110_u64, "1000.00", "1001.00"),
            (110, "1002.00", "1003.00"),
            (120, "1004.00", "1005.00"),
        ]
        .map(|(time, bid, ask)| {
            QuoteTick::new(
                instrument_id,
                Price::from(bid),
                Price::from(ask),
                Quantity::from("1.000"),
                Quantity::from("2.000"),
                time.into(),
                time.into(),
            )
        });

        let data = expected.map(Data::Quote).into();
        engine.add_data(data, None, true, true).unwrap();

        engine.run(None, None, None, false).unwrap();
        assert_eq!(observed.borrow().as_slice(), expected);

        engine.reset().unwrap();
        engine.run(None, None, None, false).unwrap();
        assert_eq!(observed.borrow().as_slice(), expected.repeat(2));

        engine.set_replay_observer(None);
        engine.reset().unwrap();
        engine.run(None, None, None, false).unwrap();
        assert_eq!(observed.borrow().as_slice(), expected.repeat(2));
    }

    #[rstest]
    fn test_dispose_releases_replay_observer() {
        let mut engine = create_engine();
        let observations = Rc::new(Cell::new(0));
        let captured = Rc::clone(&observations);
        engine.set_replay_observer(Some(Box::new(move || captured.set(captured.get() + 1))));

        engine.dispose();

        assert_eq!(Rc::strong_count(&observations), 1);
    }

    #[rstest]
    #[case::startup(ClockCreation::Start, false, 100)]
    #[case::quote(ClockCreation::Quote, false, 110)]
    #[case::timer(ClockCreation::Timer, false, 120)]
    #[case::tail(ClockCreation::Timer, true, 120)]
    fn test_dynamic_component_clocks_preserve_replay_order(
        #[case] creation: ClockCreation,
        #[case] tail: bool,
        #[case] creation_ns: u64,
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let mut engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let instrument_id = crypto_perpetual_ethusdt.id();
        let events = Rc::new(RefCell::new(Vec::new()));
        engine
            .add_actor(DynamicClockActor {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(ActorId::from("DynamicClock-0")),
                    ..Default::default()
                }),
                events: events.clone(),
                trader: engine.kernel.trader.clone(),
                instrument_id,
                creation,
                generation: 0,
            })
            .unwrap();

        let quotes = if tail {
            vec![110_u64]
        } else {
            vec![110_u64, 160]
        };

        let data = quotes
            .into_iter()
            .map(|timestamp| {
                let ts = UnixNanos::from(timestamp);
                Data::Quote(QuoteTick::new(
                    instrument_id,
                    Price::from("1000.00"),
                    Price::from("1001.00"),
                    Quantity::from("1.000"),
                    Quantity::from("2.000"),
                    ts,
                    ts,
                ))
            })
            .collect();

        engine.add_data(data, None, true, true).unwrap();

        engine
            .run(
                Some(UnixNanos::from(100)),
                Some(UnixNanos::from(200)),
                None,
                !tail,
            )
            .unwrap();

        let mut expected = vec![
            (1, "start", creation_ns),
            (1, "timer", creation_ns + 20),
            (2, "start", creation_ns + 20),
            (2, "timer", creation_ns + 20),
        ];

        if !tail {
            expected.push((1, "quote", 160));
        }

        assert_eq!(*events.borrow(), expected);
        let clocks = engine.kernel.trader.borrow().get_component_clocks();
        assert_eq!(clocks.len(), 3);

        for clock in clocks {
            let expected_ns = if tail { creation_ns + 20 } else { 160 };
            assert_eq!(clock.borrow().timestamp_ns().as_u64(), expected_ns);
        }

        engine.dispose();
    }

    // How the canceled order's submit and acceptance events come to be deferred
    #[derive(Clone, Copy, Debug)]
    enum DeferredAcceptance {
        // Limit order submitted earlier in the canceling handler
        Initialized,
        // Emulated stop-limit order released by the quote being handled
        Released,
        // OCO sibling of a leg submitted earlier in the canceling handler
        OcoSibling,
        // Take-profit and stop-loss parked by the venue until the bracket entry fills
        BracketChildren,
    }

    // Cancels a resting order while its submit and acceptance events are deferred
    #[derive(Debug)]
    struct DeferredAcceptanceCancelStrategy {
        core: StrategyCore,
        instrument_id: InstrumentId,
        scenario: DeferredAcceptance,
        cancel_all: bool,
        quote_count: usize,
        target: Option<ClientOrderId>,
    }

    impl DeferredAcceptanceCancelStrategy {
        const STRATEGY_ID: &str = "DEFERRED-CANCEL-001";

        fn new(
            instrument_id: InstrumentId,
            scenario: DeferredAcceptance,
            cancel_all: bool,
        ) -> Self {
            Self {
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(StrategyId::from(Self::STRATEGY_ID)),
                    ..Default::default()
                }),
                instrument_id,
                scenario,
                cancel_all,
                quote_count: 0,
                target: None,
            }
        }

        fn oco_leg(
            &self,
            client_order_id: &str,
            sibling_id: &str,
            side: OrderSide,
            price: &str,
        ) -> OrderAny {
            OrderTestBuilder::new(OrderType::Limit)
                .trader_id(self.trader_id().unwrap())
                .strategy_id(StrategyId::from(Self::STRATEGY_ID))
                .instrument_id(self.instrument_id)
                .client_order_id(ClientOrderId::from(client_order_id))
                .side(side)
                .quantity(Quantity::from("1.000"))
                .price(Price::from(price))
                .contingency_type(ContingencyType::Oco)
                .linked_order_ids(vec![ClientOrderId::from(sibling_id)])
                .build()
        }

        fn submit(&mut self) -> anyhow::Result<()> {
            let instrument_id = self.instrument_id;
            let quantity = Quantity::from("1.000");
            let price = Price::from("900.00");

            match self.scenario {
                DeferredAcceptance::Initialized => {
                    let order = self.order().limit(
                        instrument_id,
                        OrderSide::Buy,
                        quantity,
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
                    self.target = Some(order.client_order_id());
                    self.submit_order(order, None, None, None)
                }
                DeferredAcceptance::Released => {
                    let order = self.order().stop_limit(
                        instrument_id,
                        OrderSide::Buy,
                        quantity,
                        price,
                        Price::from("1002.00"),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(TriggerType::Default),
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                    self.target = Some(order.client_order_id());
                    self.submit_order(order, None, None, None)
                }
                DeferredAcceptance::OcoSibling => {
                    let leg = self.oco_leg("O-OCO-A", "O-OCO-B", OrderSide::Buy, "900.00");
                    let sibling = self.oco_leg("O-OCO-B", "O-OCO-A", OrderSide::Sell, "1100.00");
                    self.target = Some(leg.client_order_id());
                    self.submit_order_list(vec![leg, sibling], None, None, None)
                }
                DeferredAcceptance::BracketChildren => {
                    let orders = self
                        .order()
                        .bracket()
                        .instrument_id(instrument_id)
                        .order_side(OrderSide::Buy)
                        .quantity(quantity)
                        .entry_order_type(OrderType::Limit)
                        .entry_price(price)
                        .tp_price(Price::from("1100.00"))
                        .sl_trigger_price(Price::from("800.00"))
                        .call();
                    self.target = Some(orders[0].client_order_id());
                    self.submit_order_list(orders, None, None, None)
                }
            }
        }
    }

    impl DataActor for DeferredAcceptanceCancelStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_quotes(self.instrument_id, None, None);
            Ok(())
        }

        fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
            self.quote_count += 1;

            if self.quote_count == 1 {
                self.submit()?;
            }

            // The second quote triggers and releases the emulated order before this handler
            let cancel_quote = match self.scenario {
                DeferredAcceptance::Released => 2,
                DeferredAcceptance::Initialized
                | DeferredAcceptance::OcoSibling
                | DeferredAcceptance::BracketChildren => 1,
            };

            if self.quote_count != cancel_quote {
                return Ok(());
            }

            if self.cancel_all {
                self.cancel_all_orders(self.instrument_id, None, None, true, None)
            } else {
                self.cancel_order(self.target.unwrap(), None, None)
            }
        }
    }

    nautilus_strategy!(DeferredAcceptanceCancelStrategy);

    #[derive(Default)]
    struct TestSimulationModule {
        fail_diagnostics: Cell<bool>,
        process_count: Rc<Cell<u32>>,
        callback_trace: Rc<RefCell<Vec<String>>>,
    }

    impl SimulationModule for TestSimulationModule {
        fn pre_process(&self, _data: &Data) -> anyhow::Result<()> {
            Ok(())
        }

        fn process(
            &self,
            _ts_now: UnixNanos,
            ctx: &ExchangeContext,
        ) -> anyhow::Result<SimulationModuleResult> {
            self.process_count.set(self.process_count.get() + 1);
            let venue = ctx.venue;
            queue_turn_callback(&self.callback_trace, move || venue.to_string());
            Ok(SimulationModuleResult::NotReady)
        }

        fn acknowledge(&self, _outcomes: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
            Ok(())
        }

        fn log_diagnostics(&self) -> anyhow::Result<()> {
            if self.fail_diagnostics.replace(false) {
                anyhow::bail!("Diagnostics failed");
            }

            queue_turn_callback(&self.callback_trace, || "delivered".to_string());
            self.callback_trace
                .borrow_mut()
                .push("published".to_string());
            Ok(())
        }

        fn reset(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn create_engine() -> BacktestEngine {
        create_engine_with_modules(Vec::new())
    }

    fn create_engine_with_modules(modules: Vec<SimulationModuleHandle>) -> BacktestEngine {
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
        let venue_config = SimulatedVenueConfig::builder()
            .venue(Venue::from("BINANCE"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .modules(modules)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        engine.add_venue(venue_config).unwrap();
        engine
    }

    #[cfg(feature = "streaming")]
    #[rstest]
    fn test_restore_replay_data_removes_added_streams(quote_ethusdt_binance: QuoteTick) {
        let mut engine = create_engine();
        let original = quote_ethusdt_binance;
        let mut added = original;
        added.ts_init += DurationNanos::new(1);
        engine
            .add_data(vec![Data::Quote(original)], None, false, true)
            .unwrap();
        let checkpoint = engine.checkpoint_replay_data();
        engine
            .add_data(vec![Data::Quote(added)], None, false, true)
            .unwrap();

        engine.restore_replay_data(checkpoint);

        assert_eq!(engine.data_iterator.next(), Some(Data::Quote(original)));
        assert_eq!(engine.data_iterator.next(), None);
    }

    fn create_immediate_engine(instrument: &CryptoPerpetual) -> BacktestEngine {
        create_engine_with_message_queue(instrument, false)
    }

    fn create_engine_with_message_queue(
        instrument: &CryptoPerpetual,
        use_message_queue: bool,
    ) -> BacktestEngine {
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
        let venue_config = SimulatedVenueConfig::builder()
            .venue(instrument.id().venue)
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .use_message_queue(use_message_queue)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        engine.add_venue(venue_config).unwrap();
        engine
            .add_instrument(&InstrumentAny::CryptoPerpetual(instrument.clone()))
            .unwrap();
        engine
            .venues
            .get(&instrument.id().venue)
            .unwrap()
            .borrow_mut()
            .initialize_account();
        engine
    }

    fn create_engine_with_strategy(manage_stop: bool) -> (BacktestEngine, StrategyId) {
        let mut engine = create_engine();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let strategy_id = StrategyId::from(if manage_stop {
            "MANAGED-STOP-001"
        } else {
            "IMMEDIATE-STOP-001"
        });
        engine.add_instrument(&instrument).unwrap();
        engine
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                manage_stop,
                ..Default::default()
            }))
            .unwrap();

        if manage_stop {
            let order = OrderTestBuilder::new(OrderType::Market)
                .trader_id(engine.trader_id())
                .strategy_id(strategy_id)
                .instrument_id(instrument.id())
                .side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .build();
            let fill = OrderFilledTestBuilder::new(&order, &instrument).build();
            let OrderEventAny::Filled(fill) = fill else {
                unreachable!();
            };
            let position = Position::new(&instrument, fill);
            engine
                .kernel
                .cache
                .borrow_mut()
                .add_position_without_order(&position, OmsType::Netting)
                .unwrap();
        }

        (engine, strategy_id)
    }

    fn send_execution_command(command: TradingCommand) {
        msgbus::send_trading_command(MessagingSwitchboard::exec_engine_execute(), command);
    }

    const TURN_ACTOR_ID: &str = "TURN-ACTOR";
    const TURN_COMMAND_ENDPOINT: &str = "TurnCommand.execute";
    const TURN_FAILURE_TOPIC: &str = "turn.failure";

    #[derive(Debug)]
    struct TurnActor;

    impl Actor for TurnActor {
        fn id(&self) -> Ustr {
            Ustr::from(TURN_ACTOR_ID)
        }

        fn handle(&mut self, _msg: &dyn Any) {}

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    // Stands in for a queued author callback and records what it observes when delivered
    struct TurnCallback {
        observe: Option<Box<dyn FnOnce() -> String>>,
        trace: Rc<RefCell<Vec<String>>>,
    }

    impl DetachedCallback<TurnActor> for TurnCallback {
        type Invocation = Box<dyn FnOnce() -> String>;

        fn prepare(&mut self, _actor: &mut TurnActor, _current: bool) -> Option<Self::Invocation> {
            self.observe.take()
        }

        fn invoke(&mut self, observe: Self::Invocation, _is_current: impl Fn() -> bool) {
            self.trace.borrow_mut().push(observe());
        }
    }

    fn queue_turn_callback(
        trace: &Rc<RefCell<Vec<String>>>,
        observe: impl FnOnce() -> String + 'static,
    ) {
        reserve_actor_detached::<TurnActor, TurnCallback>(Ustr::from(TURN_ACTOR_ID), 0)
            .expect("callback admission")
            .commit(TurnCallback {
                observe: Some(Box::new(observe)),
                trace: trace.clone(),
            });
    }

    fn register_turn_actor_and_command(trace: &Rc<RefCell<Vec<String>>>) {
        register_actor(TurnActor);
        let trace = trace.clone();
        msgbus::register_trading_command_endpoint(
            TURN_COMMAND_ENDPOINT.into(),
            TypedIntoHandler::from(move |_: TradingCommand| {
                trace.borrow_mut().push("command".to_string());
            }),
        );
    }

    // Queues a trading command the way a synchronous subscriber does during an operation
    fn send_turn_command() {
        let command = TradingCommand::QueryAccount(QueryAccount::new(
            TraderId::from("TRADER-001"),
            None,
            AccountId::from("BINANCE-001"),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ));
        let message = TradingCommandMessage::new(TURN_COMMAND_ENDPOINT.into(), command);
        SyncTradingCommandSender.execute(message);
    }

    // For each order event publication, records it, sends a command, and queues a callback
    fn trace_order_events(
        engine: &BacktestEngine,
        strategy_id: StrategyId,
        trace: &Rc<RefCell<Vec<String>>>,
    ) {
        register_turn_actor_and_command(trace);
        let cache = engine.kernel.cache.clone();
        let trace = trace.clone();
        msgbus::subscribe_order_events(
            get_event_order_topic(strategy_id).into(),
            TypedHandler::from(move |event: &OrderEventAny| {
                let kind = format!("{:?}", event.event_type());
                trace.borrow_mut().push(format!("published {kind}"));
                send_turn_command();
                let cache = cache.clone();
                let client_order_id = event.client_order_id();
                queue_turn_callback(&trace, move || {
                    let status = cache.borrow().order(&client_order_id).unwrap().status();
                    format!("delivered {kind} with order {status}")
                });
            }),
            None,
        );
    }

    // Latches a callback dispatch failure from inside a subscriber or command handler
    fn latch_publication_failure() {
        msgbus::subscribe_any(
            TURN_FAILURE_TOPIC.into(),
            ShareableMessageHandler::from_any(|_: &dyn Any| panic!("simulated subscriber failure")),
            None,
        );
        let result =
            std::panic::catch_unwind(|| msgbus::publish_any(TURN_FAILURE_TOPIC.into(), &0));

        assert!(result.is_err());
        assert_eq!(
            actor::callback_failure(),
            Some(CallbackDispatchError::PublicationUnwound)
        );
    }

    fn limit_order(engine: &BacktestEngine, instrument: &CryptoPerpetual, id: &str) -> OrderAny {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(engine.trader_id())
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from(id))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1001.00"))
            .build();
        engine
            .kernel
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(ClientId::from("BINANCE")), false)
            .unwrap();
        order
    }

    fn submit_order(order: &OrderAny) {
        send_execution_command(TradingCommand::SubmitOrder(SubmitOrder::new(
            order.trader_id(),
            Some(ClientId::from("BINANCE")),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            order.exec_algorithm_id(),
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        )));
    }

    #[rstest]
    fn test_buffered_order_events_deliver_callbacks_before_the_next_event(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let order = limit_order(&engine, &crypto_perpetual_ethusdt, "O-TURN-BUFFERED");
        let trace = Rc::new(RefCell::new(Vec::new()));
        trace_order_events(&engine, order.strategy_id(), &trace);

        submit_order(&order);
        engine.drain_command_queues().unwrap();

        assert_eq!(
            *trace.borrow(),
            [
                "published Submitted",
                "delivered Submitted with order SUBMITTED",
                "published Accepted",
                "delivered Accepted with order ACCEPTED",
                "command",
                "command",
            ]
        );
    }

    #[rstest]
    #[case::one_pass(1)]
    #[case::two_passes(CALLBACK_DRAIN_BUDGET + 1)]
    fn test_replay_row_delivers_callbacks_before_queued_commands(
        crypto_perpetual_ethusdt: CryptoPerpetual,
        #[case] callbacks: usize,
    ) {
        let mut engine = create_engine();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
        engine.add_instrument(&instrument).unwrap();
        let trace = Rc::new(RefCell::new(Vec::new()));
        register_turn_actor_and_command(&trace);
        let observed = trace.clone();
        msgbus::subscribe_quotes(
            get_quotes_topic(instrument.id()).into(),
            TypedHandler::from(move |_: &QuoteTick| {
                observed.borrow_mut().push("published quote".to_string());
                send_turn_command();

                for _ in 0..callbacks {
                    queue_turn_callback(&observed, || "delivered quote".to_string());
                }
            }),
            None,
        );

        let quote = QuoteTick::new(
            instrument.id(),
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        engine
            .add_data(vec![Data::Quote(quote)], None, true, true)
            .unwrap();

        engine.run(None, None, None, false).unwrap();

        let mut expected = vec!["published quote"];
        expected.extend(vec!["delivered quote"; callbacks]);
        expected.push("command");
        assert_eq!(*trace.borrow(), expected);
    }

    // A marketable order is accepted and filled in the command pass.
    // An expiring order is accepted in the command pass and expired in the matching pass.
    #[rstest]
    #[case::marketable(
        false,
        &[
            "published Submitted",
            "delivered Submitted with order SUBMITTED",
            "command",
            "published Accepted",
            "published Filled",
            "delivered Accepted with order FILLED",
            "delivered Filled with order FILLED",
            "command",
            "command",
        ]
    )]
    #[case::expiring(
        true,
        &[
            "published Submitted",
            "delivered Submitted with order SUBMITTED",
            "command",
            "published Accepted",
            "delivered Accepted with order ACCEPTED",
            "command",
            "published Expired",
            "delivered Expired with order EXPIRED",
            "command",
        ]
    )]
    fn test_venue_passes_deliver_callbacks_before_queued_commands(
        crypto_perpetual_ethusdt: CryptoPerpetual,
        #[case] expiring: bool,
        #[case] expected: &[&str],
    ) {
        let engine = create_engine_with_message_queue(&crypto_perpetual_ethusdt, true);

        let quote = QuoteTick::new(
            crypto_perpetual_ethusdt.id,
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        msgbus::send_quote(
            format!(
                "SimulatedExchange.process_new_quote.{}",
                crypto_perpetual_ethusdt.id.venue
            )
            .into(),
            &quote,
        );

        let order = if expiring {
            let order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(engine.trader_id())
                .instrument_id(crypto_perpetual_ethusdt.id)
                .client_order_id(ClientOrderId::from("O-TURN-EXPIRING"))
                .side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .price(Price::from("999.00"))
                .time_in_force(TimeInForce::Gtd)
                .expire_time(UnixNanos::from(1))
                .build();
            engine
                .kernel
                .cache
                .borrow_mut()
                .add_order(order.clone(), None, Some(ClientId::from("BINANCE")), false)
                .unwrap();
            order
        } else {
            limit_order(&engine, &crypto_perpetual_ethusdt, "O-TURN-MARKETABLE")
        };

        let trace = Rc::new(RefCell::new(Vec::new()));
        trace_order_events(&engine, order.strategy_id(), &trace);

        submit_order(&order);
        engine
            .settle_venues(UnixNanos::from(1), SettlementScope::All)
            .unwrap();

        assert_eq!(*trace.borrow(), expected);
    }

    #[rstest]
    fn test_buffered_order_event_failure_stops_the_next_event(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let order = limit_order(&engine, &crypto_perpetual_ethusdt, "O-TURN-FAILURE");
        let published = Rc::new(RefCell::new(Vec::new()));
        let observed = published.clone();
        msgbus::subscribe_order_events(
            get_event_order_topic(order.strategy_id()).into(),
            TypedHandler::from(move |event: &OrderEventAny| {
                observed
                    .borrow_mut()
                    .push(format!("{:?}", event.event_type()));
                latch_publication_failure();
            }),
            None,
        );

        submit_order(&order);
        let error = engine.drain_command_queues().unwrap_err();
        let status = engine
            .kernel
            .cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status();
        actor::clear_callbacks().unwrap();

        assert_eq!(
            error.downcast_ref::<CallbackDispatchError>(),
            Some(&CallbackDispatchError::PublicationUnwound)
        );
        assert_eq!(*published.borrow(), ["Submitted"]);
        assert_eq!(status, OrderStatus::Submitted);
    }

    #[rstest]
    fn test_command_failure_stops_later_commands_and_buffered_events(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let order = limit_order(&engine, &crypto_perpetual_ethusdt, "O-TURN-COMMAND");
        let data_command_count = engine.kernel.data_engine.borrow().command_count();
        let dispatched = Rc::new(Cell::new(0));
        let count = dispatched.clone();
        msgbus::register_trading_command_endpoint(
            TURN_COMMAND_ENDPOINT.into(),
            TypedIntoHandler::from(move |_: TradingCommand| {
                count.set(count.get() + 1);
                latch_publication_failure();
            }),
        );

        submit_order(&order);
        send_turn_command();
        send_turn_command();
        SyncDataCommandSender.execute(DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(
            UnsubscribeQuotes::new(
                crypto_perpetual_ethusdt.id,
                Some(ClientId::from("BINANCE")),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ),
        )));
        let error = engine.drain_command_queues().unwrap_err();
        let status = engine
            .kernel
            .cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status();
        let trading_queue_empty = trading_cmd_queue_is_empty();
        let data_queue_empty = data_cmd_queue_is_empty();
        clear_command_queues();
        actor::clear_callbacks().unwrap();

        assert_eq!(
            error.downcast_ref::<CallbackDispatchError>(),
            Some(&CallbackDispatchError::PublicationUnwound)
        );
        assert_eq!(dispatched.get(), 1);
        assert!(!trading_queue_empty);
        assert!(!data_queue_empty);
        assert_eq!(
            engine.kernel.data_engine.borrow().command_count(),
            data_command_count
        );
        assert_eq!(status, OrderStatus::Initialized);
    }

    #[rstest]
    fn test_abort_discards_buffered_order_events(crypto_perpetual_ethusdt: CryptoPerpetual) {
        let mut engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let order = limit_order(&engine, &crypto_perpetual_ethusdt, "O-TURN-ABORT");
        msgbus::register_trading_command_endpoint(
            TURN_COMMAND_ENDPOINT.into(),
            TypedIntoHandler::from(|_: TradingCommand| latch_publication_failure()),
        );

        submit_order(&order);
        send_turn_command();
        let error = engine.drain_command_queues().unwrap_err();
        engine.abort_run();
        let end_result = engine.end();
        let status = engine
            .kernel
            .cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status();

        assert_eq!(
            error.downcast_ref::<CallbackDispatchError>(),
            Some(&CallbackDispatchError::PublicationUnwound)
        );
        assert!(end_result.is_ok(), "{end_result:?}");
        assert_eq!(status, OrderStatus::Initialized);
    }

    #[rstest]
    fn test_end_drains_diagnostics_callbacks() {
        let trace = Rc::new(RefCell::new(Vec::new()));
        register_actor(TurnActor);

        let module = TestSimulationModule {
            callback_trace: trace.clone(),
            ..Default::default()
        };

        let mut engine = create_engine_with_modules(vec![SimulationModuleHandle::new(module)]);
        engine
            .run(Some(0.into()), Some(1.into()), None, true)
            .unwrap();
        trace.borrow_mut().clear();
        engine.end().unwrap();

        assert_eq!(*trace.borrow(), ["published", "delivered"]);
    }

    #[rstest]
    #[case(false, false, 0, &[])]
    #[case(false, true, 1, &["SIM"])]
    #[case(true, true, 1, &["BINANCE", "SIM"])]
    fn test_run_venue_modules_settles_only_when_enabled(
        #[case] first_enabled: bool,
        #[case] second_enabled: bool,
        #[case] expected_ns: u64,
        #[case] expected_callbacks: &[&str],
    ) {
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
        let process_count = Rc::new(Cell::new(0));
        let callback_trace = Rc::new(RefCell::new(Vec::new()));
        register_actor(TurnActor);

        for (venue, enabled) in [
            (Venue::from("BINANCE"), first_enabled),
            (Venue::from("SIM"), second_enabled),
        ] {
            let modules = enabled
                .then(|| {
                    SimulationModuleHandle::new(TestSimulationModule {
                        process_count: Rc::clone(&process_count),
                        callback_trace: Rc::clone(&callback_trace),
                        ..Default::default()
                    })
                })
                .into_iter()
                .collect();
            let venue_config = SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .modules(modules)
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap();
            engine.add_venue(venue_config).unwrap();
        }

        engine
            .run_venue_modules(UnixNanos::from(1), SettlementScope::All)
            .unwrap();

        assert_eq!(
            engine.kernel.clock.borrow().timestamp_ns(),
            UnixNanos::from(expected_ns)
        );
        assert_eq!(
            process_count.get(),
            u32::from(first_enabled) + u32::from(second_enabled)
        );
        assert_eq!(*callback_trace.borrow(), expected_callbacks);
    }

    #[rstest]
    #[case(false, false, 0)]
    #[case(false, true, 1)]
    #[case(true, true, 1)]
    fn test_run_venue_liquidations_settles_only_when_enabled(
        #[case] first_enabled: bool,
        #[case] second_enabled: bool,
        #[case] expected_ns: u64,
    ) {
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();

        for (venue, enabled) in [
            (Venue::from("BINANCE"), first_enabled),
            (Venue::from("SIM"), second_enabled),
        ] {
            let venue_config = SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .liquidation_enabled(enabled)
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap();
            engine.add_venue(venue_config).unwrap();
        }

        engine
            .run_venue_liquidations(UnixNanos::from(1), SettlementScope::All)
            .unwrap();

        assert_eq!(
            engine.kernel.clock.borrow().timestamp_ns(),
            UnixNanos::from(expected_ns)
        );
    }

    #[cfg(feature = "defi")]
    #[rstest]
    fn test_unsupported_liquidation_precision_aborts_and_requires_reset(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let config = BacktestEngineConfig {
            bypass_logging: true,
            run_analysis: false,
            ..Default::default()
        };

        #[cfg(feature = "streaming")]
        let directory = tempfile::tempdir().unwrap();

        #[cfg(feature = "streaming")]
        let config = {
            use nautilus_system::config::{RotationConfig, StreamingConfig};

            BacktestEngineConfig {
                instance_id: Some(UUID4::new()),
                streaming: Some(StreamingConfig::new(
                    directory.path().to_string_lossy().into_owned(),
                    None,
                    1_000,
                    false,
                    RotationConfig::NoRotation,
                )),
                ..config
            }
        };

        #[cfg(feature = "streaming")]
        let quote_directory = directory
            .path()
            .join("backtest")
            .join(config.instance_id.unwrap().to_string())
            .join("quotes");

        let mut engine = BacktestEngine::new(config).unwrap();

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
        let id = instrument.id();
        let account_id = AccountId::from(format!("{}-001", id.venue).as_str());
        let mut currency = instrument.settlement_currency();
        currency.precision = 18;
        let balance = Money::from_decimal(1000.into(), currency).unwrap();
        let config = SimulatedVenueConfig::builder()
            .venue(id.venue)
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![balance])
            .liquidation_enabled(true)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        engine.add_venue(config).unwrap();
        engine.add_instrument(&instrument).unwrap();
        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(engine.trader_id())
            .instrument_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .build();
        let fill = OrderFilledTestBuilder::new(&order, &instrument)
            .account_id(account_id)
            .build();
        let position = Position::new(&instrument, fill.into());
        engine
            .kernel
            .cache
            .borrow_mut()
            .add_position(&position, OmsType::Netting)
            .unwrap();

        let quotes = [1, 2].map(|ts: u64| {
            Data::Quote(QuoteTick::new(
                id,
                Price::from("1000.00"),
                Price::from("1001.00"),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                ts.into(),
                ts.into(),
            ))
        });

        engine.add_data(quotes.to_vec(), None, true, true).unwrap();

        let error = engine.run(None, None, None, false).unwrap_err().to_string();
        let finished = engine.run_finished();

        #[cfg(feature = "streaming")]
        let (sealed_file, sealed_quotes) = {
            let files = std::fs::read_dir(&quote_directory)
                .unwrap()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(files.len(), 1);
            let path = files[0].path();
            assert_eq!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("feather")
            );
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        };

        assert_eq!(
            error,
            format!(
                "Cannot check liquidation balance for {account_id} ({currency}): Fixed-point precision 18 exceeds maximum float precision 16"
            ),
        );
        assert!(finished.is_some());
        assert!(engine.force_stop);
        assert_eq!(engine.last_liquidation_ns, None);
        assert_eq!(
            engine.run(None, None, None, false).unwrap_err().to_string(),
            error
        );
        assert_eq!(engine.end().unwrap_err().to_string(), error);
        assert_eq!(engine.run_finished(), finished);

        engine.reset().unwrap();
        assert!(engine.terminal_error.is_none());

        #[cfg(feature = "streaming")]
        {
            engine.run(None, None, None, false).unwrap();
            let files = std::fs::read_dir(&quote_directory)
                .unwrap()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap();

            assert_eq!(files.len(), 2);
            assert!(files.iter().all(|file| {
                file.path().extension().and_then(|ext| ext.to_str()) == Some("feather")
            }));
            assert_eq!(std::fs::read(sealed_file).unwrap(), sealed_quotes);
        }
    }

    #[cfg(feature = "defi")]
    #[rstest]
    fn test_liquidation_plans_all_venues_before_emitting_orders(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
        let ts = UnixNanos::from(1);
        let (handler, events) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
        msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

        for (venue, precision) in [(Venue::from("SIM1"), 16), (Venue::from("SIM2"), 18)] {
            let mut contract = crypto_perpetual_ethusdt.clone();
            contract.id = InstrumentId::new(contract.id.symbol, venue);
            let instrument = InstrumentAny::CryptoPerpetual(contract);
            let id = instrument.id();
            let settlement = instrument.settlement_currency();
            let mut currency = settlement;
            currency.precision = precision;
            let total = Money::from_decimal(1000.into(), settlement).unwrap();
            let balance = AccountBalance::new(total, Money::zero(settlement), total);
            let maintenance = Money::from_decimal(2000.into(), currency).unwrap();
            let margin = MarginBalance::new(Money::zero(currency), maintenance, Some(id));
            let config = SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![total])
                .liquidation_enabled(true)
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap();
            engine.add_venue(config).unwrap();
            engine.add_instrument(&instrument).unwrap();
            let account_id = AccountId::from(format!("{venue}-001").as_str());

            let state = AccountState::new(
                account_id,
                AccountType::Margin,
                vec![balance],
                vec![margin],
                false,
                UUID4::new(),
                ts,
                ts,
                None,
            );

            let account = AccountAny::Margin(MarginAccount::new(state, false));
            let size = Quantity::from("1.000");
            let price = Price::from("1000.00");
            let order = OrderTestBuilder::new(OrderType::Market)
                .trader_id(engine.trader_id())
                .instrument_id(id)
                .client_order_id(ClientOrderId::from(format!("O-{venue}").as_str()))
                .side(OrderSide::Buy)
                .quantity(size)
                .build();
            let fill = OrderFilledTestBuilder::new(&order, &instrument)
                .account_id(account_id)
                .position_id(PositionId::from(format!("P-{venue}").as_str()))
                .last_px(price)
                .build();
            let position = Position::new(&instrument, fill.into());
            let quote = QuoteTick::new(id, price, price, size, size, ts, ts);

            {
                let mut cache = engine.kernel.cache.borrow_mut();
                cache.add_account(account).unwrap();
                cache.add_position(&position, OmsType::Netting).unwrap();
                cache.add_quote(quote).unwrap();
            }

            engine.venues[&venue]
                .borrow_mut()
                .process_quote_tick(&quote)
                .unwrap();
        }

        let result = engine.run_venue_liquidations(ts, SettlementScope::All);
        let error = format!(
            "Cannot check liquidation maintenance margin for {}.SIM2 ({}): Fixed-point precision 18 exceeds maximum float precision 16",
            crypto_perpetual_ethusdt.id.symbol,
            crypto_perpetual_ethusdt.settlement_currency(),
        );

        assert_eq!(result.unwrap_err().to_string(), error);
        assert!(events.get_messages().is_empty());
        assert_eq!(engine.last_liquidation_ns, None);

        engine.abort_run();
        engine.try_get_result().unwrap();
        assert_eq!(
            engine.get_canonical_result().unwrap_err().to_string(),
            error
        );
    }

    #[rstest]
    fn test_immediate_submit_defers_order_events(crypto_perpetual_ethusdt: CryptoPerpetual) {
        let engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(engine.trader_id())
            .instrument_id(crypto_perpetual_ethusdt.id)
            .client_order_id(ClientOrderId::from("O-IMMEDIATE-SUBMIT"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1000.00"))
            .build();
        engine
            .kernel
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(ClientId::from("BINANCE")), false)
            .unwrap();

        send_execution_command(TradingCommand::SubmitOrder(SubmitOrder::new(
            order.trader_id(),
            Some(ClientId::from("BINANCE")),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            order.exec_algorithm_id(),
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        )));

        {
            let cache = engine.kernel.cache.borrow();
            let cached_order = cache.order(&order.client_order_id()).unwrap();
            assert_eq!(cached_order.status(), OrderStatus::Initialized);
            assert_eq!(cached_order.event_count(), 1);
        }

        engine.drain_command_queues().unwrap();

        let cache = engine.kernel.cache.borrow();
        let cached_order = cache.order(&order.client_order_id()).unwrap();
        let events = cached_order.events();
        assert!(matches!(events[1], OrderEventAny::Submitted(_)));
        assert!(matches!(events[2], OrderEventAny::Accepted(_)));
    }

    #[rstest]
    fn test_immediate_modify_submitted_order_defers_updated_event(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(engine.trader_id())
            .instrument_id(crypto_perpetual_ethusdt.id)
            .client_order_id(ClientOrderId::from("O-IMMEDIATE-MODIFY"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1000.00"))
            .build();
        let account_id = AccountId::from("BINANCE-001");
        engine
            .kernel
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(ClientId::from("BINANCE")), false)
            .unwrap();
        engine
            .kernel
            .cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        send_execution_command(TradingCommand::ModifyOrder(ModifyOrder::new(
            order.trader_id(),
            Some(ClientId::from("BINANCE")),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            None,
            Some(Quantity::from("2.000")),
            None,
            None,
            UUID4::new(),
            UnixNanos::from(1),
            None,
            None,
        )));

        {
            let cache = engine.kernel.cache.borrow();
            let cached_order = cache.order(&order.client_order_id()).unwrap();
            assert_eq!(cached_order.quantity(), Quantity::from("1.000"));
            assert!(matches!(
                cached_order.events().last(),
                Some(OrderEventAny::Submitted(_))
            ));
        }

        engine.drain_command_queues().unwrap();

        let cache = engine.kernel.cache.borrow();
        let order = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(order.quantity(), Quantity::from("2.000"));
        assert!(matches!(
            order.events().last(),
            Some(OrderEventAny::Updated(_))
        ));
    }

    #[rstest]
    fn test_immediate_modifies_preserve_pending_quantity_and_matching_price(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(engine.trader_id())
            .instrument_id(crypto_perpetual_ethusdt.id)
            .client_order_id(ClientOrderId::from("O-IMMEDIATE-MODIFY-FILL"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1000.00"))
            .build();
        engine
            .kernel
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(ClientId::from("BINANCE")), false)
            .unwrap();
        send_execution_command(TradingCommand::SubmitOrder(SubmitOrder::new(
            order.trader_id(),
            Some(ClientId::from("BINANCE")),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            order.exec_algorithm_id(),
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        )));
        engine.drain_command_queues().unwrap();

        for (quantity, price) in [
            (Some(Quantity::from("2.000")), None),
            (None, Some(Price::from("1005.00"))),
        ] {
            send_execution_command(TradingCommand::ModifyOrder(ModifyOrder::new(
                order.trader_id(),
                Some(ClientId::from("BINANCE")),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                None,
                quantity,
                price,
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
            )));
        }
        {
            let cache = engine.kernel.cache.borrow();
            let cached = cache.order(&order.client_order_id()).unwrap();
            assert_eq!(cached.quantity(), Quantity::from("1.000"));
            assert_eq!(cached.price(), Some(Price::from("1000.00")));
            assert_eq!(cached.event_count(), 3);
        }
        engine.drain_command_queues().unwrap();
        {
            let cache = engine.kernel.cache.borrow();
            let cached = cache.order(&order.client_order_id()).unwrap();
            assert_eq!(cached.quantity(), Quantity::from("2.000"));
            assert_eq!(cached.price(), Some(Price::from("1005.00")));
            assert_eq!(cached.event_count(), 5);
        }

        let quote = QuoteTick::new(
            order.instrument_id(),
            Price::from("1003.00"),
            Price::from("1004.00"),
            Quantity::from("3.000"),
            Quantity::from("4.000"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        );
        msgbus::send_quote(
            format!(
                "SimulatedExchange.process_new_quote.{}",
                order.instrument_id().venue
            )
            .into(),
            &quote,
        );
        let cache = engine.kernel.cache.borrow();
        let cached = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(cached.status(), OrderStatus::Filled);
        assert_eq!(cached.quantity(), Quantity::from("2.000"));
        assert_eq!(cached.filled_qty(), Quantity::from("2.000"));
        assert_eq!(cached.leaves_qty(), Quantity::from("0.000"));
        assert_eq!(cached.event_count(), 6);
        let OrderEventAny::Filled(fill) = cached.last_event() else {
            panic!("Expected final fill");
        };
        assert_eq!(fill.last_px, Price::from("1005.00"));
        assert_eq!(fill.last_qty, Quantity::from("2.000"));
        assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    }

    #[rstest]
    #[case::immediate(false)]
    #[case::queued(true)]
    fn test_batch_reduce_only_modifies_share_position_quantity(
        crypto_perpetual_ethusdt: CryptoPerpetual,
        #[case] use_message_queue: bool,
        #[values(false, true)] first_reduce_only: bool,
    ) {
        let instrument = crypto_perpetual_ethusdt;
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
        let venue_config = SimulatedVenueConfig::builder()
            .venue(instrument.id().venue)
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .use_message_queue(use_message_queue)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        engine.add_venue(venue_config).unwrap();
        engine
            .add_instrument(&InstrumentAny::CryptoPerpetual(instrument.clone()))
            .unwrap();
        let exchange = engine.venues.get(&instrument.id().venue).unwrap().clone();
        exchange.borrow_mut().initialize_account();
        msgbus::send_quote(
            format!(
                "SimulatedExchange.process_new_quote.{}",
                instrument.id().venue
            )
            .into(),
            &QuoteTick::new(
                instrument.id(),
                Price::from("1000.00"),
                Price::from("1001.00"),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                UnixNanos::default(),
                UnixNanos::default(),
            ),
        );
        let opening = OrderTestBuilder::new(OrderType::Market)
            .trader_id(engine.trader_id())
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-OPEN-SHORT"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("0.500"))
            .build();
        let closing =
            [("O-CLOSE-FIRST", "0.400"), ("O-CLOSE-SECOND", "0.300")].map(|(id, quantity)| {
                OrderTestBuilder::new(OrderType::Limit)
                    .trader_id(engine.trader_id())
                    .instrument_id(instrument.id())
                    .client_order_id(ClientOrderId::from(id))
                    .side(OrderSide::Buy)
                    .quantity(Quantity::from(quantity))
                    .price(Price::from("999.00"))
                    .reduce_only(id != "O-CLOSE-FIRST" || first_reduce_only)
                    .build()
            });

        for order in [&opening, &closing[0], &closing[1]] {
            engine
                .kernel
                .cache
                .borrow_mut()
                .add_order(order.clone(), None, Some(ClientId::from("BINANCE")), false)
                .unwrap();
            send_execution_command(TradingCommand::SubmitOrder(SubmitOrder::new(
                order.trader_id(),
                Some(ClientId::from("BINANCE")),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                order.init_event().clone(),
                order.exec_algorithm_id(),
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
            )));
            engine.drain_command_queues().unwrap();
            exchange.borrow_mut().process(UnixNanos::default());
            engine.drain_command_queues().unwrap();
        }
        {
            let cache = engine.kernel.cache.borrow();
            let position = cache
                .position_for_order(&opening.client_order_id())
                .unwrap();
            assert!(position.is_short());
            assert_eq!(position.quantity, Quantity::from("0.500"));

            for order in &closing {
                let cached = cache.order(&order.client_order_id()).unwrap();
                assert_eq!(cached.status(), OrderStatus::Accepted);
                assert_eq!(cached.quantity(), order.quantity());
                assert_eq!(cached.filled_qty(), Quantity::from("0.000"));
            }
        }
        let modifies = closing
            .iter()
            .map(|order| {
                ModifyOrder::new(
                    order.trader_id(),
                    Some(ClientId::from("BINANCE")),
                    order.strategy_id(),
                    order.instrument_id(),
                    order.client_order_id(),
                    None,
                    None,
                    Some(Price::from("1002.00")),
                    None,
                    UUID4::new(),
                    UnixNanos::from(1),
                    None,
                    None,
                )
            })
            .collect();
        exchange.borrow_mut().process(UnixNanos::from(1));
        send_execution_command(TradingCommand::ModifyOrders(BatchModifyOrders::new(
            opening.trader_id(),
            Some(ClientId::from("BINANCE")),
            opening.strategy_id(),
            opening.instrument_id(),
            modifies,
            UUID4::new(),
            UnixNanos::from(1),
            None,
            None,
        )));
        engine.drain_command_queues().unwrap();
        exchange.borrow_mut().process(UnixNanos::from(1));
        engine.drain_command_queues().unwrap();

        let cache = engine.kernel.cache.borrow();
        let filled = closing
            .each_ref()
            .map(|order| cache.order(&order.client_order_id()).unwrap().filled_qty());
        let position = cache
            .position_for_order(&opening.client_order_id())
            .unwrap();
        assert_eq!(
            (filled, position.side, position.quantity),
            (
                [Quantity::from("0.400"), Quantity::from("0.100")],
                PositionSide::Flat,
                Quantity::from("0.000"),
            ),
        );
    }

    #[rstest]
    fn test_immediate_market_data_dispatches_fill_synchronously(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(engine.trader_id())
            .instrument_id(crypto_perpetual_ethusdt.id)
            .client_order_id(ClientOrderId::from("O-IMMEDIATE-QUOTE-FILL"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1000.00"))
            .build();
        engine
            .kernel
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(ClientId::from("BINANCE")), false)
            .unwrap();

        send_execution_command(TradingCommand::SubmitOrder(SubmitOrder::new(
            order.trader_id(),
            Some(ClientId::from("BINANCE")),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            order.exec_algorithm_id(),
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        )));
        engine.drain_command_queues().unwrap();

        let quote = QuoteTick::new(
            order.instrument_id(),
            Price::from("999.00"),
            Price::from("1000.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        msgbus::send_quote(
            format!(
                "SimulatedExchange.process_new_quote.{}",
                order.instrument_id().venue
            )
            .into(),
            &quote,
        );

        let cache = engine.kernel.cache.borrow();
        let cached_order = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(cached_order.status(), OrderStatus::Filled);
        assert!(matches!(
            cached_order.events().last(),
            Some(OrderEventAny::Filled(_))
        ));
    }

    #[rstest]
    fn test_index_references_leave_resting_order_and_execution_book_unchanged(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let id = crypto_perpetual_ethusdt.id;
        let exchange = &engine.venues[&id.venue];

        let bar = |aggregation, source, price, ts| {
            let price = Price::from(price);

            Bar::new(
                BarType::new(
                    id,
                    BarSpecification::new(1, aggregation, source),
                    AggregationSource::External,
                ),
                price,
                price,
                price,
                price,
                Quantity::from("10.000"),
                ts,
                ts,
            )
        };

        let last = bar(BarAggregation::Hour, PriceType::Last, "1010.00", 1.into());
        exchange.borrow_mut().process_bar(last).unwrap();

        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(engine.trader_id())
            .instrument_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1000.00"))
            .build();
        let order_id = order.client_order_id();
        engine
            .kernel
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        send_execution_command(TradingCommand::SubmitOrder(create_submit_order_command(
            &order,
        )));
        engine.drain_command_queues().unwrap();

        let book_before = {
            let exchange = exchange.borrow();
            let book = exchange.get_book(id).unwrap();

            (
                book.best_bid_price(),
                book.best_ask_price(),
                book.update_count,
            )
        };

        let index = bar(BarAggregation::Minute, PriceType::Index, "990.00", 2.into());
        exchange.borrow_mut().process_bar(index).unwrap();
        let mut processed = AHashSet::new();

        for row in [
            Data::Bar(index),
            Data::IndexPrice(IndexPriceUpdate::new(
                id,
                Price::from("985.00"),
                3.into(),
                3.into(),
            )),
        ] {
            let data = DataRef::from(&row);
            assert!(matches!(
                BacktestEngine::settlement_scope(data),
                SettlementScope::Data(None)
            ));
            BacktestEngine::route_data_to_exchange(
                &engine.venues,
                &mut processed,
                &engine.kernel.clock,
                data,
            )
            .unwrap();
        }

        {
            let exchange = exchange.borrow();
            let book = exchange.get_book(id).unwrap();
            assert_eq!(
                (
                    book.best_bid_price(),
                    book.best_ask_price(),
                    book.update_count
                ),
                book_before,
            );
        }

        assert_eq!(
            engine
                .kernel
                .cache
                .borrow()
                .order(&order_id)
                .unwrap()
                .status(),
            OrderStatus::Accepted,
        );

        let last = bar(BarAggregation::Hour, PriceType::Last, "995.00", 4.into());
        exchange.borrow_mut().process_bar(last).unwrap();
        assert_eq!(
            engine
                .kernel
                .cache
                .borrow()
                .order(&order_id)
                .unwrap()
                .status(),
            OrderStatus::Filled,
        );
    }

    #[rstest]
    fn test_immediate_cancel_of_order_with_deferred_acceptance(
        #[values(
            DeferredAcceptance::Initialized,
            DeferredAcceptance::Released,
            DeferredAcceptance::OcoSibling,
            DeferredAcceptance::BracketChildren
        )]
        scenario: DeferredAcceptance,
        #[values(true, false)] cancel_all: bool,
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let mut engine = create_immediate_engine(&crypto_perpetual_ethusdt);
        let instrument_id = crypto_perpetual_ethusdt.id;
        engine
            .add_strategy(DeferredAcceptanceCancelStrategy::new(
                instrument_id,
                scenario,
                cancel_all,
            ))
            .unwrap();
        let quote = |bid: &str, ask: &str, ts: u64| {
            Data::Quote(QuoteTick::new(
                instrument_id,
                Price::from(bid),
                Price::from(ask),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                UnixNanos::from(ts),
                UnixNanos::from(ts),
            ))
        };
        engine
            .add_data(
                vec![
                    quote("1000.00", "1001.00", 1),
                    quote("1002.00", "1003.00", 2),
                ],
                None,
                true,
                true,
            )
            .unwrap();

        engine.run(None, None, None, false).unwrap();

        assert!(
            engine.venues[&instrument_id.venue]
                .borrow()
                .get_open_orders(Some(instrument_id))
                .is_empty()
        );
        let cache = engine.kernel.cache.borrow();
        let orders = cache.orders(None, Some(&instrument_id), None, None, None);
        let expected_orders = match scenario {
            DeferredAcceptance::BracketChildren => 3,
            DeferredAcceptance::OcoSibling => 2,
            DeferredAcceptance::Initialized | DeferredAcceptance::Released => 1,
        };
        assert_eq!(orders.len(), expected_orders);

        for order in &orders {
            assert_eq!(order.status(), OrderStatus::Canceled);
            let events = order.events();

            // Parked bracket children are canceled before the venue accepts them
            let matched = if order.parent_order_id().is_some() {
                matches!(
                    events.as_slice(),
                    [
                        OrderEventAny::Initialized(_),
                        OrderEventAny::Submitted(_),
                        OrderEventAny::Canceled(_),
                    ]
                )
            } else {
                matches!(
                    events.as_slice(),
                    [
                        ..,
                        OrderEventAny::Submitted(_),
                        OrderEventAny::Accepted(_),
                        OrderEventAny::Canceled(_),
                    ]
                )
            };
            assert!(matched, "unexpected events {events:?}");
        }
    }

    // Cancels a bracket's parked take-profit, then lets the entry fill on a later quote
    #[derive(Debug)]
    struct CancelParkedChildStrategy {
        core: StrategyCore,
        instrument_id: InstrumentId,
        same_handler: bool,
        quote_count: usize,
        take_profit: Option<ClientOrderId>,
    }

    impl CancelParkedChildStrategy {
        fn new(instrument_id: InstrumentId, same_handler: bool) -> Self {
            Self {
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(StrategyId::from("PARKED-CANCEL-001")),
                    ..Default::default()
                }),
                instrument_id,
                same_handler,
                quote_count: 0,
                take_profit: None,
            }
        }
    }

    impl DataActor for CancelParkedChildStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_quotes(self.instrument_id, None, None);
            Ok(())
        }

        fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
            self.quote_count += 1;

            if self.quote_count == 1 {
                let instrument_id = self.instrument_id;
                let orders = self
                    .order()
                    .bracket()
                    .instrument_id(instrument_id)
                    .order_side(OrderSide::Buy)
                    .quantity(Quantity::from("1.000"))
                    .entry_order_type(OrderType::Limit)
                    .entry_price(Price::from("1000.00"))
                    .tp_price(Price::from("1100.00"))
                    .sl_trigger_price(Price::from("800.00"))
                    .call();
                self.take_profit = orders
                    .iter()
                    .find(|order| {
                        order.order_type() == OrderType::Limit && order.parent_order_id().is_some()
                    })
                    .map(Order::client_order_id);
                self.submit_order_list(orders, None, None, None)?;
            }

            let cancel_quote = if self.same_handler { 1 } else { 2 };

            if self.quote_count == cancel_quote {
                self.cancel_order(self.take_profit.unwrap(), None, None)?;
            }
            Ok(())
        }
    }

    nautilus_strategy!(CancelParkedChildStrategy);

    #[rstest]
    fn test_cancel_parked_oto_child_stays_canceled_after_entry_fills(
        #[values(false, true)] use_message_queue: bool,
        #[values(false, true)] same_handler: bool,
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let mut engine =
            create_engine_with_message_queue(&crypto_perpetual_ethusdt, use_message_queue);
        let instrument_id = crypto_perpetual_ethusdt.id;
        engine
            .add_strategy(CancelParkedChildStrategy::new(instrument_id, same_handler))
            .unwrap();
        let quote = |bid: &str, ask: &str, ts: u64| {
            Data::Quote(QuoteTick::new(
                instrument_id,
                Price::from(bid),
                Price::from(ask),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                UnixNanos::from(ts),
                UnixNanos::from(ts),
            ))
        };
        engine
            .add_data(
                vec![
                    quote("999.00", "1001.00", 1),
                    quote("999.00", "1001.00", 2),
                    quote("999.00", "1000.00", 3),
                ],
                None,
                true,
                true,
            )
            .unwrap();

        engine.run(None, None, None, false).unwrap();

        assert!(
            engine.venues[&instrument_id.venue]
                .borrow()
                .get_open_orders(Some(instrument_id))
                .is_empty()
        );
        let cache = engine.kernel.cache.borrow();
        let orders = cache.orders(None, Some(&instrument_id), None, None, None);
        assert_eq!(orders.len(), 3);

        for order in &orders {
            // Canceling the take-profit also cancels its OUO stop-loss
            let expected = if order.parent_order_id().is_some() {
                OrderStatus::Canceled
            } else {
                OrderStatus::Filled
            };
            assert_eq!(
                order.status(),
                expected,
                "unexpected events {:?}",
                order.events()
            );
        }
    }

    // Submits a bracket whose post-only entry crosses, then starts a market exit
    #[derive(Debug)]
    struct RejectedEntryExitStrategy {
        core: StrategyCore,
        instrument_id: InstrumentId,
        quote_count: usize,
        exits: Rc<Cell<usize>>,
    }

    impl DataActor for RejectedEntryExitStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_quotes(self.instrument_id, None, None);
            Ok(())
        }

        fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
            self.quote_count += 1;

            match self.quote_count {
                1 => {
                    let instrument_id = self.instrument_id;
                    let orders = self
                        .order()
                        .bracket()
                        .instrument_id(instrument_id)
                        .order_side(OrderSide::Buy)
                        .quantity(Quantity::from("1.000"))
                        .entry_order_type(OrderType::Limit)
                        .entry_price(Price::from("1001.00"))
                        .entry_post_only(true)
                        .tp_price(Price::from("1100.00"))
                        .sl_trigger_price(Price::from("800.00"))
                        .call();
                    self.submit_order_list(orders, None, None, None)
                }
                2 => self.market_exit(),
                _ => Ok(()),
            }
        }
    }

    nautilus_strategy!(RejectedEntryExitStrategy, {
        fn post_market_exit(&mut self) {
            self.exits.set(self.exits.get() + 1);
        }
    });

    #[rstest]
    fn test_rejected_oto_parent_rejects_children_and_market_exit_completes(
        #[values(false, true)] use_message_queue: bool,
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let mut engine =
            create_engine_with_message_queue(&crypto_perpetual_ethusdt, use_message_queue);
        let instrument_id = crypto_perpetual_ethusdt.id;
        let exits = Rc::new(Cell::new(0));
        engine
            .add_strategy(RejectedEntryExitStrategy {
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(StrategyId::from("REJECTED-ENTRY-001")),
                    ..Default::default()
                }),
                instrument_id,
                quote_count: 0,
                exits: Rc::clone(&exits),
            })
            .unwrap();
        let quotes = [1, 2, 3]
            .into_iter()
            .map(|secs: u64| {
                let ts = UnixNanos::from(secs * 1_000_000_000);
                Data::Quote(QuoteTick::new(
                    instrument_id,
                    Price::from("1000.00"),
                    Price::from("1001.00"),
                    Quantity::from("1.000"),
                    Quantity::from("1.000"),
                    ts,
                    ts,
                ))
            })
            .collect();
        engine.add_data(quotes, None, true, true).unwrap();

        engine.run(None, None, None, false).unwrap();

        let cache = engine.kernel.cache.borrow();
        let orders = cache.orders(None, Some(&instrument_id), None, None, None);
        assert_eq!(orders.len(), 3);

        for order in &orders {
            assert_eq!(
                order.status(),
                OrderStatus::Rejected,
                "unexpected events {:?}",
                order.events()
            );
        }
        assert_eq!(exits.get(), 1);
    }

    // Submits a bracket whose market entry is larger than the top-of-book size
    #[derive(Debug)]
    struct MultiStepEntryStrategy {
        core: StrategyCore,
        instrument_id: InstrumentId,
        submitted: bool,
    }

    impl DataActor for MultiStepEntryStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_quotes(self.instrument_id, None, None);
            Ok(())
        }

        fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
            if self.submitted {
                return Ok(());
            }
            self.submitted = true;
            let orders = self
                .order()
                .bracket()
                .instrument_id(self.instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from("2.000"))
                .tp_price(Price::from("1100.00"))
                .sl_trigger_price(Price::from("800.00"))
                .call();
            self.submit_order_list(orders, None, None, None)
        }
    }

    nautilus_strategy!(MultiStepEntryStrategy);

    #[rstest]
    fn test_full_trigger_market_entry_filling_in_steps_releases_children(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
        let instrument_id = crypto_perpetual_ethusdt.id;
        let venue_config = SimulatedVenueConfig::builder()
            .venue(instrument_id.venue)
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .oto_full_trigger(true)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        engine.add_venue(venue_config).unwrap();
        engine
            .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
            .unwrap();
        engine
            .add_strategy(MultiStepEntryStrategy {
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(StrategyId::from("MULTI-STEP-001")),
                    ..Default::default()
                }),
                instrument_id,
                submitted: false,
            })
            .unwrap();
        let quotes = [1, 2]
            .into_iter()
            .map(|secs: u64| {
                let ts = UnixNanos::from(secs * 1_000_000_000);
                Data::Quote(QuoteTick::new(
                    instrument_id,
                    Price::from("1000.00"),
                    Price::from("1001.00"),
                    Quantity::from("1.000"),
                    Quantity::from("1.000"),
                    ts,
                    ts,
                ))
            })
            .collect();
        engine.add_data(quotes, None, true, true).unwrap();

        engine.run(None, None, None, false).unwrap();

        let cache = engine.kernel.cache.borrow();
        let orders = cache.orders(None, Some(&instrument_id), None, None, None);
        assert_eq!(orders.len(), 3);

        for order in &orders {
            let fill_count = order
                .events()
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Filled(_)))
                .count();
            let expected = if order.parent_order_id().is_none() {
                assert!(fill_count > 1, "entry filled in {fill_count} step(s)");
                OrderStatus::Filled
            } else {
                OrderStatus::Accepted
            };
            assert_eq!(
                order.status(),
                expected,
                "unexpected events {:?}",
                order.events()
            );
        }
    }

    #[rstest]
    #[case::strategy(&["ROLL"], SettlementScope::Data(None), true)]
    #[case::snapshots(
        &["portfolio_equity_curve.SIM-001", "portfolio_snapshot.SIM-001"],
        SettlementScope::Data(None),
        false
    )]
    #[case::strategy_first(
        &["a_strategy", "portfolio_equity_curve.SIM-001"],
        SettlementScope::Data(None),
        true
    )]
    #[case::strategy_last(
        &["portfolio_equity_curve.SIM-001", "z_strategy"],
        SettlementScope::Data(None),
        true
    )]
    #[case::snapshots_after_bar(&["portfolio_snapshot.SIM-001"], SettlementScope::All, true)]
    fn test_timer_handler_sets_last_ns_to_fire_time(
        #[case] timer_names: &[&str],
        #[case] prior_scope: SettlementScope,
        #[case] settle_all: bool,
    ) {
        let mut engine = create_engine();
        engine.last_ns = UnixNanos::from(30);
        let fired = Rc::new(Cell::new(0));
        let fired_clone = Rc::clone(&fired);
        let callback = TimeEventCallback::RustLocal(Rc::new(move |_| {
            fired_clone.set(fired_clone.get() + 1);
        }));

        for name in timer_names {
            engine
                .kernel
                .clock
                .borrow_mut()
                .set_timer_ns(
                    name,
                    DurationNanos::new(1),
                    Some(UnixNanos::from(20)),
                    None,
                    Some(callback.clone()),
                    Some(true),
                    Some(true),
                )
                .unwrap();
        }

        let clocks = engine.collect_all_clocks();

        for clock in clocks.iter() {
            BacktestEngine::advance_clock_on_accumulator(
                &mut engine.accumulator,
                clock,
                UnixNanos::from(30),
            );
        }

        let settlement_scope = engine
            .run_timer_handlers_at(UnixNanos::from(20), prior_scope)
            .unwrap();

        assert_eq!(fired.get(), timer_names.len());
        assert_eq!(engine.last_ns, UnixNanos::from(20));
        assert_eq!(matches!(settlement_scope, SettlementScope::All), settle_all);
        assert_eq!(
            matches!(settlement_scope, SettlementScope::Data(None)),
            !settle_all,
        );
    }

    #[rstest]
    #[case::complete(false, false, 25)]
    #[case::shutdown(true, false, 20)]
    #[case::shutdown_before_next_timer(true, true, 20)]
    fn test_flush_accumulator_events_sets_last_ns_for_completion(
        #[case] shutdown: bool,
        #[case] process_next: bool,
        #[case] expected_last_ns: u64,
    ) {
        let mut engine = create_engine();
        let last_ns = UnixNanos::from(25);
        let ts_now = UnixNanos::from(30);
        engine.last_ns = last_ns;
        let clocks = engine.collect_all_clocks();
        BacktestEngine::set_all_clocks_time(&clocks, last_ns);
        let fired = Rc::new(Cell::new(false));
        let fired_clone = Rc::clone(&fired);
        let observed_ns = Rc::new(Cell::new(UnixNanos::default()));
        let observed_ns_clone = Rc::clone(&observed_ns);
        let clock = Rc::clone(&engine.kernel.clock);
        let shutdown_requested = engine.kernel.shutdown_flag();
        let callback = TimeEventCallback::RustLocal(Rc::new(move |_| {
            fired_clone.set(true);
            observed_ns_clone.set(clock.borrow().timestamp_ns());
            shutdown_requested.set(shutdown);
        }));
        engine
            .kernel
            .clock
            .borrow_mut()
            .set_timer_ns(
                "ROLL",
                DurationNanos::new(100),
                Some(UnixNanos::from(20)),
                None,
                Some(callback),
                Some(true),
                Some(true),
            )
            .unwrap();

        if process_next {
            engine.end_ns = UnixNanos::from(200);
            assert!(engine.process_next_timer().unwrap());
        } else {
            engine
                .flush_accumulator_events(ts_now, SettlementScope::Data(None))
                .unwrap();
        }

        assert!(fired.get());
        assert_eq!(observed_ns.get(), UnixNanos::from(20));
        assert_eq!(engine.kernel.is_shutdown_requested(), shutdown);
        assert_eq!(engine.last_ns, UnixNanos::from(expected_last_ns));
    }

    // Returns an engine with `instrument` registered and a quote in its book
    fn engine_with_quoted_instrument(instrument: &InstrumentAny) -> BacktestEngine {
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
        let venue = instrument.id().venue;
        let venue_config = SimulatedVenueConfig::builder()
            .venue(venue)
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        engine.add_venue(venue_config).unwrap();
        engine.add_instrument(instrument).unwrap();
        let quote = QuoteTick::new(
            instrument.id(),
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            UnixNanos::default(),
            UnixNanos::default(),
        );
        msgbus::send_quote(
            format!("SimulatedExchange.process_new_quote.{venue}").into(),
            &quote,
        );
        engine
    }

    fn assert_original_registration_kept(engine: &BacktestEngine, instrument: &InstrumentAny) {
        let instrument_id = instrument.id();
        let exchange = engine.venues.get(&instrument_id.venue).unwrap().borrow();
        let matching_engine = exchange.get_matching_engine(&instrument_id).unwrap();
        assert_eq!(matching_engine.raw_id, 1);
        assert_eq!(
            exchange.best_bid_price(instrument_id),
            Some(Price::from("1000.00"))
        );
        assert_eq!(
            exchange.best_ask_price(instrument_id),
            Some(Price::from("1001.00"))
        );
        let cache = engine.kernel.cache.borrow();
        let cached = cache.instrument(&instrument_id).unwrap();
        assert_eq!(Instrument::ts_init(cached), Instrument::ts_init(instrument));
        assert_eq!(cached.max_quantity(), instrument.max_quantity());
    }

    #[rstest]
    fn test_readd_identical_instrument_keeps_matching_engine(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
        let mut engine = engine_with_quoted_instrument(&instrument);
        let mut restamped = crypto_perpetual_ethusdt;
        restamped.ts_event = UnixNanos::from(5);
        restamped.ts_init = UnixNanos::from(5);

        engine
            .add_instrument(&InstrumentAny::CryptoPerpetual(restamped))
            .unwrap();

        assert_original_registration_kept(&engine, &instrument);
    }

    #[rstest]
    fn test_readd_changed_instrument_is_rejected_and_keeps_matching_engine(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
        let mut engine = engine_with_quoted_instrument(&instrument);
        let mut changed = crypto_perpetual_ethusdt;
        changed.max_quantity = Some(Quantity::from("1.000"));

        let result = engine.add_instrument(&InstrumentAny::CryptoPerpetual(changed));

        assert_eq!(
            result.unwrap_err().to_string(),
            "Instrument ETHUSDT-PERP.BINANCE is already registered with a different definition"
        );
        assert_original_registration_kept(&engine, &instrument);
    }

    #[rstest]
    #[case::unchanged("0.01", "0.01", false)]
    #[case::finer("0.10", "0.01", true)]
    #[case::coarser("0.01", "0.10", true)]
    #[case::precision("0.01", "0.001", true)]
    fn test_replay_instrument_updates_perpetual(
        mut crypto_perpetual_ethusdt: CryptoPerpetual,
        #[case] initial_tick: &str,
        #[case] revised_tick: &str,
        #[case] clears_book: bool,
    ) {
        crypto_perpetual_ethusdt.price_increment = Price::from(initial_tick);
        let original = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
        let id = original.id();
        let mut engine = engine_with_quoted_instrument(&original);
        let cache = engine.kernel.cache();
        let exchange = Rc::clone(&engine.venues[&id.venue]);
        let observed = Rc::new(Cell::new(0));
        let received = Rc::clone(&observed);
        let updated_exchange = Rc::clone(&exchange);
        let order_id = ClientOrderId::from("O-REPLAY-UPDATE");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(engine.trader_id())
            .instrument_id(id)
            .client_order_id(order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1000.00") + original.price_increment())
            .build();
        let order_cache = Rc::clone(&cache);
        msgbus::subscribe_instruments(
            nautilus_common::msgbus::switchboard::get_instruments_pattern(id.venue),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                let exchange = updated_exchange.borrow();
                let matching = exchange.get_matching_engine(&id).unwrap();
                let increment = instrument.price_increment();
                assert_eq!(matching.instrument.price_increment(), increment);
                assert_eq!(matching.get_core().price_increment, increment);
                drop(exchange);

                if received.get() == 0 {
                    order_cache
                        .borrow_mut()
                        .add_order(order.clone(), None, None, false)
                        .unwrap();
                    send_execution_command(TradingCommand::SubmitOrder(
                        create_submit_order_command(&order),
                    ));
                }

                received.set(received.get() + 1);
            }),
            None,
        );

        let increment = Price::from(revised_tick);
        crypto_perpetual_ethusdt.price_precision = increment.precision;
        crypto_perpetual_ethusdt.price_increment = increment;

        let quote = QuoteTick::new(
            id,
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            1.into(),
            1.into(),
        );
        let mut data = vec![
            Data::Instrument(Box::new(original.clone())),
            Data::Quote(quote),
        ];
        data.extend([2, 3].map(|timestamp| {
            let mut revised = crypto_perpetual_ethusdt.clone();
            revised.ts_event = UnixNanos::from(timestamp);
            revised.ts_init = UnixNanos::from(timestamp);
            Data::Instrument(Box::new(InstrumentAny::CryptoPerpetual(revised)))
        }));

        engine.add_data(data, None, true, true).unwrap();
        for _ in 0..2 {
            engine.run(None, None, None, false).unwrap();
            assert_eq!(observed.replace(0), 3);
            assert_eq!(
                cache.borrow().instrument(&id).unwrap().price_increment(),
                increment
            );
            assert_eq!(
                cache.borrow().order(&order_id).unwrap().status(),
                if revised_tick == "0.10" {
                    OrderStatus::Canceled
                } else {
                    OrderStatus::Accepted
                }
            );
            {
                let exchange = exchange.borrow();
                let matching = exchange.get_matching_engine(&id).unwrap();
                assert_eq!(matching.raw_id, 1);
                assert_eq!(matching.instrument.price_precision(), increment.precision);
                assert_eq!(exchange.best_bid_price(id).is_none(), clears_book);
            }

            engine.reset().unwrap();
        }

        assert_eq!(
            cache.borrow().instrument(&id).unwrap().price_increment(),
            original.price_increment()
        );
        let exchange = exchange.borrow();
        let matching = exchange.get_matching_engine(&id).unwrap();
        assert_eq!(
            matching.get_core().price_increment,
            original.price_increment()
        );
    }

    #[rstest]
    fn test_replay_expiration_timer_preserves_latency(
        #[values(2, 5)] revision_ns: u64,
        #[values(false, true)] shared: bool,
        #[values(false, true)] settled: bool,
    ) {
        let mut binary_option = replay_binary_option(5, "0.01");
        let original = InstrumentAny::BinaryOption(binary_option.clone());
        let id = original.id();
        let mut engine = engine_with_quoted_instrument(&original);
        let exchange = Rc::clone(&engine.venues[&id.venue]);
        let mut traded = binary_option.clone();
        traded.id = InstrumentId::from("TRADED.POLYMARKET");
        traded.expiration_ns = UnixNanos::from(30);
        let traded_id = traded.id;
        engine
            .add_instrument(&InstrumentAny::BinaryOption(traded))
            .unwrap();
        exchange
            .borrow_mut()
            .set_latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                DurationNanos::default(),
                DurationNanos::new(if settled { 10 } else { 5 }),
                DurationNanos::default(),
                DurationNanos::default(),
            )));

        if shared {
            let mut sibling = binary_option.clone();
            sibling.id = InstrumentId::from("SHARED.POLYMARKET");
            engine
                .add_instrument(&InstrumentAny::BinaryOption(sibling))
                .unwrap();
        }

        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(engine.trader_id())
            .instrument_id(traded_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .build();
        let cache = engine.kernel.cache();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        send_execution_command(TradingCommand::SubmitOrder(create_submit_order_command(
            &order,
        )));
        engine.drain_command_queues().unwrap();
        binary_option.expiration_ns = UnixNanos::from(10);
        binary_option.ts_init = UnixNanos::from(revision_ns);
        let quote = |price: &str, ts: u64| {
            Data::Quote(QuoteTick::new(
                traded_id,
                Price::from(price),
                Price::from(price),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                ts.into(),
                ts.into(),
            ))
        };
        let mut data = Vec::new();

        if settled {
            data.push(Data::InstrumentClose(InstrumentClose::new(
                id,
                Price::from("1.00"),
                InstrumentCloseType::ContractExpired,
                0.into(),
                0.into(),
            )));
        }
        data.extend([
            quote("0.50", 1),
            Data::Instrument(Box::new(InstrumentAny::BinaryOption(binary_option))),
            quote("0.70", if settled { 11 } else { 6 }),
        ]);
        engine.add_data(data, None, true, true).unwrap();

        engine.run(None, None, None, false).unwrap();

        let exchange = exchange.borrow();
        let matching = exchange.get_matching_engine(&id).unwrap();
        assert_eq!(matching.is_expiration_processed(), settled);
        assert_eq!(
            matching.market_status,
            if settled {
                MarketStatus::Closed
            } else {
                MarketStatus::Open
            }
        );
        let cache = cache.borrow();
        let order = cache.order(&order.client_order_id()).unwrap();
        let filled = order
            .events()
            .into_iter()
            .find_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            filled.last_px,
            Price::from(if shared && !settled { "0.50" } else { "0.70" })
        );
        assert_eq!(
            filled.ts_event,
            UnixNanos::from(if settled {
                11
            } else if shared {
                5
            } else {
                6
            })
        );
    }

    #[rstest]
    #[case::unchanged("0.01", "0.01", 10, 10)]
    #[case::finer("0.10", "0.01", 10, 10)]
    #[case::coarser("0.01", "0.10", 10, 10)]
    #[case::precision("0.01", "0.001", 10, 10)]
    #[case::later("0.01", "0.01", 5, 10)]
    #[case::earlier("0.01", "0.01", 10, 5)]
    #[case::at_expiration("0.01", "0.01", 2, 10)]
    #[case::pending_resolution("0.01", "0.01", 1, 10)]
    #[case::past_due("0.01", "0.01", 10, 1)]
    #[case::due_now("0.01", "0.01", 10, 2)]
    #[case::no_expiration("0.01", "0.01", 1, 0)]
    fn test_replay_instrument_updates_binary_option(
        #[case] initial_tick: &str,
        #[case] revised_tick: &str,
        #[case] initial_expiration: u64,
        #[case] revised_expiration: u64,
        #[values(None, Some(MarketStatusAction::Close), Some(MarketStatusAction::Pause))]
        status: Option<MarketStatusAction>,
    ) {
        let mut binary_option = replay_binary_option(initial_expiration, initial_tick);
        let original = InstrumentAny::BinaryOption(binary_option.clone());
        let id = original.id();
        let mut engine = engine_with_quoted_instrument(&original);
        let cache = engine.kernel.cache();
        let exchange = Rc::clone(&engine.venues[&id.venue]);
        let mut sibling = binary_option.clone();
        sibling.id = InstrumentId::from("SHARED.POLYMARKET");
        let sibling_id = sibling.id;
        engine
            .add_instrument(&InstrumentAny::BinaryOption(sibling))
            .unwrap();
        let observed = Rc::new(Cell::new(0));
        let received = Rc::clone(&observed);
        let updated_exchange = Rc::clone(&exchange);
        let order_id = ClientOrderId::from("O-REPLAY-UPDATE");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(engine.trader_id())
            .instrument_id(id)
            .client_order_id(order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("0.30") + original.price_increment())
            .build();
        let order_cache = Rc::clone(&cache);
        msgbus::subscribe_instruments(
            nautilus_common::msgbus::switchboard::get_instruments_pattern(id.venue),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                let exchange = updated_exchange.borrow();
                let matching = exchange.get_matching_engine(&id).unwrap();
                let increment = instrument.price_increment();
                assert_eq!(matching.instrument.price_increment(), increment);
                assert_eq!(matching.get_core().price_increment, increment);
                assert_eq!(
                    matching.instrument.expiration_ns(),
                    instrument.expiration_ns()
                );

                if revised_expiration == 1 && received.get() > 0 {
                    assert_eq!(matching.market_status, MarketStatus::Closed);
                }
                drop(exchange);

                if received.get() == 0 {
                    order_cache
                        .borrow_mut()
                        .add_order(order.clone(), None, None, false)
                        .unwrap();
                    send_execution_command(TradingCommand::SubmitOrder(
                        create_submit_order_command(&order),
                    ));
                }
                received.set(received.get() + 1);
            }),
            None,
        );
        let increment = Price::from(revised_tick);
        binary_option.price_precision = increment.precision;
        binary_option.price_increment = increment;
        binary_option.expiration_ns = UnixNanos::from(revised_expiration);
        let quote = QuoteTick::new(
            id,
            Price::from("0.40"),
            Price::from("0.50"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            1.into(),
            1.into(),
        );
        let mut data = vec![
            Data::Instrument(Box::new(original.clone())),
            Data::Quote(quote),
        ];

        if let Some(status) = status {
            data.push(Data::InstrumentStatus(InstrumentStatus::new(
                id,
                status,
                1.into(),
                1.into(),
                None,
                None,
                None,
                None,
                None,
            )));
        }
        data.extend([2, 3].map(|timestamp| {
            let mut revised = binary_option.clone();
            revised.ts_event = UnixNanos::from(timestamp);
            revised.ts_init = UnixNanos::from(timestamp);
            Data::Instrument(Box::new(InstrumentAny::BinaryOption(revised)))
        }));
        data.push(Data::IndexPrice(IndexPriceUpdate::new(
            id,
            Price::from("0.40"),
            7.into(),
            7.into(),
        )));
        engine.add_data(data, None, true, true).unwrap();

        for _ in 0..2 {
            let order = OrderTestBuilder::new(OrderType::Market)
                .trader_id(engine.trader_id())
                .instrument_id(id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .build();
            let fill = OrderFilledTestBuilder::new(&order, &original)
                .last_px(Price::from("0.40"))
                .account_id(AccountId::from("POLYMARKET-001"))
                .commission(Money::from("0 USDT"))
                .build();
            let position = Position::new(&original, fill.into());
            cache
                .borrow_mut()
                .add_position(&position, OmsType::Netting)
                .unwrap();
            engine.run(None, None, None, false).unwrap();
            assert_eq!(observed.replace(0), 3);
            assert_eq!(
                cache.borrow().instrument(&id).unwrap().price_increment(),
                increment
            );
            assert_eq!(
                cache.borrow().order(&order_id).unwrap().status(),
                if revised_tick == "0.10"
                    || initial_expiration == 1
                    || (revised_expiration != 0 && revised_expiration <= 7)
                {
                    OrderStatus::Canceled
                } else {
                    OrderStatus::Accepted
                }
            );
            {
                let exchange = exchange.borrow();
                let matching = exchange.get_matching_engine(&id).unwrap();
                assert_eq!(matching.raw_id, 1);
                assert_eq!(matching.instrument.price_precision(), increment.precision);
                assert_eq!(
                    exchange.best_bid_price(id).is_none(),
                    initial_tick != revised_tick
                );
                assert_eq!(
                    matching.market_status,
                    match status {
                        _ if revised_expiration != 0 && revised_expiration <= 7 =>
                            MarketStatus::Closed,
                        Some(MarketStatusAction::Close) => MarketStatus::Closed,
                        Some(MarketStatusAction::Pause) => MarketStatus::Paused,
                        _ => MarketStatus::Open,
                    }
                );
                let sibling = exchange.get_matching_engine(&sibling_id).unwrap();
                assert_eq!(
                    sibling.market_status,
                    if initial_expiration <= 7 {
                        MarketStatus::Closed
                    } else {
                        MarketStatus::Open
                    }
                );
            }
            assert!(cache.borrow().position(&position.id).unwrap().is_open());
            engine.reset().unwrap();
            assert!(engine.kernel.clock.borrow().timer_names().is_empty());
        }
        assert_eq!(
            cache.borrow().instrument(&id).unwrap().price_increment(),
            original.price_increment()
        );
        assert_eq!(
            cache.borrow().instrument(&id).unwrap().expiration_ns(),
            original.expiration_ns()
        );
        let exchange = exchange.borrow();
        let matching = exchange.get_matching_engine(&id).unwrap();
        assert_eq!(
            matching.get_core().price_increment,
            original.price_increment()
        );
        assert_eq!(
            matching.instrument.expiration_ns(),
            original.expiration_ns()
        );
    }

    fn replay_binary_option(expiration_ns: u64, price_increment: &str) -> BinaryOption {
        let mut option = binary_option();
        option.currency = Currency::USDT();
        option.activation_ns = UnixNanos::default();
        option.expiration_ns = UnixNanos::from(expiration_ns);
        option.price_increment = Price::from(price_increment);
        option.price_precision = option.price_increment.precision;
        option.size_precision = 3;
        option
    }

    #[cfg(feature = "streaming")]
    #[rstest]
    fn test_node_forwards_order_priority_reset_policy(
        crypto_perpetual_ethusdt: CryptoPerpetual,
        #[values(
            OrderPriorityResetPolicy::PriceChange,
            OrderPriorityResetPolicy::PriceOrQuantityIncrease,
            OrderPriorityResetPolicy::AnyModify
        )]
        policy: OrderPriorityResetPolicy,
    ) {
        let venue = BacktestVenueConfig::builder()
            .name("BINANCE")
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec!["1_000_000 USDT".to_string()])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
            .reject_stop_orders(false)
            .support_gtd_orders(false)
            .bar_adaptive_high_low_ordering(true)
            .use_market_order_acks(true)
            .use_futures_settlement_for_exercise(true)
            .queue_position(true)
            .price_protection_points(7)
            .order_priority_reset_policy(policy)
            .build()
            .unwrap();
        let config = BacktestRunConfig::builder()
            .venues(vec![venue])
            .data(Vec::new())
            .build()
            .unwrap();
        let config_id = config.id().to_string();
        let mut node = BacktestNode::new(vec![config]).unwrap();
        node.build().unwrap();
        let engine = node.get_engine_mut(&config_id).unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
        engine.add_instrument(&instrument).unwrap();
        let exchange = engine.venues.get(&Venue::from("BINANCE")).unwrap().borrow();
        let matching_engine = exchange.get_matching_engine(&instrument.id()).unwrap();

        assert_eq!(matching_engine.config.order_priority_reset_policy, policy);
        assert!(matching_engine.config.use_futures_settlement_for_exercise);
        assert_eq!(
            (
                matching_engine.config.reject_stop_orders,
                matching_engine.config.support_gtd_orders,
                matching_engine.config.bar_adaptive_high_low_ordering,
                matching_engine.config.use_market_order_acks,
                matching_engine.config.queue_position,
                matching_engine.config.price_protection_points
            ),
            (false, false, true, true, true, Some(7)),
        );
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_python_add_venue_forwards_order_priority_reset_policy(
        crypto_perpetual_ethusdt: CryptoPerpetual,
        #[values(
            OrderPriorityResetPolicy::PriceChange,
            OrderPriorityResetPolicy::PriceOrQuantityIncrease,
            OrderPriorityResetPolicy::AnyModify
        )]
        policy: OrderPriorityResetPolicy,
    ) {
        Python::initialize();
        Python::attach(|py| {
            let engine = py
                .get_type::<PyBacktestEngine>()
                .call1((BacktestEngineConfig::default(),))
                .unwrap();
            let kwargs = PyDict::new(py);
            let fee_model = py
                .get_type::<MakerTakerFeeModel>()
                .call1((Decimal::ZERO, Decimal::ZERO))
                .unwrap();
            kwargs.set_item("fee_model", fee_model).unwrap();
            kwargs
                .set_item("order_priority_reset_policy", policy)
                .unwrap();

            for key in ["reject_stop_orders", "support_gtd_orders"] {
                kwargs.set_item(key, false).unwrap();
            }

            for key in [
                "bar_adaptive_high_low_ordering",
                "use_market_order_acks",
                "use_futures_settlement_for_exercise",
                "queue_position",
            ] {
                kwargs.set_item(key, true).unwrap();
            }

            kwargs.set_item("price_protection_points", 7).unwrap();
            engine
                .call_method(
                    "add_venue",
                    (
                        Venue::from("BINANCE"),
                        OmsType::Netting,
                        AccountType::Margin,
                        vec![Money::from("1_000_000 USDT")],
                    ),
                    Some(&kwargs),
                )
                .unwrap();
            let mut engine = engine.extract::<PyRefMut<'_, PyBacktestEngine>>().unwrap();
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
            engine.inner_mut().add_instrument(&instrument).unwrap();
            let exchange = engine
                .inner()
                .venues
                .get(&Venue::from("BINANCE"))
                .unwrap()
                .borrow();
            let matching_engine = exchange.get_matching_engine(&instrument.id()).unwrap();

            assert_eq!(matching_engine.config.order_priority_reset_policy, policy);
            assert!(matching_engine.config.use_futures_settlement_for_exercise);
            assert_eq!(
                (
                    matching_engine.config.reject_stop_orders,
                    matching_engine.config.support_gtd_orders,
                    matching_engine.config.bar_adaptive_high_low_ordering,
                    matching_engine.config.use_market_order_acks,
                    matching_engine.config.queue_position,
                    matching_engine.config.price_protection_points
                ),
                (false, false, true, true, true, Some(7)),
            );
        });
    }

    #[rstest]
    fn test_add_duplicate_venue_preserves_original_exchange(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
        let venue = Venue::from("BINANCE");
        let venue_config = SimulatedVenueConfig::builder()
            .venue(venue)
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        engine.add_venue(venue_config).unwrap();

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
        let instrument_id = instrument.id();
        engine.add_instrument(&instrument).unwrap();

        let initial_quote = QuoteTick::new(
            instrument_id,
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        msgbus::send_quote(
            format!("SimulatedExchange.process_new_quote.{venue}").into(),
            &initial_quote,
        );

        let best_bid_before = engine
            .venues
            .get(&venue)
            .unwrap()
            .borrow()
            .best_bid_price(instrument_id);
        let best_ask_before = engine
            .venues
            .get(&venue)
            .unwrap()
            .borrow()
            .best_ask_price(instrument_id);
        let original_exchange = Rc::downgrade(engine.venues.get(&venue).unwrap());
        let venues_before = engine.list_venues();
        let exec_clients_len_before = engine.exec_clients.len();
        let client_ids_before = engine.kernel.exec_engine.borrow().client_ids();
        let duplicate_config = SimulatedVenueConfig::builder()
            .venue(venue)
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        assert!(engine.add_venue(duplicate_config).is_err());

        let original_exchange = original_exchange
            .upgrade()
            .expect("the original exchange must remain alive");
        assert!(Rc::ptr_eq(
            &original_exchange,
            engine.venues.get(&venue).unwrap()
        ));
        assert_eq!(engine.list_venues(), venues_before);
        assert_eq!(engine.exec_clients.len(), exec_clients_len_before);
        assert_eq!(
            engine.kernel.exec_engine.borrow().client_ids(),
            client_ids_before
        );

        let distinct_quote = QuoteTick::new(
            instrument_id,
            Price::from("2000.00"),
            Price::from("2001.00"),
            Quantity::from("2.000"),
            Quantity::from("2.000"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        );
        msgbus::send_quote(
            format!("SimulatedExchange.process_new_quote.{venue}").into(),
            &distinct_quote,
        );

        let original_exchange = original_exchange.borrow();
        let best_bid_after = original_exchange.best_bid_price(instrument_id);
        let best_ask_after = original_exchange.best_ask_price(instrument_id);
        assert_ne!(best_bid_after, best_bid_before);
        assert_ne!(best_ask_after, best_ask_before);
        assert_eq!(best_bid_after, Some(Price::from("2000.00")));
        assert_eq!(best_ask_after, Some(Price::from("2001.00")));
    }

    #[rstest]
    #[case::duplicate_client(false)]
    #[case::occupied_route(true)]
    fn test_add_venue_execution_registration_failure_publishes_nothing(
        #[case] occupied_route: bool,
    ) {
        let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
        let venue = Venue::from("SIM");
        let client_id = ClientId::from(if occupied_route { "OTHER" } else { "SIM" });
        engine
            .kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                client_id,
                AccountId::from("SIM-001"),
                venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();
        engine
            .kernel
            .exec_engine
            .borrow_mut()
            .register_venue_routing(client_id, venue)
            .unwrap();
        let client_ids_before = engine.kernel.exec_engine.borrow().client_ids();

        let endpoint = format!("SimulatedExchange.process_new_quote.{venue}");
        let received_quotes = Rc::new(RefCell::new(Vec::new()));
        let received_quotes_handler = Rc::clone(&received_quotes);
        let sentinel = TypedHandler::from_with_id("venue-setup-sentinel", move |quote| {
            received_quotes_handler.borrow_mut().push(*quote);
        });
        msgbus::register_quote_endpoint(endpoint.as_str().into(), sentinel);

        let venue_config = SimulatedVenueConfig::builder()
            .venue(venue)
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USD")])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        assert!(engine.add_venue(venue_config).is_err());

        assert!(!engine.venues.contains_key(&venue));
        assert!(engine.exec_clients.is_empty());
        assert_eq!(
            engine.kernel.exec_engine.borrow().client_ids(),
            client_ids_before
        );

        let quote = QuoteTick::new(
            InstrumentId::from("TEST.SIM"),
            Price::from("100.00"),
            Price::from("101.00"),
            Quantity::from("1"),
            Quantity::from("1"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        msgbus::send_quote(endpoint.as_str().into(), &quote);
        assert_eq!(received_quotes.borrow().as_slice(), &[quote]);
    }

    #[rstest]
    fn test_add_strategy_registers_configured_hedging_oms_type() {
        let mut engine = create_engine();
        let instrument = crypto_perpetual_ethusdt();
        let strategy_id = StrategyId::from("FUNDING_ARBITRAGE-001");

        engine
            .add_instrument(&InstrumentAny::CryptoPerpetual(instrument.clone()))
            .unwrap();
        engine
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                oms_type: Some(OmsType::Hedging),
                ..Default::default()
            }))
            .unwrap();

        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(engine.trader_id())
            .strategy_id(strategy_id)
            .instrument_id(instrument.id())
            .quantity(Quantity::from("1.000"))
            .build();
        let position_id = PositionId::new("CUSTOM-POSITION-001");

        engine
            .kernel
            .exec_engine
            .borrow()
            .cache()
            .borrow_mut()
            .add_order(
                order.clone(),
                Some(position_id),
                Some(ClientId::from("BINANCE")),
                true,
            )
            .unwrap();

        let submit_order = SubmitOrder::new(
            order.trader_id(),
            Some(ClientId::from("BINANCE")),
            strategy_id,
            instrument.id(),
            order.client_order_id(),
            order.init_event().clone(),
            order.exec_algorithm_id(),
            Some(position_id),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        engine
            .kernel
            .exec_engine
            .borrow()
            .execute(TradingCommand::SubmitOrder(submit_order));

        let exec_engine = engine.kernel.exec_engine.borrow();
        let cache = exec_engine.cache().borrow();
        let cached_order = cache
            .order(&order.client_order_id())
            .expect("Order should be cached");

        assert_eq!(cached_order.status(), OrderStatus::Initialized);
    }

    fn create_engine_with_replay_store(fail_restore: bool) -> BacktestEngine {
        let config = BacktestEngineConfig {
            load_state: true,
            run_analysis: false,
            ..Default::default()
        };
        let mut engine = BacktestEngine::new(config.clone()).unwrap();
        let event_store_factory = move |_instance_id: UUID4, _clock: Rc<RefCell<dyn Clock>>| {
            Ok::<_, anyhow::Error>(Box::new(BacktestReplayKernelEventStore { fail_restore })
                as Box<dyn KernelEventStore>)
        };

        engine.kernel = NautilusKernel::new_with(
            "BacktestEngine".to_string(),
            config,
            None,
            Some(Box::new(event_store_factory)),
        )
        .unwrap();
        engine.instance_id = engine.kernel.instance_id;
        engine
    }

    fn create_stop_market_order(instrument: &CryptoPerpetual) -> OrderAny {
        OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(TriggerType::BidAsk)
            .build()
    }

    fn create_submit_order_command(order: &OrderAny) -> SubmitOrder {
        SubmitOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            order.exec_algorithm_id(),
            None,
            None,
            UUID4::new(),
            0.into(),
            None, // correlation_id
        )
    }

    fn register_data_command_handler(id: &str) -> TypedIntoMessageSavingHandler<DataCommand> {
        let (handler, saving_handler) =
            get_typed_into_message_saving_handler::<DataCommand>(Some(Ustr::from(id)));
        msgbus::register_data_command_endpoint(
            MessagingSwitchboard::data_engine_queue_execute(),
            handler,
        );
        saving_handler
    }

    #[rstest]
    fn test_startup_settles_callbacks_and_defers_their_trading_commands() {
        let mut engine = create_engine();
        let clocks = engine.collect_all_clocks();
        engine
            .initialize_run(UnixNanos::from(1), None, &clocks)
            .unwrap();
        let trace = Rc::new(RefCell::new(Vec::new()));
        register_turn_actor_and_command(&trace);
        queue_turn_callback(&trace, || {
            send_turn_command();
            "startup callback".to_string()
        });

        engine.start_trader().unwrap();
        assert_eq!(trace.borrow().as_slice(), ["startup callback"]);
        assert!(!trading_cmd_queue_is_empty());

        engine.drain_command_queues().unwrap();
        assert_eq!(trace.borrow().as_slice(), ["startup callback", "command"]);
        engine.end().unwrap();
    }

    #[rstest]
    fn test_run_impl_event_store_replay_skips_trader_start() {
        let mut engine = create_engine_with_replay_store(false);

        engine
            .run_impl(
                Some(UnixNanos::from(0)),
                Some(UnixNanos::from(1)),
                None,
                true,
            )
            .unwrap();

        assert!(engine.kernel.is_event_store_replay_configured());
        assert!(engine.kernel.is_event_store_replay());
        assert!(!engine.kernel.trader.borrow().is_running());
    }

    #[rstest]
    #[case::engine(false, false)]
    #[case::kernel(true, false)]
    #[case::diagnostics(false, true)]
    fn test_managed_native_stop_failure_is_scoped_to_finalization(
        #[case] kernel: bool,
        #[case] fail_diagnostics: bool,
    ) {
        #[derive(Debug)]
        struct FailingStopStrategy {
            core: StrategyCore,
        }

        impl DataActor for FailingStopStrategy {
            fn on_stop(&mut self) -> anyhow::Result<()> {
                anyhow::bail!("Native stop hook failed")
            }
        }

        nautilus_strategy!(FailingStopStrategy);

        let mut engine = if fail_diagnostics {
            register_actor(TurnActor);
            create_engine_with_modules(vec![SimulationModuleHandle::new(TestSimulationModule {
                fail_diagnostics: Cell::new(true),
                ..Default::default()
            })])
        } else {
            create_engine()
        };

        let strategy_id = StrategyId::from("FAIL-STOP-001");
        let exit_time = UnixNanos::new(1_000_000);

        let config = StrategyConfig {
            strategy_id: Some(strategy_id),
            manage_stop: true,
            market_exit_interval_ms: 1,
            ..Default::default()
        };

        engine
            .add_strategy(FailingStopStrategy {
                core: StrategyCore::new(config),
            })
            .unwrap();

        if fail_diagnostics {
            engine
                .add_strategy(FailingStopStrategy {
                    core: StrategyCore::new(StrategyConfig {
                        strategy_id: Some(StrategyId::from("IMMEDIATE-002")),
                        ..Default::default()
                    }),
                })
                .unwrap();
        }

        engine
            .run(Some(0.into()), Some(exit_time), None, true)
            .unwrap();

        let error = if kernel {
            let shutdown = engine.kernel.begin_trader_shutdown();
            let mut now = engine.kernel.clock.borrow().timestamp_ns();
            engine.settle_strategy_exits(&mut now).unwrap();
            engine
                .kernel
                .finish_trader_shutdown(shutdown, true)
                .unwrap_err()
        } else if fail_diagnostics {
            engine.end().unwrap_err()
        } else {
            engine
                .kernel
                .trader
                .borrow_mut()
                .stop_strategy(&strategy_id)
                .unwrap();
            let error = engine.end().unwrap_err();
            assert!(engine.run_finished().is_some());
            assert_eq!(engine.backtest_end(), Some(exit_time));
            error
        };

        let stop_error = "FAIL-STOP-001 Failed to stop after market exit: Native stop hook failed";

        if fail_diagnostics {
            assert_eq!(
                error.to_string(),
                format!(
                    "Simulation module 0 log_diagnostics failed: Diagnostics failed\n\
                     Failed to stop trader components: strategy IMMEDIATE-002: Native stop hook failed\n{stop_error}"
                )
            );
        } else {
            assert_eq!(error.to_string(), stop_error);
        }

        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Stopping,
        );
        assert!(engine.kernel.trader.borrow().is_stopped());

        engine.end().unwrap();
    }

    #[rstest]
    fn test_terminal_cleanup_stops_managed_strategy_and_actor(
        #[values(false, true)] deferred: bool,
        #[values(false, true)] reset: bool,
        #[values(false, true)] remove: bool,
    ) {
        let (mut engine, strategy_id) = create_engine_with_strategy(true);
        let actor_id = ActorId::from("EXIT-ACTOR");
        let (_, control) = TestCacheDatabaseControl::create();
        engine
            .add_actor(StateActor::new(actor_id, control.clone(), IndexMap::new()))
            .unwrap();
        engine
            .run(Some(0.into()), Some(1.into()), None, true)
            .unwrap();

        if deferred {
            engine.kernel.stop_trader();
        }

        if remove {
            engine
                .kernel
                .trader
                .borrow_mut()
                .remove_strategy(&strategy_id)
                .unwrap();
        }

        if deferred && remove {
            assert_eq!(
                component_state(&actor_id.inner()).unwrap(),
                ComponentState::Stopped
            );
        }

        if reset {
            engine.reset().unwrap();
            assert_eq!(
                component_state(&actor_id.inner()).unwrap(),
                ComponentState::Ready
            );
        } else {
            engine.dispose();
            assert!(engine.kernel.trader.borrow().is_disposed());
            assert_eq!(engine.kernel.trader.borrow().component_count(), 0);
        }

        assert_eq!(control.events(), ["actor.on_start", "actor.on_stop"]);
    }

    #[rstest]
    fn test_abort_stops_managed_strategy_and_actor_before_reset() {
        let (mut engine, strategy_id) = create_engine_with_strategy(true);
        let actor_id = ActorId::from("EXIT-ACTOR");
        let (_, control) = TestCacheDatabaseControl::create();
        engine
            .add_actor(StateActor::new(actor_id, control, IndexMap::new()))
            .unwrap();
        engine
            .run(Some(0.into()), Some(1.into()), None, true)
            .unwrap();

        engine.abort_run();

        for id in [strategy_id.inner(), actor_id.inner()] {
            assert_eq!(component_state(&id).unwrap(), ComponentState::Stopped);
        }

        engine.reset().unwrap();
        engine
            .run(Some(0.into()), Some(1.into()), None, false)
            .unwrap();
    }

    #[rstest]
    fn test_reset_after_managed_stop_timer_panic() {
        let (mut engine, strategy_id) = create_engine_with_strategy(true);
        engine
            .run(Some(0.into()), Some(1.into()), None, true)
            .unwrap();
        let clock = engine.kernel.trader.borrow().get_component_clocks()[0].clone();
        let timer = TimeEventCallback::RustLocal(Rc::new(|_| panic!("exit timer panic")));
        clock
            .borrow_mut()
            .set_time_alert_ns("panic", 2.into(), Some(timer), None)
            .unwrap();

        let panic =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.end())).unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"exit timer panic"));
        engine.reset().unwrap();

        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Ready
        );
        engine
            .run(Some(0.into()), Some(1.into()), None, false)
            .unwrap();
    }

    #[rstest]
    fn test_managed_stop_skips_later_callback_at_same_timestamp() {
        let mut engine = create_engine();
        engine
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("MANAGED-STOP-001")),
                manage_stop: true,
                market_exit_interval_ms: 100,
                ..Default::default()
            }))
            .unwrap();

        engine
            .run(Some(0.into()), Some(1.into()), None, true)
            .unwrap();
        let clock = engine.kernel.trader.borrow().get_component_clocks()[0].clone();
        let end = clock.borrow().timestamp_ns() + DurationNanos::new(100_000_000);
        let fired = Rc::new(Cell::new(false));
        let flag = fired.clone();
        let callback = TimeEventCallback::RustLocal(Rc::new(move |_| flag.set(true)));
        clock
            .borrow_mut()
            .set_time_alert_ns("zzz", end, Some(callback), None)
            .unwrap();

        engine.end().unwrap();

        assert_eq!(engine.backtest_end(), Some(end));
        assert!(!fired.get());
    }

    #[rstest]
    fn test_end_completes_managed_stop_before_reset() {
        let (mut engine, strategy_id) = create_engine_with_strategy(true);

        let result = engine.run(
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(1)),
            None,
            false,
        );

        assert!(result.is_ok());
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert!(engine.running_strategy_ids().is_empty());

        engine.reset().unwrap();

        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Ready,
        );
        engine
            .run(Some(0.into()), Some(1.into()), None, false)
            .unwrap();
    }

    #[rstest]
    #[case::end(false)]
    #[case::abort(true)]
    fn test_callback_failure_during_trader_stop_ends_pending_exit(#[case] abort: bool) {
        let (mut engine, strategy_id) = create_engine_with_strategy(true);
        engine
            .run(
                Some(UnixNanos::from(0)),
                Some(UnixNanos::from(1)),
                None,
                true,
            )
            .unwrap();
        let initialized = Rc::new(Cell::new(0));
        let count = initialized.clone();
        msgbus::subscribe_order_events(
            get_event_order_topic(strategy_id).into(),
            TypedHandler::from(move |event: &OrderEventAny| {
                if matches!(event, OrderEventAny::Initialized(_)) {
                    count.set(count.get() + 1);
                    latch_publication_failure();
                }
            }),
            None,
        );

        if abort {
            engine.abort_run();
        } else {
            let error = engine.end().unwrap_err();
            assert_eq!(
                error.downcast_ref::<CallbackDispatchError>(),
                Some(&CallbackDispatchError::PublicationUnwound)
            );
        }

        assert_eq!(initialized.get(), 1);
        assert!(engine.kernel.trader.borrow().is_stopped());
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(actor::callback_failure(), None);

        {
            let cache = engine.kernel.cache.borrow();
            let positions = cache.positions_open_refs(None, None, Some(&strategy_id), None, None);
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].quantity, Quantity::from("1.000"));
        }

        engine.reset().unwrap();
        engine.dispose();
    }

    #[rstest]
    #[case::end(false)]
    #[case::streaming_resume(true)]
    fn test_latched_latency_failure_aborts_on_end_or_streaming_resume(#[case] resume: bool) {
        let mut engine = create_engine();
        let ts_now = UnixNanos::new(1);
        engine
            .run(Some(ts_now), Some(UnixNanos::new(2)), None, true)
            .unwrap();
        assert_eq!(engine.kernel.clock.borrow().timestamp_ns(), ts_now);
        assert!(engine.kernel.trader.borrow().is_running());
        let client_id = engine.exec_clients[0].client_id();
        let connected_before = engine
            .kernel
            .exec_engine
            .borrow()
            .get_client(&client_id)
            .unwrap()
            .is_connected();
        assert!(connected_before);

        let venue = Venue::from("BINANCE");
        engine.venues[&venue]
            .borrow_mut()
            .set_latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::MAX,
            )));
        engine
            .kernel
            .exec_engine
            .borrow()
            .execute(TradingCommand::CancelAllOrders(CancelAllOrders::new(
                TraderId::from("TRADER-001"),
                None,
                StrategyId::from("LATENCY-001"),
                InstrumentId::from("ETHUSDT-PERP.BINANCE"),
                None,
                UUID4::new(),
                ts_now,
                None,
                None,
            )));

        let error = if resume {
            engine.run(None, None, None, true).unwrap_err()
        } else {
            engine.end().unwrap_err()
        };

        assert!(
            error
                .to_string()
                .contains("Latency arrival timestamp exceeds u64 nanoseconds")
        );
        assert!(!engine.kernel.trader.borrow().is_running());
        let connected_after = engine
            .kernel
            .exec_engine
            .borrow()
            .get_client(&client_id)
            .unwrap()
            .is_connected();
        assert!(!connected_after);
        assert_eq!(engine.backtest_end(), Some(ts_now));
        engine.reset().unwrap();
        assert!(
            engine.venues[&venue]
                .borrow()
                .check_callback_error()
                .is_ok()
        );
    }

    #[rstest]
    fn test_end_reports_no_cleanly_stopped_strategies() {
        let mut empty_engine = create_engine();
        let empty_result = empty_engine.run(
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(1)),
            None,
            false,
        );
        assert!(empty_result.is_ok());
        assert!(empty_engine.running_strategy_ids().is_empty());

        let (mut engine, strategy_id) = create_engine_with_strategy(false);
        let result = engine.run(
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(1)),
            None,
            false,
        );

        assert!(result.is_ok());
        assert_ne!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Running
        );
        assert!(engine.running_strategy_ids().is_empty());
    }

    #[rstest]
    fn test_run_impl_event_store_replay_config_failure_errors() {
        let mut engine = create_engine_with_replay_store(true);

        let error = engine
            .run_impl(
                Some(UnixNanos::from(0)),
                Some(UnixNanos::from(1)),
                None,
                true,
            )
            .unwrap_err();

        assert_eq!(error.to_string(), "event-store replay did not start");
        assert!(engine.kernel.is_event_store_replay_configured());
        assert!(!engine.kernel.is_event_store_replay());
        assert!(!engine.kernel.trader.borrow().is_running());
    }

    #[rstest]
    fn test_backtest_state_persistence_loads_before_start_and_saves_after_settle() {
        let actor_id = ActorId::from("BACKTEST-STATE-ACTOR");
        let strategy_id = StrategyId::from("BACKTEST-STATE-STRATEGY-001");
        let actor_load = IndexMap::from([("actor-load".to_string(), b"actor-loaded".to_vec())]);
        let strategy_load =
            IndexMap::from([("strategy-load".to_string(), b"strategy-loaded".to_vec())]);
        let actor_save = IndexMap::from([("actor-save".to_string(), b"actor-saved".to_vec())]);
        let strategy_save =
            IndexMap::from([("strategy-save".to_string(), b"strategy-saved".to_vec())]);
        let (database, control) = TestCacheDatabaseControl::create();
        control.set_actor_state(actor_id, &actor_load);
        control.set_strategy_state(strategy_id, &strategy_load);
        let config = BacktestEngineConfig {
            load_state: true,
            save_state: true,
            run_analysis: false,
            ..Default::default()
        };
        let mut engine = BacktestEngine::new(config).unwrap();
        engine
            .kernel
            .cache
            .borrow_mut()
            .set_database(Box::new(database));
        engine
            .add_actor(StateActor::new(
                actor_id,
                control.clone(),
                actor_save.clone(),
            ))
            .unwrap();
        engine
            .add_strategy(StateStrategy::new(
                strategy_id,
                control.clone(),
                strategy_save.clone(),
            ))
            .unwrap();

        engine
            .run(
                Some(UnixNanos::from(0)),
                Some(UnixNanos::from(1)),
                None,
                false,
            )
            .unwrap();
        engine.dispose();

        assert_eq!(
            control.events(),
            vec![
                "actor.load:BACKTEST-STATE-ACTOR",
                "actor.on_load",
                "strategy.load:BACKTEST-STATE-STRATEGY-001",
                "strategy.on_load",
                "actor.on_start",
                "strategy.on_start",
                "strategy.on_stop",
                "actor.on_stop",
                "actor.on_save",
                "actor.update:BACKTEST-STATE-ACTOR",
                "strategy.on_save",
                "strategy.update:BACKTEST-STATE-STRATEGY-001",
                "database.close",
            ]
        );
        assert_eq!(control.actor_state(&actor_id), Some(actor_save));
        assert_eq!(control.strategy_state(&strategy_id), Some(strategy_save));
        assert_eq!(engine.backtest_end, Some(UnixNanos::from(0)));
    }

    #[rstest]
    fn test_backtest_state_persistence_reports_callback_errors_after_shutdown() {
        let actor_id = ActorId::from("BACKTEST-FAIL-SAVE-ACTOR");
        let strategy_id = StrategyId::from("BACKTEST-FAIL-SAVE-STRATEGY-001");
        let (database, control) = TestCacheDatabaseControl::create();
        let config = BacktestEngineConfig {
            save_state: true,
            run_analysis: false,
            ..Default::default()
        };
        let mut engine = BacktestEngine::new(config).unwrap();
        engine
            .kernel
            .cache
            .borrow_mut()
            .set_database(Box::new(database));
        engine
            .add_actor(StateActor::new(actor_id, control.clone(), IndexMap::new()).with_fail_save())
            .unwrap();
        engine
            .add_strategy(
                StateStrategy::new(strategy_id, control.clone(), IndexMap::new()).with_fail_save(),
            )
            .unwrap();

        let error = engine
            .run(
                Some(UnixNanos::from(0)),
                Some(UnixNanos::from(1)),
                None,
                false,
            )
            .unwrap_err();
        engine.dispose();

        assert_eq!(
            error.to_string(),
            "Failed to save component state: actor BACKTEST-FAIL-SAVE-ACTOR callback: test actor \
             on_save failure; strategy BACKTEST-FAIL-SAVE-STRATEGY-001 callback: test strategy \
             on_save failure"
        );
        assert_eq!(
            control.events(),
            vec![
                "actor.on_start",
                "strategy.on_start",
                "strategy.on_stop",
                "actor.on_stop",
                "actor.on_save",
                "strategy.on_save",
                "database.close",
            ]
        );
        assert!(!engine.kernel.trader.borrow().is_running());
        assert_eq!(engine.backtest_end, Some(UnixNanos::from(0)));
    }

    #[rstest]
    #[case(None)]
    #[case(Some(true))]
    #[case(Some(false))]
    fn test_new_forces_drop_instruments_on_reset_false(
        crypto_perpetual_ethusdt: CryptoPerpetual,
        #[case] user_value: Option<bool>,
    ) {
        use nautilus_common::cache::CacheConfig;

        let config = match user_value {
            None => BacktestEngineConfig::builder().build(),
            Some(value) => BacktestEngineConfig::builder()
                .cache(
                    CacheConfig::builder()
                        .drop_instruments_on_reset(value)
                        .build()
                        .unwrap(),
                )
                .build(),
        };
        let mut engine = BacktestEngine::new(config).unwrap();

        let venue_config = SimulatedVenueConfig::builder()
            .venue(Venue::from("BINANCE"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        engine.add_venue(venue_config).unwrap();

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
        let instrument_id = instrument.id();
        engine.add_instrument(&instrument).unwrap();

        engine.kernel.trader.borrow_mut().initialize().unwrap();
        engine.reset().unwrap();

        assert!(
            engine
                .kernel()
                .cache
                .borrow()
                .instrument(&instrument_id)
                .is_some(),
            "instrument must survive engine.reset(); user-supplied \
             drop_instruments_on_reset={user_value:?} must not leak through",
        );
    }

    #[rstest]
    fn test_reset_resets_order_emulator_state(crypto_perpetual_ethusdt: CryptoPerpetual) {
        let mut engine = create_engine();
        let data_commands =
            register_data_command_handler("DataEngine.queue_execute.backtest_reset");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
        let instrument_id = instrument.id();
        engine.add_instrument(&instrument).unwrap();
        let order = create_stop_market_order(&crypto_perpetual_ethusdt);
        let command = create_submit_order_command(&order);
        engine
            .kernel
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        let order_emulator = engine.kernel.order_emulator.emulator();
        let mut order_emulator = order_emulator.borrow_mut();
        order_emulator.cache_submit_order_command(command.clone());
        order_emulator.handle_submit_order(&command);
        drop(order_emulator);
        data_commands.clear();

        engine.kernel.trader.borrow_mut().initialize().unwrap();
        engine.reset().unwrap();

        let commands = data_commands.get_messages();
        let emulator = engine.kernel.order_emulator.get_emulator();
        assert!(emulator.subscribed_quotes().is_empty());
        assert!(emulator.subscribed_trades().is_empty());
        assert!(emulator.get_matching_core(&instrument_id).is_none());
        assert!(commands.iter().any(|command| matches!(
            command,
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command))
                if command.instrument_ids == [instrument_id]
        )));
    }

    #[rstest]
    #[case::oneshot(false, false)]
    #[case::streaming(true, false)]
    #[case::after_catalog_timeout(true, true)]
    fn test_reset_returns_component_failure_after_cleanup(
        crypto_perpetual_ethusdt: CryptoPerpetual,
        #[case] streaming: bool,
        #[case] catalog_timeout: bool,
    ) {
        let mut engine = create_engine();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
        let instrument_id = instrument.id();
        engine.add_instrument(&instrument).unwrap();
        let actor_id = ActorId::from("ResetFailureActor");

        let actor = ResetFailureActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }),
        };

        engine.add_actor(actor).unwrap();

        let quote = QuoteTick::new(
            instrument_id,
            Price::from("1003.00"),
            Price::from("1004.00"),
            Quantity::from("3.000"),
            Quantity::from("4.000"),
            UnixNanos::from(1_000_000_000),
            UnixNanos::from(1_000_000_001),
        );
        engine
            .add_data(vec![Data::Quote(quote)], None, true, true)
            .unwrap();
        engine
            .run(None, None, Some("reset-test".to_string()), streaming)
            .unwrap();
        assert_eq!(engine.iteration, 1);
        assert!(engine.data_iterator.is_done());
        assert_eq!(engine.run_config_id.as_deref(), Some("reset-test"));

        let timeout = anyhow::anyhow!("catalog timeout");
        if catalog_timeout {
            engine.abort_catalog_read(&timeout);
        }

        let result = engine.reset();

        assert_eq!(engine.run_config_id, None);
        assert_eq!(engine.run_id, None);
        assert_eq!(engine.run_started, None);
        assert_eq!(engine.run_finished, None);
        assert_eq!(engine.backtest_start, None);
        assert_eq!(engine.backtest_end, None);
        assert_eq!(engine.iteration, 0);
        assert_eq!(engine.last_ns, UnixNanos::default());
        assert_eq!(engine.end_ns, UnixNanos::default());
        assert_eq!(engine.data_iterator.next(), Some(Data::Quote(quote)));
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Resetting
        );
        assert_eq!(
            engine.kernel.trader.borrow().state(),
            ComponentState::Resetting
        );
        assert_eq!(result.unwrap_err().to_string(), "synthetic reset failure");

        if catalog_timeout {
            let time = engine.kernel.clock.borrow().timestamp_ns();
            let error = engine
                .run(Some(quote.ts_init), Some(quote.ts_init), None, true)
                .unwrap_err();
            assert_eq!(error.to_string(), timeout.to_string());
            assert_eq!(engine.kernel.clock.borrow().timestamp_ns(), time);
        }
    }

    #[cfg(feature = "streaming")]
    #[rstest]
    #[case::sealed(false)]
    #[case::seal_failure(true)]
    fn test_catalog_timeout_reset_seals_streaming_output(
        crypto_perpetual_ethusdt: CryptoPerpetual,
        #[case] fail_seal: bool,
    ) {
        use nautilus_system::config::{RotationConfig, StreamingConfig};

        let directory = tempfile::tempdir().unwrap();
        let instance_id = UUID4::new();

        let config = BacktestEngineConfig {
            instance_id: Some(instance_id),
            streaming: Some(StreamingConfig::new(
                directory.path().to_string_lossy().into_owned(),
                None,
                1_000,
                false,
                RotationConfig::NoRotation,
            )),
            bypass_logging: true,
            run_analysis: false,
            ..Default::default()
        };

        let mut engine = BacktestEngine::new(config).unwrap();
        let instrument_id = crypto_perpetual_ethusdt.id();
        let timestamp = UnixNanos::from(1_000_000_000);

        let quote = QuoteTick::new(
            instrument_id,
            Price::from("999.00"),
            Price::from("1000.00"),
            Quantity::from("1.000"),
            Quantity::from("2.000"),
            timestamp,
            timestamp,
        );

        let topic = get_quotes_topic(instrument_id);
        let quotes = directory
            .path()
            .join("backtest")
            .join(instance_id.to_string())
            .join("quotes");

        engine
            .run(Some(timestamp), Some(timestamp), None, true)
            .unwrap();
        msgbus::publish_quote(topic, &quote);
        engine.abort_catalog_read(&CatalogReadTimeout.into());

        let read_files = || {
            std::fs::read_dir(&quotes)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>()
        };

        if fail_seal {
            let [partial] = read_files().try_into().unwrap();
            let destination = partial.with_extension("");
            std::fs::create_dir(&destination).unwrap();
            let reset_error = engine.reset().unwrap_err().to_string();
            assert!(reset_error.contains("Failed to close streaming writer"));
            assert!(reset_error.ends_with("Create a new backtest engine to replay"));

            std::fs::remove_dir(&destination).unwrap();
            let retry_error = engine.reset().unwrap_err().to_string();
            let next_time = UnixNanos::from(2_000_000_000);
            let replay_error = engine
                .run(Some(next_time), Some(next_time), None, true)
                .unwrap_err()
                .to_string();

            assert_eq!(retry_error, reset_error);
            assert_eq!(replay_error, reset_error);
            assert_eq!(engine.kernel.clock.borrow().timestamp_ns(), timestamp);
            return;
        }

        engine.reset().unwrap();
        let [first] = read_files().try_into().unwrap();
        let first_bytes = std::fs::read(&first).unwrap();

        engine
            .run(Some(timestamp), Some(timestamp), None, true)
            .unwrap();
        msgbus::publish_quote(topic, &quote);
        engine.end().unwrap();

        let files = read_files();
        assert_eq!(files.len(), 2);
        assert!(
            files.iter().all(|file| {
                file.extension().and_then(std::ffi::OsStr::to_str) == Some("feather")
            })
        );
        assert_eq!(std::fs::read(first).unwrap(), first_bytes);
    }

    #[rstest]
    fn test_reset_repeats_strategy_order_ids_and_clears_gtd_alert() {
        #[derive(Debug)]
        struct GtdStrategy {
            core: StrategyCore,
            instrument_id: InstrumentId,
            order_list_ids: Rc<RefCell<Vec<OrderListId>>>,
        }

        nautilus_strategy!(GtdStrategy);

        impl DataActor for GtdStrategy {
            fn on_start(&mut self) -> anyhow::Result<()> {
                let mut ids = self.order_list_ids.borrow_mut();
                let (tif, expiry) = if ids.is_empty() {
                    (TimeInForce::Gtd, Some(3.into()))
                } else {
                    (TimeInForce::Gtc, None)
                };

                ids.push(self.order().generate_order_list_id());
                drop(ids);
                let order = self.order().limit(
                    self.instrument_id,
                    OrderSide::Buy,
                    Quantity::from("1.000"),
                    Price::from("900.00"),
                    Some(tif),
                    expiry,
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
                self.submit_order(order, None, None, None)
            }
        }

        let mut engine = create_engine();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let order_list_ids = Rc::new(RefCell::new(Vec::new()));
        engine.add_instrument(&instrument).unwrap();
        engine
            .add_strategy(GtdStrategy {
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(StrategyId::from("RESET-GTD-001")),
                    manage_gtd_expiry: true,
                    ..Default::default()
                }),
                instrument_id,
                order_list_ids: Rc::clone(&order_list_ids),
            })
            .unwrap();

        let quote = |ts| {
            Data::Quote(QuoteTick::new(
                instrument_id,
                Price::from("1000.00"),
                Price::from("1001.00"),
                Quantity::from("3.000"),
                Quantity::from("4.000"),
                UnixNanos::new(ts),
                UnixNanos::new(ts),
            ))
        };

        engine
            .add_data(vec![quote(1), quote(4)], None, true, true)
            .unwrap();

        engine
            .run(Some(1.into()), Some(2.into()), None, false)
            .unwrap();
        let id = ClientOrderId::from("O-19700101-000000-001-001-1");
        assert_eq!(
            engine.kernel.cache.borrow().order(&id).unwrap().status(),
            OrderStatus::Accepted
        );
        let strategy_id = StrategyId::from("RESET-GTD-001");
        let has_gtd_timer = || {
            try_get_actor_unchecked::<GtdStrategy>(&strategy_id.inner())
                .unwrap()
                .has_gtd_expiry_timer(&id)
        };

        assert!(has_gtd_timer());

        engine.reset().unwrap();
        assert!(!has_gtd_timer());
        engine
            .run(Some(1.into()), Some(4.into()), None, false)
            .unwrap();

        let cache = engine.kernel.cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.time_in_force(), TimeInForce::Gtc);
        assert_eq!(order.status(), OrderStatus::Accepted);
        let list_id = OrderListId::from("OL-19700101-000000-001-001-1");
        assert_eq!(*order_list_ids.borrow(), vec![list_id, list_id]);
    }

    #[rstest]
    fn test_reset_clears_component_timers_and_preserves_default_handler() {
        #[derive(Debug)]
        struct TimerActor {
            core: DataActorCore,
            received: Rc<RefCell<Vec<Ustr>>>,
        }

        nautilus_actor!(TimerActor);

        impl DataActor for TimerActor {
            fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
                self.received.borrow_mut().push(event.name);
                Ok(())
            }
        }

        let mut engine = create_engine();
        let received = Rc::new(RefCell::new(Vec::new()));
        engine
            .add_actor(TimerActor {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(ActorId::from("ResetTimerActor")),
                    ..Default::default()
                }),
                received: Rc::clone(&received),
            })
            .unwrap();

        let clock = engine.kernel.trader.borrow().get_component_clocks()[0].clone();
        clock
            .borrow_mut()
            .set_time_alert_ns("old", 3.into(), None, None)
            .unwrap();
        engine
            .run(Some(1.into()), Some(2.into()), None, false)
            .unwrap();
        assert_eq!(clock.borrow().timer_names(), vec!["old"]);

        engine.reset().unwrap();
        clock
            .borrow_mut()
            .set_time_alert_ns("new", 4.into(), None, None)
            .unwrap();
        engine
            .run(Some(1.into()), Some(5.into()), None, false)
            .unwrap();

        assert_eq!(*received.borrow(), vec![Ustr::from("new")]);
    }

    #[rstest]
    fn test_reset_clears_kernel_named_callbacks_and_start_time() {
        let mut engine = create_engine();
        let clock = engine.kernel.clock.clone();
        let callback = TimeEventCallback::from(|_: TimeEvent| {});
        clock
            .borrow_mut()
            .set_time_alert_ns("previous-run", 3.into(), Some(callback), None)
            .unwrap();
        engine
            .run(Some(1.into()), Some(2.into()), None, false)
            .unwrap();
        assert_eq!(engine.kernel.ts_started(), Some(1.into()));

        engine.reset().unwrap();

        assert_eq!(engine.kernel.ts_started(), None);
        assert_eq!(clock.borrow().timestamp_ns(), UnixNanos::default());
        let error = clock
            .borrow_mut()
            .set_time_alert_ns("previous-run", 3.into(), None, None)
            .unwrap_err();
        assert!(error.to_string().contains("No callbacks provided"));
    }

    #[rstest]
    fn test_reset_clears_strategy_contingent_quantity() {
        let mut engine = create_engine();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let strategy_id = StrategyId::from("RESET-OTO-001");
        let trader_id = engine.trader_id();
        let child_id = ClientOrderId::from("RESET-CHILD");
        let account_id = AccountId::from("BINANCE-001");
        engine.add_instrument(&instrument).unwrap();
        engine
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                manage_contingent_orders: true,
                ..Default::default()
            }))
            .unwrap();

        let child_order = || {
            let mut child = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(child_id)
                .side(OrderSide::Sell)
                .price(Price::from("1100.00"))
                .quantity(Quantity::from("2.000"))
                .build();
            child
                .apply(TestOrderEventStubs::submitted(&child, account_id))
                .unwrap();
            let venue_id = VenueOrderId::from("RESET-VENUE-CHILD");
            child
                .apply(TestOrderEventStubs::accepted(&child, account_id, venue_id))
                .unwrap();
            child
        };

        let publish = |event| {
            let topic = get_event_order_topic(strategy_id);
            msgbus::publish_order_event(topic, &event);
        };

        let cached_status = |engine: &BacktestEngine| {
            engine
                .kernel
                .cache
                .borrow()
                .order(&child_id)
                .unwrap()
                .status()
        };

        let start = Some(UnixNanos::new(1));
        engine.run(start, start, None, true).unwrap();
        let mut parent = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("RESET-PARENT"))
            .side(OrderSide::Buy)
            .price(Price::from("1000.00"))
            .quantity(Quantity::from("2.000"))
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![child_id])
            .build();
        parent
            .apply(TestOrderEventStubs::submitted(&parent, account_id))
            .unwrap();
        let venue_id = VenueOrderId::from("RESET-VENUE-PARENT");
        parent
            .apply(TestOrderEventStubs::accepted(&parent, account_id, venue_id))
            .unwrap();
        let fill = OrderFilledTestBuilder::new(&parent, &instrument)
            .last_qty(Quantity::from("1.000"))
            .without_position_id()
            .build();
        parent.apply(fill.clone()).unwrap();

        let cache = Rc::clone(&engine.kernel.cache);
        cache
            .borrow_mut()
            .add_order(parent, None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .add_order(child_order(), None, None, false)
            .unwrap();
        publish(fill);
        assert_eq!(cached_status(&engine), OrderStatus::PendingUpdate);

        // Keep the first run's quantity change pending
        clear_command_queues();
        engine.reset().unwrap();
        engine.run(start, start, None, true).unwrap();

        let child = child_order();
        let updated = OrderUpdatedSpec::builder()
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(child_id)
            .maybe_venue_order_id(child.venue_order_id())
            .account_id(account_id)
            .quantity(child.quantity())
            .maybe_price(child.price())
            .build();
        cache
            .borrow_mut()
            .add_order(child, None, None, false)
            .unwrap();
        publish(OrderEventAny::Updated(updated));

        assert_eq!(cached_status(&engine), OrderStatus::Accepted);
    }

    fn run_strategy_for_reset(manage_stop: bool) -> (BacktestEngine, StrategyId) {
        let (mut engine, strategy_id) = create_engine_with_strategy(manage_stop);
        engine
            .run(Some(1.into()), Some(2.into()), None, manage_stop)
            .unwrap();

        if manage_stop {
            engine
                .kernel
                .trader
                .borrow_mut()
                .stop_strategy(&strategy_id)
                .unwrap();
            assert!(
                try_get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
                    .unwrap()
                    .is_exiting()
            );
        }

        (engine, strategy_id)
    }

    #[rstest]
    #[case::stopped(false, ComponentState::Stopped)]
    #[case::managed_stop_pending(true, ComponentState::Running)]
    fn test_reset_can_retry_after_factory_borrow(
        #[case] manage_stop: bool,
        #[case] initial_state: ComponentState,
    ) {
        let (mut engine, strategy_id) = run_strategy_for_reset(manage_stop);
        let factory = try_get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
            .unwrap()
            .order_factory_rc();
        factory.borrow_mut().set_client_order_id_count(7);

        let borrowed = factory.borrow();
        let error = engine.reset().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Cannot reset strategy order factory")
        );
        assert_eq!(borrowed.client_order_id_count(), 7);
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            initial_state
        );
        drop(borrowed);

        engine.reset().unwrap();
        assert_eq!(factory.borrow().client_order_id_count(), 0);
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Ready
        );
    }

    #[rstest]
    fn test_reset_rejects_component_borrow_in_lifecycle_hook() {
        #[derive(Debug)]
        struct ResetStrategy {
            core: StrategyCore,
            engine: Weak<RefCell<BacktestEngine>>,
        }

        nautilus_strategy!(ResetStrategy);

        impl DataActor for ResetStrategy {
            fn on_reset(&mut self) -> anyhow::Result<()> {
                self.engine.upgrade().unwrap().borrow_mut().reset()
            }
        }

        let engine = Rc::new(RefCell::new(create_engine()));
        let strategy_id = StrategyId::from("RESET-BORROW-001");
        engine
            .borrow_mut()
            .add_strategy(ResetStrategy {
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(strategy_id),
                    ..Default::default()
                }),
                engine: Rc::downgrade(&engine),
            })
            .unwrap();

        let error = reset_component(&strategy_id.inner()).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Component 'RESET-BORROW-001' is already mutably borrowed"
        );
    }

    #[rstest]
    #[case::kernel(true, "Cannot reset kernel clock")]
    #[case::strategy(false, "Cannot reset clock for MANAGED-STOP-001")]
    fn test_reset_can_retry_after_clock_borrow(
        #[case] kernel_clock: bool,
        #[case] error_context: &str,
    ) {
        let (mut engine, strategy_id) = run_strategy_for_reset(true);
        let clock = if kernel_clock {
            engine.kernel.clock.clone()
        } else {
            engine.kernel.trader.borrow().get_component_clocks()[0].clone()
        };

        let borrowed = clock.borrow_mut();

        let error = engine.reset().unwrap_err();

        assert!(error.to_string().contains(error_context));
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Running
        );
        drop(borrowed);

        engine.reset().unwrap();
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Ready
        );
    }

    #[rstest]
    fn test_reset_rewinds_externally_registered_strategy() {
        let mut engine = create_engine();
        let strategy_id = StrategyId::from("RESET-EXTERNAL-001");

        let mut strategy = TestStrategy::new(StrategyConfig {
            strategy_id: Some(strategy_id),
            manage_gtd_expiry: true,
            ..Default::default()
        });

        let external_clock = VirtualClock::new();
        external_clock.set_time(2.into());
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(external_clock));
        let callback = TimeEventCallback::from(|_: TimeEvent| {});
        clock
            .borrow_mut()
            .register_default_handler(callback.clone());
        let mut trader = engine.kernel.trader.borrow_mut();
        trader
            .prepare_strategy_for_registration(&mut strategy)
            .unwrap();
        strategy
            .strategy_core_mut()
            .register(
                engine.trader_id(),
                clock.clone(),
                engine.kernel.cache.clone(),
                engine.kernel.portfolio.clone(),
            )
            .unwrap();
        strategy.initialize().unwrap();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(engine.trader_id())
            .strategy_id(strategy_id)
            .instrument_id(crypto_perpetual_ethusdt().id())
            .client_order_id(ClientOrderId::from("RESET-EXTERNAL-GTD"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("900.00"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(3.into())
            .build();
        strategy.set_gtd_expiry(&order).unwrap();

        let factory = strategy.order_factory_rc();
        register_component_actor(strategy);
        trader
            .add_strategy_id_with_subscriptions::<TestStrategy>(strategy_id)
            .unwrap();
        assert!(trader.get_component_clocks().is_empty());
        drop(trader);

        clock
            .borrow_mut()
            .set_time_alert_ns("external-alert", 4.into(), Some(callback), None)
            .unwrap();

        let start = Some(UnixNanos::new(1));
        engine.run(start, start, None, false).unwrap();
        assert_eq!(factory.borrow().client_order_id_count(), 1);
        assert_eq!(
            clock.borrow().timer_names(),
            vec!["GTD-EXPIRY:RESET-EXTERNAL-GTD", "external-alert"],
        );

        engine.reset().unwrap();

        assert_eq!(factory.borrow().client_order_id_count(), 0);
        assert_eq!(clock.borrow().timer_names(), vec!["external-alert"]);
        assert_eq!(
            clock.borrow().next_time_ns("external-alert"),
            Some(4.into())
        );
        assert_eq!(clock.borrow().timestamp_ns(), UnixNanos::new(2));
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Ready
        );
    }

    #[rstest]
    fn test_standalone_strategy_reset_preserves_order_sequences() {
        let (mut engine, strategy_id) = create_engine_with_strategy(false);
        engine
            .run(Some(1.into()), Some(2.into()), None, false)
            .unwrap();
        let factory = try_get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
            .unwrap()
            .order_factory_rc();
        factory.borrow_mut().set_client_order_id_count(7);
        factory.borrow_mut().set_order_list_id_count(9);

        reset_component(&strategy_id.inner()).unwrap();

        let factory = factory.borrow();
        assert_eq!(factory.client_order_id_count(), 7);
        assert_eq!(factory.order_list_id_count(), 9);
    }

    #[rstest]
    fn test_reset_repeats_native_algorithm_spawn_ids() {
        #[derive(Debug)]
        struct SpawnAlgorithm {
            core: ExecutionAlgorithmCore,
            ids: Rc<RefCell<Vec<ClientOrderId>>>,
            reset_probe_id: ClientOrderId,
        }

        impl DataActor for SpawnAlgorithm {
            fn on_reset(&mut self) -> anyhow::Result<()> {
                let sequence = self.core.spawn_sequence(&self.reset_probe_id);
                anyhow::ensure!(
                    sequence == Some(1),
                    "Expected first probe spawn, found {sequence:?}"
                );
                Ok(())
            }
        }

        nautilus_execution_algorithm!(SpawnAlgorithm, {
            fn on_order(&mut self, mut order: OrderAny) -> anyhow::Result<()> {
                let child = self.spawn_market(
                    &mut order,
                    Quantity::from("1.000"),
                    TimeInForce::Gtc,
                    false,
                    None,
                    false,
                )?;
                self.ids.borrow_mut().push(child.client_order_id());
                Ok(())
            }
        });

        #[derive(Debug)]
        struct AlgorithmStrategy {
            core: StrategyCore,
            instrument_id: InstrumentId,
            algorithm_id: ExecAlgorithmId,
            primary_id: ClientOrderId,
            reset_probe_id: ClientOrderId,
        }

        nautilus_strategy!(AlgorithmStrategy);

        impl DataActor for AlgorithmStrategy {
            fn on_start(&mut self) -> anyhow::Result<()> {
                self.subscribe_quotes(self.instrument_id, None, None);
                Ok(())
            }

            fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
                let order = self.order().market(
                    self.instrument_id,
                    OrderSide::Buy,
                    Quantity::from("1.000"),
                    None,
                    None,
                    None,
                    Some(self.algorithm_id),
                    None,
                    None,
                    Some(self.primary_id),
                );
                self.submit_order(order, None, None, None)
            }

            fn on_reset(&mut self) -> anyhow::Result<()> {
                let entry = ActorEntry::<SpawnAlgorithm>::find(&self.algorithm_id.inner()).unwrap();
                entry.step(|algo| {
                    let sequence = algo.core.spawn_sequence(&self.primary_id);
                    anyhow::ensure!(
                        sequence.is_none(),
                        "Found a stale spawn sequence: {sequence:?}"
                    );
                    let _ = algo.core.spawn_client_order_id(&self.reset_probe_id);
                    Ok(())
                })??;

                Ok(())
            }
        }

        let primary_id = ClientOrderId::from("RESET-PRIMARY");
        let reset_probe_id = ClientOrderId::from("RESET-PROBE");
        let mut engine = create_engine();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        engine.add_instrument(&instrument).unwrap();
        let ids = Rc::new(RefCell::new(Vec::new()));
        let algorithm_id = ExecAlgorithmId::from("ResetSpawn");
        engine
            .add_exec_algorithm(SpawnAlgorithm {
                core: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                    exec_algorithm_id: Some(algorithm_id),
                    ..Default::default()
                }),
                ids: Rc::clone(&ids),
                reset_probe_id,
            })
            .unwrap();

        engine
            .add_strategy(AlgorithmStrategy {
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(StrategyId::from("RESET-ALGO-001")),
                    ..Default::default()
                }),
                instrument_id: instrument.id(),
                algorithm_id,
                primary_id,
                reset_probe_id,
            })
            .unwrap();

        let quote = QuoteTick::new(
            instrument.id(),
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("3.000"),
            Quantity::from("4.000"),
            1.into(),
            1.into(),
        );

        engine
            .add_data(vec![Data::Quote(quote)], None, true, true)
            .unwrap();

        engine.run(None, None, None, false).unwrap();
        engine.reset().unwrap();
        engine.run(None, None, None, false).unwrap();

        assert_eq!(
            *ids.borrow(),
            vec![ClientOrderId::from("RESET-PRIMARY-E1"); 2]
        );
    }

    #[rstest]
    fn test_reset_removes_replay_instruments_and_retains_registrations() {
        let mut engine = create_engine();
        let configured = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        engine.add_instrument(&configured).unwrap();

        let mut replayed = crypto_perpetual_ethusdt();
        replayed.id = InstrumentId::from("REPLAY-ONLY.BINANCE");
        let replayed_id = replayed.id;
        let replayed = InstrumentAny::CryptoPerpetual(replayed);

        let quote = QuoteTick::new(
            replayed_id,
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("3.000"),
            Quantity::from("4.000"),
            1.into(),
            1.into(),
        );

        engine
            .add_data(
                vec![
                    Data::Instrument(Box::new(replayed.clone())),
                    Data::Quote(quote),
                ],
                None,
                false,
                true,
            )
            .unwrap();
        engine.run(None, None, None, true).unwrap();
        let venue = Rc::clone(&engine.venues[&replayed_id.venue]);
        assert!(venue.borrow().get_matching_engine(&replayed_id).is_some());
        assert!(
            engine
                .kernel
                .cache
                .borrow()
                .instrument(&replayed_id)
                .is_some()
        );

        let mut streaming = crypto_perpetual_ethusdt();
        streaming.id = InstrumentId::from("STREAMING.BINANCE");
        let streaming = InstrumentAny::CryptoPerpetual(streaming);
        engine.add_instrument(&streaming).unwrap();

        engine.reset().unwrap();

        assert!(
            engine
                .kernel
                .cache
                .borrow()
                .instrument(&replayed_id)
                .is_none()
        );
        assert!(venue.borrow().get_matching_engine(&replayed_id).is_none());
        assert!(!venue.borrow().is_instrument_registered(&replayed).unwrap());

        engine.add_instrument(&replayed).unwrap();
        assert!(venue.borrow().get_matching_engine(&replayed_id).is_some());

        let cache = engine.kernel.cache.borrow();
        let venue = venue.borrow();

        for instrument in [&configured, &streaming, &replayed] {
            assert!(venue.is_instrument_registered(instrument).unwrap());
            assert!(
                cache
                    .instrument(&instrument.id())
                    .unwrap()
                    .same_definition(instrument)
            );
        }
    }

    #[rstest]
    fn test_reset_restores_cached_instrument_without_replay_matcher() {
        let mut engine = create_engine();
        let mut revised = crypto_perpetual_ethusdt();
        let id = revised.id;
        let starting = InstrumentAny::CryptoPerpetual(revised.clone());
        let cache = engine.kernel.cache();
        cache.borrow_mut().add_instrument(starting.clone()).unwrap();
        let venue = Rc::clone(&engine.venues[&id.venue]);
        assert!(venue.borrow().get_matching_engine(&id).is_none());

        revised.max_quantity = Some(Quantity::from("1.000"));
        revised.ts_event = 1.into();
        revised.ts_init = 1.into();
        let revised = InstrumentAny::CryptoPerpetual(revised);

        let quote = QuoteTick::new(
            id,
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("3.000"),
            Quantity::from("4.000"),
            2.into(),
            2.into(),
        );

        engine
            .add_data(
                vec![
                    Data::Instrument(Box::new(revised.clone())),
                    Data::Quote(quote),
                ],
                None,
                true,
                true,
            )
            .unwrap();
        engine.run(None, None, None, false).unwrap();
        assert!(venue.borrow().is_instrument_registered(&revised).unwrap());

        engine.reset().unwrap();

        assert!(venue.borrow().get_matching_engine(&id).is_none());
        assert!(!venue.borrow().is_instrument_registered(&starting).unwrap());

        {
            let cache = cache.borrow();
            let restored = cache.instrument(&id).unwrap();
            assert!(restored.same_definition(&starting));
            assert_eq!(restored.ts_event(), starting.ts_event());
            assert_eq!(
                Instrument::ts_init(restored),
                Instrument::ts_init(&starting)
            );
        }

        engine.add_instrument(&starting).unwrap();
        let venue = venue.borrow();
        assert!(venue.is_instrument_registered(&starting).unwrap());
        assert_eq!(venue.get_matching_engine(&id).unwrap().raw_id, 1);
    }

    #[rstest]
    #[case::enum_handle(true)]
    #[case::concrete_handle(false)]
    fn test_reset_restarts_seeded_fill_model(#[case] enum_handle: bool) {
        let mut engine = create_engine();
        let model = DefaultFillModel::new(0.5, 0.5, Some(42)).unwrap();
        let mut handle = if enum_handle {
            FillModelAny::Default(model).into()
        } else {
            FillModelHandle::new(model)
        };

        engine.change_fill_model(Venue::from("BINANCE"), handle.clone());
        let start = Some(UnixNanos::new(1));
        engine.run(start, start, None, false).unwrap();

        let expected = [
            false, false, false, true, true, true, false, false, true, true, false, false,
        ];

        let outcome = std::array::from_fn::<_, 12, _>(|_| handle.is_slipped().unwrap());
        assert_eq!(outcome, expected);

        engine.reset().unwrap();

        let outcome = std::array::from_fn::<_, 12, _>(|_| handle.is_slipped().unwrap());
        assert_eq!(outcome, expected);
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_reset_rewinds_python_strategy_before_hook() {
        Python::initialize();

        let mut engine = create_engine();

        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals
                .set_item("Strategy", py.get_type::<PyStrategy>())
                .unwrap();
            py.run(
                c_str!(
                    r"
class ResetStrategy(Strategy):
    def on_start(self):
        self.order_factory.generate_client_order_id()
        self.order_factory.generate_order_list_id()

    def on_reset(self):
        factory = self.order_factory
        self.counts_at_reset = (
            factory.get_client_order_id_count(),
            factory.get_order_list_id_count(),
        )
        factory.generate_client_order_id()

config = type('Config', (), {'strategy_id': 'RESET-PY-001'})()
instance = ResetStrategy(config)
"
                ),
                Some(&globals),
                None,
            )
            .unwrap();
            let instance = globals.get_item("instance").unwrap().unwrap();
            PyBacktestEngine::add_python_strategy(&mut engine, &instance.clone().unbind()).unwrap();

            let start = Some(UnixNanos::new(1));
            engine.run(start, start, None, false).unwrap();
            engine.reset().unwrap();

            let counts = instance
                .getattr("counts_at_reset")
                .unwrap()
                .extract::<(usize, usize)>()
                .unwrap();
            assert_eq!(counts, (0, 0));
            let factory = instance.getattr("order_factory").unwrap();
            let count = factory
                .call_method0("get_client_order_id_count")
                .unwrap()
                .extract::<usize>()
                .unwrap();
            assert_eq!(count, 1);
        });
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_reset_preserves_custom_python_fill_model_state() {
        Python::initialize();
        let mut engine = create_engine();

        Python::attach(|py| {
            let model = py
                .eval(
                    c_str!(
                        r"type('CustomFillModel', (), {
                            'calls': [],
                            'is_limit_filled': lambda self: True,
                            'is_slipped': lambda self: self.calls.append('slip') or False,
                            'reset': lambda self: self.calls.clear(),
                        })()"
                    ),
                    None,
                    None,
                )
                .unwrap();
            let mut handle = pyobject_to_fill_model_handle(&model).unwrap();
            engine.change_fill_model(Venue::from("BINANCE"), handle.clone());
            let start = Some(UnixNanos::new(1));
            engine.run(start, start, None, false).unwrap();
            assert!(!handle.is_slipped().unwrap());

            engine.reset().unwrap();
            assert!(!handle.is_slipped().unwrap());

            let calls = model
                .getattr("calls")
                .unwrap()
                .extract::<Vec<String>>()
                .unwrap();
            assert_eq!(calls, vec!["slip", "slip"]);
        });
    }

    #[rstest]
    fn test_reset_preserves_error_from_end() {
        let mut engine = create_engine();
        engine.run(None, None, None, true).unwrap();
        engine
            .fail_funding::<()>("prior funding failure".to_string())
            .unwrap_err();

        let e = engine.reset().unwrap_err();

        assert_eq!(e.to_string(), "prior funding failure");
        assert_eq!(engine.funding_error, None);
        assert_eq!(engine.run_id, None);
        assert_eq!(engine.iteration, 0);
        assert_eq!(engine.kernel.trader.borrow().state(), ComponentState::Ready);
        engine.run(None, None, None, false).unwrap();
    }

    #[derive(Debug)]
    struct ResetFailureActor {
        core: DataActorCore,
    }

    nautilus_actor!(ResetFailureActor);

    impl DataActor for ResetFailureActor {
        fn on_reset(&mut self) -> anyhow::Result<()> {
            anyhow::bail!("synthetic reset failure");
        }
    }

    #[rstest]
    fn test_route_data_to_exchange_instrument_status(crypto_perpetual_ethusdt: CryptoPerpetual) {
        let mut engine = create_engine();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
        let instrument_id = instrument.id();
        engine.add_instrument(&instrument).unwrap();

        let status = InstrumentStatus::new(
            instrument_id,
            MarketStatusAction::Close,
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
            None,
            None,
            None,
            None,
        );

        BacktestEngine::route_data_to_exchange(
            &engine.venues,
            &mut engine.has_book_processed,
            &engine.kernel.clock,
            DataRef::InstrumentStatus(&status),
        )
        .unwrap();

        let exchange = engine.venues.get(&instrument_id.venue).unwrap().borrow();
        let market_status = exchange
            .get_matching_engine(&instrument_id)
            .unwrap()
            .market_status;
        assert_eq!(market_status, MarketStatus::Closed);
    }
}
