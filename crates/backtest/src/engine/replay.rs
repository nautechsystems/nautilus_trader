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

//! Chronological data replay, timer advancement, and venue settlement for [`BacktestEngine`].

#[cfg(feature = "streaming")]
use std::time::{Duration, Instant};
use std::{
    cell::{OnceCell, RefCell},
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    rc::{Rc, Weak},
    sync::Arc,
};

use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
#[cfg(feature = "streaming")]
use nautilus_common::runner::drain_data_cmd_queue_with;
use nautilus_common::{
    actor::{self, CallbackDispatchError, QueuedCallbackScope},
    clock::{Clock, VirtualClock},
    enums::ComponentState,
    logging::{
        logging_clock_set_realtime_mode, logging_clock_set_static_mode,
        logging_clock_set_static_time,
    },
    msgbus::{self, MessagingSwitchboard},
    runner::{
        SyncDataCommandSender, SyncTradingCommandSender, data_cmd_queue_is_empty,
        drain_data_cmd_queue, drain_trading_cmd_queue, replace_data_cmd_sender,
        replace_exec_cmd_sender, trading_cmd_queue_is_empty,
    },
    timer::{TimeEvent, TimeEventCallback, TimeEventHandler},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, time::nanos_since_unix_epoch};
use nautilus_model::{
    data::{DataRef, HasTsInit},
    enums::{BarIntervalType, BookType, PriceType},
    identifiers::{InstrumentId, Venue},
    instruments::Instrument,
};
#[cfg(feature = "streaming")]
use nautilus_persistence::catalog::worker::CatalogReadTimeout;
use nautilus_portfolio::portfolio::is_snapshot_timer;
use nautilus_trading::strategy::MarketExitStopErrors;

#[cfg(feature = "streaming")]
use super::ReplayMode;
use super::{
    BacktestEngine, ClockSnapshot, InitialInstrument, TerminalRunError, is_catalog_read_timeout,
};
use crate::{
    accumulator::TimeEventAccumulator,
    exchange::{SettlementScope, SimulatedExchange},
};

const CALLBACK_DRAIN_BUDGET: usize = 1024;
#[cfg(feature = "streaming")]
const CATALOG_READ_TIMEOUT: Duration = Duration::from_secs(120);

impl BacktestEngine {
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

