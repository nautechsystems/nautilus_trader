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

//! Run termination, abort, reset, and disposal lifecycle for [`BacktestEngine`].

use nautilus_common::{
    actor::{self, CallbackDispatchError},
    clock::Clock,
    component::{Component, component_state, stop_component},
    enums::ComponentState,
    logging::{logging_clock_set_realtime_mode, logging_clock_set_static_time},
    runner::clear_command_queues,
    timer::TimeEventHandler,
};
use nautilus_core::{DurationNanos, UnixNanos, time::nanos_since_unix_epoch};
use nautilus_model::{
    identifiers::{ComponentId, StrategyId},
    instruments::Instrument,
};
use nautilus_system::trader::Trader;
use nautilus_trading::strategy::MarketExitStopErrors;

use super::{BacktestEngine, TerminalRunError, is_catalog_read_timeout};
use crate::{
    accumulator::compare_time_handlers,
    exchange::{SettlementScope, SimulatedExchange},
};

impl BacktestEngine {
    pub(super) fn abort_run(&mut self) {
        self.force_stop = true;
        self.accumulator.clear();
        let failed_before_stop = actor::callback_failure().is_some();
        self.abort_trader();

        if !failed_before_stop && let Some(failure) = actor::callback_failure() {
            log::error!("Callback dispatch failed while aborting backtest: {failure}");
        }

        let already_finished = self.run_finished.is_some();
        if !already_finished {
            self.kernel.data_engine.borrow_mut().stop();
            self.kernel.risk_engine.borrow_mut().stop();
            self.kernel.exec_engine.borrow_mut().stop();
        }

        self.discard_run_work();

        if matches!(self.terminal_error, Some(TerminalRunError::Liquidation(_)))
            && let Err(e) = self.kernel.close_streaming_writer()
        {
            log::error!("Failed to seal streaming output after liquidation error: {e}");
        }

        if !already_finished {
            self.run_finished = Some(UnixNanos::from(nanos_since_unix_epoch()));
            self.backtest_end = Some(self.kernel.clock.borrow().timestamp_ns());
        }

        logging_clock_set_realtime_mode();
    }

    fn abort_trader(&mut self) {
        let shutdown = self.kernel.begin_trader_shutdown();
        if let Err(e) = self.kernel.finish_trader_shutdown(shutdown, false) {
            log::error!("Failed to stop trader while aborting backtest: {e:#}");
        }
    }

    pub(super) fn abort_catalog_read(&mut self, error: &anyhow::Error) {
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
    pub(super) fn discard_run_work(&mut self) {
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

    pub(super) fn finish_run(&mut self) -> anyhow::Result<()> {
        if let Some(error) = &self.terminal_error {
            anyhow::bail!("{error}");
        }

        self.end_impl().map_err(|e| {
            if is_catalog_read_timeout(&e) {
                self.abort_catalog_read(&e);
                e
            } else if self.requires_abort(&e) {
                self.abort_run();
                e
            } else {
                self.settle_error_callbacks(e)
            }
        })
    }

    pub(super) fn requires_abort(&self, error: &anyhow::Error) -> bool {
        error.is::<CallbackDispatchError>()
            || self.funding_error.is_some()
            || self.terminal_error.is_some()
            || self.kernel.portfolio.borrow().balance_error().is_some()
            || self
                .venues
                .values()
                .any(|exchange| exchange.borrow().has_callback_error())
    }

    fn settle_error_callbacks(&mut self, error: anyhow::Error) -> anyhow::Error {
        if let Err(dispatch_error) = Self::drain_callbacks() {
            self.abort_run();
            let message = format!("Callback dispatch failed: {dispatch_error}; {error:#}");
            return error.context(message);
        }

        error
    }

    pub(super) fn settle_replay_error(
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
        let already_finished = self.run_finished.is_some();
        if !already_finished {
            self.kernel.data_engine.borrow_mut().stop();
            self.kernel.risk_engine.borrow_mut().stop();
            self.kernel.exec_engine.borrow_mut().stop();
        }

        let streaming_result = self.kernel.close_streaming_writer();

        if !already_finished {
            self.run_finished = Some(UnixNanos::from(nanos_since_unix_epoch()));
            self.backtest_end = Some(self.kernel.clock.borrow().timestamp_ns());
        }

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

            self.flush_accumulator_events(flush_ts, SettlementScope::Data(None))?;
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

        let trader_reset = Trader::reset_backtest_with_callbacks(&self.kernel.trader);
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

    pub(super) fn retain_starting_instruments(&self, exchange: &mut SimulatedExchange) {
        if let Some(instruments) = &self.initial_instruments {
            exchange.retain_instruments(|id| {
                instruments
                    .get(id)
                    .is_some_and(|instrument| instrument.venue_registered)
            });
        }
    }

    pub(super) fn restore_starting_instruments(&mut self) -> anyhow::Result<()> {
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
        let residual_result = Trader::stop_components_with_callbacks(&self.kernel.trader);
        stop_result.and(residual_result)
    }

    /// Clear all actors from the engine's internal trader.
    ///
    /// # Errors
    ///
    /// Returns an error if any actor fails to dispose.
    pub fn clear_actors(&mut self) -> anyhow::Result<()> {
        Trader::clear_actors_with_callbacks(&self.kernel.trader)
    }

    /// Clear all trading strategies from the engine's internal trader.
    ///
    /// # Errors
    ///
    /// Returns an error if any strategy fails to dispose.
    pub fn clear_strategies(&mut self) -> anyhow::Result<()> {
        Trader::clear_strategies_with_callbacks(&self.kernel.trader)
    }

    /// Clear all execution algorithms from the engine's internal trader.
    ///
    /// # Errors
    ///
    /// Returns an error if any execution algorithm fails to dispose.
    pub fn clear_exec_algorithms(&mut self) -> anyhow::Result<()> {
        Trader::clear_exec_algorithms_with_callbacks(&self.kernel.trader)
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
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use indexmap::IndexMap;
    #[cfg(feature = "streaming")]
    use nautilus_common::msgbus::switchboard::get_quotes_topic;
    use nautilus_common::{
        actor::{
            self, CallbackDispatchError, DataActor, DataActorCore, data_actor::DataActorConfig,
            registry::register_actor,
        },
        component::component_state,
        enums::ComponentState,
        msgbus::{self, TypedHandler, switchboard::get_event_order_topic},
        nautilus_actor,
    };
    #[cfg(feature = "streaming")]
    use nautilus_core::UUID4;
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        data::{Data, QuoteTick},
        events::OrderEventAny,
        identifiers::{ActorId, StrategyId},
        instruments::{CryptoPerpetual, InstrumentAny, stubs::crypto_perpetual_ethusdt},
        types::{Price, Quantity},
    };
    #[cfg(feature = "streaming")]
    use nautilus_persistence::catalog::worker::CatalogReadTimeout;
    use nautilus_testkit::{cache::TestCacheDatabaseControl, components::StateActor};
    use nautilus_trading::{
        nautilus_strategy,
        strategy::{config::StrategyConfig, core::StrategyCore},
    };
    use rstest::rstest;

    use super::*;
    #[cfg(feature = "streaming")]
    use crate::config::BacktestEngineConfig;
    use crate::{
        engine::{
            fixtures::*,
            tests::{create_engine, create_engine_with_modules},
        },
        modules::SimulationModuleHandle,
    };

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
}
