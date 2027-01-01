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

//! Recurring reconciliation tasks and event dispatch for the live node.
//!
//! The node schedules order and position checks, owns collection deadlines and cancellation,
//! and sequences authoritative fills before synthetic fallback. It rechecks manager activity
//! state around requests and dispatch because local callbacks can invalidate prepared work.
//! [`ExecutionManager`](crate::execution::manager::ExecutionManager) owns cache-dependent
//! validation and individual reconciliation operations. This module owns recurring task lifecycles
//! and leaves activity and retry state with the manager.
//!
//! Bulk order, position, and authoritative fill stages retain client admission until their receipts
//! are finalized or discarded. Each stage collects all queries, then accepts only if `now < deadline`.
//! Accepted continuations run synchronously, even if finalization crosses the collection deadline.
//! Order reconciliation waits for the execution events queued at the end of finalization.
//! Later arrivals stay on the normal dispatch path. Shutdown discards unused position snapshots
//! without running their continuations. Discarding a batch skips only retained continuations.
//!
//! Targeted queries accept each status and companion fill before its continuation, sharing the
//! original task deadline. Accepted positive results remain eligible after a collection timeout
//! or normal cancellation. Shutdown discards report results if the deadline expires before
//! their preceding execution events are dispatched. Fatal callback failure discards results
//! without further dispatch.

use std::{cell::RefCell, future::Future, pin::Pin, rc::Rc, time::Duration};

use futures_util::{StreamExt, stream::FuturesUnordered};
use indexmap::{IndexMap, IndexSet};
use nautilus_common::{
    clients::ExecutionClient,
    live::dst,
    messages::{ExecutionEvent, ExecutionReport, execution::GenerateFillReports},
};
use nautilus_core::UUID4;
use nautilus_model::{
    identifiers::{ClientId, ClientOrderId},
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
};

use super::{LiveNode, NodeState};
use crate::{
    execution::{
        client::{CollectedReport, LiveExecutionClient, ReportCollector},
        manager::{
            InstrumentAccountKey, OpenOrderReportCheck, PositionFillReportPreparation,
            PositionFillReportQuery, PositionReportCheck, SourcedOrderStatusReport,
            TargetedOrderQuery, TargetedOrderReportResult, collect_targeted_order_reports,
        },
    },
    runner::AsyncRunner,
};

const POSITION_FILLS_PER_CYCLE: usize = 64;

impl LiveNode {
    /// Runs due checks while serializing order and position reconciliation.
    pub(super) fn run_reconciliation_checks(
        &mut self,
        now: dst::time::Instant,
        intervals: ReconciliationCheckIntervals,
        state: &mut ReconciliationCheckState<'_>,
    ) {
        if !matches!(
            state.order_report_task,
            Some(OrderReportTask::Pending { .. })
        ) && reconciliation_check_due(now, *state.last_inflight_check, intervals.inflight)
        {
            if self.state() == NodeState::ShuttingDown {
                return;
            }

            let result = self.exec_manager.check_inflight_orders();
            self.process_reconciliation_events(&result.events);

            for cmd in result.queries {
                AsyncRunner::handle_exec_command(cmd);
            }

            *state.last_inflight_check = now;
        }

        let open_due = reconciliation_check_due(now, *state.last_open_check, intervals.open);
        let position_due =
            reconciliation_check_due(now, *state.last_position_check, intervals.position);

        if (open_due || position_due) && self.state() == NodeState::ShuttingDown {
            return;
        }

        if state.order_report_task.is_some() {
            if open_due {
                log::debug!("Open-order reconciliation already in progress");
                *state.last_open_check = now;
            }

            if position_due {
                log::debug!(
                    "Position reconciliation delayed: open-order reconciliation in progress"
                );
            }

            return;
        }

        if state.position_report_task.is_some() {
            if position_due {
                log::debug!("Position reconciliation already in progress");
                *state.last_position_check = now;
            }

            if open_due {
                log::debug!(
                    "Open-order reconciliation delayed: position reconciliation in progress"
                );
            }

            return;
        }

        if position_due && (!open_due || *state.last_position_check < *state.last_open_check) {
            *state.position_report_task = self.start_position_report_check();
            *state.last_position_check = now;
        } else if open_due {
            *state.order_report_task = self.start_open_order_report_check();
            *state.last_open_check = now;
        }
    }

    fn start_open_order_report_check(&mut self) -> Option<OrderReportTask> {
        if self.exec_clients.is_empty() {
            log::debug!("No execution clients to check orders consistency");
            return None;
        }

        let client_refs = exec_client_refs(&self.exec_clients);
        let check = self
            .exec_manager
            .prepare_open_order_report_check(UUID4::new(), &client_refs);
        let clients = self.exec_clients.clone();
        let deadline = dst::time::Instant::now() + self.config.timeout_reconciliation;

        let future = Box::pin(collect_report_before_deadline(
            deadline,
            request_open_order_reports(clients, check),
        ));
        Some(OrderReportTask::Open(future))
    }

    /// Starts targeted queries and retains their order IDs for cancellation.
    pub(super) fn start_targeted_order_report_check(
        &self,
        queries: Vec<TargetedOrderQuery>,
    ) -> TargetedOrderReportTask {
        let clients = self.exec_clients.clone();
        let query_delay = Duration::from_millis(u64::from(
            self.config.exec_engine.single_order_query_delay_ms,
        ));
        let planned_client_order_ids = queries
            .iter()
            .map(TargetedOrderQuery::client_order_id)
            .collect();
        let deadline = dst::time::Instant::now() + self.config.timeout_reconciliation;

        let carried_results = Rc::new(RefCell::new(Vec::new()));
        let results = carried_results.clone();

        TargetedOrderReportTask {
            future: Box::pin(async move {
                let remaining = deadline.saturating_duration_since(dst::time::Instant::now());

                match dst::time::timeout(
                    remaining,
                    collect_targeted_order_reports(
                        queries,
                        clients,
                        query_delay,
                        deadline,
                        results,
                    ),
                )
                .await
                {
                    Ok(true) => ReportTaskOutcome::Completed(()),
                    Ok(false) | Err(_) => ReportTaskOutcome::TimedOut,
                }
            }),
            planned_client_order_ids,
            carried_results,
        }
    }

    pub(super) fn apply_order_report_result(
        &mut self,
        result: OrderReportResult,
        is_shutting_down: bool,
    ) -> Option<OrderReportTask> {
        match result {
            OrderReportResult::Open(result) => {
                let client_refs = exec_client_refs(&self.exec_clients);
                let reconciliation = self.exec_manager.reconcile_open_order_reports(
                    &result.check,
                    result.reports,
                    &result.queried_clients,
                    &result.failed_clients,
                    &client_refs,
                );
                self.process_reconciliation_events(&reconciliation.events);

                if reconciliation.targeted_queries.is_empty() {
                    return None;
                }

                if is_shutting_down {
                    let planned_client_order_ids = reconciliation
                        .targeted_queries
                        .iter()
                        .map(TargetedOrderQuery::client_order_id)
                        .collect::<Vec<_>>();
                    self.exec_manager
                        .remove_targeted_order_queries(&planned_client_order_ids);
                    return None;
                }

                let task = self.start_targeted_order_report_check(reconciliation.targeted_queries);
                Some(OrderReportTask::Targeted(task))
            }
            OrderReportResult::Targeted {
                planned_client_order_ids,
                results,
            } => {
                self.exec_manager
                    .remove_targeted_order_queries(&planned_client_order_ids);
                self.handle_targeted_order_report_result(results);
                None
            }
        }
    }

    fn handle_targeted_order_report_result(&mut self, results: Vec<TargetedOrderReportResult>) {
        let client_refs = exec_client_refs(&self.exec_clients);
        let events = self
            .exec_manager
            .reconcile_targeted_order_reports(results, &client_refs);
        self.process_reconciliation_events(&events);
    }

    fn start_position_report_check(&self) -> Option<PositionReportTask> {
        if self.exec_clients.is_empty() {
            log::debug!("No execution clients to check positions consistency");
            return None;
        }

        let client_refs = exec_client_refs(&self.exec_clients);
        let check = self
            .exec_manager
            .prepare_position_report_check(UUID4::new(), &client_refs);
        let clients = self.exec_clients.clone();
        let deadline = dst::time::Instant::now() + self.config.timeout_reconciliation;

        Some(PositionReportTask {
            future: Box::pin(collect_report_before_deadline(deadline, async move {
                let result = request_position_reports(clients, check).await;
                PositionReportTaskResult::Positions(result)
            })),
        })
    }

    fn start_position_fill_report_check(
        &self,
        position_result: PositionReportResult,
        queries: Vec<PositionFillReportQuery>,
    ) -> PositionReportTask {
        let clients = self.exec_clients.clone();
        let deadline = dst::time::Instant::now() + self.config.timeout_reconciliation;

        PositionReportTask {
            future: Box::pin(collect_report_before_deadline(deadline, async move {
                let collection = request_position_fill_reports(clients, queries).await;

                PositionReportTaskResult::Fills {
                    position_result,
                    collection,
                }
            })),
        }
    }

    /// Plans authoritative fill queries for reported position discrepancies.
    pub(super) fn handle_position_report_result(
        &mut self,
        mut result: PositionReportResult,
    ) -> Option<PositionReportTask> {
        let client_refs = exec_client_refs(&self.exec_clients);
        let plan = self.exec_manager.plan_position_fill_reports(
            &mut result.check,
            &result.reports,
            &result.queried_clients,
            &result.failed_clients,
            &client_refs,
        );

        if plan.queries.is_empty() {
            if !plan.discrepancy_keys.is_empty() {
                log::debug!(
                    "Position discrepancies remain deferred because no authoritative fill query is currently safe"
                );
            }

            return None;
        }

        Some(self.start_position_fill_report_check(result, plan.queries))
    }

    /// Applies authoritative fills before considering synthetic reconciliation.
    pub(super) fn handle_position_fill_report_result(&mut self, result: PositionFillReportResult) {
        let PositionFillReportResult {
            mut position_result,
            reports,
        } = result;
        let mut venue_reports = IndexMap::new();
        for report in &position_result.reports {
            venue_reports
                .entry((report.instrument_id, report.account_id))
                .or_insert_with(Vec::new)
                .push(report.clone());
        }

        let mut fallback_keys = IndexSet::new();
        let mut dispatches = 0;

        for (key, reports) in reports {
            if !self
                .exec_manager
                .position_report_check_is_current(&position_result.check, &key)
            {
                log::debug!(
                    "Deferring position reconciliation for {}/{}: local activity occurred before fill reports were applied",
                    key.0,
                    key.1,
                );
                continue;
            }

            let mut expected_revision = self.exec_manager.position_activity_revision(&key);
            let key_venue_reports = venue_reports.get(&key).map_or_default(Vec::as_slice);
            let mut outcome = PositionFillOutcome::Skipped;

            let contained = self
                .exec_manager
                .position_fill_reports_contained_prefix(&reports);

            for report in reports.into_iter().skip(contained) {
                match self.apply_position_fill_report(
                    &key,
                    report,
                    key_venue_reports,
                    &mut expected_revision,
                    &mut dispatches,
                ) {
                    PositionFillOutcome::Skipped => {}
                    PositionFillOutcome::Applied => outcome = PositionFillOutcome::Applied,
                    PositionFillOutcome::Blocked => {
                        outcome = PositionFillOutcome::Blocked;
                        break;
                    }
                }
            }

            if self.exec_manager.position_activity_revision(&key) != expected_revision {
                outcome = PositionFillOutcome::Blocked;
            }

            match outcome {
                PositionFillOutcome::Skipped => {
                    fallback_keys.insert(key);
                }
                PositionFillOutcome::Applied => {
                    log::debug!(
                        "Deferring synthetic position reconciliation for {}/{} until the next fresh position report after applying authoritative fills",
                        key.0,
                        key.1,
                    );
                }
                PositionFillOutcome::Blocked => {}
            }
        }

        if fallback_keys.is_empty() {
            return;
        }

        position_result.retain_keys(&fallback_keys);

        let events = self.exec_manager.reconcile_position_reports_with_source(
            &position_result.check,
            position_result.reports,
            &position_result.queried_clients,
            &position_result.failed_clients,
            |(instrument_id, account_id)| {
                self.kernel
                    .exec_engine
                    .borrow()
                    .source_client_id_for_account(account_id, &instrument_id)
            },
        );

        self.process_reconciliation_events(&events);
    }

    fn apply_position_fill_report(
        &mut self,
        key: &InstrumentAccountKey,
        mut report: FillReport,
        venue_reports: &[PositionStatusReport],
        expected_revision: &mut u64,
        dispatches: &mut usize,
    ) -> PositionFillOutcome {
        if self.exec_manager.position_activity_revision(key) != *expected_revision {
            return PositionFillOutcome::Blocked;
        }

        if self.exec_manager.position_contains_fill_report(&report) {
            return PositionFillOutcome::Skipped;
        }

        if self.exec_manager.is_unapplied_fill_report_expired(&report) {
            log::warn!(
                "Ignoring fill {} for {}/{}: not applied within the position check threshold",
                report.trade_id,
                key.0,
                key.1,
            );
            return PositionFillOutcome::Skipped;
        }

        if *dispatches >= POSITION_FILLS_PER_CYCLE {
            log::warn!(
                "Deferring remaining authoritative fills after reaching the per-cycle dispatch limit"
            );
            return PositionFillOutcome::Blocked;
        }

        // Preparation can restore a purged order without changing the reported ID
        let cached_order_id = self.exec_manager.cached_position_fill_order_id(&report);
        match self
            .exec_manager
            .prepare_position_fill_report(&mut report, venue_reports)
        {
            _ if self.exec_manager.cached_position_fill_order_id(&report) != cached_order_id
                && self.exec_manager.position_contains_fill_report(&report) =>
            {
                return PositionFillOutcome::Skipped;
            }
            Ok(PositionFillReportPreparation::Ready) => {}
            Ok(PositionFillReportPreparation::InferredOverlap) => {
                log::debug!(
                    "Ignoring fill {} for {}/{} because its order contains an active inferred fill",
                    report.trade_id,
                    key.0,
                    key.1,
                );
                return PositionFillOutcome::Skipped;
            }
            Ok(PositionFillReportPreparation::SnapshotOverlap) => {
                log::debug!(
                    "Ignoring fill {} for {}/{} because a reconciled position already includes it",
                    report.trade_id,
                    key.0,
                    key.1,
                );
                return PositionFillOutcome::Skipped;
            }
            Ok(PositionFillReportPreparation::Unattributed) => {
                log::debug!(
                    "Ignoring unattributable hedge fill {} for {}/{} before synthetic fallback",
                    report.trade_id,
                    key.0,
                    key.1,
                );
                return PositionFillOutcome::Skipped;
            }
            Err(e) => {
                log::warn!(
                    "Deferring fill {} for {}/{}: {e}",
                    report.trade_id,
                    key.0,
                    key.1,
                );
                self.exec_manager.record_unapplied_fill_report(&report);
                return PositionFillOutcome::Blocked;
            }
        }

        if self.exec_manager.position_activity_revision(key) != *expected_revision {
            return PositionFillOutcome::Blocked;
        }

        self.process_exec_event(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
            report.clone(),
        ))));
        *dispatches += 1;
        let next_revision = expected_revision.saturating_add(1);
        if self.exec_manager.position_activity_revision(key) != next_revision
            || !self.exec_manager.position_contains_fill_report(&report)
        {
            log::warn!(
                "Deferring position reconciliation for {}/{}: authoritative fill {} was not applied exactly",
                key.0,
                key.1,
                report.trade_id,
            );
            self.exec_manager.record_unapplied_fill_report(&report);
            return PositionFillOutcome::Blocked;
        }

        *expected_revision = next_revision;
        PositionFillOutcome::Applied
    }

    /// Drops pending collections and reconciles accepted targeted results when dispatch is safe.
    pub(super) fn cancel_report_tasks(
        &mut self,
        order_report_task: Option<OrderReportTask>,
        position_report_task: &mut Option<PositionReportTask>,
        exec_events_queued: usize,
        reconcile_reports: bool,
    ) {
        let (planned_client_order_ids, mut carried_results, exec_events_remaining) =
            match order_report_task {
                Some(OrderReportTask::Targeted(mut task)) => {
                    let (ids, results) = task.take_results();
                    (ids, results, exec_events_queued)
                }
                Some(OrderReportTask::Pending {
                    result:
                        OrderReportResult::Targeted {
                            planned_client_order_ids,
                            results,
                        },
                    exec_events_remaining,
                }) => (planned_client_order_ids, results, exec_events_remaining),
                Some(OrderReportTask::Pending {
                    exec_events_remaining,
                    ..
                }) => (Vec::new(), Vec::new(), exec_events_remaining),
                _ => (Vec::new(), Vec::new(), 0),
            };

        drop(position_report_task.take());

        for client in &self.exec_clients {
            client.cancel_report_task();
        }

        self.exec_manager
            .remove_targeted_order_queries(&planned_client_order_ids);

        if !reconcile_reports {
            return;
        }

        if exec_events_remaining > 0 {
            log::warn!(
                "Skipping order reconciliation at shutdown with {exec_events_remaining} preceding execution events pending"
            );
            return;
        }

        carried_results.retain(TargetedOrderReportResult::has_report);
        self.handle_targeted_order_report_result(carried_results);
    }

    pub(super) async fn finish_report_tasks(
        clients: &[LiveExecutionClient],
        errors: &mut Vec<String>,
    ) {
        for client in clients {
            client.cancel_report_task();
        }

        let mut tasks = clients
            .iter()
            .map(|client| async move { (client.client_id(), client.join_report_task().await) })
            .collect::<FuturesUnordered<_>>();

        while let Some((client_id, result)) = tasks.next().await {
            if let Err(e) = result {
                errors.push(format!("{client_id} report collection: {e}"));
            }
        }
    }
}

