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

//! Reconciliation snapshots, outcomes, state-independent decisions, and targeted report collection.
//!
//! Shared types describe prepared checks and report results. Functions compare reports,
//! validate fill groups, replay inferred-fill history, and calculate reconciliation quantities.
//! Targeted requests collect order status and missing fills for the manager and live node.
//! The manager owns cache-dependent decisions; the live node owns recurring task lifecycles.

use std::time::Duration;
#[cfg(feature = "node")]
use std::{cell::RefCell, rc::Rc};

use indexmap::{IndexMap, IndexSet};
use nautilus_common::{
    clients::ExecutionClient,
    enums::LogLevel,
    live::dst,
    messages::execution::{
        TradingCommand,
        report::{
            GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
            GeneratePositionStatusReports,
        },
    },
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::reconciliation::{
    create_position_reconciliation_venue_order_id, incremental_inferred_fill_price_and_liquidity,
    inferred_reconciliation_trade_ids, should_reconciliation_update,
};
use nautilus_model::{
    enums::{LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce},
    events::{
        OrderCancelRejected, OrderCanceled, OrderEventAny, OrderFilled, OrderModifyRejected,
        OrderUpdated,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, Venue,
        VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    position::Position,
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{Money, Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

#[cfg(feature = "node")]
use super::client::{CollectedReport, LiveExecutionClient, ReportCollector};

/// Composite key identifying a position context by instrument and account.
///
/// Used to scope per-position reconciliation state (retry counters, activity
/// throttles, venue report lookups) so that multiple accounts holding the same
/// instrument do not share the same tracking entry.
pub type InstrumentAccountKey = (InstrumentId, AccountId);
pub(super) type AccountInstrumentStrategyKey = (AccountId, InstrumentId, StrategyId);
pub(super) type FillKey = (AccountId, InstrumentId, TradeId);

/// Execution clients responsible for reporting one cached entity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReportClientCoverage {
    /// Every identified client provides the required report coverage.
    Resolved(IndexSet<ClientId>),
    /// Identified clients cannot provide the required report coverage.
    Unavailable(IndexSet<ClientId>),
    /// No responsible client could be identified.
    Unresolved,
}

/// Metadata for an external order that needs to be registered with the execution client.
#[derive(Clone, Debug)]
pub struct ExternalOrderMetadata {
    pub client_order_id: ClientOrderId,
    pub venue_order_id: VenueOrderId,
    pub instrument_id: InstrumentId,
    pub strategy_id: StrategyId,
    pub ts_init: UnixNanos,
}

/// Result of reconciliation containing events, external orders, and unresolved position diagnostics.
#[derive(Debug, Default)]
pub struct ReconciliationResult {
    /// Order events generated during reconciliation.
    pub events: Vec<OrderEventAny>,
    /// External orders that need to be registered with execution clients.
    pub external_orders: Vec<ExternalOrderMetadata>,
    /// Diagnostics for in-scope nonzero venue positions unrecovered after event processing.
    pub unresolved_positions: Vec<String>,
}

/// Result of inflight order checks containing resolution events and intermediate queries.
#[derive(Debug, Default)]
pub struct InflightCheckResult {
    /// Resolution events (rejection, cancellation, or command rejection) for orders that
    /// exceeded max retries.
    pub events: Vec<OrderEventAny>,
    /// Intermediate venue queries for orders still within retry budget.
    pub queries: Vec<TradingCommand>,
}

/// Events and targeted queries produced by open-order reconciliation.
#[derive(Debug, Default)]
pub(crate) struct OpenOrderReconciliationResult {
    pub events: Vec<OrderEventAny>,
    pub targeted_queries: Vec<TargetedOrderQuery>,
}

/// Order snapshot and client coverage for a targeted status query.
#[derive(Clone, Debug)]
pub(crate) struct TargetedOrderQuery {
    pub(super) client_order_id: ClientOrderId,
    pub(super) responsible_clients: IndexSet<ClientId>,
    pub(super) command: GenerateOrderStatusReport,
    pub(super) report: Option<OrderStatusReport>,
    pub(super) filled_qty: Quantity,
}

impl TargetedOrderQuery {
    /// Returns the order identifier for the targeted query.
    pub(crate) const fn client_order_id(&self) -> ClientOrderId {
        self.client_order_id
    }
}

/// Targeted status query result with fills and coverage completeness.
#[derive(Debug)]
pub(crate) struct TargetedOrderReportResult {
    pub(super) client_order_id: ClientOrderId,
    pub(super) report: Option<SourcedOrderStatusReport>,
    pub(super) fills: Vec<FillReport>,
    pub(super) coverage_complete: bool,
}

impl TargetedOrderReportResult {
    fn new(client_order_id: ClientOrderId) -> Self {
        Self {
            client_order_id,
            report: None,
            fills: Vec::new(),
            coverage_complete: true,
        }
    }

    fn missing_client(&mut self, client_id: ClientId) {
        self.coverage_complete = false;
        log::warn!(
            "Cannot run targeted order status query for {}: execution client {client_id} is unavailable",
            self.client_order_id,
        );
    }

    /// Returns whether an order status report is present.
    #[cfg(feature = "node")]
    pub(crate) const fn has_report(&self) -> bool {
        self.report.is_some()
    }
}

/// Order status report paired with its source execution client.
#[derive(Clone, Debug)]
pub(crate) struct SourcedOrderStatusReport {
    pub client_id: ClientId,
    pub report: OrderStatusReport,
}

/// Snapshot and command for one continuous open-order reconciliation check.
#[derive(Clone, Debug)]
pub(crate) struct OpenOrderReportCheck {
    pub command: GenerateOrderStatusReports,
    pub filtered_orders: Vec<OrderAny>,
    pub client_coverage: IndexMap<ClientOrderId, ReportClientCoverage>,
}

/// Prepare-time state and command for one continuous position reconciliation check.
#[derive(Clone, Debug)]
pub struct PositionReportCheck {
    /// The bulk position query.
    pub command: GeneratePositionStatusReports,
    /// Responsible clients by instrument and account.
    pub client_coverage: IndexMap<InstrumentAccountKey, ReportClientCoverage>,
    /// Activity revisions captured before the query.
    pub activity_revisions: IndexMap<InstrumentAccountKey, u64>,
}

/// Fill report request for one instrument, account, and execution client.
#[derive(Debug)]
pub struct PositionFillReportQuery {
    /// The instrument and account to reconcile.
    pub key: InstrumentAccountKey,
    /// The responsible execution client.
    pub client_id: ClientId,
    /// The authoritative fill query.
    pub command: GenerateFillReports,
}

/// Fill queries and discrepancy keys for a position reconciliation check.
#[derive(Debug)]
pub struct PositionFillReportPlan {
    /// Authoritative fill queries that are safe to run.
    pub queries: Vec<PositionFillReportQuery>,
    /// Position keys that still differ from the venue snapshot.
    pub discrepancy_keys: IndexSet<InstrumentAccountKey>,
}

/// Whether a fill is attributable and free of inferred-fill or reconciled-position overlap.
#[derive(Debug)]
pub enum PositionFillReportPreparation {
    /// The report can be applied to the cached execution state.
    Ready,
    /// An active inferred fill prevents authoritative replay.
    InferredOverlap,
    /// A position reconciled from a venue position report already includes the fill.
    SnapshotOverlap,
    /// A hedge fill cannot be assigned to an unambiguous position.
    Unattributed,
}

/// Cached and venue position quantities and report shape for comparison.
pub(super) struct PositionQuantityComparison {
    pub(super) cached_positions: Vec<Position>,
    pub(super) cached_signed_qty: Decimal,
    pub(super) cached_long_qty: Decimal,
    pub(super) cached_short_qty: Decimal,
    pub(super) venue_signed_qty: Decimal,
    pub(super) venue_long_qty: Decimal,
    pub(super) venue_short_qty: Decimal,
    pub(super) nonflat_count: usize,
    pub(super) venue_report: Option<PositionStatusReport>,
    pub(super) venue_has_side_reports: bool,
}

impl PositionQuantityComparison {
    /// Checks net quantities and, when both venue sides are reported, side quantities.
    pub(super) fn quantities_match(&self, tolerance: Decimal) -> bool {
        let net_qty_matches = (self.cached_signed_qty - self.venue_signed_qty).abs() <= tolerance;
        let side_qty_matches = (self.cached_long_qty - self.venue_long_qty).abs() <= tolerance
            && (self.cached_short_qty - self.venue_short_qty).abs() <= tolerance;

        net_qty_matches && (!self.venue_has_side_reports || side_qty_matches)
    }

    /// Classifies venue reports as a single unambiguous position or multiple legs.
    pub(super) fn report_shape(&self) -> PositionReportShape {
        if self.nonflat_count > 1 || self.venue_has_side_reports {
            PositionReportShape::MultiLeg
        } else {
            PositionReportShape::Unambiguous
        }
    }
}

/// Cached fill identities, missing orders, and netting lifecycle boundaries.
pub(super) struct RetainedFillState {
    pub(super) fill_keys: IndexSet<FillKey>,
    pub(super) missing_order_ids: IndexSet<(AccountId, InstrumentId, ClientOrderId)>,
    pub(super) missing_venue_order_ids: IndexSet<(AccountId, InstrumentId, VenueOrderId)>,
    pub(super) netting_lifecycle_starts: IndexMap<AccountInstrumentStrategyKey, UnixNanos>,
}

impl RetainedFillState {
    pub(super) fn fill_precedes_netting_lifecycle(&self, fill: &OrderFilled) -> bool {
        self.netting_lifecycle_starts
            .get(&(fill.account_id, fill.instrument_id, fill.strategy_id))
            .is_some_and(|ts_opened| fill.ts_event < *ts_opened)
    }
}

/// Tracks pending fill identities and their generated reconciliation events.
#[derive(Default)]
pub(super) struct ReconciliationFillQueue {
    pub(super) pending_fill_keys: IndexSet<FillKey>,
    pub(super) event_fill_keys: IndexMap<UUID4, FillKey>,
}

impl ReconciliationFillQueue {
    /// Queues a fill event and records its identity for deduplication.
    pub(super) fn push(
        &mut self,
        events: &mut Vec<OrderEventAny>,
        fill: OrderFilled,
        fill_key: FillKey,
    ) {
        self.pending_fill_keys.insert(fill_key);
        self.event_fill_keys.insert(fill.event_id, fill_key);
        events.push(OrderEventAny::Filled(fill));
    }
}

/// Information about an inflight order check.
#[derive(Clone, Debug)]
pub(super) struct InflightCheck {
    pub command_ids: Vec<UUID4>,
    pub submitted_at: dst::time::Instant,
    pub retry_count: u32,
    // `Instant` debug output is runtime-specific and intentionally only useful
    // as an opaque monotonic offset.
    pub last_query_at: Option<dst::time::Instant>,
}

impl InflightCheck {
    // A resolution without a command ID retires the oldest tracked command
    pub(super) fn remove_command(&mut self, command_id: Option<UUID4>) {
        let index = match command_id {
            Some(command_id) => self.command_ids.iter().position(|id| *id == command_id),
            None => (!self.command_ids.is_empty()).then_some(0),
        };

        if let Some(index) = index {
            self.command_ids.remove(index);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PositionReportShape {
    Unambiguous,
    MultiLeg,
}

/// Retry count and report shape for position reconciliation.
#[derive(Clone, Copy, Debug)]
pub(super) struct PositionReconciliationState {
    pub(super) report_shape: PositionReportShape,
    pub(super) retries: u32,
}

/// Requests targeted order status and missing fills from responsible clients.
pub(crate) async fn request_targeted_order_reports(
    queries: Vec<TargetedOrderQuery>,
    clients: &[&dyn ExecutionClient],
    query_delay: Duration,
) -> Vec<TargetedOrderReportResult> {
    let mut results = Vec::with_capacity(queries.len());
    let mut request_count = 0_usize;

    for mut query in queries {
        let mut result = TargetedOrderReportResult::new(query.client_order_id());

        for &client_id in &query.responsible_clients {
            let Some(client) = report_client(clients, client_id) else {
                result.missing_client(client_id);
                continue;
            };

            if request_count > 0 && !query_delay.is_zero() {
                dst::time::sleep(query_delay).await;
            }

            request_count += 1;

            let response = if let Some(report) = query.report.take() {
                Ok(Some(report))
            } else {
                client.generate_order_status_report(&query.command).await
            };

            let Some(sourced) = targeted_report_response(
                &query,
                client_id,
                response,
                &mut result.coverage_complete,
            ) else {
                continue;
            };

            if let Some(command) = targeted_fill_command(
                &query,
                &sourced.report,
                client.requires_authoritative_fills(),
            ) {
                let response = client.generate_fill_reports(command).await;
                result.fills = targeted_fill_response(query.client_order_id, &sourced, response)
                    .unwrap_or_default();
            }

            result.report = Some(sourced);
            break;
        }

        results.push(result);
    }

    results
}

/// Returns whether all targeted queries complete within their shared collection budget.
///
/// Accepted statuses and fills remain in `results` across later expiry or cancellation.
#[cfg(feature = "node")]
pub(crate) async fn collect_targeted_order_reports(
    queries: Vec<TargetedOrderQuery>,
    clients: Vec<LiveExecutionClient>,
    query_delay: Duration,
    deadline: dst::time::Instant,
    results: Rc<RefCell<Vec<TargetedOrderReportResult>>>,
) -> bool {
    let mut collectors = IndexMap::new();
    let mut request_count = 0_usize;

    for mut query in queries {
        collectors.clear();

        let Some(result) = collect_targeted_order_status(
            &mut query,
            &clients,
            query_delay,
            deadline,
            &mut request_count,
        )
        .await
        else {
            return false;
        };

        let fill_query = result.report.as_ref().and_then(|sourced| {
            let requires_authoritative_fills = clients.iter().any(|client| {
                client.client_id() == sourced.client_id && client.requires_authoritative_fills()
            });

            let command =
                targeted_fill_command(&query, &sourced.report, requires_authoritative_fills)?;
            Some((command, sourced.clone()))
        });

        let result_index = results.borrow().len();
        results.borrow_mut().push(result);

        if let Some((command, sourced)) = fill_query {
            if dst::time::Instant::now() >= deadline {
                return false;
            }

            let receipt = async {
                let collector =
                    ReportCollector::for_client(&mut collectors, &clients, sourced.client_id)
                        .await?;
                collector.fill_reports(command).await
            }
            .await;

            let Some(response) = accept_collected_report(receipt, deadline) else {
                return false;
            };

            if let Some(fills) = targeted_fill_response(query.client_order_id, &sourced, response) {
                results.borrow_mut()[result_index].fills = fills;
            }
        }
    }

    true
}

#[cfg(feature = "node")]
async fn collect_targeted_order_status(
    query: &mut TargetedOrderQuery,
    clients: &[LiveExecutionClient],
    query_delay: Duration,
    deadline: dst::time::Instant,
    request_count: &mut usize,
) -> Option<TargetedOrderReportResult> {
    let mut result = TargetedOrderReportResult::new(query.client_order_id());

    for &client_id in &query.responsible_clients {
        let Some(client) = clients
            .iter()
            .find(|client| client.client_id() == client_id)
        else {
            result.missing_client(client_id);
            continue;
        };

        if *request_count > 0 && !query_delay.is_zero() {
            dst::time::sleep(query_delay).await;
        }

        if dst::time::Instant::now() >= deadline {
            return None;
        }

        *request_count += 1;

        let response = if let Some(report) = query.report.take() {
            Ok(Some(report))
        } else {
            let receipt = client.collect_order_status_report(&query.command).await;

            accept_collected_report(receipt, deadline)?
        };

        result.report =
            targeted_report_response(query, client_id, response, &mut result.coverage_complete);

        if result.report.is_some() {
            break;
        }
    }

    Some(result)
}

#[cfg(feature = "node")]
fn accept_collected_report<T>(
    receipt: anyhow::Result<CollectedReport<T>>,
    deadline: dst::time::Instant,
) -> Option<anyhow::Result<T>> {
    if dst::time::Instant::now() >= deadline {
        return None;
    }

    Some(receipt.and_then(CollectedReport::finish))
}

pub(super) fn report_client<'a>(
    clients: &[&'a dyn ExecutionClient],
    client_id: ClientId,
) -> Option<&'a dyn ExecutionClient> {
    clients
        .iter()
        .copied()
        .find(|client| client.client_id() == client_id)
}

fn targeted_report_response(
    query: &TargetedOrderQuery,
    client_id: ClientId,
    response: anyhow::Result<Option<OrderStatusReport>>,
    coverage_complete: &mut bool,
) -> Option<SourcedOrderStatusReport> {
    match response {
        Ok(Some(report)) if targeted_report_matches(query, &report) => {
            Some(SourcedOrderStatusReport { client_id, report })
        }
        Ok(Some(candidate)) => {
            *coverage_complete = false;
            log::warn!(
                "Ignoring mismatched targeted order status report from {client_id} for {}: client_order_id={:?}, venue_order_id={}, instrument_id={}",
                query.client_order_id,
                candidate.client_order_id,
                candidate.venue_order_id,
                candidate.instrument_id,
            );
            None
        }
        Ok(None) => None,
        Err(e) => {
            *coverage_complete = false;
            log::warn!(
                "Failed targeted order status query from {client_id} for {}: {e}",
                query.client_order_id
            );
            None
        }
    }
}

fn targeted_fill_command(
    query: &TargetedOrderQuery,
    report: &OrderStatusReport,
    requires_authoritative_fills: bool,
) -> Option<GenerateFillReports> {
    if !order_report_has_missing_fills(report, query.filled_qty, requires_authoritative_fills) {
        return None;
    }

    let mut command = GenerateFillReports::new(
        UUID4::new(),
        query.command.ts_init,
        Some(report.instrument_id),
        Some(report.venue_order_id),
        None,
        None,
        None,
        Some(query.command.command_id),
        None,
    );

    command.log_receipt_level = LogLevel::Debug;
    Some(command)
}

fn targeted_fill_response(
    client_order_id: ClientOrderId,
    sourced: &SourcedOrderStatusReport,
    response: anyhow::Result<Vec<FillReport>>,
) -> Option<Vec<FillReport>> {
    match response {
        Ok(fills) => Some(
            fills
                .into_iter()
                .filter(|fill| targeted_fill_matches(&sourced.report, fill))
                .collect(),
        ),
        Err(e) => {
            let client_id = sourced.client_id;
            log::warn!("Failed fill report query from {client_id} for {client_order_id}: {e}");
            None
        }
    }
}

fn targeted_fill_matches(report: &OrderStatusReport, fill: &FillReport) -> bool {
    fill.account_id == report.account_id
        && fill.instrument_id == report.instrument_id
        && fill.venue_order_id == report.venue_order_id
        && report.order_side.is_none_or(|side| fill.order_side == side)
}

/// Checks whether cached order status, filled quantity, and report fields match.
pub(super) fn is_exact_order_match(order: &OrderAny, report: &OrderStatusReport) -> bool {
    order.status() == report.order_status
        && order.filled_qty() == report.filled_qty
        && !should_reconciliation_update(order, report)
}

fn targeted_report_matches(query: &TargetedOrderQuery, report: &OrderStatusReport) -> bool {
    let instrument_matches = query
        .command
        .instrument_id
        .is_none_or(|instrument_id| report.instrument_id == instrument_id);
    let order_matches = report.client_order_id == Some(query.client_order_id)
        || query
            .command
            .venue_order_id
            .is_some_and(|venue_order_id| report.venue_order_id == venue_order_id);

    instrument_matches && order_matches
}

/// Checks whether a report needs authoritative fills before status reconciliation.
pub(super) fn order_report_has_missing_fills(
    report: &OrderStatusReport,
    cached_filled_qty: Quantity,
    requires_authoritative_fills: bool,
) -> bool {
    report.filled_qty > cached_filled_qty
        && (requires_authoritative_fills
            || matches!(
                report.order_status,
                OrderStatus::Canceled | OrderStatus::Expired
            ))
}

/// Builds an order report from fills sharing the same order and venue position.
///
/// # Errors
///
/// Returns an error if fills are empty or inconsistent, instrument metadata does not match, or
/// aggregate quantities or prices cannot be represented.
pub(super) fn create_orphan_fill_order_report(
    fills: &[&FillReport],
    instrument: &InstrumentAny,
) -> anyhow::Result<OrderStatusReport> {
    let Some((first, remaining)) = fills.split_first() else {
        anyhow::bail!("fill group is empty");
    };

    let venue_position_id = first
        .venue_position_id
        .ok_or_else(|| anyhow::anyhow!("venue position ID is missing"))?;

    let mut ts_accepted = first.ts_event;
    let mut ts_last = first.ts_event;
    let mut ts_init = first.ts_init;

    for fill in remaining {
        anyhow::ensure!(
            fill.account_id == first.account_id,
            "account ID differs across fill group"
        );
        anyhow::ensure!(
            fill.instrument_id == first.instrument_id,
            "instrument ID differs across fill group"
        );
        anyhow::ensure!(
            fill.venue_order_id == first.venue_order_id,
            "venue order ID differs across fill group"
        );
        anyhow::ensure!(
            fill.client_order_id == first.client_order_id,
            "client order ID differs across fill group"
        );
        anyhow::ensure!(
            fill.order_side == first.order_side,
            "order side differs across fill group"
        );
        anyhow::ensure!(
            fill.venue_position_id == first.venue_position_id,
            "venue position ID differs across fill group"
        );

        ts_accepted = ts_accepted.min(fill.ts_event);
        ts_last = ts_last.max(fill.ts_event);
        ts_init = ts_init.max(fill.ts_init);
    }

    anyhow::ensure!(
        first.instrument_id == instrument.id(),
        "instrument metadata does not match fill group"
    );

    let (quantity, notional) = fills.iter().try_fold(
        (Decimal::ZERO, Decimal::ZERO),
        |(quantity, notional), fill| {
            let fill_quantity = fill.last_qty.as_decimal();

            let quantity = quantity.checked_add(fill_quantity).ok_or_else(|| {
                anyhow::anyhow!("fill quantity overflow while aggregating fill group")
            })?;

            let fill_notional = fill_quantity
                .checked_mul(fill.last_px.as_decimal())
                .ok_or_else(|| {
                    anyhow::anyhow!("fill notional overflow while aggregating fill group")
                })?;

            let notional = notional.checked_add(fill_notional).ok_or_else(|| {
                anyhow::anyhow!("fill notional overflow while aggregating fill group")
            })?;

            Ok::<_, anyhow::Error>((quantity, notional))
        },
    )?;

    anyhow::ensure!(
        quantity > Decimal::ZERO,
        "fill group quantity is not positive"
    );

    let order_qty = Quantity::from_decimal_dp(quantity, instrument.size_precision())?;
    let avg_px = notional
        .checked_div(quantity)
        .ok_or_else(|| anyhow::anyhow!("fill group average price is not representable"))?;

    let report = OrderStatusReport::new(
        first.account_id,
        first.instrument_id,
        first.client_order_id,
        first.venue_order_id,
        first.order_side.into(),
        OrderType::Market,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        order_qty,
        order_qty,
        ts_accepted,
        ts_last,
        ts_init,
        None,
    )
    .with_avg_px(avg_px)
    .with_venue_position_id(venue_position_id);

    Ok(report)
}

pub(super) fn order_fill_key(fill: &OrderFilled) -> FillKey {
    (fill.account_id, fill.instrument_id, fill.trade_id)
}

pub(super) fn fill_report_key(report: &FillReport) -> FillKey {
    (report.account_id, report.instrument_id, report.trade_id)
}

/// Checks whether a fill belongs in the retained position projection.
pub(super) fn should_project_fill(
    fill: &OrderFilled,
    retained_fill_state: &RetainedFillState,
    reported_fill_keys: &IndexSet<FillKey>,
    order_only_ids: &IndexSet<VenueOrderId>,
    order_only_fill_keys: &IndexSet<FillKey>,
) -> bool {
    let fill_key = order_fill_key(fill);
    if retained_fill_state.fill_keys.contains(&fill_key)
        || order_only_ids.contains(&fill.venue_order_id)
        || order_only_fill_keys.contains(&fill_key)
    {
        return true;
    }

    let order_missing = retained_fill_state.missing_order_ids.contains(&(
        fill.account_id,
        fill.instrument_id,
        fill.client_order_id,
    )) || retained_fill_state.missing_venue_order_ids.contains(&(
        fill.account_id,
        fill.instrument_id,
        fill.venue_order_id,
    ));

    if order_missing && !reported_fill_keys.contains(&fill_key) {
        return true;
    }

    retained_fill_state.fill_precedes_netting_lifecycle(fill)
}

/// Sorts reconciliation events by event time while keeping each venue order's lifecycle events
/// ahead of later events generated for that same venue order.
///
/// Fills sort by their own event time. A report's acceptance time can postdate its own
/// trigger, fills, or terminal completion time when the venue reports a last update time or
/// the adapter uses the reconciliation time, so any non-fill event sorts no later than the
/// earliest event that follows it for the same client and venue order. Events of other venue
/// orders, including a replaced order that shares the client order ID, keep their own times.
pub(super) fn sort_reconciliation_events(events: &mut Vec<OrderEventAny>) {
    let mut earliest_later: IndexMap<(ClientOrderId, Option<VenueOrderId>), UnixNanos> =
        IndexMap::new();
    let mut keys = vec![UnixNanos::default(); events.len()];

    for (index, event) in events.iter().enumerate().rev() {
        let venue_order = (event.client_order_id(), event.venue_order_id());
        let ts_event = event.ts_event();
        let earliest = earliest_later.entry(venue_order).or_insert(ts_event);
        *earliest = (*earliest).min(ts_event);

        keys[index] = if matches!(event, OrderEventAny::Filled(_)) {
            ts_event
        } else {
            *earliest
        };
    }

    let mut keyed: Vec<(UnixNanos, OrderEventAny)> =
        keys.into_iter().zip(events.drain(..)).collect();
    keyed.sort_by_key(|(key, _)| *key);
    events.extend(keyed.into_iter().map(|(_, event)| event));
}

/// Checks active fill history for deterministic inferred reconciliation IDs.
///
/// Replays the order only when an active reconciliation fill has the inferred ID format.
///
/// # Errors
///
/// Returns an error if the order requires replay and its cached history cannot be replayed.
pub(super) fn has_active_inferred_fill(order: &OrderAny) -> anyhow::Result<bool> {
    Ok(!inferred_reconciliation_trade_ids(order)?.is_empty())
}

pub(super) fn resolve_incremental_fill_commission(
    order: &OrderAny,
    report: &OrderStatusReport,
    instrument: Option<&InstrumentAny>,
    client: Option<&dyn ExecutionClient>,
) -> anyhow::Result<Option<Money>> {
    if report.filled_qty <= order.filled_qty() {
        return Ok(None);
    }

    let Some(instrument) = instrument else {
        return Ok(None);
    };

    let fill_qty = report.filled_qty - order.filled_qty();
    let price_and_liquidity =
        incremental_inferred_fill_price_and_liquidity(order, report, instrument);
    resolve_inferred_fill_commission(fill_qty, price_and_liquidity, instrument, client)
}

/// Calculates inferred-fill commission using the responsible execution client.
///
/// # Errors
///
/// Returns an error if the client is unavailable or commission calculation fails.
pub(super) fn resolve_inferred_fill_commission(
    fill_qty: Quantity,
    price_and_liquidity: Option<(Price, LiquiditySide)>,
    instrument: &InstrumentAny,
    client: Option<&dyn ExecutionClient>,
) -> anyhow::Result<Option<Money>> {
    let Some(client) = client else {
        anyhow::bail!("responsible execution client is unavailable");
    };

    let Some((last_px, liquidity_side)) = price_and_liquidity else {
        return Ok(None);
    };

    client.calculate_commission(instrument, fill_qty, last_px, liquidity_side)
}

/// Resolves position-report coverage by account, falling back to venue clients.
pub(crate) fn resolve_position_report_client_coverage(
    key: InstrumentAccountKey,
    clients: &[&dyn ExecutionClient],
) -> ReportClientCoverage {
    let client_ids = responsible_client_ids(Some(key.1), key.0.venue, clients);
    if client_ids.is_empty() {
        ReportClientCoverage::Unresolved
    } else if clients.iter().any(|client| {
        client_ids.contains(&client.client_id()) && !client.provides_bulk_position_coverage(key.0)
    }) {
        ReportClientCoverage::Unavailable(client_ids)
    } else {
        ReportClientCoverage::Resolved(client_ids)
    }
}

/// Returns the account's clients, falling back to clients handling the venue.
pub(super) fn responsible_client_ids(
    account_id: Option<AccountId>,
    venue: Venue,
    clients: &[&dyn ExecutionClient],
) -> IndexSet<ClientId> {
    if let Some(account_id) = account_id {
        let account_clients = clients
            .iter()
            .filter(|client| client.account_id() == account_id)
            .map(|client| client.client_id())
            .collect::<IndexSet<_>>();

        if !account_clients.is_empty() {
            return account_clients;
        }
    }

    clients
        .iter()
        .filter(|client| client.handles_order_venue(venue))
        .map(|client| client.client_id())
        .collect()
}

// Weights positive entry prices by quantity, using the harmonic mean for inverse notional
pub(super) fn position_avg_px<'a>(
    positions: impl IntoIterator<Item = &'a Position>,
    divides_notional_by_price: bool,
) -> Option<Decimal> {
    let entries = positions.into_iter().filter_map(|position| {
        let qty = position.signed_decimal_qty().abs();
        let px = position.avg_px_open;
        (qty > Decimal::ZERO && px > Decimal::ZERO).then_some((qty, px))
    });

    weighted_entry_px(entries.map(Some), divides_notional_by_price).map(|(_, px)| px)
}

// Absent entries make the weighted entry price unknown
pub(super) fn weighted_entry_px(
    entries: impl Iterator<Item = Option<(Decimal, Decimal)>>,
    divides_notional_by_price: bool,
) -> Option<(Decimal, Decimal)> {
    let mut entries = entries.peekable();
    let first = entries.next()??;
    if divides_notional_by_price && entries.peek().is_none() {
        return Some(first);
    }

    let mut total_qty = Decimal::ZERO;
    let mut total_value = Decimal::ZERO;

    for entry in [Some(first)].into_iter().chain(entries) {
        let (qty, px) = entry?;
        total_qty += qty;
        total_value += if divides_notional_by_price {
            qty.checked_div(px)?
        } else {
            qty * px
        };
    }

    let px = if divides_notional_by_price {
        total_qty.checked_div(total_value)?
    } else {
        total_value / total_qty
    };

    Some((total_qty, px))
}

/// Aggregates signed quantities into net, long, and absolute short totals.
pub(super) fn position_qty_aggregates(
    signed_quantities: impl Iterator<Item = Decimal>,
) -> (Decimal, Decimal, Decimal) {
    signed_quantities.fold(
        (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO),
        |(net, long, short), qty| {
            if qty > Decimal::ZERO {
                (net + qty, long + qty, short)
            } else {
                (net + qty, long, short + qty.abs())
            }
        },
    )
}

pub(super) fn position_crosses_zero(cached_signed_qty: Decimal, venue_signed_qty: Decimal) -> bool {
    (cached_signed_qty > Decimal::ZERO && venue_signed_qty < Decimal::ZERO)
        || (cached_signed_qty < Decimal::ZERO && venue_signed_qty > Decimal::ZERO)
}

/// Returns the reports without duplicates, logging a warning for each one removed.
///
/// Reports are duplicates when they match apart from the locally assigned report ID and
/// initialization timestamp. Keeps the first occurrence of each report in input order.
pub(super) fn distinct_position_reports(
    reports: Vec<PositionStatusReport>,
) -> Vec<PositionStatusReport> {
    let mut distinct_reports: Vec<PositionStatusReport> = Vec::with_capacity(reports.len());
    for report in reports {
        let is_duplicate = distinct_reports.iter().any(|distinct| {
            let mut normalized = distinct.clone();
            normalized.report_id = report.report_id;
            normalized.ts_init = report.ts_init;
            normalized == report
        });

        if is_duplicate {
            log::warn!("Duplicate position report for {}", report.instrument_id);
            continue;
        }

        distinct_reports.push(report);
    }

    distinct_reports
}

/// Builds a filled market-order report that moves a position by `quantity` on `order_side`.
#[expect(clippy::too_many_arguments)]
pub(super) fn create_position_reconciliation_report(
    instrument: &InstrumentAny,
    account_id: AccountId,
    order_side: OrderSide,
    quantity: Quantity,
    avg_px: Decimal,
    venue_position_id: Option<PositionId>,
    tag: Option<&str>,
    ts_now: UnixNanos,
    venue_ts_last: UnixNanos,
) -> OrderStatusReport {
    let instrument_id = instrument.id();
    let fill_price = Price::from_decimal_dp(avg_px, instrument.price_precision()).ok();
    let venue_order_id = create_position_reconciliation_venue_order_id(
        account_id,
        instrument_id,
        order_side,
        OrderType::Market,
        quantity,
        fill_price,
        venue_position_id,
        tag,
        venue_ts_last,
    );

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        None,
        venue_order_id,
        order_side.into(),
        OrderType::Market,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        quantity,
        quantity,
        ts_now,
        ts_now,
        ts_now,
        None,
    )
    .with_avg_px(avg_px);

    if let Some(venue_position_id) = venue_position_id {
        report = report.with_venue_position_id(venue_position_id);
    }

    report
}

/// Builds a terminal reconciliation update closing an open order whose fills already reached
/// or exceeded its confirmed quantity without altering the confirmed terms.
pub(super) fn create_reconciliation_filled_update(
    order: &OrderAny,
    ts_now: UnixNanos,
) -> OrderEventAny {
    OrderEventAny::Updated(OrderUpdated::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.quantity(),
        UUID4::new(),
        ts_now,
        ts_now,
        true, // reconciliation
        order.venue_order_id(),
        order.account_id(),
        None, // price (preserve existing price / protection_price)
        None, // trigger_price (preserve existing trigger_price)
        None, // protection_price
        order.is_quote_quantity(),
        None,
    ))
}

/// Builds a reconciliation cancel for an order resolved without a venue status report.
pub(super) fn create_reconciliation_canceled(
    order: &OrderAny,
    reason: Option<&str>,
    ts_now: UnixNanos,
) -> OrderEventAny {
    OrderEventAny::Canceled(OrderCanceled::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        UUID4::new(),
        ts_now,
        ts_now,
        true, // reconciliation
        order.venue_order_id(),
        order.account_id(),
        reason.map(Ustr::from),
        None,
    ))
}

/// Builds the reconciliation rejections which restore an order's status from before its
/// pending cancel and modify commands.
pub(super) fn create_reconciliation_command_rejections(
    order: &OrderAny,
    reason: &str,
    ts_now: UnixNanos,
) -> Vec<OrderEventAny> {
    let mut events = Vec::new();

    if order.has_pending_cancel_command() {
        let rejected = OrderCancelRejected::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            Ustr::from(reason),
            UUID4::new(),
            ts_now,
            ts_now,
            true, // reconciliation
            order.venue_order_id(),
            order.account_id(),
            None,
        );

        events.push(OrderEventAny::CancelRejected(rejected));
    }

    if order.has_pending_update_command() {
        let rejected = OrderModifyRejected::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            Ustr::from(reason),
            UUID4::new(),
            ts_now,
            ts_now,
            true, // reconciliation
            order.venue_order_id(),
            order.account_id(),
            None,
        );

        events.push(OrderEventAny::ModifyRejected(rejected));
    }

    events
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::RefCell;

    use nautilus_core::Params;
    use nautilus_execution::reconciliation::inferred_fill_price_and_liquidity;
    use nautilus_model::{
        accounts::AccountAny,
        enums::{OmsType, PositionSide},
        events::OrderTriggered,
        identifiers::Venue,
        instruments::stubs::crypto_perpetual_ethusdt,
        orders::{OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{AccountBalance, Currency, MarginBalance, quantity::QUANTITY_MAX},
    };
    use proptest::prelude::*;
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    #[cfg(feature = "node")]
    mod targeted_collection {
        use std::{
            cell::Cell,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };

        use futures_util::FutureExt;
        use nautilus_common::clients::ExecutionReportTask;

        use super::*;

        type CollectionEvent = (&'static str, ClientId, dst::time::Instant);

        #[derive(Clone, Debug, Default)]
        struct CollectionState {
            events: Rc<RefCell<Vec<CollectionEvent>>>,
            commands: Rc<RefCell<Vec<GenerateFillReports>>>,
            started: Arc<AtomicUsize>,
            status_finished: Rc<Cell<usize>>,
            fill_finished: Rc<Cell<usize>>,
        }

        #[derive(Debug)]
        struct CollectionClient {
            id: ClientId,
            report: Option<OrderStatusReport>,
            fills: Vec<FillReport>,
            state: CollectionState,
            worker: bool,
            release_at: usize,
            release: Arc<tokio::sync::Notify>,
        }

        impl CollectionClient {
            fn status_task(&self) -> ExecutionReportTask<Option<OrderStatusReport>> {
                self.state
                    .events
                    .borrow_mut()
                    .push(("status", self.id, dst::time::Instant::now()));
                let state = self.state.clone();
                let started = self.state.started.clone();
                let report = self.report.clone();
                let release_at = self.release_at;
                let release = self.release.clone();

                ExecutionReportTask::new(
                    async move {
                        if started.fetch_add(1, Ordering::SeqCst) + 1 == release_at {
                            release.notified().await;
                        }

                        Ok(report)
                    },
                    move |report| {
                        state.status_finished.set(state.status_finished.get() + 1);
                        Ok(report)
                    },
                )
            }

            fn fill_task(&self, cmd: &GenerateFillReports) -> ExecutionReportTask<Vec<FillReport>> {
                self.state
                    .events
                    .borrow_mut()
                    .push(("fills", self.id, dst::time::Instant::now()));
                self.state.commands.borrow_mut().push(cmd.clone());
                let state = self.state.clone();
                let started = self.state.started.clone();
                let reports = self.fills.clone();
                let release_at = self.release_at;
                let release = self.release.clone();

                ExecutionReportTask::new(
                    async move {
                        if started.fetch_add(1, Ordering::SeqCst) + 1 == release_at {
                            release.notified().await;
                        }

                        Ok(reports)
                    },
                    move |reports| {
                        state.fill_finished.set(state.fill_finished.get() + 1);
                        Ok(reports)
                    },
                )
            }
        }

        #[async_trait::async_trait(?Send)]
        impl ExecutionClient for CollectionClient {
            fn is_connected(&self) -> bool {
                true
            }

            fn client_id(&self) -> ClientId {
                self.id
            }

            fn account_id(&self) -> AccountId {
                AccountId::from("TEST-001")
            }

            fn venue(&self) -> Venue {
                Venue::from("BINANCE")
            }

            fn oms_type(&self) -> OmsType {
                OmsType::Netting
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
                _: Option<nautilus_core::Params>,
            ) -> anyhow::Result<()> {
                Ok(())
            }

            fn generate_order_status_report_task(
                &self,
                _: &GenerateOrderStatusReport,
            ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
                self.worker.then(|| self.status_task())
            }

            async fn generate_order_status_report(
                &self,
                _: &GenerateOrderStatusReport,
            ) -> anyhow::Result<Option<OrderStatusReport>> {
                let task = self.status_task();
                task.collection.await;
                (task.finish)()
            }

            fn generate_fill_reports_task(
                &self,
                cmd: &GenerateFillReports,
            ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
                self.worker.then(|| self.fill_task(cmd))
            }

            async fn generate_fill_reports(
                &self,
                cmd: GenerateFillReports,
            ) -> anyhow::Result<Vec<FillReport>> {
                let task = self.fill_task(&cmd);
                task.collection.await;
                (task.finish)()
            }
        }

        fn query() -> TargetedOrderQuery {
            TargetedOrderQuery {
                client_order_id: ClientOrderId::from("O-TARGETED"),
                responsible_clients: IndexSet::from([ClientId::from("A")]),
                command: GenerateOrderStatusReport::new(
                    UUID4::new(),
                    UnixNanos::from(123),
                    Some(InstrumentId::from("ETHUSDT-PERP.BINANCE")),
                    Some(ClientOrderId::from("O-TARGETED")),
                    Some(VenueOrderId::from("V-TARGETED")),
                    None,
                    None,
                    None,
                ),
                report: None,
                filled_qty: Quantity::from("0.0"),
            }
        }

        fn report() -> OrderStatusReport {
            let mut report = OrderStatusReport::new(
                AccountId::from("TEST-001"),
                InstrumentId::from("ETHUSDT-PERP.BINANCE"),
                Some(ClientOrderId::from("O-TARGETED")),
                VenueOrderId::from("V-TARGETED"),
                Some(OrderSide::Buy),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::Canceled,
                Quantity::from("3.0"),
                Quantity::from("1.0"),
                UnixNanos::from(11),
                UnixNanos::from(22),
                UnixNanos::from(33),
                None,
            );

            report.report_id = UUID4::from("00000000-0000-4000-8000-000000000011");
            report
        }

        fn fill() -> FillReport {
            let mut report = FillReport::new(
                AccountId::from("TEST-001"),
                InstrumentId::from("ETHUSDT-PERP.BINANCE"),
                VenueOrderId::from("V-TARGETED"),
                TradeId::from("T-TARGETED"),
                OrderSide::Buy,
                Quantity::from("1.0"),
                Price::from("101.0"),
                Money::from("0.25 USDT"),
                LiquiditySide::Taker,
                Some(ClientOrderId::from("O-TARGETED")),
                None,
                UnixNanos::from(21),
                UnixNanos::from(31),
                None,
            );

            report.report_id = UUID4::from("00000000-0000-4000-8000-000000000022");
            report
        }

        fn client(state: &CollectionState, worker: bool, release_at: usize) -> CollectionClient {
            CollectionClient {
                id: ClientId::from("A"),
                report: Some(report()),
                fills: vec![fill()],
                state: state.clone(),
                worker,
                release_at,
                release: Arc::new(tokio::sync::Notify::new()),
            }
        }

        #[cfg_attr(
            all(feature = "simulation", madsim),
            allow(
                clippy::unused_async,
                reason = "the Tokio clock requires an awaitable advance operation"
            )
        )]
        async fn advance(duration: Duration) {
            #[cfg(all(feature = "simulation", madsim))]
            madsim::time::advance(duration);
            #[cfg(not(all(feature = "simulation", madsim)))]
            tokio::time::advance(duration).await;
        }

        #[rstest]
        #[cfg_attr(
            not(all(feature = "simulation", madsim)),
            tokio::test(start_paused = true)
        )]
        #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
        async fn test_targeted_collection_preserves_schedule_and_first_match(
            #[values(false, true)] worker: bool,
        ) {
            let state = CollectionState::default();
            let mut a = client(&state, worker, 0);
            a.report = None;
            let mut b = client(&state, worker, 0);
            b.id = ClientId::from("B");
            let mut c = client(&state, worker, 0);
            c.id = ClientId::from("C");
            let clients = vec![a, b, c]
                .into_iter()
                .map(|c| LiveExecutionClient::new(Box::new(c)))
                .collect::<Vec<_>>();
            let mut query = query();
            query.responsible_clients = IndexSet::from([
                ClientId::from("MISSING"),
                ClientId::from("A"),
                ClientId::from("B"),
                ClientId::from("C"),
            ]);
            let command_id = query.command.command_id;
            let results = Rc::new(RefCell::new(Vec::new()));
            let start = dst::time::Instant::now();
            assert!(
                collect_targeted_order_reports(
                    vec![query.clone(), query],
                    clients,
                    Duration::from_millis(10),
                    start + Duration::from_secs(1),
                    results.clone()
                )
                .await
            );

            let events = state
                .events
                .borrow()
                .iter()
                .map(|(kind, id, ts)| {
                    let elapsed = ts.duration_since(start);
                    // Simulated worker wakeups add nanoseconds to millisecond pacing
                    #[cfg(all(feature = "simulation", madsim))]
                    let elapsed = Duration::from_millis(elapsed.as_millis().try_into().unwrap());
                    (*kind, *id, elapsed)
                })
                .collect::<Vec<_>>();

            assert_eq!(
                events,
                vec![
                    ("status", ClientId::from("A"), Duration::ZERO),
                    ("status", ClientId::from("B"), Duration::from_millis(10)),
                    ("fills", ClientId::from("B"), Duration::from_millis(10)),
                    ("status", ClientId::from("A"), Duration::from_millis(20)),
                    ("status", ClientId::from("B"), Duration::from_millis(30)),
                    ("fills", ClientId::from("B"), Duration::from_millis(30))
                ]
            );
            let results = results.borrow();
            assert_eq!(results.len(), 2);

            for result in results.iter() {
                assert_eq!(result.client_order_id, ClientOrderId::from("O-TARGETED"));
                let sourced = result.report.as_ref().unwrap();
                assert_eq!(sourced.client_id, ClientId::from("B"));
                assert_eq!(sourced.report, report());
                assert!(!result.coverage_complete);
            }

            assert_eq!(results[0].fills, vec![fill()]);
            assert_eq!(results[1].fills, vec![fill()]);

            for cmd in state.commands.borrow().iter() {
                assert_eq!(cmd.correlation_id, Some(command_id));
                assert_eq!(cmd.ts_init, UnixNanos::from(123));
                assert_eq!(cmd.instrument_id, Some(fill().instrument_id));
                assert_eq!(cmd.venue_order_id, Some(fill().venue_order_id));
                assert_eq!(cmd.start, None);
                assert_eq!(cmd.end, None);
                assert_eq!(cmd.params, None);
                assert_eq!(cmd.causation_id, None);
                assert_eq!(cmd.log_receipt_level, LogLevel::Debug);
            }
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
        async fn test_targeted_collection_strict_stage_deadline(#[case] offset: i64) {
            let state = CollectionState::default();
            let c = LiveExecutionClient::new(Box::new(client(&state, true, 0)));
            let deadline = dst::time::Instant::now() + Duration::from_secs(1);

            let receipt = c
                .collect_order_status_report(&query().command)
                .await
                .unwrap();

            let boundary = if offset < 0 {
                deadline.checked_sub(Duration::from_nanos(1)).unwrap()
            } else {
                deadline + Duration::from_nanos(offset.unsigned_abs())
            };

            advance(boundary.saturating_duration_since(dst::time::Instant::now())).await;
            assert_eq!(dst::time::Instant::now(), boundary);
            assert_eq!(
                accept_collected_report(Ok(receipt), deadline).map(|result| result.unwrap()),
                (offset < 0).then(|| Some(report()))
            );
            assert_eq!(state.status_finished.get(), usize::from(offset < 0));
            assert_eq!(state.fill_finished.get(), 0);
        }

        #[rstest]
        #[case::account("account")]
        #[case::instrument("instrument")]
        #[case::venue_order("venue_order")]
        #[case::side("side")]
        #[cfg_attr(
            not(all(feature = "simulation", madsim)),
            tokio::test(start_paused = true)
        )]
        #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
        async fn test_targeted_collection_filters_fill_scope(#[case] field: &str) {
            let state = CollectionState::default();
            let mut c = client(&state, true, 0);
            let mut other = fill();
            match field {
                "account" => other.account_id = AccountId::from("OTHER-002"),
                "instrument" => other.instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                "venue_order" => other.venue_order_id = VenueOrderId::from("V-OTHER"),
                "side" => other.order_side = OrderSide::Sell,
                _ => unreachable!(),
            }

            c.fills.push(other);
            let results = Rc::new(RefCell::new(Vec::new()));
            assert!(
                collect_targeted_order_reports(
                    vec![query()],
                    vec![LiveExecutionClient::new(Box::new(c))],
                    Duration::ZERO,
                    dst::time::Instant::now() + Duration::from_secs(1),
                    results.clone()
                )
                .await
            );
            assert_eq!(results.borrow()[0].fills, vec![fill()]);
        }

        #[rstest]
        #[case::status(1)]
        #[case::fills(2)]
        #[cfg_attr(
            not(all(feature = "simulation", madsim)),
            tokio::test(start_paused = true)
        )]
        #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
        async fn test_targeted_collection_preserves_original_budget(#[case] release_at: usize) {
            let state = CollectionState::default();
            let c = client(&state, true, release_at);
            let release = c.release.clone();
            let clients = vec![LiveExecutionClient::new(Box::new(c))];
            let results = Rc::new(RefCell::new(Vec::new()));
            let deadline = dst::time::Instant::now() + Duration::from_millis(100);
            let mut request = Box::pin(collect_targeted_order_reports(
                vec![query()],
                clients,
                Duration::ZERO,
                deadline,
                results.clone(),
            ));
            advance(Duration::from_millis(60)).await;

            while state.started.load(Ordering::SeqCst) < release_at {
                assert!(request.as_mut().now_or_never().is_none());
                tokio::task::yield_now().await;
            }

            advance(Duration::from_millis(40)).await;
            release.notify_one();
            assert!(!request.await);
            assert_eq!(state.status_finished.get(), usize::from(release_at == 2));
            assert_eq!(state.fill_finished.get(), 0);
            let results = results.borrow();
            assert_eq!(results.len(), usize::from(release_at == 2));

            if release_at == 2 {
                assert_eq!(results[0].report.as_ref().unwrap().report, report());
                assert!(results[0].fills.is_empty());
            }
        }
    }

    #[rstest]
    #[case::tracked(3, Some(1), vec![0, 2])]
    #[case::untracked(3, Some(3), vec![0, 1, 2])]
    #[case::uncorrelated(3, None, vec![1, 2])]
    #[case::uncorrelated_empty(0, None, vec![])]
    fn test_inflight_check_remove_command(
        #[case] tracked: usize,
        #[case] command: Option<usize>,
        #[case] expected: Vec<usize>,
    ) {
        let ids: Vec<UUID4> = (0..4).map(|_| UUID4::new()).collect();

        let mut check = InflightCheck {
            command_ids: ids[..tracked].to_vec(),
            submitted_at: dst::time::Instant::now(),
            retry_count: 0,
            last_query_at: None,
        };

        let command_id = command.map(|idx| ids[idx]);

        check.remove_command(command_id);

        let expected: Vec<UUID4> = expected.into_iter().map(|idx| ids[idx]).collect();
        assert_eq!(check.command_ids, expected);
    }

    #[rstest]
    #[tokio::test]
    async fn test_targeted_reports_missing_client_marks_coverage_incomplete(
        #[values(false, true)] missing_first: bool,
    ) {
        let client = CommissionStubClient::new(CommissionOutcome::NoOverride);
        let missing_id = ClientId::from("MISSING");
        let mut responsible_clients = vec![client.client_id(), missing_id];
        if missing_first {
            responsible_clients.reverse();
        }

        let client_order_id = ClientOrderId::from("O-MISSING-CLIENT");

        let query = TargetedOrderQuery {
            client_order_id,
            responsible_clients: responsible_clients.into_iter().collect(),
            command: GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::from(123),
                Some(InstrumentId::from("ETHUSDT-PERP.BINANCE")),
                Some(client_order_id),
                Some(VenueOrderId::from("V-MISSING-CLIENT")),
                None,
                None,
                None,
            ),
            report: None,
            filled_qty: Quantity::from("0.0"),
        };

        let results = request_targeted_order_reports(vec![query], &[&client], Duration::ZERO).await;

        assert_eq!(results.len(), 1);
        let result = &results[0];
        assert_eq!(result.client_order_id, client_order_id);
        assert!(result.report.is_none());
        assert!(result.fills.is_empty());
        assert!(!result.coverage_complete);
    }

    /// Configured result of a stub commission calculation.
    #[derive(Clone)]
    pub(crate) enum CommissionOutcome {
        Value(Money),
        NoOverride,
        Failure,
    }

    /// Execution client that records commission inputs and returns a configured result.
    pub(crate) struct CommissionStubClient {
        outcome: CommissionOutcome,
        seen: RefCell<Option<(Quantity, Price, LiquiditySide)>>,
        pub(crate) requires_authoritative_fills: bool,
    }

    impl CommissionStubClient {
        /// Creates a client with the specified commission result.
        pub(crate) fn new(outcome: CommissionOutcome) -> Self {
            Self {
                outcome,
                seen: RefCell::new(None),
                requires_authoritative_fills: false,
            }
        }

        /// Returns the last recorded commission inputs.
        pub(crate) fn seen(&self) -> Option<(Quantity, Price, LiquiditySide)> {
            *self.seen.borrow()
        }

        /// Clears the recorded commission inputs.
        pub(crate) fn clear_seen(&self) {
            *self.seen.borrow_mut() = None;
        }
    }

    #[async_trait::async_trait(?Send)]
    impl ExecutionClient for CommissionStubClient {
        fn requires_authoritative_fills(&self) -> bool {
            self.requires_authoritative_fills
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn client_id(&self) -> ClientId {
            ClientId::from("STUB")
        }

        fn account_id(&self) -> AccountId {
            AccountId::from("STUB-001")
        }

        fn venue(&self) -> Venue {
            Venue::from("STUB")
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

        fn calculate_commission(
            &self,
            _instrument: &InstrumentAny,
            last_qty: Quantity,
            last_px: Price,
            liquidity_side: LiquiditySide,
        ) -> anyhow::Result<Option<Money>> {
            *self.seen.borrow_mut() = Some((last_qty, last_px, liquidity_side));

            match &self.outcome {
                CommissionOutcome::Value(money) => Ok(Some(*money)),
                CommissionOutcome::NoOverride => Ok(None),
                CommissionOutcome::Failure => {
                    anyhow::bail!("commission is not representable as Money")
                }
            }
        }
    }

    fn commission_fixtures() -> (OrderAny, OrderStatusReport, InstrumentAny) {
        let instrument = crypto_perpetual_ethusdt();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.00"))
            .build();
        let report = OrderStatusReport::new(
            AccountId::from("STUB-001"),
            instrument.id(),
            Some(order.client_order_id()),
            VenueOrderId::from("V-1"),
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

        (order, report, InstrumentAny::CryptoPerpetual(instrument))
    }

    #[rstest]
    fn test_create_orphan_fill_order_report_preserves_aggregate_fields() {
        let (instrument, fills) = orphan_fill_fixtures();
        let reports = fills.iter().collect::<Vec<_>>();

        let report = create_orphan_fill_order_report(&reports, &instrument).unwrap();
        let expected = OrderStatusReport::new(
            AccountId::from("STUB-001"),
            instrument.id(),
            Some(ClientOrderId::from("O-ORPHAN")),
            VenueOrderId::from("V-ORPHAN"),
            OrderSide::Buy.into(),
            OrderType::Market,
            TimeInForce::Gtc,
            OrderStatus::Filled,
            Quantity::from("4.000"),
            Quantity::from("4.000"),
            UnixNanos::from(10),
            UnixNanos::from(30),
            UnixNanos::from(50),
            Some(report.report_id),
        )
        .with_avg_px(dec!(115))
        .with_venue_position_id(PositionId::from("P-ORPHAN"));

        assert_eq!(report, expected);
    }

    #[rstest]
    #[case::empty("empty", "fill group is empty")]
    #[case::missing_position("missing_position", "venue position ID is missing")]
    #[case::account("account", "account ID differs across fill group")]
    #[case::instrument("instrument", "instrument ID differs across fill group")]
    #[case::venue_order("venue_order", "venue order ID differs across fill group")]
    #[case::client_order("client_order", "client order ID differs across fill group")]
    #[case::side("side", "order side differs across fill group")]
    #[case::position("position", "venue position ID differs across fill group")]
    #[case::metadata("metadata", "instrument metadata does not match fill group")]
    #[case::zero("zero", "fill group quantity is not positive")]
    fn test_create_orphan_fill_order_report_rejects_invalid_group(
        #[case] invalid_field: &str,
        #[case] expected: &str,
    ) {
        let (instrument, mut fills) = orphan_fill_fixtures();
        match invalid_field {
            "empty" => fills.clear(),
            "missing_position" => fills[0].venue_position_id = None,
            "account" => fills[1].account_id = AccountId::from("OTHER-002"),
            "instrument" => fills[1].instrument_id = InstrumentId::from("OTHER.TEST"),
            "venue_order" => fills[1].venue_order_id = VenueOrderId::from("V-OTHER"),
            "client_order" => fills[1].client_order_id = Some(ClientOrderId::from("O-OTHER")),
            "side" => fills[1].order_side = OrderSide::Sell,
            "position" => fills[1].venue_position_id = Some(PositionId::from("P-OTHER")),
            "metadata" => {
                for fill in &mut fills {
                    fill.instrument_id = InstrumentId::from("OTHER.TEST");
                }
            }
            "zero" => {
                for fill in &mut fills {
                    fill.last_qty = Quantity::zero(3);
                }
            }
            _ => unreachable!(),
        }

        let reports = fills.iter().collect::<Vec<_>>();

        let error = create_orphan_fill_order_report(&reports, &instrument).unwrap_err();

        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    fn test_create_orphan_fill_order_report_rejects_aggregate_quantity_overflow() {
        let (instrument, mut fills) = orphan_fill_fixtures();
        let max_qty = Quantity::new(QUANTITY_MAX, 0);
        for fill in &mut fills {
            fill.last_qty = max_qty;
            fill.last_px = Price::from("1.00");
        }

        let expected =
            Quantity::from_decimal_dp(max_qty.as_decimal() * dec!(2), instrument.size_precision())
                .unwrap_err();
        let reports = fills.iter().collect::<Vec<_>>();

        let error = create_orphan_fill_order_report(&reports, &instrument).unwrap_err();

        assert_eq!(error.to_string(), expected.to_string());
    }

    fn orphan_fill_fixtures() -> (InstrumentAny, Vec<FillReport>) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

        let fills = [("1.000", "100.00", 30, 40), ("3.000", "120.00", 10, 50)]
            .into_iter()
            .enumerate()
            .map(|(index, (qty, px, ts_event, ts_init))| {
                FillReport::new(
                    AccountId::from("STUB-001"),
                    instrument.id(),
                    VenueOrderId::from("V-ORPHAN"),
                    TradeId::new(format!("T-{index}")),
                    OrderSide::Buy,
                    Quantity::from(qty),
                    Price::from(px),
                    Money::from("0.10 USDT"),
                    LiquiditySide::Taker,
                    Some(ClientOrderId::from("O-ORPHAN")),
                    Some(PositionId::from("P-ORPHAN")),
                    UnixNanos::from(ts_event),
                    UnixNanos::from(ts_init),
                    None,
                )
            })
            .collect();

        (instrument, fills)
    }

    #[rstest]
    #[case::venue_format("T-VENUE-1")]
    #[case::uuid_v5_format("2d89666b-1a1e-5a75-b193-4eb3b454c757")]
    fn test_has_active_inferred_fill_ignores_venue_trade_ids(#[case] trade_id: &str) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, AccountId::from("TEST-001"));
        order.apply(submitted).unwrap();

        let trade_id = TradeId::from(trade_id);

        let OrderEventAny::Filled(mut fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(trade_id),
            None,
            Some(Price::from("100.00")),
            Some(Quantity::from("1.000")),
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };

        fill.reconciliation = true;
        order.apply(OrderEventAny::Filled(fill)).unwrap();

        assert!(order.trade_ids().contains(&&trade_id));
        assert!(!has_active_inferred_fill(&order).unwrap());
    }

    #[rstest]
    fn test_resolve_inferred_fill_commission_without_client_fails_closed() {
        let (order, report, instrument) = commission_fixtures();

        let price_and_liquidity = inferred_fill_price_and_liquidity(&order, &report, &instrument);

        let error = resolve_inferred_fill_commission(
            Quantity::from("5.0"),
            price_and_liquidity,
            &instrument,
            None,
        )
        .expect_err("a missing responsible client must defer the fill");

        assert_eq!(
            error.to_string(),
            "responsible execution client is unavailable"
        );
    }

    #[rstest]
    fn test_resolve_inferred_fill_commission_without_price_uses_generic_path() {
        let instrument = crypto_perpetual_ethusdt();
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .build();

        let report = OrderStatusReport::new(
            AccountId::from("STUB-001"),
            instrument.id(),
            Some(order.client_order_id()),
            VenueOrderId::from("V-1"),
            OrderSide::Buy.into(),
            OrderType::Market,
            TimeInForce::Gtc,
            OrderStatus::Filled,
            Quantity::from("10.0"),
            Quantity::from("10.0"),
            UnixNanos::from(1),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );

        let client =
            CommissionStubClient::new(CommissionOutcome::Value(Money::new(1.0, Currency::USDT())));
        let instrument = InstrumentAny::CryptoPerpetual(instrument);

        let price_and_liquidity = inferred_fill_price_and_liquidity(&order, &report, &instrument);

        let commission = resolve_inferred_fill_commission(
            Quantity::from("5.0"),
            price_and_liquidity,
            &instrument,
            Some(&client),
        )
        .expect("an unresolvable price is not a failure");

        assert_eq!(commission, None, "no price means no venue commission");
    }

    #[rstest]
    fn test_resolve_inferred_fill_commission_returns_venue_value() {
        let (order, report, instrument) = commission_fixtures();
        let expected = Money::new(2.5, Currency::USDT());
        let client = CommissionStubClient::new(CommissionOutcome::Value(expected));

        let price_and_liquidity = inferred_fill_price_and_liquidity(&order, &report, &instrument);

        let commission = resolve_inferred_fill_commission(
            Quantity::from("5.0"),
            price_and_liquidity,
            &instrument,
            Some(&client),
        )
        .expect("a representable commission succeeds");

        assert_eq!(commission, Some(expected));
        assert_eq!(
            client.seen(),
            Some((
                Quantity::from("5.0"),
                Price::from("100.00"),
                LiquiditySide::NoLiquiditySide,
            )),
            "the resolver passes the inferred fill quantity, resolved price, and liquidity side"
        );
    }

    #[rstest]
    fn test_resolve_inferred_fill_commission_honors_no_override() {
        let (order, report, instrument) = commission_fixtures();
        let client = CommissionStubClient::new(CommissionOutcome::NoOverride);

        let price_and_liquidity = inferred_fill_price_and_liquidity(&order, &report, &instrument);

        let commission = resolve_inferred_fill_commission(
            Quantity::from("5.0"),
            price_and_liquidity,
            &instrument,
            Some(&client),
        )
        .expect("no override is not a failure");

        assert_eq!(commission, None);
    }

    #[rstest]
    fn test_resolve_inferred_fill_commission_propagates_failure() {
        let (order, report, instrument) = commission_fixtures();
        let client = CommissionStubClient::new(CommissionOutcome::Failure);

        let price_and_liquidity = inferred_fill_price_and_liquidity(&order, &report, &instrument);

        let result = resolve_inferred_fill_commission(
            Quantity::from("5.0"),
            price_and_liquidity,
            &instrument,
            Some(&client),
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "commission is not representable as Money"
        );
    }

    #[rstest]
    #[case::account(true, false, true, true, "resolved")]
    #[case::account_unavailable(true, false, false, true, "unavailable")]
    #[case::venue(false, true, true, true, "resolved")]
    #[case::venue_unavailable(false, true, false, true, "unavailable")]
    #[case::unmatched(false, false, true, true, "unresolved")]
    #[case::no_clients(false, false, true, false, "unresolved")]
    fn test_resolve_position_report_client_coverage(
        #[case] account_matches: bool,
        #[case] venue_matches: bool,
        #[case] available: bool,
        #[case] include_client: bool,
        #[case] expected: &str,
    ) {
        let key = (InstrumentId::from("ETH.TEST"), AccountId::from("TEST-001"));
        let client = CoverageStubClient {
            id: ClientId::from("COVERAGE"),
            account_id: if account_matches {
                key.1
            } else {
                AccountId::from("OTHER-001")
            },
            venue: if venue_matches {
                key.0.venue
            } else {
                Venue::from("OTHER")
            },
            available,
        };

        let clients: Vec<&dyn ExecutionClient> = if include_client {
            vec![&client]
        } else {
            vec![]
        };

        let expected = match expected {
            "resolved" => ReportClientCoverage::Resolved(IndexSet::from([client.id])),
            "unavailable" => ReportClientCoverage::Unavailable(IndexSet::from([client.id])),
            "unresolved" => ReportClientCoverage::Unresolved,
            _ => unreachable!(),
        };

        let result = resolve_position_report_client_coverage(key, &clients);

        assert_eq!(result, expected);
    }

    #[rstest]
    #[case::account_available(true, false)]
    #[case::account_unavailable(false, true)]
    fn test_position_coverage_prefers_account_clients(
        #[case] account_available: bool,
        #[case] venue_available: bool,
    ) {
        let key = (InstrumentId::from("ETH.TEST"), AccountId::from("TEST-001"));

        let account_client = CoverageStubClient {
            id: ClientId::from("ACCOUNT"),
            account_id: key.1,
            venue: Venue::from("OTHER"),
            available: account_available,
        };

        let venue_client = CoverageStubClient {
            id: ClientId::from("VENUE"),
            account_id: AccountId::from("OTHER-001"),
            venue: key.0.venue,
            available: venue_available,
        };

        let expected_clients = IndexSet::from([account_client.id]);
        let expected = if account_available {
            ReportClientCoverage::Resolved(expected_clients)
        } else {
            ReportClientCoverage::Unavailable(expected_clients)
        };

        let result =
            resolve_position_report_client_coverage(key, &[&venue_client, &account_client]);

        assert_eq!(result, expected);
    }

    struct CoverageStubClient {
        id: ClientId,
        account_id: AccountId,
        venue: Venue,
        available: bool,
    }

    #[async_trait::async_trait(?Send)]
    impl ExecutionClient for CoverageStubClient {
        fn is_connected(&self) -> bool {
            true
        }

        fn client_id(&self) -> ClientId {
            self.id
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

        fn provides_bulk_position_coverage(&self, _instrument_id: InstrumentId) -> bool {
            self.available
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

    #[rstest]
    #[case::empty(vec![], None)]
    #[case::flat(vec![(0, dec!(100))], None)]
    #[case::weighted(vec![(1, dec!(100)), (3, dec!(120))], Some(dec!(115)))]
    #[case::short(vec![(-1, dec!(100)), (-3, dec!(120))], Some(dec!(115)))]
    #[case::ignored(vec![(1, dec!(0)), (2, dec!(-10)), (3, dec!(120))], Some(dec!(120)))]
    fn test_position_avg_px(
        #[case] entries: Vec<(i32, Decimal)>,
        #[case] expected: Option<Decimal>,
    ) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .build();
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            None,
            Some(PositionId::from("P-AVG")),
            Some(Price::from("100.00")),
            Some(Quantity::from("1.000")),
            None,
            None,
            None,
            None,
        );
        let position = Position::new(&instrument, fill.into());
        let positions = entries
            .into_iter()
            .map(|(qty, px)| {
                let mut position = position.clone();
                position.signed_qty = Decimal::from(qty);
                position.quantity = Quantity::from_decimal_dp(Decimal::from(qty.abs()), 3).unwrap();
                position.avg_px_open = px;
                position
            })
            .collect::<Vec<_>>();

        let result = position_avg_px(&positions, false);

        assert_eq!(result, expected);
    }

    #[rstest]
    #[case::empty(vec![], (dec!(0), dec!(0), dec!(0)))]
    #[case::zero(vec![0, 0], (dec!(0), dec!(0), dec!(0)))]
    #[case::long(vec![2, 3], (dec!(5), dec!(5), dec!(0)))]
    #[case::short(vec![-2, -3], (dec!(-5), dec!(0), dec!(5)))]
    #[case::mixed(vec![2, -5, 1], (dec!(-2), dec!(3), dec!(5)))]
    #[case::offset(vec![3, -3], (dec!(0), dec!(3), dec!(3)))]
    fn test_position_qty_aggregates(
        #[case] quantities: Vec<i32>,
        #[case] expected: (Decimal, Decimal, Decimal),
    ) {
        let result = position_qty_aggregates(quantities.into_iter().map(Decimal::from));

        assert_eq!(result, expected);
    }

    proptest! {
        #[rstest]
        fn prop_position_quantities_match_tolerance_and_side_exposure(
            long in 100_i64..1_000_000,
            short in 100_i64..1_000_000,
            long_delta in -10_i64..=10,
            short_delta in -10_i64..=10,
            tolerance in 0_i64..=20,
            scale in 0_u32..=6,
            side_reports in any::<bool>(),
        ) {
            let venue_net = long + long_delta - short - short_delta;
            let (venue_long, venue_short) = if side_reports {
                (long + long_delta, short + short_delta)
            } else {
                (venue_net.max(0), (-venue_net).max(0))
            };
            let comparison = PositionQuantityComparison {
                cached_positions: Vec::new(),
                cached_signed_qty: Decimal::new(long - short, scale),
                cached_long_qty: Decimal::new(long, scale),
                cached_short_qty: Decimal::new(short, scale),
                venue_signed_qty: Decimal::new(venue_net, scale),
                venue_long_qty: Decimal::new(venue_long, scale),
                venue_short_qty: Decimal::new(venue_short, scale),
                nonflat_count: if side_reports { 2 } else { 1 },
                venue_report: None,
                venue_has_side_reports: side_reports,
            };
            let mut largest_error = (long_delta - short_delta).abs();

            if side_reports {
                largest_error = largest_error.max(long_delta.abs()).max(short_delta.abs());
            }

            prop_assert_eq!(
                comparison.quantities_match(Decimal::new(tolerance, scale)),
                largest_error <= tolerance,
            );
            prop_assert!(comparison.quantities_match(Decimal::new(largest_error, scale)));

            if largest_error > 0 {
                prop_assert!(!comparison.quantities_match(Decimal::new(largest_error - 1, scale)));
            }
        }
    }

    proptest! {
        #[rstest]
        fn prop_position_qty_aggregates_preserves_sign_and_net(
            values in proptest::collection::vec(-1_000_000_i64..=1_000_000, 0..32),
        ) {
            let quantities = values.iter().map(|v| Decimal::new(*v, 3)).collect::<Vec<_>>();
            let (net, long, short) = position_qty_aggregates(quantities.iter().copied());
            let reversed = position_qty_aggregates(quantities.iter().map(|v| -*v));
            let expected_net = Decimal::new(values.iter().sum(), 3);

            prop_assert_eq!(net, expected_net);
            prop_assert_eq!(net, long - short);
            prop_assert!(long >= Decimal::ZERO);
            prop_assert!(short >= Decimal::ZERO);
            prop_assert_eq!(reversed, (-net, short, long));
        }
    }

    #[rstest]
    fn test_distinct_position_reports_removes_non_adjacent_duplicates() {
        let report = |side: PositionSide, quantity: &str, venue_position_id: &str, ts_init: u64| {
            PositionStatusReport::new(
                AccountId::from("BINANCE-001"),
                InstrumentId::from("ETHUSDT-PERP.BINANCE"),
                side,
                Quantity::from(quantity),
                UnixNanos::from(1_000),
                UnixNanos::from(ts_init),
                None,
                Some(PositionId::from(venue_position_id)),
                Some(dec!(3000)),
            )
        };

        let long = report(PositionSide::Long, "2.0", "P-LONG", 2_000);
        let short = report(PositionSide::Short, "3.0", "P-SHORT", 2_001);
        let long_duplicate = report(PositionSide::Long, "2.0", "P-LONG", 2_002);
        let short_duplicate = report(PositionSide::Short, "3.0", "P-SHORT", 2_003);

        let result = distinct_position_reports(vec![
            long.clone(),
            short.clone(),
            long_duplicate,
            short_duplicate,
        ]);

        assert_eq!(result, vec![long, short]);
    }

    #[rstest]
    fn test_sort_reconciliation_events_accepts_before_earlier_fills() {
        let first = market_order("O-FIRST", OrderSide::Buy);
        let second = market_order("O-SECOND", OrderSide::Sell);
        let mut events = vec![
            accepted_at(&second, "V-SECOND", 900),
            filled_at(&second, "V-SECOND", "T-SECOND", 200),
            accepted_at(&first, "V-FIRST", 900),
            filled_at(&first, "V-FIRST", "T-FIRST", 100),
            canceled_at(&first, "V-FIRST", 950),
        ];

        sort_reconciliation_events(&mut events);

        assert_eq!(
            event_sequence(&events),
            vec![
                "O-FIRST V-FIRST accepted",
                "O-FIRST V-FIRST filled",
                "O-SECOND V-SECOND accepted",
                "O-SECOND V-SECOND filled",
                "O-FIRST V-FIRST canceled",
            ]
        );
    }

    #[rstest]
    fn test_sort_reconciliation_events_keeps_other_venue_order_fill_times() {
        let order = market_order("O-REPLACED", OrderSide::Buy);
        let mut events = vec![
            accepted_at(&order, "V-NEW", 900),
            filled_at(&order, "V-NEW", "T-NEW", 950),
            filled_at(&order, "V-OLD", "T-OLD", 100),
        ];

        sort_reconciliation_events(&mut events);

        assert_eq!(
            event_sequence(&events),
            vec![
                "O-REPLACED V-OLD filled",
                "O-REPLACED V-NEW accepted",
                "O-REPLACED V-NEW filled",
            ]
        );
    }

    #[rstest]
    fn test_sort_reconciliation_events_keeps_fills_after_earlier_terminal_time() {
        let canceled_order = market_order("O-CANCELED", OrderSide::Buy);
        let filled_order = market_order("O-FILLED", OrderSide::Sell);
        let mut events = vec![
            accepted_at(&canceled_order, "V-CANCELED", 100),
            filled_at(&canceled_order, "V-CANCELED", "T-CANCELED", 500),
            canceled_at(&canceled_order, "V-CANCELED", 100),
            accepted_at(&filled_order, "V-FILLED", 200),
            filled_at(&filled_order, "V-FILLED", "T-FILLED", 300),
        ];

        sort_reconciliation_events(&mut events);

        assert_eq!(
            event_sequence(&events),
            vec![
                "O-CANCELED V-CANCELED accepted",
                "O-CANCELED V-CANCELED canceled",
                "O-FILLED V-FILLED accepted",
                "O-FILLED V-FILLED filled",
                "O-CANCELED V-CANCELED filled",
            ]
        );
    }

    #[rstest]
    fn test_sort_reconciliation_events_accepts_before_earlier_triggered() {
        let order = market_order("O-STOP", OrderSide::Buy);
        let mut events = vec![
            accepted_at(&order, "V-STOP", 1_000),
            triggered_at(&order, "V-STOP", 500),
            canceled_at(&order, "V-STOP", 1_000),
        ];

        sort_reconciliation_events(&mut events);

        assert_eq!(
            event_sequence(&events),
            vec![
                "O-STOP V-STOP accepted",
                "O-STOP V-STOP triggered",
                "O-STOP V-STOP canceled",
            ]
        );
        assert_eq!(events[1].ts_event(), UnixNanos::from(500));
    }

    #[rstest]
    fn test_sort_reconciliation_events_accepts_before_earlier_terminal() {
        let order = market_order("O-TERM", OrderSide::Buy);
        let mut events = vec![
            accepted_at(&order, "V-TERM", 1_000),
            canceled_at(&order, "V-TERM", 500),
        ];

        sort_reconciliation_events(&mut events);

        assert_eq!(
            event_sequence(&events),
            vec!["O-TERM V-TERM accepted", "O-TERM V-TERM canceled"]
        );
        assert_eq!(events[1].ts_event(), UnixNanos::from(500));
    }

    fn market_order(client_order_id: &str, side: OrderSide) -> OrderAny {
        OrderTestBuilder::new(OrderType::Market)
            .instrument_id(crypto_perpetual_ethusdt().id())
            .client_order_id(ClientOrderId::from(client_order_id))
            .side(side)
            .quantity(Quantity::from("1.000"))
            .build()
    }

    fn accepted_at(order: &OrderAny, venue_order_id: &str, ts: u64) -> OrderEventAny {
        let mut event = TestOrderEventStubs::accepted(
            order,
            AccountId::from("SIM-001"),
            VenueOrderId::from(venue_order_id),
        );

        if let OrderEventAny::Accepted(accepted) = &mut event {
            accepted.ts_event = UnixNanos::from(ts);
        }

        event
    }

    fn filled_at(order: &OrderAny, venue_order_id: &str, trade_id: &str, ts: u64) -> OrderEventAny {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let mut event = TestOrderEventStubs::filled(
            order,
            &instrument,
            Some(TradeId::from(trade_id)),
            None,
            Some(Price::from("100.00")),
            Some(Quantity::from("1.000")),
            None,
            None,
            Some(UnixNanos::from(ts)),
            Some(AccountId::from("SIM-001")),
        );

        if let OrderEventAny::Filled(filled) = &mut event {
            filled.venue_order_id = VenueOrderId::from(venue_order_id);
        }

        event
    }

    fn triggered_at(order: &OrderAny, venue_order_id: &str, ts: u64) -> OrderEventAny {
        OrderEventAny::Triggered(OrderTriggered::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            UUID4::new(),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
            true,
            Some(VenueOrderId::from(venue_order_id)),
            Some(AccountId::from("SIM-001")),
            None,
        ))
    }

    fn canceled_at(order: &OrderAny, venue_order_id: &str, ts: u64) -> OrderEventAny {
        let mut event = TestOrderEventStubs::canceled(
            order,
            AccountId::from("SIM-001"),
            Some(VenueOrderId::from(venue_order_id)),
        );

        if let OrderEventAny::Canceled(canceled) = &mut event {
            canceled.ts_event = UnixNanos::from(ts);
        }

        event
    }

    fn event_sequence(events: &[OrderEventAny]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                let kind = match event {
                    OrderEventAny::Accepted(_) => "accepted",
                    OrderEventAny::Triggered(_) => "triggered",
                    OrderEventAny::Filled(_) => "filled",
                    OrderEventAny::Canceled(_) => "canceled",
                    _ => "other",
                };

                let venue_order_id = event
                    .venue_order_id()
                    .expect("test events carry a venue order ID");

                format!("{} {venue_order_id} {kind}", event.client_order_id())
            })
            .collect()
    }
}
