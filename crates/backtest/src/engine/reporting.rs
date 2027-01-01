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

//! Result projection, canonical summaries, and run logging for [`BacktestEngine`].

use ahash::AHashMap;
use nautilus_analysis::{PortfolioStatistics, analyzer::PortfolioAnalyzer};
use nautilus_common::{cache::Cache, enums::LogColor, log_info};
use nautilus_core::{
    UUID4, UnixNanos, datetime::unix_nanos_to_iso8601, string::formatting::Separable,
};
use nautilus_model::{
    accounts::{Account, AccountAny},
    identifiers::Venue,
};
use nautilus_system::config::NautilusKernelConfig;

use super::BacktestEngine;
use crate::result::{
    BacktestResult, CanonicalBacktestResult, CanonicalBacktestState, CanonicalDiagnostic,
    CanonicalDiagnosticCode, CanonicalRunOutcome,
};

const SKIPPED_PRECISION_MISMATCH: &str = "execution.skipped_precision_mismatch";
const SHUTDOWN_REASON: &str = "shutdown.reason";

impl BacktestEngine {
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
        let counts = self.result_counts(&cache);
        let summary = self.build_result_summary(&cache, counts);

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
            total_events: counts.events,
            total_orders: counts.orders,
            total_positions: counts.positions + counts.position_snapshots,
            summary,
            stats_pnls: stats.pnls,
            stats_returns: stats.returns,
            stats_general: stats.general,
            returns_series: stats.returns_series,
        }
    }

    fn result_counts(&self, cache: &Cache) -> ResultCounts {
        ResultCounts {
            events: event_count_as_usize(self.kernel.exec_engine.borrow().event_count()),
            orders: cache.orders(None, None, None, None, None).len(),
            positions: cache.positions(None, None, None, None, None).len(),
            position_snapshots: cache.position_snapshots(None, None).len(),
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

        let balance_error = portfolio.balance_error().is_some();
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

        let statistics = PortfolioStatistics {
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

    #[rustfmt::skip]
    pub(super) fn log_pre_run(&self) {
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
    pub(super) fn log_run(&self) {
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
    pub(super) fn log_post_run(&self) -> anyhow::Result<()> {
        // Held through analysis so custom statistics cannot mutate the cache
        let cache = self.kernel.cache.borrow();
        let counts = self.result_counts(&cache);

        let config_id = self.run_config_id.as_deref().unwrap_or("None");
        let id = format_optional_uuid(self.run_id.as_ref());
        let started = format_optional_nanos(self.run_started);
        let finished = format_optional_nanos(self.run_finished);
        let elapsed = format_optional_duration(self.run_started, self.run_finished);
        let bt_start = format_optional_nanos(self.backtest_start);
        let bt_end = format_optional_nanos(self.backtest_end);
        let bt_range = format_optional_duration(self.backtest_start, self.backtest_end);
        let iterations = self.iteration.separate_with_underscores();
        let events = counts.events.separate_with_underscores();
        let num_orders = counts.orders.separate_with_underscores();
        let num_positions =
            (counts.positions + counts.position_snapshots).separate_with_underscores();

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
}

#[derive(Clone, Copy, Debug)]
struct ResultCounts {
    events: usize,
    orders: usize,
    positions: usize,
    position_snapshots: usize,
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

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use rstest::rstest;

    use super::*;
    use crate::engine::tests::create_engine;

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
}
