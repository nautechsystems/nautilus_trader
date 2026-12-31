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

//! Execution reconciliation and state tracking for live hosts.
//!
//! [`ExecutionManager`] owns activity windows, retry state, fill identities, and cache-dependent
//! decisions. It prepares queries and events, validates reports, and verifies applied fills.
//! External-order registration updates the cache and publishes its initialization notification.
//!
//! The manager requests reports for individual checks and applies mass-status events to the engine.
//! The live node owns recurring tasks, deadlines, and continuous event dispatch. Preparation snapshots
//! retain activity revisions so decisions can be rechecked after requests or event callbacks.
//! Activity revision counters are retained for the manager's lifetime so an older snapshot cannot
//! mistake a reset counter for unchanged activity.

use std::{
    cell::{Ref, RefCell},
    fmt::Debug,
    rc::Rc,
    sync::LazyLock,
    time::Duration,
};

use anyhow::Context;
use indexmap::{IndexMap, IndexSet};
#[cfg(feature = "node")]
use nautilus_common::messages::ExecutionEvent;
use nautilus_common::{
    cache::{Cache, refs::PositionRef},
    clients::{DEFAULT_POSITION_RECONCILIATION_TOLERANCE, ExecutionClient},
    clock::Clock,
    config::ConfigResult,
    enums::{LogColor, LogLevel},
    live::dst,
    log_info,
    messages::{
        ExecutionReport,
        execution::{
            QueryOrder, TradingCommand,
            report::{
                GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
                GeneratePositionStatusReports,
            },
        },
    },
    msgbus::{self, MessagingSwitchboard, switchboard},
};
use nautilus_core::{
    DurationNanos, UUID4, UnixNanos, correctness::CorrectnessResult, datetime::mins_to_secs,
};
use nautilus_execution::{
    engine::{
        ExecutionEngine, ReportReconciler,
        settlement::{
            option_expiration, option_is_settled, position_settlement_applied,
            position_settlement_expiration,
        },
    },
    reconciliation::{
        RECONCILIATION_ORDER_TAG, ReconciliationResult as AdjustedReports, SnapshotFills,
        bound_inverse_reconciliation_price, calculate_reconciliation_price,
        create_inferred_fill_for_qty, create_reconciliation_rejected,
        create_reconciliation_triggered, fill_precedes_snapshot_reconciled_position,
        generate_external_order_status_events_with_commission,
        generate_reconciliation_order_pre_fill_events,
        generate_reconciliation_order_snapshot_events_with_commission,
        inferred_fill_price_and_liquidity, initialize_external_order_price,
        inverse_reconciliation_price_ceiling, is_synthetic_position_fill, log_inferred_fills,
        mark_lifecycle_replacement_fill, position_prices_match, preserve_order_amendment,
        process_mass_status_for_reconciliation,
        process_mass_status_for_reconciliation_without_synthetic_reports,
        reconcile_order_report_with_commission, report_confirms_venue_acceptance,
        should_reconciliation_update, terminal_filled_reconciliation_update,
    },
};
use nautilus_model::{
    enums::{AvgPxReconciliation, OmsType, OrderSide, OrderStatus},
    events::{OrderEventAny, OrderFilled, OrderInitialized, OrderUpdated},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId,
        TraderId, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{INFLIGHT_TIMEOUT_REASON, Order, OrderAny, TRIGGERABLE_ORDER_TYPES},
    position::{Position, PositionFillVoid, PositionReplayEvent},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{Money, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

#[cfg(feature = "node")]
pub(crate) use super::reconciliation::collect_targeted_order_reports;
pub(crate) use super::reconciliation::{
    OpenOrderReconciliationResult, OpenOrderReportCheck, SourcedOrderStatusReport,
    TargetedOrderQuery, TargetedOrderReportResult, request_targeted_order_reports,
    resolve_position_report_client_coverage,
};
pub use super::{
    config::ExecutionManagerConfig,
    reconciliation::{
        ExternalOrderMetadata, InflightCheckResult, InstrumentAccountKey, PositionFillReportPlan,
        PositionFillReportPreparation, PositionFillReportQuery, PositionReportCheck,
        ReconciliationResult, ReportClientCoverage,
    },
};
use super::{
    recency::RecencyMap,
    reconciliation::{
        FillKey, InflightCheck, PositionQuantityComparison, PositionReconciliationState,
        PositionReportShape, ReconciliationFillQueue, RetainedFillState,
        create_orphan_fill_order_report, create_position_reconciliation_report,
        create_reconciliation_canceled, create_reconciliation_command_rejections,
        create_reconciliation_filled_update, distinct_position_reports, fill_report_key,
        has_active_inferred_fill, is_exact_order_match, order_fill_key,
        order_report_has_missing_fills, position_avg_px, position_crosses_zero,
        position_qty_aggregates, report_client, resolve_incremental_fill_commission,
        resolve_inferred_fill_commission, responsible_client_ids, should_project_fill,
        sort_reconciliation_events, weighted_entry_px,
    },
    submission::{SubmissionRecoveryExhausted, SubmissionRecoveryPolicy, SubmissionRecoverySource},
};
use crate::dispatch::drain_callback_batch;

/// Tag for orders originating from venue (external orders).
static TAG_VENUE: LazyLock<Ustr> = LazyLock::new(|| Ustr::from("VENUE"));

/// Tag for orders generated by reconciliation logic (synthetic orders).
static TAG_RECONCILIATION: LazyLock<Ustr> = LazyLock::new(|| Ustr::from(RECONCILIATION_ORDER_TAG));

const LOG_SAMPLES_MAX: usize = 5;

#[derive(Clone, Debug)]
struct SubmissionRecoveryState {
    trader_id: TraderId,
    client_id: Option<ClientId>,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    exhausted: bool,
    venue_confirmed: bool,
}

/// Manager for execution state.
///
/// The `ExecutionManager` handles:
/// - Startup reconciliation to align state on system start.
/// - Continuous reconciliation of inflight orders.
/// - External order discovery and claiming.
/// - Fill report processing and validation.
/// - Purging of old orders, positions, and account events.
///
/// # Thread safety
///
/// The manager shares its clock and cache through `Rc<RefCell<_>>` and stays on one thread.
/// Hosts must release cache and engine borrows before dispatching callbacks that may reenter them.
#[derive(Clone)]
pub struct ExecutionManager {
    clock: Rc<RefCell<dyn Clock>>,
    cache: Rc<RefCell<Cache>>,
    config: ExecutionManagerConfig,

    order_activity: RecencyMap<ClientOrderId>,
    order_inflight_checks: IndexMap<ClientOrderId, InflightCheck>,
    submissions: IndexMap<ClientOrderId, SubmissionRecoveryState>,
    submission_exhaustions: Vec<SubmissionRecoveryExhausted>,
    submission_retention: IndexMap<ClientId, AccountId>,
    order_query_recency: RecencyMap<ClientOrderId>,
    order_query_pending: IndexSet<ClientOrderId>,
    order_recon_retries: IndexMap<ClientOrderId, u32>,
    order_coverage_unresolved: IndexSet<ClientOrderId>,
    order_coverage_warnings: IndexSet<ClientOrderId>,
    order_lookback_warnings: IndexSet<ClientOrderId>,

    fills_snapshot: SnapshotFills,
    fills_processed: RecencyMap<FillKey>,
    fills_recent: RecencyMap<FillKey>,
    fills_unapplied: RecencyMap<FillKey>,

    position_activity: RecencyMap<InstrumentAccountKey>,
    position_activity_revisions: IndexMap<InstrumentAccountKey, u64>,
    position_recon: IndexMap<InstrumentAccountKey, PositionReconciliationState>,
    position_recon_tolerances: IndexMap<AccountId, Decimal>,
}

impl Debug for ExecutionManager {
    #[rustfmt::skip]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ExecutionManager))
            .field("clock", &self.clock)
            .field("cache", &self.cache)
            .field("config", &self.config)
            .field("order_activity", &self.order_activity)
            .field("order_inflight_checks", &self.order_inflight_checks)
            .field("submissions", &self.submissions)
            .field("submission_exhaustions", &self.submission_exhaustions)
            .field("submission_retention", &self.submission_retention)
            .field("order_query_recency", &self.order_query_recency)
            .field("order_query_pending", &self.order_query_pending)
            .field("order_recon_retries", &self.order_recon_retries)
            .field("order_coverage_unresolved", &self.order_coverage_unresolved)
            .field("order_coverage_warnings", &self.order_coverage_warnings)
            .field("order_lookback_warnings", &self.order_lookback_warnings)
            .field("fills_snapshot", &self.fills_snapshot)
            .field("fills_processed", &self.fills_processed)
            .field("fills_recent", &self.fills_recent)
            .field("fills_unapplied", &self.fills_unapplied)
            .field("position_activity", &self.position_activity)
            .field("position_activity_revisions", &self.position_activity_revisions)
            .field("position_recon", &self.position_recon)
            .field("position_recon_tolerances", &self.position_recon_tolerances)
            .finish()
    }
}

impl ExecutionManager {
    /// Creates a new [`ExecutionManager`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if `config` fails validation.
    pub fn new(
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
        config: ExecutionManagerConfig,
    ) -> ConfigResult<Self> {
        config.validate()?;

        Ok(Self {
            clock,
            cache,
            config,
            order_activity: RecencyMap::default(),
            order_inflight_checks: IndexMap::new(),
            submissions: IndexMap::new(),
            submission_exhaustions: Vec::new(),
            submission_retention: IndexMap::new(),
            order_query_recency: RecencyMap::default(),
            order_query_pending: IndexSet::new(),
            order_recon_retries: IndexMap::new(),
            order_coverage_unresolved: IndexSet::new(),
            order_coverage_warnings: IndexSet::new(),
            order_lookback_warnings: IndexSet::new(),
            fills_snapshot: SnapshotFills::default(),
            fills_processed: RecencyMap::default(),
            fills_recent: RecencyMap::default(),
            fills_unapplied: RecencyMap::default(),
            position_activity: RecencyMap::default(),
            position_activity_revisions: IndexMap::new(),
            position_recon: IndexMap::new(),
            position_recon_tolerances: IndexMap::new(),
        })
    }

    #[cfg(feature = "node")]
    pub(crate) fn dispatch_exec_event(
        &mut self,
        event: ExecutionEvent,
        engine: &RefCell<ExecutionEngine>,
    ) {
        match event {
            ExecutionEvent::Report(report) if !self.fills_snapshot.is_empty() => {
                self.reconcile_execution_report(&report, engine);
            }
            ExecutionEvent::Order(ref event)
                if !self.fills_snapshot.is_empty()
                    && matches!(event, OrderEventAny::Filled(fill) if fill.reconciliation) =>
            {
                // Capture successful fills on publication so replay sees the resolved position ID.
                if !self.process_order_event(event, engine) {
                    msgbus::dispatch_tap_send(MessagingSwitchboard::exec_engine_process(), event);
                }
            }
            event => crate::runner::AsyncRunner::handle_exec_event(event),
        }
    }

    /// Reconciles a streamed report against this manager's startup snapshot.
    pub fn reconcile_execution_report(
        &mut self,
        report: &ExecutionReport,
        engine: &RefCell<ExecutionEngine>,
    ) {
        msgbus::dispatch_tap_send(
            MessagingSwitchboard::exec_engine_reconcile_execution_report(),
            report,
        );
        ReportReconciler::with_snapshot(&mut engine.borrow_mut(), &mut self.fills_snapshot)
            .reconcile(report);
    }

    /// Returns whether the engine applied and published the event using the manager's snapshot.
    pub fn process_order_event(
        &mut self,
        event: &OrderEventAny,
        engine: &RefCell<ExecutionEngine>,
    ) -> bool {
        ReportReconciler::with_snapshot(&mut engine.borrow_mut(), &mut self.fills_snapshot)
            .process(event)
    }

    /// Returns the execution manager configuration.
    pub(crate) const fn config(&self) -> &ExecutionManagerConfig {
        &self.config
    }

    /// Returns the trading clock timestamp in nanoseconds.
    pub(crate) fn timestamp_ns(&self) -> UnixNanos {
        self.clock.borrow().timestamp_ns()
    }

    /// Borrows the execution cache for reading.
    pub(crate) fn cache(&self) -> Ref<'_, Cache> {
        self.cache.borrow()
    }

    /// Registers an inflight command at dispatch, starting its recovery budget.
    ///
    /// Skips filtered orders and preserves an active submission's remaining budget.
    /// Submission identity and duplicate suppression require [`Self::register_submission`].
    pub fn register_inflight(&mut self, client_order_id: ClientOrderId, command_id: UUID4) {
        self.confirm_submission_outcome(&client_order_id);

        if self.submission_recovery_pending(client_order_id)
            && (self.order_inflight_checks.contains_key(&client_order_id)
                || self.submission_is_retained(client_order_id))
        {
            return;
        }

        if !self.has_tracked_commands(client_order_id) {
            self.start_inflight_check(client_order_id);
        }

        if let Some(check) = self.order_inflight_checks.get_mut(&client_order_id)
            && !check.command_ids.contains(&command_id)
        {
            check.command_ids.push(command_id);
        }
    }

    /// Registers a submission's identity before execution dispatch or cache insertion.
    ///
    /// With submission tracking enabled, duplicate registration preserves the current
    /// recovery budget until acknowledgement or exhaustion. After exhaustion, duplicate
    /// registration preserves the unresolved identity without restarting recovery.
    pub fn register_submission(
        &mut self,
        initialized: &OrderInitialized,
        client_id: Option<ClientId>,
    ) {
        let client_order_id = initialized.client_order_id;
        if self.submissions.contains_key(&client_order_id)
            || self.submission_retention_enabled(client_order_id, client_id)
        {
            self.confirm_submission_outcome(&client_order_id);

            if self.submissions.contains_key(&client_order_id)
                || self.submission_is_acknowledged(client_order_id)
            {
                return;
            }

            self.track_submission(initialized, client_id);
        }

        self.start_inflight_check(client_order_id);
    }

    fn start_inflight_check(&mut self, client_order_id: ClientOrderId) {
        if self
            .config
            .filtered_client_order_ids
            .contains(&client_order_id)
        {
            return;
        }

        self.order_inflight_checks.insert(
            client_order_id,
            InflightCheck {
                command_ids: Vec::new(),
                submitted_at: dst::time::Instant::now(),
                retry_count: 0,
                last_query_at: None,
            },
        );

        self.order_recon_retries.insert(client_order_id, 0);
        self.order_query_recency.remove(&client_order_id);
        self.order_activity.remove(&client_order_id);
    }

    fn has_tracked_commands(&self, client_order_id: ClientOrderId) -> bool {
        self.order_inflight_checks
            .get(&client_order_id)
            .is_some_and(|check| !check.command_ids.is_empty())
    }

    fn track_submission(&mut self, initialized: &OrderInitialized, client_id: Option<ClientId>) {
        if !self.submission_retention_enabled(initialized.client_order_id, client_id)
            || self
                .config
                .filtered_client_order_ids
                .contains(&initialized.client_order_id)
        {
            return;
        }

        self.submissions
            .entry(initialized.client_order_id)
            .or_insert(SubmissionRecoveryState {
                trader_id: initialized.trader_id,
                client_id,
                strategy_id: initialized.strategy_id,
                instrument_id: initialized.instrument_id,
                exhausted: false,
                venue_confirmed: false,
            });
    }

    fn submission_is_unacknowledged(order: &OrderAny) -> bool {
        !order.events().iter().any(|event| {
            matches!(
                event,
                OrderEventAny::Accepted(_)
                    | OrderEventAny::Triggered(_)
                    | OrderEventAny::Filled(_)
                    | OrderEventAny::FillVoided(_)
                    | OrderEventAny::Rejected(_)
                    | OrderEventAny::Denied(_)
                    | OrderEventAny::Canceled(_)
                    | OrderEventAny::Expired(_)
            ) || matches!(event, OrderEventAny::Updated(updated) if updated.venue_order_id.is_some())
        })
    }

    fn submission_is_acknowledged(&self, client_order_id: ClientOrderId) -> bool {
        self.cache
            .borrow()
            .order_ref(&client_order_id)
            .is_some_and(|order| !Self::submission_is_unacknowledged(&order))
    }

    fn submission_recovery_pending(&self, client_order_id: ClientOrderId) -> bool {
        self.submissions
            .get(&client_order_id)
            .is_some_and(|submission| !submission.venue_confirmed)
            && !self.submission_is_acknowledged(client_order_id)
    }

    /// Returns retained submissions which still lack a native outcome or venue confirmation.
    ///
    /// Only the node's shutdown path reads this, so it is gated with its callers: without the
    /// `node` feature the method has none, and a dependent crate that leaves the feature off would
    /// see it as dead code.
    #[cfg(feature = "node")]
    pub(crate) fn unresolved_submission_ids(&self) -> Vec<ClientOrderId> {
        self.submissions
            .keys()
            .copied()
            .filter(|client_order_id| self.submission_recovery_pending(*client_order_id))
            .collect()
    }

    /// Retires submission recovery after a native outcome has been applied.
    ///
    /// An acknowledgement ends the submission budget, including recovery for commands
    /// dispatched before acknowledgement. A later command starts its own inflight check.
    pub fn confirm_submission_outcome(&mut self, client_order_id: &ClientOrderId) {
        let Some(submission) = self.submissions.get(client_order_id) else {
            return;
        };

        let venue_confirmed = submission.venue_confirmed;

        if !self.submission_is_acknowledged(*client_order_id) {
            return;
        }

        if venue_confirmed {
            // Native history replaces the report-only marker without clearing a later command
            self.submissions.shift_remove(client_order_id);
            return;
        }

        self.clear_recon_tracking(client_order_id, true);
        self.record_local_activity(*client_order_id);
    }

    fn exhaust_submission(
        &mut self,
        client_order_id: ClientOrderId,
        source: SubmissionRecoverySource,
        retry_count: u32,
    ) -> bool {
        if !self.submissions.contains_key(&client_order_id)
            && !self.submission_retention_enabled(client_order_id, None)
        {
            return false;
        }

        let budget = match source {
            SubmissionRecoverySource::Inflight => self.config.inflight_max_retries,
            SubmissionRecoverySource::MissingOrder => self.config.open_check_missing_retries,
        };

        if retry_count < budget {
            return false;
        }

        if let Some(order) = self.get_order(client_order_id) {
            if !Self::submission_is_unacknowledged(&order) {
                return false;
            }

            let client_id = self.cache.borrow().client_id(&client_order_id).copied();
            self.track_submission(order.init_event(), client_id);
        }

        let Some(submission) = self.submissions.get_mut(&client_order_id) else {
            return false;
        };

        if submission.venue_confirmed {
            return false;
        }

        if !submission.exhausted {
            submission.exhausted = true;
            self.submission_exhaustions
                .push(SubmissionRecoveryExhausted {
                    trader_id: submission.trader_id,
                    client_id: submission
                        .client_id
                        .or_else(|| self.cache.borrow().client_id(&client_order_id).copied()),
                    strategy_id: submission.strategy_id,
                    instrument_id: submission.instrument_id,
                    client_order_id,
                    source,
                    retry_count,
                    ts_event: self.clock.borrow().timestamp_ns(),
                });

            log::warn!(
                "Submission recovery exhausted for {client_order_id}, retaining unacknowledged order pending venue evidence"
            );
        }

        self.clear_recon_tracking(&client_order_id, true);
        true
    }

    /// Takes exhaustion diagnostics produced by recovery checks since the previous call.
    ///
    /// Hosts apply the returned reconciliation events before publishing these diagnostics,
    /// so subscribers cannot invalidate a prepared local resolution through reentrancy.
    /// Diagnostics describe query exhaustion for retained submissions,
    /// not an authoritative venue outcome.
    pub fn take_submission_recovery_exhaustions(&mut self) -> Vec<SubmissionRecoveryExhausted> {
        std::mem::take(&mut self.submission_exhaustions)
    }

    /// Records local activity for the specified order.
    ///
    /// Uses a monotonic receipt instant, not venue or domain time, to accurately
    /// track when we last processed activity for this order. This avoids race
    /// conditions where network/queue latency makes events appear "old" even
    /// though they just arrived.
    pub fn record_local_activity(&mut self, client_order_id: ClientOrderId) {
        self.order_activity.mark(client_order_id);
    }

    /// Returns the order's reconciliation retry count, or zero if no entry exists.
    ///
    /// Inflight checks and missing-order queries share this counter.
    #[must_use]
    pub fn recon_check_retry_count(&self, client_order_id: &ClientOrderId) -> u32 {
        self.order_recon_retries
            .get(client_order_id)
            .copied()
            .unwrap_or(0)
    }

    /// Clears pending targeted queries for the supplied orders.
    pub(crate) fn remove_targeted_order_queries(&mut self, client_order_ids: &[ClientOrderId]) {
        for client_order_id in client_order_ids {
            self.order_query_pending.shift_remove(client_order_id);
        }
    }

    /// Clears reconciliation tracking state for an order.
    ///
    /// An active submission's identity and budget survive pre-dispatch cleanup until
    /// native state or a matching venue report acknowledges it. Exhaustion removes timers
    /// and query bookkeeping but preserves the unresolved submission identity.
    pub fn clear_recon_tracking(&mut self, client_order_id: &ClientOrderId, drop_last_query: bool) {
        let pending = self.submission_recovery_pending(*client_order_id);
        if pending && !self.submission_is_retained(*client_order_id) {
            return;
        }

        self.order_inflight_checks.shift_remove(client_order_id);

        let keep_confirmation = self
            .submissions
            .get(client_order_id)
            .is_some_and(|submission| submission.venue_confirmed)
            && self
                .cache
                .borrow()
                .order_ref(client_order_id)
                .is_some_and(|order| Self::submission_is_unacknowledged(&order));

        if !pending && !keep_confirmation {
            self.submissions.shift_remove(client_order_id);
        }

        self.order_recon_retries.shift_remove(client_order_id);
        self.order_coverage_warnings.shift_remove(client_order_id);
        self.order_lookback_warnings.shift_remove(client_order_id);
        self.order_coverage_unresolved.shift_remove(client_order_id);
        self.remove_targeted_order_queries(&[*client_order_id]);

        if drop_last_query {
            self.order_query_recency.remove(client_order_id);
        }

        self.order_activity.remove(client_order_id);
    }

    /// Prunes order activity outside the continuous reconciliation settling window.
    pub fn prune_order_local_activity(&mut self) {
        self.order_activity
            .prune_older_than(Duration::from(self.config.open_check_threshold_ns));
    }

    /// Checks if a fill has been recently processed (for deduplication).
    #[must_use]
    pub fn is_fill_recently_processed(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        trade_id: TradeId,
    ) -> bool {
        self.fills_recent
            .contains_key(&(account_id, instrument_id, trade_id))
    }

    /// Marks a fill as recently processed when it is present on its canonical order.
    pub fn commit_recent_fill_if_applied(&mut self, fill: &OrderFilled) {
        let fill_key = order_fill_key(fill);
        if self.applied_fill_key(fill) == Some(fill_key) {
            self.fills_recent.mark(fill_key);
        }
    }

    /// Marks a fill as recently processed with the current monotonic instant.
    pub fn mark_fill_processed(
        &mut self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        trade_id: TradeId,
    ) {
        self.fills_recent
            .mark((account_id, instrument_id, trade_id));
    }

    /// Prunes expired fills from the recent fills cache.
    ///
    /// Default TTL is 60 seconds.
    pub fn prune_recent_fills_cache(&mut self, ttl_secs: f64) {
        // Map the f64 TTL to a Duration, reproducing the old
        // (ttl_secs * NANOSECONDS_IN_SECOND) as u64 cast at the boundaries
        // rather than panicking on this pub fn. The as cast saturated:
        //   - negative / NaN            -> 0        (prune everything)
        //   - positive overflow / +inf  -> u64::MAX (keep everything)
        // try_from_secs_f64 returns Err for all three, so branch on the sign
        // to keep the two behaviors distinct.
        let ttl = match Duration::try_from_secs_f64(ttl_secs) {
            Ok(ttl) => ttl,
            Err(_) if ttl_secs > 0.0 => Duration::MAX,
            Err(_) => Duration::ZERO,
        };

        self.fills_recent.prune_older_than(ttl);
    }

    /// Prunes committed mass-reconciliation fills outside the startup report window.
    ///
    /// An unbounded startup lookback requires indefinite retention because no finite
    /// horizon can safely exclude a replayed fill report.
    pub fn prune_processed_fills(&mut self) {
        let Some(lookback_mins) = self.config.lookback_mins else {
            return;
        };

        let ttl = Duration::from_mins(lookback_mins).max(Duration::from_mins(1));
        self.fills_processed.prune_older_than(ttl);
    }

    /// Sets the account tolerance, substituting the default for negative values.
    pub(crate) fn set_position_reconciliation_tolerance(
        &mut self,
        account_id: AccountId,
        tolerance: Decimal,
    ) {
        let tolerance = if tolerance < Decimal::ZERO {
            log::error!(
                "Invalid negative position reconciliation tolerance {tolerance} for \
                 {account_id}; using the default"
            );
            DEFAULT_POSITION_RECONCILIATION_TOLERANCE
        } else {
            tolerance
        };

        self.position_recon_tolerances.insert(account_id, tolerance);
    }

    /// Returns the account tolerance, falling back to the default.
    pub(crate) fn position_reconciliation_tolerance(&self, account_id: AccountId) -> Decimal {
        self.position_recon_tolerances
            .get(&account_id)
            .copied()
            .unwrap_or(DEFAULT_POSITION_RECONCILIATION_TOLERANCE)
    }

    /// Records position activity for the instrument and account.
    ///
    /// Restarts the reconciliation grace window and advances the activity revision, so position
    /// report checks prepared earlier are no longer current. Uses monotonic `dst::time` so the
    /// grace window is unaffected by trading-clock acceleration or venue timestamps.
    pub fn record_position_activity(&mut self, instrument_id: InstrumentId, account_id: AccountId) {
        let key = (instrument_id, account_id);
        self.position_activity.mark(key);
        let revision = self.position_activity_revisions.entry(key).or_default();
        *revision = revision.saturating_add(1);
    }

    /// Checks whether position activity falls within the reconciliation grace window.
    pub(crate) fn position_activity_is_recent(&self, key: &InstrumentAccountKey) -> bool {
        self.position_activity
            .within(key, Duration::from(self.config.position_check_threshold_ns))
    }

    /// Returns the position activity revision, or zero if no activity is recorded.
    pub(crate) fn position_activity_revision(&self, key: &InstrumentAccountKey) -> u64 {
        self.position_activity_revisions
            .get(key)
            .copied()
            .unwrap_or_default()
    }

    fn set_position_reconciliation_retries(
        &mut self,
        key: InstrumentAccountKey,
        report_shape: PositionReportShape,
        retries: u32,
    ) {
        self.position_recon.insert(
            key,
            PositionReconciliationState {
                report_shape,
                retries,
            },
        );
    }

    /// Returns retries for the matching report shape, or zero if none match.
    fn position_reconciliation_retries(
        &self,
        key: &InstrumentAccountKey,
        report_shape: PositionReportShape,
    ) -> u32 {
        self.position_recon
            .get(key)
            .filter(|state| state.report_shape == report_shape)
            .map_or(0, |state| state.retries)
    }

    /// Returns the current position-reconciliation retry count for the given
    /// `(instrument, account)` key, or zero if no entry exists.
    #[must_use]
    pub fn position_recon_retry_count(&self, key: &InstrumentAccountKey) -> u32 {
        self.position_recon
            .get(key)
            .map_or(0, |state| state.retries)
    }

    /// Clears reconciliation retry state for an instrument and account.
    pub(crate) fn clear_position_reconciliation(&mut self, key: &InstrumentAccountKey) {
        self.position_recon.shift_remove(key);
    }

    /// Retains reconciliation retry state only for active position keys.
    pub(crate) fn retain_position_reconciliation(
        &mut self,
        active_keys: &IndexSet<InstrumentAccountKey>,
    ) {
        self.position_recon
            .retain(|key, _| active_keys.contains(key));
    }

    /// Reconciles a mass snapshot, applying order events before evaluating positions.
    ///
    /// Publishes raw reports before cache mutation and verifies each historical fill after dispatch.
    /// Returns processed events, external orders for client registration, and diagnostics for
    /// in-scope nonzero venue positions that remain inconsistent with the cache.
    /// Logs conflicting cached execution client origins and returns an empty result without
    /// applying the snapshot.
    ///
    /// Under queued callback delivery, runs one bounded callback pass after each collected report
    /// and each applied event, so one snapshot cannot exhaust callback storage. Settle pending
    /// callbacks before the call and hold no cache or engine borrow across it. A callback admitted
    /// before the call otherwise runs between the steps of a correction.
    pub fn reconcile_execution_mass_status(
        &mut self,
        mass_status: &ExecutionMassStatus,
        exec_engine: &RefCell<ExecutionEngine>,
    ) -> ReconciliationResult {
        self.try_reconcile_execution_mass_status(mass_status, exec_engine)
            .unwrap_or_else(|e| {
                log::error!("{e:#}");
                ReconciliationResult::default()
            })
    }

    /// Reconciles a mass snapshot and reports conflicting cached execution client origins.
    ///
    /// Publishes raw reports before validating cached origins.
    ///
    /// Follow the callback and borrow requirements of
    /// [`Self::reconcile_execution_mass_status`].
    ///
    /// # Errors
    ///
    /// Returns an error if the reporting client is unavailable or an order or fill report
    /// identifies a cached order owned by a different execution client. These checks run before
    /// applying the snapshot.
    pub fn try_reconcile_execution_mass_status(
        &mut self,
        mass_status: &ExecutionMassStatus,
        exec_engine: &RefCell<ExecutionEngine>,
    ) -> anyhow::Result<ReconciliationResult> {
        anyhow::ensure!(
            exec_engine
                .borrow()
                .get_client(&mass_status.client_id)
                .is_some(),
            "Cannot reconcile ExecutionMassStatus from unknown client {}",
            mass_status.client_id,
        );

        Self::publish_raw_mass_status_reports(mass_status);

        anyhow::ensure!(
            exec_engine
                .borrow()
                .get_client(&mass_status.client_id)
                .is_some(),
            "Execution client {} disappeared during startup reconciliation",
            mass_status.client_id,
        );

        self.validate_mass_status_order_sources(mass_status)?;
        Ok(self.apply_mass_status(mass_status, exec_engine))
    }

    fn apply_mass_status(
        &mut self,
        mass_status: &ExecutionMassStatus,
        exec_engine: &RefCell<ExecutionEngine>,
    ) -> ReconciliationResult {
        let venue = mass_status.venue;
        let order_count = mass_status.order_reports().len();
        let fill_count: usize = mass_status.fill_reports().values().map(Vec::len).sum();
        let position_count: usize = mass_status.position_reports().values().map(Vec::len).sum();

        log_info!(
            "Reconciling ExecutionMassStatus for {venue}",
            color = LogColor::Blue
        );
        log_info!(
            "Received {order_count} order(s), {fill_count} fill(s), {position_count} position(s)",
            color = LogColor::Blue
        );

        if mass_status.lookback_start().is_some() && !mass_status.reports_complete() {
            log::warn!("Received incomplete bounded reconciliation reports for {venue}");
        }

        let retained_fill_state = self.retained_fill_state();

        let reported_fill_keys: IndexSet<FillKey> = mass_status
            .fill_reports()
            .values()
            .flatten()
            .filter(|fill| !fill.last_qty.is_zero())
            .map(fill_report_key)
            .collect();

        let venue_order_histories = exec_engine
            .borrow()
            .get_client(&mass_status.client_id)
            .and_then(|client| client.venue_order_ids(mass_status));
        let mut adjusted_reports = self.adjust_mass_status_fills(mass_status);
        self.preserve_cached_replacement_fills(mass_status, &mut adjusted_reports);
        Self::preserve_external_order_history(
            mass_status,
            venue_order_histories.as_ref(),
            &mut adjusted_reports,
        );
        let bounded_order_only_ids = self.order_only_ids(
            mass_status,
            &adjusted_reports.orders,
            &adjusted_reports.fills,
        );
        self.defer_pending_cancel_history(
            &mut adjusted_reports,
            venue_order_histories.as_ref(),
            &retained_fill_state,
            &bounded_order_only_ids,
        );
        let AdjustedReports {
            orders: order_reports,
            fills: fill_reports,
            order_only_ids,
            order_only_fill_keys,
            ..
        } = &adjusted_reports;

        let mut events = Vec::new();
        let mut external_orders = Vec::new();
        let mut orders_reconciled = 0_usize;
        let mut open_orders_initialized = 0_usize;
        let mut orders_skipped_no_instrument = 0_usize;
        let mut orders_skipped_duplicate = 0_usize;
        let mut fill_queue = ReconciliationFillQueue::default();

        let mut seen_fill_keys: IndexSet<FillKey> = IndexSet::new();

        for fill in fill_reports.values().flatten() {
            let fill_key = fill_report_key(fill);
            if !seen_fill_keys.insert(fill_key) {
                log::warn!(
                    "Duplicate trade_id {} for {} in mass status",
                    fill.trade_id,
                    fill.instrument_id
                );
            }
        }

        let mut orders_skipped_filtered = 0_usize;
        let mut orders_projected: IndexMap<ClientOrderId, OrderAny> = IndexMap::new();

        for (report, venue_order_ids) in
            current_order_reports(order_reports.values(), venue_order_histories.as_ref())
        {
            if self.should_skip_order_report(report) {
                orders_skipped_filtered += 1;
                continue;
            }

            let order = report
                .client_order_id
                .and_then(|id| {
                    orders_projected
                        .get(&id)
                        .cloned()
                        .or_else(|| self.get_order(id))
                })
                .or_else(|| {
                    self.get_order_by_venue_order_id(report.venue_order_id)
                        .map(|order| {
                            orders_projected
                                .get(&order.client_order_id())
                                .cloned()
                                .unwrap_or(order)
                        })
                });

            if report.order_status == OrderStatus::PendingCancel
                && order
                    .as_ref()
                    .and_then(|order| order.account_id())
                    .is_some_and(|account_id| account_id != report.account_id)
            {
                log::warn!(
                    "Skipping pending cancel for a cached order from another account: {report}"
                );
                continue;
            }

            let client_order_match = order
                .as_ref()
                .filter(|order| Some(order.client_order_id()) == report.client_order_id);
            let events_start = events.len();

            if let Some(cached_order) = client_order_match {
                let client_order_id = cached_order.client_order_id();

                if is_exact_order_match(cached_order, report) {
                    log::debug!("Skipping order {client_order_id}: already in sync with venue");
                    orders_skipped_duplicate += 1;

                    // Still ensure venue_order_id is indexed when skipping unless pre-acceptance INITIALIZED
                    index_report_venue_order_id(&mut self.cache.borrow_mut(), cached_order, report);
                    continue;
                }

                // Skip closed reconciliation orders to prevent duplicate inferred fills on restart
                if cached_order.is_closed()
                    && cached_order
                        .tags()
                        .is_some_and(|tags| tags.contains(&*TAG_RECONCILIATION))
                {
                    log::debug!(
                        "Skipping closed reconciliation order {client_order_id}: \
                         synthetic position adjustment from previous session",
                    );
                    orders_skipped_duplicate += 1;
                    continue;
                }
            }

            if let Some(order) = order.as_ref() {
                let instrument = self.get_instrument(&report.instrument_id);

                if client_order_match.is_some() {
                    log::info!(
                        color = LogColor::Blue as u8;
                        "Reconciling {} {} {} [{}] -> [{}]",
                        order.client_order_id(),
                        report.venue_order_id,
                        report.instrument_id,
                        order.status(),
                        report.order_status,
                    );
                } else {
                    // Fallback: match by venue_order_id
                    log::info!(
                        color = LogColor::Blue as u8;
                        "Reconciling {} (matched by venue_order_id {}) {} [{}] -> [{}]",
                        order.client_order_id(),
                        report.venue_order_id,
                        report.instrument_id,
                        order.status(),
                        report.order_status,
                    );
                }

                let order_fills: Vec<&FillReport> = fill_reports
                    .get(&report.venue_order_id)
                    .into_iter()
                    .flatten()
                    .filter(|fill| pending_cancel_fill_matches_account(report, fill))
                    .collect();
                let engine_ref = exec_engine.borrow();
                let commission_client = engine_ref.get_client(&mass_status.client_id);

                let order_events = self.reconcile_order_with_fills(
                    true,
                    order,
                    report,
                    &order_fills,
                    instrument.as_ref(),
                    &mut fill_queue,
                    commission_client,
                );

                drop(engine_ref);

                orders_reconciled += usize::from(!order_events.is_empty());
                events.extend(order_events);

                // Ensure venue_order_id is indexed unless pre-acceptance INITIALIZED
                index_report_venue_order_id(&mut self.cache.borrow_mut(), order, report);
            } else if let Some(instrument) = self.get_instrument(&report.instrument_id) {
                // Synthetic orders (S- prefix) are generated by reconciliation logic
                let is_synthetic = report.client_order_id.is_none()
                    && report.venue_order_id.as_str().starts_with("S-");

                let order_fills: Vec<&FillReport> = venue_order_ids
                    .unwrap_or_else(|| std::slice::from_ref(&report.venue_order_id))
                    .iter()
                    .filter_map(|id| fill_reports.get(id))
                    .flatten()
                    .filter(|fill| pending_cancel_fill_matches_account(report, fill))
                    .collect();
                let engine_ref = exec_engine.borrow();
                let commission_client = engine_ref.get_client(&mass_status.client_id);

                let (mut external_events, metadata) = self.handle_external_order(
                    report,
                    mass_status.account_id,
                    &instrument,
                    &order_fills,
                    is_synthetic,
                    Some(&mut fill_queue),
                    commission_client,
                );

                drop(engine_ref);

                self.restore_external_order_venue_ids(
                    report,
                    venue_order_ids,
                    &mut external_events,
                );

                if !external_events.is_empty() {
                    open_orders_initialized += usize::from(report.order_status.is_open());

                    events.extend(external_events);

                    external_orders.extend(metadata);
                }
            } else {
                orders_skipped_no_instrument += 1;
            }

            if events.len() > events_start
                && let Some(mut order) = order
            {
                for event in &events[events_start..] {
                    if event.client_order_id() == order.client_order_id()
                        && let Err(e) = order.apply(event.clone())
                    {
                        log::warn!("Cannot project queued reconciliation event: {e}");
                    }
                }

                orders_projected.insert(order.client_order_id(), order);
            }

            Self::drain_step_callbacks();
        }

        // Process orphan fills (fills without matching order reports)
        let mut dropped_fill_groups: Vec<(VenueOrderId, InstrumentId, usize)> = Vec::new();

        for (venue_order_id, fills) in fill_reports {
            if order_reports.contains_key(venue_order_id) {
                continue;
            }

            let Some(first_fill) = fills.first() else {
                continue;
            };

            if !self.should_reconcile_instrument(&first_fill.instrument_id) {
                log::debug!(
                    "Skipping orphan fills for {}: not in reconciliation_instrument_ids",
                    first_fill.instrument_id
                );
                continue;
            }

            // Skip if fill's client_order_id is in filtered list
            if let Some(client_order_id) = &first_fill.client_order_id
                && self
                    .config
                    .filtered_client_order_ids
                    .contains(client_order_id)
            {
                log::debug!(
                    "Skipping orphan fills for {client_order_id}: in filtered_client_order_ids"
                );
                continue;
            }

            let order = self.cached_order_for_fill(first_fill);

            // Skip if resolved order's client_order_id is filtered (venue_order_id lookup path)
            if let Some(ref order) = order
                && self
                    .config
                    .filtered_client_order_ids
                    .contains(&order.client_order_id())
            {
                log::debug!(
                    "Skipping orphan fills for {}: in filtered_client_order_ids",
                    order.client_order_id()
                );
                continue;
            }

            if let Some(order) = order {
                let instrument_id = order.instrument_id();
                if let Some(instrument) = self.get_instrument(&instrument_id) {
                    let sorted_fills = sorted_fill_reports(fills);
                    for fill in sorted_fills {
                        if let Some((event, fill_key)) = self.create_order_fill(
                            &order,
                            fill,
                            &instrument,
                            &fill_queue.pending_fill_keys,
                        ) {
                            fill_queue.push(&mut events, event, fill_key);
                        }
                    }
                } else {
                    orders_skipped_no_instrument += 1;
                }
            } else if fills.iter().any(FillReport::has_venue_position_id) {
                if !self.config.generate_missing_orders {
                    log::debug!(
                        "Skipping orphan fills for venue order {venue_order_id}: \
                         `generate_missing_orders` is disabled"
                    );
                    orders_skipped_filtered += 1;
                    continue;
                }

                let Some(instrument) = self.get_instrument(&first_fill.instrument_id) else {
                    orders_skipped_no_instrument += 1;
                    continue;
                };

                let sorted_fills = sorted_fill_reports(fills);
                let report = match create_orphan_fill_order_report(&sorted_fills, &instrument) {
                    Ok(report) => report,
                    Err(e) => {
                        log::error!(
                            "Cannot materialize orphan fills for venue order {venue_order_id}: {e}"
                        );

                        continue;
                    }
                };

                let engine_ref = exec_engine.borrow();
                let commission_client = engine_ref.get_client(&mass_status.client_id);

                let (external_events, metadata) = self.handle_external_order(
                    &report,
                    mass_status.account_id,
                    &instrument,
                    &sorted_fills,
                    false,
                    Some(&mut fill_queue),
                    commission_client,
                );

                drop(engine_ref);

                if !external_events.is_empty() {
                    events.extend(external_events);

                    external_orders.extend(metadata);
                }
            } else {
                log::debug!(
                    "Dropping {} fill(s) for venue order {venue_order_id} ({}): \
                     no order report or cached order",
                    fills.len(),
                    first_fill.instrument_id,
                );
                dropped_fill_groups.push((*venue_order_id, first_fill.instrument_id, fills.len()));
            }

            Self::drain_step_callbacks();
        }

        Self::mark_lifecycle_replacements(&mut events, &adjusted_reports.lifecycle_replacements);
        sort_reconciliation_events(&mut events);

        let recover_closing_fills = mass_status.lookback_start().is_some()
            && mass_status.reports_complete()
            && !self.config.filter_position_reports;
        let mut uncovered_instruments: IndexMap<InstrumentId, bool> = IndexMap::new();
        let mut withheld_fills: IndexMap<_, Vec<_>> = IndexMap::new();
        let mut unapplied_fill_position_ids = IndexSet::new();
        let mut fills_applied = 0_usize;

        for event in &events {
            let OrderEventAny::Filled(fill) = event else {
                self.process_order_event(event, exec_engine);
                Self::drain_step_callbacks();
                continue;
            };

            fills_applied += 1;
            let fill_key = order_fill_key(fill);
            let queued_fill_key = fill_queue.event_fill_keys.get(&fill.event_id).copied();
            let historical = should_project_fill(
                fill,
                &retained_fill_state,
                &reported_fill_keys,
                order_only_ids,
                order_only_fill_keys,
            );
            let bounded = !historical && bounded_order_only_ids.contains(&fill.venue_order_id);

            let uncovered = bounded
                && *uncovered_instruments
                    .entry(fill.instrument_id)
                    .or_insert_with(|| {
                        exec_engine
                            .borrow()
                            .get_client(&mass_status.client_id)
                            .is_some_and(|client| {
                                !client.provides_bulk_position_coverage(fill.instrument_id)
                            })
                    });

            let recovered = uncovered
                && recover_closing_fills
                && queued_fill_key == Some(fill_key)
                && self.fill_reduces_position(fill, &exec_engine.borrow());

            // Warn only for fills this projection adds to their order, so a restart that
            // replays a fill the cached order already holds stays silent
            let withheld_position_id =
                (uncovered && !recovered && self.applied_fill_key(fill) != Some(fill_key))
                    .then(|| exec_engine.borrow().reconciliation_position_id(fill));

            if historical || bounded && !recovered {
                Self::project_mass_reconciliation_fill(
                    &mut exec_engine.borrow_mut(),
                    fill,
                    historical,
                    &reported_fill_keys,
                    &retained_fill_state,
                    &adjusted_reports,
                );
            } else {
                self.process_order_event(event, exec_engine);
            }

            let applied_fill_key = self.applied_fill_key(fill);

            if let Some(position_id) = withheld_position_id
                && applied_fill_key == Some(fill_key)
            {
                withheld_fills
                    .entry((fill.account_id, fill.instrument_id, position_id))
                    .or_default()
                    .push((fill.trade_id, fill.client_order_id));
            }

            if let Some(fill_key) = queued_fill_key {
                if applied_fill_key == Some(fill_key) {
                    self.fills_processed.mark(fill_key);
                } else if let Some(venue_position_id) = fill.position_id {
                    log::error!(
                        "Skipping reconciliation for venue position {venue_position_id}: historical fill {} was not applied",
                        fill.trade_id,
                    );

                    unapplied_fill_position_ids.insert(venue_position_id);
                }
            }

            Self::drain_step_callbacks();
        }

        let mut unresolved_positions =
            self.reconcile_position_settlements(mass_status, exec_engine);
        let positions_created = self.apply_mass_status_positions(
            mass_status,
            exec_engine,
            &unapplied_fill_position_ids,
            &mut events,
        );

        if orders_skipped_no_instrument > 0 {
            log::warn!("{orders_skipped_no_instrument} orders skipped (instrument not in cache)");
        }

        if !dropped_fill_groups.is_empty() {
            let dropped_fill_count: usize =
                dropped_fill_groups.iter().map(|(_, _, count)| count).sum();

            let samples = format_log_samples(
                &dropped_fill_groups,
                |(venue_order_id, instrument_id, _)| format!("{venue_order_id} ({instrument_id})"),
            );

            log::warn!(
                "Dropped {dropped_fill_count} fill(s) in {} fill group(s) without an order report \
                 or cached order ({samples})",
                dropped_fill_groups.len(),
            );
        }

        for ((account_id, instrument_id, position_id), fills) in &withheld_fills {
            let target = position_id.map_or_else(
                || "with no resolvable position".to_string(),
                |position_id| format!("not to position {position_id}"),
            );

            let samples = format_log_samples(fills, |(trade_id, client_order_id)| {
                format!("{trade_id} ({client_order_id})")
            });

            log::warn!(
                "Applied {} bounded fill(s) for {instrument_id} on {account_id} to order state \
                 only, {target} ({samples}): exposure and PnL may need manual reconciliation",
                fills.len(),
            );
        }

        if orders_skipped_duplicate > 0 {
            log::debug!("{orders_skipped_duplicate} orders skipped (already in sync)");
        }

        if orders_skipped_filtered > 0 {
            log::debug!("{orders_skipped_filtered} orders skipped (filtered by config)");
        }

        let external_orders_created = external_orders.len();
        log::info!(
            color = LogColor::Blue as u8;
            "Reconciliation complete for {venue}: reconciled={orders_reconciled}, external={external_orders_created}, external_open={open_orders_initialized}, fills={fills_applied}, positions={positions_created}, in_sync={orders_skipped_duplicate}, filtered={orders_skipped_filtered}",
        );

        unresolved_positions.extend(self.unresolved_mass_status_positions(mass_status));

        ReconciliationResult {
            events,
            external_orders,
            unresolved_positions,
        }
    }

    fn reconcile_position_settlements(
        &self,
        status: &ExecutionMassStatus,
        exec_engine: &RefCell<ExecutionEngine>,
    ) -> Vec<String> {
        let mut unresolved = Vec::new();

        for report in status.position_settlements().iter().filter(|report| {
            report.account_id == status.account_id
                && report.instrument_id.venue == status.venue
                && self.should_reconcile_instrument(&report.instrument_id)
        }) {
            let applied = exec_engine.borrow().reconcile_position_settlement(report);
            Self::drain_step_callbacks();

            if !applied {
                unresolved.push(format!(
                    "Cannot reconcile native settlement {} for {}/{}",
                    report.trade_id, report.instrument_id, report.account_id,
                ));
            }
        }

        unresolved
    }

    fn publish_raw_mass_status_reports(mass_status: &ExecutionMassStatus) {
        // Publish raw reports before any state mutation (including fill adjustment
        // below, which can synthesize replacement order/fill reports). The
        // execution engine's per-report `reconcile_*` entry points are bypassed by
        // this path, so the capture seam lives here.
        let raw_order_status_topic =
            MessagingSwitchboard::reconciliation_raw_order_status_report_topic();

        for report in mass_status.order_reports().values() {
            msgbus::publish_any(raw_order_status_topic, report);
        }

        let raw_fill_topic = MessagingSwitchboard::reconciliation_raw_fill_report_topic();
        for fill in mass_status
            .fill_reports()
            .values()
            .flatten()
            .chain(mass_status.position_settlements())
        {
            msgbus::publish_any(raw_fill_topic, fill);
        }

        let raw_position_topic =
            MessagingSwitchboard::reconciliation_raw_position_status_report_topic();

        for reports in mass_status.position_reports().values() {
            for report in reports {
                msgbus::publish_any(raw_position_topic, report);
            }
        }
    }

    fn apply_mass_status_positions(
        &mut self,
        mass_status: &ExecutionMassStatus,
        exec_engine: &RefCell<ExecutionEngine>,
        unapplied_fill_position_ids: &IndexSet<PositionId>,
        events: &mut Vec<OrderEventAny>,
    ) -> usize {
        if self.config.filter_position_reports {
            return 0;
        }

        let orders = mass_status.order_reports();
        let positions = mass_status.position_reports();

        // Collect instruments with fills that lack venue_position_id (can't attribute to
        // specific hedge position, so must skip all hedge reports for that instrument)
        let instruments_with_unattributed_fills: IndexSet<InstrumentId> = mass_status
            .fill_reports()
            .values()
            .flatten()
            .filter(|f| !f.last_qty.is_zero() && f.venue_position_id.is_none())
            .map(|f| f.instrument_id)
            .chain(
                orders
                    .values()
                    .filter(|r| !r.filled_qty.is_zero() && r.venue_position_id.is_none())
                    .map(|r| r.instrument_id),
            )
            .collect();

        let mut positions_created = 0;

        for (instrument_id, reports) in &positions {
            if !self.should_reconcile_position_snapshot(instrument_id) {
                log::debug!(
                    "Skipping position reports for {instrument_id}: outside reconciliation scope or expired option"
                );
                continue;
            }

            for report in reports {
                if report.venue_position_id.is_some_and(|venue_position_id| {
                    unapplied_fill_position_ids.contains(&venue_position_id)
                }) {
                    continue;
                }

                let Some(position_events) = self.reconcile_position_report(
                    report,
                    mass_status.account_id,
                    &instruments_with_unattributed_fills,
                    exec_engine,
                ) else {
                    continue;
                };

                for event in position_events {
                    self.process_order_event(&event, exec_engine);
                    events.push(event);
                    Self::drain_step_callbacks();
                }

                positions_created += 1;
            }
        }

        self.record_startup_fills(&orders, positions, events, &exec_engine.borrow());
        positions_created
    }

    fn record_startup_fills(
        &mut self,
        orders: &IndexMap<VenueOrderId, OrderStatusReport>,
        mut positions: IndexMap<InstrumentId, Vec<PositionStatusReport>>,
        events: &[OrderEventAny],
        engine: &ExecutionEngine,
    ) {
        let mut pending_cancels: IndexMap<InstrumentId, Vec<&OrderStatusReport>> = IndexMap::new();

        for report in orders.values() {
            if report.order_status == OrderStatus::PendingCancel
                && !report.filled_qty.is_zero()
                && report.venue_position_id.is_none()
                && !self.should_skip_order_report(report)
            {
                pending_cancels
                    .entry(report.instrument_id)
                    .or_default()
                    .push(report);
            }
        }

        if pending_cancels.is_empty() {
            return;
        }

        for (id, reports) in &mut positions {
            if reports.len() > 1 && pending_cancels.contains_key(id) {
                *reports = distinct_position_reports(std::mem::take(reports));
            }
        }

        // A synthetic opening can align the snapshot before the final position check
        for event in events {
            let OrderEventAny::Filled(fill) = event else {
                continue;
            };

            let Some(reports) = pending_cancels.get(&fill.instrument_id) else {
                continue;
            };

            let Some([snapshot]) = positions.get(&fill.instrument_id).map(Vec::as_slice) else {
                continue;
            };

            self.record_position_fills(fill, snapshot, reports, engine);
        }
    }

    fn record_position_fills(
        &mut self,
        fill: &OrderFilled,
        snapshot: &PositionStatusReport,
        reports: &[&OrderStatusReport],
        engine: &ExecutionEngine,
    ) {
        let cache = self.cache.borrow();

        if snapshot.venue_position_id.is_some()
            || snapshot.account_id != fill.account_id
            || !is_synthetic_position_fill(&cache, fill)
        {
            return;
        }

        let Some(position) = engine
            .reconciliation_position_id(fill)
            .filter(|id| cache.oms_type(id) == Some(OmsType::Netting))
            .and_then(|id| cache.position_ref(&id))
            .filter(|position| position.trade_ids.contains(&fill.trade_id))
        else {
            return;
        };

        for report in reports {
            // A reduce-only OTO child can only protect one owner's position
            if report.ts_last <= snapshot.ts_last
                && report.account_id == snapshot.account_id
                && let Some(id) = cache.client_order_id(&report.venue_order_id)
                && let Some(order) = cache.order_ref(id)
                && !order.is_closed()
                && (!order.is_parent_order() || order.strategy_id() == position.strategy_id)
                && engine.resolve_oms_type(
                    order.strategy_id(),
                    *id,
                    report.account_id,
                    &report.instrument_id,
                ) != OmsType::Hedging
            {
                self.fills_snapshot.record(
                    &order,
                    report,
                    fill.event_id,
                    engine.config().allow_overfills,
                );
            }
        }
    }

    // Bounds the callbacks pending within one mass status; the host reports a latched failure.
    // Call after a step's bookkeeping, with no cache or engine borrow held.
    fn drain_step_callbacks() {
        let _ = drain_callback_batch();
    }

    fn project_mass_reconciliation_fill(
        engine: &mut ExecutionEngine,
        fill: &OrderFilled,
        historical: bool,
        reported_fill_keys: &IndexSet<FillKey>,
        retained_fill_state: &RetainedFillState,
        adjusted_reports: &AdjustedReports,
    ) {
        let fill_key = order_fill_key(fill);

        if !historical
            || retained_fill_state.fill_keys.contains(&fill_key)
            || adjusted_reports.order_only_fill_keys.contains(&fill_key)
        {
            engine.project_reconciliation_fill(fill);
            return;
        }

        let replacement = adjusted_reports
            .lifecycle_replacements
            .get(&fill.instrument_id)
            .copied()
            .filter(|_| {
                adjusted_reports
                    .order_only_ids
                    .contains(&fill.venue_order_id)
            });

        let can_check_snapshot = if replacement.is_some() {
            reported_fill_keys.contains(&fill_key)
        } else {
            retained_fill_state.fill_precedes_netting_lifecycle(fill)
        };

        if can_check_snapshot {
            engine.project_reconciliation_fill_with_snapshot(fill, replacement);
        } else {
            engine.project_reconciliation_fill(fill);
        }
    }

    fn mark_lifecycle_replacements(
        events: &mut [OrderEventAny],
        replacements: &IndexMap<InstrumentId, VenueOrderId>,
    ) {
        if replacements.is_empty() {
            return;
        }

        for event in events {
            if let OrderEventAny::Filled(fill) = event
                && replacements.get(&fill.instrument_id) == Some(&fill.venue_order_id)
            {
                mark_lifecycle_replacement_fill(fill);
            }
        }
    }

    fn preserve_cached_replacement_fills(
        &self,
        mass_status: &ExecutionMassStatus,
        adjusted: &mut AdjustedReports,
    ) {
        if adjusted.lifecycle_replacements.is_empty() {
            return;
        }

        for (venue_order_id, mut fills) in mass_status.fill_reports() {
            let Some(first) = fills.first() else {
                continue;
            };

            if !adjusted
                .lifecycle_replacements
                .contains_key(&first.instrument_id)
                || adjusted.fills.contains_key(&venue_order_id)
            {
                continue;
            }

            let Some(order) = self.cached_order_for_fill(first) else {
                continue;
            };

            fills.retain(|fill| {
                !fill.last_qty.is_zero()
                    && fill.instrument_id == order.instrument_id()
                    && Some(fill.account_id) == order.account_id()
            });

            if !fills.is_empty() {
                adjusted.order_only_ids.insert(venue_order_id);
                adjusted.fills.insert(venue_order_id, fills);
            }
        }
    }

    fn cached_order_for_fill(&self, fill: &FillReport) -> Option<OrderAny> {
        fill.client_order_id
            .and_then(|id| self.get_order(id))
            .or_else(|| self.get_order_by_venue_order_id(fill.venue_order_id))
    }

    fn preserve_external_order_history(
        mass_status: &ExecutionMassStatus,
        venue_order_histories: Option<&IndexMap<ClientOrderId, Vec<VenueOrderId>>>,
        adjusted: &mut AdjustedReports,
    ) {
        let Some(venue_order_histories) = venue_order_histories else {
            return;
        };

        let reports = mass_status.order_reports();
        let fills = mass_status.fill_reports();

        for id in venue_order_histories.values().flatten() {
            if let Some(report) = reports.get(id) {
                adjusted.orders.entry(*id).or_insert_with(|| report.clone());
            }

            let retained = adjusted.fills.entry(*id).or_default();

            for fill in fills.get(id).into_iter().flatten() {
                if !fill.last_qty.is_zero()
                    && !retained
                        .iter()
                        .any(|existing| existing.trade_id == fill.trade_id)
                {
                    // Restore filtered native history to the order without reopening old exposure
                    let fill_key = fill_report_key(fill);
                    adjusted.order_only_fill_keys.insert(fill_key);
                    retained.push(fill.clone());
                }
            }
        }
    }

    fn restore_external_order_venue_ids(
        &self,
        report: &OrderStatusReport,
        venue_order_ids: Option<&[VenueOrderId]>,
        events: &mut Vec<OrderEventAny>,
    ) {
        let Some((first, remaining)) = venue_order_ids.and_then(|ids| ids.split_first()) else {
            return;
        };

        let Some(OrderEventAny::Accepted(mut accepted)) = events.first().cloned() else {
            return;
        };

        let Some(order) = report.client_order_id.and_then(|id| self.get_order(id)) else {
            return;
        };

        accepted.venue_order_id = *first;
        let mut lifecycle = vec![OrderEventAny::Accepted(accepted)];

        // Restore ID history at acceptance time, before native fills are applied
        for venue_order_id in remaining {
            lifecycle.push(OrderEventAny::Updated(OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                order.quantity(),
                UUID4::new(),
                report.ts_accepted,
                self.clock.borrow().timestamp_ns(),
                true,
                Some(*venue_order_id),
                Some(accepted.account_id),
                order.price(),
                order.trigger_price(),
                None,
                order.is_quote_quantity(),
                None,
            )));
        }

        if let Err(e) =
            self.cache
                .borrow_mut()
                .add_venue_order_id(&order.client_order_id(), first, true)
        {
            log::error!("Cannot initialize venue order ID history: {e}");
            return;
        }

        events.splice(..1, lifecycle);
    }

    fn unresolved_mass_status_positions(&self, mass_status: &ExecutionMassStatus) -> Vec<String> {
        if self.config.filter_position_reports {
            return Vec::new();
        }

        let mut unresolved = Vec::new();

        for (instrument_id, reports) in mass_status.position_reports() {
            if !self.should_reconcile_position_snapshot(&instrument_id) {
                continue;
            }

            let reports = distinct_position_reports(reports);

            if self
                .netting_position_reports_match((instrument_id, mass_status.account_id), &reports)
            {
                continue;
            }

            for report in &reports {
                if let Some(reason) =
                    self.unresolved_position_report(report, mass_status.account_id, &reports)
                {
                    unresolved.push(reason);
                }
            }
        }

        unresolved
    }

    fn netting_position_reports_match(
        &self,
        key: InstrumentAccountKey,
        reports: &[PositionStatusReport],
    ) -> bool {
        let comparison = self.position_quantity_comparison(key, reports);
        let cache = self.cache.borrow();
        !comparison.cached_positions.is_empty()
            && comparison
                .cached_positions
                .iter()
                .all(|position| cache.oms_type(&position.id) == Some(OmsType::Netting))
            && comparison.quantities_match(self.position_reconciliation_tolerance(key.1))
            && self.position_report_prices_match(&comparison.cached_positions, reports)
    }

    fn unresolved_position_report(
        &self,
        report: &PositionStatusReport,
        account_id: AccountId,
        reports: &[PositionStatusReport],
    ) -> Option<String> {
        let cache = self.cache.borrow();
        let instrument_id = report.instrument_id;

        let open_positions =
            cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
        let is_netting = !open_positions.is_empty()
            && open_positions
                .iter()
                .all(|position| cache.oms_type(&position.id) == Some(OmsType::Netting));

        let venue_position_id = report.venue_position_id.filter(|_| !is_netting);
        let venue_qty = report.signed_decimal_qty;

        let cached_positions: Vec<Position> = if let Some(position_id) = venue_position_id {
            cache
                .position(&position_id)
                .filter(|p| p.account_id == account_id && p.instrument_id == instrument_id)
                .into_iter()
                .map(|p| (*p).clone())
                .collect()
        } else {
            open_positions.into_iter().map(|p| (*p).clone()).collect()
        };

        let cached_qty: Decimal = cached_positions
            .iter()
            .map(Position::signed_decimal_qty)
            .sum();

        let quantities_match = if is_netting {
            self.position_quantity_comparison((instrument_id, account_id), reports)
                .quantities_match(self.position_reconciliation_tolerance(account_id))
        } else if venue_position_id.is_some() {
            cached_qty == venue_qty
        } else {
            (cached_qty - venue_qty).abs() <= self.position_reconciliation_tolerance(account_id)
        };

        let price_reports = if is_netting {
            reports
        } else {
            std::slice::from_ref(report)
        };

        let prices_match = self.position_report_prices_match(&cached_positions, price_reports);
        if quantities_match && prices_match {
            return None;
        }

        let reason = if cache.instrument(&instrument_id).is_none() {
            "instrument missing from cache"
        } else if cache.account(&account_id).is_none() {
            "account missing from cache"
        } else if !self.config.generate_missing_orders {
            "generate_missing_orders is disabled"
        } else if report.avg_px_open.is_none() && cached_qty == Decimal::ZERO {
            "missing avg_px_open for position recovery"
        } else if quantities_match {
            "position recovery did not restore the reported average entry price"
        } else {
            "position recovery did not restore the reported quantity"
        };

        Some(format!(
            "account={account_id}, instrument={instrument_id}, venue_position_id={:?}, venue_quantity={venue_qty}: {reason}",
            report.venue_position_id,
        ))
    }

    fn position_report_prices_match(
        &self,
        cached_positions: &[Position],
        reports: &[PositionStatusReport],
    ) -> bool {
        let divides_notional_by_price = cached_positions.first().is_some_and(|position| {
            position
                .instrument_class
                .divides_notional_by_price(position.is_inverse)
        });

        for negative in [false, true] {
            let reports: Vec<_> = reports
                .iter()
                .filter(|report| {
                    !report.signed_decimal_qty.is_zero()
                        && report.signed_decimal_qty.is_sign_negative() == negative
                })
                .collect();

            if !reports.iter().any(|report| report.avg_px_open.is_some())
                || reports.iter().any(|report| {
                    report.avg_px_open_reconciliation == AvgPxReconciliation::OpeningOnly
                })
            {
                continue;
            }

            let entries = reports.iter().map(|report| {
                let price = report.avg_px_open.filter(|price| *price > Decimal::ZERO)?;
                Some((report.signed_decimal_qty.abs(), price))
            });

            let Some((venue_qty, venue_avg_px)) =
                weighted_entry_px(entries, divides_notional_by_price)
            else {
                return false;
            };

            let positions: Vec<&Position> = cached_positions
                .iter()
                .filter(|position| {
                    !position.quantity.is_zero()
                        && position.signed_decimal_qty().is_sign_negative() == negative
                })
                .collect();

            if positions
                .iter()
                .any(|position| position.avg_px_open <= Decimal::ZERO)
            {
                return false;
            }

            if positions.is_empty()
                && venue_qty <= self.position_reconciliation_tolerance(reports[0].account_id)
            {
                continue;
            }

            let Some(cached_avg_px) = position_avg_px(positions, divides_notional_by_price) else {
                return false;
            };

            // The coarsest reported precision bounds the rounding in the side's weighted average
            let venue_precision = reports
                .iter()
                .filter_map(|report| report.avg_px_open_precision)
                .min();

            if !position_prices_match(cached_avg_px, venue_avg_px, None, venue_precision) {
                return false;
            }
        }

        true
    }

    fn retained_fill_state(&self) -> RetainedFillState {
        let cache = self.cache.borrow();
        let positions = cache.positions(None, None, None, None, None);
        let mut fill_keys = IndexSet::new();
        let mut missing_order_ids = IndexSet::new();
        let mut missing_venue_order_ids = IndexSet::new();
        let mut netting_lifecycle_starts = IndexMap::new();

        for position in positions {
            for fill in &position.events {
                fill_keys.insert((position.account_id, position.instrument_id, fill.trade_id));

                if cache.order(&fill.client_order_id).is_none() {
                    missing_order_ids.insert((
                        position.account_id,
                        position.instrument_id,
                        fill.client_order_id,
                    ));
                    missing_venue_order_ids.insert((
                        position.account_id,
                        position.instrument_id,
                        fill.venue_order_id,
                    ));
                }
            }

            if cache.oms_type(&position.id) == Some(OmsType::Netting) {
                netting_lifecycle_starts.insert(
                    (
                        position.account_id,
                        position.instrument_id,
                        position.strategy_id,
                    ),
                    position.ts_opened,
                );
            }
        }

        RetainedFillState {
            fill_keys,
            missing_order_ids,
            missing_venue_order_ids,
            netting_lifecycle_starts,
        }
    }

    fn order_only_ids(
        &self,
        mass_status: &ExecutionMassStatus,
        order_reports: &IndexMap<VenueOrderId, OrderStatusReport>,
        fill_reports: &IndexMap<VenueOrderId, Vec<FillReport>>,
    ) -> IndexSet<VenueOrderId> {
        if mass_status.lookback_start().is_none() {
            return IndexSet::new();
        }

        let reported_instruments: IndexSet<InstrumentId> = if self.config.filter_position_reports {
            IndexSet::new()
        } else {
            mass_status
                .position_reports()
                .into_iter()
                .filter(|(instrument_id, reports)| {
                    !reports.is_empty() && self.should_reconcile_position_snapshot(instrument_id)
                })
                .map(|(instrument_id, _)| instrument_id)
                .collect()
        };

        let mut venue_order_ids = IndexSet::new();

        for (venue_order_id, report) in order_reports {
            if report.filled_qty.is_zero() || reported_instruments.contains(&report.instrument_id) {
                continue;
            }

            venue_order_ids.insert(*venue_order_id);
        }

        for (venue_order_id, fills) in fill_reports {
            let Some(fill) = fills.first() else {
                continue;
            };

            if reported_instruments.contains(&fill.instrument_id) {
                continue;
            }

            venue_order_ids.insert(*venue_order_id);
        }

        venue_order_ids
    }

    fn fill_reduces_position(&self, fill: &OrderFilled, engine: &ExecutionEngine) -> bool {
        let Some(position_id) = engine.reconciliation_position_id(fill) else {
            return false;
        };

        let cache = self.cache.borrow();

        let Some(order) = cache.order(&fill.client_order_id) else {
            return false;
        };

        if order.order_side() != fill.order_side
            || !matches!(has_active_inferred_fill(&order), Ok(false))
        {
            return false;
        }

        cache.position_ref(&position_id).is_some_and(|position| {
            position.is_open()
                && !position.is_settled()
                && position.instrument_id == fill.instrument_id
                && position.account_id == fill.account_id
                && position.closing_order_side() == Some(fill.order_side)
                && fill.last_qty <= position.quantity
                && fill.ts_event >= position.ts_opened
                && !position.trade_ids.contains(&fill.trade_id)
        })
    }

    fn validate_mass_status_order_sources(
        &self,
        mass_status: &ExecutionMassStatus,
    ) -> anyhow::Result<()> {
        let cache = self.cache.borrow();
        let mut checked_client_order_ids = IndexSet::new();
        let mut missing_origins: Vec<ClientOrderId> = Vec::new();
        let mut mismatched_origins: Vec<(ClientOrderId, ClientId)> = Vec::new();

        let mut validate_report_source =
            |direct_client_order_id: Option<ClientOrderId>, venue_order_id: VenueOrderId| {
                let direct_client_order_id = direct_client_order_id
                    .filter(|client_order_id| cache.order_exists(client_order_id));
                let indexed_client_order_id = cache
                    .client_order_id(&venue_order_id)
                    .copied()
                    .filter(|client_order_id| cache.order_exists(client_order_id));

                for client_order_id in [direct_client_order_id, indexed_client_order_id]
                    .into_iter()
                    .flatten()
                    .filter(|client_order_id| checked_client_order_ids.insert(*client_order_id))
                {
                    match cache.client_id(&client_order_id) {
                        Some(cached_client_id) if *cached_client_id == mass_status.client_id => {}
                        Some(cached_client_id) => {
                            mismatched_origins.push((client_order_id, *cached_client_id));
                        }
                        None => missing_origins.push(client_order_id),
                    }
                }
            };

        for report in mass_status.order_reports().values() {
            validate_report_source(report.client_order_id, report.venue_order_id);
        }

        for fills in mass_status.fill_reports().values() {
            for fill in fills {
                validate_report_source(fill.client_order_id, fill.venue_order_id);
            }
        }

        if !mismatched_origins.is_empty() {
            let samples = format_log_samples(&mismatched_origins, |(client_order_id, cached)| {
                format!("{client_order_id} -> {cached}")
            });

            anyhow::bail!(
                "Found {} cached order(s) with an execution client origin conflicting with \
                 mass status client {} ({})",
                mismatched_origins.len(),
                mass_status.client_id,
                samples,
            );
        }

        if !missing_origins.is_empty() {
            let samples = format_log_samples(&missing_origins, ToString::to_string);

            log::warn!(
                "Found {} cached order(s) without an execution client origin ({}): \
                 continuing reconciliation against mass status client {} for compatibility \
                 with existing cache data",
                missing_origins.len(),
                samples,
                mass_status.client_id,
            );
        }

        Ok(())
    }

    /// Checks inflight orders and returns resolution events and intermediate venue queries.
    ///
    /// For retries below `inflight_max_retries`, generates `QueryOrder` commands to poll
    /// the venue for the order's current status. At max retries, generates terminal events
    /// (rejection or cancellation) based on the order's status. Orders never accepted are
    /// retained when the recovery policy or their client requires definitive venue evidence.
    /// Under `RetainUnresolved`, a pending cancel or update on an accepted order generates
    /// command rejections which return it to its open status.
    pub fn check_inflight_orders(&mut self) -> InflightCheckResult {
        let mut result = InflightCheckResult::default();
        let now = dst::time::Instant::now();
        let threshold = Duration::from_millis(self.config().inflight_threshold_ms);

        let mut to_check = Vec::new();

        for (client_order_id, check) in &self.order_inflight_checks {
            if now
                .checked_duration_since(check.submitted_at)
                .is_some_and(|elapsed| elapsed > threshold)
            {
                to_check.push(*client_order_id);
            }
        }

        for client_order_id in to_check {
            self.confirm_submission_outcome(&client_order_id);

            if self
                .config
                .filtered_client_order_ids
                .contains(&client_order_id)
            {
                self.clear_recon_tracking(&client_order_id, true);
                continue;
            }

            if self.order_query_pending.contains(&client_order_id) {
                continue;
            }

            let Some(check) = self.order_inflight_checks.get_mut(&client_order_id) else {
                continue;
            };

            if let Some(last_query_at) = check.last_query_at
                && now
                    .checked_duration_since(last_query_at)
                    .is_none_or(|elapsed| elapsed < threshold)
            {
                continue;
            }

            check.retry_count += 1;
            check.last_query_at = Some(now);
            self.order_query_recency.mark(client_order_id);
            let retry_count = check.retry_count;
            self.order_recon_retries
                .insert(client_order_id, retry_count);

            if retry_count < self.config.inflight_max_retries {
                // Intermediate retry: query the venue for current order status
                if let Some(order) = self.get_order(client_order_id) {
                    let ts_now = self.clock.borrow().timestamp_ns();
                    let client_id = self.cache.borrow().client_id(&client_order_id).copied();
                    let query = Self::create_order_query(&order, client_id, ts_now);
                    result.queries.push(query);
                }

                continue;
            }

            if self.exhaust_submission(
                client_order_id,
                SubmissionRecoverySource::Inflight,
                retry_count,
            ) {
                continue;
            }

            let ts_now = self.clock.borrow().timestamp_ns();
            if let Some(order) = self.get_order(client_order_id) {
                let events = self.resolve_inflight_timeout(&order, ts_now);
                result.events.extend(events);
            }

            self.clear_recon_tracking(&client_order_id, true);
        }

        result
    }

    fn resolve_inflight_timeout(&self, order: &OrderAny, ts_now: UnixNanos) -> Vec<OrderEventAny> {
        match order.status() {
            // Generate rejection for submitted orders that never got accepted
            OrderStatus::Submitted => {
                create_reconciliation_rejected(order, Some(INFLIGHT_TIMEOUT_REASON), ts_now)
                    .into_iter()
                    .collect()
            }
            _ if order.has_pending_update_command() || order.has_pending_cancel_command() => {
                if self.config.submission_recovery_policy
                    == SubmissionRecoveryPolicy::RetainUnresolved
                {
                    // Retention restores the pre-command status for later venue evidence
                    create_reconciliation_command_rejections(order, INFLIGHT_TIMEOUT_REASON, ts_now)
                } else if !order.filled_qty().is_zero() && order.filled_qty() >= order.quantity() {
                    // Already filled to or beyond confirmed quantity: settle as Filled without
                    // fabricating a new confirmed quantity
                    vec![create_reconciliation_filled_update(order, ts_now)]
                } else {
                    // Generate cancellation for orders stuck in pending modify/cancel
                    let canceled = create_reconciliation_canceled(
                        order,
                        Some(INFLIGHT_TIMEOUT_REASON),
                        ts_now,
                    );
                    vec![canceled]
                }
            }
            // Order already resolved
            _ => Vec::new(),
        }
    }

    pub(crate) fn register_submission_retention(&mut self, client: &dyn ExecutionClient) {
        if client.retain_unresolved_submissions() {
            self.submission_retention
                .insert(client.client_id(), client.account_id());
        }
    }

    fn submission_retention_enabled(
        &self,
        client_order_id: ClientOrderId,
        client_id: Option<ClientId>,
    ) -> bool {
        if self.config.submission_recovery_policy == SubmissionRecoveryPolicy::RetainUnresolved {
            return true;
        }

        if self.submission_retention.is_empty() {
            return false;
        }

        let cache = self.cache.borrow();

        if let Some(client_id) = client_id.or_else(|| cache.client_id(&client_order_id).copied()) {
            return self.submission_retention.contains_key(&client_id);
        }

        cache
            .order_ref(&client_order_id)
            .and_then(|order| order.account_id())
            .is_some_and(|account_id| {
                self.submission_retention
                    .values()
                    .any(|id| *id == account_id)
            })
    }

    fn submission_is_retained(&self, client_order_id: ClientOrderId) -> bool {
        self.submissions
            .get(&client_order_id)
            .is_some_and(|submission| submission.exhausted)
            && self.submission_recovery_pending(client_order_id)
    }

    fn filtered_open_orders_for_reconciliation(&self) -> Vec<OrderAny> {
        let cache = self.cache.borrow();
        let mut orders = cache.orders_open(None, None, None, None, None);
        orders.extend(cache.orders_inflight(None, None, None, None, None));
        let mut seen_client_order_ids = IndexSet::new();
        orders
            .into_iter()
            .filter(|order| {
                seen_client_order_ids.insert(order.client_order_id())
                    && !self.submission_is_retained(order.client_order_id())
                    && !self
                        .config
                        .filtered_client_order_ids
                        .contains(&order.client_order_id())
                    && self.should_reconcile_instrument(&order.instrument_id())
            })
            .map(|order| order.clone())
            .collect()
    }

    fn open_position_keys_for_reconciliation(&self) -> IndexSet<InstrumentAccountKey> {
        let cache = self.cache.borrow();
        let positions = cache.positions_open(None, None, None, None, None);
        let mut position_keys = IndexSet::new();

        for position in positions {
            if !self.should_reconcile_instrument(&position.instrument_id) {
                continue;
            }

            position_keys.insert((position.instrument_id, position.account_id));
        }

        position_keys
    }

    /// Collects open-order reports and targeted follow-ups, returning reconciliation events.
    ///
    /// Apply the returned events with [`Self::process_order_event`] to account for startup fills.
    pub async fn check_open_orders(
        &mut self,
        clients: &[&dyn ExecutionClient],
    ) -> Vec<OrderEventAny> {
        log::debug!("Checking order consistency between cached-state and venues");

        let check = self.prepare_open_order_report_check(UUID4::new(), clients);
        let mut all_reports = Vec::new();
        let mut queried_clients = IndexSet::new();
        let mut failed_clients = IndexSet::new();

        for client in clients {
            let client_id = client.client_id();
            queried_clients.insert(client_id);

            match client.generate_order_status_reports(&check.command).await {
                Ok(reports) => {
                    all_reports.extend(
                        reports
                            .into_iter()
                            .map(|report| SourcedOrderStatusReport { client_id, report }),
                    );
                }
                Err(e) => {
                    failed_clients.insert(client_id);
                    log::warn!("Failed to query order reports from {client_id}: {e}");
                }
            }
        }

        let result = self.reconcile_open_order_reports(
            &check,
            all_reports,
            &queried_clients,
            &failed_clients,
            clients,
        );

        let mut events = result.events;

        if !result.targeted_queries.is_empty() {
            let query_delay =
                Duration::from_millis(u64::from(self.config.single_order_query_delay_ms));
            let query_results =
                request_targeted_order_reports(result.targeted_queries, clients, query_delay).await;
            events.extend(self.reconcile_targeted_order_reports(query_results, clients));
        }

        events
    }

    /// Prepares a bulk open-order report request and snapshots cached open orders.
    pub(crate) fn prepare_open_order_report_check(
        &mut self,
        command_id: UUID4,
        clients: &[&dyn ExecutionClient],
    ) -> OpenOrderReportCheck {
        for client in clients {
            self.register_submission_retention(*client);
        }

        let filtered_orders = self.filtered_open_orders_for_reconciliation();
        let active_order_ids: IndexSet<ClientOrderId> =
            filtered_orders.iter().map(Order::client_order_id).collect();
        self.order_coverage_warnings
            .retain(|client_order_id| active_order_ids.contains(client_order_id));
        self.order_lookback_warnings
            .retain(|client_order_id| active_order_ids.contains(client_order_id));
        self.order_coverage_unresolved
            .retain(|client_order_id| active_order_ids.contains(client_order_id));

        let mut client_coverage = IndexMap::new();

        for order in &filtered_orders {
            let client_order_id = order.client_order_id();
            let coverage = self.resolve_order_report_client_coverage(order, clients);
            match &coverage {
                ReportClientCoverage::Resolved(_) => {
                    if self
                        .order_coverage_unresolved
                        .shift_remove(&client_order_id)
                    {
                        self.order_coverage_warnings.shift_remove(&client_order_id);
                    }
                }
                ReportClientCoverage::Unavailable(_) | ReportClientCoverage::Unresolved => {
                    self.order_coverage_unresolved.insert(client_order_id);
                }
            }

            client_coverage.insert(client_order_id, coverage);
        }

        log::debug!(
            "Found {} order{} open in cache",
            filtered_orders.len(),
            if filtered_orders.len() == 1 { "" } else { "s" }
        );

        let ts_now = self.clock.borrow().timestamp_ns();
        let start = self
            .config
            .open_check_lookback_mins
            .map(DurationNanos::from_mins)
            .map(|lookback| ts_now.saturating_sub(lookback));

        let mut command = GenerateOrderStatusReports::new(
            command_id,
            ts_now,
            self.config.open_check_open_only,
            None,
            start,
            None,
            None,
            None,
            None,
        );

        command.log_receipt_level = LogLevel::Debug;

        OpenOrderReportCheck {
            command,
            filtered_orders,
            client_coverage,
        }
    }

    fn resolve_order_report_client_coverage(
        &self,
        order: &OrderAny,
        clients: &[&dyn ExecutionClient],
    ) -> ReportClientCoverage {
        let instrument_id = order.instrument_id();
        let owner = self
            .cache
            .borrow()
            .client_id(&order.client_order_id())
            .copied();

        if let Some(client_id) = owner {
            let client_ids = IndexSet::from([client_id]);
            if clients.iter().any(|client| {
                client.client_id() == client_id
                    && !client.supports_order_status_query(instrument_id)
            }) {
                return ReportClientCoverage::Unavailable(client_ids);
            }

            return ReportClientCoverage::Resolved(client_ids);
        }

        let client_ids = responsible_client_ids(order.account_id(), instrument_id.venue, clients);
        if client_ids.is_empty() {
            ReportClientCoverage::Unresolved
        } else {
            ReportClientCoverage::Resolved(client_ids)
        }
    }

    /// Builds throttled per-order venue queries for fallback open-order reconciliation.
    pub fn check_open_order_queries(&mut self) -> Vec<TradingCommand> {
        let now = dst::time::Instant::now();
        let query_delay = Duration::from_millis(u64::from(self.config.single_order_query_delay_ms));
        let query_limit = self.config.max_single_order_queries_per_cycle as usize;
        if query_limit == 0 {
            return Vec::new();
        }

        let mut filtered_orders = self.filtered_open_orders_for_reconciliation();
        filtered_orders.sort_by_key(|order| self.order_query_priority(order));

        let mut queries = Vec::new();
        for order in filtered_orders {
            if queries.len() >= query_limit {
                break;
            }

            let client_order_id = order.client_order_id();
            let threshold = Duration::from(self.config.open_check_threshold_ns);

            if let Some(elapsed) = self.order_activity.elapsed_at(&client_order_id, now)
                && elapsed < threshold
            {
                let elapsed_ms = elapsed.as_millis();
                let threshold_ms = threshold.as_millis();
                log::debug!(
                    "Deferring open order query for {client_order_id}: recent local activity \
                     ({elapsed_ms}ms < threshold={threshold_ms}ms)",
                );
                continue;
            }

            if self
                .order_query_recency
                .within_at(&client_order_id, now, query_delay)
            {
                continue;
            }

            self.order_query_recency.mark(client_order_id);
            let client_id = self.cache.borrow().client_id(&client_order_id).copied();
            let ts_now = self.clock.borrow().timestamp_ns();
            let query = Self::create_order_query(&order, client_id, ts_now);
            queries.push(query);
        }

        queries
    }

    fn order_query_priority(
        &self,
        order: &OrderAny,
    ) -> (Option<dst::time::Instant>, ClientOrderId) {
        let client_order_id = order.client_order_id();

        (
            self.order_query_recency.last_marked(&client_order_id),
            client_order_id,
        )
    }

    fn create_order_query(
        order: &OrderAny,
        client_id: Option<ClientId>,
        ts_now: UnixNanos,
    ) -> TradingCommand {
        TradingCommand::QueryOrder(QueryOrder::new(
            order.trader_id(),
            client_id,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.venue_order_id(),
            UUID4::new(),
            ts_now,
            None,
            None, // correlation_id
            None, // causation_id
        ))
    }

    /// Reconciles bulk open-order report responses against a cached order snapshot.
    pub(crate) fn reconcile_open_order_reports(
        &mut self,
        check: &OpenOrderReportCheck,
        all_reports: Vec<SourcedOrderStatusReport>,
        queried_clients: &IndexSet<ClientId>,
        failed_clients: &IndexSet<ClientId>,
        clients: &[&dyn ExecutionClient],
    ) -> OpenOrderReconciliationResult {
        let mut venue_reported_ids = IndexSet::new();
        let mut events = Vec::new();
        let mut targeted_candidates = Vec::new();

        for sourced in all_reports {
            let report = sourced.report;
            if self.should_skip_order_report(&report) {
                continue;
            }

            let order = self.cache.borrow().cached_order_for_runtime_report(
                report.client_order_id,
                report.venue_order_id,
                report.account_id,
                report.instrument_id,
            );

            let order = match order {
                Ok(Some(order))
                    if !self
                        .config
                        .filtered_client_order_ids
                        .contains(&order.client_order_id()) =>
                {
                    order
                }
                Ok(_) => continue,
                Err(e) => {
                    log::warn!(
                        "Deferring periodic reconciliation for {}: {e}",
                        report.venue_order_id
                    );
                    continue;
                }
            };

            let client_order_id = order.client_order_id();
            venue_reported_ids.insert(client_order_id);
            self.order_coverage_warnings.shift_remove(&client_order_id);
            self.order_lookback_warnings.shift_remove(&client_order_id);

            // A positive report, including one mapped by venue order ID, is proof the venue
            // still knows the order: reset the missing-order ladder so only consecutive misses
            // accumulate (mirrors the Python engine's per-report clear).
            self.order_recon_retries.shift_remove(&client_order_id);

            // Check for recent local activity to avoid race conditions with in-flight fills
            let threshold = Duration::from(self.config.open_check_threshold_ns);
            let activity_elapsed = self.order_activity.elapsed(&client_order_id);
            self.confirm_submitted_report(&report);

            if let Some(elapsed) = activity_elapsed
                && elapsed < threshold
            {
                let elapsed_ms = elapsed.as_millis();
                let threshold_ms = threshold.as_millis();
                log::debug!(
                    "Deferring reconciliation for {client_order_id}: recent local activity ({elapsed_ms}ms < threshold={threshold_ms}ms)",
                );
                continue;
            }

            let instrument = self.get_instrument(&report.instrument_id);

            let commission_client = report_client(clients, sourced.client_id);

            if order_report_has_missing_fills(
                &report,
                order.filled_qty(),
                commission_client.is_some_and(ExecutionClient::requires_authoritative_fills),
            ) {
                let responsible_clients = IndexSet::from([sourced.client_id]);
                targeted_candidates.push(TargetedOrderCandidate {
                    order,
                    responsible_clients,
                    report: Some(report),
                });

                continue;
            }

            match self.reconcile_order_report(
                &order,
                &report,
                instrument.as_ref(),
                commission_client,
            ) {
                Ok(order_events) => events.extend(order_events),
                Err(e) => log::error!(
                    "Deferring reconciliation for {client_order_id}: order reconciliation failed: {e}"
                ),
            }
        }

        for client_order_id in self.missing_order_ids(check, &venue_reported_ids) {
            let Some(responsible_clients) = self.missing_order_query_clients(
                client_order_id,
                check,
                queried_clients,
                failed_clients,
            ) else {
                continue;
            };

            if let Some(order) = self.prepare_missing_order_query(client_order_id) {
                targeted_candidates.push(TargetedOrderCandidate {
                    order,
                    responsible_clients: responsible_clients.clone(),
                    report: None,
                });
            }
        }

        let targeted_queries = self.plan_targeted_order_queries(targeted_candidates);

        OpenOrderReconciliationResult {
            events,
            targeted_queries,
        }
    }

    fn missing_order_ids(
        &mut self,
        check: &OpenOrderReportCheck,
        venue_reported_ids: &IndexSet<ClientOrderId>,
    ) -> Vec<ClientOrderId> {
        let mut missing = Vec::new();

        for order in &check.filtered_orders {
            let client_order_id = order.client_order_id();
            if venue_reported_ids.contains(&client_order_id) {
                continue;
            }

            match check.command.start {
                Some(cutoff) if order.ts_last() < cutoff => {
                    if self.order_lookback_warnings.insert(client_order_id) {
                        log::warn!(
                            "Skipping missing-order reconciliation for {client_order_id}: last update predates open-check lookback"
                        );
                    }

                    continue;
                }
                Some(_) => {
                    self.order_lookback_warnings.shift_remove(&client_order_id);
                }
                None => {}
            }

            missing.push(client_order_id);
        }

        missing
    }

    fn missing_order_query_clients<'a>(
        &mut self,
        client_order_id: ClientOrderId,
        check: &'a OpenOrderReportCheck,
        queried_clients: &IndexSet<ClientId>,
        failed_clients: &IndexSet<ClientId>,
    ) -> Option<&'a IndexSet<ClientId>> {
        let responsible_clients = match check.client_coverage.get(&client_order_id) {
            Some(ReportClientCoverage::Resolved(responsible_clients))
                if !responsible_clients.is_empty() =>
            {
                responsible_clients
            }
            coverage if self.order_coverage_warnings.insert(client_order_id) => {
                let reason = match coverage {
                    Some(ReportClientCoverage::Unavailable(_)) => {
                        "cached execution client excludes the instrument from targeted status queries"
                    }
                    _ => "responsible execution client coverage is unresolved",
                };

                log::warn!("Skipping order reconciliation for {client_order_id}: {reason}");
                return None;
            }
            _ => return None,
        };

        let missing_clients = responsible_clients
            .difference(queried_clients)
            .copied()
            .collect::<IndexSet<_>>();

        if !missing_clients.is_empty() {
            if self.order_coverage_warnings.insert(client_order_id) {
                log::warn!(
                    "Skipping order reconciliation for {client_order_id}: responsible execution clients were not queried: {missing_clients:?}"
                );
            }

            return None;
        }

        let failed_responsible_clients = responsible_clients
            .intersection(failed_clients)
            .copied()
            .collect::<IndexSet<_>>();

        if !failed_responsible_clients.is_empty() {
            if !self.config.open_check_open_only
                || self.order_coverage_warnings.insert(client_order_id)
            {
                log::warn!(
                    "Skipping order reconciliation for {client_order_id}: failed to query responsible execution clients: {failed_responsible_clients:?}"
                );
            }

            return None;
        }

        self.order_coverage_warnings.shift_remove(&client_order_id);
        Some(responsible_clients)
    }

    fn plan_targeted_order_queries(
        &mut self,
        mut candidates: Vec<TargetedOrderCandidate>,
    ) -> Vec<TargetedOrderQuery> {
        candidates.sort_by_key(|candidate| self.order_query_priority(&candidate.order));

        let query_limit = self.config.max_single_order_queries_per_cycle as usize;
        let mut planned_queries = 0_usize;
        let mut cap_deferred_orders = 0_usize;
        let mut targeted_queries = Vec::new();

        for TargetedOrderCandidate {
            order,
            responsible_clients,
            report,
        } in candidates
        {
            let client_order_id = order.client_order_id();

            let required_queries = responsible_clients.len();
            let exceeds_query_limit = planned_queries + required_queries > query_limit;
            let can_run_oversized_group = planned_queries == 0 && query_limit > 0;
            if required_queries == 0 || (exceeds_query_limit && !can_run_oversized_group) {
                cap_deferred_orders += 1;
                continue;
            }

            if required_queries > query_limit {
                log::warn!(
                    "Targeted order query for {client_order_id} requires {required_queries} responsible clients, exceeding the per-cycle limit {query_limit} to avoid indefinite deferral"
                );
            }

            planned_queries += required_queries;

            if self.config.open_check_open_only && report.is_none() {
                self.order_recon_retries.shift_remove(&client_order_id);
            }

            self.order_query_recency.mark(client_order_id);
            self.order_query_pending.insert(client_order_id);
            let command_id = UUID4::new();
            let ts_now = self.clock.borrow().timestamp_ns();

            let command = GenerateOrderStatusReport::new(
                command_id,
                ts_now,
                Some(order.instrument_id()),
                Some(client_order_id),
                order.venue_order_id(),
                None,
                None,
                None,
            );

            targeted_queries.push(TargetedOrderQuery {
                client_order_id,
                responsible_clients,
                report,
                filled_qty: order.filled_qty(),
                command,
            });
        }

        if cap_deferred_orders > 0 {
            log::warn!(
                "Reached max single-order queries ({query_limit}) this cycle, deferring {cap_deferred_orders} order(s)"
            );
        }

        targeted_queries
    }

    /// Reconciles targeted reports, using absence only in full-history mode.
    pub(crate) fn reconcile_targeted_order_reports(
        &mut self,
        results: Vec<TargetedOrderReportResult>,
        clients: &[&dyn ExecutionClient],
    ) -> Vec<OrderEventAny> {
        let mut events = Vec::new();
        let mut fill_queue = ReconciliationFillQueue::default();

        for result in results {
            let client_order_id = result.client_order_id;
            self.remove_targeted_order_queries(&[client_order_id]);

            if let Some(SourcedOrderStatusReport { client_id, report }) = result.report {
                self.order_recon_retries.shift_remove(&client_order_id);
                self.order_coverage_warnings.shift_remove(&client_order_id);

                let Some(order) = self.get_order(client_order_id) else {
                    continue;
                };

                let instrument = self.get_instrument(&report.instrument_id);

                let commission_client = report_client(clients, client_id);

                log::info!(
                    color = LogColor::Blue as u8;
                    "Found {client_order_id} via targeted order status query: {}",
                    report.order_status,
                );

                let fills = result.fills.iter().collect::<Vec<_>>();
                events.extend(self.reconcile_order_with_fills(
                    false,
                    &order,
                    &report,
                    &fills,
                    instrument.as_ref(),
                    &mut fill_queue,
                    commission_client,
                ));
                continue;
            }

            if self.config.open_check_open_only {
                if result.coverage_complete {
                    log::warn!(
                        "Keeping {client_order_id} open: targeted order status query found no report; absence is not terminal evidence in open-only mode"
                    );
                }
            } else if result.coverage_complete {
                events.extend(self.resolve_missing_order(client_order_id));
            } else {
                log::warn!(
                    "Deferring missing-order resolution for {client_order_id}: targeted order status coverage was incomplete"
                );
            }
        }

        sort_reconciliation_events(&mut events);
        events
    }

    /// Collects position reports and returns synthetic discrepancy events.
    ///
    /// Registers each client's tolerance before evaluating its reports. Apply the returned events
    /// with [`Self::process_order_event`]. The live node queries authoritative fills before synthetic fallback.
    pub async fn check_positions_consistency(
        &mut self,
        clients: &[&dyn ExecutionClient],
    ) -> Vec<OrderEventAny> {
        let check = self.prepare_position_report_check(UUID4::new(), clients);
        let mut reports = Vec::new();
        let mut queried_clients = IndexSet::new();
        let mut failed_clients = IndexSet::new();

        for client in clients {
            let client_id = client.client_id();
            queried_clients.insert(client_id);
            self.set_position_reconciliation_tolerance(
                client.account_id(),
                client.position_reconciliation_tolerance(),
            );

            match client
                .generate_position_status_reports(&check.command)
                .await
            {
                Ok(client_reports) => {
                    reports.extend(client_reports);
                }
                Err(e) => {
                    failed_clients.insert(client_id);
                    log::warn!("Failed to query position reports from {client_id}: {e}");
                }
            }
        }

        let active_keys = self
            .open_position_keys_for_reconciliation()
            .into_iter()
            .chain(reports.iter().filter_map(|report| {
                (self.should_reconcile_instrument(&report.instrument_id)
                    && report.signed_decimal_qty != Decimal::ZERO)
                    .then_some((report.instrument_id, report.account_id))
            }))
            .collect();

        let events = self.reconcile_position_reports_with_source(
            &check,
            reports,
            &queried_clients,
            &failed_clients,
            |(instrument_id, account_id)| {
                let mut matching = clients.iter().filter(|client| {
                    client.account_id() == account_id
                        && client.handles_order_venue(instrument_id.venue)
                });

                let client_id = matching.next()?.client_id();
                matching.next().is_none().then_some(client_id)
            },
        );

        // Global pruning requires unfiltered reports; flat reports must not preserve stale retries
        self.retain_position_reconciliation(&active_keys);

        events
    }

    /// Prepares a bulk position report request and records client coverage.
    ///
    /// Snapshots all activity revisions, including keys without open cached positions, so venue-only
    /// positions can be checked against activity that predates the request.
    #[must_use]
    pub fn prepare_position_report_check(
        &self,
        command_id: UUID4,
        clients: &[&dyn ExecutionClient],
    ) -> PositionReportCheck {
        let position_keys = self.open_position_keys_for_reconciliation();

        let client_coverage = position_keys
            .iter()
            .map(|key| (*key, resolve_position_report_client_coverage(*key, clients)))
            .collect();

        let mut activity_revisions = self.position_activity_revisions.clone();
        for key in &position_keys {
            activity_revisions.entry(*key).or_default();
        }

        log::debug!(
            "Found {} unique instrument/account combination{} with open positions",
            position_keys.len(),
            if position_keys.len() == 1 { "" } else { "s" }
        );

        let ts_now = self.clock.borrow().timestamp_ns();

        let mut command = GeneratePositionStatusReports::new(
            command_id, ts_now, None, // instrument_id - query all
            None, // start
            None, // end
            None, // params
            None, // correlation_id
            None, // causation_id
        );

        command.log_receipt_level = LogLevel::Debug;

        PositionReportCheck {
            command,
            client_coverage,
            activity_revisions,
        }
    }

    /// Plans fill queries for settled position discrepancies with complete client coverage.
    ///
    /// Requires an unfiltered check and report snapshot for pruning. Coverage keys and nonflat
    /// venue reports retain retry state.
    pub fn plan_position_fill_reports(
        &mut self,
        check: &mut PositionReportCheck,
        reports: &[PositionStatusReport],
        queried_clients: &IndexSet<ClientId>,
        failed_clients: &IndexSet<ClientId>,
        clients: &[&dyn ExecutionClient],
    ) -> PositionFillReportPlan {
        let venue_positions = self.group_position_reports(reports.iter().cloned());

        let keys = check
            .client_coverage
            .keys()
            .copied()
            .chain(venue_positions.iter().filter_map(|(key, reports)| {
                reports
                    .iter()
                    .any(|report| report.signed_decimal_qty != Decimal::ZERO)
                    .then_some(*key)
            }))
            .collect::<IndexSet<_>>();

        let query_end = self.timestamp_ns();
        let lookback = DurationNanos::from_mins(self.config.position_check_lookback_mins);
        let query_start = query_end.saturating_sub(lookback);
        let mut discrepancy_keys = IndexSet::new();
        let mut queries = Vec::new();

        for &key in &keys {
            let coverage = check
                .client_coverage
                .entry(key)
                .or_insert_with(|| resolve_position_report_client_coverage(key, clients));
            let prepared_revision = *check.activity_revisions.entry(key).or_default();
            let venue_reports = venue_positions.get(&key).map_or_default(Vec::as_slice);
            let comparison = self.position_quantity_comparison(key, venue_reports);
            let tolerance = self.position_reconciliation_tolerance(key.1);
            // A partial settlement can leave offsetting positions with no net discrepancy
            let partial_settlement = !comparison.cached_positions.is_empty()
                && option_is_settled(&self.cache.borrow(), key.1, key.0);

            if comparison.quantities_match(tolerance) && !partial_settlement {
                self.clear_position_reconciliation(&key);
                continue;
            }

            discrepancy_keys.insert(key);

            if self.position_activity_revision(&key) > prepared_revision
                || self.position_activity_is_recent(&key)
            {
                continue;
            }

            let report_shape = comparison.report_shape();
            let retries = self.position_reconciliation_retries(&key, report_shape);
            if retries >= self.config().position_check_retries {
                continue;
            }

            let responsible_clients = match coverage {
                ReportClientCoverage::Resolved(responsible_clients) => responsible_clients,

                // Coverage only decides whether an absent report proves a flat position
                ReportClientCoverage::Unavailable(responsible_clients)
                    if !venue_reports.is_empty() =>
                {
                    responsible_clients
                }
                ReportClientCoverage::Unavailable(_) => {
                    log::debug!(
                        "Skipping fill report query for {}/{}: responsible execution client coverage is unavailable",
                        key.0,
                        key.1,
                    );
                    continue;
                }
                ReportClientCoverage::Unresolved => {
                    log::warn!(
                        "Skipping fill report query for {}/{}: responsible execution client coverage is unresolved",
                        key.0,
                        key.1,
                    );
                    continue;
                }
            };

            if responsible_clients.is_empty()
                || !responsible_clients.is_subset(queried_clients)
                || !responsible_clients.is_disjoint(failed_clients)
            {
                log::warn!(
                    "Skipping fill report query for {}/{}: responsible position report coverage is incomplete",
                    key.0,
                    key.1,
                );
                continue;
            }

            for client_id in responsible_clients.iter() {
                let mut command = GenerateFillReports::new(
                    UUID4::new(),
                    query_end,
                    Some(key.0),
                    None,
                    Some(query_start),
                    Some(query_end),
                    None,
                    Some(check.command.command_id),
                    None,
                );

                command.log_receipt_level = LogLevel::Debug;
                queries.push(PositionFillReportQuery {
                    key,
                    client_id: *client_id,
                    command,
                });
            }
        }

        self.retain_position_reconciliation(&keys);

        PositionFillReportPlan {
            queries,
            discrepancy_keys,
        }
    }

    /// Checks whether position activity is unchanged since the check was prepared.
    #[must_use]
    pub fn position_report_check_is_current(
        &self,
        check: &PositionReportCheck,
        key: &InstrumentAccountKey,
    ) -> bool {
        check
            .activity_revisions
            .get(key)
            .is_some_and(|revision| self.position_activity_revision(key) == *revision)
    }

    /// Validates fill attribution and supplies a cached position ID when unambiguous.
    ///
    /// Restores recently purged orders and resolves venue-ID placeholders to client order IDs.
    /// Account settlements bypass order attribution.
    ///
    /// # Errors
    ///
    /// Returns an error if cached order or position state conflicts with the fill,
    /// or inferred-fill history cannot be evaluated.
    pub fn prepare_position_fill_report(
        &self,
        report: &mut FillReport,
        venue_reports: &[PositionStatusReport],
    ) -> anyhow::Result<PositionFillReportPreparation> {
        if report.is_settlement {
            return Ok(PositionFillReportPreparation::Ready);
        }

        let order = self.cache.borrow_mut().order_for_runtime_report(
            report.client_order_id,
            report.venue_order_id,
            report.account_id,
            report.instrument_id,
        )?;

        let cache = self.cache();
        let venue_client_order_id = cache.client_order_id(&report.venue_order_id).copied();
        let client_order_id = order
            .as_ref()
            .map(Order::client_order_id)
            .or(report.client_order_id)
            .or(venue_client_order_id);

        if let Some(order) = &order {
            anyhow::ensure!(
                order.order_side() == report.order_side
                    && order.account_id().is_none_or(|id| id == report.account_id)
                    && order.venue_order_id().is_none_or(|venue_order_id| {
                        venue_order_id == report.venue_order_id
                            || (venue_client_order_id == Some(order.client_order_id())
                                && order.venue_order_ids().contains(&&report.venue_order_id))
                    }),
                "fill {} conflicts with cached order {}",
                report.trade_id,
                order.client_order_id(),
            );

            if report.client_order_id.is_some() {
                report.client_order_id = client_order_id;
            }
        }

        let hedge_context = report.venue_position_id.is_some()
            || venue_reports
                .iter()
                .any(|venue_report| venue_report.venue_position_id.is_some());
        let flip = client_order_id
            .map(|id| cache.hedging_flip_position_ids(id))
            .transpose()?
            .flatten();

        let mapped_position_id = flip.map(|ids| ids[1]).or_else(|| {
            client_order_id
                .and_then(|client_order_id| cache.position_id(&client_order_id))
                .copied()
        });

        if hedge_context
            && let (Some(venue_position_id), Some(mapped_position_id)) =
                (report.venue_position_id, mapped_position_id)
        {
            anyhow::ensure!(
                venue_position_id == mapped_position_id
                    || flip.is_some_and(|ids| ids.contains(&venue_position_id)),
                "fill {} position ID {venue_position_id} conflicts with cached order position {mapped_position_id}",
                report.trade_id,
            );
        }

        if let Some(order) = &order
            && has_active_inferred_fill(order)?
        {
            return Ok(PositionFillReportPreparation::InferredOverlap);
        }

        let remaining = order.as_ref().and_then(|order| {
            self.fills_snapshot
                .remaining(order, report.venue_order_id, report.ts_event)
        });

        if !hedge_context && remaining.is_some_and(|(qty, _)| report.last_qty <= qty) {
            return Ok(PositionFillReportPreparation::Ready);
        }

        if fill_precedes_snapshot_reconciled_position(&cache, report) {
            return Ok(PositionFillReportPreparation::SnapshotOverlap);
        }

        if report.venue_position_id.is_none() && flip.is_some() {
            report.venue_position_id = mapped_position_id;
            return Ok(PositionFillReportPreparation::Ready);
        }

        if !hedge_context {
            return Ok(PositionFillReportPreparation::Ready);
        }

        if report.venue_position_id.is_some() {
            return Ok(PositionFillReportPreparation::Ready);
        }

        let Some(position_id) = mapped_position_id else {
            return Ok(PositionFillReportPreparation::Unattributed);
        };

        let position = cache.position(&position_id).ok_or_else(|| {
            anyhow::anyhow!(
                "fill {} maps to position {position_id}, which is not cached",
                report.trade_id,
            )
        })?;

        anyhow::ensure!(
            position.account_id == report.account_id
                && position.instrument_id == report.instrument_id,
            "fill {} maps to position {position_id} with a different account or instrument",
            report.trade_id,
        );
        anyhow::ensure!(
            position.is_open(),
            "fill {} maps to non-open position {position_id}",
            report.trade_id,
        );
        anyhow::ensure!(
            !position.is_opposite_side(report.order_side) || report.last_qty <= position.quantity,
            "fill {} without a venue position ID would cross position {position_id}",
            report.trade_id,
        );

        report.venue_position_id = Some(position_id);
        Ok(PositionFillReportPreparation::Ready)
    }

    /// Records a position-check fill that failed to apply, keeping its first failure time.
    pub fn record_unapplied_fill_report(&mut self, report: &FillReport) {
        let fill_key = fill_report_key(report);
        if !self.fills_unapplied.contains_key(&fill_key) {
            self.fills_unapplied.mark(fill_key);
        }

        let ttl = Duration::from_mins(self.config.position_check_lookback_mins)
            .max(Duration::from_mins(1));
        self.fills_unapplied.prune_older_than(ttl);
    }

    /// Checks whether a fill has stayed unapplied past the position check threshold.
    ///
    /// Only order fills become eligible for synthetic position reconciliation after the threshold.
    #[must_use]
    pub fn is_unapplied_fill_report_expired(&self, report: &FillReport) -> bool {
        if report.is_settlement {
            return false;
        }

        let fill_key = fill_report_key(report);
        let threshold = Duration::from(self.config.position_check_threshold_ns);
        self.fills_unapplied
            .elapsed(&fill_key)
            .is_some_and(|elapsed| elapsed >= threshold)
    }

    /// Checks whether a position or a trade recorded only on its order accounts for the report.
    /// For account settlements, all positions must be closed and the recorded terms must match.
    #[must_use]
    pub fn position_contains_fill_report(&self, report: &FillReport) -> bool {
        let cache = self.cache();
        if report.is_settlement {
            return position_settlement_applied(&cache, report);
        }

        let positions = cache.positions_refs(
            None,
            Some(&report.instrument_id),
            None,
            Some(&report.account_id),
            None,
        );
        position_fill_report_matches(
            &cache,
            report,
            &positions,
            |id| cache.hedging_flip_position_ids(id),
            None,
        )
    }

    #[cfg(feature = "node")]
    pub(crate) fn cached_position_fill_order_id(
        &self,
        report: &FillReport,
    ) -> Option<ClientOrderId> {
        let cache = self.cache();
        report
            .client_order_id
            .or_else(|| cache.client_order_id(&report.venue_order_id).copied())
            .filter(|id| cache.order_exists(id))
    }

    /// Counts leading reports already matched by the current immutable cache snapshot.
    ///
    /// Stops at the first mismatch or account/instrument change. Reuse ends before dispatch.
    #[cfg(feature = "node")]
    pub(crate) fn position_fill_reports_contained_prefix(&self, reports: &[FillReport]) -> usize {
        let Some(first) = reports.first() else {
            return 0;
        };

        if reports.len() == 1 {
            return usize::from(self.position_contains_fill_report(first));
        }

        let cache = self.cache();
        let positions = cache.positions_refs(
            None,
            Some(&first.instrument_id),
            None,
            Some(&first.account_id),
            None,
        );
        let mut replay = IndexMap::new();

        // Reuse is confined to this immutable borrow and ends before any fill dispatch
        let mut flips = IndexMap::new();
        reports
            .iter()
            .take_while(|report| {
                report.instrument_id == first.instrument_id
                    && report.account_id == first.account_id
                    && position_fill_report_matches(
                        &cache,
                        report,
                        &positions,
                        |id| {
                            if let Some(flip) = flips.get(&id) {
                                return Ok(*flip);
                            }

                            let flip = cache.hedging_flip_position_ids(id)?;
                            flips.insert(id, flip);
                            Ok(flip)
                        },
                        Some(&mut replay),
                    )
            })
            .count()
    }

    /// Reconciles cached positions against venue position reports.
    ///
    /// Callers may supply a filtered check and reports without pruning retry state for other positions.
    /// Global pruning is handled by [`Self::plan_position_fill_reports`] and
    /// [`Self::check_positions_consistency`].
    #[must_use]
    pub fn reconcile_position_reports(
        &mut self,
        check: &PositionReportCheck,
        reports: Vec<PositionStatusReport>,
        queried_clients: &IndexSet<ClientId>,
        failed_clients: &IndexSet<ClientId>,
    ) -> Vec<OrderEventAny> {
        let cache = self.cache.clone();
        self.reconcile_position_reports_with_source(
            check,
            reports,
            queried_clients,
            failed_clients,
            |(_, account_id)| {
                cache
                    .borrow()
                    .unique_client_id_for_account(account_id, None)
            },
        )
    }

    pub(crate) fn reconcile_position_reports_with_source(
        &mut self,
        check: &PositionReportCheck,
        reports: Vec<PositionStatusReport>,
        queried_clients: &IndexSet<ClientId>,
        failed_clients: &IndexSet<ClientId>,
        source_client: impl Fn(InstrumentAccountKey) -> Option<ClientId>,
    ) -> Vec<OrderEventAny> {
        log::debug!("Checking position consistency between cached-state and venues");

        let venue_positions = self.group_position_reports(reports);
        let mut events = Vec::new();

        for (key, coverage) in &check.client_coverage {
            let prepared_revision = check
                .activity_revisions
                .get(key)
                .copied()
                .unwrap_or_default();

            if self.position_activity_revision(key) > prepared_revision {
                log::debug!(
                    "Deferring position reconciliation for {}/{}: local activity recorded during report request",
                    key.0,
                    key.1,
                );
                continue;
            }

            let venue_reports = venue_positions.get(key).map_or_default(Vec::as_slice);
            if venue_reports.is_empty()
                && !Self::can_reconcile_absent_position(
                    *key,
                    coverage,
                    queried_clients,
                    failed_clients,
                )
            {
                continue;
            }

            let discrepancy = self.check_position_discrepancy(*key, venue_reports, &source_client);
            events.extend(discrepancy.into_iter().flatten());
        }

        let current_position_keys = self.open_position_keys_for_reconciliation();

        for (key, venue_reports) in &venue_positions {
            if check.client_coverage.contains_key(key)
                || venue_reports
                    .iter()
                    .all(|report| report.signed_decimal_qty == Decimal::ZERO)
            {
                continue;
            }

            if current_position_keys.contains(key) {
                log::debug!(
                    "Deferring position reconciliation for {}/{}: position opened after client coverage was recorded",
                    key.0,
                    key.1,
                );
                continue;
            }

            let discrepancy = self.check_position_discrepancy(*key, venue_reports, &source_client);
            events.extend(discrepancy.into_iter().flatten());
        }

        events
    }

    fn can_reconcile_absent_position(
        (instrument_id, account_id): InstrumentAccountKey,
        coverage: &ReportClientCoverage,
        queried_clients: &IndexSet<ClientId>,
        failed_clients: &IndexSet<ClientId>,
    ) -> bool {
        match coverage {
            ReportClientCoverage::Resolved(responsible_clients)
                if responsible_clients.is_empty() =>
            {
                log::warn!(
                    "Skipping position reconciliation for {instrument_id}/{account_id}: responsible execution client coverage is unresolved"
                );
                false
            }
            ReportClientCoverage::Resolved(responsible_clients)
                if !responsible_clients.is_subset(queried_clients) =>
            {
                log::warn!(
                    "Skipping position reconciliation for {instrument_id}/{account_id}: responsible execution clients were not all queried"
                );
                false
            }
            ReportClientCoverage::Resolved(responsible_clients)
                if !responsible_clients.is_disjoint(failed_clients) =>
            {
                let failed_responsible_clients = responsible_clients
                    .intersection(failed_clients)
                    .copied()
                    .collect::<IndexSet<_>>();
                log::warn!(
                    "Skipping position reconciliation for {instrument_id}/{account_id}: failed to query responsible execution clients: {failed_responsible_clients:?}"
                );
                false
            }
            ReportClientCoverage::Resolved(_) => true,
            ReportClientCoverage::Unavailable(responsible_clients) => {
                log::debug!(
                    "Skipping position reconciliation for {instrument_id}/{account_id}: complete bulk position coverage is unavailable from responsible execution clients: {responsible_clients:?}"
                );
                false
            }
            ReportClientCoverage::Unresolved => {
                log::warn!(
                    "Skipping position reconciliation for {instrument_id}/{account_id}: responsible execution client coverage is unresolved"
                );
                false
            }
        }
    }

    fn group_position_reports(
        &self,
        reports: impl IntoIterator<Item = PositionStatusReport>,
    ) -> IndexMap<InstrumentAccountKey, Vec<PositionStatusReport>> {
        let mut venue_positions: IndexMap<InstrumentAccountKey, Vec<PositionStatusReport>> =
            IndexMap::new();

        for report in reports {
            if !self.should_reconcile_instrument(&report.instrument_id) {
                continue;
            }

            venue_positions
                .entry((report.instrument_id, report.account_id))
                .or_default()
                .push(report);
        }

        venue_positions
            .into_iter()
            .map(|(key, reports)| (key, distinct_position_reports(reports)))
            .collect()
    }

    /// Returns any external order claim for the given instrument ID.
    #[must_use]
    pub fn get_external_order_claim(&self, instrument_id: &InstrumentId) -> Option<StrategyId> {
        self.cache.borrow().external_order_claim(instrument_id)
    }

    /// Claims external orders for a specific strategy and instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument already has a registered claim.
    pub fn claim_external_orders(
        &mut self,
        instrument_id: InstrumentId,
        strategy_id: StrategyId,
    ) -> anyhow::Result<()> {
        self.cache
            .borrow_mut()
            .register_external_order_claims(strategy_id, &[instrument_id])
    }

    /// Observes a local order event and updates tracking state.
    ///
    /// This is the `LiveNode` dispatch path for order events: acknowledgement
    /// events clear reconciliation tracking, fills record position
    /// activity, and every event stamps local activity. The stamp must come
    /// AFTER any [`Self::clear_recon_tracking`] call - that call drops the
    /// local-activity mark, which is the sole grace gate protecting a
    /// just-acknowledged order from missing-order reconciliation while the
    /// venue report lags.
    pub fn observe_order_event(&mut self, event: &OrderEventAny) {
        match event {
            OrderEventAny::Filled(fill) => {
                self.record_position_activity(fill.instrument_id, fill.account_id);
            }
            OrderEventAny::ModifyDenied(event) => {
                self.clear_command_tracking(event.client_order_id, event.causation_id);
            }
            OrderEventAny::CancelDenied(event) => {
                self.clear_command_tracking(event.client_order_id, event.causation_id);
            }
            OrderEventAny::ModifyRejected(event) if event.causation_id.is_some() => {
                self.clear_command_tracking(event.client_order_id, event.causation_id);
            }
            OrderEventAny::ModifyRejected(event) => {
                self.observe_uncorrelated_modify_rejected(event.client_order_id);
            }
            OrderEventAny::CancelRejected(event) if event.causation_id.is_some() => {
                self.clear_command_tracking(event.client_order_id, event.causation_id);
            }
            OrderEventAny::CancelRejected(event) => {
                self.observe_uncorrelated_cancel_rejected(event.client_order_id);
            }
            OrderEventAny::Updated(event) if event.causation_id.is_some() => {
                self.clear_command_tracking(event.client_order_id, event.causation_id);
            }
            OrderEventAny::Updated(event) => {
                self.observe_uncorrelated_order_update(event.client_order_id, event.quantity);
            }
            OrderEventAny::Accepted(_)
            | OrderEventAny::Rejected(_)
            | OrderEventAny::Canceled(_)
            | OrderEventAny::Expired(_)
            | OrderEventAny::Denied(_) => {
                self.clear_recon_tracking(&event.client_order_id(), true);
            }
            _ => {}
        }

        self.record_local_activity(event.client_order_id());
    }

    fn observe_uncorrelated_order_update(
        &mut self,
        client_order_id: ClientOrderId,
        quantity: Quantity,
    ) {
        if !self.has_tracked_commands(client_order_id) {
            self.clear_recon_tracking(&client_order_id, true);
            return;
        }

        let Some(order) = self.get_order(client_order_id) else {
            self.clear_recon_tracking(&client_order_id, true);
            return;
        };

        if !order.has_pending_update_command() {
            if !order.has_pending_cancel_command() {
                self.clear_recon_tracking(&client_order_id, true);
            }

            return;
        }

        let resolved = order.resolved_pending_update_command_ids(quantity);
        if resolved.is_empty() {
            return;
        }

        let remaining = self
            .order_inflight_checks
            .get_mut(&client_order_id)
            .map_or(0, |check| {
                for command_id in resolved {
                    check.remove_command(command_id);
                }

                check.command_ids.len()
            });

        if remaining == 0 && !order.has_pending_cancel_command() {
            self.clear_recon_tracking(&client_order_id, true);
        }
    }

    fn observe_uncorrelated_modify_rejected(&mut self, client_order_id: ClientOrderId) {
        if !self.has_tracked_commands(client_order_id) {
            self.clear_recon_tracking(&client_order_id, true);
            return;
        }

        let Some(order) = self.get_order(client_order_id) else {
            self.clear_recon_tracking(&client_order_id, true);
            return;
        };

        if !order.has_pending_update_command() && !order.has_pending_cancel_command() {
            self.clear_recon_tracking(&client_order_id, true);
            return;
        }

        // An older retained quantity upsize absorbs this rejection ahead of currently pending updates
        if order.has_pending_quantity_upsizes() || !order.has_pending_update_command() {
            return;
        }

        let command_id = order.oldest_pending_update_command_id();
        let remaining = self
            .order_inflight_checks
            .get_mut(&client_order_id)
            .map_or(0, |check| {
                check.remove_command(command_id);
                check.command_ids.len()
            });

        if remaining == 0 {
            self.clear_recon_tracking(&client_order_id, true);
        }
    }

    fn observe_uncorrelated_cancel_rejected(&mut self, client_order_id: ClientOrderId) {
        let Some(order) = self
            .get_order(client_order_id)
            .filter(Order::has_pending_update_command)
        else {
            self.clear_recon_tracking(&client_order_id, true);
            return;
        };

        let update_ids = order.pending_command_ids(Some(OrderStatus::PendingUpdate));
        if update_ids.is_empty() {
            return;
        }

        let remaining = self
            .order_inflight_checks
            .get_mut(&client_order_id)
            .map_or(0, |check| {
                check.command_ids.retain(|id| update_ids.contains(id));
                check.command_ids.len()
            });

        if remaining == 0 {
            self.clear_recon_tracking(&client_order_id, true);
        }
    }

    fn clear_command_tracking(
        &mut self,
        client_order_id: ClientOrderId,
        causation_id: Option<UUID4>,
    ) {
        let Some(command_id) = causation_id else {
            return;
        };

        let Some(check) = self.order_inflight_checks.get_mut(&client_order_id) else {
            return;
        };

        let Some(index) = check.command_ids.iter().position(|id| *id == command_id) else {
            return;
        };

        check.command_ids.remove(index);

        if check.command_ids.is_empty() {
            self.clear_recon_tracking(&client_order_id, true);
        }
    }

    /// Observes an incoming execution report and updates tracking state.
    ///
    /// This should be called **before** the report is dispatched to the execution
    /// engine, so that the manager's state is current when periodic checks run.
    ///
    /// Updates performed per report variant:
    /// - `Order`: updates reconciliation tracking based on order status
    /// - `Fill`: records order activity and advances the position revision once, without marking
    ///   the fill as processed; continuous fill recovery checks this increment after dispatch
    /// - `OrderWithFills`: updates order tracking and records position activity per fill
    /// - `Position`: records position activity
    /// - `MassStatus`: no-op (handled separately via startup reconciliation)
    pub fn observe_execution_report(&mut self, report: &ExecutionReport) {
        match report {
            ExecutionReport::Order(order_report) => {
                self.observe_order_report(order_report, false);
            }
            ExecutionReport::Fill(fill_report) => {
                let client_order_id = fill_report.client_order_id.or_else(|| {
                    self.cache
                        .borrow()
                        .client_order_id(&fill_report.venue_order_id)
                        .copied()
                });

                if let Some(coid) = client_order_id {
                    self.record_local_activity(coid);
                }

                self.record_position_activity(fill_report.instrument_id, fill_report.account_id);
            }
            ExecutionReport::OrderWithFills(order_report, fills) => {
                self.observe_order_report(order_report, true);

                for fill_report in fills {
                    self.record_position_activity(
                        fill_report.instrument_id,
                        fill_report.account_id,
                    );
                }
            }
            ExecutionReport::Position(position_report) => {
                self.record_position_activity(
                    position_report.instrument_id,
                    position_report.account_id,
                );
            }
            ExecutionReport::MassStatus(_) => {
                // Handled separately via reconcile_execution_mass_status
            }
        }
    }

    fn confirm_submitted_report(&mut self, report: &OrderStatusReport) -> bool {
        if report.order_status == OrderStatus::Submitted
            && let Some(client_order_id) = report.client_order_id
            && self.submission_retention_enabled(client_order_id, None)
            && let Some(order) = self.get_order(client_order_id)
            && self
                .submissions
                .get(&client_order_id)
                .is_none_or(|submission| {
                    submission.trader_id == order.trader_id()
                        && submission.strategy_id == order.strategy_id()
                        && submission.instrument_id == order.instrument_id()
                })
            && report.instrument_id == order.instrument_id()
            && order.account_id() == Some(report.account_id)
            && order
                .venue_order_id()
                .is_none_or(|id| id == report.venue_order_id)
            && self
                .cache
                .borrow()
                .client_order_id(&report.venue_order_id)
                .is_none_or(|id| *id == client_order_id)
        {
            if Self::submission_is_unacknowledged(&order) {
                let client_id = self.cache.borrow().client_id(&client_order_id).copied();
                self.track_submission(order.init_event(), client_id);
            }

            if let Some(submission) = self.submissions.get_mut(&client_order_id) {
                submission.venue_confirmed = true;
            }

            self.clear_recon_tracking(&client_order_id, false);
            self.record_local_activity(client_order_id);
            return true;
        }

        false
    }

    fn observe_order_report(&mut self, report: &OrderStatusReport, bundled_fills: bool) {
        if self.confirm_submitted_report(report) {
            return;
        }

        let client_order_id = {
            let cache = self.cache.borrow();
            cache
                .runtime_report_client_order_id(
                    report.client_order_id,
                    report.venue_order_id,
                    report.account_id,
                    report.instrument_id,
                )
                .or_else(|| cache.client_order_id(&report.venue_order_id).copied())
        };

        let Some(client_order_id) = client_order_id else {
            return;
        };

        let cached_order = self.get_order(client_order_id);

        let confirms_pending_update = cached_order.as_ref().is_some_and(|order| {
            let deferred_for_fills = !bundled_fills
                && report.filled_qty > order.filled_qty()
                && report.quantity <= order.quantity();

            matches!(
                report.order_status,
                OrderStatus::Accepted | OrderStatus::Triggered | OrderStatus::PartiallyFilled
            ) && order.has_pending_update_command()
                && !deferred_for_fills
                && should_reconciliation_update(order, report)
        });

        if confirms_pending_update {
            self.observe_uncorrelated_order_update(client_order_id, report.quantity);
        } else {
            let defer_until_dispatch = cached_order
                .as_ref()
                .is_some_and(|order| report_leaves_command_pending(order, report));

            if !matches!(
                report.order_status,
                OrderStatus::PendingUpdate | OrderStatus::PendingCancel
            ) && !defer_until_dispatch
            {
                self.clear_recon_tracking(&client_order_id, report.order_status.is_closed());
            }
        }

        // Dispatch may suppress a terminal report, such as a stale cancel for the
        // old leg of a cancel-replace. Keep the settling grace until the node
        // confirms the cached order closed after dispatch.
        self.record_local_activity(client_order_id);
    }

    /// Synchronizes inflight command tracking against the cached order after a dispatched
    /// order report may have resolved pending updates without closing the order.
    pub fn sync_inflight_after_report(&mut self, client_order_id: &ClientOrderId) {
        if !self.order_inflight_checks.contains_key(client_order_id) {
            return;
        }

        let Some(order) = self.get_order(*client_order_id) else {
            return;
        };

        if order.status() == OrderStatus::Submitted {
            return;
        }

        if order.is_closed()
            || (!order.has_pending_update_command() && !order.has_pending_cancel_command())
        {
            self.clear_recon_tracking(client_order_id, order.is_closed());

            if !order.is_closed() {
                self.record_local_activity(*client_order_id);
            }

            return;
        }

        let active_ids = order.pending_command_ids(None);
        if active_ids.is_empty() {
            return;
        }

        let remaining = self
            .order_inflight_checks
            .get_mut(client_order_id)
            .map_or(0, |check| {
                check.command_ids.retain(|id| active_ids.contains(id));
                check.command_ids.len()
            });

        if remaining == 0 {
            self.clear_recon_tracking(client_order_id, false);
            self.record_local_activity(*client_order_id);
        }
    }

    /// Purges closed orders from the cache that are older than the configured buffer.
    pub fn purge_closed_orders(&mut self) {
        let Some(buffer_mins) = self.config.purge_closed_orders_buffer_mins else {
            return;
        };

        let ts_now = self.timestamp_ns();
        let buffer_secs = mins_to_secs(u64::from(buffer_mins));

        if let Err(e) = self.cache.borrow_mut().purge_closed_orders(
            ts_now,
            buffer_secs,
            self.config.purge_from_database,
        ) {
            log::error!("Failed to purge cached state: {e}");
        }
    }

    /// Purges closed positions from the cache that are older than the configured buffer.
    pub fn purge_closed_positions(&mut self) {
        let Some(buffer_mins) = self.config.purge_closed_positions_buffer_mins else {
            return;
        };

        let ts_now = self.clock.borrow().timestamp_ns();
        let buffer_secs = mins_to_secs(u64::from(buffer_mins));

        if let Err(e) = self.cache.borrow_mut().purge_closed_positions(
            ts_now,
            buffer_secs,
            self.config.purge_from_database,
        ) {
            log::error!("Failed to purge cached state: {e}");
        }
    }

    /// Purges old account events from the cache based on the configured lookback.
    pub fn purge_account_events(&mut self) {
        let Some(lookback_mins) = self.config.purge_account_events_lookback_mins else {
            return;
        };

        let ts_now = self.clock.borrow().timestamp_ns();
        let lookback_secs = mins_to_secs(u64::from(lookback_mins));

        if let Err(e) = self.cache.borrow_mut().purge_account_events(
            ts_now,
            lookback_secs,
            self.config.purge_from_database,
        ) {
            log::error!("Failed to purge cached state: {e}");
        }
    }

    fn get_order(&self, client_order_id: ClientOrderId) -> Option<OrderAny> {
        self.cache().order(&client_order_id).map(|o| o.clone())
    }

    fn get_order_by_venue_order_id(&self, venue_order_id: VenueOrderId) -> Option<OrderAny> {
        let cache = self.cache();
        cache
            .client_order_id(&venue_order_id)
            .and_then(|client_order_id| cache.order(client_order_id).map(|o| o.clone()))
    }

    fn get_instrument(&self, instrument_id: &InstrumentId) -> Option<InstrumentAny> {
        self.cache().instrument(instrument_id).cloned()
    }

    fn should_skip_order_report(&self, report: &OrderStatusReport) -> bool {
        let client_order_id = report.client_order_id.or_else(|| {
            self.cache
                .borrow()
                .client_order_id(&report.venue_order_id)
                .copied()
        });

        if let Some(client_order_id) = client_order_id
            && self
                .config
                .filtered_client_order_ids
                .contains(&client_order_id)
        {
            log::debug!(
                "Skipping order report {client_order_id}: in filtered_client_order_ids list"
            );
            return true;
        }

        if !self.should_reconcile_instrument(&report.instrument_id) {
            log::debug!(
                "Skipping order report for {}: not in reconciliation_instrument_ids",
                report.instrument_id
            );
            return true;
        }

        false
    }

    /// Checks whether the instrument passes the configured reconciliation filter.
    fn should_reconcile_instrument(&self, instrument_id: &InstrumentId) -> bool {
        self.config.reconciliation_instrument_ids.is_empty()
            || self
                .config
                .reconciliation_instrument_ids
                .contains(instrument_id)
    }

    fn should_reconcile_position_snapshot(&self, instrument_id: &InstrumentId) -> bool {
        self.should_reconcile_instrument(instrument_id) && !self.is_expired_option(*instrument_id)
    }

    fn is_expired_option(&self, instrument_id: InstrumentId) -> bool {
        option_expiration(&self.cache.borrow(), instrument_id)
            .is_some_and(|expiry| expiry <= self.timestamp_ns())
    }

    fn should_defer_position_reconciliation(
        &self,
        instrument_id: InstrumentId,
        venue_reports: &[PositionStatusReport],
    ) -> bool {
        self.is_expired_option(instrument_id)
            || (venue_reports
                .iter()
                .all(|report| report.signed_decimal_qty.is_zero())
                && position_settlement_expiration(&self.cache.borrow(), instrument_id)
                    .is_some_and(|expiry| expiry <= self.timestamp_ns()))
    }

    fn prepare_missing_order_query(&mut self, client_order_id: ClientOrderId) -> Option<OrderAny> {
        let order = self.get_order(client_order_id)?;

        if self.submission_is_retained(client_order_id) {
            return None;
        }

        // The order may have closed while the report request was in flight;
        // the check must come before the retry increment or the stale empty
        // response recreates tracking state that nothing prunes afterwards.
        if order.status().is_closed() {
            log::debug!(
                "Skipping missing-order resolution for {client_order_id}: already {}",
                order.status()
            );
            self.clear_recon_tracking(&client_order_id, true);
            return None;
        }

        // Recent local activity is the real-time settling window for missing
        // orders. Venue/domain timestamps can be ahead of the trading clock and
        // must not stall reconciliation.
        if self.order_activity.within(
            &client_order_id,
            Duration::from(self.config.open_check_threshold_ns),
        ) {
            return None;
        }

        if self.config.open_check_open_only
            && (order.is_inflight()
                || self.order_inflight_checks.contains_key(&client_order_id)
                || self.order_query_recency.within(
                    &client_order_id,
                    Duration::from_millis(u64::from(self.config.single_order_query_delay_ms)),
                ))
        {
            return None;
        }

        if order.is_inflight() && Self::submission_is_unacknowledged(&order) {
            let client_id = self.cache.borrow().client_id(&client_order_id).copied();
            self.track_submission(order.init_event(), client_id);
        }

        let retries = self.order_recon_retries.entry(client_order_id).or_insert(0);
        *retries = retries.saturating_add(1);

        if *retries < self.config.open_check_missing_retries {
            log::debug!(
                "Order {} not found at venue, retry {}/{}",
                client_order_id,
                retries,
                self.config.open_check_missing_retries
            );
            return None;
        }

        Some(order)
    }

    fn resolve_missing_order(&mut self, client_order_id: ClientOrderId) -> Vec<OrderEventAny> {
        let mut events = Vec::new();

        let Some(order) = self.get_order(client_order_id) else {
            return events;
        };

        if order.status().is_closed() {
            log::debug!(
                "Skipping missing-order resolution for {client_order_id}: already {}",
                order.status()
            );
            self.clear_recon_tracking(&client_order_id, true);
            return events;
        }

        if self.order_activity.within(
            &client_order_id,
            Duration::from(self.config.open_check_threshold_ns),
        ) {
            log::debug!(
                "Deferring missing-order resolution for {client_order_id}: recent local activity"
            );
            return events;
        }

        let retries = self.recon_check_retry_count(&client_order_id);
        let ts_now = self.clock.borrow().timestamp_ns();

        // The targeted query was scheduled only after the missing-order budget was reached.
        // An interleaved inflight check can subsequently overwrite the shared retry counter.
        let exhausted_retries = retries.max(self.config.open_check_missing_retries);

        if self.submission_recovery_pending(client_order_id)
            && !self.order_inflight_checks.contains_key(&client_order_id)
        {
            self.exhaust_submission(
                client_order_id,
                SubmissionRecoverySource::MissingOrder,
                exhausted_retries,
            );
            return events;
        }

        if order.has_pending_update_command() || order.has_pending_cancel_command() {
            log::debug!(
                "Deferring resolution for {client_order_id}: still inflight as {}",
                order.status()
            );

            if self.submission_recovery_pending(client_order_id) {
                return events;
            }

            // Narrow tracking reset mirroring the Python engine:
            // zero the retry ladder and stamp the query time so the
            // inflight checker first observes a full threshold delay
            // and then retries from scratch. The order must stay
            // registered in `order_inflight_checks` - the inflight checker
            // walks that map, unlike Python which rescans cached
            // inflight orders every cycle - and keeps its
            // local-activity mark.
            self.order_recon_retries.shift_remove(&client_order_id);

            if let Some(check) = self.order_inflight_checks.get_mut(&client_order_id) {
                check.retry_count = 0;
                check.last_query_at = Some(dst::time::Instant::now());
            }

            self.order_query_recency.mark(client_order_id);
            return events;
        }

        if !order.filled_qty().is_zero() && order.filled_qty() >= order.quantity() {
            log::warn!(
                "Order {client_order_id} not found at venue after {retries} retries and a targeted query with filled_qty >= quantity, marking as FILLED"
            );
            events.push(create_reconciliation_filled_update(&order, ts_now));
            self.clear_recon_tracking(&client_order_id, true);
            return events;
        }

        match order.status() {
            OrderStatus::Accepted | OrderStatus::Submitted => {
                if order.status() == OrderStatus::Submitted
                    && self.exhaust_submission(
                        client_order_id,
                        SubmissionRecoverySource::MissingOrder,
                        exhausted_retries,
                    )
                {
                    return events;
                }

                log::warn!(
                    "Order {client_order_id} not found at venue after {retries} retries and a targeted query, marking as REJECTED"
                );

                if let Some(rejected) =
                    create_reconciliation_rejected(&order, Some("NOT_FOUND_AT_VENUE"), ts_now)
                {
                    events.push(rejected);
                }
            }
            OrderStatus::PartiallyFilled => {
                log::warn!(
                    "Order {client_order_id} not found at venue after {retries} retries and a targeted query, marking as CANCELED"
                );
                events.push(create_reconciliation_canceled(&order, None, ts_now));
            }
            status => {
                log::warn!(
                    "Skipping missing-order resolution for {client_order_id}: unexpected status {status}"
                );
            }
        }

        self.clear_recon_tracking(&client_order_id, true);
        events
    }

    /// Collects cached and venue net, long, and short quantities for comparison.
    fn position_quantity_comparison(
        &self,
        key: InstrumentAccountKey,
        venue_reports: &[PositionStatusReport],
    ) -> PositionQuantityComparison {
        let (instrument_id, account_id) = key;

        let cached_positions = {
            let cache = self.cache.borrow();
            cache
                .positions_open(None, Some(&instrument_id), None, Some(&account_id), None)
                .into_iter()
                .map(|position| (*position).clone())
                .collect::<Vec<_>>()
        };

        let (cached_signed_qty, cached_long_qty, cached_short_qty) =
            position_qty_aggregates(cached_positions.iter().map(Position::signed_decimal_qty));
        let (venue_signed_qty, venue_long_qty, venue_short_qty) =
            position_qty_aggregates(venue_reports.iter().map(|report| report.signed_decimal_qty));
        let nonflat_count = venue_reports
            .iter()
            .filter(|report| report.signed_decimal_qty != Decimal::ZERO)
            .count();
        let venue_report = venue_reports
            .iter()
            .find(|report| report.signed_decimal_qty != Decimal::ZERO)
            .or_else(|| venue_reports.last())
            .cloned();
        let venue_has_side_reports = venue_reports.iter().any(PositionStatusReport::is_long)
            && venue_reports.iter().any(PositionStatusReport::is_short);

        PositionQuantityComparison {
            cached_positions,
            cached_signed_qty,
            cached_long_qty,
            cached_short_qty,
            venue_signed_qty,
            venue_long_qty,
            venue_short_qty,
            nonflat_count,
            venue_report,
            venue_has_side_reports,
        }
    }

    fn check_position_discrepancy(
        &mut self,
        key: InstrumentAccountKey,
        venue_reports: &[PositionStatusReport],
        source_client: &impl Fn(InstrumentAccountKey) -> Option<ClientId>,
    ) -> Option<Vec<OrderEventAny>> {
        let (instrument_id, account_id) = key;
        // Position reports can wait for trade collection across the expiry boundary
        if self.should_defer_position_reconciliation(instrument_id, venue_reports) {
            return None;
        }

        let comparison = self.position_quantity_comparison(key, venue_reports);
        let tolerance = self.position_reconciliation_tolerance(account_id);
        let quantities_match = comparison.quantities_match(tolerance);
        let report_shape = comparison.report_shape();
        let PositionQuantityComparison {
            cached_signed_qty,
            cached_long_qty,
            cached_short_qty,
            venue_signed_qty,
            venue_long_qty,
            venue_short_qty,
            ..
        } = comparison;

        if quantities_match {
            self.clear_position_reconciliation(&key);
            return None;
        }

        if !self.config.generate_missing_orders {
            log::debug!(
                "Discrepancy for {instrument_id} position when `generate_missing_orders` disabled, skipping"
            );
            return None;
        }

        let ts_now = self.clock.borrow().timestamp_ns();

        // Grace window measured on the monotonic `dst::time` clock; see `record_position_activity`
        if self.position_activity_is_recent(&key) {
            log::debug!(
                "Skipping position reconciliation for {instrument_id}: recent activity within threshold"
            );
            return None;
        }

        let retries = self.position_reconciliation_retries(&key, report_shape);
        if retries >= self.config.position_check_retries {
            return None;
        }

        if report_shape == PositionReportShape::MultiLeg {
            let new_retries = retries + 1;
            self.set_position_reconciliation_retries(key, report_shape, new_retries);
            log::warn!(
                "Deferring position reconciliation for {instrument_id}/{account_id}: venue reports have ambiguous side aggregates (cached net={cached_signed_qty}, long={cached_long_qty}, short={cached_short_qty}; venue net={venue_signed_qty}, long={venue_long_qty}, short={venue_short_qty})"
            );

            if new_retries >= self.config.position_check_retries {
                log::error!(
                    "Position discrepancy for {instrument_id}/{account_id} unresolved after {} attempts; no further reconciliation attempts will be made for the current report shape",
                    self.config.position_check_retries,
                );
            }

            return None;
        }

        log::warn!(
            "Position discrepancy detected for {instrument_id}: cached_signed_qty={cached_signed_qty}, venue_signed_qty={venue_signed_qty}"
        );

        let result = if let Some(instrument) = self.get_instrument(&instrument_id) {
            let client_id = source_client(key);
            let oms_type = self
                .cache
                .borrow()
                .resolve_oms_type(StrategyId::external(), client_id);
            self.create_position_discrepancy_events(key, &comparison, &instrument, ts_now, oms_type)
        } else {
            log::debug!("Cannot reconcile position for {instrument_id}: instrument not in cache");
            None
        };

        // Track retries when reconciliation didn't produce events
        if result.as_ref().is_none_or(Vec::is_empty) {
            let new_retries = retries + 1;
            self.set_position_reconciliation_retries(key, report_shape, new_retries);

            if new_retries >= self.config.position_check_retries {
                log::error!(
                    "Position discrepancy for {} unresolved after {} attempts \
                     (cached_qty={}, venue_qty={}); \
                     no further reconciliation attempts will be made for the current report shape",
                    instrument_id,
                    self.config.position_check_retries,
                    cached_signed_qty,
                    venue_signed_qty,
                );
            }
        } else {
            self.clear_position_reconciliation(&key);
        }

        result
    }

    fn create_position_discrepancy_events(
        &self,
        key: InstrumentAccountKey,
        comparison: &PositionQuantityComparison,
        instrument: &InstrumentAny,
        ts_now: UnixNanos,
        oms_type: OmsType,
    ) -> Option<Vec<OrderEventAny>> {
        let (instrument_id, account_id) = key;
        let cached_positions = &comparison.cached_positions;
        let cached_signed_qty = comparison.cached_signed_qty;
        let venue_signed_qty = comparison.venue_signed_qty;
        let venue_report = comparison.venue_report.as_ref();

        let divides_notional_by_price = instrument
            .instrument_class()
            .divides_notional_by_price(instrument.is_inverse());

        if divides_notional_by_price
            && inverse_accumulation_has_opposing_legs(
                cached_positions.iter(),
                cached_signed_qty,
                venue_report,
            )
        {
            return None;
        }

        let cached_avg_px = position_avg_px(cached_positions, divides_notional_by_price);
        let venue_avg_px = venue_report.and_then(|r| r.avg_px_open);
        let venue_position_id = venue_report.and_then(|report| report.venue_position_id);
        let venue_ts_last = venue_report.map_or(ts_now, |r| r.ts_last);

        if position_crosses_zero(cached_signed_qty, venue_signed_qty) {
            let position_ids = match venue_position_id {
                Some(open_position_id) => match cached_positions.as_slice() {
                    [position] => Some((Some(position.id), Some(open_position_id))),
                    _ => {
                        log::warn!(
                            "Deferring hedge cross-zero reconciliation for {instrument_id}/{account_id}: cached and venue position identities are ambiguous"
                        );
                        None
                    }
                },
                None => Some((None, None)),
            };

            position_ids.and_then(|(close_position_id, open_position_id)| {
                self.reconcile_cross_zero_position(
                    instrument,
                    account_id,
                    cached_signed_qty,
                    cached_avg_px,
                    venue_signed_qty,
                    venue_avg_px,
                    close_position_id,
                    open_position_id,
                    ts_now,
                    venue_ts_last,
                    oms_type,
                )
            })
        } else {
            let qty_diff = venue_signed_qty - cached_signed_qty;
            let order_side = if qty_diff > Decimal::ZERO {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            };

            let fill_px = reconciliation_fill_px(
                instrument,
                cached_signed_qty,
                cached_avg_px,
                venue_signed_qty,
                venue_avg_px,
                venue_report.map_or_default(|report| report.avg_px_open_reconciliation),
                venue_report.and_then(|report| report.avg_px_open_precision),
            )?;
            let quantity =
                Quantity::from_decimal_dp(qty_diff.abs(), instrument.size_precision()).ok()?;
            let order_report = create_position_reconciliation_report(
                instrument,
                account_id,
                order_side,
                quantity,
                fill_px,
                venue_position_id,
                None,
                ts_now,
                venue_ts_last,
            );

            log::info!(
                color = LogColor::Blue as u8;
                "Generating synthetic fill for position reconciliation {instrument_id}: side={order_side:?}, qty={}, px={fill_px}", qty_diff.abs(),
            );

            let retry = self
                .resolve_synthetic_order_retry(&order_report, oms_type, None)
                .ok()?;
            let events = self.handle_synthetic_order(&order_report, instrument, retry);
            Some(events)
        }
    }

    /// Handles position reconciliation when position flips sign, splitting into two
    /// fills: close existing position then open new position in opposite direction.
    #[expect(clippy::too_many_arguments)]
    fn reconcile_cross_zero_position(
        &self,
        instrument: &InstrumentAny,
        account_id: AccountId,
        cached_signed_qty: Decimal,
        cached_avg_px: Option<Decimal>,
        venue_signed_qty: Decimal,
        venue_avg_px: Option<Decimal>,
        close_position_id: Option<PositionId>,
        open_position_id: Option<PositionId>,
        ts_now: UnixNanos,
        venue_ts_last: UnixNanos,
        oms_type: OmsType,
    ) -> Option<Vec<OrderEventAny>> {
        let instrument_id = instrument.id();

        log::info!(
            color = LogColor::Blue as u8;
            "Position crosses zero for {instrument_id}: cached={cached_signed_qty}, venue={venue_signed_qty}. Splitting into two fills",
        );

        let close_qty = cached_signed_qty.abs();

        let close_side = if cached_signed_qty < Decimal::ZERO {
            OrderSide::Buy // Close short by buying
        } else {
            OrderSide::Sell // Close long by selling
        };

        let open_qty = venue_signed_qty.abs();

        let open_side = if venue_signed_qty > Decimal::ZERO {
            OrderSide::Buy // Open long
        } else {
            OrderSide::Sell // Open short
        };

        let Some(close_px) = cached_avg_px else {
            log::warn!("Cannot close position for {instrument_id}: no cached average price");
            return None;
        };

        let open_report = match venue_avg_px {
            Some(open_px) => {
                let quantity =
                    Quantity::from_decimal_dp(open_qty, instrument.size_precision()).ok()?;
                let report = create_position_reconciliation_report(
                    instrument,
                    account_id,
                    open_side,
                    quantity,
                    open_px,
                    open_position_id,
                    Some("OPEN"),
                    ts_now,
                    venue_ts_last,
                );
                Some((report, open_px))
            }
            None => None,
        };

        let quantity = Quantity::from_decimal_dp(close_qty, instrument.size_precision()).ok()?;
        let close_report = create_position_reconciliation_report(
            instrument,
            account_id,
            close_side,
            quantity,
            close_px,
            close_position_id,
            Some("CLOSE"),
            ts_now,
            venue_ts_last,
        );

        log::info!(
            color = LogColor::Blue as u8;
            "Generating close fill for cross-zero {instrument_id}: side={close_side:?}, qty={close_qty}, px={close_px}",
        );

        // Preserve the open leg's exact retry even if both legs have the same order shape
        let open_order_id = open_report
            .as_ref()
            .map(|(report, _)| report.venue_order_id);
        let close_retry = self
            .resolve_synthetic_order_retry(&close_report, oms_type, open_order_id)
            .ok()?;

        let open_retry = if let Some((report, _)) = &open_report {
            let close_order_id = close_retry.unwrap_or(close_report.venue_order_id);
            self.resolve_synthetic_order_retry(report, oms_type, Some(close_order_id))
                .ok()?
        } else {
            None
        };

        let mut all_events = self.handle_synthetic_order(&close_report, instrument, close_retry);
        if let Some((open_report, open_px)) = open_report {
            if !all_events
                .iter()
                .any(|event| matches!(event, OrderEventAny::Filled(_)))
            {
                return Some(all_events);
            }

            log::info!(
                color = LogColor::Blue as u8;
                "Generating open fill for cross-zero {instrument_id}: side={open_side:?}, qty={open_qty}, px={open_px}",
            );

            let open_events = self.handle_synthetic_order(&open_report, instrument, open_retry);
            all_events.extend(open_events);
        } else {
            log::warn!("Cannot open new position for {instrument_id}: no venue average price");
        }

        Some(all_events)
    }

    fn reconcile_position_report(
        &self,
        report: &PositionStatusReport,
        account_id: AccountId,
        instruments_with_unattributed_fills: &IndexSet<InstrumentId>,
        exec_engine: &RefCell<ExecutionEngine>,
    ) -> Option<Vec<OrderEventAny>> {
        match report.venue_position_id {
            Some(venue_position_id) => self.reconcile_position_report_hedging(
                report,
                venue_position_id,
                account_id,
                instruments_with_unattributed_fills,
            ),
            None => {
                let client_id = exec_engine
                    .borrow()
                    .source_client_id_for_account(account_id, &report.instrument_id);
                let oms_type = self
                    .cache
                    .borrow()
                    .resolve_oms_type(StrategyId::external(), client_id);
                self.reconcile_position_report_netting(report, account_id, oms_type)
            }
        }
    }

    fn reconcile_position_report_hedging(
        &self,
        report: &PositionStatusReport,
        venue_position_id: PositionId,
        account_id: AccountId,
        instruments_with_unattributed_fills: &IndexSet<InstrumentId>,
    ) -> Option<Vec<OrderEventAny>> {
        // Skip if fills exist for this instrument but lack venue_position_id
        // (can't determine which hedge position they belong to)
        if instruments_with_unattributed_fills.contains(&report.instrument_id) {
            log::debug!(
                "Skipping hedge position {venue_position_id} reconciliation: unattributed fills in batch"
            );
            return None;
        }

        log::debug!(
            "Reconciling HEDGE position for {}, venue_position_id={}",
            report.instrument_id,
            venue_position_id
        );

        let position = {
            let cache = self.cache.borrow();
            cache.position_owned(&venue_position_id)
        };

        match position {
            Some(position) => {
                let cached_signed_qty = position.signed_decimal_qty();
                let venue_signed_qty = report.signed_decimal_qty;
                if cached_signed_qty == venue_signed_qty {
                    log::debug!(
                        "Hedge position {venue_position_id} matches venue: qty={cached_signed_qty}"
                    );
                    return None;
                }

                if !self.config.generate_missing_orders {
                    log::error!(
                        "Cannot reconcile {} {}: position net qty {} != reported net qty {} \
                         and `generate_missing_orders` is disabled",
                        report.instrument_id,
                        venue_position_id,
                        cached_signed_qty,
                        venue_signed_qty
                    );
                    return None;
                }

                self.reconcile_hedge_position_discrepancy(
                    report,
                    venue_position_id,
                    account_id,
                    &position,
                    cached_signed_qty,
                )
            }
            None => {
                if report.signed_decimal_qty == Decimal::ZERO {
                    return None;
                }

                if !self.config.generate_missing_orders {
                    log::error!(
                        "Cannot reconcile position: {venue_position_id} not found and `generate_missing_orders` is disabled"
                    );
                    return None;
                }

                self.reconcile_missing_hedge_position(report, venue_position_id, account_id)
            }
        }
    }

    fn reconcile_hedge_position_discrepancy(
        &self,
        report: &PositionStatusReport,
        venue_position_id: PositionId,
        account_id: AccountId,
        position: &Position,
        cached_signed_qty: Decimal,
    ) -> Option<Vec<OrderEventAny>> {
        let instrument = self.get_instrument(&report.instrument_id)?;
        let venue_signed_qty = report.signed_decimal_qty;

        let diff = (cached_signed_qty - venue_signed_qty).abs();
        let diff_qty = Quantity::from_decimal_dp(diff, instrument.size_precision()).ok()?;
        if diff_qty.is_zero() {
            log::debug!(
                "Difference quantity rounds to zero for {}, skipping",
                instrument.id()
            );
            return None;
        }

        log::warn!(
            "Hedge position discrepancy for {} {}: cached={}, venue={}, generating reconciliation order",
            report.instrument_id,
            venue_position_id,
            cached_signed_qty,
            venue_signed_qty
        );

        let current_avg_px = if position.avg_px_open > Decimal::ZERO {
            Some(position.avg_px_open)
        } else {
            None
        };

        self.create_position_reconciliation_order(
            report,
            account_id,
            &instrument,
            cached_signed_qty,
            diff_qty,
            current_avg_px,
            OmsType::Hedging,
        )
    }

    fn reconcile_missing_hedge_position(
        &self,
        report: &PositionStatusReport,
        venue_position_id: PositionId,
        account_id: AccountId,
    ) -> Option<Vec<OrderEventAny>> {
        let instrument = self.get_instrument(&report.instrument_id)?;
        let venue_signed_qty = report.signed_decimal_qty;

        let qty = venue_signed_qty.abs();
        let diff_qty = Quantity::from_decimal_dp(qty, instrument.size_precision()).ok()?;
        if diff_qty.is_zero() {
            return None;
        }

        log::warn!(
            "Missing hedge position for {} {}: venue reports {}, generating reconciliation order",
            report.instrument_id,
            venue_position_id,
            venue_signed_qty
        );

        self.create_position_reconciliation_order(
            report,
            account_id,
            &instrument,
            Decimal::ZERO,
            diff_qty,
            None,
            OmsType::Hedging,
        )
    }

    fn reconcile_position_report_netting(
        &self,
        report: &PositionStatusReport,
        account_id: AccountId,
        oms_type: OmsType,
    ) -> Option<Vec<OrderEventAny>> {
        let instrument_id = report.instrument_id;

        log::debug!("Reconciling NET position for {instrument_id}");

        let instrument = self.get_instrument(&instrument_id)?;
        let divides_notional_by_price = instrument
            .instrument_class()
            .divides_notional_by_price(instrument.is_inverse());

        let (cached_signed_qty, cached_avg_px) = {
            let cache = self.cache.borrow();
            let positions =
                cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
            let cached_signed_qty = positions
                .iter()
                .map(|position| position.signed_decimal_qty())
                .sum::<Decimal>();

            if divides_notional_by_price
                && inverse_accumulation_has_opposing_legs(
                    positions.iter().map(|position| &**position),
                    cached_signed_qty,
                    Some(report),
                )
            {
                return None;
            }

            let cached_avg_px = position_avg_px(
                positions.iter().map(|position| &**position),
                divides_notional_by_price,
            );

            (cached_signed_qty, cached_avg_px)
        };

        let venue_signed_qty = report.signed_decimal_qty;

        log::debug!("venue_signed_qty={venue_signed_qty}, cached_signed_qty={cached_signed_qty}");

        let diff = (cached_signed_qty - venue_signed_qty).abs();
        let tolerance = self.position_reconciliation_tolerance(account_id);
        if diff <= tolerance {
            log::debug!("Position quantities match for {instrument_id}, no reconciliation needed");
            return None;
        }

        if !self.config.generate_missing_orders {
            log::debug!(
                "Discrepancy for {instrument_id} position when `generate_missing_orders` disabled, skipping"
            );
            return None;
        }

        let diff_qty = Quantity::from_decimal_dp(diff, instrument.size_precision()).ok()?;
        if diff_qty.is_zero() {
            log::debug!(
                "Difference quantity rounds to zero for {instrument_id}, skipping order generation"
            );
            return None;
        }

        if position_crosses_zero(cached_signed_qty, venue_signed_qty) {
            let ts_now = self.clock.borrow().timestamp_ns();
            return self.reconcile_cross_zero_position(
                &instrument,
                account_id,
                cached_signed_qty,
                cached_avg_px,
                venue_signed_qty,
                report.avg_px_open,
                None,
                None,
                ts_now,
                report.ts_last,
                oms_type,
            );
        }

        self.create_position_reconciliation_order(
            report,
            account_id,
            &instrument,
            cached_signed_qty,
            diff_qty,
            cached_avg_px.filter(|_| !cached_signed_qty.is_zero()),
            oms_type,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Correction pricing and routing use both reported and cached position state"
    )]
    fn create_position_reconciliation_order(
        &self,
        report: &PositionStatusReport,
        account_id: AccountId,
        instrument: &InstrumentAny,
        cached_signed_qty: Decimal,
        diff_qty: Quantity,
        current_avg_px: Option<Decimal>,
        oms_type: OmsType,
    ) -> Option<Vec<OrderEventAny>> {
        let venue_signed_qty = report.signed_decimal_qty;
        let instrument_id = report.instrument_id;

        let order_side = if venue_signed_qty > cached_signed_qty {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };

        let fill_px = reconciliation_fill_px(
            instrument,
            cached_signed_qty,
            current_avg_px,
            venue_signed_qty,
            report.avg_px_open,
            report.avg_px_open_reconciliation,
            report.avg_px_open_precision,
        )?;

        let ts_now = self.clock.borrow().timestamp_ns();
        let order_report = create_position_reconciliation_report(
            instrument,
            account_id,
            order_side,
            diff_qty,
            fill_px,
            report.venue_position_id,
            None,
            ts_now,
            report.ts_last,
        );

        log::info!(
            color = LogColor::Blue as u8;
            "Generating reconciliation order for {instrument_id}: side={order_side:?}, qty={diff_qty}, px={fill_px}",
        );

        let retry = self
            .resolve_synthetic_order_retry(&order_report, oms_type, None)
            .ok()?;
        let events = self.handle_synthetic_order(&order_report, instrument, retry);
        Some(events)
    }

    fn reconcile_order_report(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        instrument: Option<&InstrumentAny>,
        commission_client: Option<&dyn ExecutionClient>,
    ) -> anyhow::Result<Vec<OrderEventAny>> {
        let requires_authoritative_fills =
            commission_client.is_some_and(ExecutionClient::requires_authoritative_fills);
        let current_report = preserve_order_amendment(order, report, requires_authoritative_fills);
        let report = current_report.as_ref();
        let has_missing_fills = order_report_has_missing_fills(
            report,
            order.filled_qty(),
            requires_authoritative_fills,
        );
        let quantity_increased = ReportReconciler::is_quantity_increase(order, report);

        let order_was_initialized = order.status() == OrderStatus::Initialized;

        if has_missing_fills
            && (order_was_initialized
                || (requires_authoritative_fills
                    && (order.status() == OrderStatus::Submitted || quantity_increased)))
        {
            if !requires_authoritative_fills {
                log::warn!(
                    "Accepting {} while deferring terminal reconciliation: fill reports are incomplete",
                    order.client_order_id(),
                );
            }

            let ts_now = self.clock.borrow().timestamp_ns();
            let events = generate_reconciliation_order_pre_fill_events(order, report, ts_now);
            return Ok(events);
        }

        anyhow::ensure!(
            !has_missing_fills,
            "order report for {} has unaccounted fills; waiting for fill reports",
            order.client_order_id(),
        );
        let ts_now = self.clock.borrow().timestamp_ns();

        let mut events = Vec::new();
        let mut amended = None;

        if Self::should_project_pre_fill_events(order, report, quantity_increased) {
            events = generate_reconciliation_order_pre_fill_events(order, report, ts_now);
            amended = Some(Self::project_order_events(order, &events)?);
        }

        let current_order = amended.as_ref().unwrap_or(order);

        let snapshot_fill = match self.infer_snapshot_fill(
            current_order,
            report,
            instrument,
            commission_client,
            ts_now,
        ) {
            Ok(fill) => fill,
            Err(e) if order_was_initialized && !events.is_empty() => {
                log::error!(
                    "Deferring inferred fill for {}: venue commission calculation failed: {e}",
                    order.client_order_id(),
                );
                return Ok(events);
            }
            Err(e) => return Err(e),
        };

        if let Some(fill) = snapshot_fill {
            if amended.is_none() {
                events = generate_reconciliation_order_pre_fill_events(order, report, ts_now);
            }

            events.push(fill);
            amended = Some(Self::project_order_events(order, &events)?);
        }

        let order = amended.as_ref().unwrap_or(order);
        let commission = if matches!(
            report.order_status,
            OrderStatus::PartiallyFilled | OrderStatus::Filled
        ) {
            match resolve_incremental_fill_commission(order, report, instrument, commission_client)
            {
                Ok(commission) => commission,
                Err(e) if order_was_initialized && !events.is_empty() => {
                    log::error!(
                        "Deferring inferred fill for {}: venue commission calculation failed: {e}",
                        order.client_order_id(),
                    );
                    return Ok(events);
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };

        if matches!(
            report.order_status,
            OrderStatus::Canceled | OrderStatus::Expired
        ) && order.status() == OrderStatus::Filled
            && report.filled_qty == order.filled_qty()
        {
            return Ok(events);
        }

        if let Some(event) =
            reconcile_order_report_with_commission(order, report, instrument, ts_now, commission)
        {
            let followup = terminal_filled_reconciliation_update(order, &event, report, ts_now);
            events.push(event);
            events.extend(followup);
        }

        Ok(events)
    }

    fn infer_snapshot_fill(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        instrument: Option<&InstrumentAny>,
        commission_client: Option<&dyn ExecutionClient>,
        ts_now: UnixNanos,
    ) -> anyhow::Result<Option<OrderEventAny>> {
        let Some(instrument) = instrument else {
            return Ok(None);
        };

        let mut snapshot_fill = self.fills_snapshot.infer(order, report, instrument, ts_now);
        if let Some(OrderEventAny::Filled(fill)) = &mut snapshot_fill {
            fill.commission = resolve_inferred_fill_commission(
                fill.last_qty,
                Some((fill.last_px, fill.liquidity_side)),
                instrument,
                commission_client,
            )?;
        }

        Ok(snapshot_fill)
    }

    fn project_order_events(
        order: &OrderAny,
        events: &[OrderEventAny],
    ) -> anyhow::Result<OrderAny> {
        let mut working = order.clone();
        for event in events {
            working
                .apply(event.clone())
                .context("failed to project reconciled order events")?;
        }

        Ok(working)
    }

    fn should_project_pre_fill_events(
        order: &OrderAny,
        report: &OrderStatusReport,
        quantity_increased: bool,
    ) -> bool {
        let needs_pre_acceptance = (order.status() == OrderStatus::Initialized
            && report_confirms_venue_acceptance(report.order_status))
            || (order.status() == OrderStatus::Submitted
                && report.order_status == OrderStatus::Triggered);

        if needs_pre_acceptance {
            return true;
        }

        let has_amendment_in_flight = order.has_pending_update_command()
            || order.pending_fill_quantity_limit() > order.quantity();

        let confirmed_inflight_fill_upsize = quantity_increased
            && report.order_status == OrderStatus::Filled
            && (has_amendment_in_flight || order.has_pending_cancel_command());

        let confirmed_inflight_amendment = has_amendment_in_flight
            && matches!(
                report.order_status,
                OrderStatus::Accepted
                    | OrderStatus::Triggered
                    | OrderStatus::PartiallyFilled
                    | OrderStatus::Canceled
                    | OrderStatus::Expired
            )
            && should_reconciliation_update(order, report);

        confirmed_inflight_fill_upsize || confirmed_inflight_amendment
    }

    /// Reconciles an order with its associated fills atomically.
    #[expect(
        clippy::too_many_arguments,
        reason = "Snapshot and continuous reports share fill projection"
    )]
    fn reconcile_order_with_fills(
        &mut self,
        is_snapshot: bool,
        order: &OrderAny,
        report: &OrderStatusReport,
        fills: &[&FillReport],
        instrument: Option<&InstrumentAny>,
        fill_queue: &mut ReconciliationFillQueue,
        commission_client: Option<&dyn ExecutionClient>,
    ) -> Vec<OrderEventAny> {
        let requires_authoritative_fills =
            commission_client.is_some_and(ExecutionClient::requires_authoritative_fills);
        let current_report = preserve_order_amendment(order, report, requires_authoritative_fills);
        let report = current_report.as_ref();
        self.confirm_submitted_report(report);
        let mut events = Vec::new();
        let mut working = order.clone();

        let ts_now = self.clock.borrow().timestamp_ns();
        if matches!(
            report.order_status,
            OrderStatus::Canceled | OrderStatus::Expired
        ) && report.ts_triggered.is_some()
            && !matches!(
                working.status(),
                OrderStatus::Initialized | OrderStatus::Submitted | OrderStatus::Triggered
            )
            && TRIGGERABLE_ORDER_TYPES.contains(&working.order_type())
        {
            let triggered = create_reconciliation_triggered(&working, report, ts_now);
            if working.apply(triggered.clone()).is_ok() {
                events.push(triggered);
            }
        }

        let requires_snapshot_projection = !fills.is_empty()
            || is_snapshot
                && (report.order_status == OrderStatus::Voided
                    || report.filled_qty < working.filled_qty()
                    || report.order_status == OrderStatus::Filled
                        && report.quantity < working.quantity());

        if !requires_snapshot_projection {
            match self.reconcile_order_report(&working, report, instrument, commission_client) {
                Ok(order_events) => events.extend(order_events),
                Err(e) => log::error!(
                    "Deferring order reconciliation for {}: {e}",
                    order.client_order_id(),
                ),
            }

            return events;
        }

        for event in generate_reconciliation_order_pre_fill_events(&working, report, ts_now) {
            if let Err(e) = working.apply(event.clone()) {
                log::warn!(
                    "Cannot project reconciliation event for {}: {e}",
                    order.client_order_id()
                );
                return events;
            }

            events.push(event);
        }

        if let Some(instrument) = instrument
            && !self.project_order_fills(&mut working, fills, instrument, fill_queue, &mut events)
        {
            return events;
        }

        // Continuous reports can precede streamed fills; only snapshots can reverse fills
        if !is_snapshot {
            match self.reconcile_order_report(&working, report, instrument, commission_client) {
                Ok(order_events) => events.extend(order_events),
                Err(e) => log::warn!("Deferring order reconciliation: {e}"),
            }

            return events;
        }

        if order_report_has_missing_fills(
            report,
            working.filled_qty(),
            requires_authoritative_fills,
        ) {
            log::warn!(
                "Deferring terminal reconciliation for {}: fill reports are incomplete",
                order.client_order_id(),
            );
            return events;
        }

        let commission = match resolve_incremental_fill_commission(
            &working,
            report,
            instrument,
            commission_client,
        ) {
            Ok(commission) => commission,
            Err(e) => {
                log::error!(
                    "Deferring inferred fill for {}: venue commission calculation failed: {e}",
                    order.client_order_id(),
                );
                return events;
            }
        };

        for event in generate_reconciliation_order_snapshot_events_with_commission(
            &working, report, instrument, ts_now, commission,
        ) {
            if let Err(e) = working.apply(event.clone()) {
                log::warn!(
                    "Cannot project reconciliation snapshot event for {}: {e}",
                    order.client_order_id()
                );
                break;
            }

            events.push(event);
        }

        events
    }

    fn project_order_fills(
        &mut self,
        order: &mut OrderAny,
        fills: &[&FillReport],
        instrument: &InstrumentAny,
        fill_queue: &mut ReconciliationFillQueue,
        events: &mut Vec<OrderEventAny>,
    ) -> bool {
        let sorted_fills = sorted_fill_reports(fills.iter().copied());
        for fill in sorted_fills {
            let Some((event, fill_key)) =
                self.create_order_fill(order, fill, instrument, &fill_queue.pending_fill_keys)
            else {
                continue;
            };

            if let Err(e) = order.apply(OrderEventAny::Filled(event.clone())) {
                if self.applied_fill_key(&event) == Some(fill_key) {
                    self.fills_processed.mark(fill_key);
                    continue;
                }

                log::warn!(
                    "Cannot project reconciliation fill for {}: {e}",
                    order.client_order_id()
                );
                return false;
            }

            fill_queue.push(events, event, fill_key);
        }

        true
    }

    fn resolve_synthetic_order_retry(
        &self,
        report: &OrderStatusReport,
        oms_type: OmsType,
        reserved_order_id: Option<VenueOrderId>,
    ) -> Result<Option<VenueOrderId>, ()> {
        let account_id = report.account_id;
        let cache = self.cache.borrow();

        if oms_type == OmsType::Hedging
            || report.venue_position_id.is_some()
            || cache.external_order_claim(&report.instrument_id).is_some()
        {
            return Ok(None);
        }

        let Some(position_id) =
            cache.external_netting_position_id(report.instrument_id, account_id)
        else {
            log::warn!(
                "Cannot route synthetic EXTERNAL NETTING correction for {}/{account_id}",
                report.instrument_id,
            );
            return Err(());
        };

        let position = cache.position_ref(&position_id);
        let client_order_id = ClientOrderId::from(report.venue_order_id.as_str());

        let retryable = |order: &OrderAny| {
            reserved_order_id.is_none_or(|id| order.venue_order_id() != Some(id))
                && is_retryable_position_correction(&cache, position.as_deref(), order, report)
        };

        if let Some(order) = cache.order_ref(&client_order_id) {
            if retryable(&order) {
                return Ok(Some(report.venue_order_id));
            }

            log::debug!(
                "Cached synthetic correction {client_order_id} cannot be retried (status={:?})",
                order.status(),
            );
            return Err(());
        }

        // Some brokers stamp each report with its request time
        let mut candidates = cache
            .orders_open_refs(
                None,
                Some(&report.instrument_id),
                Some(&StrategyId::external()),
                Some(&account_id),
                report.order_side,
            )
            .into_iter()
            .filter(|order| retryable(order));
        let candidate = candidates.next();

        if candidates.next().is_some() {
            log::warn!(
                "Cannot choose a synthetic EXTERNAL NETTING correction to retry for {}/{account_id}",
                report.instrument_id,
            );
            return Err(());
        }

        Ok(candidate.and_then(|order| order.venue_order_id()))
    }

    fn handle_synthetic_order(
        &self,
        report: &OrderStatusReport,
        instrument: &InstrumentAny,
        retry: Option<VenueOrderId>,
    ) -> Vec<OrderEventAny> {
        let account_id = report.account_id;

        if let Some(venue_order_id) = retry {
            let client_order_id = ClientOrderId::from(venue_order_id.as_str());
            return self
                .cache
                .borrow()
                .order_ref(&client_order_id)
                .and_then(|order| {
                    create_inferred_fill_for_qty(
                        &order,
                        report,
                        &account_id,
                        instrument,
                        report.filled_qty,
                        self.clock.borrow().timestamp_ns(),
                        None,
                    )
                })
                .into_iter()
                .collect();
        }

        let (events, _) =
            self.handle_external_order(report, account_id, instrument, &[], true, None, None);
        events
    }

    #[expect(clippy::too_many_arguments)]
    fn handle_external_order(
        &self,
        report: &OrderStatusReport,
        account_id: AccountId,
        instrument: &InstrumentAny,
        fills: &[&FillReport],
        is_synthetic: bool,
        fill_queue: Option<&mut ReconciliationFillQueue>,
        commission_client: Option<&dyn ExecutionClient>,
    ) -> (Vec<OrderEventAny>, Option<ExternalOrderMetadata>) {
        let claimed_strategy = self
            .cache
            .borrow()
            .external_order_claim(&report.instrument_id);

        let (strategy_id, tags) = if let Some(claimed_strategy) = claimed_strategy {
            let order_id = report
                .client_order_id
                .map_or_else(|| report.venue_order_id.to_string(), |id| id.to_string());
            log::info!(
                color = LogColor::Blue as u8;
                "External order {} for {} claimed by strategy {}",
                order_id,
                report.instrument_id,
                claimed_strategy,
            );

            // Keep the synthetic tag so the engine can recognize a position it opened
            (
                claimed_strategy,
                is_synthetic.then(|| vec![*TAG_RECONCILIATION]),
            )
        } else {
            // Unclaimed orders use EXTERNAL strategy ID with tag distinguishing source
            let tag = if is_synthetic {
                *TAG_RECONCILIATION
            } else {
                *TAG_VENUE
            };

            (StrategyId::external(), Some(vec![tag]))
        };

        // Filter unclaimed venue orders (but not synthetic reconciliation orders)
        if self.config.filter_unclaimed_external && claimed_strategy.is_none() && !is_synthetic {
            return (Vec::new(), None);
        }

        let client_order_id = report
            .client_order_id
            .unwrap_or_else(|| ClientOrderId::from(report.venue_order_id.as_str()));

        if !report.quantity.is_positive() {
            log::error!(
                "Skipping external order {} ({}) for {}: non-positive quantity in report {:?}",
                client_order_id,
                report.venue_order_id,
                report.instrument_id,
                report,
            );
            return (Vec::new(), None);
        }

        let ts_now = self.clock.borrow().timestamp_ns();

        let Some(order_side) = report.order_side else {
            log::error!(
                "Skipping external order {} ({}) for {}: order side is not specified",
                client_order_id,
                report.venue_order_id,
                report.instrument_id,
            );
            return (Vec::new(), None);
        };

        let (initialized, order) = match self.create_external_order(
            report,
            strategy_id,
            client_order_id,
            order_side,
            tags,
            !fills.is_empty(),
            ts_now,
        ) {
            Ok(created) => created,
            Err(e) => {
                log::error!("Failed to create order from report: {e}");
                return (Vec::new(), None);
            }
        };

        let replace_inferred_fill = !fills.is_empty()
            && matches!(
                report.order_status,
                OrderStatus::Accepted
                    | OrderStatus::Canceled
                    | OrderStatus::Expired
                    | OrderStatus::Filled
                    | OrderStatus::PartiallyFilled
                    | OrderStatus::PendingCancel
                    | OrderStatus::Triggered
            );

        let replacements = if replace_inferred_fill {
            let Some(queue) = fill_queue else {
                log::error!(
                    "Cannot reconcile external order {client_order_id}: fill queue is unavailable"
                );
                return (Vec::new(), None);
            };

            let prepared_fills = self.prepare_external_order_fills(
                &order,
                fills,
                instrument,
                &queue.pending_fill_keys,
            );
            Some((queue, prepared_fills))
        } else {
            None
        };

        let replacement_filled_qty = replacements.as_ref().map(|(_, fills)| {
            fills
                .iter()
                .map(|(fill, _)| fill.last_qty.as_decimal())
                .sum()
        });

        let inferred_qty = match Self::external_order_inferred_fill_qty(
            report,
            instrument,
            replacement_filled_qty,
        ) {
            Ok(quantity) => quantity,
            Err(e) => {
                log::error!(
                    "Cannot reconcile external order {client_order_id}: residual fill quantity is invalid: {e}"
                );
                return (Vec::new(), None);
            }
        };

        let requires_authoritative_fills =
            commission_client.is_some_and(ExecutionClient::requires_authoritative_fills);
        let defer_terminal = !is_synthetic
            && inferred_qty.is_some()
            && (requires_authoritative_fills
                || claimed_strategy.is_some()
                    && matches!(
                        report.order_status,
                        OrderStatus::Canceled | OrderStatus::Expired
                    ));

        if defer_terminal
            && !requires_authoritative_fills
            && replacements
                .as_ref()
                .is_none_or(|(_, fills)| fills.is_empty())
        {
            log::warn!(
                "Deferring terminal reconciliation for claimed order {client_order_id}: fill reports are incomplete"
            );
            return (Vec::new(), None);
        }

        if defer_terminal {
            log::warn!(
                "Deferring external order status for {client_order_id}: fill reports are incomplete"
            );
        }

        let inferred_commission = if is_synthetic || defer_terminal {
            None
        } else if let Some(inferred_qty) = inferred_qty {
            let price_and_liquidity = inferred_fill_price_and_liquidity(&order, report, instrument);

            match resolve_inferred_fill_commission(
                inferred_qty,
                price_and_liquidity,
                instrument,
                commission_client,
            ) {
                Ok(commission) => commission,
                Err(e) => {
                    log::error!(
                        "Deferring external order {client_order_id}: venue commission calculation failed: {e}"
                    );
                    return (Vec::new(), None);
                }
            }
        } else {
            None
        };

        if !self.add_external_order(&order, report, is_synthetic, commission_client) {
            return (Vec::new(), None);
        }

        Self::publish_order_event(&initialized);

        log::info!(
            color = LogColor::Blue as u8;
            "Created external order {} ({}) for {} [{}]",
            client_order_id,
            report.venue_order_id,
            report.instrument_id,
            report.order_status,
        );

        let ts_now = self.clock.borrow().timestamp_ns();
        let mut order_events = generate_external_order_status_events_with_commission(
            &order,
            report,
            &account_id,
            instrument,
            ts_now,
            inferred_commission,
        );

        if defer_terminal && requires_authoritative_fills {
            order_events.retain(|event| matches!(event, OrderEventAny::Accepted(_)));
        }

        if let Some((fill_queue, prepared_fills)) = replacements {
            let terminal_event = order_events.pop_if(|event| {
                matches!(
                    event,
                    OrderEventAny::Canceled(_) | OrderEventAny::Expired(_),
                )
            });

            order_events.pop_if(|event| matches!(event, OrderEventAny::Filled(_)));

            for (fill_event, fill_key) in prepared_fills {
                fill_queue.push(&mut order_events, fill_event, fill_key);
            }

            if !defer_terminal
                && let Some(inferred_qty) = inferred_qty
                && let Some(inferred_fill) = create_inferred_fill_for_qty(
                    &order,
                    report,
                    &account_id,
                    instrument,
                    inferred_qty,
                    ts_now,
                    inferred_commission,
                )
            {
                order_events.push(inferred_fill);
            }

            if !defer_terminal && let Some(event) = terminal_event {
                order_events.push(event);
            }
        } else {
            log_inferred_fills(&order_events);
        }

        let metadata = ExternalOrderMetadata {
            client_order_id,
            venue_order_id: report.venue_order_id,
            instrument_id: report.instrument_id,
            strategy_id,
            ts_init: ts_now,
        };

        (order_events, Some(metadata))
    }

    #[expect(clippy::too_many_arguments)]
    fn create_external_order(
        &self,
        report: &OrderStatusReport,
        strategy_id: StrategyId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        tags: Option<Vec<Ustr>>,
        has_fills: bool,
        ts_now: UnixNanos,
    ) -> anyhow::Result<(OrderEventAny, OrderAny)> {
        let mut initialized = OrderInitialized::new_checked(
            self.config.trader_id,
            strategy_id,
            report.instrument_id,
            client_order_id,
            order_side,
            report.order_type,
            report.quantity,
            report.time_in_force,
            report.post_only,
            report.reduce_only,
            false, // quote_quantity
            true,  // reconciliation
            UUID4::new(),
            ts_now,
            ts_now,
            report.price,
            report.activation_price,
            report.trigger_price,
            report.trigger_type,
            report.limit_offset,
            report.trailing_offset,
            report.trailing_offset_type,
            report.expire_time,
            report.display_qty,
            None, // emulation_trigger
            None, // trigger_instrument_id
            report.contingency_type,
            report.order_list_id,
            report.linked_order_ids.clone(),
            report.parent_order_id,
            None, // exec_algorithm_id
            None, // exec_algorithm_params
            None, // exec_spawn_id
            tags,
            Some(report.report_id),
        )?;

        initialize_external_order_price(&mut initialized, report, has_fills);

        let initialized = OrderEventAny::Initialized(initialized);
        let order = OrderAny::from_events(vec![initialized.clone()])?;

        Ok((initialized, order))
    }

    fn prepare_external_order_fills(
        &self,
        order: &OrderAny,
        fills: &[&FillReport],
        instrument: &InstrumentAny,
        pending_fill_keys: &IndexSet<FillKey>,
    ) -> Vec<(OrderFilled, FillKey)> {
        let sorted_fills = sorted_fill_reports(fills.iter().copied());
        let mut prepared_fills = Vec::new();
        let mut prepared_fill_keys = pending_fill_keys.clone();

        for fill in sorted_fills {
            if let Some((fill_event, fill_key)) =
                self.create_order_fill(order, fill, instrument, &prepared_fill_keys)
            {
                prepared_fill_keys.insert(fill_key);
                prepared_fills.push((fill_event, fill_key));
            }
        }

        prepared_fills
    }

    fn external_order_inferred_fill_qty(
        report: &OrderStatusReport,
        instrument: &InstrumentAny,
        replacement_filled_qty: Option<Decimal>,
    ) -> CorrectnessResult<Option<Quantity>> {
        let report_filled = report.filled_qty.as_decimal();
        if report_filled.is_zero()
            || matches!(
                report.order_status,
                OrderStatus::Accepted | OrderStatus::Triggered | OrderStatus::PendingCancel
            )
        {
            return Ok(None);
        }

        match replacement_filled_qty {
            Some(quantity) if quantity < report_filled => {
                Quantity::from_decimal_dp(report_filled - quantity, instrument.size_precision())
                    .map(Some)
            }
            Some(_) => Ok(None),
            None => Ok(matches!(
                report.order_status,
                OrderStatus::PartiallyFilled
                    | OrderStatus::Filled
                    | OrderStatus::Canceled
                    | OrderStatus::Expired
                    | OrderStatus::Voided
            )
            .then_some(report.filled_qty)),
        }
    }

    fn add_external_order(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        is_synthetic: bool,
        commission_client: Option<&dyn ExecutionClient>,
    ) -> bool {
        let mut cache = self.cache.borrow_mut();
        let client_order_id = order.client_order_id();

        let source_client_id = if is_synthetic {
            None
        } else {
            commission_client.map(ExecutionClient::client_id)
        };

        if let Err(e) = cache.add_order(order.clone(), None, source_client_id, false) {
            // Deterministic synthetic reconciliation IDs hash the same logical event
            // to the same client_order_id, so a restart replay can legitimately collide
            // with a cached order. Differentiate expected dedup from stuck state.
            match cache.order(&client_order_id) {
                Some(existing) if is_synthetic && existing.is_closed() => {
                    log::debug!(
                        "Skipping synthetic reconciliation order {client_order_id} for {}: \
                         replay deduped (cached status={:?})",
                        report.instrument_id,
                        existing.status(),
                    );
                }
                Some(existing) if is_synthetic => {
                    log::warn!(
                        "Synthetic reconciliation order {client_order_id} for {} exists in \
                         cache in non-terminal state {:?}; fill not regenerated",
                        report.instrument_id,
                        existing.status(),
                    );
                }
                _ => {
                    log::error!("Failed to add external order to cache: {e}");
                }
            }

            return false;
        }

        index_venue_order_id(&mut cache, client_order_id, report.venue_order_id);
        true
    }

    fn publish_order_event(event: &OrderEventAny) {
        let topic = switchboard::get_event_order_topic(event.strategy_id());
        msgbus::publish_order_event(topic, event);
    }

    /// Adjusts fills for instruments with incomplete first lifecycle (partial window).
    ///
    /// When historical fills don't fully explain the current position (e.g., lookback window
    /// started mid-position), this creates synthetic fills to align with the venue position.
    fn adjust_mass_status_fills(&self, mass_status: &ExecutionMassStatus) -> AdjustedReports {
        let mut adjusted = AdjustedReports {
            orders: mass_status.order_reports(),
            fills: mass_status.fill_reports(),
            order_only_ids: IndexSet::new(),
            order_only_fill_keys: IndexSet::new(),
            lifecycle_replacements: IndexMap::new(),
        };

        adjusted.fills.retain(|_, fills| {
            fills.retain(|fill| {
                if fill.last_qty.is_zero() {
                    log::warn!("Skipping zero-quantity fill report: {fill}");
                    return false;
                }

                true
            });

            !fills.is_empty()
        });

        if self.config.filter_position_reports {
            return adjusted;
        }

        let instruments_to_adjust = self.fill_adjustment_instruments(mass_status);
        if instruments_to_adjust.is_empty() {
            return adjusted;
        }

        log_info!(
            "Adjusting fills for {} instrument(s) with position reports",
            instruments_to_adjust.len(),
            color = LogColor::Blue
        );

        for instrument in &instruments_to_adjust {
            let instrument_id = instrument.id();

            let result = if self.config.generate_missing_orders {
                process_mass_status_for_reconciliation(mass_status, instrument, None)
            } else {
                process_mass_status_for_reconciliation_without_synthetic_reports(
                    mass_status,
                    instrument,
                    None,
                )
            };

            match result {
                Ok(result) => {
                    adjusted.order_only_ids.extend(result.order_only_ids);
                    adjusted
                        .order_only_fill_keys
                        .extend(result.order_only_fill_keys);
                    adjusted
                        .lifecycle_replacements
                        .extend(result.lifecycle_replacements);
                    adjusted
                        .orders
                        .retain(|_, order| order.instrument_id != instrument_id);
                    adjusted.fills.retain(|_, fills| {
                        fills
                            .first()
                            .is_none_or(|f| f.instrument_id != instrument_id)
                    });

                    adjusted.orders.extend(result.orders);
                    adjusted.fills.extend(result.fills);
                }
                Err(e) => {
                    log::warn!("Failed to adjust fills for {instrument_id}: {e}");
                }
            }
        }

        log_info!(
            "After adjustment: {} order(s), {} fill group(s)",
            adjusted.orders.len(),
            adjusted.fills.len(),
            color = LogColor::Blue
        );

        adjusted
    }

    fn fill_adjustment_instruments(&self, mass_status: &ExecutionMassStatus) -> Vec<InstrumentAny> {
        let mut instruments = Vec::new();

        for (instrument_id, position_reports) in mass_status.position_reports() {
            if !self.should_reconcile_position_snapshot(&instrument_id) {
                log::debug!(
                    "Skipping fill adjustment for {instrument_id}: outside reconciliation scope or expired option"
                );
                continue;
            }

            // Skip hedge mode instruments (have venue_position_id) as partial-window
            // adjustment assumes a single net position per instrument
            let is_hedge_mode = position_reports
                .iter()
                .any(|r| r.venue_position_id.is_some());

            if is_hedge_mode {
                log::debug!(
                    "Skipping fill adjustment for {instrument_id}: hedge mode (has venue_position_id)"
                );
                continue;
            }

            let has_retained_position = {
                let cache = self.cache.borrow();
                !cache
                    .positions_open(
                        None,
                        Some(&instrument_id),
                        None,
                        Some(&mass_status.account_id),
                        None,
                    )
                    .is_empty()
            };

            if has_retained_position {
                log::debug!(
                    "Skipping fill adjustment for {instrument_id}: retained open position in cache"
                );
                continue;
            }

            if let Some(instrument) = self.get_instrument(&instrument_id) {
                instruments.push(instrument);
            } else {
                log::debug!(
                    "Skipping fill adjustment for {instrument_id}: instrument not found in cache"
                );
            }
        }

        instruments
    }

    fn defer_pending_cancel_history(
        &self,
        adjusted: &mut AdjustedReports,
        venue_order_histories: Option<&IndexMap<ClientOrderId, Vec<VenueOrderId>>>,
        retained: &RetainedFillState,
        bounded_order_only_ids: &IndexSet<VenueOrderId>,
    ) {
        let cache = self.cache.borrow();

        let pending_cancels = adjusted
            .orders
            .values()
            .filter(|report| report.order_status == OrderStatus::PendingCancel);

        for (report, venue_order_ids) in
            current_order_reports(pending_cancels, venue_order_histories)
        {
            let lifecycle_start = Self::pending_cancel_lifecycle_start(&cache, report, retained);

            // A later void needs position history to reverse a trade booked during recovery
            for id in
                venue_order_ids.unwrap_or_else(|| std::slice::from_ref(&report.venue_order_id))
            {
                if let Some(fills) = adjusted.fills.get_mut(id) {
                    fills.retain(|fill| {
                        !adjusted.order_only_ids.contains(id)
                            && !bounded_order_only_ids.contains(id)
                            && !adjusted
                                .order_only_fill_keys
                                .contains(&fill_report_key(fill))
                            && (fill.venue_position_id.is_some()
                                || lifecycle_start.is_none_or(|start| fill.ts_event >= start))
                    });
                }
            }
        }
    }

    fn pending_cancel_lifecycle_start(
        cache: &Cache,
        report: &OrderStatusReport,
        retained: &RetainedFillState,
    ) -> Option<UnixNanos> {
        if report.venue_position_id.is_some() {
            return None;
        }

        let claim = cache.external_order_claim(&report.instrument_id);

        let order = report
            .client_order_id
            .and_then(|id| cache.order_ref(&id))
            .or_else(|| {
                cache
                    .client_order_id(&report.venue_order_id)
                    .and_then(|id| cache.order_ref(id))
            });

        let strategy = order
            .as_ref()
            .map(|order| order.strategy_id())
            .or(claim)
            .unwrap_or_else(StrategyId::external);

        let lifecycle_start = |strategy| {
            retained
                .netting_lifecycle_starts
                .get(&(report.account_id, report.instrument_id, strategy))
                .copied()
        };

        lifecycle_start(strategy).or_else(|| {
            if claim == Some(strategy)
                && order.is_none_or(|order| order.init_event().reconciliation)
            {
                lifecycle_start(StrategyId::external())
            } else {
                None
            }
        })
    }

    fn applied_fill_key(&self, fill: &OrderFilled) -> Option<FillKey> {
        if fill.last_qty.is_zero() {
            return None;
        }

        let cache = self.cache();
        let order = cache.order(&fill.client_order_id).or_else(|| {
            cache
                .client_order_id(&fill.venue_order_id)
                .and_then(|client_order_id| cache.order(client_order_id))
        })?;

        order.trade_ids().contains(&&fill.trade_id).then_some((
            order.account_id()?,
            order.instrument_id(),
            fill.trade_id,
        ))
    }

    fn create_order_fill(
        &self,
        order: &OrderAny,
        fill: &FillReport,
        instrument: &InstrumentAny,
        pending_fill_keys: &IndexSet<FillKey>,
    ) -> Option<(OrderFilled, FillKey)> {
        if order.is_fill_report_order() && fill.instrument_id != order.instrument_id() {
            log::warn!(
                "Skipping fill report with mismatched instrument for {}",
                order.client_order_id()
            );
            return None;
        }

        if fill.last_qty.is_zero() {
            log::warn!("Skipping zero-quantity fill report: {fill}");
            return None;
        }

        let fill_key = fill_report_key(fill);
        if self.fills_processed.contains_key(&fill_key) || pending_fill_keys.contains(&fill_key) {
            return None;
        }

        let order_side = order.order_side();
        if fill.order_side != order_side {
            log::warn!(
                "Fill side mismatch for {}: cached={:?}, venue={:?}",
                order.client_order_id(),
                order_side,
                fill.order_side,
            );
        }

        let ts_now = self.clock.borrow().timestamp_ns();

        let event = OrderFilled::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            fill.venue_order_id,
            fill.account_id,
            fill.trade_id,
            fill.order_side,
            order.order_type(),
            fill.last_qty,
            fill.last_px,
            instrument.quote_currency(),
            fill.liquidity_side,
            fill.report_id,
            fill.ts_event,
            ts_now,
            true, // reconciliation
            fill.venue_position_id,
            Some(fill.commission),
            None,
            None,
        );

        Some((event, fill_key))
    }
}

struct TargetedOrderCandidate {
    order: OrderAny,
    responsible_clients: IndexSet<ClientId>,
    report: Option<OrderStatusReport>,
}

fn report_leaves_command_pending(order: &OrderAny, report: &OrderStatusReport) -> bool {
    let has_pending_update = order.has_pending_update_command();
    let has_pending_command = has_pending_update || order.has_pending_cancel_command();
    match report.order_status {
        OrderStatus::Accepted => has_pending_command,
        OrderStatus::Triggered if TRIGGERABLE_ORDER_TYPES.contains(&order.order_type()) => {
            has_pending_command
        }
        OrderStatus::Triggered | OrderStatus::PartiallyFilled => has_pending_update,
        status if status.is_closed() => {
            has_pending_command
                && (report.filled_qty > order.filled_qty()
                    || order
                        .venue_order_id()
                        .is_some_and(|id| id != report.venue_order_id))
        }
        _ => false,
    }
}

fn is_retryable_position_correction(
    cache: &Cache,
    position: Option<&Position>,
    order: &OrderAny,
    report: &OrderStatusReport,
) -> bool {
    let client_order_id = order.client_order_id();

    // Lifecycle replacement orders use S-prefixed IDs
    let position_correction_id = order.venue_order_id().is_some_and(|venue_order_id| {
        venue_order_id.as_str() == client_order_id.as_str()
            && !venue_order_id.as_str().starts_with("S-")
    });

    cache.position_id(&client_order_id).is_none()
        && order.position_id().is_none()
        && order.status() == OrderStatus::Accepted
        && order.filled_qty().is_zero()
        && order.strategy_id().is_external()
        && order
            .tags()
            .is_some_and(|tags| tags.contains(&*TAG_RECONCILIATION))
        && order.account_id() == Some(report.account_id)
        && order.instrument_id() == report.instrument_id
        && position_correction_id
        && order.order_type() == report.order_type
        && Some(order.order_side()) == report.order_side
        && order.quantity() == report.quantity
        && position.is_none_or(|position| {
            !position.events.iter().any(|fill| fill.client_order_id == client_order_id)
                && !position.replay_events.iter().any(|event| {
                    matches!(event, PositionReplayEvent::Filled(fill) if fill.client_order_id == client_order_id)
                })
        })
}

fn reconciliation_fill_px(
    instrument: &InstrumentAny,
    cached_signed_qty: Decimal,
    cached_avg_px: Option<Decimal>,
    venue_signed_qty: Decimal,
    venue_avg_px: Option<Decimal>,
    avg_px_reconciliation: AvgPxReconciliation,
    avg_px_precision: Option<u8>,
) -> Option<Decimal> {
    let divides_notional_by_price = instrument
        .instrument_class()
        .divides_notional_by_price(instrument.is_inverse());

    let reconciliation_px = calculate_reconciliation_price(
        cached_signed_qty,
        cached_avg_px,
        venue_signed_qty,
        venue_avg_px,
        avg_px_reconciliation,
        avg_px_precision,
        divides_notional_by_price,
    );

    if divides_notional_by_price
        && avg_px_reconciliation == AvgPxReconciliation::Match
        && same_side_accumulation(cached_signed_qty, venue_signed_qty)
        && let Some(cached_px) = cached_avg_px
        && let Some(venue_px) = venue_avg_px
    {
        let cached_qty = cached_signed_qty.abs();
        let added_qty = venue_signed_qty.abs() - cached_qty;
        let fill_qty = Quantity::from_decimal_dp(added_qty, instrument.size_precision()).ok()?;
        if fill_qty.as_decimal() != added_qty {
            return None;
        }

        let fill_px = (cached_px > Decimal::ZERO && venue_px > Decimal::ZERO)
            .then(|| {
                reconciliation_px
                    .unwrap_or_else(|| inverse_reconciliation_price_ceiling(instrument))
            })
            .and_then(|px| bound_inverse_reconciliation_price(px, instrument))
            .filter(|&px| {
                let entries = [Some((cached_qty, cached_px)), Some((added_qty, px))];
                weighted_entry_px(entries.into_iter(), true).is_some_and(|(_, projected_px)| {
                    position_prices_match(projected_px, venue_px, None, avg_px_precision)
                })
            });

        if fill_px.is_none() {
            let instrument_id = instrument.id();
            log::warn!(
                "Cannot reconcile {instrument_id}: no fill price moves the cached position {cached_signed_qty} @ {cached_px} to the venue position {venue_signed_qty} @ {venue_px}"
            );
        }

        return fill_px;
    }

    reconciliation_px.or(venue_avg_px).or(cached_avg_px)
}

fn inverse_accumulation_has_opposing_legs<'a>(
    mut positions: impl Iterator<Item = &'a Position>,
    cached_signed_qty: Decimal,
    report: Option<&PositionStatusReport>,
) -> bool {
    report.is_some_and(|report| {
        report.avg_px_open.is_some()
            && report.avg_px_open_reconciliation == AvgPxReconciliation::Match
            && (same_side_accumulation(cached_signed_qty, report.signed_decimal_qty)
                || (cached_signed_qty.is_zero() && !report.signed_decimal_qty.is_zero()))
            && positions.any(|position| {
                position.signed_decimal_qty().is_sign_negative()
                    != cached_signed_qty.is_sign_negative()
            })
    })
}

fn index_report_venue_order_id(cache: &mut Cache, order: &OrderAny, report: &OrderStatusReport) {
    if order.status() != OrderStatus::Initialized
        || report_confirms_venue_acceptance(report.order_status)
    {
        index_venue_order_id(cache, order.client_order_id(), report.venue_order_id);
    }
}

fn index_venue_order_id(
    cache: &mut Cache,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) {
    if let Err(e) = cache.index_venue_order_id(&client_order_id, &venue_order_id) {
        log::warn!("Failed to index venue order ID: {e}");
    }
}

fn current_order_reports<'a>(
    reports: impl Iterator<Item = &'a OrderStatusReport>,
    venue_order_histories: Option<&'a IndexMap<ClientOrderId, Vec<VenueOrderId>>>,
) -> impl Iterator<Item = (&'a OrderStatusReport, Option<&'a [VenueOrderId]>)> {
    reports.filter_map(move |report| {
        let history = report
            .client_order_id
            .and_then(|id| venue_order_histories?.get(&id));

        if history.is_some_and(|ids| ids.last() != Some(&report.venue_order_id)) {
            return None;
        }

        Some((report, history.map(Vec::as_slice)))
    })
}

fn sorted_fill_reports<'a>(fills: impl IntoIterator<Item = &'a FillReport>) -> Vec<&'a FillReport> {
    let mut fills: Vec<_> = fills.into_iter().collect();
    fills.sort_by_key(|fill| fill.ts_event);
    fills
}

fn pending_cancel_fill_matches_account(report: &OrderStatusReport, fill: &FillReport) -> bool {
    report.order_status != OrderStatus::PendingCancel || fill.account_id == report.account_id
}

fn same_side_accumulation(cached_signed_qty: Decimal, venue_signed_qty: Decimal) -> bool {
    !cached_signed_qty.is_zero()
        && cached_signed_qty.is_sign_negative() == venue_signed_qty.is_sign_negative()
        && venue_signed_qty.abs() > cached_signed_qty.abs()
}

fn format_log_samples<T>(items: &[T], format_item: impl Fn(&T) -> String) -> String {
    items
        .iter()
        .take(LOG_SAMPLES_MAX)
        .map(format_item)
        .collect::<Vec<_>>()
        .join(", ")
}

fn position_fill_report_matches(
    cache: &Cache,
    report: &FillReport,
    positions: &[PositionRef<'_>],
    mut flip_for_order: impl FnMut(ClientOrderId) -> anyhow::Result<Option<[PositionId; 2]>>,
    mut replay: Option<&mut IndexMap<PositionId, IndexMap<TradeId, Vec<usize>>>>,
) -> bool {
    let Ok(client_order_id) = position_fill_client_order_id(cache, report) else {
        return false;
    };

    let flip = match client_order_id.map(&mut flip_for_order).transpose() {
        Ok(flip) => flip.flatten(),
        Err(_) => return false,
    };

    if let (Some(ids), Some(id)) = (flip, report.venue_position_id)
        && !ids.contains(&id)
    {
        return false;
    }

    let mut matched = false;
    let mut quantity = Quantity::zero(report.last_qty.precision);
    let mut commission = Money::zero(report.commission.currency);

    for position in positions {
        if flip.map_or_else(
            || report.venue_position_id.is_some_and(|id| position.id != id),
            |ids| !ids.contains(&position.id),
        ) {
            continue;
        }

        let totals = if let Some(replay) = replay.as_deref_mut() {
            let indexes = replay
                .entry(position.id)
                .or_insert_with(|| position_fill_report_indexes(position))
                .get(&report.trade_id);
            position_fill_report_totals(
                cache,
                position,
                report,
                client_order_id,
                flip.is_some(),
                indexes
                    .into_iter()
                    .flatten()
                    .map(|&index| &position.replay_events[index]),
            )
        } else {
            position_fill_report_totals(
                cache,
                position,
                report,
                client_order_id,
                flip.is_some(),
                position.replay_events.iter(),
            )
        };

        let Some((position_quantity, position_commission)) = totals else {
            return false;
        };

        let Some(next_quantity) = quantity.checked_add(position_quantity) else {
            return false;
        };

        let Some(next_commission) = commission.checked_add(position_commission) else {
            return false;
        };

        matched |= position_quantity.non_zero();
        quantity = next_quantity;
        commission = next_commission;
    }

    if matched {
        return quantity == report.last_qty && commission == report.commission;
    }

    // A snapshot correction holds the exposure, but only the order carries the venue trade
    if report.venue_position_id.is_some() || flip.is_some() {
        return false;
    }

    let Some(order) = client_order_id.and_then(|id| cache.order_ref(&id)) else {
        return false;
    };

    let latest = order
        .events_ref()
        .iter()
        .rev()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.trade_id == report.trade_id => Some(fill),
            _ => None,
        });

    latest.is_some_and(|fill| {
        fill.reconciliation
            && fill.position_id.is_none()
            && fill.last_qty == report.last_qty
            && fill_matches_report_terms(fill, report)
            && fill.commission == Some(report.commission)
            && fill_matches_report_identity(fill, report, client_order_id)
    })
}

fn fill_matches_report_terms(fill: &OrderFilled, report: &FillReport) -> bool {
    fill.last_px == report.last_px && fill.liquidity_side == report.liquidity_side
}

fn fill_matches_report_identity(
    fill: &OrderFilled,
    report: &FillReport,
    client_order_id: Option<ClientOrderId>,
) -> bool {
    fill.account_id == report.account_id
        && fill.instrument_id == report.instrument_id
        && fill.venue_order_id == report.venue_order_id
        && fill.trade_id == report.trade_id
        && fill.order_side == report.order_side
        && client_order_id.is_none_or(|id| fill.client_order_id == id)
}

fn position_fill_client_order_id(
    cache: &Cache,
    report: &FillReport,
) -> anyhow::Result<Option<ClientOrderId>> {
    let venue_owner = cache.client_order_id(&report.venue_order_id).copied();

    if report.client_order_id.is_some_and(|id| {
        id.as_str() == report.venue_order_id.as_str()
            && venue_owner.is_some_and(|owner| owner != id)
    }) {
        let order = cache.cached_order_for_runtime_report(
            report.client_order_id,
            report.venue_order_id,
            report.account_id,
            report.instrument_id,
        )?;
        return Ok(order
            .as_ref()
            .map(Order::client_order_id)
            .or(report.client_order_id));
    }

    Ok(report.client_order_id.or(venue_owner))
}

fn position_fill_report_indexes(position: &Position) -> IndexMap<TradeId, Vec<usize>> {
    let mut replay = IndexMap::<_, Vec<usize>>::new();

    for (index, event) in position.replay_events.iter().enumerate() {
        if let PositionReplayEvent::Filled(fill) = event {
            replay.entry(fill.trade_id).or_default().push(index);
        }
    }

    replay
}

fn position_fill_report_totals<'a>(
    cache: &Cache,
    position: &Position,
    report: &FillReport,
    client_order_id: Option<ClientOrderId>,
    order_has_flip: bool,
    replay: impl Iterator<Item = &'a PositionReplayEvent> + Clone,
) -> Option<(Quantity, Money)> {
    let zero = (
        Quantity::zero(report.last_qty.precision),
        Money::zero(report.commission.currency),
    );

    let mut fills = replay.filter_map(|event| match event {
        PositionReplayEvent::Filled(fill)
            if fill.position_id == Some(position.id)
                && fill.trade_id == report.trade_id
                && fill.venue_order_id == report.venue_order_id
                && client_order_id.is_none_or(|id| fill.client_order_id == id) =>
        {
            Some(fill)
        }
        _ => None,
    });

    let Some(source) = fills.next() else {
        return Some(zero);
    };

    let (mut quantity, mut commission) = zero;
    let mut latest_px = None;
    let mut matched_terms = false;

    for fill in std::iter::once(source).chain(fills.clone()) {
        if !fill_matches_report_identity(fill, report, Some(source.client_order_id)) {
            return None;
        }

        // A restatement records its own price and liquidity without adding another fragment
        matched_terms |= fill_matches_report_terms(fill, report);

        if latest_px
            .replace(fill.last_px)
            .is_some_and(|px| px != fill.last_px)
        {
            continue;
        }

        let fee = fill.commission?;
        if fee.currency != commission.currency || fill.liquidity_side != source.liquidity_side {
            return None;
        }

        quantity = quantity.checked_add(fill.last_qty)?;
        commission = commission.checked_add(fee)?;
    }

    // A mismatched fragment must not turn the other leg into a complete execution
    if !matched_terms {
        return None;
    }

    let mut corrections = position
        .fill_voids
        .iter()
        .filter(|correction| {
            correction.event.trade_id == source.trade_id
                && correction.event.venue_order_id == source.venue_order_id
                && correction.event.client_order_id == source.client_order_id
        })
        .peekable();

    if corrections.peek().is_none() {
        return Some((quantity, commission));
    }

    corrected_fill_report_totals(
        cache,
        report,
        source,
        fills,
        corrections,
        (quantity, commission),
        order_has_flip,
    )
}

fn corrected_fill_report_totals<'a>(
    cache: &Cache,
    report: &FillReport,
    source: &OrderFilled,
    fills: impl Iterator<Item = &'a OrderFilled>,
    mut corrections: impl DoubleEndedIterator<Item = &'a PositionFillVoid>,
    (quantity, commission): (Quantity, Money),
    order_has_flip: bool,
) -> Option<(Quantity, Money)> {
    let reported = (report.last_qty, report.commission);
    let matches_original =
        (quantity, commission) == reported && fill_matches_report_terms(source, report);

    // An unsplit original remains provable from position history after an order purge
    if !order_has_flip && matches_original {
        return Some((quantity, commission));
    }

    let order = cache.order_ref(&source.client_order_id)?;
    let mut events = order.events_ref().iter();

    let original = events.find_map(|event| match event {
        OrderEventAny::Filled(fill) if fill.trade_id == source.trade_id => Some(fill),
        _ => None,
    })?;

    // A split can retain the original fill as the cause of its opening fragment
    if (source.event_id != original.event_id && source.causation_id != Some(original.event_id))
        || !fill_matches_report_identity(original, report, Some(source.client_order_id))
        || original.last_px != source.last_px
        || original.liquidity_side != source.liquidity_side
    {
        return None;
    }

    let remaining = |correction: &PositionFillVoid| {
        let fee = correction
            .commission_voided
            .unwrap_or(Money::zero(commission.currency));

        if fee.currency != commission.currency {
            return None;
        }

        Some((
            quantity.checked_sub(correction.voided_qty)?,
            commission.checked_sub(fee)?,
        ))
    };

    // The proven route can also carry later, unsplit trades on the same order
    if order_has_flip && quantity < original.last_qty {
        return remaining(corrections.next_back()?);
    }

    if original.last_qty != quantity || original.commission != Some(commission) {
        return None;
    }

    if matches_original {
        return Some((quantity, commission));
    }

    // A netting flip records both fragments at the original price before any restatement
    let mut restatements = fills
        .skip_while(|fill| fill.last_px == source.last_px)
        .peekable();
    let mut totals = (quantity, commission);
    let mut order_fill = original;
    let mut position_fill = source;
    let mut last_void = None;
    let mut matched = None;

    // Match each historical price against the quantity and fee in effect at that time
    for event in events {
        match event {
            OrderEventAny::Filled(fill) if fill.trade_id == source.trade_id => {
                // A rejected restatement leaves the position at its prior price. The order can
                // return to that price without the position recording another event.
                order_fill = fill;

                if let Some(applied) =
                    restatements.next_if(|record| record.event_id == fill.event_id)
                {
                    position_fill = applied;
                }
            }
            OrderEventAny::FillVoided(void) if void.trade_id == source.trade_id => {
                let removed = (
                    void.voided_qty,
                    void.commission_voided.filter(|fee| !fee.is_zero()),
                );

                // Changing only working leaves does not create another position allocation
                if last_void.replace(removed) == Some(removed) {
                    continue;
                }

                let correction = corrections.next()?;
                if removed != (correction.voided_qty, correction.commission_voided) {
                    return None;
                }

                totals = remaining(correction)?;
            }
            _ => continue,
        }

        if totals == reported
            && fill_matches_report_terms(order_fill, report)
            && fill_matches_report_terms(position_fill, report)
        {
            matched = Some(totals);
        }
    }

    if corrections.next().is_some() {
        return None;
    }

    matched
}

#[cfg(test)]
pub(crate) mod tests {
    use nautilus_common::{clock::VirtualClock, config::ConfigError, messages::ExecutionEvent};
    use nautilus_core::{DurationNanos, Params, time::get_atomic_clock_static};
    use nautilus_execution::{
        engine::stubs::StubExecutionClient, reconciliation::generate_reconciliation_order_events,
    };
    use nautilus_model::{
        accounts::AccountAny,
        data::InstrumentClose,
        enums::{
            AccountType, ContingencyType, InstrumentCloseType, LiquiditySide, OmsType, OrderType,
            PositionSide, TimeInForce,
        },
        events::order::{
            OrderEventType,
            spec::{
                OrderAcceptedSpec, OrderInitializedSpec, OrderPendingCancelSpec,
                OrderPendingUpdateSpec, OrderUpdatedSpec,
            },
        },
        identifiers::{Symbol, TraderId, Venue},
        instruments::{
            CryptoOption, CurrencyPair, Instrument,
            stubs::{
                binary_option, btcusd_bybit, crypto_option_btc_deribit, crypto_perpetual_ethusdt,
            },
        },
        orders::{FILL_REPORT_ORDER_TAG, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{AccountBalance, Currency, MarginBalance, Money, Price, fixed::FIXED_PRECISION},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::{
        super::{
            emitter::ExecutionEventEmitter,
            reconciliation::tests::{CommissionOutcome, CommissionStubClient},
        },
        *,
    };

    #[rstest]
    #[case::exact_close("1.000", true, false, false)]
    #[case::crosses_position("1.001", false, false, false)]
    #[case::purged_hedge_leg("1.000", true, true, false)]
    #[case::purged_hedge_leg_placeholder("1.000", true, true, true)]
    fn test_prepare_position_fill_report_uses_mapped_hedge_leg(
        #[case] qty: &str,
        #[case] ready: bool,
        #[case] purged: bool,
        #[case] placeholder: bool,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let position_id = PositionId::from("P-MAPPED-HEDGE");
        let position = insert_open_position(
            &cache,
            &instrument,
            position_id,
            OrderSide::Sell,
            "1.000",
            "3000.00",
        );
        let client_order_id = ClientOrderId::from("O-MAPPED-HEDGE");
        let venue_order_id = VenueOrderId::from("V-MAPPED-HEDGE");
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            venue_order_id,
            instrument.id(),
            ClientId::from("TEST"),
        );
        let order = cache.borrow().order_owned(&client_order_id).unwrap();

        {
            let mut cache = cache.borrow_mut();
            cache
                .add_position_id(
                    &position_id,
                    &instrument.id().venue,
                    &client_order_id,
                    &order.strategy_id(),
                )
                .unwrap();

            if purged {
                let canceled = TestOrderEventStubs::canceled(
                    &order,
                    position.account_id,
                    Some(venue_order_id),
                );
                cache.update_order(&canceled).unwrap();
                cache.purge_order(client_order_id, false).unwrap();
                assert!(!cache.order_exists(&client_order_id));
            }
        }

        let reported_client_order_id = if placeholder {
            Some(ClientOrderId::from(venue_order_id.as_str()))
        } else {
            (!purged).then_some(client_order_id)
        };

        let mut report = FillReport::new(
            position.account_id,
            instrument.id(),
            venue_order_id,
            TradeId::from("T-MAPPED-HEDGE"),
            OrderSide::Buy,
            Quantity::from(qty),
            Price::from("3010.00"),
            Money::from("0.15 USDT"),
            LiquiditySide::Taker,
            reported_client_order_id,
            None,
            UnixNanos::from(10),
            UnixNanos::from(20),
            None,
        );

        let venue_position = PositionStatusReport::new(
            position.account_id,
            instrument.id(),
            PositionSide::Short,
            Quantity::from("2.000"),
            UnixNanos::from(5),
            UnixNanos::from(6),
            None,
            Some(position_id),
            Some(dec!(3000.00)),
        );

        let other_venue_position = PositionStatusReport::new(
            position.account_id,
            instrument.id(),
            PositionSide::Long,
            Quantity::from("3.250"),
            UnixNanos::from(5),
            UnixNanos::from(6),
            None,
            Some(PositionId::from("P-OTHER-HEDGE")),
            Some(dec!(2990.00)),
        );

        let result = manager
            .prepare_position_fill_report(&mut report, &[other_venue_position, venue_position]);

        if ready {
            assert!(matches!(
                result.unwrap(),
                PositionFillReportPreparation::Ready
            ));
            assert_eq!(report.venue_position_id, Some(position_id));
            assert_eq!(
                report.client_order_id,
                reported_client_order_id.map(|_| client_order_id),
            );
            assert_eq!(
                cache.borrow().position_id(&client_order_id),
                Some(&position_id)
            );
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "fill T-MAPPED-HEDGE without a venue position ID would cross position P-MAPPED-HEDGE",
            );
            assert_eq!(report.venue_position_id, None);
        }
    }

    #[rstest]
    fn test_create_fill_report_order_fill_rejects_source_instrument_mismatch() {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let (_, mut fill) = external_report_with_partial_fill(&instrument);
        let init = OrderInitializedSpec::builder()
            .instrument_id(instrument.id())
            .quantity(fill.last_qty)
            .reconciliation(true)
            .tags(vec![Ustr::from(FILL_REPORT_ORDER_TAG)])
            .build();
        let mut order = OrderAny::try_from(init).unwrap();
        order
            .apply(OrderEventAny::Accepted(
                OrderAcceptedSpec::builder()
                    .account_id(fill.account_id)
                    .venue_order_id(fill.venue_order_id)
                    .build(),
            ))
            .unwrap();
        let manager = ExecutionManager::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            Rc::new(RefCell::new(Cache::default())),
            ExecutionManagerConfig::default(),
        )
        .unwrap();
        manager
            .create_order_fill(&order, &fill, &instrument, &IndexSet::new())
            .expect("matching source instrument produces a fill");
        fill.instrument_id = btcusd_bybit().id();

        let result = manager.create_order_fill(&order, &fill, &instrument, &IndexSet::new());

        assert_eq!(result, None);
    }

    #[rstest]
    fn test_new_validates_open_check_lookback_mins_boundaries() {
        let create_manager = |mins| {
            ExecutionManager::new(
                Rc::new(RefCell::new(VirtualClock::new())),
                Rc::new(RefCell::new(Cache::default())),
                ExecutionManagerConfig {
                    open_check_lookback_mins: Some(mins),
                    ..Default::default()
                },
            )
        };

        assert!(create_manager(307_445_734).is_ok());
        assert!(matches!(
            create_manager(307_445_735),
            Err(ConfigError::Range { field, .. })
                if field == "ExecutionManagerConfig.open_check_lookback_mins"
        ));
    }

    #[rstest]
    fn test_new_validates_reconciliation_lookback_mins_boundaries() {
        let create_manager = |mins| {
            ExecutionManager::new(
                Rc::new(RefCell::new(VirtualClock::new())),
                Rc::new(RefCell::new(Cache::default())),
                ExecutionManagerConfig {
                    lookback_mins: Some(mins),
                    ..Default::default()
                },
            )
        };

        assert!(create_manager(307_445_734_561_825_860).is_ok());
        assert!(matches!(
            create_manager(307_445_734_561_825_861),
            Err(ConfigError::Range { field, .. })
                if field == "ExecutionManagerConfig.lookback_mins"
        ));
    }

    #[rstest]
    fn test_new_reports_every_invalid_lookback_field() {
        let error = ExecutionManager::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            Rc::new(RefCell::new(Cache::default())),
            ExecutionManagerConfig {
                lookback_mins: Some(307_445_734_561_825_861),
                open_check_lookback_mins: Some(307_445_735),
                position_check_lookback_mins: 307_445_735,
                ..Default::default()
            },
        )
        .expect_err("all lookback fields are out of range");

        let ConfigError::Multiple { errors } = error else {
            panic!("expected a `Multiple` error, was {error:?}");
        };

        let fields = errors
            .iter()
            .map(|e| match e {
                ConfigError::Range { field, .. } => field.as_str(),
                other => panic!("expected a `Range` error, was {other:?}"),
            })
            .collect::<Vec<_>>();

        assert_eq!(
            fields,
            [
                "ExecutionManagerConfig.lookback_mins",
                "ExecutionManagerConfig.open_check_lookback_mins",
                "ExecutionManagerConfig.position_check_lookback_mins",
            ]
        );
    }

    struct PositionCoverageStubClient;

    #[async_trait::async_trait(?Send)]
    impl ExecutionClient for PositionCoverageStubClient {
        fn is_connected(&self) -> bool {
            true
        }

        fn client_id(&self) -> ClientId {
            ClientId::from("BYBIT")
        }

        fn account_id(&self) -> AccountId {
            AccountId::from("TEST-001")
        }

        fn venue(&self) -> Venue {
            Venue::from("BYBIT")
        }

        fn oms_type(&self) -> OmsType {
            OmsType::Netting
        }

        fn get_account(&self) -> Option<AccountAny> {
            None
        }

        fn provides_bulk_position_coverage(&self, instrument_id: InstrumentId) -> bool {
            !instrument_id.symbol.as_str().ends_with("-SPOT")
        }

        fn generate_account_state(
            &self,
            _balances: Vec<AccountBalance>,
            _margins: Vec<MarginBalance>,
            _reported: bool,
            _ts_event: UnixNanos,
            _info: Option<Params>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn start(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn cached_commission_fixtures() -> (
        ExecutionManager,
        Rc<RefCell<Cache>>,
        OrderAny,
        OrderStatusReport,
        InstrumentAny,
    ) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .expect("instrument is cacheable");
        let client_order_id = ClientOrderId::from("O-COMMISSION-CACHED");
        let venue_order_id = VenueOrderId::from("V-COMMISSION-CACHED");
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            venue_order_id,
            instrument.id(),
            ClientId::from("STUB"),
        );
        let order = cache
            .borrow()
            .order_owned(&client_order_id)
            .expect("accepted order is cached");
        let report = OrderStatusReport::new(
            AccountId::from("TEST-001"),
            instrument.id(),
            Some(client_order_id),
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Filled,
            Quantity::from("10.0"),
            Quantity::from("10.0"),
            UnixNanos::from(1),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        )
        .with_avg_px(dec!(100.0));
        let manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                .expect("valid config");

        (manager, cache, order, report, instrument)
    }

    fn external_report_with_partial_fill(
        instrument: &InstrumentAny,
    ) -> (OrderStatusReport, FillReport) {
        let account_id = AccountId::from("STUB-001");
        let venue_order_id = VenueOrderId::from("V-EXT-1");
        let report = OrderStatusReport::new(
            account_id,
            instrument.id(),
            None,
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Filled,
            Quantity::from("10.0"),
            Quantity::from("10.0"),
            UnixNanos::from(1),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        )
        .with_price(Price::from("100.00"))
        .with_avg_px(dec!(100.0));

        let fill = FillReport::new(
            account_id,
            instrument.id(),
            venue_order_id,
            TradeId::from("T-EXT-1"),
            OrderSide::Buy,
            Quantity::from("4.0"),
            Price::from("100.00"),
            Money::new(0.1, Currency::USDT()),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );

        (report, fill)
    }

    fn inferred_fills(events: &[OrderEventAny]) -> Vec<OrderFilled> {
        events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(filled) if filled.last_qty == Quantity::from("6.0") => {
                    Some(filled.clone())
                }
                _ => None,
            })
            .collect()
    }

    #[rstest]
    fn test_handle_external_order_applies_venue_commission_to_inferred_fill() {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .expect("instrument is cacheable");
        let manager = ExecutionManager::new(clock, cache, ExecutionManagerConfig::default())
            .expect("valid config");
        let (report, fill) = external_report_with_partial_fill(&instrument);
        let expected = Money::new(2.5, Currency::USDT());
        let client = CommissionStubClient::new(CommissionOutcome::Value(expected));
        let mut fill_queue = ReconciliationFillQueue::default();

        let (events, _) = manager.handle_external_order(
            &report,
            AccountId::from("STUB-001"),
            &instrument,
            &[&fill],
            false,
            Some(&mut fill_queue),
            Some(&client),
        );

        let inferred = inferred_fills(&events);
        assert_eq!(inferred.len(), 1, "one inferred fill covers the 6.0 gap");
        assert_eq!(inferred[0].commission, Some(expected));
    }

    #[rstest]
    fn test_submitted_order_accepts_status_without_authoritative_fills(
        #[values(false, true)] is_snapshot: bool,
    ) {
        let (mut manager, _cache, order, report, instrument) = cached_commission_fixtures();
        let mut submitted =
            OrderAny::from_events(order.events().into_iter().take(2).cloned().collect()).unwrap();
        assert_eq!(submitted.status(), OrderStatus::Submitted);
        let mut client = CommissionStubClient::new(CommissionOutcome::Failure);
        client.requires_authoritative_fills = true;
        let mut queue = ReconciliationFillQueue::default();

        let events = manager.reconcile_order_with_fills(
            is_snapshot,
            &submitted,
            &report,
            &[],
            Some(&instrument),
            &mut queue,
            Some(&client),
        );

        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], OrderEventAny::Accepted(_)));
        submitted.apply(events[0].clone()).unwrap();
        assert_eq!(submitted.status(), OrderStatus::Accepted);
        assert_eq!(submitted.quantity(), report.quantity);
        assert_eq!(submitted.filled_qty(), Quantity::from("0.0"));
        assert_eq!(submitted.venue_order_id(), Some(report.venue_order_id));
        assert!(submitted.trade_ids().is_empty());
        assert!(submitted.commissions().is_empty());
        assert_eq!(client.seen(), None);
    }

    #[rstest]
    fn test_external_order_defers_missing_authoritative_fills(
        #[values(0, 4, 10)] recovered_qty: u32,
        #[values(
            OrderStatus::PartiallyFilled,
            OrderStatus::Filled,
            OrderStatus::Canceled
        )]
        status: OrderStatus,
    ) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let manager = ExecutionManager::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            Rc::clone(&cache),
            ExecutionManagerConfig::default(),
        )
        .unwrap();
        let (mut report, mut fill) = external_report_with_partial_fill(&instrument);
        report.order_status = status;

        if status != OrderStatus::Filled {
            report.quantity = Quantity::from("20.0");
        }

        fill.last_qty = Quantity::from_decimal_dp(Decimal::from(recovered_qty), 1).unwrap();

        let reports = if recovered_qty == 0 {
            vec![]
        } else {
            vec![&fill]
        };

        let mut client =
            CommissionStubClient::new(CommissionOutcome::Value(Money::from("2.5 USDT")));
        client.requires_authoritative_fills = true;
        let mut queue = ReconciliationFillQueue::default();
        let (events, metadata) = manager.handle_external_order(
            &report,
            report.account_id,
            &instrument,
            &reports,
            false,
            Some(&mut queue),
            Some(&client),
        );

        let fills = events
            .iter()
            .filter_map(|event| {
                if let OrderEventAny::Filled(fill) = event {
                    Some(fill)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        assert_eq!(client.seen(), None);

        assert_eq!(fills.len(), usize::from(recovered_qty != 0));

        if recovered_qty != 0 {
            assert_eq!(fills[0].trade_id, fill.trade_id);
            assert_eq!(fills[0].last_qty, fill.last_qty);
            assert_eq!(fills[0].last_px, fill.last_px);
            assert_eq!(fills[0].commission, Some(fill.commission));
        }

        let metadata = metadata.unwrap();
        assert_eq!(metadata.venue_order_id, report.venue_order_id);
        assert_eq!(events[0].client_order_id(), metadata.client_order_id);
        assert!(matches!(events[0], OrderEventAny::Accepted(_)));

        for event in &events {
            cache.borrow_mut().update_order(event).unwrap();
        }

        let cache = cache.borrow();
        let order = cache.order(&metadata.client_order_id).unwrap();
        assert_eq!(order.quantity(), report.quantity);
        assert_eq!(order.filled_qty(), fill.last_qty);
        assert_eq!(order.order_side(), report.order_side.unwrap());
        assert_eq!(order.order_type(), report.order_type);
        assert_eq!(order.price(), report.price);
        assert_eq!(order.venue_order_id(), Some(report.venue_order_id));
        assert_eq!(order.account_id(), Some(report.account_id));
        assert_eq!(
            order.status(),
            if recovered_qty == 0 {
                OrderStatus::Accepted
            } else if recovered_qty == 10 {
                status
            } else {
                OrderStatus::PartiallyFilled
            },
        );
        assert_eq!(
            order.commissions().get(&fill.commission.currency),
            if recovered_qty == 0 {
                None
            } else {
                Some(&fill.commission)
            },
        );
        assert_eq!(
            order.trade_ids(),
            if recovered_qty == 0 {
                vec![]
            } else {
                vec![&fill.trade_id]
            },
        );
    }

    #[rstest]
    fn test_handle_external_order_skips_inferred_fill_when_commission_fails() {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .expect("instrument is cacheable");
        let manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                .expect("valid config");
        let (report, fill) = external_report_with_partial_fill(&instrument);
        let client = CommissionStubClient::new(CommissionOutcome::Failure);
        let mut fill_queue = ReconciliationFillQueue::default();

        let (events, metadata) = manager.handle_external_order(
            &report,
            AccountId::from("STUB-001"),
            &instrument,
            &[&fill],
            false,
            Some(&mut fill_queue),
            Some(&client),
        );

        assert!(events.is_empty());
        assert!(metadata.is_none());
        assert!(fill_queue.pending_fill_keys.is_empty());
        assert!(
            cache
                .borrow()
                .order(&ClientOrderId::from(report.venue_order_id.as_str()))
                .is_none(),
            "commission failure must precede external order cache mutation"
        );

        let expected = Money::new(2.5, Currency::USDT());
        let retry_client = CommissionStubClient::new(CommissionOutcome::Value(expected));
        let (retry_events, retry_metadata) = manager.handle_external_order(
            &report,
            AccountId::from("STUB-001"),
            &instrument,
            &[&fill],
            false,
            Some(&mut fill_queue),
            Some(&retry_client),
        );
        let inferred = inferred_fills(&retry_events);

        assert!(retry_metadata.is_some());
        assert_eq!(inferred.len(), 1);
        assert_eq!(inferred[0].commission, Some(expected));
        assert_eq!(fill_queue.pending_fill_keys.len(), 1);
        assert!(
            cache
                .borrow()
                .order(&ClientOrderId::from(report.venue_order_id.as_str()))
                .is_some()
        );
    }

    #[rstest]
    fn test_handle_external_order_without_explicit_fills_resolves_commission_before_cache() {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .expect("instrument is cacheable");
        let manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                .expect("valid config");
        let (report, _) = external_report_with_partial_fill(&instrument);
        let failing_client = CommissionStubClient::new(CommissionOutcome::Failure);

        let (failed_events, failed_metadata) = manager.handle_external_order(
            &report,
            AccountId::from("STUB-001"),
            &instrument,
            &[],
            false,
            None,
            Some(&failing_client),
        );

        assert!(failed_events.is_empty());
        assert!(failed_metadata.is_none());
        assert!(
            cache
                .borrow()
                .order(&ClientOrderId::from(report.venue_order_id.as_str()))
                .is_none()
        );

        let expected = Money::new(4.0, Currency::USDT());
        let retry_client = CommissionStubClient::new(CommissionOutcome::Value(expected));
        let (retry_events, retry_metadata) = manager.handle_external_order(
            &report,
            AccountId::from("STUB-001"),
            &instrument,
            &[],
            false,
            None,
            Some(&retry_client),
        );

        let fills: Vec<_> = retry_events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect();

        assert!(retry_metadata.is_some());
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].last_qty, Quantity::from("10.0"));
        assert_eq!(fills[0].commission, Some(expected));
    }

    #[rstest]
    fn test_handle_external_order_with_no_override_emits_fill_without_commission() {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .expect("instrument is cacheable");
        let manager = ExecutionManager::new(clock, cache, ExecutionManagerConfig::default())
            .expect("valid config");
        let (report, fill) = external_report_with_partial_fill(&instrument);
        let client = CommissionStubClient::new(CommissionOutcome::NoOverride);
        let mut fill_queue = ReconciliationFillQueue::default();

        let (events, _) = manager.handle_external_order(
            &report,
            AccountId::from("STUB-001"),
            &instrument,
            &[&fill],
            false,
            Some(&mut fill_queue),
            Some(&client),
        );

        let inferred = inferred_fills(&events);
        assert_eq!(inferred.len(), 1);
        assert_eq!(inferred[0].commission, None);
    }

    #[rstest]
    fn test_handle_external_order_indexes_venue_order_id() {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .expect("instrument is cacheable");
        let manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                .expect("valid config");
        let (report, _) = external_report_with_partial_fill(&instrument);
        let client = CommissionStubClient::new(CommissionOutcome::NoOverride);

        manager.handle_external_order(
            &report,
            AccountId::from("STUB-001"),
            &instrument,
            &[],
            false,
            None,
            Some(&client),
        );

        assert_eq!(
            cache.borrow().client_order_id(&report.venue_order_id),
            Some(&ClientOrderId::from(report.venue_order_id.as_str()))
        );
    }

    #[rstest]
    #[case::contingency_without_linked_orders(true)]
    #[case::limit_without_price(false)]
    fn test_handle_external_order_skips_report_when_order_creation_fails(
        #[case] invalid_contingency: bool,
    ) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .expect("instrument is cacheable");
        let manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                .expect("valid config");
        let (mut report, _) = external_report_with_partial_fill(&instrument);
        if invalid_contingency {
            report.contingency_type = Some(ContingencyType::Oco);
        } else {
            report.price = None;
        }

        let client = CommissionStubClient::new(CommissionOutcome::NoOverride);

        let (events, metadata) = manager.handle_external_order(
            &report,
            AccountId::from("STUB-001"),
            &instrument,
            &[],
            false,
            None,
            Some(&client),
        );

        assert!(events.is_empty());
        assert!(metadata.is_none());
        assert!(
            cache
                .borrow()
                .order(&ClientOrderId::from(report.venue_order_id.as_str()))
                .is_none()
        );
    }

    #[rstest]
    #[case::filled(
        OrderStatus::Filled,
        "10.0",
        "6.0",
        Price::from_decimal_dp(dec!(33.3333333333333333), FIXED_PRECISION).unwrap(),
        1
    )]
    #[case::canceled(OrderStatus::Canceled, "8.0", "4.0", "20.00", 2)]
    #[case::expired(OrderStatus::Expired, "8.0", "4.0", "20.00", 2)]
    fn test_cached_reconciliation_applies_explicit_fill_and_defers_failed_residual(
        #[case] status: OrderStatus,
        #[case] filled_qty: Quantity,
        #[case] residual_qty: Quantity,
        #[case] residual_px: Price,
        #[case] event_count: usize,
    ) {
        let (mut manager, _cache, order, mut report, instrument) = cached_commission_fixtures();
        report.order_status = status;
        report.filled_qty = filled_qty;
        report.avg_px = Some(dec!(60.0));

        let explicit_fill = FillReport::new(
            report.account_id,
            report.instrument_id,
            report.venue_order_id,
            TradeId::from("T-COMMISSION-EXPLICIT"),
            OrderSide::Buy,
            Quantity::from("4.0"),
            Price::from("100.0"),
            Money::new(0.25, Currency::USDT()),
            LiquiditySide::Taker,
            report.client_order_id,
            None,
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );

        let failing_client = CommissionStubClient::new(CommissionOutcome::Failure);
        let mut fill_queue = ReconciliationFillQueue::default();

        let first_events = manager.reconcile_order_with_fills(
            true,
            &order,
            &report,
            &[&explicit_fill],
            Some(&instrument),
            &mut fill_queue,
            Some(&failing_client),
        );
        let mut working = order;
        for event in &first_events {
            working
                .apply(event.clone())
                .expect("explicit fill projects cleanly");
        }

        assert_eq!(first_events.len(), 1);

        let OrderEventAny::Filled(explicit) = &first_events[0] else {
            panic!("expected the valid explicit fill");
        };

        assert_eq!(explicit.last_qty, Quantity::from("4.0"));
        assert_eq!(
            explicit.commission,
            Some(Money::new(0.25, Currency::USDT()))
        );
        assert_eq!(working.status(), OrderStatus::PartiallyFilled);

        let expected = Money::new(1.5, Currency::USDT());
        let retry_client = CommissionStubClient::new(CommissionOutcome::Value(expected));
        let mut reported_residual = explicit_fill.clone();
        reported_residual.trade_id = TradeId::from("T-COMMISSION-RESIDUAL");
        reported_residual.last_qty = residual_qty;
        reported_residual.last_px = residual_px;
        reported_residual.commission = expected;

        let residual_reports = if status == OrderStatus::Filled {
            Vec::new()
        } else {
            vec![&reported_residual]
        };

        let retry_events = manager.reconcile_order_with_fills(
            true,
            &working,
            &report,
            &residual_reports,
            Some(&instrument),
            &mut fill_queue,
            Some(&retry_client),
        );

        assert_eq!(retry_events.len(), event_count);

        let OrderEventAny::Filled(residual) = &retry_events[0] else {
            panic!("expected the residual fill");
        };

        assert_eq!(residual.last_qty, residual_qty);
        assert_eq!(residual.last_px, residual_px);
        assert_eq!(residual.commission, Some(expected));
        assert_eq!(
            retry_client.seen(),
            (status == OrderStatus::Filled).then_some((
                residual_qty,
                residual.last_px,
                residual.liquidity_side
            )),
            "commission must use the exact price and liquidity carried by the residual fill"
        );

        for event in &retry_events {
            working
                .apply(event.clone())
                .expect("residual precedes terminal status");
        }

        retry_client.clear_seen();
        let replay = manager.reconcile_order_with_fills(
            true,
            &working,
            &report,
            &[],
            Some(&instrument),
            &mut fill_queue,
            Some(&retry_client),
        );

        assert_eq!(working.status(), status);
        assert_eq!(working.filled_qty(), filled_qty);
        assert_eq!(
            working.commissions().get(&Currency::USDT()),
            Some(&Money::from("1.75 USDT"))
        );
        assert!(replay.is_empty());
        assert_eq!(retry_client.seen(), None);
    }

    #[rstest]
    fn test_cached_reconciliation_projects_earliest_fill_before_rejected_fill() {
        let (mut manager, _cache, order, mut report, instrument) = cached_commission_fixtures();
        report.order_status = OrderStatus::PartiallyFilled;
        report.filled_qty = Quantity::from("6.0");
        report.ts_last = UnixNanos::from(4);

        let [later, earlier] = [("T-LATER", "101.0", 3), ("T-EARLIER", "99.0", 2)].map(
            |(trade_id, price, timestamp)| {
                FillReport::new(
                    report.account_id,
                    report.instrument_id,
                    report.venue_order_id,
                    TradeId::from(trade_id),
                    OrderSide::Buy,
                    order.quantity(),
                    Price::from(price),
                    Money::from("0.25 USDT"),
                    LiquiditySide::Taker,
                    report.client_order_id,
                    None,
                    UnixNanos::from(timestamp),
                    UnixNanos::from(timestamp),
                    None,
                )
            },
        );

        let mut fill_queue = ReconciliationFillQueue::default();

        let events = manager.reconcile_order_with_fills(
            true,
            &order,
            &report,
            &[&later, &earlier],
            Some(&instrument),
            &mut fill_queue,
            None,
        );

        let [OrderEventAny::Filled(fill)] = events.as_slice() else {
            panic!("Expected only the earliest fill, received {events:?}");
        };

        assert_eq!(fill.trade_id, earlier.trade_id);
        assert_eq!(fill.ts_event, earlier.ts_event);
        assert_eq!(fill.last_qty, earlier.last_qty);
        assert_eq!(fill.last_px, earlier.last_px);
        assert_eq!(fill.commission, Some(earlier.commission));
    }

    #[rstest]
    fn test_cached_reconciliation_preserves_explicit_fill_side() {
        let (mut manager, _cache, order, mut report, instrument) = cached_commission_fixtures();
        report.order_status = OrderStatus::PartiallyFilled;
        report.filled_qty = Quantity::from("4.0");
        let trade_id = TradeId::from("T-CONFLICTING-SIDE");

        let explicit_fill = FillReport::new(
            report.account_id,
            report.instrument_id,
            report.venue_order_id,
            trade_id,
            OrderSide::Sell,
            Quantity::from("4.0"),
            Price::from("100.0"),
            Money::new(0.25, Currency::USDT()),
            LiquiditySide::Taker,
            report.client_order_id,
            None,
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );

        let mut fill_queue = ReconciliationFillQueue::default();

        let events = manager.reconcile_order_with_fills(
            true,
            &order,
            &report,
            &[&explicit_fill],
            Some(&instrument),
            &mut fill_queue,
            None,
        );

        assert_eq!(events.len(), 1);

        let OrderEventAny::Filled(fill) = &events[0] else {
            panic!("expected the explicit fill");
        };

        assert_eq!(fill.trade_id, trade_id);
        assert_eq!(fill.order_side, OrderSide::Sell);
        assert_eq!(fill.last_qty, Quantity::from("4.0"));
        assert_eq!(fill.last_px, Price::from("100.0"));
    }

    #[rstest]
    fn test_continuous_report_preserves_newer_fills() {
        let (mut manager, _cache, mut order, mut report, instrument) = cached_commission_fixtures();
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("T-NEWER-STREAM")),
            None,
            Some(Price::from("100.00")),
            Some(Quantity::from("2.0")),
            Some(LiquiditySide::Maker),
            None,
            None,
            Some(AccountId::from("TEST-001")),
        );
        order.apply(fill).unwrap();
        report.order_status = OrderStatus::PartiallyFilled;
        report.filled_qty = Quantity::from("1.0");
        let mut fill_queue = ReconciliationFillQueue::default();

        let events = manager.reconcile_order_with_fills(
            false,
            &order,
            &report,
            &[],
            Some(&instrument),
            &mut fill_queue,
            None,
        );

        assert!(events.is_empty());
        assert!(fill_queue.pending_fill_keys.is_empty());
    }

    #[rstest]
    #[case::canceled_with_fills(OrderStatus::Canceled, true)]
    #[case::canceled_without_fills(OrderStatus::Canceled, false)]
    #[case::filled_without_fills(OrderStatus::Filled, false)]
    fn test_cached_snapshot_without_instrument_defers_unaccounted_fills(
        #[case] status: OrderStatus,
        #[case] has_fills: bool,
    ) {
        let (mut manager, _cache, order, mut report, _instrument) = cached_commission_fixtures();
        report.order_status = status;

        let explicit_fill = FillReport::new(
            report.account_id,
            report.instrument_id,
            report.venue_order_id,
            TradeId::from("T-MISSING-INSTRUMENT"),
            OrderSide::Buy,
            Quantity::from("4.0"),
            Price::from("100.0"),
            Money::new(0.25, Currency::USDT()),
            LiquiditySide::Taker,
            report.client_order_id,
            None,
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );

        let mut fill_queue = ReconciliationFillQueue::default();

        let fills = if has_fills {
            vec![&explicit_fill]
        } else {
            Vec::new()
        };

        let events = manager.reconcile_order_with_fills(
            true,
            &order,
            &report,
            &fills,
            None,
            &mut fill_queue,
            None,
        );

        assert!(events.is_empty());
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.filled_qty(), Quantity::from("0.0"));
        assert!(fill_queue.pending_fill_keys.is_empty());
    }

    #[rstest]
    #[case::stale_authoritative(1, true, false)]
    #[case::newer_authoritative(3, true, true)]
    #[case::stale_other_client(1, false, true)]
    fn test_reconcile_order_report_scopes_amendment_freshness(
        #[values(false, true)] bundled: bool,
        #[case] report_ts: u64,
        #[case] requires_authoritative_fills: bool,
        #[case] expected_update: bool,
    ) {
        let (mut manager, _cache, mut order, mut report, instrument) = cached_commission_fixtures();
        let amended_price = Price::from("101.0");
        let updated = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .quantity(order.quantity())
            .price(amended_price)
            .ts_event(UnixNanos::from(2))
            .ts_init(UnixNanos::from(2))
            .build();
        order.apply(OrderEventAny::Updated(updated)).unwrap();
        report.order_status = OrderStatus::Accepted;
        report.filled_qty = Quantity::from("0.0");
        report.price = Some(Price::from("102.0"));
        report.ts_last = UnixNanos::from(report_ts);
        let mut client = CommissionStubClient::new(CommissionOutcome::Failure);
        client.requires_authoritative_fills = requires_authoritative_fills;

        let events = if bundled {
            let fill = FillReport::new(
                report.account_id,
                report.instrument_id,
                report.venue_order_id,
                TradeId::from("T-AMENDMENT"),
                OrderSide::Buy,
                Quantity::from("4.0"),
                Price::from("100.0"),
                Money::from("0.25 USDT"),
                LiquiditySide::Taker,
                report.client_order_id,
                None,
                UnixNanos::from(1),
                UnixNanos::from(1),
                None,
            );

            let mut queue = ReconciliationFillQueue::default();
            manager.reconcile_order_with_fills(
                false,
                &order,
                &report,
                &[&fill],
                Some(&instrument),
                &mut queue,
                Some(&client),
            )
        } else {
            manager
                .reconcile_order_report(&order, &report, Some(&instrument), Some(&client))
                .unwrap()
        };

        assert_eq!(
            events.len(),
            usize::from(expected_update) + usize::from(bundled),
        );

        if expected_update {
            assert!(matches!(events[0], OrderEventAny::Updated(_)));
        }

        for event in &events {
            order.apply(event.clone()).unwrap();
        }

        let expected_price = if expected_update {
            Price::from("102.0")
        } else {
            amended_price
        };

        assert_eq!(order.price(), Some(expected_price));

        let expected_filled_qty = if bundled {
            Quantity::from(4)
        } else {
            Quantity::from(0)
        };

        assert_eq!(order.filled_qty(), expected_filled_qty);
    }

    #[rstest]
    #[case::canceled(OrderStatus::Canceled)]
    #[case::expired(OrderStatus::Expired)]
    fn test_terminal_order_report_does_not_void_cached_fills(#[case] status: OrderStatus) {
        let (manager, _cache, mut order, mut report, instrument) = cached_commission_fixtures();
        let fill = create_inferred_fill_for_qty(
            &order,
            &report,
            &report.account_id,
            &instrument,
            Quantity::from("4.0"),
            UnixNanos::from(1),
            None,
        )
        .unwrap();
        order.apply(fill).unwrap();
        report.order_status = status;
        report.filled_qty = Quantity::from("2.0");
        let client = CommissionStubClient::new(CommissionOutcome::Failure);

        let events = manager
            .reconcile_order_report(&order, &report, Some(&instrument), Some(&client))
            .unwrap();

        for event in &events {
            order.apply(event.clone()).unwrap();
        }

        assert_eq!(events.len(), 1);
        assert_eq!(order.status(), status);
        assert_eq!(order.filled_qty(), Quantity::from("4.0"));
        assert_eq!(client.seen(), None);
    }

    #[rstest]
    fn test_filled_order_ignores_superseded_cancel_report() {
        let (manager, cache, order, mut report, instrument) = cached_commission_fixtures();
        let venue_order_id = VenueOrderId::from("V-REPLACEMENT");
        let updated = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .account_id(report.account_id)
            .venue_order_id(venue_order_id)
            .quantity(order.quantity())
            .build();
        let order = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Updated(updated))
            .unwrap();
        let mut fill_report = report.clone();
        fill_report.venue_order_id = venue_order_id;
        let commission = Money::from("1.25 USDT");
        let fill = create_inferred_fill_for_qty(
            &order,
            &fill_report,
            &report.account_id,
            &instrument,
            Quantity::from("10.0"),
            UnixNanos::from(2),
            Some(commission),
        )
        .unwrap();
        let order = cache.borrow_mut().update_order(&fill).unwrap();
        report.order_status = OrderStatus::Canceled;
        report.filled_qty = Quantity::from("0.0");
        report.avg_px = None;
        let client = CommissionStubClient::new(CommissionOutcome::Failure);

        let events = manager
            .reconcile_order_report(&order, &report, Some(&instrument), Some(&client))
            .unwrap();

        assert!(events.is_empty());
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.venue_order_id(), Some(venue_order_id));
        assert_eq!(order.filled_qty(), Quantity::from("10.0"));
        assert_eq!(order.avg_px(), Some(dec!(100.0)));
        assert_eq!(
            order.commissions().get(&Currency::USDT()),
            Some(&commission)
        );
        assert_eq!(client.seen(), None);
    }

    #[rstest]
    fn test_continuous_reconciliation_uses_source_client_and_retries_commission() {
        let (mut manager, _cache, order, report, _instrument) = cached_commission_fixtures();
        let client_id = ClientId::from("STUB");

        let check = OpenOrderReportCheck {
            command: GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::from(1),
                true,
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            filtered_orders: vec![order],
            client_coverage: IndexMap::from([(
                report.client_order_id.unwrap(),
                ReportClientCoverage::Resolved(IndexSet::from([client_id])),
            )]),
        };

        let queried_clients = IndexSet::from([client_id]);
        let failed_clients = IndexSet::new();
        let failing_client = CommissionStubClient::new(CommissionOutcome::Failure);

        let failed = manager.reconcile_open_order_reports(
            &check,
            vec![SourcedOrderStatusReport {
                client_id,
                report: report.clone(),
            }],
            &queried_clients,
            &failed_clients,
            &[&failing_client],
        );

        assert!(failed.events.is_empty());

        let expected = Money::new(1.5, Currency::USDT());
        let retry_client = CommissionStubClient::new(CommissionOutcome::Value(expected));
        let retry = manager.reconcile_open_order_reports(
            &check,
            vec![SourcedOrderStatusReport { client_id, report }],
            &queried_clients,
            &failed_clients,
            &[&PositionCoverageStubClient, &retry_client],
        );

        assert_eq!(retry.events.len(), 1);

        let OrderEventAny::Filled(fill) = &retry.events[0] else {
            panic!("expected inferred fill on valid retry");
        };

        assert_eq!(fill.last_qty, Quantity::from("10.0"));
        assert_eq!(fill.commission, Some(expected));
    }

    #[rstest]
    fn test_open_check_lookback_exclusion_warns_once_without_reconciliation_actions() {
        let client_order_id = ClientOrderId::from("O-LOOKBACK-OLD");
        let venue_order_id = VenueOrderId::from("V-LOOKBACK-OLD");
        let client_id = ClientId::from("BINANCE");
        let instrument_id = crypto_perpetual_ethusdt().id();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            venue_order_id,
            instrument_id,
            client_id,
        );
        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let cutoff = order.ts_last().saturating_add(DurationNanos::new(1));

        let check = OpenOrderReportCheck {
            command: GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::from(1),
                false,
                None,
                Some(cutoff),
                None,
                None,
                None,
                None,
            ),
            filtered_orders: vec![order],
            client_coverage: IndexMap::from([(
                client_order_id,
                ReportClientCoverage::Resolved(IndexSet::from([client_id])),
            )]),
        };

        let queried_clients = IndexSet::from([client_id]);

        let mut manager = ExecutionManager::new(
            clock,
            cache.clone(),
            ExecutionManagerConfig {
                open_check_open_only: false,
                ..Default::default()
            },
        )
        .expect("valid config");

        for _ in 0..2 {
            let result = manager.reconcile_open_order_reports(
                &check,
                Vec::new(),
                &queried_clients,
                &IndexSet::new(),
                &[],
            );

            assert!(result.events.is_empty());
            assert!(result.targeted_queries.is_empty());
            assert_eq!(
                cache.borrow().order(&client_order_id).unwrap().status(),
                OrderStatus::Accepted
            );
            assert!(!manager.order_recon_retries.contains_key(&client_order_id));
            assert!(!manager.order_query_recency.contains_key(&client_order_id));
            assert!(!manager.order_query_pending.contains(&client_order_id));
            assert_eq!(
                manager.order_lookback_warnings,
                IndexSet::from([client_order_id])
            );
            assert_eq!(manager.order_lookback_warnings.len(), 1);
        }
    }

    #[rstest]
    fn test_open_check_lookback_warning_clears_at_boundary_and_rearms() {
        let client_order_id = ClientOrderId::from("O-LOOKBACK-REARM");
        let client_id = ClientId::from("BINANCE");
        let cache = Rc::new(RefCell::new(Cache::default()));
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            VenueOrderId::from("V-LOOKBACK-REARM"),
            crypto_perpetual_ethusdt().id(),
            client_id,
        );
        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let old_cutoff = order.ts_last().saturating_add(DurationNanos::new(1));

        let make_check = |start| OpenOrderReportCheck {
            command: GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::from(1),
                false,
                None,
                Some(start),
                None,
                None,
                None,
                None,
            ),
            filtered_orders: vec![order.clone()],
            client_coverage: IndexMap::from([(
                client_order_id,
                ReportClientCoverage::Resolved(IndexSet::from([client_id])),
            )]),
        };

        let queried_clients = IndexSet::new();

        let mut manager = ExecutionManager::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache,
            ExecutionManagerConfig {
                open_check_open_only: false,
                ..Default::default()
            },
        )
        .expect("valid config");

        manager.reconcile_open_order_reports(
            &make_check(old_cutoff),
            Vec::new(),
            &queried_clients,
            &IndexSet::new(),
            &[],
        );
        assert!(manager.order_lookback_warnings.contains(&client_order_id));

        let boundary = order.ts_last();
        let boundary_result = manager.reconcile_open_order_reports(
            &make_check(boundary),
            Vec::new(),
            &queried_clients,
            &IndexSet::new(),
            &[],
        );
        assert!(boundary_result.targeted_queries.is_empty());
        assert!(!manager.order_lookback_warnings.contains(&client_order_id));
        assert!(manager.order_coverage_warnings.contains(&client_order_id));

        manager.reconcile_open_order_reports(
            &make_check(old_cutoff),
            Vec::new(),
            &queried_clients,
            &IndexSet::new(),
            &[],
        );
        assert_eq!(
            manager.order_lookback_warnings,
            IndexSet::from([client_order_id])
        );
    }

    #[rstest]
    fn test_venue_order_id_mapped_report_clears_old_order_lookback_warning() {
        let client_order_id = ClientOrderId::from("O-LOOKBACK-MAPPED");
        let venue_order_id = VenueOrderId::from("V-LOOKBACK-MAPPED");
        let client_id = ClientId::from("BINANCE");
        let instrument_id = crypto_perpetual_ethusdt().id();
        let cache = Rc::new(RefCell::new(Cache::default()));
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            venue_order_id,
            instrument_id,
            client_id,
        );
        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let cutoff = order.ts_last().saturating_add(DurationNanos::new(1));

        let check = OpenOrderReportCheck {
            command: GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::from(1),
                false,
                None,
                Some(cutoff),
                None,
                None,
                None,
                None,
            ),
            filtered_orders: vec![order],
            client_coverage: IndexMap::from([(
                client_order_id,
                ReportClientCoverage::Resolved(IndexSet::from([client_id])),
            )]),
        };

        let mut manager = ExecutionManager::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache,
            ExecutionManagerConfig {
                open_check_open_only: false,
                ..Default::default()
            },
        )
        .expect("valid config");

        manager.order_lookback_warnings.insert(client_order_id);

        // The report carries NO client_order_id, so it resolves through the
        // cache's venue_order_id mapping.
        let report = OrderStatusReport::new(
            AccountId::from("TEST-001"),
            instrument_id,
            None,
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("10.0"),
            Quantity::from("0.0"),
            UnixNanos::from(0),
            UnixNanos::from(0),
            UnixNanos::from(0),
            None,
        );

        let result = manager.reconcile_open_order_reports(
            &check,
            vec![SourcedOrderStatusReport { client_id, report }],
            &IndexSet::from([client_id]),
            &IndexSet::new(),
            &[],
        );

        assert!(result.targeted_queries.is_empty());
        assert!(!manager.order_lookback_warnings.contains(&client_order_id));
    }

    #[rstest]
    fn test_positive_report_clears_old_order_lookback_warning_without_reinserting_it() {
        let client_order_id = ClientOrderId::from("O-LOOKBACK-REPORTED");
        let venue_order_id = VenueOrderId::from("V-LOOKBACK-REPORTED");
        let client_id = ClientId::from("BINANCE");
        let instrument_id = crypto_perpetual_ethusdt().id();
        let cache = Rc::new(RefCell::new(Cache::default()));
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            venue_order_id,
            instrument_id,
            client_id,
        );
        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let cutoff = order.ts_last().saturating_add(DurationNanos::new(1));

        let check = OpenOrderReportCheck {
            command: GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::from(1),
                false,
                None,
                Some(cutoff),
                None,
                None,
                None,
                None,
            ),
            filtered_orders: vec![order],
            client_coverage: IndexMap::from([(
                client_order_id,
                ReportClientCoverage::Resolved(IndexSet::from([client_id])),
            )]),
        };

        let mut manager = ExecutionManager::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache,
            ExecutionManagerConfig {
                open_check_open_only: false,
                ..Default::default()
            },
        )
        .expect("valid config");

        manager.order_lookback_warnings.insert(client_order_id);

        let report = OrderStatusReport::new(
            AccountId::from("TEST-001"),
            instrument_id,
            Some(client_order_id),
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("10.0"),
            Quantity::from("0.0"),
            UnixNanos::from(0),
            UnixNanos::from(0),
            UnixNanos::from(0),
            None,
        );

        let result = manager.reconcile_open_order_reports(
            &check,
            vec![SourcedOrderStatusReport { client_id, report }],
            &IndexSet::from([client_id]),
            &IndexSet::new(),
            &[],
        );

        assert!(result.targeted_queries.is_empty());
        assert!(!manager.order_lookback_warnings.contains(&client_order_id));
    }

    #[rstest]
    fn test_targeted_reconciliation_orders_interleaved_fills(
        #[values(false, true)] requires_authoritative_fills: bool,
    ) {
        let (mut manager, cache, opening, mut opening_report, instrument) =
            cached_commission_fixtures();
        let account_id = opening_report.account_id;
        let client_id = ClientId::from("STUB");
        let closing_id = ClientOrderId::from("O-CLOSING");
        let closing_venue_id = VenueOrderId::from("V-CLOSING");
        let closing = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(closing_id)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("101.0"))
            .reduce_only(true)
            .build();
        let submitted = TestOrderEventStubs::submitted(&closing, account_id);
        cache
            .borrow_mut()
            .add_order(closing, None, Some(client_id), false)
            .unwrap();
        let closing = cache.borrow_mut().update_order(&submitted).unwrap();
        let accepted = TestOrderEventStubs::accepted(&closing, account_id, closing_venue_id);
        cache.borrow_mut().update_order(&accepted).unwrap();
        opening_report.avg_px = Some(dec!(99));
        opening_report.ts_last = UnixNanos::from(300);
        let mut closing_report = opening_report.clone();
        closing_report.client_order_id = Some(closing_id);
        closing_report.venue_order_id = closing_venue_id;
        closing_report.order_side = Some(OrderSide::Sell);
        closing_report.avg_px = Some(dec!(102));
        closing_report.ts_last = UnixNanos::from(400);
        let opening_id = opening.client_order_id();

        let results = [
            (
                closing_report,
                [
                    ("T-CLOSE-2", "103.0", "0.04 USDT", 400),
                    ("T-CLOSE-1", "101.0", "0.02 USDT", 200),
                ],
            ),
            (
                opening_report,
                [
                    ("T-OPEN-2", "100.0", "0.03 USDT", 300),
                    ("T-OPEN-1", "98.0", "0.01 USDT", 100),
                ],
            ),
        ]
        .into_iter()
        .map(|(report, fills)| TargetedOrderReportResult {
            client_order_id: report.client_order_id.unwrap(),
            fills: fills
                .into_iter()
                .map(|(trade_id, price, commission, timestamp)| {
                    FillReport::new(
                        account_id,
                        instrument.id(),
                        report.venue_order_id,
                        TradeId::from(trade_id),
                        report.order_side.unwrap(),
                        Quantity::from("5.0"),
                        Price::from(price),
                        Money::from(commission),
                        LiquiditySide::Taker,
                        report.client_order_id,
                        None,
                        UnixNanos::from(timestamp),
                        UnixNanos::from(timestamp + 1),
                        None,
                    )
                })
                .collect(),
            report: Some(SourcedOrderStatusReport { client_id, report }),
            coverage_complete: true,
        })
        .collect();

        let mut client = CommissionStubClient::new(CommissionOutcome::Failure);
        client.requires_authoritative_fills = requires_authoritative_fills;
        let events = manager.reconcile_targeted_order_reports(results, &[&client]);

        let fills = events
            .iter()
            .map(|event| {
                let OrderEventAny::Filled(fill) = event else {
                    panic!("expected only authoritative fills");
                };

                assert_eq!(fill.account_id, account_id);
                assert_eq!(fill.instrument_id, instrument.id());
                assert_eq!(fill.last_qty, Quantity::from("5.0"));
                assert_eq!(fill.liquidity_side, LiquiditySide::Taker);

                (
                    fill.trade_id,
                    fill.client_order_id,
                    fill.order_side,
                    fill.last_px,
                    fill.commission,
                    fill.ts_event,
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(client.seen(), None);
        assert_eq!(
            fills,
            vec![
                (
                    TradeId::from("T-OPEN-1"),
                    opening_id,
                    OrderSide::Buy,
                    Price::from("98.0"),
                    Some(Money::from("0.01 USDT")),
                    UnixNanos::from(100)
                ),
                (
                    TradeId::from("T-CLOSE-1"),
                    closing_id,
                    OrderSide::Sell,
                    Price::from("101.0"),
                    Some(Money::from("0.02 USDT")),
                    UnixNanos::from(200)
                ),
                (
                    TradeId::from("T-OPEN-2"),
                    opening_id,
                    OrderSide::Buy,
                    Price::from("100.0"),
                    Some(Money::from("0.03 USDT")),
                    UnixNanos::from(300)
                ),
                (
                    TradeId::from("T-CLOSE-2"),
                    closing_id,
                    OrderSide::Sell,
                    Price::from("103.0"),
                    Some(Money::from("0.04 USDT")),
                    UnixNanos::from(400)
                ),
            ],
        );
    }

    #[rstest]
    fn test_targeted_reconciliation_uses_source_client_and_retries_commission() {
        let (mut manager, _cache, _order, report, _instrument) = cached_commission_fixtures();
        let client_order_id = report.client_order_id.unwrap();
        let client_id = ClientId::from("STUB");
        let failing_client = CommissionStubClient::new(CommissionOutcome::Failure);

        let failed = manager.reconcile_targeted_order_reports(
            vec![TargetedOrderReportResult {
                client_order_id,
                report: Some(SourcedOrderStatusReport {
                    client_id,
                    report: report.clone(),
                }),
                fills: Vec::new(),
                coverage_complete: true,
            }],
            &[&failing_client],
        );

        assert!(failed.is_empty());

        let expected = Money::new(1.5, Currency::USDT());
        let retry_client = CommissionStubClient::new(CommissionOutcome::Value(expected));
        let retry = manager.reconcile_targeted_order_reports(
            vec![TargetedOrderReportResult {
                client_order_id,
                report: Some(SourcedOrderStatusReport { client_id, report }),
                fills: Vec::new(),
                coverage_complete: true,
            }],
            &[&PositionCoverageStubClient, &retry_client],
        );

        assert_eq!(retry.len(), 1);

        let OrderEventAny::Filled(fill) = &retry[0] else {
            panic!("expected inferred fill on valid targeted retry");
        };

        assert_eq!(fill.last_qty, Quantity::from("10.0"));
        assert_eq!(fill.commission, Some(expected));
    }

    #[rstest]
    fn test_clear_recon_tracking_removes_targeted_query() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager = ExecutionManager::new(clock, cache, ExecutionManagerConfig::default())
            .expect("valid config");
        let client_order_id = ClientOrderId::from("O-TARGETED-CLEAR");
        manager.order_query_pending.insert(client_order_id);
        manager.order_lookback_warnings.insert(client_order_id);

        manager.clear_recon_tracking(&client_order_id, true);

        assert!(manager.order_query_pending.is_empty());
        assert!(manager.order_lookback_warnings.is_empty());
    }

    #[rstest]
    fn test_submission_confirmation_skips_untracked_order_cache(
        #[values(false, true)] previously_registered: bool,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock,
            cache.clone(),
            ExecutionManagerConfig {
                submission_recovery_policy: SubmissionRecoveryPolicy::RetainUnresolved,
                ..Default::default()
            },
        )
        .expect("valid config");

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("ETHUSDT.BYBIT"))
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.0"))
            .build();
        let client_order_id = order.client_order_id();
        let account_id = AccountId::from("TEST-001");
        let submitted = TestOrderEventStubs::submitted(&order, account_id);

        if previously_registered {
            manager.register_submission(order.init_event(), None);
        }

        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        let order = cache.borrow_mut().update_order(&submitted).unwrap();
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-UNTRACKED"));
        cache.borrow_mut().update_order(&accepted).unwrap();

        if previously_registered {
            manager.confirm_submission_outcome(&client_order_id);
        }

        assert!(!manager.submissions.contains_key(&client_order_id));
        assert!(!manager.order_inflight_checks.contains_key(&client_order_id));

        // Any cache access would fail while the mutable borrow is held
        let cached = cache.borrow_mut();
        manager.confirm_submission_outcome(&client_order_id);

        assert_eq!(
            cached.order(&client_order_id).unwrap().status(),
            OrderStatus::Accepted,
        );
    }

    #[rstest]
    #[case::denied(false)]
    #[case::rejected(true)]
    fn test_emitted_command_failure_resolves_only_matching_inflight_commands(
        #[case] rejected: bool,
        #[values(false, true)] reverse: bool,
        #[values(false, true)] cancel_first: bool,
    ) {
        let client_order_id = ClientOrderId::from("O-DENIAL-TRACKING");
        let strategy_id = StrategyId::from("STRATEGY-001");
        let instrument_id = crypto_perpetual_ethusdt().id();
        let ts_event = UnixNanos::from(42);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager =
            ExecutionManager::new(clock, cache, ExecutionManagerConfig::default()).unwrap();

        let mut emitter = ExecutionEventEmitter::new(
            get_atomic_clock_static(),
            TraderId::default(),
            AccountId::from("TEST-001"),
            AccountType::Margin,
            None,
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(tx);
        let first = UUID4::new();
        let second = UUID4::new();
        manager.register_inflight(client_order_id, first);
        manager.register_inflight(client_order_id, second);

        let (resolved, remaining) = if reverse {
            (second, first)
        } else {
            (first, second)
        };

        let emit_modify = if rejected {
            ExecutionEventEmitter::emit_order_modify_rejected_event
        } else {
            ExecutionEventEmitter::emit_order_modify_denied_event
        };

        let emit_cancel = if rejected {
            ExecutionEventEmitter::emit_order_cancel_rejected_event
        } else {
            ExecutionEventEmitter::emit_order_cancel_denied_event
        };

        let (modify_type, cancel_type) = if rejected {
            (
                OrderEventType::ModifyRejected,
                OrderEventType::CancelRejected,
            )
        } else {
            (OrderEventType::ModifyDenied, OrderEventType::CancelDenied)
        };

        let (emit_first, first_type, emit_last, last_type) = if cancel_first {
            (emit_cancel, cancel_type, emit_modify, modify_type)
        } else {
            (emit_modify, modify_type, emit_cancel, cancel_type)
        };

        let both = [first, second];
        let one = [remaining];

        let steps = [
            (emit_first, &first_type, None, Some(both.as_slice())),
            (
                emit_first,
                &first_type,
                Some(UUID4::new()),
                Some(both.as_slice()),
            ),
            (
                emit_first,
                &first_type,
                Some(resolved),
                Some(one.as_slice()),
            ),
            (
                emit_first,
                &first_type,
                Some(resolved),
                Some(one.as_slice()),
            ),
            (emit_last, &last_type, Some(remaining), None),
        ];

        // A rejection without a command ID clears order-wide tracking
        for &(emit, event_type, cause, expected) in &steps[usize::from(rejected)..] {
            emit(
                &emitter,
                strategy_id,
                instrument_id,
                client_order_id,
                None,
                "command failed",
                ts_event,
                cause,
            );

            let ExecutionEvent::Order(event) = rx.try_recv().unwrap() else {
                panic!("expected an order event");
            };

            let emitted_cause = match &event {
                OrderEventAny::ModifyDenied(event) => event.causation_id,
                OrderEventAny::ModifyRejected(event) => event.causation_id,
                OrderEventAny::CancelDenied(event) => event.causation_id,
                OrderEventAny::CancelRejected(event) => event.causation_id,
                _ => panic!("unexpected command failure event {event:?}"),
            };

            assert_eq!(&event.event_type(), event_type);
            assert_eq!(emitted_cause, cause);
            manager.observe_order_event(&event);
            assert_eq!(
                manager
                    .order_inflight_checks
                    .get(&client_order_id)
                    .map(|check| check.command_ids.as_slice()),
                expected,
            );
        }
    }

    #[rstest]
    fn test_register_inflight_skips_filtered_order() {
        let client_order_id = ClientOrderId::from("O-FILTERED-REGISTER");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock,
            cache,
            ExecutionManagerConfig {
                filtered_client_order_ids: IndexSet::from([client_order_id]),
                ..Default::default()
            },
        )
        .expect("valid config");

        manager.register_inflight(client_order_id, UUID4::new());

        assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
        assert!(!manager.order_recon_retries.contains_key(&client_order_id));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_inflight_check_retires_order_filtered_after_registration() {
        let client_order_id = ClientOrderId::from("O-FILTERED-LATE");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock,
            cache,
            ExecutionManagerConfig {
                inflight_threshold_ms: 100,
                ..Default::default()
            },
        )
        .expect("valid config");

        manager.register_inflight(client_order_id, UUID4::new());
        manager
            .config
            .filtered_client_order_ids
            .insert(client_order_id);
        dst::time::sleep(Duration::from_millis(101)).await;

        let first = manager.check_inflight_orders();

        assert!(first.events.is_empty());
        assert!(first.queries.is_empty());
        assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
        assert!(!manager.order_recon_retries.contains_key(&client_order_id));

        dst::time::sleep(Duration::from_millis(101)).await;
        let second = manager.check_inflight_orders();
        assert!(second.events.is_empty());
        assert!(second.queries.is_empty());
        assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
    }

    #[rstest]
    #[case(false, OrderStatus::PendingUpdate, true, true, true)]
    #[case(false, OrderStatus::Accepted, false, true, true)]
    #[case(false, OrderStatus::Canceled, false, true, false)]
    #[case(true, OrderStatus::PendingCancel, true, true, true)]
    #[case(true, OrderStatus::Accepted, false, true, true)]
    #[case(true, OrderStatus::Filled, false, true, false)]
    fn test_observe_order_status_report_tracking_matrix(
        #[case] with_fills: bool,
        #[case] status: OrderStatus,
        #[case] expect_inflight: bool,
        #[case] expect_activity: bool,
        #[case] expect_last_query: bool,
    ) {
        let client_order_id = ClientOrderId::from("O-STATUS-MATRIX");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager = ExecutionManager::new(clock, cache, ExecutionManagerConfig::default())
            .expect("valid config");
        manager.register_inflight(client_order_id, UUID4::new());
        manager.order_query_recency.mark(client_order_id);
        manager.order_coverage_warnings.insert(client_order_id);
        manager.order_coverage_unresolved.insert(client_order_id);
        manager.order_query_pending.insert(client_order_id);

        let order_report = OrderStatusReport::new(
            AccountId::from("TEST-001"),
            crypto_perpetual_ethusdt().id(),
            Some(client_order_id),
            VenueOrderId::from("V-STATUS-MATRIX"),
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            status,
            Quantity::from("10.0"),
            Quantity::from("0.0"),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            None,
        );

        let report = if with_fills {
            ExecutionReport::OrderWithFills(Box::new(order_report), Vec::new())
        } else {
            ExecutionReport::Order(Box::new(order_report))
        };

        manager.observe_execution_report(&report);

        assert_eq!(
            manager.order_inflight_checks.contains_key(&client_order_id),
            expect_inflight,
        );
        assert_eq!(
            manager.order_recon_retries.contains_key(&client_order_id),
            expect_inflight,
        );
        assert_eq!(
            manager.order_activity.contains_key(&client_order_id),
            expect_activity,
        );
        assert_eq!(
            manager.order_query_recency.contains_key(&client_order_id),
            expect_last_query,
        );
        assert_eq!(
            manager.order_coverage_warnings.contains(&client_order_id),
            expect_inflight,
        );
        assert_eq!(
            manager.order_coverage_unresolved.contains(&client_order_id),
            expect_inflight,
        );
        assert_eq!(
            manager.order_query_pending.contains(&client_order_id),
            expect_inflight,
        );
    }

    #[rstest]
    #[case(OrderStatus::PendingUpdate)]
    #[case(OrderStatus::PendingCancel)]
    fn test_accepted_report_during_pending_command_preserves_inflight_tracking(
        #[case] pending_status: OrderStatus,
    ) {
        let client_order_id = ClientOrderId::from("O-PENDING-COMMAND");
        let venue_order_id = VenueOrderId::from("V-PENDING-COMMAND");
        let account_id = AccountId::from("TEST-001");
        let client_id = ClientId::from("TEST");
        let instrument_id = crypto_perpetual_ethusdt().id();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            venue_order_id,
            instrument_id,
            client_id,
        );

        let order = cache.borrow().order_owned(&client_order_id).unwrap();

        let event = match pending_status {
            OrderStatus::PendingUpdate => OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(instrument_id)
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .build(),
            ),
            OrderStatus::PendingCancel => OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(instrument_id)
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .build(),
            ),
            _ => unreachable!(),
        };

        cache.borrow_mut().update_order(&event).unwrap();

        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                .expect("valid config");
        manager.register_inflight(client_order_id, UUID4::new());
        manager.order_query_recency.mark(client_order_id);
        manager.order_coverage_warnings.insert(client_order_id);
        manager.order_coverage_unresolved.insert(client_order_id);
        manager.order_query_pending.insert(client_order_id);
        let report = OrderStatusReport::new(
            account_id,
            instrument_id,
            Some(client_order_id),
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("10.0"),
            Quantity::from("0.0"),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            None,
        )
        .with_price(Price::from("100.0"));

        manager.observe_execution_report(&ExecutionReport::Order(Box::new(report.clone())));
        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let events =
            generate_reconciliation_order_events(&order, &report, None, UnixNanos::from(1_000));

        assert!(events.is_empty());
        assert_eq!(order.status(), pending_status);
        assert!(manager.order_inflight_checks.contains_key(&client_order_id));
        assert!(manager.order_recon_retries.contains_key(&client_order_id));
        assert!(manager.order_query_recency.contains_key(&client_order_id));
        assert!(manager.order_activity.contains_key(&client_order_id));
        assert!(manager.order_coverage_warnings.contains(&client_order_id));
        assert!(manager.order_coverage_unresolved.contains(&client_order_id));
        assert!(manager.order_query_pending.contains(&client_order_id));
    }

    #[rstest]
    fn test_superseded_cancel_report_preserves_missing_order_grace() {
        let client_order_id = ClientOrderId::from("O-CANCEL-REPLACE");
        let old_venue_order_id = VenueOrderId::from("V-CANCEL-REPLACE-OLD");
        let new_venue_order_id = VenueOrderId::from("V-CANCEL-REPLACE-NEW");
        let account_id = AccountId::from("TEST-001");
        let client_id = ClientId::from("TEST");
        let instrument_id = crypto_perpetual_ethusdt().id();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            old_venue_order_id,
            instrument_id,
            client_id,
        );

        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let pending_update = OrderPendingUpdateSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .account_id(account_id)
            .venue_order_id(old_venue_order_id)
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingUpdate(pending_update))
            .unwrap();
        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let updated = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .quantity(order.quantity())
            .venue_order_id(new_venue_order_id)
            .account_id(account_id)
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Updated(updated))
            .unwrap();

        let mut manager = ExecutionManager::new(
            clock,
            cache.clone(),
            ExecutionManagerConfig {
                open_check_missing_retries: 1,
                ..Default::default()
            },
        )
        .expect("valid config");

        manager.record_local_activity(client_order_id);
        assert!(
            manager
                .prepare_missing_order_query(client_order_id)
                .is_none()
        );

        let report = OrderStatusReport::new(
            account_id,
            instrument_id,
            Some(client_order_id),
            old_venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Canceled,
            Quantity::from("10.0"),
            Quantity::from("0.0"),
            UnixNanos::from(1_000),
            UnixNanos::from(2_000),
            UnixNanos::from(3_000),
            None,
        );

        manager.observe_execution_report(&ExecutionReport::Order(Box::new(report.clone())));
        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let events =
            generate_reconciliation_order_events(&order, &report, None, UnixNanos::from(1_000));

        assert!(events.is_empty());
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.venue_order_id(), Some(new_venue_order_id));
        assert!(manager.order_activity.contains_key(&client_order_id));
        assert!(
            manager
                .prepare_missing_order_query(client_order_id)
                .is_none()
        );
        assert_eq!(manager.recon_check_retry_count(&client_order_id), 0);
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_prune_order_local_activity_uses_open_check_threshold() {
        let old_id = ClientOrderId::from("O-ACTIVITY-OLD");
        let fresh_id = ClientOrderId::from("O-ACTIVITY-FRESH");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock,
            cache,
            ExecutionManagerConfig {
                open_check_threshold_ns: DurationNanos::from_millis(100),
                ..Default::default()
            },
        )
        .expect("valid config");

        manager.record_local_activity(old_id);
        dst::time::sleep(Duration::from_millis(101)).await;
        manager.record_local_activity(fresh_id);

        manager.prune_order_local_activity();

        assert!(!manager.order_activity.contains_key(&old_id));
        assert!(manager.order_activity.contains_key(&fresh_id));
    }

    #[rstest]
    #[case::ordinary(false, true)]
    #[case::settlement(true, false)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_unapplied_fill_report_expires_after_position_check_threshold(
        #[case] is_settlement: bool,
        #[case] expires: bool,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock,
            cache,
            ExecutionManagerConfig {
                position_check_threshold_ns: DurationNanos::from_millis(100),
                ..Default::default()
            },
        )
        .expect("valid config");

        let mut report = unapplied_fill_report("T-UNAPPLIED");
        report.is_settlement = is_settlement;
        let mut expired = vec![manager.is_unapplied_fill_report_expired(&report)];

        manager.record_unapplied_fill_report(&report);
        dst::time::sleep(Duration::from_millis(60)).await;
        manager.record_unapplied_fill_report(&report);
        expired.push(manager.is_unapplied_fill_report_expired(&report));
        dst::time::sleep(Duration::from_millis(40)).await;
        expired.push(manager.is_unapplied_fill_report_expired(&report));

        assert_eq!(expired, vec![false, false, expires]);
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_record_unapplied_fill_report_prunes_outside_position_check_lookback() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock,
            cache,
            ExecutionManagerConfig {
                position_check_lookback_mins: 1,
                position_check_threshold_ns: DurationNanos::from_secs(5),
                ..Default::default()
            },
        )
        .expect("valid config");

        let old_report = unapplied_fill_report("T-UNAPPLIED-OLD");
        let recent_report = unapplied_fill_report("T-UNAPPLIED-RECENT");
        let fresh_report = unapplied_fill_report("T-UNAPPLIED-FRESH");

        manager.record_unapplied_fill_report(&old_report);
        dst::time::sleep(Duration::from_secs(30)).await;
        manager.record_unapplied_fill_report(&recent_report);
        dst::time::sleep(Duration::from_secs(31)).await;
        manager.record_unapplied_fill_report(&fresh_report);

        assert!(!manager.fills_unapplied.contains_key(&(
            old_report.account_id,
            old_report.instrument_id,
            old_report.trade_id,
        )));
        assert!(manager.fills_unapplied.contains_key(&(
            recent_report.account_id,
            recent_report.instrument_id,
            recent_report.trade_id,
        )));
        assert!(manager.fills_unapplied.contains_key(&(
            fresh_report.account_id,
            fresh_report.instrument_id,
            fresh_report.trade_id,
        )));
    }

    fn unapplied_fill_report(trade_id: &str) -> FillReport {
        FillReport::new(
            AccountId::from("SIM-001"),
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            VenueOrderId::from("V-UNAPPLIED"),
            TradeId::from(trade_id),
            OrderSide::Buy,
            Quantity::from("1.0"),
            Price::from("100.0"),
            Money::from("0.10 USDT"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        )
    }

    #[rstest]
    #[case::matching_account("TEST-001", false, true)]
    #[case::other_account("TEST-002", false, false)]
    #[case::excluded_order("TEST-001", true, false)]
    fn test_open_order_report_uses_account_for_restored_venue_alias(
        #[case] report_account: &str,
        #[case] exclude: bool,
        #[case] expect_update: bool,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let client_order_id = ClientOrderId::from("O-RESTORED-ALIAS");
        let filtered_client_order_ids = if exclude {
            IndexSet::from([client_order_id])
        } else {
            IndexSet::new()
        };

        let mut manager = ExecutionManager::new(
            clock,
            cache.clone(),
            ExecutionManagerConfig {
                open_check_open_only: false,
                filtered_client_order_ids,
                ..Default::default()
            },
        )
        .unwrap();

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let client_id = ClientId::from("TEST");
        let venue_order_id = VenueOrderId::from("V-RESTORED-ALIAS");
        let order_account_id = AccountId::from("TEST-001");
        cache.borrow_mut().add_instrument(instrument).unwrap();
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            venue_order_id,
            instrument_id,
            client_id,
        );

        {
            let mut cache = cache.borrow_mut();
            let order = cache.order_owned(&client_order_id).unwrap();
            let cancel =
                TestOrderEventStubs::canceled(&order, order_account_id, Some(venue_order_id));
            cache.update_order(&cancel).unwrap();
            cache.purge_order(client_order_id, false).unwrap();
            cache
                .order_for_runtime_report(None, venue_order_id, order_account_id, instrument_id)
                .unwrap()
                .unwrap();
        }

        let check = manager.prepare_open_order_report_check(UUID4::new(), &[]);
        let qty = Quantity::from("20.0");
        let report = OrderStatusReport::new(
            AccountId::from(report_account),
            instrument_id,
            exclude.then(|| ClientOrderId::from(venue_order_id.as_str())),
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Canceled,
            qty,
            Quantity::from("0.0"),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
        .with_price(Price::from("100.0"));
        let result = manager.reconcile_open_order_reports(
            &check,
            vec![SourcedOrderStatusReport { client_id, report }],
            &IndexSet::from([client_id]),
            &IndexSet::new(),
            &[],
        );

        assert_eq!(result.events.len(), usize::from(expect_update));

        if expect_update {
            assert!(matches!(
                &result.events[0],
                OrderEventAny::Updated(event)
                    if event.client_order_id == client_order_id && event.quantity == qty
            ));
        }
    }

    #[rstest]
    fn test_prepare_open_order_report_check_builds_bulk_command_with_config() {
        let lookback_mins = 5_u64;
        let lookback = DurationNanos::from_mins(lookback_mins);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock.clone(),
            cache.clone(),
            ExecutionManagerConfig {
                open_check_lookback_mins: Some(lookback_mins),
                open_check_open_only: false,
                reconciliation_instrument_ids: IndexSet::from([crypto_perpetual_ethusdt().id()]),
                ..Default::default()
            },
        )
        .expect("valid config");

        let included_id = ClientOrderId::from("O-REPORT-001");
        let excluded_id = ClientOrderId::from("O-REPORT-002");
        let included_instrument_id = crypto_perpetual_ethusdt().id();
        let excluded_instrument_id = btcusd_bybit().id();

        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(btcusd_bybit()))
            .unwrap();
        insert_accepted_limit_order(
            &cache,
            included_id,
            VenueOrderId::from("V-REPORT-001"),
            included_instrument_id,
            ClientId::from("BINANCE"),
        );
        insert_accepted_limit_order(
            &cache,
            excluded_id,
            VenueOrderId::from("V-REPORT-002"),
            excluded_instrument_id,
            ClientId::from("BYBIT"),
        );
        clock
            .borrow_mut()
            .advance_time(UnixNanos::default().saturating_add(lookback * 2), true);

        let ts_now = clock.borrow().timestamp_ns();
        let command_id = UUID4::new();
        let check = manager.prepare_open_order_report_check(command_id, &[]);

        assert_eq!(check.command.command_id, command_id);
        assert_eq!(check.command.ts_init, ts_now);
        assert!(!check.command.open_only);
        assert_eq!(check.command.instrument_id, None);
        assert_eq!(check.command.start, Some(ts_now.saturating_sub(lookback)));
        assert_eq!(check.command.end, None);
        assert_eq!(check.command.log_receipt_level, LogLevel::Debug);
        assert_eq!(check.filtered_orders.len(), 1);
        assert_eq!(check.filtered_orders[0].client_order_id(), included_id);
    }

    #[rstest]
    fn test_prepare_position_report_check_builds_bulk_command_with_coverage() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let manager = ExecutionManager::new(
            clock.clone(),
            cache.clone(),
            ExecutionManagerConfig {
                reconciliation_instrument_ids: IndexSet::from([crypto_perpetual_ethusdt().id()]),
                ..Default::default()
            },
        )
        .expect("valid config");

        let included_instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let excluded_instrument = InstrumentAny::CryptoPerpetual(btcusd_bybit());

        cache
            .borrow_mut()
            .add_instrument(included_instrument.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(excluded_instrument.clone())
            .unwrap();
        let included_position = insert_open_position(
            &cache,
            &included_instrument,
            PositionId::from("P-REPORT-001"),
            OrderSide::Buy,
            "5.0",
            "3000.00",
        );
        insert_open_position(
            &cache,
            &excluded_instrument,
            PositionId::from("P-REPORT-002"),
            OrderSide::Buy,
            "2.0",
            "40000.00",
        );

        let ts_now = clock.borrow().timestamp_ns();
        let command_id = UUID4::new();
        let check = manager.prepare_position_report_check(command_id, &[]);

        let key = (
            included_position.instrument_id,
            included_position.account_id,
        );

        assert_eq!(check.command.command_id, command_id);
        assert_eq!(check.command.ts_init, ts_now);
        assert_eq!(check.command.instrument_id, None);
        assert_eq!(check.command.start, None);
        assert_eq!(check.command.end, None);
        assert_eq!(check.command.log_receipt_level, LogLevel::Debug);
        assert_eq!(check.client_coverage.len(), 1);
        assert_eq!(
            check.client_coverage.get(&key),
            Some(&ReportClientCoverage::Unresolved)
        );
        assert_eq!(check.activity_revisions.get(&key), Some(&0));
    }

    #[rstest]
    #[case::unresolved(ReportClientCoverage::Unresolved)]
    #[case::empty(ReportClientCoverage::Resolved(IndexSet::new()))]
    #[case::unqueried(ReportClientCoverage::Resolved(IndexSet::from([ClientId::from("BYBIT")])))]
    fn test_position_reconciliation_preserves_position_without_client_coverage(
        #[case] coverage: ReportClientCoverage,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock,
            cache.clone(),
            ExecutionManagerConfig {
                position_check_threshold_ns: DurationNanos::ZERO,
                ..Default::default()
            },
        )
        .expect("valid config");

        let instrument = test_bybit_spot_instrument();
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let position = insert_open_position(
            &cache,
            &instrument,
            PositionId::from("P-COVERAGE-PRESERVED"),
            OrderSide::Buy,
            "5.0",
            "3000.00",
        );
        let key = (position.instrument_id, position.account_id);
        let mut check = manager.prepare_position_report_check(UUID4::new(), &[]);
        check.client_coverage.insert(key, coverage);
        manager.set_position_reconciliation_retries(key, PositionReportShape::Unambiguous, 1);

        let events = manager.reconcile_position_reports(
            &check,
            Vec::new(),
            &IndexSet::new(),
            &IndexSet::new(),
        );

        assert!(events.is_empty());
        assert_eq!(manager.position_recon_retry_count(&key), 1);
    }

    #[rstest]
    fn test_position_reconciliation_preserves_unavailable_spot_coverage() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                .expect("valid config");
        let derivative = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let spot = test_bybit_spot_instrument();
        cache
            .borrow_mut()
            .add_instrument(derivative.clone())
            .unwrap();
        cache.borrow_mut().add_instrument(spot.clone()).unwrap();
        let derivative_position = insert_open_position(
            &cache,
            &derivative,
            PositionId::from("P-DERIVATIVE-RECONCILE"),
            OrderSide::Buy,
            "5.0",
            "3000.00",
        );
        let spot_position = insert_open_position(
            &cache,
            &spot,
            PositionId::from("P-SPOT-PRESERVED"),
            OrderSide::Buy,
            "2.0",
            "2000.00",
        );
        let client = PositionCoverageStubClient;
        let check = manager.prepare_position_report_check(UUID4::new(), &[&client]);
        let queried_clients = IndexSet::from([client.client_id()]);

        let events = manager.reconcile_position_reports(
            &check,
            Vec::new(),
            &queried_clients,
            &IndexSet::new(),
        );

        assert!(events.iter().any(|event| {
            matches!(event, OrderEventAny::Filled(fill) if fill.instrument_id == derivative_position.instrument_id)
        }));
        assert!(!events.iter().any(|event| {
            matches!(event, OrderEventAny::Filled(fill) if fill.instrument_id == spot_position.instrument_id)
        }));
    }

    #[rstest]
    fn test_position_reconciliation_preserves_spot_position_when_client_query_fails() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                .expect("valid config");
        let instrument = test_bybit_spot_instrument();
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let position = insert_open_position(
            &cache,
            &instrument,
            PositionId::from("P-SPOT-QUERY-FAILED"),
            OrderSide::Buy,
            "5.0",
            "3000.00",
        );
        let key = (position.instrument_id, position.account_id);
        let client_id = ClientId::from("BYBIT");
        let mut check = manager.prepare_position_report_check(UUID4::new(), &[]);
        check.client_coverage.insert(
            key,
            ReportClientCoverage::Resolved(IndexSet::from([client_id])),
        );
        let queried_clients = IndexSet::from([client_id]);
        let failed_clients = IndexSet::from([client_id]);

        let events = manager.reconcile_position_reports(
            &check,
            Vec::new(),
            &queried_clients,
            &failed_clients,
        );

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, OrderEventAny::Filled(_))),
            "a failed bulk query must not generate a synthetic closing fill",
        );
        let cached_position = cache.borrow().position(&position.id).unwrap().clone();
        assert!(cached_position.is_open());
        assert_eq!(cached_position.quantity, Quantity::from("5.0"));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_position_report_check_defers_activity_recorded_during_delayed_request() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock,
            cache.clone(),
            ExecutionManagerConfig {
                position_check_threshold_ns: DurationNanos::from_secs(5),
                ..Default::default()
            },
        )
        .expect("valid config");

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let position = insert_open_position(
            &cache,
            &instrument,
            PositionId::from("P-ACTIVITY-DURING-REQUEST"),
            OrderSide::Buy,
            "5.0",
            "3000.00",
        );
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let account_id = position.account_id;
        let check = manager.prepare_position_report_check(UUID4::new(), &[]);

        let report = PositionStatusReport::new(
            account_id,
            instrument_id,
            PositionSide::Long,
            Quantity::from("5.0"),
            UnixNanos::from(1_000_000),
            UnixNanos::from(1_000_000),
            None,
            None,
            Some(Decimal::from(3000)),
        );

        let closed_position = close_long_position(
            position,
            &instrument,
            TradeId::from("T-ACTIVITY-DURING-REQUEST"),
        );
        cache
            .borrow_mut()
            .update_position(&closed_position)
            .unwrap();
        manager.record_position_activity(instrument_id, account_id);

        // Client A's report is already captured while client B holds the batch open.
        dst::time::sleep(Duration::from_secs(6)).await;

        let events = manager.reconcile_position_reports(
            &check,
            vec![report],
            &IndexSet::new(),
            &IndexSet::new(),
        );

        assert!(
            !events.iter().any(|event| {
                matches!(
                    event,
                    OrderEventAny::Filled(fill)
                        if fill.order_side == OrderSide::Buy
                            && fill.last_qty == Quantity::from("5.0")
                )
            }),
            "activity recorded after the request started must defer A's stale report",
        );
    }

    #[rstest]
    fn test_position_report_check_does_not_defer_activity_recorded_before_request() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut manager = ExecutionManager::new(
            clock,
            cache.clone(),
            ExecutionManagerConfig {
                position_check_threshold_ns: DurationNanos::ZERO,
                ..Default::default()
            },
        )
        .expect("valid config");

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let position = insert_open_position(
            &cache,
            &instrument,
            PositionId::from("P-ACTIVITY-BEFORE-REQUEST"),
            OrderSide::Buy,
            "5.0",
            "3000.00",
        );
        cache.borrow_mut().add_instrument(instrument).unwrap();
        let account_id = position.account_id;
        manager.record_position_activity(instrument_id, account_id);
        let check = manager.prepare_position_report_check(UUID4::new(), &[]);

        let report = PositionStatusReport::new(
            account_id,
            instrument_id,
            PositionSide::Long,
            Quantity::from("10.0"),
            UnixNanos::from(1_000_000),
            UnixNanos::from(1_000_000),
            None,
            None,
            Some(Decimal::from(3000)),
        );

        let events = manager.reconcile_position_reports(
            &check,
            vec![report],
            &IndexSet::new(),
            &IndexSet::new(),
        );

        let fills: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect();

        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].order_side, OrderSide::Buy);
        assert_eq!(fills[0].last_qty, Quantity::from("5.0"));
        assert_eq!(fills[0].commission, None);
    }

    #[rstest]
    fn test_startup_ignores_position_snapshot_held_across_option_expiry(
        mut crypto_option_btc_deribit: CryptoOption,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager = ExecutionManager::new(
            clock.clone(),
            cache.clone(),
            ExecutionManagerConfig::default(),
        )
        .unwrap();

        let snapshot_time = UnixNanos::from(99);
        let expiry = UnixNanos::from(100);
        crypto_option_btc_deribit.expiration_ns = expiry;
        let instrument = InstrumentAny::CryptoOption(crypto_option_btc_deribit);
        let instrument_id = instrument.id();
        let position_id = PositionId::from("P-DELIVERY");
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let position = insert_open_position(
            &cache,
            &instrument,
            position_id,
            OrderSide::Buy,
            "0.1",
            "0.02",
        );

        let mut status = ExecutionMassStatus::new(
            ClientId::from("DERIBIT"),
            position.account_id,
            instrument_id.venue,
            snapshot_time,
            None,
        );

        let snapshot = PositionStatusReport::new(
            position.account_id,
            instrument_id,
            PositionSide::Long,
            Quantity::from("0.4"),
            snapshot_time,
            snapshot_time,
            None,
            None,
            Some(dec!(0.02)),
        );

        status.add_position_reports(vec![snapshot]);

        clock.borrow_mut().advance_time(expiry, true);
        let engine = RefCell::new(ExecutionEngine::new(clock, cache.clone(), None));

        let client = StubExecutionClient::new(
            status.client_id,
            position.account_id,
            instrument_id.venue,
            OmsType::Netting,
            None,
        );

        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();

        let result = manager.reconcile_execution_mass_status(&status, &engine);

        let cache = cache.borrow();
        let reconciled = cache.position_owned(&position_id).unwrap();
        assert_eq!(reconciled.quantity, position.quantity);
        assert_eq!(reconciled.events, position.events);
        assert!(result.unresolved_positions.is_empty());
    }

    #[rstest]
    fn test_startup_ignores_expired_option_snapshot_without_cached_position(
        mut crypto_option_btc_deribit: CryptoOption,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager = ExecutionManager::new(
            clock.clone(),
            cache.clone(),
            ExecutionManagerConfig::default(),
        )
        .unwrap();

        let snapshot_time = UnixNanos::from(99);
        let expiry = UnixNanos::from(100);
        crypto_option_btc_deribit.expiration_ns = expiry;
        let instrument = InstrumentAny::CryptoOption(crypto_option_btc_deribit);
        let instrument_id = instrument.id();
        let account_id = AccountId::from("DERIBIT-001");
        let venue_order_id = VenueOrderId::from("V-OPTION-1");
        let trade_id = TradeId::from("T-OPTION-1");
        cache.borrow_mut().add_instrument(instrument).unwrap();

        let mut status = ExecutionMassStatus::new(
            ClientId::from("DERIBIT"),
            account_id,
            instrument_id.venue,
            snapshot_time,
            None,
        );

        let order_report = OrderStatusReport::new(
            account_id,
            instrument_id,
            None,
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Filled,
            Quantity::from("0.1"),
            Quantity::from("0.1"),
            snapshot_time,
            snapshot_time,
            snapshot_time,
            None,
        )
        .with_price(Price::from("0.020"))
        .with_avg_px(dec!(0.02));

        let fill_report = FillReport::new(
            account_id,
            instrument_id,
            venue_order_id,
            trade_id,
            OrderSide::Buy,
            Quantity::from("0.1"),
            Price::from("0.020"),
            Money::from("0.0001 BTC"),
            LiquiditySide::Taker,
            None,
            None,
            snapshot_time,
            snapshot_time,
            None,
        );

        // The reported fill explains only part of the snapshot
        let snapshot = PositionStatusReport::new(
            account_id,
            instrument_id,
            PositionSide::Long,
            Quantity::from("0.4"),
            snapshot_time,
            snapshot_time,
            None,
            None,
            Some(dec!(0.02)),
        );

        status.add_order_reports(vec![order_report]);
        status.add_fill_reports(vec![fill_report]);
        status.add_position_reports(vec![snapshot]);

        clock.borrow_mut().advance_time(expiry, true);
        let engine = RefCell::new(ExecutionEngine::new(clock, cache, None));

        let client = StubExecutionClient::new(
            status.client_id,
            account_id,
            instrument_id.venue,
            OmsType::Netting,
            None,
        );

        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();

        let result = manager.reconcile_execution_mass_status(&status, &engine);

        let fills: Vec<_> = result
            .events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some((fill.trade_id, fill.last_qty)),
                _ => None,
            })
            .collect();

        assert_eq!(fills, vec![(trade_id, Quantity::from("0.1"))]);
    }

    #[rstest]
    #[case::before_expiry("HYPERLIQUID", 101, true)]
    #[case::at_expiry("HYPERLIQUID", 100, false)]
    #[case::unknown_expiry("HYPERLIQUID", 0, false)]
    #[case::other_venue_at_expiry("POLYMARKET", 100, true)]
    fn test_flat_outcome_snapshot_requires_settlement_at_or_after_expiry(
        #[case] venue: &str,
        #[case] expiry: u64,
        #[case] expects_synthetic_fill: bool,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().advance_time(UnixNanos::from(100), true);
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let mut option = binary_option();
        option.id = InstrumentId::new(Symbol::from("20-YES-OUTCOME"), Venue::from(venue));
        option.expiration_ns = UnixNanos::from(expiry);
        let instrument = InstrumentAny::BinaryOption(option);
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();

        let position = insert_open_position(
            &cache,
            &instrument,
            PositionId::from("P-OUTCOME"),
            OrderSide::Buy,
            "5.00",
            "0.400",
        );
        let key = (position.instrument_id, position.account_id);
        let events = manager.check_position_discrepancy(key, &[], &|_| None);

        let synthetic = events.iter().flatten().find_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.order_side, fill.last_qty, fill.last_px)),
            _ => None,
        });

        assert_eq!(
            synthetic,
            expects_synthetic_fill.then_some((
                OrderSide::Sell,
                Quantity::from("5.00"),
                Price::from("0.400"),
            )),
        );
    }

    #[rstest]
    fn test_partial_settlement_queries_fills_for_offsetting_positions(
        #[values(false, true)] partial: bool,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let expiry = UnixNanos::from(100);
        clock.borrow_mut().advance_time(expiry, true);
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let mut option = binary_option();
        option.id = InstrumentId::from("20-YES-OUTCOME.HYPERLIQUID");
        option.expiration_ns = expiry;
        let instrument = InstrumentAny::BinaryOption(option);
        let id = instrument.id();
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();

        for (name, side) in [("P-LONG", OrderSide::Buy), ("P-SHORT", OrderSide::Sell)] {
            insert_open_position(
                &cache,
                &instrument,
                PositionId::from(name),
                side,
                "2.00",
                "0.400",
            );
        }

        if partial {
            let mut position = insert_open_position(
                &cache,
                &instrument,
                PositionId::from("P-SETTLED"),
                OrderSide::Buy,
                "5.00",
                "0.600",
            );

            let close = InstrumentClose::new(
                id,
                Price::from("1.000"),
                InstrumentCloseType::ContractExpired,
                expiry,
                expiry,
            );

            position
                .apply_settlement(
                    close,
                    Money::zero(instrument.quote_currency()),
                    TradeId::from("T-SETTLED"),
                )
                .unwrap();
            cache.borrow_mut().update_position(&position).unwrap();
        }

        let account_id = AccountId::from("TEST-001");
        let client_id = ClientId::from("HYPERLIQUID");
        let client =
            StubExecutionClient::new(client_id, account_id, id.venue, OmsType::Netting, None);
        let mut check = manager.prepare_position_report_check(UUID4::new(), &[&client]);
        let plan = manager.plan_position_fill_reports(
            &mut check,
            &[],
            &IndexSet::from([client_id]),
            &IndexSet::new(),
            &[&client],
        );

        assert_eq!(plan.queries.len(), usize::from(partial));
        assert_eq!(
            plan.queries.first().map(|query| query.key),
            partial.then_some((id, account_id))
        );
    }

    #[rstest]
    fn test_option_delivery_suppresses_position_inference_for_snapshot_held_across_expiry(
        mut crypto_option_btc_deribit: CryptoOption,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager = ExecutionManager::new(
            clock.clone(),
            cache.clone(),
            ExecutionManagerConfig::default(),
        )
        .unwrap();
        let expiry = UnixNanos::from(100);
        crypto_option_btc_deribit.expiration_ns = expiry;
        let instrument = InstrumentAny::CryptoOption(crypto_option_btc_deribit);
        let instrument_id = instrument.id();
        let account_id = AccountId::from("TEST-001");
        cache.borrow_mut().add_instrument(instrument).unwrap();
        let client_id = ClientId::from("DERIBIT");

        let client = StubExecutionClient::new(
            client_id,
            account_id,
            instrument_id.venue,
            OmsType::Netting,
            None,
        );

        let queried_clients = IndexSet::from([client_id]);
        let failed_clients = IndexSet::new();
        clock.borrow_mut().advance_time(UnixNanos::from(99), true);

        let stale = PositionStatusReport::new(
            account_id,
            instrument_id,
            PositionSide::Long,
            Quantity::from("0.3"),
            UnixNanos::from(99),
            UnixNanos::from(99),
            None,
            None,
            Some(dec!(0.02)),
        );

        let mut check = manager.prepare_position_report_check(UUID4::new(), &[&client]);
        let plan = manager.plan_position_fill_reports(
            &mut check,
            std::slice::from_ref(&stale),
            &queried_clients,
            &failed_clients,
            &[&client],
        );
        assert_eq!(plan.queries.len(), 1);
        assert_eq!(plan.queries[0].key, (instrument_id, account_id));
        clock.borrow_mut().advance_time(expiry, true);

        let events = manager.reconcile_position_reports(
            &check,
            vec![stale],
            &queried_clients,
            &failed_clients,
        );

        assert!(events.is_empty());
    }

    #[cfg(feature = "node")]
    #[rstest]
    fn test_dispatch_pending_cancel_confirmation_uses_startup_fills() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let id = ClientOrderId::from("O-PENDING");
        let venue_id = VenueOrderId::from("V-PENDING");
        cache.borrow_mut().add_instrument(instrument).unwrap();
        insert_accepted_limit_order(&cache, id, venue_id, instrument_id, ClientId::from("TEST"));
        let order = cache.borrow().order_owned(&id).unwrap();
        let mut report = OrderStatusReport::new(
            order.account_id().unwrap(),
            instrument_id,
            Some(id),
            venue_id,
            order.order_side().into(),
            OrderType::Limit,
            order.time_in_force(),
            OrderStatus::PendingCancel,
            order.quantity(),
            Quantity::from("1.0"),
            1.into(),
            2.into(),
            3.into(),
            None,
        )
        .with_avg_px(dec!(99))
        .with_price(Price::from("100.0"));
        manager
            .fills_snapshot
            .record(&order, &report, UUID4::new(), false);
        report.order_status = OrderStatus::Canceled;
        report.ts_last = 4.into();

        manager.dispatch_exec_event(
            ExecutionEvent::Report(ExecutionReport::Order(Box::new(report))),
            &engine,
        );

        let order = cache.borrow().order_owned(&id).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.filled_qty(), Quantity::from("1.0"));
        assert_eq!(order.position_id(), None);
        assert_eq!(engine.borrow().report_count(), 1);
    }

    #[rstest]
    fn test_mass_status_projects_companion_fill_before_void_correction() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                .expect("valid config");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let client_order_id = ClientOrderId::from("O-MASS-VOID-001");
        let venue_order_id = VenueOrderId::from("V-MASS-VOID-001");
        let account_id = AccountId::from("TEST-001");
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        insert_accepted_limit_order(
            &cache,
            client_order_id,
            venue_order_id,
            instrument.id(),
            ClientId::from("BINANCE"),
        );
        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let initial_fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("T-MASS-VOID-INITIAL")),
            None,
            Some(Price::from("100.0")),
            Some(Quantity::from("6.0")),
            Some(LiquiditySide::Taker),
            None,
            None,
            Some(account_id),
        );
        cache.borrow_mut().update_order(&initial_fill).unwrap();
        let order = cache.borrow().order_owned(&client_order_id).unwrap();

        let report = OrderStatusReport::new(
            account_id,
            instrument.id(),
            Some(client_order_id),
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Canceled,
            Quantity::from("10.0"),
            Quantity::from("5.0"),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            None,
        );

        let companion_fill = FillReport::new(
            account_id,
            instrument.id(),
            venue_order_id,
            TradeId::from("T-MASS-VOID-COMPANION"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            Price::from("100.0"),
            Money::zero(instrument.quote_currency()),
            LiquiditySide::Taker,
            Some(client_order_id),
            None,
            UnixNanos::from(900),
            UnixNanos::from(1_000),
            None,
        );

        let mut fill_queue = ReconciliationFillQueue::default();
        let events = manager.reconcile_order_with_fills(
            true,
            &order,
            &report,
            &[&companion_fill],
            Some(&instrument),
            &mut fill_queue,
            None,
        );
        let mut projected = order;
        for event in &events {
            projected.apply(event.clone()).unwrap();
        }

        assert!(matches!(events[0], OrderEventAny::Filled(_)));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::FillVoided(_)))
                .count(),
            2
        );
        assert_eq!(projected.status(), OrderStatus::Canceled);
        assert_eq!(projected.filled_qty(), Quantity::from("5.0"));
        assert_eq!(projected.voided_qty(), Quantity::from("2.0"));
    }

    fn insert_accepted_limit_order(
        cache: &Rc<RefCell<Cache>>,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        instrument_id: InstrumentId,
        client_id: ClientId,
    ) {
        let account_id = AccountId::from("TEST-001");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.0"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        cache
            .borrow_mut()
            .add_order(order, None, Some(client_id), false)
            .unwrap();
        let order = cache.borrow_mut().update_order(&submitted).unwrap();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        cache.borrow_mut().update_order(&accepted).unwrap();
    }

    fn test_bybit_spot_instrument() -> InstrumentAny {
        InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(InstrumentId::from("ETHUSDT-SPOT.BYBIT"))
                .raw_symbol(Symbol::from("ETHUSDT"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(Currency::from("USDT"))
                .price_precision(2)
                .size_precision(5)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.00001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn insert_open_position(
        cache: &Rc<RefCell<Cache>>,
        instrument: &InstrumentAny,
        position_id: PositionId,
        side: OrderSide,
        quantity: &str,
        price: &str,
    ) -> Position {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(side)
            .quantity(Quantity::from(quantity))
            .build();
        let fill = TestOrderEventStubs::filled(
            &order,
            instrument,
            Some(TradeId::new("T-REPORT-001")),
            Some(position_id),
            Some(Price::from(price)),
            Some(Quantity::from(quantity)),
            None,
            None,
            None,
            Some(AccountId::from("TEST-001")),
        );
        let order_filled: OrderFilled = fill.into();
        let position = Position::new(instrument, order_filled);
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
        position
    }

    fn close_long_position(
        mut position: Position,
        instrument: &InstrumentAny,
        trade_id: TradeId,
    ) -> Position {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(position.quantity)
            .build();
        let fill = TestOrderEventStubs::filled(
            &order,
            instrument,
            Some(trade_id),
            Some(position.id),
            Some(Price::from("3000.00")),
            Some(position.quantity),
            None,
            None,
            None,
            Some(position.account_id),
        );
        let order_filled: OrderFilled = fill.into();
        position.apply(&order_filled);
        position
    }

    #[cfg(feature = "node")]
    pub(crate) mod node {
        use nautilus_model::{
            accounts::stubs::margin_account,
            events::{
                OrderFillVoided,
                account::stubs::margin_account_state,
                order::spec::{
                    OrderCancelRejectedSpec, OrderFillVoidedSpec, OrderFilledSpec,
                    OrderModifyRejectedSpec, OrderPendingCancelSpec, OrderUpdatedSpec,
                },
            },
        };

        use super::*;
        use crate::execution::client::LiveExecutionClient;

        #[rstest]
        fn test_position_fill_reports_contained_prefix_matches_full_report(
            #[values(
                "account",
                "instrument",
                "venue_order",
                "client_order",
                "trade",
                "position",
                "side",
                "price",
                "liquidity",
                "quantity",
                "commission",
                "currency"
            )]
            field: &str,
        ) {
            let (manager, _, report) = position_history_fixture();
            let mut changed = report.clone();
            match field {
                "account" => changed.account_id = AccountId::from("OTHER-002"),
                "instrument" => changed.instrument_id = InstrumentId::from("OTHER.SIM"),
                "venue_order" => changed.venue_order_id = VenueOrderId::from("V-OTHER"),
                "client_order" => changed.client_order_id = Some(ClientOrderId::from("O-OTHER")),
                "trade" => changed.trade_id = TradeId::from("T-OTHER"),
                "position" => changed.venue_position_id = Some(PositionId::from("P-OTHER")),
                "side" => changed.order_side = OrderSide::Sell,
                "price" => changed.last_px = Price::from("3101.00"),
                "liquidity" => changed.liquidity_side = LiquiditySide::Maker,
                "quantity" => changed.last_qty = Quantity::from("3.000"),
                "commission" => changed.commission = Money::from("0.17 USDT"),
                "currency" => changed.commission = Money::from("0.13 USD"),
                _ => unreachable!(),
            }

            let reports = [report.clone(), changed, report.clone()];
            let scalar: Vec<_> = reports
                .iter()
                .map(|report| manager.position_contains_fill_report(report))
                .collect();
            let prefix = manager.position_fill_reports_contained_prefix(&reports);
            let repeated =
                manager.position_fill_reports_contained_prefix(&[report.clone(), report]);

            assert_eq!(scalar, vec![true, false, true]);
            assert_eq!(prefix, 1);
            assert_eq!(repeated, 2);
            assert_eq!(manager.position_fill_reports_contained_prefix(&[]), 0);
        }

        #[rstest]
        fn test_position_fill_reports_contained_prefix_indexes_only_routed_positions(
            #[values(false, true)] closed: bool,
            #[values(false, true)] missing: bool,
        ) {
            let (manager, cache, mut report) = position_history_fixture();
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let position = insert_open_position(
                &cache,
                &instrument,
                PositionId::from("P-UNRELATED"),
                OrderSide::Buy,
                "4.000",
                "3101.00",
            );

            if closed {
                let position =
                    close_long_position(position, &instrument, TradeId::from("T-UNRELATED-CLOSE"));
                cache.borrow_mut().update_position(&position).unwrap();
            }

            let trade_id = report.trade_id;

            if missing {
                report.trade_id = TradeId::from("T-MISSING");
            }

            let prefix =
                manager.position_fill_reports_contained_prefix(&[report.clone(), report.clone()]);
            let cache = cache.borrow();
            let positions = cache.positions_refs(
                None,
                Some(&report.instrument_id),
                None,
                Some(&report.account_id),
                None,
            );
            let mut replay = IndexMap::new();
            let contained = position_fill_report_matches(
                &cache,
                &report,
                &positions,
                |id| cache.hedging_flip_position_ids(id),
                Some(&mut replay),
            );

            assert_eq!(positions.len(), 2);
            assert_eq!(contained, !missing);
            assert_eq!(prefix, if missing { 0 } else { 2 });
            assert_eq!(
                replay,
                IndexMap::from([(
                    report.venue_position_id.unwrap(),
                    IndexMap::from([(trade_id, vec![0])]),
                )]),
            );
        }

        #[rstest]
        fn test_position_fill_reports_contained_prefix_resolves_client_order() {
            let (manager, cache, mut report) = position_history_fixture();
            let position_id = report.venue_position_id.unwrap();
            cache
                .borrow_mut()
                .add_venue_order_id(
                    &report.client_order_id.unwrap(),
                    &report.venue_order_id,
                    false,
                )
                .unwrap();
            report.client_order_id = None;
            let before =
                manager.position_fill_reports_contained_prefix(&[report.clone(), report.clone()]);

            {
                let mut cache = cache.borrow_mut();
                let mut position = cache.position_mut(&position_id).unwrap();

                let PositionReplayEvent::Filled(fill) = &mut position.replay_events[0] else {
                    unreachable!()
                };

                fill.client_order_id = ClientOrderId::from("O-OTHER");
            }

            let after = manager.position_fill_reports_contained_prefix(&[report.clone(), report]);

            assert_eq!(before, 2);
            assert_eq!(after, 0);
        }

        #[rstest]
        fn test_position_fill_reports_contained_prefix_retains_reordered_fragments(
            #[values(false, true)] reverse: bool,
            #[values(false, true)] conflicting_liquidity: bool,
        ) {
            let (manager, cache, mut report) = position_history_fixture();
            let position_id = report.venue_position_id.unwrap();

            {
                let mut cache = cache.borrow_mut();
                let mut position = cache.position_mut(&position_id).unwrap();

                let PositionReplayEvent::Filled(mut fragment) = position.replay_events[0].clone()
                else {
                    unreachable!()
                };

                fragment.last_qty = Quantity::from("3.000");
                fragment.commission = Some(Money::from("0.29 USDT"));

                if conflicting_liquidity {
                    fragment.liquidity_side = LiquiditySide::Maker;
                }

                let mut unrelated = fragment.clone();
                unrelated.trade_id = TradeId::from("T-UNRELATED");
                position
                    .replay_events
                    .push(PositionReplayEvent::Filled(unrelated));
                position
                    .replay_events
                    .push(PositionReplayEvent::Filled(fragment));

                if reverse {
                    position.replay_events.reverse();
                }
            }

            let original =
                manager.position_fill_reports_contained_prefix(&[report.clone(), report.clone()]);
            report.last_qty = Quantity::from("5.000");
            report.commission = Money::from("0.42 USDT");
            let combined =
                manager.position_fill_reports_contained_prefix(&[report.clone(), report.clone()]);
            let scalar = manager.position_contains_fill_report(&report);

            assert_eq!(original, 0);
            assert_eq!(combined, if conflicting_liquidity { 0 } else { 2 });
            assert_eq!(scalar, !conflicting_liquidity);
        }

        #[rstest]
        fn test_position_fill_reports_contained_prefix_rechecks_after_applied_fill() {
            let (manager, cache, first) = position_history_fixture();
            let position_id = first.venue_position_id.unwrap();
            let mut second = first.clone();
            second.trade_id = TradeId::from("T-NEXT");
            second.last_qty = Quantity::from("1.500");
            second.last_px = Price::from("3110.00");
            second.commission = Money::from("0.29 USDT");
            let reports = [first, second.clone()];
            let before = manager.position_fill_reports_contained_prefix(&reports);

            {
                let mut cache = cache.borrow_mut();
                let mut position = cache.position_mut(&position_id).unwrap();

                let PositionReplayEvent::Filled(mut fill) = position.replay_events[0].clone()
                else {
                    unreachable!()
                };

                fill.trade_id = second.trade_id;
                fill.last_qty = second.last_qty;
                fill.last_px = second.last_px;
                fill.commission = Some(second.commission);
                fill.event_id = UUID4::new();
                position.apply(&fill);
            }

            let after = manager.position_fill_reports_contained_prefix(&reports);
            let cache = cache.borrow();
            let position = cache.position_ref(&position_id).unwrap();

            assert_eq!(before, 1);
            assert_eq!(after, 2);
            assert_eq!(position.quantity, Quantity::from("3.500"));
            assert_eq!(position.commissions(), vec![Money::from("0.42 USDT")]);
            assert_eq!(position.replay_events.len(), 2);
            assert_eq!(
                manager.position_activity_revision(&(second.instrument_id, second.account_id)),
                0
            );
        }

        #[rstest]
        fn test_position_fill_reports_contained_prefix_rebuilds_after_history_changes(
            #[values("missing_commission", "currency", "payload", "removal")] mutation: &str,
        ) {
            let (manager, cache, report) = position_history_fixture();
            let reports = [report.clone(), report.clone()];
            let before = manager.position_fill_reports_contained_prefix(&reports);
            let revision =
                manager.position_activity_revision(&(report.instrument_id, report.account_id));

            {
                let mut cache = cache.borrow_mut();

                if mutation == "removal" {
                    let position_id = report.venue_position_id.unwrap();

                    {
                        let mut position = cache.position_mut(&position_id).unwrap();

                        let PositionReplayEvent::Filled(mut closing) =
                            position.replay_events[0].clone()
                        else {
                            unreachable!()
                        };

                        closing.trade_id = TradeId::from("T-HISTORY-CLOSE");
                        closing.order_side = OrderSide::Sell;
                        closing.event_id = UUID4::new();
                        position.apply(&closing);
                    }

                    cache.purge_position(position_id, false).unwrap();
                } else {
                    let mut position = cache
                        .position_mut(&report.venue_position_id.unwrap())
                        .unwrap();

                    let PositionReplayEvent::Filled(fill) = &mut position.replay_events[0] else {
                        unreachable!()
                    };

                    match mutation {
                        "missing_commission" => fill.commission = None,
                        "currency" => fill.commission = Some(Money::from("0.13 USD")),
                        "payload" => fill.last_px = Price::from("3101.00"),
                        _ => unreachable!(),
                    }
                }
            }

            let after = manager.position_fill_reports_contained_prefix(&reports);
            let revision_after =
                manager.position_activity_revision(&(report.instrument_id, report.account_id));

            assert_eq!(before, 2);
            assert_eq!(after, 0);
            assert_eq!(revision, 0);
            assert_eq!(revision_after, 0);
        }

        fn position_history_with_flip() -> (
            ExecutionManager,
            Rc<RefCell<Cache>>,
            FillReport,
            OrderFilled,
            PositionId,
        ) {
            let (manager, cache, first) = position_history_fixture();
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let source_id = first.venue_position_id.unwrap();
            let destination_id = PositionId::from("P-HISTORY-DESTINATION");
            let mut order = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument.id())
                .client_order_id(ClientOrderId::from("O-HISTORY-FLIP"))
                .side(OrderSide::Sell)
                .quantity(Quantity::from("5.000"))
                .build();
            order
                .apply(TestOrderEventStubs::submitted(&order, first.account_id))
                .unwrap();
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    first.account_id,
                    VenueOrderId::from("V-HISTORY-FLIP"),
                ))
                .unwrap();
            let event = TestOrderEventStubs::filled(
                &order,
                &instrument,
                Some(TradeId::from("T-HISTORY-FLIP")),
                Some(source_id),
                Some(Price::from("3100.00")),
                Some(Quantity::from("3.000")),
                Some(LiquiditySide::Taker),
                Some(Money::from("0.75 USDT")),
                None,
                Some(first.account_id),
            );

            let OrderEventAny::Filled(fill) = event.clone() else {
                unreachable!()
            };

            order.apply(event).unwrap();
            let (closing, opening) = fill
                .split_for_position_flip(
                    Quantity::from("2.000"),
                    Some(destination_id),
                    UUID4::new(),
                )
                .unwrap();

            {
                let mut cache = cache.borrow_mut();
                cache.position_mut(&source_id).unwrap().apply(&closing);
                cache
                    .add_order(order, Some(source_id), None, false)
                    .unwrap();
                cache
                    .add_position(&Position::new(&instrument, opening), OmsType::Hedging)
                    .unwrap();
            }

            (manager, cache, first, fill, destination_id)
        }

        fn history_fill_report(fill: &OrderFilled) -> FillReport {
            FillReport::new(
                fill.account_id,
                fill.instrument_id,
                fill.venue_order_id,
                fill.trade_id,
                fill.order_side,
                fill.last_qty,
                fill.last_px,
                fill.commission.unwrap(),
                fill.liquidity_side,
                Some(fill.client_order_id),
                fill.position_id,
                fill.ts_event,
                fill.ts_init,
                None,
            )
        }

        #[rstest]
        fn test_position_fill_reports_contained_prefix_preserves_virtual_flip_proof(
            #[values(
                "unchanged",
                "missing_source",
                "conflicting_fragment",
                "opening_void",
                "closing_void"
            )]
            change: &str,
        ) {
            let (manager, cache, first, fill, destination_id) = position_history_with_flip();
            let source_id = fill.position_id.unwrap();
            let mut report = history_fill_report(&fill);

            let before =
                manager.position_fill_reports_contained_prefix(&[report.clone(), report.clone()]);

            {
                let mut cache = cache.borrow_mut();

                match change {
                    "unchanged" => {}
                    "missing_source" => cache.purge_position(source_id, false).unwrap(),
                    "conflicting_fragment" => {
                        let mut position = cache.position_mut(&destination_id).unwrap();

                        let PositionReplayEvent::Filled(fragment) = &mut position.replay_events[0]
                        else {
                            unreachable!()
                        };

                        fragment.last_px = Price::from("3101.00");
                    }
                    "opening_void" | "closing_void" => void_position_history_flip(
                        &mut cache,
                        &fill,
                        source_id,
                        destination_id,
                        change == "closing_void",
                    ),
                    _ => unreachable!(),
                }
            }

            let original_after =
                manager.position_fill_reports_contained_prefix(&[report.clone(), report.clone()]);

            if change == "missing_source" {
                report.venue_position_id = None;
                report.last_qty = Quantity::from("1.000");
                report.commission = Money::from("0.25 USDT");
            } else if change == "conflicting_fragment" {
                report.last_qty = Quantity::from("2.000");
                report.commission = Money::from("0.50 USDT");
            } else if change == "opening_void" {
                report.last_qty = Quantity::from("2.500");
                report.commission = Money::from("0.625 USDT");
            } else if change == "closing_void" {
                report.last_qty = Quantity::from("1.500");
                report.commission = Money::from("0.375 USDT");
            }

            let after =
                manager.position_fill_reports_contained_prefix(&[report.clone(), report.clone()]);
            let scalar = manager.position_contains_fill_report(&report);
            let mixed = manager.position_fill_reports_contained_prefix(&[
                first,
                report.clone(),
                report.clone(),
            ]);
            let expected = !matches!(change, "missing_source" | "conflicting_fragment");

            assert_eq!(before, 2);
            assert_eq!(original_after, if change == "unchanged" { 2 } else { 0 });
            assert_eq!(after, if expected { 2 } else { 0 });
            assert_eq!(scalar, expected);

            let expected_mixed = match change {
                "missing_source" => 0,
                "conflicting_fragment" => 1,
                _ => 3,
            };

            assert_eq!(mixed, expected_mixed);
            assert_eq!(
                manager.position_activity_revision(&(report.instrument_id, report.account_id)),
                0
            );

            if expected {
                let cache = cache.borrow();
                let source = cache.position_ref(&source_id).unwrap();
                let destination = cache.position_ref(&destination_id).unwrap();
                assert_eq!(
                    source.quantity,
                    Quantity::from(if change == "closing_void" {
                        "0.500"
                    } else {
                        "0.000"
                    })
                );
                assert_eq!(
                    destination.quantity,
                    Quantity::from(match change {
                        "closing_void" => "0.000",
                        "opening_void" => "0.500",
                        _ => "1.000",
                    })
                );
                assert_eq!(
                    source.commissions(),
                    vec![Money::from(if change == "closing_void" {
                        "0.505 USDT"
                    } else {
                        "0.63 USDT"
                    })]
                );

                let destination_commissions = if change == "closing_void" {
                    Vec::new()
                } else {
                    vec![Money::from(if change == "opening_void" {
                        "0.125 USDT"
                    } else {
                        "0.25 USDT"
                    })]
                };

                assert_eq!(destination.commissions(), destination_commissions);
            }
        }

        #[rstest]
        fn test_position_fill_report_repriced_flip_opening() {
            let (manager, cache, _, fill, destination_id) = position_history_with_flip();
            let original = history_fill_report(&fill);
            let mut closing = original.clone();
            closing.last_qty = Quantity::from("2.000");
            closing.commission = Money::from("0.50 USDT");

            let opening = {
                let mut cache = cache.borrow_mut();
                let mut position = cache.position_mut(&destination_id).unwrap();
                let mut repriced = position.events[0].clone();
                repriced.event_id = UUID4::new();
                repriced.causation_id = None;
                repriced.last_px = Price::from("3101.00");
                position.try_apply(&repriced).unwrap();
                history_fill_report(&repriced)
            };

            let reports = [original, closing, opening];
            let matches = reports
                .each_ref()
                .map(|report| manager.position_contains_fill_report(report));
            assert_eq!(matches, [true, false, false]);
            assert_eq!(manager.position_fill_reports_contained_prefix(&reports), 1);
        }

        #[rstest]
        fn test_position_fill_report_unsplit_trade_after_flip() {
            let (manager, cache, _, fill, destination_id) = position_history_with_flip();
            let mut later = fill.clone();
            later.event_id = UUID4::new();
            later.position_id = Some(destination_id);
            later.trade_id = TradeId::from("T-AFTER-FLIP");
            later.last_qty = Quantity::from("2.000");
            later.commission = Some(Money::from("0.50 USDT"));
            let original = history_fill_report(&later);
            let mut restated = later.clone();
            restated.event_id = UUID4::new();
            restated.last_px = Price::from("3102.00");
            restated.liquidity_side = LiquiditySide::Maker;
            let mut latest = later.clone();
            latest.event_id = UUID4::new();
            latest.last_px = Price::from("3103.00");
            let void = history_fill_void(&later, "0.500", Some("0.125 USDT"));

            {
                let mut cache = cache.borrow_mut();
                for event in [later, restated.clone(), latest.clone()] {
                    cache
                        .order_mut(&fill.client_order_id)
                        .unwrap()
                        .apply(OrderEventAny::Filled(event.clone()))
                        .unwrap();
                    cache
                        .position_mut(&destination_id)
                        .unwrap()
                        .try_apply(&event)
                        .unwrap();
                }
            }

            let intermediate = history_fill_report(&restated);
            let mut current = history_fill_report(&latest);
            assert!(manager.position_contains_fill_report(&original));
            assert!(manager.position_contains_fill_report(&intermediate));
            assert!(manager.position_contains_fill_report(&current));
            cache
                .borrow_mut()
                .position_mut(&destination_id)
                .unwrap()
                .apply_fill_void(void.clone(), void.voided_qty, void.commission_voided)
                .unwrap();
            current.last_qty = Quantity::from("1.500");
            current.commission = Money::from("0.375 USDT");
            assert!(!manager.position_contains_fill_report(&current));
            cache
                .borrow_mut()
                .order_mut(&fill.client_order_id)
                .unwrap()
                .apply(OrderEventAny::FillVoided(void))
                .unwrap();

            let mut mixed = intermediate.clone();
            mixed.last_qty = current.last_qty;
            mixed.commission = current.commission;
            assert!(manager.position_contains_fill_report(&original));
            assert!(manager.position_contains_fill_report(&intermediate));
            assert!(manager.position_contains_fill_report(&current));
            assert!(!manager.position_contains_fill_report(&mixed));
            assert_eq!(
                manager.position_fill_reports_contained_prefix(&[
                    history_fill_report(&fill),
                    original,
                    intermediate,
                    current,
                    mixed
                ]),
                4
            );
        }

        pub(crate) fn history_fill_void(
            fill: &OrderFilled,
            qty: &str,
            fee: Option<&str>,
        ) -> OrderFillVoided {
            OrderFillVoidedSpec::builder()
                .trader_id(fill.trader_id)
                .strategy_id(fill.strategy_id)
                .instrument_id(fill.instrument_id)
                .client_order_id(fill.client_order_id)
                .venue_order_id(fill.venue_order_id)
                .account_id(fill.account_id)
                .trade_id(fill.trade_id)
                .voided_qty(Quantity::from(qty))
                .order_side(fill.order_side)
                .order_type(fill.order_type)
                .last_px(fill.last_px)
                .currency(fill.currency)
                .liquidity_side(fill.liquidity_side)
                .maybe_position_id(fill.position_id)
                .maybe_commission_voided(fee.map(Money::from))
                .is_reopened(true)
                .event_id(UUID4::new())
                .build()
        }

        fn void_position_history_flip(
            cache: &mut Cache,
            fill: &OrderFilled,
            source_id: PositionId,
            destination_id: PositionId,
            closing_void: bool,
        ) {
            let correction = if closing_void {
                history_fill_void(fill, "1.500", Some("0.375 USDT"))
            } else {
                history_fill_void(fill, "0.500", Some("0.125 USDT"))
            };

            cache
                .position_mut(&destination_id)
                .unwrap()
                .apply_fill_void(
                    correction.clone(),
                    Quantity::from(if closing_void { "1.000" } else { "0.500" }),
                    Some(Money::from(if closing_void {
                        "0.25 USDT"
                    } else {
                        "0.125 USDT"
                    })),
                )
                .unwrap();

            if closing_void {
                cache
                    .position_mut(&source_id)
                    .unwrap()
                    .apply_fill_void(
                        correction,
                        Quantity::from("0.500"),
                        Some(Money::from("0.125 USDT")),
                    )
                    .unwrap();
            }
        }

        #[rstest]
        #[case::reopened("0.00 USDT", &[("0.500", Some("0.00 USDT"), true)], "1.500", "0.00 USDT")]
        #[case::cumulative(
            "0.13 USDT",
            &[("0.500", None, true), ("1.000", None, true)],
            "1.000",
            "0.13 USDT",
        )]
        #[case::reduced_fee(
            "0.13 USDT",
            &[("0.500", Some("0.03 USDT"), true)],
            "1.500",
            "0.10 USDT",
        )]
        #[case::unchanged_fee("0.13 USDT", &[("0.500", None, true)], "1.500", "0.13 USDT")]
        #[case::revised_fee(
            "0.13 USDT",
            &[("0.500", Some("0.03 USDT"), true), ("0.500", Some("0.08 USDT"), true)],
            "1.500",
            "0.05 USDT",
        )]
        #[case::closed_remainder(
            "0.13 USDT",
            &[("0.500", None, true), ("0.500", None, false)],
            "1.500",
            "0.13 USDT",
        )]
        fn test_position_fill_reports_contained_prefix_matches_applied_void(
            #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
            #[case] original_fee: &str,
            #[case] revisions: &[(&str, Option<&str>, bool)],
            #[case] quantity: &str,
            #[case] commission: &str,
        ) {
            let (manager, mut engine, mut report, fill) =
                position_history_engine(oms_type, original_fee);
            let cache = &manager.cache;
            let position_id = fill.position_id.unwrap();
            let original = report.clone();

            for (i, &(qty, fee, reopened)) in revisions.iter().enumerate() {
                let mut void = history_fill_void(&fill, qty, fee);
                void.correction_id = format!("REVISION-{i}").as_str().into();
                void.is_reopened = reopened;
                engine.process(&OrderEventAny::FillVoided(void));
            }

            let order = cache.borrow().order_owned(&fill.client_order_id).unwrap();

            report.last_qty = Quantity::from(quantity);
            report.commission = Money::from(commission);
            assert_eq!(order.filled_qty(), report.last_qty);

            if revisions.last().unwrap().2 {
                assert_eq!(order.status(), OrderStatus::PartiallyFilled);
                assert_eq!(order.leaves_qty(), original.last_qty - report.last_qty);
            } else {
                assert_eq!(order.status(), OrderStatus::Voided);
                assert!(order.leaves_qty().is_zero());
            }

            assert_eq!(
                cache.borrow().position(&position_id).unwrap().quantity,
                report.last_qty
            );

            let mut wrong_fee = report.clone();
            wrong_fee.commission = Money::from("0.09 USDT");
            assert!(manager.position_contains_fill_report(&original));
            assert!(manager.position_contains_fill_report(&report));
            assert!(!manager.position_contains_fill_report(&wrong_fee));
            assert_eq!(
                manager.position_fill_reports_contained_prefix(&[
                    original.clone(),
                    report.clone(),
                    wrong_fee
                ]),
                2
            );

            // Only the remaining quantity traded at the restated price
            if order.is_open() {
                let mut restated = fill;
                restated.event_id = UUID4::new();
                restated.last_px = Price::from("3101.00");
                restated.last_qty = report.last_qty;
                report.last_px = restated.last_px;
                engine.process(&OrderEventAny::Filled(restated));

                let mut wrong_quantity = original.clone();
                wrong_quantity.last_px = report.last_px;
                assert!(manager.position_contains_fill_report(&original));
                assert!(manager.position_contains_fill_report(&report));
                assert!(!manager.position_contains_fill_report(&wrong_quantity));
                assert_eq!(
                    manager
                        .position_fill_reports_contained_prefix(&[report.clone(), wrong_quantity]),
                    1
                );
            }

            {
                let mut cache = cache.borrow_mut();
                let mut position = cache.position_mut(&position_id).unwrap();

                let PositionReplayEvent::Filled(source) = &mut position.replay_events[0] else {
                    unreachable!()
                };

                source.event_id = UUID4::new();
            }

            assert!(!manager.position_contains_fill_report(&report));
            assert_eq!(
                manager.position_fill_reports_contained_prefix(&[report.clone(), report]),
                0
            );
        }

        #[rstest]
        fn test_position_fill_report_restatement_after_void(
            #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
            #[values(false, true)] stale_quantity: bool,
        ) {
            let (manager, mut engine, original, fill) =
                position_history_engine(oms_type, "0.13 USDT");
            let mut repriced = fill.clone();
            repriced.event_id = UUID4::new();
            repriced.last_px = Price::from("3101.00");
            engine.process(&OrderEventAny::Filled(repriced.clone()));
            engine.process(&OrderEventAny::FillVoided(history_fill_void(
                &fill,
                "0.500",
                Some("0.03 USDT"),
            )));
            let mut reduced = original.clone();
            reduced.last_qty = Quantity::from("1.500");
            reduced.commission = Money::from("0.10 USDT");
            reduced.last_px = repriced.last_px;
            assert!(manager.position_contains_fill_report(&reduced));

            let mut next = fill.clone();
            next.event_id = UUID4::new();

            if !stale_quantity {
                next.last_qty = reduced.last_qty;
                next.last_px = Price::from("3102.00");
            }

            let mut updated = reduced.clone();
            updated.last_px = next.last_px;
            engine.process(&OrderEventAny::Filled(next));
            let cache = manager.cache();
            let position = cache.position_ref(&fill.position_id.unwrap()).unwrap();
            assert_eq!(position.quantity, reduced.last_qty);
            assert_eq!(
                position.avg_px_open,
                if stale_quantity {
                    dec!(3101)
                } else {
                    dec!(3102)
                }
            );
            assert_eq!(
                cache.order_ref(&fill.client_order_id).unwrap().avg_px(),
                Some(updated.last_px.as_decimal())
            );
            assert_eq!(
                manager.position_contains_fill_report(&updated),
                !stale_quantity
            );
            assert!(manager.position_contains_fill_report(&reduced));
            assert_eq!(
                manager.position_fill_reports_contained_prefix(&[original, reduced, updated]),
                if stale_quantity { 2 } else { 3 }
            );
        }

        fn position_history_engine(
            oms_type: OmsType,
            original_fee: &str,
        ) -> (ExecutionManager, ExecutionEngine, FillReport, OrderFilled) {
            let (manager, cache, mut report, mut order) =
                position_history_with_order(oms_type, "2.000", original_fee);
            let position_id = report.venue_position_id.unwrap();

            if oms_type == OmsType::Netting {
                report.venue_position_id = None;
            }

            let fill = cache.borrow().position(&position_id).unwrap().events[0].clone();
            order
                .apply(TestOrderEventStubs::submitted(&order, fill.account_id))
                .unwrap();
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    fill.account_id,
                    fill.venue_order_id,
                ))
                .unwrap();
            order.apply(OrderEventAny::Filled(fill.clone())).unwrap();

            {
                let mut cache = cache.borrow_mut();
                let mut state = margin_account_state();
                state.account_id = fill.account_id;
                cache
                    .add_account(AccountAny::Margin(margin_account(state)))
                    .unwrap();
                cache
                    .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()))
                    .unwrap();
                cache
                    .add_order(order, Some(position_id), None, false)
                    .unwrap();
            }

            let engine = ExecutionEngine::new(manager.clock.clone(), cache, None);
            (manager, engine, report, fill)
        }

        #[rstest]
        fn test_position_fill_reports_contained_prefix_counts_restated_price_once(
            #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
            #[values(LiquiditySide::Taker, LiquiditySide::Maker)] liquidity: LiquiditySide,
        ) {
            let (manager, cache, mut report, _) =
                position_history_with_order(oms_type, "2.000", "0.13 USDT");
            let position_id = report.venue_position_id.take().unwrap();
            let mut intermediate = report.clone();
            intermediate.last_px = Price::from("3101.00");
            intermediate.liquidity_side = liquidity;

            {
                let mut cache = cache.borrow_mut();
                let mut position = cache.position_mut(&position_id).unwrap();
                let mut fill = position.events[0].clone();
                for version in [&intermediate, &report] {
                    fill.event_id = UUID4::new();
                    fill.last_px = version.last_px;
                    fill.liquidity_side = version.liquidity_side;
                    position.try_apply(&fill).unwrap();
                }

                assert_eq!(position.quantity, report.last_qty);
            }

            let mut doubled = report.clone();
            doubled.last_qty = Quantity::from("4.000");
            doubled.commission = Money::from("0.26 USDT");
            let mut unknown = intermediate.clone();
            unknown.last_px = Price::from("3102.00");
            let mut wrong_liquidity = intermediate.clone();

            wrong_liquidity.liquidity_side = if liquidity == LiquiditySide::Maker {
                LiquiditySide::Taker
            } else {
                LiquiditySide::Maker
            };

            assert!(manager.position_contains_fill_report(&report));
            assert!(manager.position_contains_fill_report(&intermediate));
            assert!(!manager.position_contains_fill_report(&unknown));
            assert!(!manager.position_contains_fill_report(&wrong_liquidity));
            assert!(!manager.position_contains_fill_report(&doubled));
            assert_eq!(
                manager.position_fill_reports_contained_prefix(&[report, intermediate, doubled]),
                2
            );
        }

        fn position_history_fixture() -> (ExecutionManager, Rc<RefCell<Cache>>, FillReport) {
            let (manager, cache, report, _) =
                position_history_with_order(OmsType::Hedging, "10.000", "0.13 USDT");
            (manager, cache, report)
        }

        fn position_history_with_order(
            oms_type: OmsType,
            order_qty: &str,
            commission: &str,
        ) -> (ExecutionManager, Rc<RefCell<Cache>>, FillReport, OrderAny) {
            let cache = Rc::new(RefCell::new(Cache::default()));
            let manager = ExecutionManager::new(
                Rc::new(RefCell::new(VirtualClock::new())),
                cache.clone(),
                ExecutionManagerConfig::default(),
            )
            .unwrap();
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let order = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument.id())
                .client_order_id(ClientOrderId::from("O-HISTORY"))
                .side(OrderSide::Buy)
                .quantity(Quantity::from(order_qty))
                .build();
            let position_id = PositionId::from("P-HISTORY");
            let event = TestOrderEventStubs::filled(
                &order,
                &instrument,
                Some(TradeId::from("T-HISTORY")),
                Some(position_id),
                Some(Price::from("3100.00")),
                Some(Quantity::from("2.000")),
                Some(LiquiditySide::Taker),
                Some(Money::from(commission)),
                None,
                Some(AccountId::from("TEST-001")),
            );

            let OrderEventAny::Filled(fill) = event else {
                unreachable!()
            };

            let report = history_fill_report(&fill);
            let position = Position::new(&instrument, fill);
            cache
                .borrow_mut()
                .add_position(&position, oms_type)
                .unwrap();
            (manager, cache, report, order)
        }

        #[rstest]
        fn test_plan_position_fill_reports_uses_configured_lookback() {
            let lookback_mins = 7_u64;
            let lookback = DurationNanos::from_mins(lookback_mins);
            let clock = Rc::new(RefCell::new(VirtualClock::new()));
            let cache = Rc::new(RefCell::new(Cache::default()));

            let mut manager = ExecutionManager::new(
                clock.clone(),
                cache.clone(),
                ExecutionManagerConfig {
                    position_check_lookback_mins: lookback_mins,
                    position_check_threshold_ns: DurationNanos::ZERO,
                    ..Default::default()
                },
            )
            .expect("valid config");

            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            cache
                .borrow_mut()
                .add_instrument(instrument.clone())
                .unwrap();
            let position = insert_open_position(
                &cache,
                &instrument,
                PositionId::from("P-FILL-LOOKBACK"),
                OrderSide::Buy,
                "1.0",
                "3000.00",
            );
            clock
                .borrow_mut()
                .advance_time(UnixNanos::default().saturating_add(lookback * 2), true);
            let client = PositionCoverageStubClient;
            let clients: [&dyn ExecutionClient; 1] = [&client];
            let mut check = manager.prepare_position_report_check(UUID4::new(), &clients);
            let query_end = clock.borrow().timestamp_ns();

            let report = PositionStatusReport::new(
                position.account_id,
                position.instrument_id,
                PositionSide::Long,
                Quantity::from("2.0"),
                query_end,
                query_end,
                None,
                None,
                Some(dec!(3000.00)),
            );

            let queried_clients = IndexSet::from([client.client_id()]);

            let plan = manager.plan_position_fill_reports(
                &mut check,
                &[report],
                &queried_clients,
                &IndexSet::new(),
                &clients,
            );

            assert_eq!(
                plan.discrepancy_keys,
                IndexSet::from([(position.instrument_id, position.account_id)])
            );
            assert_eq!(plan.queries.len(), 1);
            let query = &plan.queries[0];
            assert_eq!(
                (query.key, query.client_id),
                (
                    (position.instrument_id, position.account_id),
                    client.client_id()
                )
            );
            assert_eq!(query.command.instrument_id, Some(position.instrument_id));
            assert_eq!(query.command.venue_order_id, None);
            assert_eq!(
                query.command.start,
                Some(query_end.saturating_sub(lookback))
            );
            assert_eq!(query.command.end, Some(query_end));
            assert_eq!(query.command.correlation_id, Some(check.command.command_id));
            assert_eq!(query.command.log_receipt_level, LogLevel::Debug);
        }

        #[rstest]
        #[case::reported(Some("2.0"), true)]
        #[case::unreported(None, false)]
        fn test_plan_position_fill_reports_unavailable_coverage_requires_venue_report(
            #[case] venue_qty: Option<&str>,
            #[case] expect_query: bool,
        ) {
            let clock = Rc::new(RefCell::new(VirtualClock::new()));
            let cache = Rc::new(RefCell::new(Cache::default()));

            let mut manager = ExecutionManager::new(
                clock.clone(),
                cache.clone(),
                ExecutionManagerConfig {
                    position_check_threshold_ns: DurationNanos::ZERO,
                    ..Default::default()
                },
            )
            .expect("valid config");

            let spot = test_bybit_spot_instrument();
            cache.borrow_mut().add_instrument(spot.clone()).unwrap();
            let position = insert_open_position(
                &cache,
                &spot,
                PositionId::from("P-SPOT-UNAVAILABLE"),
                OrderSide::Buy,
                "1.0",
                "2000.00",
            );
            let key = (position.instrument_id, position.account_id);
            let client = PositionCoverageStubClient;
            let clients: [&dyn ExecutionClient; 1] = [&client];
            let mut check = manager.prepare_position_report_check(UUID4::new(), &clients);
            let ts_now = clock.borrow().timestamp_ns();

            let reports: Vec<PositionStatusReport> = venue_qty
                .into_iter()
                .map(|qty| {
                    PositionStatusReport::new(
                        position.account_id,
                        position.instrument_id,
                        PositionSide::Long,
                        Quantity::from(qty),
                        ts_now,
                        ts_now,
                        None,
                        None,
                        Some(dec!(2000.00)),
                    )
                })
                .collect();

            let queried_clients = IndexSet::from([client.client_id()]);

            let plan = manager.plan_position_fill_reports(
                &mut check,
                &reports,
                &queried_clients,
                &IndexSet::new(),
                &clients,
            );

            let expected_queries = if expect_query {
                vec![(key, client.client_id())]
            } else {
                Vec::new()
            };

            assert_eq!(
                check.client_coverage.get(&key),
                Some(&ReportClientCoverage::Unavailable(IndexSet::from([
                    client.client_id()
                ])))
            );
            assert_eq!(plan.discrepancy_keys, IndexSet::from([key]));
            assert_eq!(
                plan.queries
                    .iter()
                    .map(|query| (query.key, query.client_id))
                    .collect::<Vec<_>>(),
                expected_queries
            );
        }

        #[rstest]
        fn test_plan_position_fill_reports_defers_position_opened_during_request() {
            let clock = Rc::new(RefCell::new(VirtualClock::new()));
            let cache = Rc::new(RefCell::new(Cache::default()));

            let mut manager = ExecutionManager::new(
                clock,
                cache.clone(),
                ExecutionManagerConfig {
                    position_check_threshold_ns: DurationNanos::ZERO,
                    ..Default::default()
                },
            )
            .expect("valid config");

            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            cache
                .borrow_mut()
                .add_instrument(instrument.clone())
                .unwrap();
            let client = PositionCoverageStubClient;
            let clients: [&dyn ExecutionClient; 1] = [&client];
            let mut check = manager.prepare_position_report_check(UUID4::new(), &clients);
            let position = insert_open_position(
                &cache,
                &instrument,
                PositionId::from("P-FILL-DURING-REQUEST"),
                OrderSide::Buy,
                "1.0",
                "3000.00",
            );
            manager.record_position_activity(position.instrument_id, position.account_id);

            let report = PositionStatusReport::new(
                position.account_id,
                position.instrument_id,
                PositionSide::Long,
                Quantity::from("2.0"),
                UnixNanos::from(1_000_000),
                UnixNanos::from(1_000_000),
                None,
                None,
                Some(dec!(3000.00)),
            );

            let plan = manager.plan_position_fill_reports(
                &mut check,
                &[report],
                &IndexSet::from([client.client_id()]),
                &IndexSet::new(),
                &clients,
            );

            assert_eq!(
                plan.discrepancy_keys,
                IndexSet::from([(position.instrument_id, position.account_id)])
            );
            assert!(plan.queries.is_empty());
            assert_eq!(
                check
                    .activity_revisions
                    .get(&(position.instrument_id, position.account_id)),
                Some(&0)
            );
        }

        #[rstest]
        fn test_prepare_position_report_check_uses_live_client_bulk_coverage() {
            let clock = Rc::new(RefCell::new(VirtualClock::new()));
            let cache = Rc::new(RefCell::new(Cache::default()));
            let manager =
                ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                    .expect("valid config");
            let derivative = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let spot = test_bybit_spot_instrument();
            cache
                .borrow_mut()
                .add_instrument(derivative.clone())
                .unwrap();
            cache.borrow_mut().add_instrument(spot.clone()).unwrap();
            let derivative_position = insert_open_position(
                &cache,
                &derivative,
                PositionId::from("P-DERIVATIVE-COVERAGE"),
                OrderSide::Buy,
                "5.0",
                "3000.00",
            );
            let spot_position = insert_open_position(
                &cache,
                &spot,
                PositionId::from("P-SPOT-COVERAGE"),
                OrderSide::Buy,
                "2.0",
                "2000.00",
            );
            let client = LiveExecutionClient::new(Box::new(PositionCoverageStubClient));
            let client: &dyn ExecutionClient = &client;

            let check = manager.prepare_position_report_check(UUID4::new(), &[client]);
            let client_id = ClientId::from("BYBIT");

            assert_eq!(
                check.client_coverage.get(&(
                    derivative_position.instrument_id,
                    derivative_position.account_id
                )),
                Some(&ReportClientCoverage::Resolved(IndexSet::from([client_id])))
            );
            assert_eq!(
                check
                    .client_coverage
                    .get(&(spot_position.instrument_id, spot_position.account_id)),
                Some(&ReportClientCoverage::Unavailable(IndexSet::from([
                    client_id
                ])))
            );
        }

        fn pending_update_for(order: &OrderAny, command_id: UUID4, qty: &str) -> OrderEventAny {
            OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .account_id(order.account_id().unwrap())
                    .venue_order_id(order.venue_order_id().unwrap())
                    .causation_id(command_id)
                    .quantity(Quantity::from(qty))
                    .build(),
            )
        }

        fn uncorrelated_update_for(order: &OrderAny, qty: &str) -> OrderEventAny {
            OrderEventAny::Updated(
                OrderUpdatedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .quantity(Quantity::from(qty))
                    .build(),
            )
        }

        #[rstest]
        fn test_amendment_fill_live_reconcile_order_report_closes_inferred_terminal_fill() {
            let (manager, _cache, mut order, mut report, instrument) = cached_commission_fixtures();
            let account_id = order.account_id().unwrap();

            let fill = TestOrderEventStubs::filled(
                &order,
                &instrument,
                Some(TradeId::from("T-LIVE-PARTIAL")),
                None,
                Some(Price::from("100.0")),
                Some(Quantity::from("4.0")),
                Some(LiquiditySide::Maker),
                None,
                None,
                Some(account_id),
            );
            order.apply(fill).unwrap();
            order
                .apply(pending_update_for(&order, UUID4::new(), "20.0"))
                .unwrap();

            report.order_status = OrderStatus::Filled;
            report.quantity = Quantity::from("10.0");
            report.filled_qty = Quantity::from("10.0");

            let client = CommissionStubClient::new(CommissionOutcome::NoOverride);
            let events = manager
                .reconcile_order_report(&order, &report, Some(&instrument), Some(&client))
                .unwrap();

            let [OrderEventAny::Filled(fill), OrderEventAny::Updated(updated)] = events.as_slice()
            else {
                panic!("expected inferred fill followed by closing update, was {events:?}");
            };

            assert_eq!(fill.last_qty, Quantity::from("6.0"));
            assert_eq!(updated.quantity, Quantity::from("10.0"));
            assert!(updated.reconciliation);

            for event in events {
                order.apply(event).unwrap();
            }

            assert_eq!(order.status(), OrderStatus::Filled);
            assert_eq!(order.quantity(), Quantity::from("10.0"));
            assert_eq!(order.filled_qty(), Quantity::from("10.0"));
            assert_eq!(order.leaves_qty(), Quantity::from("0.0"));
        }

        #[rstest]
        fn test_amendment_live_observe_uncorrelated_update_keeps_remaining_command_tracked() {
            let (mut manager, cache, order, _report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let cmd1 = UUID4::new();
            let cmd2 = UUID4::new();
            for (cmd_id, qty) in [(cmd1, "15.0"), (cmd2, "20.0")] {
                cache
                    .borrow_mut()
                    .update_order(&pending_update_for(&order, cmd_id, qty))
                    .unwrap();
                manager.register_inflight(client_order_id, cmd_id);
            }

            manager.observe_order_event(&uncorrelated_update_for(&order, "15.0"));
            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd2]
            );

            // Venue-side reduction at or below confirmed quantity must not drop active upsize tracking
            manager.observe_order_event(&uncorrelated_update_for(&order, "8.0"));
            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd2]
            );

            manager.observe_order_event(&uncorrelated_update_for(&order, "20.0"));
            assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
        }

        #[rstest]
        fn test_amendment_live_timeout_is_fixpoint_and_missing_order_closes_as_filled() {
            let (mut manager, cache, order, _report, _instrument) = cached_commission_fixtures();
            manager.config.submission_recovery_policy = SubmissionRecoveryPolicy::RetainUnresolved;
            let client_order_id = order.client_order_id();
            let account_id = order.account_id().unwrap();
            let venue_order_id = order.venue_order_id().unwrap();

            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, UUID4::new(), "20.0"))
                .unwrap();

            let fill = OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .trade_id(TradeId::from("T-FIXPOINT-1"))
                    .order_side(order.order_side())
                    .order_type(order.order_type())
                    .last_qty(Quantity::from("10.0"))
                    .last_px(Price::from("100.00"))
                    .currency(Currency::USD())
                    .build(),
            );
            cache.borrow_mut().update_order(&fill).unwrap();

            let ts_now = UnixNanos::from(5_000);
            let cached = cache.borrow().order_owned(&client_order_id).unwrap();
            let timeout_events = manager.resolve_inflight_timeout(&cached, ts_now);

            let [OrderEventAny::ModifyRejected(rejected)] = timeout_events.as_slice() else {
                panic!("expected ModifyRejected on timeout, was {timeout_events:?}");
            };

            assert!(rejected.reconciliation);
            assert_eq!(rejected.reason.as_str(), INFLIGHT_TIMEOUT_REASON);

            cache.borrow_mut().update_order(&timeout_events[0]).unwrap();

            let after_timeout = cache.borrow().order_owned(&client_order_id).unwrap();
            assert_eq!(after_timeout.status(), OrderStatus::PartiallyFilled);
            assert!(!after_timeout.has_pending_update_command());
            assert_eq!(
                after_timeout.pending_fill_quantity_limit(),
                Quantity::from("20.0")
            );

            // Second timeout must be a no-op under both RetainUnresolved and ResolveLocally
            assert!(
                manager
                    .resolve_inflight_timeout(&after_timeout, ts_now)
                    .is_empty()
            );
            manager.config.submission_recovery_policy = SubmissionRecoveryPolicy::ResolveLocally;
            assert!(
                manager
                    .resolve_inflight_timeout(&after_timeout, ts_now)
                    .is_empty()
            );

            // Missing-order exhaustion closes the 100%-filled order as Filled, not Canceled
            let missing_events = manager.resolve_missing_order(client_order_id);

            let [OrderEventAny::Updated(updated)] = missing_events.as_slice() else {
                panic!("expected terminal OrderUpdated, was {missing_events:?}");
            };

            assert!(updated.reconciliation);
            assert_eq!(updated.quantity, Quantity::from("10.0"));

            cache.borrow_mut().update_order(&missing_events[0]).unwrap();

            let closed = cache.borrow().order_owned(&client_order_id).unwrap();
            assert_eq!(closed.status(), OrderStatus::Filled);
            assert_eq!(closed.quantity(), Quantity::from("10.0"));
            assert_eq!(closed.filled_qty(), Quantity::from("10.0"));
            assert_eq!(closed.leaves_qty(), Quantity::from("0.0"));
        }

        #[rstest]
        #[case::resolve_locally_timeout(true)]
        #[case::missing_order_exhaustion(false)]
        fn test_amendment_live_overfilled_upsize_close_preserves_confirmed_quantity(
            #[case] resolve_locally_timeout: bool,
        ) {
            let (mut manager, cache, order, _report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let account_id = order.account_id().unwrap();
            let venue_order_id = order.venue_order_id().unwrap();

            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, UUID4::new(), "20.0"))
                .unwrap();

            let fill = OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .trade_id(TradeId::from("T-OVERFILL-CLOSE-1"))
                    .order_side(order.order_side())
                    .order_type(order.order_type())
                    .last_qty(Quantity::from("12.0"))
                    .last_px(Price::from("100.00"))
                    .currency(Currency::USD())
                    .build(),
            );
            cache.borrow_mut().update_order(&fill).unwrap();

            let ts_now = UnixNanos::from(6_000);

            let events = if resolve_locally_timeout {
                manager.config.submission_recovery_policy =
                    SubmissionRecoveryPolicy::ResolveLocally;
                let cached = cache.borrow().order_owned(&client_order_id).unwrap();
                manager.resolve_inflight_timeout(&cached, ts_now)
            } else {
                manager.config.submission_recovery_policy =
                    SubmissionRecoveryPolicy::RetainUnresolved;
                let cached = cache.borrow().order_owned(&client_order_id).unwrap();
                let timeout = manager.resolve_inflight_timeout(&cached, ts_now);
                cache.borrow_mut().update_order(&timeout[0]).unwrap();
                manager.resolve_missing_order(client_order_id)
            };

            let [OrderEventAny::Updated(updated)] = events.as_slice() else {
                panic!("expected terminal OrderUpdated, was {events:?}");
            };

            assert!(updated.reconciliation);
            assert_eq!(updated.quantity, Quantity::from("10.0"));

            cache.borrow_mut().update_order(&events[0]).unwrap();

            let closed = cache.borrow().order_owned(&client_order_id).unwrap();
            assert_eq!(closed.status(), OrderStatus::Filled);
            assert_eq!(closed.quantity(), Quantity::from("10.0"));
            assert_eq!(closed.filled_qty(), Quantity::from("12.0"));
            assert_eq!(closed.overfill_qty(), Quantity::from("2.0"));
            assert_eq!(closed.leaves_qty(), Quantity::from("0.0"));
        }

        #[rstest]
        fn test_amendment_live_reconcile_partially_filled_report_updates_timed_out_upsize() {
            let (mut manager, cache, order, mut report, instrument) = cached_commission_fixtures();
            manager.config.submission_recovery_policy = SubmissionRecoveryPolicy::RetainUnresolved;
            let client_order_id = order.client_order_id();
            let account_id = order.account_id().unwrap();
            let venue_order_id = order.venue_order_id().unwrap();

            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, UUID4::new(), "20.0"))
                .unwrap();

            let fill = OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .trade_id(TradeId::from("T-TIMED-OUT-PARTIAL-1"))
                    .order_side(order.order_side())
                    .order_type(order.order_type())
                    .last_qty(Quantity::from("10.0"))
                    .last_px(Price::from("100.00"))
                    .currency(Currency::USD())
                    .build(),
            );
            cache.borrow_mut().update_order(&fill).unwrap();

            let cached = cache.borrow().order_owned(&client_order_id).unwrap();
            let timeout = manager.resolve_inflight_timeout(&cached, UnixNanos::from(7_000));
            cache.borrow_mut().update_order(&timeout[0]).unwrap();

            let timed_out = cache.borrow().order_owned(&client_order_id).unwrap();
            assert!(!timed_out.has_pending_update_command());
            assert_eq!(timed_out.status(), OrderStatus::PartiallyFilled);

            report.order_status = OrderStatus::PartiallyFilled;
            report.quantity = Quantity::from("20.0");
            report.filled_qty = Quantity::from("12.0");

            let client = CommissionStubClient::new(CommissionOutcome::NoOverride);
            let events = manager
                .reconcile_order_report(&timed_out, &report, Some(&instrument), Some(&client))
                .unwrap();

            let [
                OrderEventAny::Updated(updated),
                OrderEventAny::Filled(inferred),
            ] = events.as_slice()
            else {
                panic!("expected pre-fill OrderUpdated followed by inferred fill, was {events:?}");
            };

            assert_eq!(updated.quantity, Quantity::from("20.0"));
            assert_eq!(inferred.last_qty, Quantity::from("2.0"));

            for event in events {
                cache.borrow_mut().update_order(&event).unwrap();
            }

            let reconciled = cache.borrow().order_owned(&client_order_id).unwrap();
            assert_eq!(reconciled.status(), OrderStatus::PartiallyFilled);
            assert_eq!(reconciled.quantity(), Quantity::from("20.0"));
            assert_eq!(reconciled.filled_qty(), Quantity::from("12.0"));
            assert_eq!(reconciled.overfill_qty(), Quantity::from("0.0"));
            assert_eq!(reconciled.leaves_qty(), Quantity::from("8.0"));
        }

        #[rstest]
        fn test_amendment_live_observe_uncorrelated_update_syncs_price_only_coalesced_and_duplicate()
         {
            let (mut manager, cache, order, _report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let account_id = order.account_id().unwrap();
            let venue_order_id = order.venue_order_id().unwrap();

            // 1. Price-only modify followed by upsize: update at old qty pops only price-only cmd
            let cmd_price = UUID4::new();
            let cmd_upsize = UUID4::new();
            let price_pending = OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .causation_id(cmd_price)
                    .build(),
            );
            cache.borrow_mut().update_order(&price_pending).unwrap();
            manager.register_inflight(client_order_id, cmd_price);

            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_upsize, "20.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_upsize);

            let price_ack = uncorrelated_update_for(&order, "10.0");
            manager.observe_order_event(&price_ack);
            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_upsize]
            );
            cache.borrow_mut().update_order(&price_ack).unwrap();

            let upsize_ack = uncorrelated_update_for(&order, "20.0");
            manager.observe_order_event(&upsize_ack);
            assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
            cache.borrow_mut().update_order(&upsize_ack).unwrap();

            // 2. Coalesced downsize resolves both earlier and matched commands in one update
            let cmd_down_1 = UUID4::new();
            let cmd_down_2 = UUID4::new();
            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_down_1, "15.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_down_1);
            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_down_2, "8.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_down_2);

            let down_ack = uncorrelated_update_for(&order, "8.0");
            manager.observe_order_event(&down_ack);
            assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
            cache.borrow_mut().update_order(&down_ack).unwrap();

            // 3. Duplicate uncorrelated update at 8.0 must not clear a newly pending downsize to 6.0
            let cmd_down_3 = UUID4::new();
            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_down_3, "6.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_down_3);

            manager.observe_order_event(&uncorrelated_update_for(&order, "8.0"));
            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_down_3]
            );
        }

        #[rstest]
        fn test_amendment_live_observe_working_report_confirming_pending_update_clears_tracking() {
            let (mut manager, cache, order, mut report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let cmd_id = UUID4::new();

            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_id, "20.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_id);

            // Unchanged PartiallyFilled report keeps pending update tracked
            report.order_status = OrderStatus::PartiallyFilled;
            report.quantity = Quantity::from("10.0");
            report.filled_qty = Quantity::from("4.0");
            manager.observe_execution_report(&ExecutionReport::Order(Box::new(report.clone())));
            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_id]
            );

            // PartiallyFilled report confirming the upsize clears tracking
            report.quantity = Quantity::from("20.0");
            manager.observe_execution_report(&ExecutionReport::Order(Box::new(report)));
            assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
        }

        #[rstest]
        fn test_amendment_live_observe_uncorrelated_modify_rejected_keeps_later_upsize_tracked() {
            let (mut manager, cache, order, _report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let account_id = order.account_id().unwrap();
            let venue_order_id = order.venue_order_id().unwrap();

            let cmd_price = UUID4::new();
            let cmd_upsize = UUID4::new();
            let price_pending = OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .causation_id(cmd_price)
                    .build(),
            );
            cache.borrow_mut().update_order(&price_pending).unwrap();
            manager.register_inflight(client_order_id, cmd_price);

            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_upsize, "20.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_upsize);

            // Uncorrelated ModifyRejected for cmd_price removes only cmd_price and keeps cmd_upsize
            let modify_rejected = OrderEventAny::ModifyRejected(
                OrderModifyRejectedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .build(),
            );
            manager.observe_order_event(&modify_rejected);
            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_upsize]
            );
        }

        #[rstest]
        fn test_amendment_live_observe_stale_working_report_preserves_new_upsize_tracking() {
            let (mut manager, cache, order, mut report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let account_id = order.account_id().unwrap();
            let venue_order_id = order.venue_order_id().unwrap();

            // Apply confirmed downsize to 5.0 at ts_event = 2_000
            let downsize = OrderEventAny::Updated(
                OrderUpdatedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .quantity(Quantity::from("5.0"))
                    .price(order.price().unwrap())
                    .ts_event(UnixNanos::from(2_000))
                    .build(),
            );
            cache.borrow_mut().update_order(&downsize).unwrap();

            // Request a new upsize back to 10.0
            let cmd_upsize = UUID4::new();
            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_upsize, "10.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_upsize);

            // Stale Accepted snapshot at 10.0 with ts_last < 2_000 must not clear tracking
            report.order_status = OrderStatus::Accepted;
            report.quantity = Quantity::from("10.0");
            report.ts_last = UnixNanos::from(1_000);
            manager.observe_execution_report(&ExecutionReport::Order(Box::new(report.clone())));
            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_upsize]
            );

            // Fresh Accepted snapshot at 10.0 with ts_last >= 2_000 clears tracking
            report.ts_last = UnixNanos::from(3_000);
            manager.observe_execution_report(&ExecutionReport::Order(Box::new(report)));
            assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
        }

        #[rstest]
        fn test_amendment_live_observe_uncorrelated_reject_after_timeout_keeps_new_upsize_tracked()
        {
            let (mut manager, cache, order, _report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let account_id = order.account_id().unwrap();
            let venue_order_id = order.venue_order_id().unwrap();

            // First upsize to 15.0 times out into pending_quantity_upsizes
            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, UUID4::new(), "15.0"))
                .unwrap();
            let timeout = OrderEventAny::ModifyRejected(
                OrderModifyRejectedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .reason(INFLIGHT_TIMEOUT_REASON.into())
                    .reconciliation(true)
                    .build(),
            );
            cache.borrow_mut().update_order(&timeout).unwrap();

            // Newer upsize to 20.0 is now inflight
            let cmd_20 = UUID4::new();
            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_20, "20.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_20);

            // Late uncorrelated rejection for 15.0 must leave cmd_20 tracked
            let late_reject = OrderEventAny::ModifyRejected(
                OrderModifyRejectedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .build(),
            );
            manager.observe_order_event(&late_reject);
            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_20]
            );
        }

        #[rstest]
        fn test_amendment_live_observe_working_downsize_with_unseen_fills_keeps_tracking() {
            let (mut manager, cache, order, mut report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let cmd_down = UUID4::new();

            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_down, "8.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_down);

            // Report reducing quantity to 8.0 with unseen fills may be deferred for authoritative fills
            report.order_status = OrderStatus::PartiallyFilled;
            report.quantity = Quantity::from("8.0");
            report.filled_qty = Quantity::from("3.0");
            manager.observe_execution_report(&ExecutionReport::Order(Box::new(report.clone())));
            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_down]
            );

            // Bundled OrderWithFills applies immediately and retires the downsize command
            manager.observe_execution_report(&ExecutionReport::OrderWithFills(
                Box::new(report),
                Vec::new(),
            ));
            assert!(!manager.order_inflight_checks.contains_key(&client_order_id));

            // Re-register and verify sync_inflight_after_report clears tracking while keeping local activity
            manager.register_inflight(client_order_id, cmd_down);
            cache
                .borrow_mut()
                .update_order(&uncorrelated_update_for(&order, "8.0"))
                .unwrap();
            manager.sync_inflight_after_report(&client_order_id);
            assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
            assert!(manager.order_activity.contains_key(&client_order_id));
        }

        #[rstest]
        fn test_amendment_live_observe_order_report_behind_cache_fills_keeps_upsize_tracked() {
            let (mut manager, cache, order, mut report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let cmd_upsize = UUID4::new();

            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_upsize, "20.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_upsize);

            let fill = OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .venue_order_id(order.venue_order_id().unwrap())
                    .account_id(order.account_id().unwrap())
                    .order_type(order.order_type())
                    .last_qty(Quantity::from("4.0"))
                    .last_px(Price::from("100.0"))
                    .trade_id(TradeId::from("T-STALE-REPORT-1"))
                    .build(),
            );
            cache.borrow_mut().update_order(&fill).unwrap();

            // Stale Accepted report with filled_qty=0 < cached 4.0 is ignored by runtime recon
            report.order_status = OrderStatus::Accepted;
            report.quantity = Quantity::from("20.0");
            report.filled_qty = Quantity::from("0.0");
            manager.observe_execution_report(&ExecutionReport::Order(Box::new(report)));

            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_upsize]
            );
        }

        #[rstest]
        fn test_amendment_live_observe_order_report_fallback_cloid_collision_keeps_inflight() {
            let (mut manager, cache, order, mut report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let cmd_upsize = UUID4::new();

            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_upsize, "20.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_upsize);

            // External report using venue_order_id as fallback client_order_id colliding with local order
            report.venue_order_id = VenueOrderId::from(client_order_id.as_str());
            report.client_order_id = Some(client_order_id);
            report.order_status = OrderStatus::Accepted;
            report.quantity = Quantity::from("20.0");
            report.filled_qty = Quantity::from("0.0");
            manager.observe_execution_report(&ExecutionReport::Order(Box::new(report)));

            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_upsize]
            );
        }

        #[rstest]
        fn test_amendment_live_reconcile_order_report_canceled_applies_pre_fill_update() {
            let (manager, _cache, mut order, mut report, instrument) = cached_commission_fixtures();
            let cmd_down = UUID4::new();

            order
                .apply(pending_update_for(&order, cmd_down, "4.0"))
                .unwrap();
            order
                .apply(OrderEventAny::Filled(
                    OrderFilledSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(order.client_order_id())
                        .venue_order_id(order.venue_order_id().unwrap())
                        .account_id(order.account_id().unwrap())
                        .order_type(order.order_type())
                        .last_qty(Quantity::from("4.0"))
                        .last_px(Price::from("100.0"))
                        .trade_id(TradeId::from("T-CANCEL-DOWN-1"))
                        .build(),
                ))
                .unwrap();

            report.order_status = OrderStatus::Canceled;
            report.quantity = Quantity::from("4.0");
            report.filled_qty = Quantity::from("4.0");

            let events = manager
                .reconcile_order_report(&order, &report, Some(&instrument), None)
                .unwrap();

            assert!(matches!(
                events.as_slice(),
                [OrderEventAny::Updated(updated)] if updated.quantity == Quantity::from("4.0")
            ));

            for event in events {
                order.apply(event).unwrap();
            }

            assert_eq!(order.status(), OrderStatus::Filled);
            assert_eq!(order.quantity(), Quantity::from("4.0"));
        }

        #[rstest]
        fn test_amendment_live_observe_uncorrelated_cancel_rejected_keeps_pending_upsize_tracked() {
            let (mut manager, cache, order, _report, _instrument) = cached_commission_fixtures();
            let client_order_id = order.client_order_id();
            let account_id = order.account_id().unwrap();
            let venue_order_id = order.venue_order_id().unwrap();

            let cmd_upsize = UUID4::new();
            let cmd_cancel = UUID4::new();
            cache
                .borrow_mut()
                .update_order(&pending_update_for(&order, cmd_upsize, "20.0"))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_upsize);

            let mut pending_cancel = OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .venue_order_id(venue_order_id)
                .build();
            pending_cancel.causation_id = Some(cmd_cancel);
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::PendingCancel(pending_cancel))
                .unwrap();
            manager.register_inflight(client_order_id, cmd_cancel);

            let cancel_rejected = OrderEventAny::CancelRejected(
                OrderCancelRejectedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .build(),
            );
            manager.observe_order_event(&cancel_rejected);

            assert_eq!(
                &manager.order_inflight_checks[&client_order_id].command_ids,
                &vec![cmd_upsize]
            );
        }

        #[rstest]
        fn test_amendment_live_resolve_locally_timeout_closes_protected_stop_market_order() {
            let (mut manager, cache, _limit, _report, instrument) = cached_commission_fixtures();
            manager.config.submission_recovery_policy = SubmissionRecoveryPolicy::ResolveLocally;

            let account_id = AccountId::from("SIM-001");
            let client_order_id = ClientOrderId::from("O-STOP-MKT-PROTECTED");
            let venue_order_id = VenueOrderId::from("V-STOP-MKT-PROTECTED");
            let mut order = OrderTestBuilder::new(OrderType::StopMarket)
                .instrument_id(instrument.id())
                .client_order_id(client_order_id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("10.0"))
                .trigger_price(Price::from("105.00"))
                .build();
            order
                .apply(TestOrderEventStubs::submitted(&order, account_id))
                .unwrap();
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    venue_order_id,
                ))
                .unwrap();
            order
                .apply(OrderEventAny::Updated(OrderUpdated::new(
                    order.trader_id(),
                    order.strategy_id(),
                    order.instrument_id(),
                    client_order_id,
                    Quantity::from("10.0"),
                    UUID4::new(),
                    UnixNanos::from(1_000),
                    UnixNanos::from(1_000),
                    false,
                    Some(venue_order_id),
                    Some(account_id),
                    None,
                    None,
                    Some(Price::from("106.00")),
                    order.is_quote_quantity(),
                    None,
                )))
                .unwrap();
            order
                .apply(pending_update_for(&order, UUID4::new(), "20.0"))
                .unwrap();

            let fill = OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .trade_id(TradeId::from("T-STOP-MKT-1"))
                    .order_side(order.order_side())
                    .order_type(order.order_type())
                    .last_qty(Quantity::from("10.0"))
                    .last_px(Price::from("105.50"))
                    .currency(Currency::USD())
                    .build(),
            );
            order.apply(fill).unwrap();
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();

            let events = manager.resolve_inflight_timeout(&order, UnixNanos::from(8_000));

            let [OrderEventAny::Updated(updated)] = events.as_slice() else {
                panic!("expected terminal OrderUpdated, was {events:?}");
            };

            assert_eq!(updated.price, None);
            assert_eq!(updated.trigger_price, None);
            assert_eq!(updated.quantity, Quantity::from("10.0"));

            cache.borrow_mut().update_order(&events[0]).unwrap();

            let closed = cache.borrow().order_owned(&client_order_id).unwrap();
            assert_eq!(closed.status(), OrderStatus::Filled);
            assert_eq!(closed.price(), Some(Price::from("106.00")));
            assert_eq!(closed.trigger_price(), Some(Price::from("105.00")));
            assert_eq!(closed.quantity(), Quantity::from("10.0"));
            assert_eq!(closed.filled_qty(), Quantity::from("10.0"));
            assert_eq!(closed.leaves_qty(), Quantity::from("0.0"));
        }

        #[rstest]
        fn test_sync_inflight_after_report_prunes_resolved_update_with_copending_cancel() {
            let (mut manager, cache, _limit, _report, instrument) = cached_commission_fixtures();
            let account_id = AccountId::from("SIM-001");
            let client_order_id = ClientOrderId::from("O-SYNC-COPENDING-CANCEL");
            let venue_order_id = VenueOrderId::from("V-SYNC-COPENDING-CANCEL");
            let update_id = UUID4::new();
            let cancel_id = UUID4::new();

            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument.id())
                .side(OrderSide::Buy)
                .quantity(Quantity::from("100.0"))
                .price(Price::from("100.00"))
                .client_order_id(client_order_id)
                .build();
            order
                .apply(TestOrderEventStubs::submitted(&order, account_id))
                .unwrap();
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    venue_order_id,
                ))
                .unwrap();
            order
                .apply(pending_update_for(&order, update_id, "80.0"))
                .unwrap();
            let mut pending_cancel = OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .maybe_account_id(Some(account_id))
                .maybe_venue_order_id(Some(venue_order_id))
                .build();
            pending_cancel.causation_id = Some(cancel_id);
            order
                .apply(OrderEventAny::PendingCancel(pending_cancel))
                .unwrap();
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();

            manager.register_inflight(client_order_id, update_id);
            manager.register_inflight(client_order_id, cancel_id);

            let report = OrderStatusReport::new(
                account_id,
                instrument.id(),
                Some(client_order_id),
                venue_order_id,
                Some(OrderSide::Buy),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::PartiallyFilled,
                Quantity::from("80.0"),
                Quantity::from("50.0"),
                UnixNanos::from(2_000),
                UnixNanos::from(2_000),
                UnixNanos::from(2_000),
                None,
            );

            manager.observe_order_report(&report, false);
            assert_eq!(
                manager.order_inflight_checks[&client_order_id].command_ids,
                vec![update_id, cancel_id]
            );

            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Updated(OrderUpdated::new(
                    order.trader_id(),
                    order.strategy_id(),
                    order.instrument_id(),
                    client_order_id,
                    Quantity::from("80.0"),
                    UUID4::new(),
                    UnixNanos::from(2_000),
                    UnixNanos::from(2_000),
                    true,
                    Some(venue_order_id),
                    Some(account_id),
                    None,
                    None,
                    None,
                    false,
                    None,
                )))
                .unwrap();
            manager.sync_inflight_after_report(&client_order_id);

            assert_eq!(
                manager.order_inflight_checks[&client_order_id].command_ids,
                vec![cancel_id]
            );

            let mut cancel_rejected = OrderCancelRejectedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .venue_order_id(venue_order_id)
                .build();
            cancel_rejected.causation_id = Some(cancel_id);
            manager.observe_order_event(&OrderEventAny::CancelRejected(cancel_rejected));
            assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
        }

        #[rstest]
        fn test_deferred_terminal_report_keeps_inflight_upsize_tracked_until_dispatch_closes() {
            let (mut manager, cache, _limit, _report, instrument) = cached_commission_fixtures();
            let account_id = AccountId::from("SIM-001");
            let client_order_id = ClientOrderId::from("O-DEFERRED-TERMINAL");
            let venue_order_id = VenueOrderId::from("V-DEFERRED-TERMINAL");
            let upsize_id = UUID4::new();

            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument.id())
                .side(OrderSide::Buy)
                .quantity(Quantity::from("100.0"))
                .price(Price::from("100.00"))
                .client_order_id(client_order_id)
                .build();
            order
                .apply(TestOrderEventStubs::submitted(&order, account_id))
                .unwrap();
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    venue_order_id,
                ))
                .unwrap();
            order
                .apply(pending_update_for(&order, upsize_id, "200.0"))
                .unwrap();
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
            manager.register_inflight(client_order_id, upsize_id);

            let terminal_report = OrderStatusReport::new(
                account_id,
                instrument.id(),
                Some(client_order_id),
                venue_order_id,
                Some(OrderSide::Buy),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::Filled,
                Quantity::from("100.0"),
                Quantity::from("100.0"),
                UnixNanos::from(2_000),
                UnixNanos::from(2_000),
                UnixNanos::from(2_000),
                None,
            );

            manager.observe_order_report(&terminal_report, false);
            assert_eq!(
                manager.order_inflight_checks[&client_order_id].command_ids,
                vec![upsize_id]
            );

            // Dispatch defers the terminal report while awaiting authoritative fills
            manager.sync_inflight_after_report(&client_order_id);
            assert_eq!(
                manager.order_inflight_checks[&client_order_id].command_ids,
                vec![upsize_id]
            );

            // Authoritative fill arrives (closure deferred for pending upsize)
            let fill = OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .trade_id(TradeId::from("T-DEFERRED-TERM-1"))
                    .order_side(order.order_side())
                    .order_type(order.order_type())
                    .last_qty(Quantity::from("100.0"))
                    .last_px(Price::from("100.00"))
                    .currency(Currency::USD())
                    .build(),
            );
            cache.borrow_mut().update_order(&fill).unwrap();
            manager.sync_inflight_after_report(&client_order_id);
            assert_eq!(
                manager.order_inflight_checks[&client_order_id].command_ids,
                vec![upsize_id]
            );

            // Terminal reconciliation update closes the order and clears tracking
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Updated(OrderUpdated::new(
                    order.trader_id(),
                    order.strategy_id(),
                    order.instrument_id(),
                    client_order_id,
                    Quantity::from("100.0"),
                    UUID4::new(),
                    UnixNanos::from(3_000),
                    UnixNanos::from(3_000),
                    true,
                    Some(venue_order_id),
                    Some(account_id),
                    None,
                    None,
                    None,
                    false,
                    None,
                )))
                .unwrap();
            manager.sync_inflight_after_report(&client_order_id);
            assert!(!manager.order_inflight_checks.contains_key(&client_order_id));
        }

        #[rstest]
        fn test_stale_timestamp_accepted_report_behind_pending_cancel_does_not_confirm_upsize() {
            let (mut manager, cache, _limit, _report, instrument) = cached_commission_fixtures();
            let account_id = AccountId::from("SIM-001");
            let client_order_id = ClientOrderId::from("O-STALE-TS-COPENDING");
            let venue_order_id = VenueOrderId::from("V-STALE-TS-COPENDING");
            let upsize_id = UUID4::new();
            let cancel_id = UUID4::new();

            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument.id())
                .side(OrderSide::Buy)
                .quantity(Quantity::from("10.0"))
                .price(Price::from("100.00"))
                .client_order_id(client_order_id)
                .build();
            order
                .apply(TestOrderEventStubs::submitted(&order, account_id))
                .unwrap();
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    venue_order_id,
                ))
                .unwrap();
            // Confirm downsize 10 -> 5 at ts_event = 2_000
            order
                .apply(OrderEventAny::Updated(OrderUpdated::new(
                    order.trader_id(),
                    order.strategy_id(),
                    order.instrument_id(),
                    client_order_id,
                    Quantity::from("5.0"),
                    UUID4::new(),
                    UnixNanos::from(2_000),
                    UnixNanos::from(2_000),
                    false,
                    Some(venue_order_id),
                    Some(account_id),
                    None,
                    None,
                    None,
                    false,
                    None,
                )))
                .unwrap();
            order
                .apply(pending_update_for(&order, upsize_id, "10.0"))
                .unwrap();
            let mut pending_cancel = OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .maybe_account_id(Some(account_id))
                .maybe_venue_order_id(Some(venue_order_id))
                .build();
            pending_cancel.causation_id = Some(cancel_id);
            order
                .apply(OrderEventAny::PendingCancel(pending_cancel))
                .unwrap();
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();

            manager.register_inflight(client_order_id, upsize_id);
            manager.register_inflight(client_order_id, cancel_id);

            let stale_report = OrderStatusReport::new(
                account_id,
                instrument.id(),
                Some(client_order_id),
                venue_order_id,
                Some(OrderSide::Buy),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::Accepted,
                Quantity::from("10.0"),
                Quantity::from("0.0"),
                UnixNanos::from(1_000),
                UnixNanos::from(1_000),
                UnixNanos::from(1_000),
                None,
            );

            // 1. Observe before dispatch preserves both pending commands
            manager.observe_order_report(&stale_report, false);
            assert_eq!(
                manager.order_inflight_checks[&client_order_id].command_ids,
                vec![upsize_id, cancel_id]
            );

            // 2. Reconciliation dispatch generates no events for the stale timestamp report
            let events = nautilus_execution::reconciliation::generate_reconciliation_order_events(
                &order,
                &stale_report,
                Some(&instrument),
                UnixNanos::from(3_000),
            );
            assert!(
                events.is_empty(),
                "older Accepted report must not confirm pending upsize, was {events:?}"
            );

            // 3. Post-dispatch sync preserves both pending commands and quantity remains 5
            manager.sync_inflight_after_report(&client_order_id);
            assert_eq!(
                manager.order_inflight_checks[&client_order_id].command_ids,
                vec![upsize_id, cancel_id]
            );
            assert_eq!(
                cache.borrow().order(&client_order_id).unwrap().quantity(),
                Quantity::from("5.0")
            );
        }
    }
}