fn exec_client_refs(clients: &[LiveExecutionClient]) -> Vec<&dyn ExecutionClient> {
    clients
        .iter()
        .map(|client| client as &dyn ExecutionClient)
        .collect()
}

async fn collect_report_before_deadline<T>(
    deadline: dst::time::Instant,
    collection: impl Future<Output = T>,
) -> ReportTaskOutcome<T> {
    let remaining = deadline.saturating_duration_since(dst::time::Instant::now());
    match dst::time::timeout(remaining, collection).await {
        Ok(result) if dst::time::Instant::now() < deadline => ReportTaskOutcome::Completed(result),
        Ok(_) | Err(_) => ReportTaskOutcome::TimedOut,
    }
}

async fn request_open_order_reports(
    clients: Vec<LiveExecutionClient>,
    check: OpenOrderReportCheck,
) -> OpenOrderReportCollection {
    let mut receipts = Vec::new();
    let mut queried_clients = IndexSet::new();
    let mut failed_clients = IndexSet::new();

    for client in clients {
        let client_id = client.client_id();
        queried_clients.insert(client_id);

        match client.collect_order_status_reports(&check.command).await {
            Ok(receipt) => receipts.push((client_id, receipt)),
            Err(e) => {
                failed_clients.insert(client_id);
                log::warn!("Failed to generate order status reports from {client_id}: {e}");
            }
        }
    }

    OpenOrderReportCollection {
        check,
        receipts,
        queried_clients,
        failed_clients,
    }
}

async fn request_position_reports(
    clients: Vec<LiveExecutionClient>,
    check: PositionReportCheck,
) -> PositionReportCollection {
    let mut receipts = Vec::new();

    for client in clients {
        let client_id = client.client_id();
        let receipt = client.collect_position_status_reports(&check.command).await;
        receipts.push((client_id, receipt));
    }

    PositionReportCollection { check, receipts }
}

/// Collects fill receipts without running their report-dependent continuations.
pub(super) async fn request_position_fill_reports(
    clients: Vec<LiveExecutionClient>,
    queries: Vec<PositionFillReportQuery>,
) -> PositionFillReportCollection {
    let mut collectors = IndexMap::new();
    let mut receipts = Vec::new();

    for query in queries {
        let receipt = async {
            let collector =
                ReportCollector::for_client(&mut collectors, &clients, query.client_id).await?;
            collector.fill_reports(query.command.clone()).await
        }
        .await;

        receipts.push((query, receipt));
    }

    PositionFillReportCollection { receipts }
}

fn fill_report_matches_query_scope(
    report: &FillReport,
    key: InstrumentAccountKey,
    command: &GenerateFillReports,
) -> bool {
    report.instrument_id == key.0
        && report.account_id == key.1
        && command.instrument_id == Some(key.0)
        && command
            .venue_order_id
            .is_none_or(|venue_order_id| report.venue_order_id == venue_order_id)
        && !report.last_qty.is_zero()
}

fn fill_report_in_query_window(report: &FillReport, command: &GenerateFillReports) -> bool {
    command.start.is_none_or(|start| report.ts_event >= start)
        && command.end.is_none_or(|end| report.ts_event <= end)
}

fn fill_reports_equivalent(left: &FillReport, right: &FillReport) -> bool {
    left.account_id == right.account_id
        && left.instrument_id == right.instrument_id
        && left.venue_order_id == right.venue_order_id
        && left.trade_id == right.trade_id
        && left.order_side == right.order_side
        && left.last_qty == right.last_qty
        && left.last_px == right.last_px
        && left.commission == right.commission
        && left.liquidity_side == right.liquidity_side
        && left.avg_px == right.avg_px
        && left.ts_event == right.ts_event
        && left.client_order_id == right.client_order_id
        && left.venue_position_id == right.venue_position_id
}

/// Checks whether an enabled interval has elapsed on the monotonic clock.
pub(super) fn reconciliation_check_due(
    now: dst::time::Instant,
    last: dst::time::Instant,
    interval: Duration,
) -> bool {
    interval > Duration::ZERO
        && now
            .checked_duration_since(last)
            .is_some_and(|elapsed| elapsed >= interval)
}

/// Polling intervals for inflight orders, open orders, and positions.
#[derive(Clone, Copy)]
pub(super) struct ReconciliationCheckIntervals {
    pub(super) inflight: Duration,
    pub(super) open: Duration,
    pub(super) position: Duration,
}

/// Last check instants and report tasks owned by the node loop.
pub(super) struct ReconciliationCheckState<'a> {
    pub(super) last_inflight_check: &'a mut dst::time::Instant,
    pub(super) last_open_check: &'a mut dst::time::Instant,
    pub(super) last_position_check: &'a mut dst::time::Instant,
    pub(super) order_report_task: &'a mut Option<OrderReportTask>,
    pub(super) position_report_task: &'a mut Option<PositionReportTask>,
}

/// Report completion or expiry of its collection deadline.
pub(super) enum ReportTaskOutcome<T> {
    Completed(T),
    TimedOut,
}

pub(super) type OpenOrderReportFuture =
    Pin<Box<dyn Future<Output = ReportTaskOutcome<OpenOrderReportCollection>>>>;

pub(super) enum OrderReportTask {
    Open(OpenOrderReportFuture),
    Targeted(TargetedOrderReportTask),
    Pending {
        result: OrderReportResult,
        exec_events_remaining: usize,
    },
}

impl OrderReportTask {
    pub(super) async fn collect(
        task: &mut Option<Self>,
        timeout: Duration,
    ) -> (Option<OrderReportResult>, dst::time::Instant) {
        match task {
            Some(Self::Open(future)) => {
                let outcome = future.as_mut().await;
                let maintenance_start = dst::time::Instant::now();

                let result = match outcome {
                    ReportTaskOutcome::Completed(collection) => {
                        let result = Box::new(collection.finish());
                        Some(OrderReportResult::Open(result))
                    }
                    ReportTaskOutcome::TimedOut => {
                        log::warn!("Open-order report collection expired after {timeout:?}");
                        None
                    }
                };

                (result, maintenance_start)
            }
            Some(Self::Targeted(task)) => {
                let outcome = task.future.as_mut().await;
                let maintenance_start = dst::time::Instant::now();
                let result = task.complete(&outcome, timeout);
                (Some(result), maintenance_start)
            }
            _ => std::future::pending().await,
        }
    }
}

pub(super) enum OrderReportResult {
    Open(Box<OpenOrderReportResult>),
    Targeted {
        planned_client_order_ids: Vec<ClientOrderId>,
        results: Vec<TargetedOrderReportResult>,
    },
}

/// Bulk order reports, client outcomes, and their preparation snapshot.
pub(super) struct OpenOrderReportResult {
    pub(super) check: OpenOrderReportCheck,
    pub(super) reports: Vec<SourcedOrderStatusReport>,
    pub(super) queried_clients: IndexSet<ClientId>,
    pub(super) failed_clients: IndexSet<ClientId>,
}

type TargetedOrderReportFuture = Pin<Box<dyn Future<Output = ReportTaskOutcome<()>>>>;

/// Pending targeted collection, accepted results, and order IDs to clear when the task ends.
pub(super) struct TargetedOrderReportTask {
    pub(super) future: TargetedOrderReportFuture,
    planned_client_order_ids: Vec<ClientOrderId>,
    carried_results: Rc<RefCell<Vec<TargetedOrderReportResult>>>,
}

impl TargetedOrderReportTask {
    pub(super) fn complete(
        &mut self,
        outcome: &ReportTaskOutcome<()>,
        timeout: Duration,
    ) -> OrderReportResult {
        let (planned_client_order_ids, mut results) = self.take_results();
        if matches!(outcome, ReportTaskOutcome::TimedOut) {
            results.retain(TargetedOrderReportResult::has_report);
            log::warn!("Targeted order report collection expired after {timeout:?}");
        }

        OrderReportResult::Targeted {
            planned_client_order_ids,
            results,
        }
    }

    fn take_results(&mut self) -> (Vec<ClientOrderId>, Vec<TargetedOrderReportResult>) {
        let planned_client_order_ids = std::mem::take(&mut self.planned_client_order_ids);
        let results = std::mem::take(&mut *self.carried_results.borrow_mut());
        (planned_client_order_ids, results)
    }
}

/// Bulk order receipts finalized only after the whole collection is accepted.
pub(super) struct OpenOrderReportCollection {
    check: OpenOrderReportCheck,
    receipts: Vec<(ClientId, CollectedReport<Vec<OrderStatusReport>>)>,
    queried_clients: IndexSet<ClientId>,
    failed_clients: IndexSet<ClientId>,
}

impl OpenOrderReportCollection {
    pub(super) fn finish(self) -> OpenOrderReportResult {
        let mut reports = Vec::new();
        let mut failed_clients = self.failed_clients;

        for (client_id, collected) in self.receipts {
            match collected.finish() {
                Ok(finalized) => reports.extend(
                    finalized
                        .into_iter()
                        .map(|report| SourcedOrderStatusReport { client_id, report }),
                ),
                Err(e) => {
                    failed_clients.insert(client_id);
                    log::warn!("Failed to generate order status reports from {client_id}: {e}");
                }
            }
        }

        OpenOrderReportResult {
            check: self.check,
            reports,
            queried_clients: self.queried_clients,
            failed_clients,
        }
    }
}

type PositionReportFuture =
    Pin<Box<dyn Future<Output = ReportTaskOutcome<PositionReportTaskResult>>>>;

/// Pending position reports or their subsequent authoritative fill queries.
pub(super) struct PositionReportTask {
    pub(super) future: PositionReportFuture,
}

/// Position reports, client outcomes, and their preparation snapshot.
pub(super) struct PositionReportResult {
    pub(super) check: PositionReportCheck,
    pub(super) reports: Vec<PositionStatusReport>,
    pub(super) queried_clients: IndexSet<ClientId>,
    pub(super) failed_clients: IndexSet<ClientId>,
}

impl PositionReportResult {
    fn retain_keys(&mut self, keys: &IndexSet<InstrumentAccountKey>) {
        self.check
            .client_coverage
            .retain(|key, _| keys.contains(key));
        self.check
            .activity_revisions
            .retain(|key, _| keys.contains(key));
        self.reports
            .retain(|report| keys.contains(&(report.instrument_id, report.account_id)));
    }
}

/// Completed position reports or subsequent authoritative fill reports.
pub(super) enum PositionReportTaskResult {
    Positions(PositionReportCollection),
    Fills {
        position_result: PositionReportResult,
        collection: PositionFillReportCollection,
    },
}

/// Authoritative fills and the position snapshot that prompted their queries.
///
/// Report keys have complete, consistent query results, including successful empty groups.
pub(super) struct PositionFillReportResult {
    pub(super) position_result: PositionReportResult,
    pub(super) reports: IndexMap<InstrumentAccountKey, Vec<FillReport>>,
}

enum PositionFillOutcome {
    Skipped,
    Applied,
    Blocked,
}

/// Position receipts retained until the complete snapshot is accepted.
pub(super) struct PositionReportCollection {
    check: PositionReportCheck,
    receipts: Vec<(
        ClientId,
        anyhow::Result<CollectedReport<Vec<PositionStatusReport>>>,
    )>,
}

impl PositionReportCollection {
    pub(super) fn finish(self) -> PositionReportResult {
        let mut reports = Vec::new();
        let mut queried_clients = IndexSet::new();
        let mut failed_clients = IndexSet::new();

        for (client_id, receipt) in self.receipts {
            queried_clients.insert(client_id);

            match receipt.and_then(CollectedReport::finish) {
                Ok(finalized) => reports.extend(finalized),
                Err(e) => {
                    failed_clients.insert(client_id);
                    log::warn!("Failed to generate position status reports from {client_id}: {e}");
                }
            }
        }

        PositionReportResult {
            check: self.check,
            reports,
            queried_clients,
            failed_clients,
        }
    }
}

/// Fill-query receipts finalized only after the whole stage is accepted.
pub(super) struct PositionFillReportCollection {
    receipts: Vec<(
        PositionFillReportQuery,
        anyhow::Result<CollectedReport<Vec<FillReport>>>,
    )>,
}

impl PositionFillReportCollection {
    pub(super) fn finish(self) -> IndexMap<InstrumentAccountKey, Vec<FillReport>> {
        let mut reports_by_key: IndexMap<InstrumentAccountKey, Option<Vec<FillReport>>> =
            IndexMap::new();

        for (query, receipt) in self.receipts {
            let collected = reports_by_key
                .entry(query.key)
                .or_insert_with(|| Some(Vec::new()));

            let command = query.command;

            match receipt.and_then(CollectedReport::finish) {
                Ok(reports)
                    if reports.iter().all(|report| {
                        fill_report_matches_query_scope(report, query.key, &command)
                    }) =>
                {
                    if let Some(collected) = collected {
                        collected.extend(
                            reports
                                .into_iter()
                                .filter(|report| fill_report_in_query_window(report, &command)),
                        );
                    }
                }
                Ok(_) => {
                    *collected = None;
                    log::warn!(
                        "Discarding fill reports for {}/{}: response contained an invalid report",
                        query.key.0,
                        query.key.1,
                    );
                }
                Err(e) => {
                    *collected = None;
                    log::warn!(
                        "Failed to generate fill reports from {} for {}/{}: {e}",
                        query.client_id,
                        query.key.0,
                        query.key.1,
                    );
                }
            }
        }

        let mut finalized = IndexMap::new();

        for (key, collected) in reports_by_key {
            let Some(collected) = collected else {
                continue;
            };

            let Some(reports) = deduplicate_fill_reports(collected) else {
                log::warn!(
                    "Discarding fill reports for {}/{}: response contained contradictory fills",
                    key.0,
                    key.1,
                );
                continue;
            };

            finalized.insert(key, reports);
        }

        finalized
    }
}

