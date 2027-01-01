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

//! The core `BacktestEngine` for backtesting on historical data.
//!
//! Streaming backtests settle worker-backed catalog reads before dispatching the next data
//! command or advancing simulated time. The backtest runner sets one wall-clock deadline per
//! command and waits for worker replies on synchronous channels. The data engine processes each
//! reply synchronously and defers paging until the runner checks the deadline.

mod lifecycle;
mod replay;
mod reporting;

#[cfg(test)]
#[path = "../../tests/common/engine.rs"]
mod fixtures;

use std::{
    any::Any,
    cell::{Cell, RefCell},
    fmt::{Debug, Display},
    rc::Rc,
};

use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use nautilus_common::{
    actor::{DataActor, DataActorNative},
    clients::ExecutionClient,
    clock::Clock,
    component::Component,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_data::client::DataClientAdapter;
use nautilus_execution::models::fill::FillModelHandle;
use nautilus_model::{
    data::{Data, DataBatch, DataRef, HasTsInit},
    enums::{AccountType, AggregationSource},
    identifiers::{AccountId, ClientId, InstrumentId, TraderId, Venue},
    instruments::{Instrument, InstrumentAny},
};
#[cfg(feature = "streaming")]
use nautilus_persistence::catalog::worker::CatalogReadTimeout;
use nautilus_system::{config::NautilusKernelConfig, kernel::NautilusKernel, trader::Trader};
use nautilus_trading::{
    ExecutionAlgorithm, ExecutionAlgorithmNative,
    strategy::{Strategy, StrategyNative},
};

use self::replay::{is_defi, is_index_reference};
#[cfg(test)]
use crate::modules::{
    AccountAdjustmentOutcome, ExchangeContext, SimulationModule, SimulationModuleResult,
};
use crate::{
    accumulator::TimeEventAccumulator,
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    data_client::BacktestDataClient,
    data_iterator::BacktestDataIterator,
    exchange::SimulatedExchange,
    execution_client::BacktestExecutionClient,
};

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
        kernel
            .data_engine
            .borrow_mut()
            .enable_backtest_continuous_future_rolls();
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
        // `routing` flows to the exec client, so capture it before the config
        // is consumed by the exchange constructor.
        let venue = config.venue;
        if self.venues.contains_key(&venue) {
            anyhow::bail!("Venue {venue} is already registered");
        }

        let routing = Some(config.routing);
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
        Trader::add_actor_with_callbacks(&self.kernel.trader, actor)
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
        Trader::add_strategy_with_callbacks(&self.kernel.trader, strategy)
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
        Trader::add_exec_algorithm_with_callbacks(&self.kernel.trader, exec_algorithm)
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
        self.data_iterator = BacktestDataIterator::new();
        self.replay_metadata = ReplayDataMetadata::default();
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

    /// Registers a data client for the given `client_id` if one does not already exist.
    pub fn add_data_client_if_not_exists(&mut self, client_id: ClientId) {
        self.register_data_client_if_not_exists(client_id, None);
    }

    /// Registers a market data client for the given `venue` if one does not already exist.
    pub fn add_market_data_client_if_not_exists(&mut self, venue: Venue) {
        let client_id = ClientId::from(venue.as_str());
        self.register_data_client_if_not_exists(client_id, Some(venue));
    }

    fn register_data_client_if_not_exists(
        &self,
        client_id: ClientId,
        routing_venue: Option<Venue>,
    ) {
        let is_registered = self
            .kernel
            .data_engine
            .borrow()
            .registered_clients()
            .contains(&client_id);

        if is_registered {
            return;
        }

        let venue = routing_venue.unwrap_or_else(|| Venue::from(client_id.as_str()));
        let backtest_client = BacktestDataClient::new(client_id, venue);

        let data_client_adapter = DataClientAdapter::new(
            client_id,
            routing_venue,
            false,
            false,
            Box::new(backtest_client),
        );

        self.kernel
            .data_engine
            .borrow_mut()
            .register_client(data_client_adapter, routing_venue);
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

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use nautilus_common::{
        actor::{CallbackDispatchError, DataActor, DataActorCore, data_actor::DataActorConfig},
        cache::Cache,
        enums::Environment,
        messages::execution::{CancelAllOrders, SubmitOrder, TradingCommand},
        msgbus::{self, MessagingSwitchboard, TypedHandler},
        nautilus_actor,
        timer::{TimeEvent, TimeEventCallback},
    };
    use nautilus_core::DurationNanos;
    #[cfg(feature = "streaming")]
    use nautilus_execution::matching_engine::config::OrderPriorityResetPolicy;
    use nautilus_execution::{
        engine::{ExecutionEngine, SnapshotAnchorer, stubs::StubExecutionClient},
        models::{
            fee::{FeeModelAny, MakerTakerFeeModel},
            latency::{LatencyModelHandle, StaticLatencyModel},
        },
    };
    #[cfg(feature = "streaming")]
    use nautilus_model::data::stubs::quote_ethusdt_binance;
    use nautilus_model::{
        data::{Data, IndexPriceUpdate, InstrumentStatus, QuoteTick},
        enums::{
            AccountType, BookType, ContingencyType, MarketStatus, MarketStatusAction, OmsType,
            OrderSide, OrderStatus, OrderType, TriggerType,
        },
        events::OrderEventAny,
        identifiers::{AccountId, ActorId, ClientId, ClientOrderId, StrategyId, TraderId, Venue},
        instruments::{
            BinaryOption, CryptoPerpetual, Instrument, InstrumentAny,
            stubs::{binary_option, crypto_perpetual_ethusdt},
        },
        orders::{Order, OrderAny, OrderTestBuilder, stubs::OrderFilledTestBuilder},
        position::Position,
        types::{Currency, Money, Price, Quantity},
    };
    use nautilus_system::{KernelEventStore, RegisteredComponents};
    use nautilus_trading::{
        nautilus_strategy,
        strategy::{config::StrategyConfig, core::StrategyCore},
    };
    #[cfg(feature = "python")]
    use pyo3::{prelude::*, types::PyDict};
    use rstest::*;
    #[cfg(feature = "python")]
    use rust_decimal::Decimal;

    use super::{fixtures::*, *};
    use crate::modules::SimulationModuleHandle;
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

    pub(super) fn send_execution_command(command: TradingCommand) {
        let endpoint = MessagingSwitchboard::exec_engine_execute();
        msgbus::send_trading_command(endpoint, command);
    }

    pub(super) fn create_engine() -> BacktestEngine {
        create_engine_with_modules(Vec::new())
    }

    pub(super) fn create_engine_with_modules(
        modules: Vec<SimulationModuleHandle>,
    ) -> BacktestEngine {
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

    pub(super) fn create_immediate_engine(instrument: &CryptoPerpetual) -> BacktestEngine {
        create_engine_with_message_queue(instrument, false)
    }

    pub(super) fn create_engine_with_message_queue(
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

    // Returns an engine with `instrument` registered and a quote in its book
    pub(super) fn engine_with_quoted_instrument(instrument: &InstrumentAny) -> BacktestEngine {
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

    pub(super) fn replay_binary_option(expiration_ns: u64, price_increment: &str) -> BinaryOption {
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

    pub(super) fn create_engine_with_replay_store(fail_restore: bool) -> BacktestEngine {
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

    pub(super) fn create_submit_order_command(order: &OrderAny) -> SubmitOrder {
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
            None, // causation_id
        )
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
    fn test_end_timer_exchange_callback_error_stops_clients_once() {
        let mut engine = create_engine();
        let venue = Venue::from("BINANCE");

        let stub = StubExecutionClient::new(
            ClientId::from("STOP-COUNT"),
            AccountId::from("STOP-COUNT-001"),
            Venue::from("STOP-COUNT"),
            OmsType::Netting,
            None,
        );

        engine
            .kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(stub.clone()))
            .unwrap();

        let ts_start = UnixNanos::new(1);
        let ts_end = UnixNanos::new(2);
        engine
            .run(Some(ts_start), Some(ts_end), None, true)
            .unwrap();
        assert_eq!(stub.stop_count(), 0);

        engine.venues[&venue]
            .borrow_mut()
            .set_latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::MAX,
            )));

        let exec_engine = Rc::clone(&engine.kernel.exec_engine);
        let callback = TimeEventCallback::RustLocal(Rc::new(move |event: TimeEvent| {
            exec_engine
                .borrow()
                .execute(TradingCommand::CancelAllOrders(CancelAllOrders::new(
                    TraderId::from("TRADER-001"),
                    None,
                    StrategyId::from("LATENCY-001"),
                    InstrumentId::from("ETHUSDT-PERP.BINANCE"),
                    None,
                    UUID4::new(),
                    event.ts_event,
                    None,
                    None,
                    None,
                )));
        }));

        engine
            .kernel
            .clock
            .borrow_mut()
            .set_time_alert_ns("end-timer-latency-error", ts_end, Some(callback), None)
            .unwrap();

        let error = engine.end().unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Latency arrival timestamp exceeds u64 nanoseconds"),
            "unexpected error: {error:#}"
        );
        assert!(engine.kernel.trader.borrow().is_stopped());
        assert_eq!(stub.stop_count(), 1);

        let retry_run = engine.run(None, None, None, false).unwrap_err();
        let retry_end = engine.end().unwrap_err();
        assert_eq!(retry_run.to_string(), error.to_string());
        assert_eq!(retry_end.to_string(), error.to_string());
        assert_eq!(stub.stop_count(), 1);
    }

    #[derive(Debug)]
    struct StartLatencyFailureActor {
        core: DataActorCore,
        exec_engine: Rc<RefCell<ExecutionEngine>>,
    }

    nautilus_actor!(StartLatencyFailureActor);

    impl DataActor for StartLatencyFailureActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.exec_engine
                .borrow()
                .execute(TradingCommand::CancelAllOrders(CancelAllOrders::new(
                    TraderId::from("TRADER-001"),
                    None,
                    StrategyId::from("LATENCY-001"),
                    InstrumentId::from("ETHUSDT-PERP.BINANCE"),
                    None,
                    UUID4::new(),
                    UnixNanos::new(1),
                    None,
                    None,
                    None,
                )));
            anyhow::bail!("synthetic start failure");
        }
    }

    #[rstest]
    fn test_start_trader_exchange_callback_error_stops_clients_once() {
        let mut engine = create_engine();
        let venue = Venue::from("BINANCE");

        let stub = StubExecutionClient::new(
            ClientId::from("STOP-COUNT"),
            AccountId::from("STOP-COUNT-001"),
            Venue::from("STOP-COUNT"),
            OmsType::Netting,
            None,
        );

        engine
            .kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(stub.clone()))
            .unwrap();
        engine.venues[&venue]
            .borrow_mut()
            .set_latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::MAX,
            )));

        let actor = StartLatencyFailureActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::from("START-LATENCY-001")),
                ..Default::default()
            }),
            exec_engine: Rc::clone(&engine.kernel.exec_engine),
        };

        engine.add_actor(actor).unwrap();

        let error = engine
            .run(
                Some(UnixNanos::new(1)),
                Some(UnixNanos::new(2)),
                None,
                false,
            )
            .unwrap_err();

        assert!(
            error.to_string().contains("synthetic start failure"),
            "unexpected error: {error:#}"
        );
        assert!(engine.kernel.trader.borrow().is_stopped());
        assert_eq!(stub.stop_count(), 1);

        let retry_run = engine.run(None, None, None, false).unwrap_err();
        let retry_end = engine.end().unwrap_err();
        assert!(
            retry_run
                .to_string()
                .contains("Latency arrival timestamp exceeds u64 nanoseconds"),
            "unexpected error: {retry_run:#}"
        );
        assert_eq!(retry_end.to_string(), retry_run.to_string());
        assert_eq!(stub.stop_count(), 1);
    }

    #[rstest]
    fn test_retry_run_after_pre_entry_callback_failure_aborts_cleanly() {
        let mut engine = create_engine();
        let venue = Venue::from("BINANCE");

        let stub = StubExecutionClient::new(
            ClientId::from("STOP-COUNT"),
            AccountId::from("STOP-COUNT-001"),
            Venue::from("STOP-COUNT"),
            OmsType::Netting,
            None,
        );

        engine
            .kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(stub.clone()))
            .unwrap();

        latch_publication_failure();
        let first_error = engine
            .run(Some(UnixNanos::new(1)), Some(UnixNanos::new(2)), None, true)
            .unwrap_err();
        assert_eq!(
            first_error.downcast_ref::<CallbackDispatchError>(),
            Some(&CallbackDispatchError::PublicationUnwound)
        );
        assert_eq!(engine.run_id, None);
        assert_eq!(stub.stop_count(), 1);

        engine.venues[&venue]
            .borrow_mut()
            .set_latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::MAX,
            )));

        let actor = StartLatencyFailureActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::from("RETRY-START-LATENCY-001")),
                ..Default::default()
            }),
            exec_engine: Rc::clone(&engine.kernel.exec_engine),
        };

        engine.add_actor(actor).unwrap();

        let second_error = engine
            .run(
                Some(UnixNanos::new(1)),
                Some(UnixNanos::new(2)),
                None,
                false,
            )
            .unwrap_err();
        assert!(
            second_error.to_string().contains("synthetic start failure"),
            "unexpected error: {second_error:#}"
        );
        assert!(engine.kernel.trader.borrow().is_stopped());
        let client_id = engine.exec_clients[0].client_id();
        assert!(
            !engine
                .kernel
                .exec_engine
                .borrow()
                .get_client(&client_id)
                .unwrap()
                .is_connected()
        );
        assert_eq!(stub.stop_count(), 2);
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
                    let order = self
                        .order()
                        .limit()
                        .instrument_id(instrument_id)
                        .order_side(OrderSide::Buy)
                        .quantity(quantity)
                        .price(price)
                        .call();
                    self.target = Some(order.client_order_id());
                    self.submit_order(order, None, None, None)
                }
                DeferredAcceptance::Released => {
                    let order = self
                        .order()
                        .stop_limit()
                        .instrument_id(instrument_id)
                        .order_side(OrderSide::Buy)
                        .quantity(quantity)
                        .price(price)
                        .trigger_price(Price::from("1002.00"))
                        .emulation_trigger(TriggerType::Default)
                        .call();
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
        let mut engine = create_engine_with_message_queue(&crypto_perpetual_ethusdt, false);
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
}