    pub(super) fn with_queued_callbacks(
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
            } else if callback_error.is_some() || self.requires_abort(&e) {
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
        self.run_finished = None;
        self.backtest_start = Some(start_ns);
        self.backtest_end = None;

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

    pub(super) fn snapshot_instruments(&self) -> AHashMap<InstrumentId, InitialInstrument> {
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
            // Errors handled by run's outer abort path abort there once
            if actor::callback_failure().is_none()
                && !is_catalog_read_timeout(&e)
                && !self.requires_abort(&e)
            {
                self.abort_run();
            }

            return Err(e);
        }

        self.drain_startup_data_commands()?;

        let trader_state = self.kernel.trader.borrow().state();
        if trader_state != ComponentState::Running {
            let state_err = anyhow::anyhow!(
                "Trader expected RUNNING after startup callbacks, was {trader_state}"
            );

            if actor::callback_failure().is_none() {
                self.abort_run();
            }

            if let Err(stop_err) = self.kernel.stop_trader_after_start_failure() {
                anyhow::bail!(
                    "{state_err}; failed to stop active components after aborted startup: \
                     {stop_err:#}"
                );
            }

            return Err(state_err);
        }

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

        let first_ns = self.data_iterator.peek().map(|data| data.ts_init());

        // Complete subscriptions opened at a roll without settling orders before the first row.
        if self.iteration == 0 && first_ns != Some(start_ns) {
            self.accumulate_time_events(start_ns);

            let handlers = self.accumulator.take_at(start_ns, |handler| {
                self.kernel
                    .data_engine
                    .borrow()
                    .is_initial_continuous_future_roll(handler)
            });

            self.run_pre_data_handlers(handlers)?;
        }

        self.last_ns = first_ns.map_or(start_ns, |ts| ts.saturating_sub(DurationNanos::new(1)));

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

            self.replay_data_row(ts_init, ran_pre_data_timers)?;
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
    ) -> anyhow::Result<()> {
        let settlement_scope = {
            let mut data = self.data_iterator.peek().expect("replay row exists");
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
            let (timer_scope, settlement_scope) = if ran_pre_data_timers {
                (SettlementScope::All, SettlementScope::All)
            } else {
                (SettlementScope::Data(None), settlement_scope)
            };

            self.flush_accumulator_events(prev_last_ns, timer_scope)?;
            self.finalize_timestamp(prev_last_ns, settlement_scope)?;
        }

        Ok(())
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
            | DataRef::MarkPrice(_)
            | DataRef::FundingRate(_)
            | DataRef::InstrumentStatus(_)
            | DataRef::InstrumentClose(_) => SettlementScope::Data(Some(data.instrument_id())),
            DataRef::Instrument(_)
            | DataRef::IndexPrice(_)
            | DataRef::OptionGreeks(_)
            | DataRef::Custom(_) => SettlementScope::Data(None),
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
            || is_defi(data)
        {
            return Ok(());
        }

        let venue = data.instrument_id().venue;

        let Some(exchange) = venues.get(&venue) else {
            log::warn!("No exchange found for venue {venue}, data not routed");
            return Ok(());
        };

        let mut exchange_ref = exchange.borrow_mut();
        match data {
            DataRef::BookDelta(delta) => exchange_ref.process_order_book_delta(*delta)?,
            DataRef::BookDeltas(deltas) => exchange_ref.process_order_book_deltas(deltas)?,
            DataRef::BookDepth(depth) => exchange_ref.process_order_book_depth(depth)?,
            DataRef::Quote(quote) => exchange_ref.process_quote_tick(quote)?,
            DataRef::Trade(trade) => exchange_ref.process_trade_tick(trade)?,
            DataRef::Bar(bar) => exchange_ref.process_bar(*bar)?,
            DataRef::MarkPrice(mark) => exchange_ref.process_mark_price(mark)?,
            DataRef::FundingRate(funding) => {
                let settlement_ns =
                    exchange_ref.process_funding_rate_deferred(*funding, data.ts_init())?;
                Self::schedule_funding_settlement_if_required(clock, venue, settlement_ns);
            }
            DataRef::InstrumentStatus(status) => exchange_ref.process_instrument_status(*status)?,
            DataRef::InstrumentClose(close) => {
                exchange_ref.process_instrument_close_deferred(*close)?;
                drop(exchange_ref);

                // A physical option can trade on a different venue from its underlying
                for (other, exchange) in venues {
                    if *other != venue {
                        exchange.borrow_mut().process_futures_close(*close)?;
                    }
                }
            }
            DataRef::Instrument(_)
            | DataRef::IndexPrice(_)
            | DataRef::OptionGreeks(_)
            | DataRef::Custom(_) => unreachable!("filtered before exchange routing"),
            #[cfg(feature = "defi")]
            DataRef::Defi(_) => unreachable!("filtered before exchange routing"),
            #[cfg(not(feature = "defi"))]
            #[allow(
                unreachable_patterns,
                reason = "DeFi variants can exist without this crate's defi feature"
            )]
            _ => unreachable!("filtered before exchange routing"),
        }

        if data.is_order_book_data() {
            has_book_processed.insert(data.instrument_id());
        }

        Ok(())
    }

    fn check_exchange_errors(&self) -> anyhow::Result<()> {
        for exchange in self.venues.values() {
            exchange.borrow().check_callback_error()?;
        }

        Ok(())
    }

    pub(super) fn check_balance_error(&self) -> anyhow::Result<()> {
        if let Some(error) = self.kernel.portfolio.borrow().balance_error() {
            anyhow::bail!("{error}");
        }

        Ok(())
    }

    fn advance_time_impl(&mut self, ts_now: UnixNanos) -> anyhow::Result<()> {
        self.accumulate_time_events(ts_now);

        // Process events with ts_event < ts_now
        let ts_before = ts_now.saturating_sub(DurationNanos::new(1));

        while let Some(ts_event) = self
            .accumulator
            .peek_next_time()
            .filter(|ts_event| *ts_event <= ts_before)
        {
            let settlement_scope =
                self.run_timer_handlers_at(ts_event, SettlementScope::Data(None))?;

            if !self.kernel.is_shutdown_requested() {
                self.finalize_timestamp(ts_event, settlement_scope)?;
            }

            // On a mid-drain shutdown, anchor state at the firing timer's ts so
            // post-run settlement and backtest_end reflect the graceful stop
            if self.kernel.is_shutdown_requested() {
                self.accumulator.clear();
                self.last_ns = ts_event;
                return Ok(());
            }

            self.accumulate_time_events(ts_now);
        }

        self.last_ns = ts_now;
        Self::set_all_clocks_time(&self.collect_all_clocks(), ts_now);
        logging_clock_set_static_time(ts_now.as_u64());

        Ok(())
    }

    pub(super) fn flush_accumulator_events(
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
            if !self.kernel.is_shutdown_requested() {
                self.finalize_timestamp(ts_event, settlement_scope)?;
            }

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

        self.run_pre_data_handlers(handlers)
    }

    fn run_pre_data_handlers(&mut self, handlers: Vec<TimeEventHandler>) -> anyhow::Result<bool> {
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

            if !is_snapshot_timer(handler.event.name.as_str())
                && !self
                    .kernel
                    .data_engine
                    .borrow()
                    .is_initial_continuous_future_roll(&handler)
            {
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

    pub(super) fn finalize_timestamp(
        &mut self,
        ts_now: UnixNanos,
        mut settlement_scope: SettlementScope,
    ) -> anyhow::Result<()> {
        for exchange in self.venues.values() {
            exchange.borrow_mut().retry_option_exercises(ts_now);
        }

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

    pub(super) fn settle_expired_option_variations(&self, ts_now: UnixNanos) -> anyhow::Result<()> {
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

    pub(super) fn settle_funding_rates(&mut self, ts_now: UnixNanos) -> anyhow::Result<bool> {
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

        for (venue, exchange) in &self.venues {
            let boundary = exchange.borrow().next_funding_boundary();
            Self::schedule_funding_settlement_if_required(&self.kernel.clock, *venue, boundary);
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

    pub(super) fn set_instrument_expiration_timer(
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

    pub(super) fn instrument_expiration_timer_name(
        venue: Venue,
        expiration_ns: UnixNanos,
    ) -> String {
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

    pub(super) fn collect_all_clocks(&self) -> ClockSnapshot {
        ClockSnapshot {
            clock: self.kernel.clock.clone(),
            components: self.kernel.trader.borrow().get_component_clocks_snapshot(),
        }
    }

    pub(super) fn max_inflight_command_ts(&self) -> Option<UnixNanos> {
        self.venues
            .values()
            .filter_map(|v| v.borrow().max_inflight_command_ts())
            .max()
    }

    pub(super) fn next_inflight_command_ts(&self) -> Option<UnixNanos> {
        self.venues
            .values()
            .filter_map(|v| v.borrow().next_inflight_command_ts())
            .min()
    }

    pub(super) fn settle_venues(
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
    pub(super) fn drain_callbacks() -> Result<(), CallbackDispatchError> {
        while actor::drain_callbacks(CALLBACK_DRAIN_BUDGET)? {}
        Ok(())
    }

    pub(super) fn drain_command_queues(&self) -> anyhow::Result<()> {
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
    pub(super) fn cancel_catalog_reads(&mut self) {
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

    pub(super) fn next_timer_time<'a>(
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

    pub(super) fn advance_clock_handlers(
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

    pub(super) fn set_all_clocks_time(clocks: &ClockSnapshot, time_ns: UnixNanos) {
        for clock in clocks.iter() {
            let mut clock_ref = clock.borrow_mut();
            let test_clock = clock_ref
                .as_any_mut()
                .downcast_mut::<VirtualClock>()
                .expect("BacktestEngine requires VirtualClock");
            test_clock.set_time(time_ns);
        }
    }
}

pub(super) fn is_defi(data: DataRef<'_>) -> bool {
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

pub(super) fn is_index_reference(data: DataRef<'_>) -> bool {
    matches!(data, DataRef::IndexPrice(_))
        || matches!(data, DataRef::Bar(bar) if bar.bar_type.spec().price_type == PriceType::Index)
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    #[cfg(feature = "defi")]
    use nautilus_common::msgbus::stubs::get_typed_into_message_saving_handler;
    use nautilus_common::{
        actor::{self, CallbackDispatchError, registry::register_actor},
        component::Component,
        messages::{
            data::{DataCommand, UnsubscribeCommand, UnsubscribeQuotes},
            execution::{
                BatchModifyOrders, ModifyOrder, QueryAccount, SubmitOrder, TradingCommand,
            },
        },
        msgbus::{
            self, TypedHandler, TypedIntoHandler,
            switchboard::{get_event_order_topic, get_quotes_topic},
        },
        runner::{
            DataCommandSender, SyncDataCommandSender, SyncTradingCommandSender,
            TradingCommandMessage, TradingCommandSender, clear_command_queues,
            data_cmd_queue_is_empty, trading_cmd_queue_is_empty,
        },
        timer::TimeEventCallback,
    };
    use nautilus_core::{DurationNanos, UUID4, UnixNanos};
    use nautilus_execution::{
        engine::stubs::StubExecutionClient,
        models::{
            fee::{FeeModelAny, MakerTakerFeeModel},
            latency::{LatencyModelHandle, StaticLatencyModel},
        },
    };
    #[cfg(feature = "defi")]
    use nautilus_model::{
        accounts::{AccountAny, MarginAccount},
        events::AccountState,
        identifiers::PositionId,
        orders::stubs::OrderFilledTestBuilder,
        position::Position,
        types::{AccountBalance, MarginBalance},
    };
    use nautilus_model::{
        data::{
            Bar, BarSpecification, BarType, Data, IndexPriceUpdate, InstrumentClose,
            InstrumentStatus, QuoteTick,
        },
        enums::{
            AccountType, AggregationSource, BarAggregation, BookType, InstrumentCloseType,
            LiquiditySide, MarketStatus, MarketStatusAction, OmsType, OrderSide, OrderStatus,
            OrderType, PositionSide, PriceType, TimeInForce,
        },
        events::OrderEventAny,
        identifiers::{AccountId, ClientId, ClientOrderId, StrategyId, TraderId, Venue},
        instruments::{
            CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt,
        },
        orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Money, Price, Quantity},
    };
    use rstest::rstest;

    use super::*;
    use crate::{
        config::{BacktestEngineConfig, SimulatedVenueConfig},
        engine::{
            fixtures::*,
            tests::{
                create_engine, create_engine_with_message_queue, create_engine_with_replay_store,
                create_immediate_engine, create_submit_order_command,
                engine_with_quoted_instrument, replay_binary_option, send_execution_command,
            },
        },
        modules::SimulationModuleHandle,
    };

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
    fn test_end_reports_latched_callback_failure_after_funding_abort_without_restopping() {
        let mut engine = create_engine();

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
        engine
            .run(Some(UnixNanos::new(1)), Some(UnixNanos::new(2)), None, true)
            .unwrap();
        let _ = engine.fail_funding::<()>("prior funding failure".to_string());
        let first_error = engine.end().unwrap_err();
        assert_eq!(first_error.to_string(), "prior funding failure");
        assert_eq!(stub.stop_count(), 1);

        latch_publication_failure();
        let callback_error = engine.end().unwrap_err();
        assert_eq!(
            callback_error.downcast_ref::<CallbackDispatchError>(),
            Some(&CallbackDispatchError::PublicationUnwound)
        );
        assert_eq!(actor::callback_failure(), None);
        assert_eq!(stub.stop_count(), 1);

        let retry_error = engine.end().unwrap_err();
        assert_eq!(retry_error.to_string(), "prior funding failure");
        assert_eq!(stub.stop_count(), 1);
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

    const TURN_COMMAND_ENDPOINT: &str = "TurnCommand.execute";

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

    fn send_turn_command() {
        let command = TradingCommand::QueryAccount(QueryAccount::new(
            TraderId::from("TRADER-001"),
            None,
            AccountId::from("BINANCE-001"),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ));
        let message = TradingCommandMessage::new(TURN_COMMAND_ENDPOINT.into(), command);
        SyncTradingCommandSender.execute(message);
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
}