fn deduplicate_fill_reports(reports: Vec<FillReport>) -> Option<Vec<FillReport>> {
    let mut deduplicated = IndexMap::new();

    for report in reports {
        let fill_key = (report.account_id, report.instrument_id, report.trade_id);
        if let Some(existing) = deduplicated.get(&fill_key) {
            if !fill_reports_equivalent(existing, &report) {
                return None;
            }
        } else {
            deduplicated.insert(fill_key, report);
        }
    }

    let mut reports = deduplicated.into_values().collect::<Vec<_>>();
    reports.sort_by_key(|report| (report.ts_event, report.trade_id));
    Some(reports)
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use futures_util::FutureExt;
    use nautilus_common::{
        clients::ExecutionReportTask,
        messages::execution::{
            GenerateOrderStatusReports, GeneratePositionStatusReports, TradingCommand,
        },
        msgbus::{self, MessagingSwitchboard, TypedHandler, TypedIntoHandler},
    };
    use nautilus_core::{Params, UnixNanos};
    use nautilus_execution::{
        engine::{ExecutionEngine, stubs::StubExecutionClient},
        reconciliation::{RECONCILIATION_ORDER_TAG, create_inferred_fill_for_qty},
    };
    use nautilus_model::{
        accounts::AccountAny,
        enums::{
            LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce,
        },
        events::{
            OrderEventAny,
            order::{OrderEventType, spec::OrderUpdatedSpec},
        },
        identifiers::{
            AccountId, InstrumentId, PositionId, StrategyId, TradeId, Venue, VenueOrderId,
        },
        instruments::{
            Instrument, InstrumentAny,
            stubs::{crypto_perpetual_ethusdt, currency_pair_btcusdt},
        },
        orders::{
            Order, OrderTestBuilder,
            stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
        },
        position::PositionReplayEvent,
        reports::ExecutionMassStatus,
        types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
    };
    use proptest::prelude::*;
    use rstest::{fixture, rstest};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::{
        super::{
            LiveNodeConfig,
            tests::{
                advance_clock, insert_accepted_limit_order_in_node, position_fill_test_fixture,
                position_fill_test_fixture_with_threshold, venue_evidence_node_with_config,
            },
        },
        *,
    };
    use crate::{
        config::LiveExecutionEngineConfig,
        execution::{
            manager::{ReportClientCoverage, tests::node::history_fill_void},
            submission::SubmissionRecoveryPolicy,
        },
    };

    #[rstest]
    #[case::start(1_000, Some(1_000), Some(2_000), true)]
    #[case::end(2_000, Some(1_000), Some(2_000), true)]
    #[case::before(999, Some(1_000), Some(2_000), false)]
    #[case::after(2_001, Some(1_000), Some(2_000), false)]
    #[case::point(1_000, Some(1_000), Some(1_000), true)]
    #[case::inverted(1_500, Some(2_000), Some(1_000), false)]
    #[case::unbounded_zero(0, None, None, true)]
    #[case::unbounded_max(u64::MAX, None, None, true)]
    #[case::start_only(u64::MAX, Some(u64::MAX), None, true)]
    #[case::end_only(0, None, Some(0), true)]
    fn test_fill_report_window_boundaries(
        #[case] event: u64,
        #[case] start: Option<u64>,
        #[case] end: Option<u64>,
        #[case] expected: bool,
        mut fill_report: FillReport,
    ) {
        fill_report.ts_event = UnixNanos::from(event);

        let command = GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(fill_report.instrument_id),
            None,
            start.map(UnixNanos::from),
            end.map(UnixNanos::from),
            None,
            None,
            None,
        );

        assert_eq!(
            fill_report_in_query_window(&fill_report, &command),
            expected
        );
    }

    proptest! {
        #[rstest]
        fn prop_fill_report_window_contains_exactly_inclusive_interval(
            event in any::<u64>(),
            start in proptest::option::of(any::<u64>()),
            end in proptest::option::of(any::<u64>()),
        ) {
            let mut report = fill_report();
            report.ts_event = UnixNanos::from(event);
            let command = GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(report.instrument_id),
                None,
                start.map(UnixNanos::from),
                end.map(UnixNanos::from),
                None,
                None,
                None,
            );
            let interval = start.unwrap_or(0)..=end.unwrap_or(u64::MAX);

            prop_assert_eq!(fill_report_in_query_window(&report, &command), interval.contains(&event));
        }
    }

    #[fixture]
    fn fill_report() -> FillReport {
        FillReport::new(
            AccountId::from("TEST-001"),
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            VenueOrderId::from("V-1"),
            TradeId::from("T-1"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            Price::from("100.0"),
            Money::from("0.10 USDT"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1_500),
            UnixNanos::from(2_000),
            None,
        )
    }

    #[rstest]
    #[case::before(-1)]
    #[case::exact(0)]
    #[case::after(1)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_position_report_acceptance_strict_deadline(
        #[case] offset_ns: i64,
        #[values(false, true)] positions: bool,
        #[values(false, true)] worker: bool,
    ) {
        let mut node = LiveNode::build("PositionDeadline".to_string(), None).unwrap();
        node.config.timeout_reconciliation = Duration::from_secs(1);
        let state = PositionCollectionState::default();
        let release = Arc::new(tokio::sync::Notify::new());

        let client = PositionCollectionClient {
            client_id: ClientId::from("POSITION-DEADLINE"),
            state: state.clone(),
            worker,
            gate_at: 2,
            release: release.clone(),
        };

        node.exec_clients
            .push(LiveExecutionClient::new(Box::new(client)));

        if positions {
            node.exec_clients.push(LiveExecutionClient::new(Box::new(
                PositionCollectionClient {
                    state: state.clone(),
                    worker,
                    gate_at: 2,
                    release: release.clone(),
                    client_id: ClientId::from("POSITION-DEADLINE-2"),
                },
            )));
        }

        let deadline = dst::time::Instant::now() + node.config.timeout_reconciliation;

        let mut task = if positions {
            node.start_position_report_check().unwrap()
        } else {
            node.start_position_fill_report_check(
                empty_position_result(&node),
                vec![position_fill_query(), position_fill_query()],
            )
        };

        let expected_calls = 2;
        while state.started.load(Ordering::SeqCst) < expected_calls {
            assert!(task.future.as_mut().now_or_never().is_none());
            tokio::task::yield_now().await;
        }

        assert_eq!(state.snapshots.get(), 0);
        assert!(state.trades.borrow().is_empty());

        let boundary = if offset_ns < 0 {
            deadline.checked_sub(Duration::from_nanos(1)).unwrap()
        } else {
            deadline + Duration::from_nanos(offset_ns.unsigned_abs())
        };

        advance_position_clock(boundary.saturating_duration_since(dst::time::Instant::now())).await;
        assert_eq!(dst::time::Instant::now(), boundary);
        release.notify_one();
        let outcome = task.future.await;
        if offset_ns < 0 {
            let ReportTaskOutcome::Completed(collection) = outcome else {
                panic!("ready before deadline")
            };

            assert_eq!(state.snapshots.get(), 0);
            assert!(state.trades.borrow().is_empty());

            match collection {
                PositionReportTaskResult::Positions(collection) => {
                    let result = collection.finish();
                    assert_eq!(
                        result.reports,
                        vec![position_snapshot(), position_snapshot()]
                    );
                    assert_eq!(
                        result.queried_clients,
                        IndexSet::from([
                            ClientId::from("POSITION-DEADLINE"),
                            ClientId::from("POSITION-DEADLINE-2")
                        ])
                    );
                    assert!(result.failed_clients.is_empty());
                    assert_eq!(state.snapshots.get(), usize::from(worker));
                }
                PositionReportTaskResult::Fills { collection, .. } => {
                    let result = collection.finish();
                    let query = position_fill_query();
                    assert_eq!(
                        result,
                        IndexMap::from([(query.key, vec![position_trade()])])
                    );
                    assert_eq!(result.keys().copied().collect::<Vec<_>>(), vec![query.key]);
                    assert_eq!(
                        *state.commands.borrow(),
                        vec![query.command.clone(), query.command]
                    );
                    assert_eq!(
                        *state.trades.borrow(),
                        if worker {
                            vec![TradeId::from("T-DEADLINE")]
                        } else {
                            vec![]
                        }
                    );
                }
            }
        } else {
            assert!(matches!(outcome, ReportTaskOutcome::TimedOut));
            assert_eq!(state.snapshots.get(), 0);
            assert!(state.trades.borrow().is_empty());
        }

        let mut errors = Vec::new();
        LiveNode::finish_report_tasks(&node.exec_clients, &mut errors).await;
        assert!(errors.is_empty());
    }

    #[rstest]
    #[case::expired(false)]
    #[case::cancelled(true)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_position_report_acceptance_rejected_fill_retries_and_filters_replay(
        #[case] cancel: bool,
    ) {
        let mut node = LiveNode::build("PositionRetry".to_string(), None).unwrap();
        node.config.timeout_reconciliation = Duration::from_secs(1);
        let state = PositionCollectionState::default();
        let release = Arc::new(tokio::sync::Notify::new());
        node.exec_clients.push(LiveExecutionClient::new(Box::new(
            PositionCollectionClient {
                client_id: ClientId::from("POSITION-DEADLINE"),
                state: state.clone(),
                worker: true,
                gate_at: 2,
                release,
            },
        )));

        let queries = vec![position_fill_query(), position_fill_query()];
        let mut task = node.start_position_fill_report_check(
            empty_position_result(&node),
            vec![position_fill_query(), position_fill_query()],
        );

        while state.started.load(Ordering::SeqCst) < 2 {
            assert!(task.future.as_mut().now_or_never().is_none());
            tokio::task::yield_now().await;
        }

        if cancel {
            drop(task);
        } else {
            advance_position_clock(Duration::from_secs(1)).await;
            assert!(matches!(task.future.await, ReportTaskOutcome::TimedOut));
        }

        let mut errors = Vec::new();
        LiveNode::finish_report_tasks(&node.exec_clients, &mut errors).await;
        assert!(errors.is_empty());
        assert!(state.trades.borrow().is_empty());
        let retry = request_position_fill_reports(node.exec_clients.clone(), queries)
            .await
            .finish();
        assert_eq!(
            retry,
            IndexMap::from([(position_fill_query().key, vec![position_trade()])])
        );
        assert_eq!(*state.trades.borrow(), vec![TradeId::from("T-DEADLINE")]);
        let replay =
            request_position_fill_reports(node.exec_clients.clone(), vec![position_fill_query()])
                .await
                .finish();
        assert_eq!(
            replay,
            IndexMap::from([(position_fill_query().key, vec![])])
        );
        assert_eq!(
            replay.keys().copied().collect::<Vec<_>>(),
            vec![position_fill_query().key]
        );
        assert_eq!(state.started.load(Ordering::SeqCst), 5);
        assert_eq!(
            *state.commands.borrow(),
            vec![position_fill_query().command; 5]
        );
    }

    #[rstest]
    #[case::first(0)]
    #[case::last(1)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_position_report_acceptance_keeps_healthy_snapshot_after_finish_error(
        #[case] failed: usize,
    ) {
        let mut node = LiveNode::build("PositionFinishError".to_string(), None).unwrap();

        let states = [
            PositionCollectionState::default(),
            PositionCollectionState::default(),
        ];

        let ids = [
            ClientId::from("POSITION-DEADLINE"),
            ClientId::from("POSITION-DEADLINE-2"),
        ];

        states[failed].finish_error.set(true);

        for (state, client_id) in states.iter().zip(ids) {
            node.exec_clients.push(LiveExecutionClient::new(Box::new(
                PositionCollectionClient {
                    client_id,
                    state: state.clone(),
                    worker: true,
                    gate_at: 0,
                    release: Arc::new(tokio::sync::Notify::new()),
                },
            )));
        }

        let ReportTaskOutcome::Completed(PositionReportTaskResult::Positions(collection)) =
            node.start_position_report_check().unwrap().future.await
        else {
            panic!("collection completes")
        };

        let result = collection.finish();
        assert_eq!(result.reports, vec![position_snapshot()]);
        assert_eq!(result.queried_clients, IndexSet::from(ids));
        assert_eq!(result.failed_clients, IndexSet::from([ids[failed]]));
        assert_eq!(
            states
                .iter()
                .map(|state| state.snapshots.get())
                .collect::<Vec<_>>(),
            vec![1, 1]
        );
    }

    #[cfg_attr(
        all(feature = "simulation", madsim),
        expect(
            clippy::unused_async,
            reason = "the Tokio clock requires an awaitable advance operation"
        )
    )]
    async fn advance_position_clock(duration: Duration) {
        #[cfg(all(feature = "simulation", madsim))]
        madsim::time::advance(duration);
        #[cfg(not(all(feature = "simulation", madsim)))]
        tokio::time::advance(duration).await;
    }

    fn empty_position_result(node: &LiveNode) -> PositionReportResult {
        PositionReportResult {
            check: node
                .exec_manager
                .prepare_position_report_check(UUID4::new(), &[]),
            reports: vec![],
            queried_clients: IndexSet::new(),
            failed_clients: IndexSet::new(),
        }
    }

    fn position_fill_query() -> PositionFillReportQuery {
        let report = position_trade();

        PositionFillReportQuery {
            key: (report.instrument_id, report.account_id),
            client_id: ClientId::from("POSITION-DEADLINE"),
            command: GenerateFillReports::new(
                UUID4::from("00000000-0000-4000-8000-000000000001"),
                UnixNanos::from(100),
                Some(report.instrument_id),
                None,
                Some(UnixNanos::from(1)),
                Some(UnixNanos::from(100)),
                None,
                None,
                None,
            ),
        }
    }

    fn position_trade() -> FillReport {
        FillReport::new(
            AccountId::from("POSITION-DEADLINE-001"),
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            VenueOrderId::from("V-DEADLINE"),
            TradeId::from("T-DEADLINE"),
            OrderSide::Buy,
            Quantity::from("2.0"),
            Price::from("103.0"),
            Money::from("0.3 USDT"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(40),
            UnixNanos::from(50),
            Some(UUID4::from("00000000-0000-4000-8000-000000000002")),
        )
    }

    fn position_snapshot() -> PositionStatusReport {
        PositionStatusReport::new(
            AccountId::from("POSITION-DEADLINE-001"),
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            PositionSide::Long,
            Quantity::from("2.0"),
            UnixNanos::from(50),
            UnixNanos::from(60),
            Some(UUID4::from("00000000-0000-4000-8000-000000000003")),
            None,
            None,
        )
    }

    #[derive(Clone, Default)]
    struct PositionCollectionState {
        finish_error: Rc<Cell<bool>>,
        started: Arc<AtomicUsize>,
        snapshots: Rc<Cell<usize>>,
        trades: Rc<RefCell<Vec<TradeId>>>,
        commands: Rc<RefCell<Vec<GenerateFillReports>>>,
    }

    struct PositionCollectionClient {
        client_id: ClientId,
        state: PositionCollectionState,
        worker: bool,
        gate_at: usize,
        release: Arc<tokio::sync::Notify>,
    }

    impl PositionCollectionClient {
        fn collection<T: Send + 'static>(
            &self,
            value: T,
        ) -> impl Future<Output = anyhow::Result<T>> + Send + 'static {
            let started = self.state.started.clone();
            let gate_at = self.gate_at;
            let release = self.release.clone();

            async move {
                let count = started.fetch_add(1, Ordering::SeqCst) + 1;
                if count == gate_at {
                    release.notified().await;
                }

                Ok(value)
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl ExecutionClient for PositionCollectionClient {
        fn is_connected(&self) -> bool {
            true
        }

        fn client_id(&self) -> ClientId {
            self.client_id
        }

        fn account_id(&self) -> AccountId {
            AccountId::from("POSITION-DEADLINE-001")
        }

        fn venue(&self) -> Venue {
            position_trade().instrument_id.venue
        }

        fn oms_type(&self) -> OmsType {
            OmsType::Hedging
        }

        fn get_account(&self) -> Option<AccountAny> {
            None
        }

        fn start(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn generate_account_state(
            &self,
            _: Vec<AccountBalance>,
            _: Vec<MarginBalance>,
            _: bool,
            _: UnixNanos,
            _: Option<Params>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn generate_position_status_reports_task(
            &self,
            _: &GeneratePositionStatusReports,
        ) -> Option<ExecutionReportTask<Vec<PositionStatusReport>>> {
            (self.worker && self.state.started.load(Ordering::SeqCst) + 1 != self.gate_at).then(
                || {
                    let snapshots = self.state.snapshots.clone();
                    let finish_error = self.state.finish_error.clone();

                    ExecutionReportTask::new(
                        self.collection(vec![position_snapshot()]),
                        move |reports| {
                            snapshots.set(snapshots.get() + 1);
                            anyhow::ensure!(!finish_error.get(), "position finalization failed");
                            Ok(reports)
                        },
                    )
                },
            )
        }

        async fn generate_position_status_reports(
            &self,
            _: &GeneratePositionStatusReports,
        ) -> anyhow::Result<Vec<PositionStatusReport>> {
            self.collection(vec![position_snapshot()]).await
        }

        fn generate_fill_reports_task(
            &self,
            cmd: &GenerateFillReports,
        ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
            (self.worker && self.state.started.load(Ordering::SeqCst) + 1 != self.gate_at).then(
                || {
                    self.state.commands.borrow_mut().push(cmd.clone());
                    let trades = self.state.trades.clone();

                    ExecutionReportTask::new(
                        self.collection(vec![position_trade()]),
                        move |mut reports| {
                            reports.retain(|report| {
                                let mut trades = trades.borrow_mut();
                                if trades.contains(&report.trade_id) {
                                    false
                                } else {
                                    trades.push(report.trade_id);
                                    true
                                }
                            });

                            Ok(reports)
                        },
                    )
                },
            )
        }

        async fn generate_fill_reports(
            &self,
            cmd: GenerateFillReports,
        ) -> anyhow::Result<Vec<FillReport>> {
            self.state.commands.borrow_mut().push(cmd);
            self.collection(vec![position_trade()]).await
        }
    }

    #[derive(Debug)]
    enum FillReportClientOutcome {
        Reports(Vec<FillReport>),
        Failure,
    }

    #[derive(Debug)]
    struct FillReportClient {
        client_id: ClientId,
        account_id: AccountId,
        venue: Venue,
        outcome: FillReportClientOutcome,
        commands: Rc<RefCell<Vec<GenerateFillReports>>>,
    }

    #[async_trait::async_trait(?Send)]
    impl ExecutionClient for FillReportClient {
        fn is_connected(&self) -> bool {
            true
        }

        fn client_id(&self) -> ClientId {
            self.client_id
        }

        fn account_id(&self) -> AccountId {
            self.account_id
        }

        fn venue(&self) -> Venue {
            self.venue
        }

        fn oms_type(&self) -> OmsType {
            OmsType::Netting
        }

        fn get_account(&self) -> Option<AccountAny> {
            None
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

        async fn generate_order_status_reports(
            &self,
            _cmd: &GenerateOrderStatusReports,
        ) -> anyhow::Result<Vec<OrderStatusReport>> {
            match self.outcome {
                FillReportClientOutcome::Failure => anyhow::bail!("order reports unavailable"),
                FillReportClientOutcome::Reports(_) => Ok(Vec::new()),
            }
        }

        async fn generate_position_status_reports(
            &self,
            _cmd: &GeneratePositionStatusReports,
        ) -> anyhow::Result<Vec<PositionStatusReport>> {
            match self.outcome {
                FillReportClientOutcome::Failure => anyhow::bail!("position reports unavailable"),
                FillReportClientOutcome::Reports(_) => Ok(Vec::new()),
            }
        }

        async fn generate_fill_reports(
            &self,
            cmd: GenerateFillReports,
        ) -> anyhow::Result<Vec<FillReport>> {
            self.commands.borrow_mut().push(cmd);

            match &self.outcome {
                FillReportClientOutcome::Reports(reports) => Ok(reports.clone()),
                FillReportClientOutcome::Failure => anyhow::bail!("fill reports unavailable"),
            }
        }
    }

    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_reconciliation_check_due_uses_monotonic_elapsed_time() {
        let last = dst::time::Instant::now();
        let interval = Duration::from_millis(100);

        assert!(!reconciliation_check_due(last, last, Duration::ZERO));
        assert!(!reconciliation_check_due(last, last, interval));

        advance_clock(Duration::from_millis(99)).await;
        let before_interval = dst::time::Instant::now();
        assert!(!reconciliation_check_due(before_interval, last, interval));

        advance_clock(Duration::from_millis(1)).await;
        let at_interval = dst::time::Instant::now();
        assert!(reconciliation_check_due(at_interval, last, interval));

        assert!(!reconciliation_check_due(last, at_interval, interval));
    }

    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_run_reconciliation_checks_does_not_publish_open_order_queries() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                open_check_interval_secs: Some(1.0),
                position_check_interval_secs: Some(1.0),
                max_single_order_queries_per_cycle: 5,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node =
            LiveNode::build("ReconciliationFallbackNode".to_string(), Some(config)).unwrap();
        let client_id = ClientId::from("TEST-QUERY");
        let account_id = AccountId::from("TEST-QUERY-001");

        let trading_commands = Rc::new(RefCell::new(Vec::new()));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from({
                let trading_commands = trading_commands.clone();
                move |command: TradingCommand| {
                    trading_commands.borrow_mut().push(command);
                }
            }),
        );

        let venue_order_id = VenueOrderId::from("V-NODE-QUERY-001");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let client_order_id = ClientOrderId::from("O-NODE-QUERY-001");

        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        insert_accepted_limit_order_in_node(
            &node,
            account_id,
            client_id,
            instrument_id,
            client_order_id,
            venue_order_id,
        );

        let last = dst::time::Instant::now();
        advance_clock(Duration::from_nanos(1)).await;
        let now = dst::time::Instant::now();
        let mut last_inflight_check = last;
        let mut last_open_check = last;
        let mut last_position_check = last;
        let mut order_report_task = None;
        let mut position_report_task = None;

        node.run_reconciliation_checks(
            now,
            ReconciliationCheckIntervals {
                inflight: Duration::ZERO,
                open: Duration::from_nanos(1),
                position: Duration::ZERO,
            },
            &mut ReconciliationCheckState {
                last_inflight_check: &mut last_inflight_check,
                last_open_check: &mut last_open_check,
                last_position_check: &mut last_position_check,
                order_report_task: &mut order_report_task,
                position_report_task: &mut position_report_task,
            },
        );

        let commands = trading_commands.borrow();

        assert!(commands.is_empty());
        assert!(order_report_task.is_none());
        assert!(position_report_task.is_none());

        ExecutionEngine::register_msgbus_handlers(&node.kernel.exec_engine);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recurring_report_failure_preserves_client_coverage(
        #[values(false, true)] positions: bool,
        #[values(false, true)] failure_first: bool,
    ) {
        let mut node = LiveNode::build("ReportFailureNode".to_string(), None).unwrap();
        let failed_id = ClientId::from("FAILED");
        let healthy_id = ClientId::from("HEALTHY");

        for (client_id, outcome) in [
            (failed_id, FillReportClientOutcome::Failure),
            (healthy_id, FillReportClientOutcome::Reports(Vec::new())),
        ] {
            node.exec_clients
                .push(LiveExecutionClient::new(Box::new(FillReportClient {
                    client_id,
                    account_id: AccountId::from("TEST-001"),
                    venue: Venue::from("BINANCE"),
                    outcome,
                    commands: Rc::new(RefCell::new(Vec::new())),
                })));
        }

        if !failure_first {
            node.exec_clients.reverse();
        }

        let last = dst::time::Instant::now();
        let now = last + Duration::from_secs(1);
        let mut last_inflight = last;
        let mut last_open = last;
        let mut last_position = last;
        let mut order_report_task = None;
        let mut position_task = None;

        node.run_reconciliation_checks(
            now,
            ReconciliationCheckIntervals {
                inflight: Duration::ZERO,
                open: if positions {
                    Duration::ZERO
                } else {
                    Duration::from_secs(1)
                },
                position: if positions {
                    Duration::from_secs(1)
                } else {
                    Duration::ZERO
                },
            },
            &mut ReconciliationCheckState {
                last_inflight_check: &mut last_inflight,
                last_open_check: &mut last_open,
                last_position_check: &mut last_position,
                order_report_task: &mut order_report_task,
                position_report_task: &mut position_task,
            },
        );

        let (queried_clients, failed_clients) = if positions {
            let ReportTaskOutcome::Completed(PositionReportTaskResult::Positions(result)) =
                position_task.unwrap().future.await
            else {
                panic!("position collection should complete despite one client failure");
            };

            let result = result.finish();
            assert!(result.reports.is_empty());
            assert!(order_report_task.is_none());
            (result.queried_clients, result.failed_clients)
        } else {
            let Some(OrderReportTask::Open(future)) = order_report_task else {
                panic!("expected an open-order task");
            };

            let ReportTaskOutcome::Completed(result) = future.await else {
                panic!("order collection should complete despite one client failure");
            };

            let result = result.finish();

            assert!(result.reports.is_empty());
            assert!(position_task.is_none());
            (result.queried_clients, result.failed_clients)
        };

        assert_eq!(queried_clients, IndexSet::from([failed_id, healthy_id]));
        assert_eq!(failed_clients, IndexSet::from([failed_id]));
    }

    #[rstest]
    #[case::inflight(true, false)]
    #[case::open(false, false)]
    #[case::positions(false, true)]
    #[tokio::test]
    async fn test_reconciliation_shutdown_preserves_pending_checks(
        #[case] inflight: bool,
        #[case] positions: bool,
    ) {
        let mut node = LiveNode::build("ShutdownChecksNode".to_string(), None).unwrap();
        node.handle.set_shutting_down();
        let last = dst::time::Instant::now();
        let now = last + Duration::from_secs(1);
        let mut last_inflight = last;
        let mut last_open = last;
        let mut last_position = last;
        let mut order_report_task = None;
        let mut position_task = None;

        node.run_reconciliation_checks(
            now,
            ReconciliationCheckIntervals {
                inflight: if inflight {
                    Duration::from_secs(1)
                } else {
                    Duration::ZERO
                },
                open: if !inflight && !positions {
                    Duration::from_secs(1)
                } else {
                    Duration::ZERO
                },
                position: if positions {
                    Duration::from_secs(1)
                } else {
                    Duration::ZERO
                },
            },
            &mut ReconciliationCheckState {
                last_inflight_check: &mut last_inflight,
                last_open_check: &mut last_open,
                last_position_check: &mut last_position,
                order_report_task: &mut order_report_task,
                position_report_task: &mut position_task,
            },
        );

        assert_eq!(
            (last_inflight, last_open, last_position),
            (last, last, last)
        );
        assert!(order_report_task.is_none());
        assert!(position_task.is_none());
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_reconciliation_defers_inflight_timeout_until_execution_prefix_dispatches() {
        let config = LiveExecutionEngineConfig {
            inflight_check_threshold_ms: 0,
            inflight_check_retries: 1,
            submission_recovery_policy: SubmissionRecoveryPolicy::ResolveLocally,
            ..Default::default()
        };

        let (mut node, order, _) = venue_evidence_node_with_config(config, OrderType::Limit, true);
        let id = order.client_order_id();
        let last = dst::time::Instant::now();
        let mut last_inflight = last;
        let mut last_open = last;
        let mut last_position = last;

        let result = OrderReportResult::Targeted {
            planned_client_order_ids: Vec::new(),
            results: Vec::new(),
        };

        let mut order_report_task = Some(OrderReportTask::Pending {
            result,
            exec_events_remaining: 1,
        });

        let mut position_report_task = None;
        advance_clock(Duration::from_millis(1)).await;

        node.run_reconciliation_checks(
            dst::time::Instant::now(),
            ReconciliationCheckIntervals {
                inflight: Duration::from_millis(1),
                open: Duration::ZERO,
                position: Duration::ZERO,
            },
            &mut ReconciliationCheckState {
                last_inflight_check: &mut last_inflight,
                last_open_check: &mut last_open,
                last_position_check: &mut last_position,
                order_report_task: &mut order_report_task,
                position_report_task: &mut position_report_task,
            },
        );

        let acceptance = TestOrderEventStubs::accepted(
            &order,
            AccountId::from("TEST-001"),
            VenueOrderId::from("V-VENUE-EVIDENCE"),
        );
        node.process_exec_event(ExecutionEvent::Order(acceptance));

        let order = node.kernel.cache.borrow().order_owned(&id).unwrap();
        let events = order
            .events()
            .into_iter()
            .map(OrderEventAny::event_type)
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                OrderEventType::Initialized,
                OrderEventType::Submitted,
                OrderEventType::Accepted,
            ],
        );
    }

    async fn collect_position_fills(
        query: PositionFillReportQuery,
        outcome: FillReportClientOutcome,
    ) -> IndexMap<InstrumentAccountKey, Vec<FillReport>> {
        let commands = Rc::new(RefCell::new(Vec::new()));

        let client = LiveExecutionClient::new(Box::new(FillReportClient {
            client_id: query.client_id,
            account_id: query.key.1,
            venue: query.key.0.venue,
            outcome,
            commands: commands.clone(),
        }));

        let command = query.command.clone();
        let result = request_position_fill_reports(vec![client], vec![query])
            .await
            .finish();

        assert_eq!(*commands.borrow(), [command]);
        result
    }

    #[rstest]
    #[tokio::test]
    async fn test_request_position_fill_reports_keeps_failed_query_unsuccessful(
        position_fill_report_and_query: (FillReport, PositionFillReportQuery),
    ) {
        let (_, query) = position_fill_report_and_query;
        let result = collect_position_fills(query, FillReportClientOutcome::Failure).await;
        assert!(result.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_request_position_fill_reports_accepts_scoped_response(
        position_fill_report_and_query: (FillReport, PositionFillReportQuery),
    ) {
        let (mut report_b, query) = position_fill_report_and_query;
        let key = query.key;
        report_b.trade_id = TradeId::from("T-POSITION-FILLS-B");
        let mut report_a = report_b.clone();
        report_a.trade_id = TradeId::from("T-POSITION-FILLS-A");
        let mut report_c = report_b.clone();
        report_c.trade_id = TradeId::from("T-POSITION-FILLS-C");
        report_c.ts_event = UnixNanos::from(1_250);

        let outcome = FillReportClientOutcome::Reports(vec![
            report_b.clone(),
            report_c.clone(),
            report_a.clone(),
        ]);
        let result = collect_position_fills(query, outcome).await;

        assert_eq!(
            result,
            IndexMap::from([(key, vec![report_c, report_a, report_b])])
        );
    }

    #[rstest]
    #[case::account("OTHER-001", "ETHUSDT-PERP.BINANCE", "1.0")]
    #[case::instrument("POSITION-FILLS-001", "BTCUSDT-PERP.BINANCE", "1.0")]
    #[case::zero_quantity("POSITION-FILLS-001", "ETHUSDT-PERP.BINANCE", "0.0")]
    #[tokio::test]
    async fn test_request_position_fill_reports_rejects_out_of_scope_response(
        #[case] report_account: &str,
        #[case] report_instrument: &str,
        #[case] quantity: &str,
        position_fill_report_and_query: (FillReport, PositionFillReportQuery),
    ) {
        let (mut report, query) = position_fill_report_and_query;
        report.account_id = AccountId::from(report_account);
        report.instrument_id = InstrumentId::from(report_instrument);
        report.last_qty = Quantity::from(quantity);
        let result =
            collect_position_fills(query, FillReportClientOutcome::Reports(vec![report])).await;
        assert!(result.is_empty());
    }

    #[rstest]
    #[case(999)]
    #[case(2_001)]
    #[tokio::test]
    async fn test_request_position_fill_reports_filters_time_window_superset(
        #[case] ts_event: u64,
        position_fill_report_and_query: (FillReport, PositionFillReportQuery),
    ) {
        let (mut report, query) = position_fill_report_and_query;
        let key = query.key;
        report.ts_event = UnixNanos::from(ts_event);
        let result =
            collect_position_fills(query, FillReportClientOutcome::Reports(vec![report])).await;
        assert_eq!(result, IndexMap::from([(key, Vec::new())]));
    }

    #[rstest]
    #[case::query_error(false)]
    #[case::missing_client(true)]
    #[tokio::test]
    async fn test_position_fill_collection_discards_partial_failure(
        #[case] missing_client: bool,
        #[values(false, true)] failure_first: bool,
        position_fill_report_and_query: (FillReport, PositionFillReportQuery),
    ) {
        let (report, query) = position_fill_report_and_query;
        let failed_client_id = ClientId::from("FAILED-FILLS");
        let healthy_key = (report.instrument_id, AccountId::from("HEALTHY-001"));
        let mut healthy_report = report.clone();
        healthy_report.account_id = healthy_key.1;
        let healthy_client_id = ClientId::from("HEALTHY-FILLS");
        let empty_key = (report.instrument_id, AccountId::from("EMPTY-001"));
        let empty_client_id = ClientId::from("EMPTY-FILLS");
        let mut clients = vec![
            LiveExecutionClient::new(Box::new(FillReportClient {
                client_id: query.client_id,
                account_id: query.key.1,
                venue: query.key.0.venue,
                outcome: FillReportClientOutcome::Reports(vec![report]),
                commands: Rc::new(RefCell::new(Vec::new())),
            })),
            LiveExecutionClient::new(Box::new(FillReportClient {
                client_id: healthy_client_id,
                account_id: healthy_key.1,
                venue: healthy_key.0.venue,
                outcome: FillReportClientOutcome::Reports(vec![healthy_report.clone()]),
                commands: Rc::new(RefCell::new(Vec::new())),
            })),
            LiveExecutionClient::new(Box::new(FillReportClient {
                client_id: empty_client_id,
                account_id: empty_key.1,
                venue: empty_key.0.venue,
                outcome: FillReportClientOutcome::Reports(Vec::new()),
                commands: Rc::new(RefCell::new(Vec::new())),
            })),
        ];

        if !missing_client {
            clients.push(LiveExecutionClient::new(Box::new(FillReportClient {
                client_id: failed_client_id,
                account_id: query.key.1,
                venue: query.key.0.venue,
                outcome: FillReportClientOutcome::Failure,
                commands: Rc::new(RefCell::new(Vec::new())),
            })));
        }

        let failed_query = PositionFillReportQuery {
            client_id: failed_client_id,
            key: query.key,
            command: query.command.clone(),
        };

        let healthy_query = PositionFillReportQuery {
            key: healthy_key,
            client_id: healthy_client_id,
            command: query.command.clone(),
        };

        let empty_query = PositionFillReportQuery {
            key: empty_key,
            client_id: empty_client_id,
            command: query.command.clone(),
        };

        let mut queries = vec![query, failed_query];
        if failure_first {
            queries.reverse();
        }

        queries.insert(0, empty_query);
        queries.push(healthy_query);

        let result = request_position_fill_reports(clients, queries)
            .await
            .finish();

        assert_eq!(
            result.keys().copied().collect::<Vec<_>>(),
            vec![empty_key, healthy_key]
        );
        assert_eq!(
            result,
            IndexMap::from([(empty_key, Vec::new()), (healthy_key, vec![healthy_report])])
        );
    }

    #[rstest]
    #[case::same_economics("metadata", true)]
    #[case::venue_order("venue_order", false)]
    #[case::side("side", false)]
    #[case::quantity("quantity", false)]
    #[case::price("price", false)]
    #[case::commission("commission", false)]
    #[case::liquidity("liquidity", false)]
    #[case::average("average", false)]
    #[case::event_time("event_time", false)]
    #[case::client_order("client_order", false)]
    #[case::position("position", false)]
    #[tokio::test]
    async fn test_position_fill_collection_validates_duplicate_economics(
        #[case] changed: &str,
        #[case] accepted: bool,
        position_fill_report_and_query: (FillReport, PositionFillReportQuery),
    ) {
        let (report, query) = position_fill_report_and_query;
        let mut duplicate = report.clone();

        match changed {
            "metadata" => {
                duplicate.report_id = UUID4::new();
                duplicate.ts_init = UnixNanos::from(3_000);
            }
            "venue_order" => duplicate.venue_order_id = VenueOrderId::from("OTHER-ORDER"),
            "side" => duplicate.order_side = OrderSide::Sell,
            "quantity" => duplicate.last_qty = Quantity::from("2.0"),
            "price" => duplicate.last_px = Price::from("101.0"),
            "commission" => duplicate.commission = Money::from("0.25 USDT"),
            "liquidity" => duplicate.liquidity_side = LiquiditySide::Maker,
            "average" => duplicate.avg_px = Some(dec!(100.5)),
            "event_time" => duplicate.ts_event = UnixNanos::from(1_501),
            "client_order" => duplicate.client_order_id = None,
            "position" => duplicate.venue_position_id = Some(PositionId::from("OTHER-POSITION")),
            _ => unreachable!(),
        }

        let key = query.key;

        let outcome = FillReportClientOutcome::Reports(vec![report.clone(), duplicate]);
        let result = collect_position_fills(query, outcome).await;

        if accepted {
            assert_eq!(result, IndexMap::from([(key, vec![report])]));
        } else {
            assert!(result.is_empty());
        }
    }

    #[fixture]
    fn position_fill_report_and_query() -> (FillReport, PositionFillReportQuery) {
        let account_id = AccountId::from("POSITION-FILLS-001");
        let instrument_id = crypto_perpetual_ethusdt().id();

        let report = FillReport::new(
            account_id,
            instrument_id,
            VenueOrderId::from("V-POSITION-FILLS"),
            TradeId::from("T-POSITION-FILLS"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            Price::from("100.0"),
            Money::from("0.10 USDT"),
            LiquiditySide::Taker,
            Some(ClientOrderId::from("O-POSITION-FILLS")),
            None,
            UnixNanos::from(1_500),
            UnixNanos::from(2_000),
            None,
        );

        let query = PositionFillReportQuery {
            key: (instrument_id, account_id),
            client_id: ClientId::from("POSITION-FILLS"),
            command: GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::from(2_000),
                Some(instrument_id),
                None,
                Some(UnixNanos::from(1_000)),
                Some(UnixNanos::from(2_000)),
                None,
                None,
                None,
            ),
        };

        (report, query)
    }

    #[rstest]
    #[case::failed_query(false)]
    #[case::local_activity(true)]
    fn test_position_fallback_preserves_deferred_venue_only_retries(#[case] local_activity: bool) {
        let (mut node, report, _) =
            position_fill_test_fixture("PositionRetryRetentionNode", Quantity::from("1.0"));
        let active_key = (report.instrument_id, report.account_id);
        let deferred_key = (report.instrument_id, AccountId::from("SECOND-001"));
        let deferred_reports = vec![
            PositionStatusReport::new(
                deferred_key.1,
                deferred_key.0,
                PositionSide::Long,
                Quantity::from("2.0"),
                UnixNanos::from(1_000),
                UnixNanos::from(1_000),
                None,
                None,
                Some(dec!(100.0)),
            ),
            PositionStatusReport::new(
                deferred_key.1,
                deferred_key.0,
                PositionSide::Short,
                Quantity::from("1.0"),
                UnixNanos::from(1_000),
                UnixNanos::from(1_000),
                None,
                None,
                Some(dec!(100.0)),
            ),
        ];
        let mut check = node
            .exec_manager
            .prepare_position_report_check(UUID4::new(), &[]);
        check.client_coverage.clear();
        let events = node.exec_manager.reconcile_position_reports(
            &check,
            deferred_reports.clone(),
            &IndexSet::new(),
            &IndexSet::new(),
        );
        assert!(events.is_empty());
        assert_eq!(
            node.exec_manager.position_recon_retry_count(&deferred_key),
            1
        );

        let mut position_result = position_report_result(&node, report);
        position_result.reports.extend(deferred_reports);
        position_result.check.client_coverage.insert(
            deferred_key,
            ReportClientCoverage::Resolved(IndexSet::from([ClientId::from("SECOND")])),
        );
        position_result
            .check
            .activity_revisions
            .insert(deferred_key, 0);
        position_result
            .queried_clients
            .insert(ClientId::from("SECOND"));
        let mut reports = IndexMap::from([(active_key, Vec::new())]);
        if local_activity {
            reports.insert(deferred_key, Vec::new());
            node.exec_manager
                .record_position_activity(deferred_key.0, deferred_key.1);
        }

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports,
        });

        assert_eq!(
            node.exec_manager.position_recon_retry_count(&deferred_key),
            1
        );

        {
            let cache = node.kernel.cache.borrow();
            let positions =
                cache.positions_open(None, Some(&active_key.0), None, Some(&active_key.1), None);
            assert_eq!(
                positions
                    .iter()
                    .map(|position| position.quantity)
                    .collect::<Vec<_>>(),
                vec![Quantity::from("1.0"), Quantity::from("1.0")],
            );
            assert_eq!(
                cache
                    .positions_open(
                        None,
                        Some(&deferred_key.0),
                        None,
                        Some(&deferred_key.1),
                        None,
                    )
                    .len(),
                0
            );
        }

        let mut fresh_check = node
            .exec_manager
            .prepare_position_report_check(UUID4::new(), &[]);
        node.exec_manager.plan_position_fill_reports(
            &mut fresh_check,
            &[],
            &IndexSet::new(),
            &IndexSet::new(),
            &[],
        );

        assert_eq!(
            node.exec_manager.position_recon_retry_count(&deferred_key),
            0
        );
    }

    #[rstest]
    fn test_position_fill_report_result_applies_authoritative_fill_without_synthetic_order() {
        let (mut node, venue_report, fill_report) =
            position_fill_test_fixture("AuthoritativePositionFillNode", Quantity::from("1.0"));
        let key = (venue_report.instrument_id, venue_report.account_id);
        let revision = node.exec_manager.position_activity_revision(&key);
        let position_result = position_report_result(&node, venue_report);

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![fill_report.clone()])]),
        });

        let cache = node.kernel.cache.borrow();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(
            positions
                .iter()
                .map(|position| position.quantity)
                .sum::<Quantity>(),
            Quantity::from("2.0")
        );
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            1
        );
        drop(positions);
        drop(cache);
        assert!(
            node.exec_manager
                .position_contains_fill_report(&fill_report)
        );
        assert_eq!(
            node.exec_manager.position_activity_revision(&key),
            revision + 1
        );
    }

    #[rstest]
    fn test_position_fill_report_intermediate_price_does_not_block_next_fill() {
        let (mut node, venue_report, next) =
            position_fill_test_fixture("PositionRestatedNode", Quantity::from("1.0"));
        let key = (next.instrument_id, next.account_id);
        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&next.client_order_id.unwrap())
            .unwrap();

        let OrderEventAny::Filled(mut fill) = order.last_event().clone() else {
            unreachable!();
        };

        let mut historical = next.clone();
        historical.trade_id = fill.trade_id;
        historical.last_px = Price::from("99.0");

        for price in [historical.last_px, Price::from("98.0")] {
            fill.event_id = UUID4::new();
            fill.last_px = price;
            node.process_reconciliation_events(&[OrderEventAny::Filled(fill.clone())]);
        }

        let revision = node.exec_manager.position_activity_revision(&key);
        let quantity =
            position_quantity_after_check(&mut node, &venue_report, &[historical, next.clone()]);

        assert_eq!(quantity, Quantity::from("2.0"));
        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order_ref(&next.client_order_id.unwrap())
                .unwrap()
                .avg_px(),
            Some(dec!(99.0))
        );
        assert!(node.exec_manager.position_contains_fill_report(&next));
        assert_eq!(
            node.exec_manager.position_activity_revision(&key),
            revision + 1
        );
    }

    fn assert_next_position_fill_applied(
        node: &mut LiveNode,
        venue: &PositionStatusReport,
        corrected: FillReport,
        mut next: FillReport,
    ) {
        let key = (next.instrument_id, next.account_id);
        let revision = node.exec_manager.position_activity_revision(&key);
        next.ts_event = UnixNanos::from(1_001);
        let reports = [corrected, next];
        let contained = node
            .exec_manager
            .position_fill_reports_contained_prefix(&reports);
        let quantity = position_quantity_after_check(node, venue, &reports);
        assert_eq!(quantity, venue.quantity);
        assert_eq!(contained, 1);

        for report in &reports {
            assert!(node.exec_manager.position_contains_fill_report(report));
        }

        assert_eq!(
            node.exec_manager.position_activity_revision(&key),
            revision + 1
        );
    }

    #[rstest]
    fn test_position_fill_report_repriced_netting_flip_does_not_block_next_fill() {
        let (mut node, mut venue, mut report) =
            position_fill_test_fixture("PositionNettingFlipNode", Quantity::from("1.0"));
        node.kernel
            .exec_engine
            .borrow_mut()
            .reconcile_fill_report(&report);
        let id = ClientOrderId::from("O-FLIP");
        let venue_id = VenueOrderId::from("V-FLIP");
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(report.instrument_id)
            .client_order_id(id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("4.0"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, report.account_id))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                report.account_id,
                venue_id,
            ))
            .unwrap();
        node.kernel
            .cache
            .borrow_mut()
            .add_order(order, None, Some(ClientId::from("POSITION-FILLS")), false)
            .unwrap();

        // One trade closes two units and opens one on the same netting position.
        report.report_id = UUID4::new();
        report.client_order_id = Some(id);
        report.venue_order_id = venue_id;
        report.trade_id = TradeId::from("T-FLIP");
        report.order_side = OrderSide::Sell;
        report.last_qty = Quantity::from("3.0");
        report.commission = Money::from("0.75 USDT");
        node.kernel
            .exec_engine
            .borrow_mut()
            .reconcile_fill_report(&report);
        let order = node.kernel.cache.borrow().order_owned(&id).unwrap();

        let OrderEventAny::Filled(fill) = order.last_event() else {
            unreachable!();
        };

        let mut opening = node
            .kernel
            .cache
            .borrow()
            .position_for_order_ref(&id)
            .unwrap()
            .events[0]
            .clone();
        assert_eq!(opening.last_qty, Quantity::from("1.0"));
        opening.event_id = UUID4::new();
        opening.causation_id = None;
        opening.last_px = Price::from("101.0");
        node.process_reconciliation_events(&[
            OrderEventAny::Filled(opening.clone()),
            OrderEventAny::FillVoided(history_fill_void(fill, "0.5", Some("0.125 USDT"))),
        ]);
        assert!(node.exec_manager.position_contains_fill_report(&report));
        report.last_px = opening.last_px;
        report.last_qty = Quantity::from("0.5");
        report.commission = Money::from("0.125 USDT");
        assert!(!node.exec_manager.position_contains_fill_report(&report));
        report.last_qty = Quantity::from("2.5");
        assert!(!node.exec_manager.position_contains_fill_report(&report));
        report.commission = Money::from("0.625 USDT");
        report.last_px = fill.last_px;
        assert!(!node.exec_manager.position_contains_fill_report(&report));
        report.last_px = opening.last_px;
        report.liquidity_side = LiquiditySide::Maker;
        assert!(!node.exec_manager.position_contains_fill_report(&report));
        report.liquidity_side = fill.liquidity_side;
        let mut next = report.clone();
        next.report_id = UUID4::new();
        next.trade_id = TradeId::from("T-NEXT");
        next.last_qty = Quantity::from("1.5");
        next.commission = Money::from("0.375 USDT");
        venue.position_side = PositionSide::Short;
        venue.signed_decimal_qty = -venue.quantity.as_decimal();
        venue.avg_px_open = Some(dec!(101));
        assert_next_position_fill_applied(&mut node, &venue, report, next);
    }

    #[rstest]
    fn test_position_fill_report_return_to_position_price_does_not_block_next_fill() {
        let (mut node, venue, next) =
            position_fill_test_fixture("PositionPriceReturnNode", Quantity::from("1.75"));
        let id = next.client_order_id.unwrap();
        let order = node.kernel.cache.borrow().order_owned(&id).unwrap();

        let OrderEventAny::Filled(fill) = order.last_event() else {
            unreachable!();
        };

        let mut price = fill.clone();
        price.event_id = UUID4::new();
        price.last_px = Price::from("99.0");
        node.process_reconciliation_events(&[
            OrderEventAny::FillVoided(history_fill_void(fill, "0.5", None)),
            OrderEventAny::Filled(price.clone()),
        ]);

        // The order took the new price but the position rejected the stale quantity.
        {
            let cache = node.kernel.cache.borrow();
            assert_eq!(cache.order_ref(&id).unwrap().avg_px(), Some(dec!(99)));
            assert_eq!(
                cache.position_for_order_ref(&id).unwrap().avg_px_open,
                dec!(100)
            );
        }

        let mut corrected = next.clone();
        corrected.report_id = UUID4::new();
        corrected.trade_id = fill.trade_id;
        corrected.last_qty = Quantity::from("0.5");
        corrected.last_px = price.last_px;
        assert!(!node.exec_manager.position_contains_fill_report(&corrected));
        price.event_id = UUID4::new();
        price.last_qty = corrected.last_qty;
        price.last_px = fill.last_px;
        node.process_reconciliation_events(&[
            OrderEventAny::Filled(price),
            OrderEventAny::FillVoided(history_fill_void(fill, "0.75", None)),
        ]);

        {
            let cache = node.kernel.cache.borrow();
            let position = cache.position_for_order_ref(&id).unwrap();
            assert_eq!(cache.order_ref(&id).unwrap().avg_px(), Some(dec!(100)));
            assert_eq!(position.quantity, Quantity::from("0.25"));
            assert_eq!(
                position
                    .replay_events
                    .iter()
                    .filter(|event| matches!(event, PositionReplayEvent::Filled(_)))
                    .count(),
                1,
            );
        }

        corrected.last_qty = Quantity::from("0.25");
        assert!(!node.exec_manager.position_contains_fill_report(&corrected));
        corrected.last_px = fill.last_px;
        assert_next_position_fill_applied(&mut node, &venue, corrected, next);
    }

    #[rstest]
    fn test_position_fill_report_rechecks_corrected_fill_after_order_restore(
        #[values(true, false)] with_client_order_id: bool,
    ) {
        let (mut node, venue_report, next) =
            position_fill_test_fixture("PositionRestoredNode", Quantity::from("1.5"));
        let client_order_id = next.client_order_id.unwrap();
        let key = (next.instrument_id, next.account_id);
        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();

        let OrderEventAny::Filled(fill) = order.last_event() else {
            unreachable!();
        };

        let void = history_fill_void(fill, "0.5", None);
        let canceled =
            TestOrderEventStubs::canceled(&order, next.account_id, Some(next.venue_order_id));
        node.process_reconciliation_events(&[OrderEventAny::FillVoided(void), canceled]);
        let mut corrected = next.clone();
        corrected.trade_id = fill.trade_id;
        corrected.last_qty = Quantity::from("0.5");

        if !with_client_order_id {
            corrected.client_order_id = None;
        }

        assert!(node.exec_manager.position_contains_fill_report(&corrected));
        node.kernel
            .cache
            .borrow_mut()
            .purge_order(client_order_id, false)
            .unwrap();
        assert!(!node.exec_manager.position_contains_fill_report(&corrected));

        let revision = node.exec_manager.position_activity_revision(&key);
        let quantity = position_quantity_after_check(
            &mut node,
            &venue_report,
            &[corrected.clone(), next.clone()],
        );

        assert_eq!(quantity, Quantity::from("2.0"));
        assert!(node.exec_manager.position_contains_fill_report(&corrected));
        assert!(node.exec_manager.position_contains_fill_report(&next));
        assert_eq!(
            node.exec_manager.position_activity_revision(&key),
            revision + 1
        );
    }

    #[rstest]
    #[case::cached(false)]
    #[case::purged(true)]
    fn test_position_fill_report_placeholder_duplicate_does_not_block_next_fill(
        #[case] purged: bool,
    ) {
        let (mut node, venue_report, first) =
            position_fill_test_fixture("PositionPlaceholderNode", Quantity::from("0.5"));
        let key = (first.instrument_id, first.account_id);
        let mut halfway = venue_report.clone();
        halfway.quantity = Quantity::from("1.5");
        halfway.signed_decimal_qty = dec!(1.5);
        let halfway_qty =
            position_quantity_after_check(&mut node, &halfway, std::slice::from_ref(&first));
        assert_eq!(halfway_qty, Quantity::from("1.5"));

        if purged {
            node.exec_manager.mark_fill_processed(
                first.account_id,
                first.instrument_id,
                first.trade_id,
            );
            let client_order_id = first.client_order_id.unwrap();
            let order = node
                .kernel
                .cache
                .borrow()
                .order_owned(&client_order_id)
                .unwrap();
            let canceled =
                TestOrderEventStubs::canceled(&order, first.account_id, Some(first.venue_order_id));
            node.process_reconciliation_events(&[canceled]);
            let mut cache = node.kernel.cache.borrow_mut();
            cache.purge_order(client_order_id, false).unwrap();
            assert!(!cache.order_exists(&client_order_id));
            assert_eq!(cache.client_order_id(&first.venue_order_id), None);
            assert!(node.exec_manager.is_fill_recently_processed(
                first.account_id,
                first.instrument_id,
                first.trade_id,
            ));
        }

        let mut duplicate = first.clone();
        duplicate.client_order_id = Some(ClientOrderId::from(first.venue_order_id.as_str()));
        let mut second = first;
        second.trade_id = TradeId::from("T-POSITION-AFTER-PLACEHOLDER");
        second.ts_event = UnixNanos::from(1_001);
        let revision = node.exec_manager.position_activity_revision(&key);
        let quantity =
            position_quantity_after_check(&mut node, &venue_report, &[duplicate, second.clone()]);

        assert_eq!(quantity, Quantity::from("2.0"));
        assert!(node.exec_manager.position_contains_fill_report(&second));
        assert_eq!(
            node.exec_manager.position_activity_revision(&key),
            revision + 1
        );
    }

    #[rstest]
    fn test_position_fill_report_applies_historical_venue_fill_after_purge() {
        let (mut node, venue_report, mut historical_fill) =
            position_fill_test_fixture("PositionHistoricalFillNode", Quantity::from("0.5"));
        let client_order_id = historical_fill.client_order_id.unwrap();
        let historical_venue_order_id = historical_fill.venue_order_id;
        let current_venue_order_id = VenueOrderId::from("V-POSITION-FILLS-REPLACED");
        let key = (historical_fill.instrument_id, historical_fill.account_id);

        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        let updated = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .quantity(order.quantity())
            .venue_order_id(current_venue_order_id)
            .account_id(historical_fill.account_id)
            .build();
        let canceled = TestOrderEventStubs::canceled(
            &order,
            historical_fill.account_id,
            Some(current_venue_order_id),
        );
        node.process_reconciliation_events(&[OrderEventAny::Updated(updated), canceled]);

        {
            let mut cache = node.kernel.cache.borrow_mut();
            assert_eq!(
                cache.order(&client_order_id).unwrap().status(),
                OrderStatus::Canceled
            );
            assert_eq!(
                cache.client_order_id(&historical_venue_order_id),
                Some(&client_order_id)
            );
            cache.purge_order(client_order_id, false).unwrap();
            assert!(!cache.order_exists(&client_order_id));
            assert_eq!(cache.client_order_id(&historical_venue_order_id), None);
        }

        historical_fill.client_order_id = None;
        let mut current_fill = historical_fill.clone();
        current_fill.venue_order_id = current_venue_order_id;
        current_fill.trade_id = TradeId::from("T-POSITION-REPLACEMENT");
        current_fill.ts_event = UnixNanos::from(1_001);
        let revision = node.exec_manager.position_activity_revision(&key);
        let quantity = position_quantity_after_check(
            &mut node,
            &venue_report,
            &[historical_fill.clone(), current_fill.clone()],
        );

        assert_eq!(quantity, Quantity::from("2.0"));
        assert!(
            node.exec_manager
                .position_contains_fill_report(&historical_fill)
        );
        assert!(
            node.exec_manager
                .position_contains_fill_report(&current_fill)
        );
        assert_eq!(
            node.exec_manager.position_activity_revision(&key),
            revision + 2
        );
        let cache = node.kernel.cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.venue_order_id(), Some(current_venue_order_id));
        assert_eq!(order.filled_qty(), Quantity::from("2.0"));
        assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
    }

    #[rstest]
    fn test_position_fill_prefix_rechecks_history_after_dispatch_callback() {
        let (mut node, venue_report, mut first) =
            position_fill_test_fixture("PositionPrefixCallbackNode", Quantity::from("0.5"));
        first.commission = Money::from("0.13 USDT");
        let key = (first.instrument_id, first.account_id);
        let client_order_id = first.client_order_id.unwrap();
        let position_result = position_report_result(&node, venue_report.clone());
        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![first.clone()])]),
        });

        let mut second = first.clone();
        second.trade_id = TradeId::from("T-PREFIX-SECOND");
        second.last_qty = Quantity::from("0.75");
        second.commission = Money::from("0.29 USDT");
        let mut third = first.clone();
        third.trade_id = TradeId::from("T-PREFIX-THIRD");
        third.last_qty = Quantity::from("0.25");
        third.commission = Money::from("0.07 USDT");
        let revision = node.exec_manager.position_activity_revision(&key);
        let received = Rc::new(RefCell::new(Vec::new()));
        let cache = node.kernel.cache.clone();
        let callback_received = received.clone();
        let second_trade_id = second.trade_id;

        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            let OrderEventAny::Filled(fill) = event else {
                return;
            };

            callback_received.borrow_mut().push(fill.trade_id);

            if fill.trade_id == second_trade_id {
                let mut cache = cache.borrow_mut();
                let position_id = *cache.position_id(&fill.client_order_id).unwrap();
                let mut position = cache.position_mut(&position_id).unwrap();
                position.replay_events.retain(|event| !matches!(event, PositionReplayEvent::Filled(fill) if fill.trade_id == second_trade_id));
            }
        });

        let strategy_id = node
            .kernel
            .cache
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .strategy_id();
        let topic = nautilus_common::msgbus::switchboard::get_event_order_topic(strategy_id);
        msgbus::subscribe_order_events(topic.into(), handler.clone(), None);
        let position_result = position_report_result(&node, venue_report);
        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(
                key,
                vec![first.clone(), first.clone(), second.clone(), third.clone()],
            )]),
        });

        msgbus::unsubscribe_order_events(topic.into(), &handler);
        let cache = node.kernel.cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        let position_id = cache.position_id(&client_order_id).unwrap();
        let position = cache.position_ref(position_id).unwrap();

        assert_eq!(*received.borrow(), vec![second.trade_id]);
        assert_eq!(order.filled_qty(), Quantity::from("2.25"));
        assert_eq!(order.events().len(), 6);
        assert_eq!(
            order.trade_ids(),
            vec![
                &TradeId::from("T-POSITION-INITIAL"),
                &first.trade_id,
                &second.trade_id
            ]
        );
        assert_eq!(
            order.commissions().values().copied().collect::<Vec<_>>(),
            vec![Money::from("0.42 USDT")]
        );
        assert_eq!(position.quantity, Quantity::from("2.25"));
        assert_eq!(position.commissions(), vec![Money::from("0.42 USDT")]);
        assert_eq!(position.replay_events.len(), 2);
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            1
        );
        assert_eq!(
            node.exec_manager.position_activity_revision(&key),
            revision + 1
        );
        assert!(node.exec_manager.position_contains_fill_report(&first));
        assert!(!node.exec_manager.position_contains_fill_report(&second));
        assert!(!node.exec_manager.position_contains_fill_report(&third));
        assert!(
            !node
                .exec_manager
                .is_fill_recently_processed(key.1, key.0, second.trade_id)
        );
        assert!(
            !node
                .exec_manager
                .is_fill_recently_processed(key.1, key.0, third.trade_id)
        );
    }

    #[rstest]
    fn test_position_fill_report_match_ignores_adapter_timestamp_source() {
        let (mut node, venue_report, fill_report) =
            position_fill_test_fixture("PositionFillTimestampNode", Quantity::from("1.0"));
        let key = (venue_report.instrument_id, venue_report.account_id);
        let position_result = position_report_result(&node, venue_report);

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![fill_report.clone()])]),
        });

        let mut rest_report = fill_report;
        rest_report.ts_event = UnixNanos::from(2_000);

        assert!(
            node.exec_manager
                .position_contains_fill_report(&rest_report)
        );
    }

    #[rstest]
    fn test_position_fill_report_result_falls_back_when_order_contains_inferred_fill() {
        let (mut node, venue_report, fill_report) =
            position_fill_test_fixture("InferredPositionFillNode", Quantity::from("1.0"));
        let key = (venue_report.instrument_id, venue_report.account_id);
        let client_order_id = fill_report.client_order_id.unwrap();
        apply_inferred_position_fill(&mut node, &fill_report);

        let venue_report = PositionStatusReport::new(
            key.1,
            key.0,
            PositionSide::Long,
            Quantity::from("3.0"),
            venue_report.ts_last,
            venue_report.ts_init,
            None,
            None,
            venue_report.avg_px_open,
        );

        let mut later_fill_report = fill_report.clone();
        later_fill_report.trade_id = TradeId::from("T-POSITION-AUTHORITATIVE-LATER");
        later_fill_report.ts_event = UnixNanos::from(1_001);
        let position_result = position_report_result(&node, venue_report);

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![fill_report.clone(), later_fill_report.clone()])]),
        });

        let cache = node.kernel.cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(order.filled_qty(), Quantity::from("2.0"));
        assert!(!order.trade_ids().contains(&&fill_report.trade_id));
        assert!(!order.trade_ids().contains(&&later_fill_report.trade_id));
        assert_eq!(
            positions
                .iter()
                .map(|position| position.quantity)
                .sum::<Quantity>(),
            Quantity::from("3.0")
        );
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            2
        );
    }

    fn pending_cancel_position_fixture() -> (LiveNode, FillReport) {
        let (mut node, mut position, mut trade) =
            position_fill_test_fixture("PendingCancelPositionPoll", Quantity::from("1.0"));
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let id = ClientOrderId::from("O-PENDING");
        trade.client_order_id = Some(id);
        trade.venue_order_id = VenueOrderId::from("V-PENDING");
        trade.instrument_id = instrument.id();
        position.instrument_id = instrument.id();
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(instrument)
            .unwrap();
        let engine = node.kernel.exec_engine.clone();
        engine
            .borrow_mut()
            .register_oms_type(StrategyId::external(), OmsType::Netting);
        let client_id = ClientId::from("POSITION-FILLS");

        let client = StubExecutionClient::new(
            client_id,
            trade.account_id,
            trade.instrument_id.venue,
            OmsType::Netting,
            None,
        );

        engine
            .borrow_mut()
            .register_client(Box::new(LiveExecutionClient::new(Box::new(client))))
            .unwrap();

        let mut status = ExecutionMassStatus::new(
            client_id,
            trade.account_id,
            trade.instrument_id.venue,
            trade.ts_init,
            None,
        );

        let report = OrderStatusReport::new(
            trade.account_id,
            trade.instrument_id,
            Some(id),
            trade.venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::PendingCancel,
            Quantity::from("10.0"),
            trade.last_qty,
            trade.ts_event,
            trade.ts_event,
            trade.ts_init,
            None,
        )
        .with_price(trade.last_px)
        .with_avg_px(dec!(100));
        let mut other = report.clone();
        other.client_order_id = Some(ClientOrderId::from("O-OTHER"));
        other.venue_order_id = VenueOrderId::from("V-OTHER");
        other.order_status = OrderStatus::Filled;
        other.quantity = other.filled_qty;
        let mut first = trade.clone();
        first.client_order_id = other.client_order_id;
        first.venue_order_id = other.venue_order_id;
        first.trade_id = TradeId::from("T-OTHER");
        status.add_order_reports(vec![report, other]);
        status.add_fill_reports(vec![first]);
        status.add_position_reports(vec![position]);
        status.set_report_window(Some(UnixNanos::from(1)), false);
        node.exec_manager
            .reconcile_execution_mass_status(&status, &engine);
        (node, trade)
    }

    #[rstest]
    fn test_pending_cancel_streamed_fill_capture(#[values(false, true)] rejected: bool) {
        use nautilus_common::msgbus::{BusTap, Endpoint, MStr, Topic};

        #[derive(Default)]
        struct Capture(RefCell<Vec<(bool, UUID4, Option<PositionId>)>>);

        impl BusTap for Capture {
            fn on_send(&self, endpoint: MStr<Endpoint>, message: &dyn std::any::Any) {
                if endpoint == MessagingSwitchboard::exec_engine_process()
                    && let Some(OrderEventAny::Filled(fill)) = message.downcast_ref()
                {
                    self.0
                        .borrow_mut()
                        .push((true, fill.event_id, fill.position_id));
                }
            }

            fn on_publish(&self, _: MStr<Topic>, message: &dyn std::any::Any) {
                if let Some(OrderEventAny::Filled(fill)) = message.downcast_ref() {
                    self.0
                        .borrow_mut()
                        .push((false, fill.event_id, fill.position_id));
                }
            }
        }

        let (mut node, trade) = pending_cancel_position_fixture();
        let cache = node.kernel.cache.borrow();
        let order = cache.order_owned(&trade.client_order_id.unwrap()).unwrap();
        let instrument = cache.instrument(&trade.instrument_id).unwrap();
        let raw_id = PositionId::from("RAW");

        let OrderEventAny::Filled(mut fill) = OrderFilledTestBuilder::new(&order, instrument)
            .last_qty(trade.last_qty)
            .last_px(trade.last_px)
            .position_id(raw_id)
            .ts_event(trade.ts_event)
            .build()
        else {
            unreachable!()
        };

        drop(cache);
        fill.reconciliation = true;

        if rejected {
            fill.last_qty = Quantity::zero(3);
        }

        let id = fill.event_id;
        let capture = Rc::new(Capture::default());
        msgbus::set_bus_tap(capture.clone());
        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::Filled(fill)));
        msgbus::clear_bus_tap();

        assert_eq!(
            *capture.0.borrow(),
            [(rejected, id, rejected.then_some(raw_id))]
        );
    }

    #[rstest]
    fn test_pending_cancel_position_poll_records_trade_once() {
        let (mut node, mut trade) = pending_cancel_position_fixture();
        let id = trade.client_order_id.unwrap();
        let key = (trade.instrument_id, trade.account_id);
        let revision = node.exec_manager.position_activity_revision(&key);
        let mut recent = trade.clone();
        recent.trade_id = TradeId::from("T-RECENT");
        recent.ts_event = UnixNanos::from(2_000);
        trade.commission = Money::from("1.25 USDT");
        let reports = [trade, recent];

        let current = PositionStatusReport::new(
            key.1,
            key.0,
            PositionSide::Long,
            Quantity::from("3.0"),
            UnixNanos::from(3_000),
            UnixNanos::from(3_000),
            None,
            None,
            Some(dec!(100)),
        );

        for _ in 0..2 {
            let quantity = position_quantity_after_check(&mut node, &current, &reports);
            let cache = node.kernel.cache.borrow();
            let order = cache.order(&id).unwrap();
            assert_eq!(quantity, current.quantity);
            assert_eq!(order.filled_qty(), Quantity::from("2.0"));
            assert_eq!(
                order.trade_ids(),
                vec![&reports[0].trade_id, &reports[1].trade_id]
            );
            assert_eq!(
                order.commissions().get(&Currency::USDT()),
                Some(&reports[0].commission)
            );
            assert_eq!(
                node.exec_manager.position_activity_revision(&key),
                revision + 2
            );
        }

        let mut mismatch = reports[0].clone();
        mismatch.commission = Money::from("0.25 USDT");
        assert!(!node.exec_manager.position_contains_fill_report(&mismatch));
    }

    #[rstest]
    fn test_position_fill_report_result_falls_back_when_reconciled_position_includes_fill() {
        let (mut node, _, _) =
            position_fill_test_fixture("ReconciledPositionFillNode", Quantity::from("1.0"));
        let account_id = AccountId::from("TEST-001");
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let key = (instrument.id(), account_id);
        let commission = Money::zero(instrument.quote_currency());
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();

        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(StrategyId::external())
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-RECONCILED"))
            .quantity(Quantity::from("1.000000"))
            .tags(vec![Ustr::from(RECONCILIATION_ORDER_TAG)])
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-RECONCILED"));
        node.kernel
            .cache
            .borrow_mut()
            .add_order(
                order.clone(),
                None,
                Some(ClientId::from("POSITION-FILLS")),
                false,
            )
            .unwrap();
        node.process_reconciliation_events(&[submitted, accepted]);
        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&order.client_order_id())
            .unwrap();
        let opening_fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("T-RECONCILED")),
            None,
            Some(Price::from("100.00")),
            Some(Quantity::from("1.000000")),
            Some(LiquiditySide::Taker),
            Some(commission),
            Some(UnixNanos::from(2_000)),
            Some(account_id),
        );
        node.process_reconciliation_events(&[opening_fill]);

        // A real fill between the position report query and reconciliation stays off the position
        let held_fill_report = FillReport::new(
            account_id,
            instrument.id(),
            VenueOrderId::from("V-HELD"),
            TradeId::from("T-HELD"),
            OrderSide::Buy,
            Quantity::from("1.000000"),
            Price::from("100.00"),
            commission,
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            None,
        );

        node.kernel
            .exec_engine
            .borrow_mut()
            .reconcile_fill_report(&held_fill_report);

        let venue_report = PositionStatusReport::new(
            account_id,
            instrument.id(),
            PositionSide::Long,
            Quantity::from("2.000000"),
            UnixNanos::from(3_000),
            UnixNanos::from(3_000),
            None,
            None,
            Some(dec!(100.00)),
        );

        let position_result = position_report_result(&node, venue_report);

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![held_fill_report.clone()])]),
        });

        let cache = node.kernel.cache.borrow();
        let held_order = cache.order(&ClientOrderId::from("V-HELD")).unwrap();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(held_order.filled_qty(), Quantity::from("1.000000"));
        assert_eq!(
            positions
                .iter()
                .map(|position| position.quantity)
                .sum::<Quantity>(),
            Quantity::from("2.000000")
        );
        assert!(
            positions
                .iter()
                .all(|position| !position.trade_ids.contains(&held_fill_report.trade_id))
        );
    }

    #[rstest]
    fn test_position_fill_report_validates_hedge_identity_before_inferred_fallback() {
        let (mut node, _, mut fill_report) =
            position_fill_test_fixture("InferredHedgeIdentityNode", Quantity::from("1.0"));
        apply_inferred_position_fill(&mut node, &fill_report);
        let conflicting_position_id = PositionId::from("P-POSITION-CONFLICT");
        fill_report.venue_position_id = Some(conflicting_position_id);

        let error = node
            .exec_manager
            .prepare_position_fill_report(&mut fill_report, &[])
            .unwrap_err();

        assert!(
            error.to_string().contains(&format!(
                "position ID {conflicting_position_id} conflicts with cached order position"
            )),
            "{error:#}"
        );
    }

    #[rstest]
    #[case::not_applied_exactly("100.0", "O-POSITION-FILLS")]
    #[case::preparation_error("1.0", "O-POSITION-CONFLICT")]
    fn test_position_fill_report_result_falls_back_after_unapplied_fill_expires(
        #[case] authoritative_qty: &str,
        #[case] client_order_id: &str,
    ) {
        let (mut node, venue_report, mut fill_report) = position_fill_test_fixture(
            "UnappliedPositionFillNode",
            Quantity::from(authoritative_qty),
        );
        fill_report.client_order_id = Some(ClientOrderId::from(client_order_id));
        let reports = [fill_report.clone()];
        let quantities = (0..2)
            .map(|_| position_quantity_after_check(&mut node, &venue_report, &reports))
            .collect::<Vec<_>>();

        assert_eq!(
            quantities,
            vec![Quantity::from("1.0"), Quantity::from("2.0")]
        );
        assert!(
            !node
                .exec_manager
                .position_contains_fill_report(&fill_report)
        );
    }

    #[rstest]
    fn test_position_fill_report_result_expires_one_unapplied_fill_per_check() {
        let (mut node, venue_report, fill_report) =
            position_fill_test_fixture("UnappliedPositionFillsNode", Quantity::from("100.0"));
        let mut later_fill_report = fill_report.clone();
        later_fill_report.trade_id = TradeId::from("T-POSITION-AUTHORITATIVE-LATER");
        later_fill_report.ts_event = UnixNanos::from(1_001);
        let reports = [fill_report.clone(), later_fill_report.clone()];
        let quantities = (0..3)
            .map(|_| position_quantity_after_check(&mut node, &venue_report, &reports))
            .collect::<Vec<_>>();

        assert_eq!(
            quantities,
            vec![
                Quantity::from("1.0"),
                Quantity::from("1.0"),
                Quantity::from("2.0"),
            ]
        );
        assert!(
            !node
                .exec_manager
                .position_contains_fill_report(&fill_report)
        );
        assert!(
            !node
                .exec_manager
                .position_contains_fill_report(&later_fill_report)
        );
    }

    #[rstest]
    #[case::within_grace(60_000, true)]
    #[case::after_grace(0, false)]
    fn test_position_fill_report_result_retries_refused_fill_only_within_grace(
        #[case] position_check_threshold_ms: u32,
        #[case] expected_applied: bool,
    ) {
        let (mut node, venue_report, fill_report) = position_fill_test_fixture_with_threshold(
            "TransientPositionFillNode",
            Quantity::from("1.0"),
            position_check_threshold_ms,
        );
        let mut conflicting_report = fill_report.clone();
        conflicting_report.client_order_id = Some(ClientOrderId::from("O-POSITION-CONFLICT"));

        let quantities = [conflicting_report, fill_report.clone()]
            .into_iter()
            .map(|report| position_quantity_after_check(&mut node, &venue_report, &[report]))
            .collect::<Vec<_>>();

        assert_eq!(
            quantities,
            vec![Quantity::from("1.0"), Quantity::from("2.0")]
        );
        assert_eq!(
            node.exec_manager
                .position_contains_fill_report(&fill_report),
            expected_applied
        );
    }

    #[rstest]
    fn test_position_fill_report_result_synthesizes_only_residual_after_fresh_report() {
        let (mut node, venue_report, fill_report) =
            position_fill_test_fixture("ResidualPositionFillNode", Quantity::from("0.5"));
        let key = (venue_report.instrument_id, venue_report.account_id);
        let first_result = position_report_result(&node, venue_report.clone());

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result: first_result,
            reports: IndexMap::from([(key, vec![fill_report])]),
        });

        let fresh_result = position_report_result(&node, venue_report);
        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result: fresh_result,
            reports: IndexMap::from([(key, Vec::new())]),
        });

        let cache = node.kernel.cache.borrow();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(
            positions
                .iter()
                .map(|position| position.quantity)
                .sum::<Quantity>(),
            Quantity::from("2.0")
        );
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            2
        );
    }

    #[rstest]
    #[case::below_limit(63)]
    #[case::at_limit(64)]
    #[case::above_limit(65)]
    fn test_position_fill_dispatch_limit_resumes_without_duplicate_economics(#[case] count: usize) {
        let (mut node, venue_report, fill_report) =
            position_fill_test_fixture("PositionFillLimitNode", Quantity::from("0.1"));
        let expected_quantity = dec!(1) + Decimal::new(i64::try_from(count).unwrap(), 1);

        let venue_report = PositionStatusReport::new(
            venue_report.account_id,
            venue_report.instrument_id,
            PositionSide::Long,
            Quantity::from_decimal_dp(expected_quantity, 1).unwrap(),
            venue_report.ts_last,
            venue_report.ts_init,
            None,
            None,
            venue_report.avg_px_open,
        );

        let key = (venue_report.instrument_id, venue_report.account_id);
        let client_order_id = fill_report.client_order_id.unwrap();

        let reports = (0..count)
            .map(|index| {
                let mut report = fill_report.clone();
                report.trade_id = TradeId::from(format!("T-LIMIT-{index:03}"));
                report.ts_event = UnixNanos::from(1_000 + index as u64);
                report
            })
            .collect::<Vec<_>>();

        let position_result = position_report_result(&node, venue_report.clone());

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, reports.clone())]),
        });

        {
            let cache = node.kernel.cache.borrow();
            let order = cache.order(&client_order_id).unwrap();
            let applied = count.min(64);
            assert_eq!(
                order.filled_qty().as_decimal(),
                dec!(1) + Decimal::new(i64::try_from(applied).unwrap(), 1)
            );
            assert_eq!(order.trade_ids().len(), applied + 1);

            for (index, report) in reports.iter().enumerate() {
                assert_eq!(
                    order.trade_ids().contains(&&report.trade_id),
                    index < applied
                );
            }

            assert_eq!(
                cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
                1
            );
        }

        // A fresh cycle replays the full response; only the deferred fill may change exposure
        let position_result = position_report_result(&node, venue_report);
        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, reports)]),
        });

        let cache = node.kernel.cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(order.filled_qty().as_decimal(), expected_quantity);
        assert_eq!(order.trade_ids().len(), count + 1);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity.as_decimal(), expected_quantity);
        assert_eq!(positions[0].side, PositionSide::Long);
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            1
        );
    }

    #[rstest]
    fn test_position_fill_dispatch_limit_blocks_fallback_for_later_key() {
        let (mut node, venue_report, fill_report) =
            position_fill_test_fixture("PositionFillLimitLaterKeyNode", Quantity::from("0.1"));
        let client_id = ClientId::from("POSITION-FILLS");
        let key = (venue_report.instrument_id, venue_report.account_id);
        let client_order_id = fill_report.client_order_id.unwrap();

        let venue_report = PositionStatusReport::new(
            venue_report.account_id,
            venue_report.instrument_id,
            PositionSide::Long,
            Quantity::from("7.4"),
            venue_report.ts_last,
            venue_report.ts_init,
            None,
            None,
            venue_report.avg_px_open,
        );

        let reports = (0..64_u64)
            .map(|index| {
                let mut report = fill_report.clone();
                report.trade_id = TradeId::from(format!("T-LIMIT-{index:03}"));
                report.ts_event = UnixNanos::from(1_000 + index);
                report
            })
            .collect::<Vec<_>>();

        let later_instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let later_key = (later_instrument.id(), venue_report.account_id);
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(later_instrument)
            .unwrap();

        let later_venue_report = PositionStatusReport::new(
            later_key.1,
            later_key.0,
            PositionSide::Long,
            Quantity::from("1.000000"),
            venue_report.ts_last,
            venue_report.ts_init,
            None,
            None,
            Some(dec!(50000.00)),
        );

        let later_fill_report = FillReport::new(
            later_key.1,
            later_key.0,
            VenueOrderId::from("V-POSITION-LATER"),
            TradeId::from("T-POSITION-LATER"),
            OrderSide::Buy,
            Quantity::from("1.000000"),
            Price::from("50000.00"),
            Money::from("0 USDT"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            None,
        );

        let mut check = node
            .exec_manager
            .prepare_position_report_check(UUID4::new(), &[]);

        for key in [key, later_key] {
            check.client_coverage.insert(
                key,
                ReportClientCoverage::Resolved(IndexSet::from([client_id])),
            );
            check.activity_revisions.entry(key).or_default();
        }

        let position_result = PositionReportResult {
            check,
            reports: vec![venue_report, later_venue_report],
            queried_clients: IndexSet::from([client_id]),
            failed_clients: IndexSet::new(),
        };

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, reports), (later_key, vec![later_fill_report])]),
        });

        let cache = node.kernel.cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.trade_ids().len(), 65);
        assert_eq!(
            cache.orders_total_count(None, Some(&later_key.0), None, None, None),
            0
        );
    }

    #[rstest]
    #[case::client_order(0)]
    #[case::venue_order(1)]
    #[case::side(2)]
    #[case::position(3)]
    fn test_position_fill_conflict_blocks_remaining_fills_and_fallback(#[case] conflict: u8) {
        let (mut node, venue_report, valid_report) =
            position_fill_test_fixture("ConflictingPositionFillNode", Quantity::from("1.0"));
        let key = (venue_report.instrument_id, venue_report.account_id);
        let client_order_id = valid_report.client_order_id.unwrap();
        let revision = node.exec_manager.position_activity_revision(&key);
        let position_result = position_report_result(&node, venue_report);
        let mut conflicting_report = valid_report.clone();
        conflicting_report.trade_id = TradeId::from("T-CONFLICTING-FILL");

        match conflict {
            0 => conflicting_report.client_order_id = Some(ClientOrderId::from("O-CONFLICT")),
            1 => conflicting_report.venue_order_id = VenueOrderId::from("V-CONFLICT"),
            2 => conflicting_report.order_side = OrderSide::Sell,
            3 => conflicting_report.venue_position_id = Some(PositionId::from("P-CONFLICT")),
            _ => unreachable!(),
        }

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![conflicting_report, valid_report])]),
        });

        let cache = node.kernel.cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(order.filled_qty(), Quantity::from("1.0"));
        assert_eq!(
            order.trade_ids(),
            vec![&TradeId::from("T-POSITION-INITIAL")]
        );
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.0"));
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            1
        );
        assert_eq!(node.exec_manager.position_activity_revision(&key), revision);
    }

    #[rstest]
    fn test_position_fill_report_failure_does_not_trigger_synthetic_fallback() {
        let (mut node, venue_report, _) =
            position_fill_test_fixture("FailedPositionFillNode", Quantity::from("1.0"));
        let key = (venue_report.instrument_id, venue_report.account_id);
        let position_result = position_report_result(&node, venue_report);

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::new(),
        });

        let cache = node.kernel.cache.borrow();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.0"));
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            1
        );
    }

    #[rstest]
    fn test_position_fill_report_result_falls_back_for_unattributable_hedge_fill() {
        let (mut node, mut venue_report, mut fill_report) =
            position_fill_test_fixture("UnattributedHedgeFillNode", Quantity::from("1.0"));
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_oms_type(StrategyId::from("EXTERNAL"), OmsType::Hedging);
        let key = (venue_report.instrument_id, venue_report.account_id);

        let position_id = {
            let cache = node.kernel.cache.borrow();
            let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
            assert_eq!(positions.len(), 1);
            positions[0].id
        };

        venue_report.venue_position_id = Some(position_id);
        fill_report.client_order_id = None;
        fill_report.venue_order_id = VenueOrderId::from("V-POSITION-EXTERNAL");
        let position_result = position_report_result(&node, venue_report);

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![fill_report.clone()])]),
        });

        let cache = node.kernel.cache.borrow();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].id, position_id);
        assert_eq!(positions[0].quantity, Quantity::from("2.0"));
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            2
        );
        drop(positions);
        drop(cache);
        assert!(
            !node
                .exec_manager
                .position_contains_fill_report(&fill_report)
        );
    }

    #[rstest]
    fn test_bundled_fill_report_invalidates_prepared_position_reconciliation() {
        let (mut node, venue_report, fill_report) =
            position_fill_test_fixture("BundledPositionActivityNode", Quantity::from("1.0"));
        let key = (venue_report.instrument_id, venue_report.account_id);
        let client_order_id = fill_report.client_order_id.unwrap();
        let position_result = position_report_result(&node, venue_report);
        let revision = node.exec_manager.position_activity_revision(&key);

        let order_report = OrderStatusReport::new(
            key.1,
            key.0,
            Some(client_order_id),
            fill_report.venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::PartiallyFilled,
            Quantity::from("10.0"),
            Quantity::from("2.0"),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            UnixNanos::from(2_000),
            None,
        );

        let event = ExecutionEvent::Report(ExecutionReport::OrderWithFills(
            Box::new(order_report),
            vec![fill_report.clone()],
        ));

        assert_eq!(
            node.observe_exec_event_before_dispatch(&event),
            Some(vec![client_order_id])
        );

        assert_eq!(
            node.exec_manager.position_activity_revision(&key),
            revision + 1
        );
        assert!(
            !node
                .exec_manager
                .position_report_check_is_current(&position_result.check, &key)
        );

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![fill_report.clone()])]),
        });

        let cache = node.kernel.cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(order.filled_qty(), Quantity::from("1.0"));
        assert!(!order.trade_ids().contains(&&fill_report.trade_id));
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.0"));
        assert_eq!(positions[0].side, PositionSide::Long);
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            1
        );
    }

    #[rstest]
    fn test_position_fill_report_result_defers_after_local_position_activity() {
        let (mut node, venue_report, fill_report) =
            position_fill_test_fixture("StalePositionFillNode", Quantity::from("1.0"));
        let key = (venue_report.instrument_id, venue_report.account_id);
        let position_result = position_report_result(&node, venue_report);
        node.exec_manager.record_position_activity(key.0, key.1);

        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![fill_report.clone()])]),
        });

        let cache = node.kernel.cache.borrow();
        let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.0"));
        assert_eq!(
            cache.orders_total_count(None, Some(&key.0), None, Some(&key.1), None),
            1
        );
        drop(positions);
        drop(cache);
        assert!(
            !node
                .exec_manager
                .position_contains_fill_report(&fill_report)
        );
    }

    fn apply_inferred_position_fill(node: &mut LiveNode, fill_report: &FillReport) {
        let client_order_id = fill_report.client_order_id.unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        let order_report = OrderStatusReport::new(
            fill_report.account_id,
            fill_report.instrument_id,
            Some(client_order_id),
            fill_report.venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::PartiallyFilled,
            Quantity::from("10.0"),
            Quantity::from("2.0"),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            None,
        )
        .with_avg_px(dec!(100.0));
        let inferred = create_inferred_fill_for_qty(
            &order,
            &order_report,
            &fill_report.account_id,
            &instrument,
            Quantity::from("1.0"),
            UnixNanos::from(1_000),
            None,
        )
        .unwrap();

        node.process_reconciliation_events(&[inferred]);
    }

    #[rstest]
    #[case::rejected(false, "10.0", "10.0", "1.0")]
    #[case::dust(true, "9.004", "10.004", "10.004")]
    #[case::price_improvement(true, "12.5", "13.5", "13.5")]
    fn test_position_check_overfill_raises_before_fill_when_client_allows(
        #[case] allow: bool,
        #[case] fill_qty: &str,
        #[case] expected_qty: &str,
        #[case] expected_filled: &str,
    ) {
        let (mut node, venue_report, mut fill_report) =
            position_fill_test_fixture("PositionOverfillRaise", Quantity::from(fill_qty));
        fill_report.commission = Money::from("1.25 USDT");
        let key = (fill_report.instrument_id, fill_report.account_id);

        let client = StubExecutionClient::new(
            ClientId::from("POSITION-FILLS"),
            AccountId::from("TEST-001"),
            fill_report.instrument_id.venue,
            OmsType::Netting,
            None,
        );

        let client = if allow {
            client.with_allows_reconciliation_overfill()
        } else {
            client
        };

        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(LiveExecutionClient::new(Box::new(client))))
            .unwrap();

        let position_result = position_report_result(&node, venue_report);
        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![fill_report.clone()])]),
        });

        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&ClientOrderId::from("O-POSITION-FILLS"))
            .unwrap();
        assert_eq!(order.quantity(), Quantity::from(expected_qty));
        assert_eq!(order.filled_qty(), Quantity::from(expected_filled));
        let applied = order
            .trade_ids()
            .iter()
            .any(|trade_id| trade_id.as_str() == "T-POSITION-AUTHORITATIVE");
        assert_eq!(applied, allow);
        let revision = node.exec_manager.position_activity_revision(&key);

        if !allow {
            return;
        }

        assert_eq!(revision, 2);

        {
            let cache = node.kernel.cache.borrow();
            let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].quantity, Quantity::from(expected_qty));
            assert_eq!(positions[0].commissions(), vec![Money::from("1.25 USDT")]);
            assert_eq!(positions[0].trade_ids.len(), 2);
        }

        let replay_report = position_report_result(
            &node,
            PositionStatusReport::new(
                key.1,
                key.0,
                PositionSide::Long,
                Quantity::from(expected_qty),
                UnixNanos::from(2_000),
                UnixNanos::from(2_000),
                None,
                None,
                Some(dec!(100.0)),
            ),
        );
        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result: replay_report,
            reports: IndexMap::from([(key, vec![fill_report])]),
        });

        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&ClientOrderId::from("O-POSITION-FILLS"))
            .unwrap();
        assert_eq!(order.quantity(), Quantity::from(expected_qty));
        assert_eq!(order.filled_qty(), Quantity::from(expected_filled));
        assert_eq!(node.exec_manager.position_activity_revision(&key), revision);
    }

    #[rstest]
    fn test_position_check_applies_fitting_fill_then_overfill_in_one_cycle() {
        let (mut node, venue_report, mut overfill) =
            position_fill_test_fixture("PositionSplitOverfill", Quantity::from("2.0"));
        overfill.commission = Money::from("0.20 USDT");
        let key = (overfill.instrument_id, overfill.account_id);
        let client = StubExecutionClient::new(
            ClientId::from("POSITION-FILLS"),
            AccountId::from("TEST-001"),
            overfill.instrument_id.venue,
            OmsType::Netting,
            None,
        )
        .with_allows_reconciliation_overfill();
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(LiveExecutionClient::new(Box::new(client))))
            .unwrap();

        let mut fitting = overfill.clone();
        fitting.trade_id = TradeId::from("T-POSITION-FITTING");
        fitting.last_qty = Quantity::from("8.0");
        fitting.commission = Money::from("0.80 USDT");
        let position_result = position_report_result(&node, venue_report);
        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![fitting, overfill])]),
        });

        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&ClientOrderId::from("O-POSITION-FILLS"))
            .unwrap();
        assert_eq!(order.quantity(), Quantity::from("11.0"));
        assert_eq!(order.filled_qty(), Quantity::from("11.0"));
        assert_eq!(order.trade_ids().len(), 3);
        assert_eq!(node.exec_manager.position_activity_revision(&key), 3);

        {
            let cache = node.kernel.cache.borrow();
            let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].quantity, Quantity::from("11.0"));
            assert_eq!(positions[0].commissions(), vec![Money::from("1.00 USDT")]);
        }
    }

    #[rstest]
    fn test_position_check_second_overfill_does_not_raise_filled_order() {
        let (mut node, venue_report, mut first) =
            position_fill_test_fixture("PositionSecondOverfill", Quantity::from("12.0"));
        first.commission = Money::from("1.20 USDT");
        let key = (first.instrument_id, first.account_id);
        let client = StubExecutionClient::new(
            ClientId::from("POSITION-FILLS"),
            AccountId::from("TEST-001"),
            first.instrument_id.venue,
            OmsType::Netting,
            None,
        )
        .with_allows_reconciliation_overfill();
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(LiveExecutionClient::new(Box::new(client))))
            .unwrap();

        let mut second = first.clone();
        second.trade_id = TradeId::from("T-POSITION-LATER");
        second.last_qty = Quantity::from("1.0");
        second.commission = Money::from("0.10 USDT");
        second.ts_event = UnixNanos::from(1_001);
        let position_result = position_report_result(&node, venue_report);
        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, vec![first, second])]),
        });

        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&ClientOrderId::from("O-POSITION-FILLS"))
            .unwrap();
        assert_eq!(order.quantity(), Quantity::from("13.0"));
        assert_eq!(order.filled_qty(), Quantity::from("13.0"));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.trade_ids().len(), 2);
        assert!(
            order
                .trade_ids()
                .iter()
                .all(|trade_id| trade_id.as_str() != "T-POSITION-LATER")
        );

        {
            let cache = node.kernel.cache.borrow();
            let positions = cache.positions_open(None, Some(&key.0), None, Some(&key.1), None);
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].quantity, Quantity::from("13.0"));
            assert_eq!(positions[0].commissions(), vec![Money::from("1.20 USDT")]);
        }
    }

    #[rstest]
    fn test_allow_overfills_applies_fill_without_raising_quantity() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                allow_overfills: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let node = LiveNode::build("AllowOverfillNoRaise".to_string(), Some(config)).unwrap();
        let account_id = AccountId::from("TEST-001");
        let client_id = ClientId::from("POSITION-FILLS");
        let client_order_id = ClientOrderId::from("O-ALLOW");
        let venue_order_id = VenueOrderId::from("V-ALLOW");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        insert_accepted_limit_order_in_node(
            &node,
            account_id,
            client_id,
            instrument.id(),
            client_order_id,
            venue_order_id,
        );
        let client = StubExecutionClient::new(
            client_id,
            account_id,
            instrument.id().venue,
            OmsType::Netting,
            None,
        )
        .with_allows_reconciliation_overfill();
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(LiveExecutionClient::new(Box::new(client))))
            .unwrap();

        let fill = FillReport::new(
            account_id,
            instrument.id(),
            venue_order_id,
            TradeId::from("T-ALLOW"),
            OrderSide::Buy,
            Quantity::from("12.0"),
            Price::from("100.0"),
            Money::from("1.00 USDT"),
            LiquiditySide::Taker,
            Some(client_order_id),
            None,
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            None,
        );

        node.kernel
            .exec_engine
            .borrow_mut()
            .reconcile_fill_report(&fill);

        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        assert_eq!(order.quantity(), Quantity::from("10.0"));
        assert_eq!(order.filled_qty(), Quantity::from("12.0"));
        assert_eq!(order.trade_ids().len(), 1);
    }

    fn position_report_result(
        node: &LiveNode,
        report: PositionStatusReport,
    ) -> PositionReportResult {
        let client_id = ClientId::from("POSITION-FILLS");
        let key = (report.instrument_id, report.account_id);
        let mut check = node
            .exec_manager
            .prepare_position_report_check(UUID4::new(), &[]);
        check.client_coverage.insert(
            key,
            ReportClientCoverage::Resolved(IndexSet::from([client_id])),
        );

        PositionReportResult {
            check,
            reports: vec![report],
            queried_clients: IndexSet::from([client_id]),
            failed_clients: IndexSet::new(),
        }
    }

    fn position_quantity_after_check(
        node: &mut LiveNode,
        venue_report: &PositionStatusReport,
        reports: &[FillReport],
    ) -> Quantity {
        let key = (venue_report.instrument_id, venue_report.account_id);
        let position_result = position_report_result(node, venue_report.clone());
        node.handle_position_fill_report_result(PositionFillReportResult {
            position_result,
            reports: IndexMap::from([(key, reports.to_vec())]),
        });

        node.kernel
            .cache
            .borrow()
            .positions_open(None, Some(&key.0), None, Some(&key.1), None)
            .iter()
            .map(|position| position.quantity)
            .sum()
    }
}
