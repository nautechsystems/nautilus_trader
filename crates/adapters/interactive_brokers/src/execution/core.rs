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

//! Core execution client implementation for Interactive Brokers.

#[cfg(test)]
mod tests;

use std::ops::Range;
pub(super) use std::{
    fmt::Debug,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub(super) use ahash::{AHashMap, AHashSet};
pub(super) use anyhow::Context;
pub(super) use ibapi::{
    accounts::PositionUpdate,
    client::Client,
    contracts::{Contract, Exchange, SecurityType},
    notices::{Notice, NoticeCategory, TwsLink},
    orders::{
        CompletedOrder, ExecutionData, ExecutionFilter, Executions, OrderLookup,
        OrderStatus as IBOrderStatus, OrderStatusKind, OrderUpdate, Orders,
    },
    prelude::StreamExt,
    subscriptions::{Gap, SubscriptionItem},
};
use indexmap::IndexMap;
use nautilus_common::msgbus::{
    self, InstrumentSubscription, TypedHandler, switchboard::MessagingSwitchboard,
};
pub(super) use nautilus_common::{
    cache::{
        Cache,
        fifo::{FifoCache, FifoCacheMap},
    },
    clients::{ExecutionClient, ExecutionReportTask},
    enums::LogLevel,
    factories::OrderEventFactory,
    live::{
        runner::{get_data_event_sender, get_exec_event_sender},
        sender::EventSender,
    },
    messages::{
        DataEvent, ExecutionEvent,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, ExecutionReport, GenerateFillReports,
            GenerateFillReportsBuilder, GenerateOrderStatusReport, GenerateOrderStatusReports,
            GenerateOrderStatusReportsBuilder, GeneratePositionStatusReports,
            GeneratePositionStatusReportsBuilder, ModifyOrder, QueryAccount, QueryOrder,
            SubmitOrder, SubmitOrderList,
        },
    },
};
pub(super) use nautilus_core::{
    DurationNanos, Params, UUID4, UnixNanos,
    datetime::NANOSECONDS_IN_DAY,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_execution::reconciliation::inferred_reconciliation_trade_ids;
pub(super) use nautilus_live::{
    ExecutionClientCore,
    execution::failure::CommandFailure,
    task::{TaskGroup, TaskGroupGuard, TaskSpawner},
};
pub(super) use nautilus_model::{
    accounts::AccountAny,
    enums::{
        ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
        TrailingOffsetType,
    },
    events::{
        OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDenied,
        OrderDeniedReason, OrderEventAny, OrderFilled, OrderModifyDenied, OrderModifyRejected,
        OrderPendingCancel, OrderRejected, OrderSubmitted, OrderUpdated,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId, Venue,
        VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, any::OrderAny},
    position::PositionReplayEvent,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Price, Quantity},
};
pub(super) use parking_lot::Mutex;
pub(super) use rust_decimal::Decimal;
pub(super) use tokio::sync::Mutex as AsyncMutex;
pub(super) use tokio_util::sync::CancellationToken;
pub(super) use ustr::Ustr;

pub(super) use super::{
    account::{
        AccountSnapshot, ib_account_code, open_position_contracts, request_timeout_error,
        stream_account_state, subscribe_account_state,
    },
    fill_matcher::FillMatcher,
    order_meaning::{
        Hold, OrderContext, OrderFrame, OrderMeaning, OrderRequest, REQUEST_ID_ZERO_CODES,
        is_working, order_meaning, refuses_modify_under_cancel, refuses_new_order,
    },
    order_references::{OrderReference, OrderReferences, Unidentified},
    parse,
    parse::{
        ib_venue_order_id, parse_execution_to_unidentified_fill_report, parse_execution_ts,
        parse_order_status_to_unidentified_report,
    },
    reports::{
        FillReportCollector, IbReportClient, IbReportContext, OrderEvidence, execution_ids,
        load_execution_contracts, merge_executions, remove_executions,
        reread_execution_commissions, unreported_executions,
    },
    transform::{nautilus_order_to_ib_order, requested_display_size},
};
use super::{
    incarnations::OrderIncarnationGroup,
    order_state::{CancelWhenWorked, shows_unconfirmed_cancel},
    parse::parse_order_data_to_report,
    report_hold::ReportHold,
    spreads::CachedLegFill,
    unconfirmed_orders::{
        Action as UnconfirmedAction, Link as UnconfirmedLink, Log as UnconfirmedLog,
        SPEC_GAP_LOG_PREFIX, TrackerEvent as UnconfirmedTrackerEvent, UnconfirmedOrders,
    },
    updates::{self, NoticeVenueContext},
};
use crate::common::spreads::is_spread_instrument_id;
pub(super) use crate::{
    common::shared_client::{SharedClientHandle, get_or_connect_for_account},
    config::InteractiveBrokersExecutionClientConfig,
    data::convert::jiff_to_ib_datetime,
    providers::instruments::{ContractSource, InteractiveBrokersInstrumentProvider},
};

pub(super) const MODIFY_TRAILING_OFFSET_PARAM: &str = "trailing_offset";

pub(super) const DENIAL_CLIENT_NOT_READY: &str = "IB_CLIENT_NOT_READY";
pub(super) const DENIAL_ORDER_INVALID: &str = "ORDER_INVALID";
pub(super) const DENIAL_ORDER_LIST_INVALID: &str = "ORDER_LIST_INVALID";
pub(super) const REJECTION_ORDER_LIST_SIBLING_SUBMIT_FAILED: &str =
    "ORDER_LIST_SIBLING_SUBMIT_FAILED";
pub(super) const DENIAL_TRAILING_OFFSET_TYPE_UNSUPPORTED: &str = "UNSUPPORTED_TRAILING_OFFSET_TYPE";
const ORDER_ID_PARTITION_SIZE: i32 = 1_000_000;
const ACCOUNT_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_EXECUTION_DAYS: i32 = 7;
// TWS can leave a request for the executions of earlier days without an end; an answer takes under 1 s
const EARLIER_EXECUTIONS_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn coded_denial_reason(code: &str, detail: &str) -> String {
    format!("{code}: {detail}")
}

// Lists this client's open orders, or every client's when `all` is set. Listing every client's
// open orders raises this client's next valid order ID above the highest one listed, and IB
// keeps the raise
pub(super) async fn request_open_orders(
    client: &Client,
    all: bool,
) -> anyhow::Result<ibapi::subscriptions::Subscription<Orders>> {
    if all {
        client.all_open_orders().await
    } else {
        client.open_orders().await
    }
    .map_err(order_listing_error)
}

pub(super) fn order_listing_error(error: ibapi::Error) -> anyhow::Error {
    match error {
        ibapi::Error::TwsLinkLost => OrderListingLinkLost.into(),
        error => error.into(),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("TWS link to IB is lost; order listing deferred until it reconnects")]
pub(super) struct OrderListingLinkLost;

pub(super) fn ensure_order_listing_link(client: &Client) -> Result<(), OrderListingLinkLost> {
    if matches!(client.link_state().tws, TwsLink::Lost { .. }) {
        return Err(OrderListingLinkLost);
    }
    Ok(())
}

// Reads an open or completed orders reply to its end marker. Dropped frames, a reply closed
// before its end marker, or `timeout` fail the read instead of returning a partial list.
pub(super) async fn collect_order_data(
    mut subscription: ibapi::subscriptions::Subscription<Orders>,
    timeout: Duration,
) -> Result<Vec<ibapi::orders::OrderData>, ibapi::Error> {
    let items = subscription.collect_to_end_within(timeout).await?;
    Ok(items
        .into_iter()
        .filter_map(|item| match item {
            Orders::OpenOrder(data) => Some(data),
            _ => None,
        })
        .collect())
}

// Reads a completed orders reply as `collect_order_data` does. The rows keep the meaning of a
// completed record, which callers track with their `completed` flag.
pub(super) async fn collect_completed_order_data(
    mut subscription: ibapi::subscriptions::Subscription<CompletedOrder>,
    timeout: Duration,
) -> Result<Vec<ibapi::orders::OrderData>, ibapi::Error> {
    let items = subscription.collect_to_end_within(timeout).await?;
    Ok(items.into_iter().map(completed_order_data).collect())
}

// The fields of a completed record as an open-order record. IB reports the unfilled quantity as
// its total quantity: callers that read `total_quantity` of the result know the row is completed.
pub(super) fn completed_order_data(completed: CompletedOrder) -> ibapi::orders::OrderData {
    ibapi::orders::OrderData {
        contract: completed.contract,
        order: completed.order,
        order_state: completed.order_state,
    }
}

// A row of one of IB's order lists, with the status TWS sent after it. TWS follows each open row
// with the order's status, which carries the `why_held` a row lacks; a completed row has none.
#[derive(Clone, Debug)]
pub(super) struct ListedOrder {
    pub(super) data: ibapi::orders::OrderData,
    pub(super) status: Option<IBOrderStatus>,
    pub(super) completed: bool,
}

// Reads an open orders reply as `collect_order_data` does, keeping each row's status. A status
// that follows no row is dropped, except that of an order TWS lists as `ApiPending`.
pub(super) async fn collect_listed_orders(
    mut subscription: ibapi::subscriptions::Subscription<Orders>,
    timeout: Duration,
) -> Result<Vec<ListedOrder>, ibapi::Error> {
    let mut rows: Vec<ListedOrder> = Vec::new();

    for item in subscription.collect_to_end_within(timeout).await? {
        match item {
            Orders::OpenOrder(data) => rows.push(ListedOrder {
                data,
                status: None,
                completed: false,
            }),
            Orders::OrderStatus(status) => {
                // The status follows its row, so the latest row without one that it names
                if let Some(row) = rows.iter_mut().rev().find(|row| {
                    row.status.is_none()
                        && row.data.order.client_id == status.client_id
                        && row.data.order.order_id == status.order_id
                        && (row.data.order.perm_id == status.perm_id
                            || row.data.order.perm_id == 0
                            || status.perm_id == 0)
                }) {
                    row.status = Some(status);
                } else if status.status == OrderStatusKind::ApiPending && status.perm_id == 0 {
                    rows.push(status_only_row(status));
                }
            }
        }
    }
    Ok(rows)
}

// Reads a completed orders reply as `collect_completed_order_data` does, as rows with no status
pub(super) async fn collect_listed_completed_orders(
    subscription: ibapi::subscriptions::Subscription<CompletedOrder>,
    timeout: Duration,
) -> Result<Vec<ListedOrder>, ibapi::Error> {
    Ok(collect_completed_order_data(subscription, timeout)
        .await?
        .into_iter()
        .map(|data| ListedOrder {
            data,
            status: None,
            completed: true,
        })
        .collect())
}

// TWS lists an order it has not acknowledged as a status alone, with no open row and no permanent
// ID. The row carries what the status names, so the read can match it by client and order ID.
fn status_only_row(status: IBOrderStatus) -> ListedOrder {
    ListedOrder {
        data: ibapi::orders::OrderData {
            order: ibapi::orders::Order {
                client_id: status.client_id,
                order_id: status.order_id,
                ..Default::default()
            },
            order_state: ibapi::orders::OrderState {
                status: status.status.clone(),
                ..Default::default()
            },
            ..Default::default()
        },
        status: Some(status),
        completed: false,
    }
}

/// Interactive Brokers execution client.
///
/// This client provides order execution functionality using the `rust-ibapi` library.
/// It manages order submission, modification, cancellation, and execution reporting.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.interactive_brokers", unsendable)
)]
pub struct InteractiveBrokersExecutionClient {
    /// Core execution client functionality.
    pub(super) core: ExecutionClientCore,
    /// Configuration for the client.
    pub(super) config: InteractiveBrokersExecutionClientConfig,
    /// Raw IB account code sent to TWS, derived once from the configured `account_id`.
    pub(super) ib_account: Ustr,
    /// Instrument provider.
    pub(super) instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    /// Session flag shared with the client's background tasks.
    pub(super) session_established: Arc<AtomicBool>,
    /// IB API client (shared per `host/port/client_id` when both data and execution connect).
    pub(super) ib_client: Option<SharedClientHandle>,
    instrument_subscription: Option<InstrumentSubscription>,
    /// Tasks serving execution commands.
    pub(super) pending_tasks: TaskGroup,
    /// Tasks serving the active connection session.
    pub(super) session_tasks: TaskGroup,
    /// Order ID counter.
    pub(super) next_order_id: Arc<Mutex<i32>>,
    /// Serializes order submissions so TWS receives monotonically increasing order IDs.
    pub(super) order_submit_lock: Arc<AsyncMutex<()>>,
    /// Serializes account queries: TWS allows two account summary requests at a time, and the
    /// account stream holds one.
    account_query_lock: Arc<AsyncMutex<()>>,
    /// Per-order state and indexes.
    pub(super) orders: OrderTracker,
    /// Tells which IB order each order reference names.
    order_references: OrderReferences,
    /// Holds execution reports until the core cache has their instrument.
    pub(super) report_hold: ReportHold,
    /// Pairs live executions with their commission reports.
    pub(super) fill_matcher: Arc<Mutex<FillMatcher>>,
}

#[derive(Clone)]
pub(super) struct OrderTracker {
    pub(super) state: Arc<Mutex<OrderTrackerState>>,
    pub(super) recovery_lock: Arc<AsyncMutex<()>>,
    pub(super) terminal_resolved: Arc<tokio::sync::Notify>,
    /// Wakes the task that drives `OrderTrackerState::unconfirmed` after an event changed when
    /// it next needs to act.
    pub(super) unconfirmed_wake: Arc<tokio::sync::Notify>,
    pub(super) update_sync: Arc<OrderUpdateSync>,
}

/// Lets a caller wait until the order update task has handled every update the client received.
#[derive(Default)]
pub(super) struct OrderUpdateSync {
    /// Sends a request to the task that reads updates.
    requests: Mutex<Option<tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>>>,
}

impl OrderUpdateSync {
    /// Returns the requests the task that now reads updates answers.
    pub(super) fn register(
        &self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<()>> {
        let (sender, requests) = tokio::sync::mpsc::unbounded_channel();
        *self.requests.lock() = Some(sender);
        requests
    }

    /// Returns once the order update task has handled every update the client received before
    /// this call, or at once when no task reads updates.
    pub(super) async fn wait(&self) {
        let Some(requests) = self.requests.lock().clone() else {
            return;
        };
        let (done, handled) = tokio::sync::oneshot::channel();

        if requests.send(done).is_ok() {
            // A task that stops reading drops its receiver, and the request with it
            let _ = handled.await;
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct PendingTerminalRecovery {
    /// The [`OrderTrackerState::terminal_evidence_seq`] of the evidence that staged the record.
    pub(super) evidence_seq: u64,
    pub(super) reported_filled: Decimal,
    pub(super) executions: Vec<Executions>,
    pub(super) report: Option<OrderStatusReport>,
    /// Whether an order list supplied the report without the order's executions, which the
    /// recovery then still reads as for a record without a report.
    pub(super) listed: bool,
    pub(super) fills: Vec<FillReport>,
    /// The outages at the start of the last terminal retry whose execution read failed or timed
    /// out with TWS's link to IB held. A second such read with no outage between ends the retries.
    pub(super) failed_read: Option<ibapi::notices::RestoredOutages>,
}

impl PendingTerminalRecovery {
    pub(super) fn merge_fills(&mut self, fills: impl IntoIterator<Item = FillReport>) {
        for fill in fills {
            if let Some(existing) = self
                .fills
                .iter_mut()
                .find(|existing| existing.trade_id == fill.trade_id)
            {
                if existing.commission.is_zero() {
                    existing.commission = fill.commission;
                }
            } else {
                self.fills.push(fill);
            }
        }
    }

    pub(super) fn merge_report(&mut self, report: &OrderStatusReport) {
        if report.order_status.is_closed()
            && self
                .report
                .as_ref()
                .is_none_or(|current| report.filled_qty >= current.filled_qty)
        {
            self.reported_filled = self.reported_filled.max(report.filled_qty.as_decimal());
            self.report = Some(report.clone());
        }
    }
}

pub(super) struct ResolvedTerminalRecovery {
    pub(super) report: Option<OrderStatusReport>,
    pub(super) reported_filled: Decimal,
    pub(super) fills: Vec<FillReport>,
    pub(super) exhausted: bool,
}

pub(super) struct OrderTrackerState {
    pub(super) groups: AHashMap<ClientOrderId, OrderIncarnationGroup>,
    pub(super) group_history: FifoCacheMap<ClientOrderId, OrderIncarnationGroup, 10_000>,
    pub(super) incarnation_parents: AHashMap<i64, ClientOrderId>,
    pub(super) order_snapshots: FifoCacheMap<i64, ibapi::orders::OrderData, 10_000>,
    pub(super) auxiliary_orders: AHashMap<ClientOrderId, TrackedOrder>,
    pub(super) client_id: i32,
    /// Cached orders whose unconfirmed cancel a connect found in their history. The first
    /// working row for one sends the cancel again and sets its flag.
    pub(super) cancel_when_worked: AHashMap<ClientOrderId, bool>,
    /// This account's executions the order update stream delivered, with their execution times.
    pub(super) streamed_executions: FifoCacheMap<String, UnixNanos, 10_000>,
    pub(super) order_id_map: AHashMap<ClientOrderId, i32>,
    pub(super) venue_order_id_map: AHashMap<i32, ClientOrderId>,
    pub(super) active_orders: AHashMap<i32, TrackedOrder>,
    pub(super) terminal_orders: FifoCacheMap<i32, TrackedOrder, 10_000>,
    pub(super) terminal_recovery_resolved: FifoCacheMap<i64, ResolvedTerminalRecovery, 10_000>,
    /// Numbers each terminal status and each read of IB's order lists or executions that terminal
    /// recovery takes evidence from, so a retry selects only the records staged from evidence no
    /// newer than its own read: a record staged later has a resolver of its own.
    pub(super) terminal_evidence_seq: u64,
    /// Fills held for untracked orders while their contracts load and their details resolve; a
    /// key marks a resolution in flight.
    pub(super) fills_held: AHashMap<IbOrderSelector, Vec<HeldFill>>,
    /// The IB order ID of each child of a linked list, with that of the list's entry.
    pub(super) list_entries: AHashMap<i32, i32>,
    /// Orders the adapter cancels in order to reject them, for a refused leg of their linked
    /// list or a precaution that holds them, with the reason their rejection names.
    pub(super) list_cancel_reasons: AHashMap<i32, Ustr>,
    /// Told when the entry of a refused list ends whether it shows a fill.
    pub(super) list_entry_ends: AHashMap<i32, tokio::sync::oneshot::Sender<bool>>,
    /// Children restored from the cache, with their parent. The adapter did not submit their list.
    pub(super) restored_parents: AHashMap<i32, ClientOrderId>,
    /// Orders whose submission is under way but not yet tracked (while their price magnifier
    /// loads, say). A cancel takes an order from here, and its submission then stops before IB.
    pub(super) awaiting_submission: AHashMap<ClientOrderId, AwaitingSubmission>,
    /// IB order IDs of what-if analyses, whose notices concern no tracked order.
    pub(super) what_if_order_ids: FifoCache<i32, 1_000>,
    /// Execution IDs of combo leg fills a mass status left to the position reports, whose later
    /// copies would count them twice.
    pub(super) leg_fills_left_to_positions: FifoCache<String, 10_000>,
    /// Execution IDs whose commission report came with the pending fee, so the warning for an
    /// execution that expires without a real report can say so.
    pub(super) pending_commission_reports: FifoCache<String, 1_000>,
    /// Orders IB may never have created and orders of linked lists sent in part, with TWS's
    /// link to IB. TWS can drop an order sent while it has lost that link without a word.
    pub(super) unconfirmed: UnconfirmedOrders,
}

impl OrderTrackerState {
    pub(super) fn pending_terminal(&self, order_id: i32) -> Option<&PendingTerminalRecovery> {
        self.active_orders.get(&order_id)?.terminal_pending.as_ref()
    }

    pub(super) fn pending_terminal_mut(
        &mut self,
        order_id: i32,
    ) -> Option<&mut PendingTerminalRecovery> {
        self.active_orders
            .get_mut(&order_id)?
            .terminal_pending
            .as_mut()
    }

    pub(super) fn pending_terminals(
        &self,
    ) -> impl Iterator<Item = (i32, &TrackedOrder, &PendingTerminalRecovery)> {
        self.active_orders
            .iter()
            .filter_map(|(&id, order)| Some((id, order, order.terminal_pending.as_ref()?)))
    }

    /// Returns the order pending terminal recovery, with its IB order ID, that shares any of the
    /// identities given (see [`TrackedOrder::shares_identity`]).
    pub(super) fn pending_terminal_sharing(
        &self,
        order_id: Option<i32>,
        client_order_id: Option<ClientOrderId>,
        perm_id: i64,
    ) -> Option<(i32, &TrackedOrder)> {
        self.pending_terminals()
            .find(|(id, order, _)| order.shares_identity(*id, order_id, client_order_id, perm_id))
            .map(|(id, order, _)| (id, order))
    }

    pub(super) fn is_terminal_order(&self, order_id: i32) -> bool {
        self.pending_terminal(order_id).is_some() || self.terminal_orders.contains_key(&order_id)
    }

    pub(super) fn order(&self, order_id: i32) -> Option<&TrackedOrder> {
        self.active_orders
            .get(&order_id)
            .or_else(|| self.terminal_orders.get(&order_id))
    }

    /// Whether the order shows that TWS transmitted its linked list. A closed order counts only
    /// when it filled, as TWS discards a held order on its cancel, which can read as an
    /// acceptance.
    pub(super) fn shows_transmission(&self, order_id: i32) -> bool {
        self.active_orders
            .get(&order_id)
            .is_some_and(TrackedOrder::transmitted)
            || self
                .terminal_orders
                .get(&order_id)
                .is_some_and(|order| !order.filled.is_zero())
    }

    /// Whether the order shows a fill, whether or not the fill has gone out.
    pub(super) fn shows_fill(&self, order_id: i32) -> bool {
        self.order(order_id).is_some_and(|order| {
            order.fill_seen
                || !order.filled.is_zero()
                || !order.spread_fill_ids.is_empty()
                || order
                    .last_status
                    .as_ref()
                    .is_some_and(|status| status.filled > 0.0)
        })
    }

    pub(super) fn order_mut(&mut self, order_id: i32) -> Option<&mut TrackedOrder> {
        if self.active_orders.contains_key(&order_id) {
            self.active_orders.get_mut(&order_id)
        } else {
            self.terminal_orders.get_mut(&order_id)
        }
    }

    // Records that fills for `filled` have gone out for the order in a report holding the
    // fills `trade_ids`
    pub(super) fn record_filled(
        &mut self,
        order_id: i32,
        filled: Decimal,
        trade_ids: impl IntoIterator<Item = TradeId>,
    ) {
        if let Some(order) = self.order_mut(order_id) {
            order.filled = order.filled.max(filled);
            order.filled_trade_ids.extend(trade_ids);
        }
    }

    pub(super) fn record_fill_seen(&mut self, order_id: i32) {
        if let Some(order) = self.order_mut(order_id) {
            order.fill_seen = true;
        }
    }

    /// Records the fill that a report shows of the order it names.
    pub(super) fn record_report_fill_seen(
        &mut self,
        report: &OrderStatusReport,
    ) -> anyhow::Result<()> {
        if report.filled_qty.is_positive()
            && let Some(order_id) = self.order_id_for_report(report)?
        {
            self.record_fill_seen(order_id);
        }
        Ok(())
    }

    /// Returns the IB order ID of the active or closed order that a report names.
    pub(super) fn order_id_for_report(
        &self,
        report: &OrderStatusReport,
    ) -> anyhow::Result<Option<i32>> {
        let (order_id, perm_id) =
            IbOrderSelector::from_venue_order_id(&report.venue_order_id)?.identities();
        Ok(self
            .active_orders
            .iter()
            .chain(self.terminal_orders.iter())
            .find(|(id, order)| {
                order.named_by(**id, order_id, report.client_order_id, perm_id)
                    && report.instrument_id == order.instrument_id
                    && report
                        .client_order_id
                        .is_none_or(|id| id == order.client_order_id)
            })
            .map(|(&id, _)| id))
    }

    /// Records the fill that each execution in a read of IB's executions shows.
    pub(super) fn record_executions_seen(&mut self, rows: &[Executions]) {
        for row in rows {
            if let Executions::ExecutionData(data) = row {
                self.record_execution_seen(&data.execution);
            }
        }
    }

    /// Records that an execution is a fill of its tracked order.
    pub(super) fn record_execution_seen(&mut self, execution: &ibapi::orders::Execution) {
        if let Ok(
            OrderCorrelation::Tracked { order_id, .. }
            | OrderCorrelation::Duplicate { order_id, .. },
        ) = self.correlate(
            execution.client_id,
            execution.order_id,
            execution.perm_id,
            &execution.order_ref,
        ) {
            self.record_fill_seen(order_id);
        }
    }

    pub(super) fn evict_terminal(&mut self, client_order_id: ClientOrderId, order_id: i32) {
        if self.pending_terminal(order_id).is_some() {
            return;
        }

        if let Some(mut order) = self.active_orders.remove(&order_id) {
            order.pending_cancel = false;
            order.pending_cancel_command_id = None;
            order.pending_cancel_ambiguous = false;
            order.pending_modify = None;
            self.terminal_orders.insert(order_id, order);
        }

        self.order_id_map.remove(&client_order_id);
        self.venue_order_id_map.remove(&order_id);
        self.list_entries.remove(&order_id);
        self.list_cancel_reasons.remove(&order_id);
        self.restored_parents.remove(&order_id);

        if let Some(ended) = self.list_entry_ends.remove(&order_id) {
            // The task waiting for the entry stops with the session
            let _ = ended.send(self.shows_fill(order_id));
        }
        self.step_unconfirmed(UnconfirmedTrackerEvent::OrderClosed(order_id));
    }

    pub(super) fn next_terminal_evidence_seq(&mut self) -> u64 {
        self.terminal_evidence_seq += 1;
        self.terminal_evidence_seq
    }

    pub(super) fn stage_terminal(
        &mut self,
        order_id: i32,
        filled: Decimal,
        evidence_seq: u64,
    ) -> anyhow::Result<&mut PendingTerminalRecovery> {
        if !self.active_orders.contains_key(&order_id) {
            let order = self
                .terminal_orders
                .get(&order_id)
                .context("IB terminal tracking changed during recovery")?;
            anyhow::ensure!(
                self.order_id_map
                    .get(&order.client_order_id)
                    .is_none_or(|id| *id == order_id)
                    && self
                        .venue_order_id_map
                        .get(&order_id)
                        .is_none_or(|id| *id == order.client_order_id),
                "IB terminal tracking identity changed during recovery"
            );
            let order = self
                .terminal_orders
                .remove(&order_id)
                .expect("tracked terminal order");
            self.order_id_map.insert(order.client_order_id, order_id);
            self.venue_order_id_map
                .insert(order_id, order.client_order_id);
            self.active_orders.insert(order_id, order);
        }
        self.step_unconfirmed(UnconfirmedTrackerEvent::OrderClosed(order_id));
        let order = self
            .active_orders
            .get_mut(&order_id)
            .expect("tracked order");
        order.pending_cancel = false;
        order.pending_modify = None;
        order.pending = None;
        order.fill_seen |= !filled.is_zero();
        let pending = order.terminal_pending.get_or_insert_with(|| {
            let mut pending = PendingTerminalRecovery {
                evidence_seq,
                reported_filled: filled,
                executions: Vec::new(),
                report: None,
                listed: false,
                fills: self
                    .terminal_recovery_resolved
                    .get(&order.perm_id)
                    .map_or_else(Vec::new, |resolved| resolved.fills.clone()),
                failed_read: None,
            };
            pending.merge_fills(order.live_fills.iter().cloned());
            pending
        });
        pending.reported_filled = pending.reported_filled.max(filled);
        Ok(pending)
    }

    pub(super) fn finish_terminal_recovery(&mut self, order_id: i32) {
        if let Some(order) = self.active_orders.get_mut(&order_id) {
            order.terminal_pending = None;
            let client_order_id = order.client_order_id;
            self.evict_terminal(client_order_id, order_id);
        }
    }

    /// Steps the unconfirmed orders now for an event of the order tracker and logs their
    /// actions. The rows of these events only change state or log, as a test of the machine
    /// checks, so an effect or request, which only the execution session can perform, is logged
    /// as an error.
    pub(super) fn step_unconfirmed(&mut self, event: UnconfirmedTrackerEvent) {
        for action in self
            .unconfirmed
            .step(event.into(), tokio::time::Instant::now())
        {
            match action {
                UnconfirmedAction::Log(log) => log_unconfirmed(log),
                UnconfirmedAction::Effect(_) | UnconfirmedAction::Request(_) => log::error!(
                    "IB unconfirmed orders asked for {action:?}, which only the execution session performs"
                ),
            }
        }
    }

    pub(super) fn order_by_client(&self, client_order_id: ClientOrderId) -> Option<&TrackedOrder> {
        if let Some(order) = self.auxiliary_orders.get(&client_order_id) {
            return Some(order);
        }

        self.order_id_map
            .get(&client_order_id)
            .and_then(|order_id| self.order(*order_id))
    }

    pub(super) fn order_by_client_mut(
        &mut self,
        client_order_id: ClientOrderId,
    ) -> Option<&mut TrackedOrder> {
        if self.auxiliary_orders.contains_key(&client_order_id) {
            return self.auxiliary_orders.get_mut(&client_order_id);
        }

        let order_id = self.order_id_map.get(&client_order_id).copied()?;
        self.order_mut(order_id)
    }

    pub(super) fn cancel_selector(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: Option<&VenueOrderId>,
    ) -> anyhow::Result<Option<IbOrderSelector>> {
        // A duplicate member shares its raw order ID with another physical order, so
        // only its permanent ID identifies it
        if let Some(order) = self.auxiliary_orders.get(&client_order_id)
            && order.perm_id > 0
        {
            return Ok(Some(IbOrderSelector::PermId(order.perm_id)));
        }

        if let Some(order_id) = self.order_id_map.get(&client_order_id) {
            return Ok(Some(IbOrderSelector::OrderId(*order_id)));
        }

        venue_order_id
            .map(IbOrderSelector::from_venue_order_id)
            .transpose()
    }

    /// Returns the selector that finds an order in IB's open and completed orders: its
    /// permanent ID once tracked, since IB can list a completed order with order ID 0 and
    /// client ID 0.
    pub(super) fn lookup_selector(&self, selector: IbOrderSelector) -> IbOrderSelector {
        let IbOrderSelector::OrderId(order_id) = selector else {
            return selector;
        };

        self.active_orders
            .get(&order_id)
            .filter(|order| order.perm_id > 0)
            .map_or(selector, |order| IbOrderSelector::PermId(order.perm_id))
    }
}

impl OrderTracker {
    pub(super) fn new(client_id: i32) -> Self {
        Self {
            state: Arc::new(Mutex::new(OrderTrackerState {
                groups: AHashMap::new(),
                group_history: FifoCacheMap::new(),
                incarnation_parents: AHashMap::new(),
                order_snapshots: FifoCacheMap::new(),
                auxiliary_orders: AHashMap::new(),
                client_id,
                cancel_when_worked: AHashMap::new(),
                streamed_executions: FifoCacheMap::new(),
                order_id_map: AHashMap::new(),
                venue_order_id_map: AHashMap::new(),
                active_orders: AHashMap::new(),
                terminal_orders: FifoCacheMap::new(),
                terminal_recovery_resolved: FifoCacheMap::new(),
                terminal_evidence_seq: 0,
                fills_held: AHashMap::new(),
                list_entries: AHashMap::new(),
                list_cancel_reasons: AHashMap::new(),
                list_entry_ends: AHashMap::new(),
                restored_parents: AHashMap::new(),
                awaiting_submission: AHashMap::new(),
                what_if_order_ids: FifoCache::new(),
                leg_fills_left_to_positions: FifoCache::new(),
                pending_commission_reports: FifoCache::new(),
                unconfirmed: UnconfirmedOrders::default(),
            })),
            recovery_lock: Arc::new(AsyncMutex::new(())),
            terminal_resolved: Arc::new(tokio::sync::Notify::new()),
            unconfirmed_wake: Arc::new(tokio::sync::Notify::new()),
            update_sync: Arc::default(),
        }
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "Retain the fallible tracker interface used throughout execution callbacks"
    )]
    pub(super) fn lock(&self) -> anyhow::Result<parking_lot::MutexGuard<'_, OrderTrackerState>> {
        Ok(self.state.lock())
    }
}

/// The order tracking, instruments, event sender, clock, and accounts the order update, notice,
/// and command tasks act on. Each task owns a clone; the update and notice streams add venue
/// access for the checks and recoveries they spawn.
#[derive(Clone)]
pub(super) struct ExecutionSession {
    pub(super) orders: OrderTracker,
    pub(super) order_references: OrderReferences,
    pub(super) report_hold: ReportHold,
    pub(super) instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    pub(super) exec_sender: EventSender<ExecutionEvent>,
    pub(super) clock: &'static AtomicTime,
    pub(super) account_id: AccountId,
    pub(super) ib_account: Ustr,
    pub(super) venue: Option<NoticeVenueContext>,
}

#[derive(Clone, Copy)]
pub(super) struct SpreadFillContext<'a> {
    pub(super) order_id: i32,
    pub(super) venue_order_id: VenueOrderId,
    pub(super) client_order_id: ClientOrderId,
    pub(super) spread_instrument_id: InstrumentId,
    pub(super) commission: f64,
    pub(super) commission_currency: &'a str,
    pub(super) ts_init: UnixNanos,
}

#[derive(Debug)]
pub(super) enum OrderCorrelation {
    Tracked {
        order_id: i32,
        context: TrackedOrder,
    },
    Duplicate {
        order_id: i32,
        context: TrackedOrder,
    },
    Untracked {
        reference: Option<OrderReference>,
    },
}

/// A fill of an order this client does not track, held from its arrival until it is emitted, so a
/// commission report that comes late can still reach it however long its contract loads.
///
/// The fee is the report that paired with the execution, or zero in the currency the caller named
/// when the report did not come within 5 s. The fill report is built when the fill goes out,
/// after its contract has loaded.
///
/// Where a fill not yet emitted is, and what each event does to it:
///
/// | Fill is            | Late report      | Order resolved         | 3 s pass or the read fails | Shutdown           |
/// | ------------------ | ---------------- | ---------------------- | -------------------------- | ------------------ |
/// | in the matcher     | pairs (`Paired`) | not applicable         | not applicable             | dropped with a log |
/// | held for its order | sets the fee     | emitted with the order | emitted as a plain report  | emitted            |
/// | emitted            | logged, fee lost | not applicable         | not applicable             | not applicable     |
///
/// A held fill whose contract is loaded goes out when the query of its order ends, within 3 s. One
/// whose contract is not loaded waits for the load, which runs beside the query and ends within
/// `request_timeout` of the first held fill. A query that failed is then run once more, so the
/// order can still reach the engine at its full quantity. The fill goes out as a plain report, or
/// with the order when the order carries it, or is dropped with an error log when the contract
/// cannot be loaded, as a fill report needs its instrument. The fill of an option exercise,
/// assignment, or lapse is no held fill: IB sends it no commission report, so it waits for no
/// order and, when its contract is not loaded, only for the load.
#[derive(Clone, Debug)]
pub(super) struct HeldFill {
    pub(super) execution: ExecutionData,
    pub(super) commission: f64,
    pub(super) commission_currency: String,
    pub(super) ts_init: UnixNanos,
    pub(super) reference: Option<OrderReference>,
    /// Whether the query of the order has ended, so the fill waits only for its contract.
    pub(super) queried: bool,
}

/// An order submitted to the client that has not yet reached IB order tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AwaitingSubmission {
    pub(super) trader_id: TraderId,
    pub(super) strategy_id: StrategyId,
    pub(super) instrument_id: InstrumentId,
    pub(super) order_side: OrderSide,
}

/// How long a request to modify an order stays open after an open-order frame reflected it, as
/// IB can refuse a modify after echoing it. A policy: recorded refusals followed the first echo
/// by 0.0 to 5.7 ms (`docs/wire-facts/orders.md#refused-modifies-leave-the-order-working`), and a
/// partly filled order is not recorded.
pub(super) const MODIFY_REFUSAL_WAIT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug)]
pub(super) struct TrackedOrder {
    pub(super) client_order_id: ClientOrderId,
    pub(super) trader_id: TraderId,
    pub(super) strategy_id: StrategyId,
    pub(super) instrument_id: InstrumentId,
    pub(super) order_side: OrderSide,
    pub(super) order_type: OrderType,
    pub(super) acknowledged: bool,
    pub(super) acceptance_sent: bool,
    pub(super) avg_px: Option<Price>,
    pub(super) pending_cancel: bool,
    pub(super) pending_cancel_command_id: Option<UUID4>,
    pub(super) pending_cancel_ambiguous: bool,
    pub(super) pending_cleanup_cancel: bool,
    pub(super) pending_modify: Option<PendingModifyValues>,
    /// Counts the strategy's cancels and modifies, so the refusal of an earlier one does not
    /// reject a later one.
    pub(super) cancels_sent: u32,
    pub(super) modifies_sent: u32,
    /// Whether TWS reported the order `ApiPending`, held before it was sent to IB.
    pub(super) api_pending_seen: bool,
    /// Whether TWS answered a cancel with `ApiCancelled` and no permanent ID, after which it can
    /// still send the order.
    pub(super) cancel_unconfirmed: bool,
    /// Whether an unconfirmed cancel was answered with `OrderCancelRejected`. A strategy that
    /// cancels on each rejection would loop, so a later unconfirmed cancel stays pending.
    pub(super) unconfirmed_cancel_rejected: bool,
    pub(super) perm_id: i64,
    pub(super) spread_fill_ids: ahash::AHashSet<String>,
    /// Quantity, price, and trigger price of the last `OrderUpdated` sent from an openOrder.
    pub(super) last_update: Option<(Quantity, Option<Price>, Option<Price>)>,
    /// When IB first reported the unaccepted order Inactive without a reason, while the
    /// rejection notice that names the reason is awaited.
    pub(super) inactive_since: Option<tokio::time::Instant>,
    /// The last `orderStatus` IB sent for the order, written only from `orderStatus` frames: an
    /// open-order frame carries no `why_held`. `None` for an order that is new or restored.
    pub(super) last_status: Option<IBOrderStatus>,
    /// The request sent for the order that no status or notice has settled, one slot in which a
    /// later request replaces an earlier one, as in [`OrderContext::pending`].
    /// A strategy cancel also sets `pending_cancel`, a cleanup cancel `pending_cleanup_cancel`,
    /// and a modify `pending_modify`, which carry what the slot does not.
    pub(super) pending: Option<OrderRequest>,
    /// When an open-order frame reflected the pending modify and so cleared `pending_modify`, which
    /// leaves the request open for [`MODIFY_REFUSAL_WAIT`]: a refusal can follow its echo.
    pub(super) modify_echoed_at: Option<tokio::time::Instant>,
    /// The command of the modify that `modify_echoed_at` is for, which a late refusal names.
    pub(super) modify_echoed_command_id: Option<UUID4>,
    /// When a presence check without a rejection reason last started for the order.
    pub(super) presence_check_at: Option<tokio::time::Instant>,
    /// Whether the last presence check a status started failed or timed out, so the same status
    /// again is read again instead of only logged.
    pub(super) status_check_failed: bool,
    /// The open-order frame of an unaccepted order, kept until its status accepts the order, so the
    /// `OrderUpdated` it gives follows `OrderAccepted`.
    pub(super) deferred_open_order: Option<ibapi::orders::OrderData>,
    /// Whether IB has shown a fill of the order, by an execution or a filled quantity, whether or
    /// not the fill has gone out.
    pub(super) fill_seen: bool,
    /// Quantity of the fills sent for the order.
    pub(super) filled: Decimal,
    /// Trade IDs of the fills `filled` counts, so a fill sent again does not count twice.
    pub(super) filled_trade_ids: ahash::AHashSet<TradeId>,
    /// Fill reports of the live fills sent for the order. A terminal recovery keeps them as mass
    /// reconciliation evidence: the node can still hold them queued, and IB's execution listing
    /// can omit them.
    pub(super) live_fills: Vec<FillReport>,
    pub(super) terminal_pending: Option<PendingTerminalRecovery>,
}

/// Requested modify values in IB units, kept until an openOrder reflects them or the
/// modify is rejected, so unrelated openOrder refreshes cannot clear the pending flag.
///
/// Only fields the modify writes are set; `None` leaves a field unchecked. IB reports
/// fields an order type does not use (such as a limit or trail stop price on a plain stop)
/// with undocumented values that can change between openOrder messages.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PendingModifyValues {
    pub(super) total_quantity: Option<f64>,
    pub(super) limit_price: Option<f64>,
    pub(super) aux_price: Option<f64>,
    pub(super) trail_stop_price: Option<f64>,
    pub(super) command_id: Option<UUID4>,
}

const AMENDMENT_TOLERANCE: f64 = 1e-9;

impl PendingModifyValues {
    pub(super) fn matches(&self, order: &ibapi::orders::Order, size_increment: Quantity) -> bool {
        let quantity_matches = self.total_quantity.is_none_or(|requested| {
            let reported = order.total_quantity;
            let scale = requested.abs().max(reported.abs());
            let tolerance = AMENDMENT_TOLERANCE + 8.0 * f64::EPSILON * scale;

            // Cap the rounding allowance to distinguish adjacent valid order sizes
            let tolerance = tolerance.min(size_increment.as_f64() * 0.5);
            (requested - reported).abs() <= tolerance
        });

        let reflects = |requested: Option<f64>, reported: Option<f64>| {
            requested.is_none_or(|requested| {
                reported.is_some_and(|reported| (requested - reported).abs() <= AMENDMENT_TOLERANCE)
            })
        };

        quantity_matches
            && reflects(self.limit_price, order.limit_price)
            && reflects(self.aux_price, order.aux_price)
            && reflects(self.trail_stop_price, order.trail_stop_price)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum IbOrderSelector {
    OrderId(i32),
    PermId(i64),
}

impl IbOrderSelector {
    pub(super) fn from_venue_order_id(venue_order_id: &VenueOrderId) -> anyhow::Result<Self> {
        let raw = venue_order_id.as_str();
        if let Some(perm_id) = raw.strip_prefix("PERM-") {
            return Ok(Self::PermId(perm_id.parse::<i64>().with_context(|| {
                format!("Failed to parse venue_order_id {raw:?} as IB perm_id")
            })?));
        }

        Ok(Self::OrderId(raw.parse::<i32>().with_context(|| {
            format!("Failed to parse venue_order_id {raw:?} as IB order_id")
        })?))
    }

    /// Returns whether an open or completed orders record is the selected order of the client
    /// `client_id`.
    ///
    /// An API order ID identifies an order only together with the client that placed it.
    pub(super) fn matches_order(self, order: &ibapi::orders::Order, client_id: i32) -> bool {
        match self {
            Self::OrderId(order_id) => order.client_id == client_id && order.order_id == order_id,
            Self::PermId(perm_id) => perm_id > 0 && order.perm_id == perm_id,
        }
    }

    /// Returns whether an execution belongs to the selected order of the client `client_id`.
    pub(super) fn matches_execution(
        self,
        execution: &ibapi::orders::Execution,
        client_id: i32,
    ) -> bool {
        match self {
            Self::OrderId(order_id) => {
                execution.client_id == client_id && execution.order_id == order_id
            }
            Self::PermId(perm_id) => perm_id > 0 && execution.perm_id == perm_id,
        }
    }

    /// Looks up the selected order of this client at IB, reading completed orders again until
    /// they list it or `within` has passed.
    pub(super) async fn find(
        self,
        client: &Client,
        within: Duration,
    ) -> anyhow::Result<OrderLookup> {
        ensure_order_listing_link(client)?;

        match self {
            Self::OrderId(order_id) => client.find_order(order_id, within).await,
            Self::PermId(perm_id) => client.find_order_by_perm_id(perm_id, within).await,
        }
        .map_err(order_listing_error)
    }

    /// Returns the IB order ID or the permanent ID the selector names, as the identities
    /// [`TrackedOrder::shares_identity`] takes; an absent permanent ID is 0.
    pub(super) fn identities(self) -> (Option<i32>, i64) {
        match self {
            Self::OrderId(order_id) => (Some(order_id), 0),
            Self::PermId(perm_id) => (None, perm_id),
        }
    }

    pub(super) fn venue_order_id(self) -> VenueOrderId {
        match self {
            Self::OrderId(order_id) => VenueOrderId::from(order_id.to_string()),
            Self::PermId(perm_id) => VenueOrderId::from(format!("PERM-{perm_id}")),
        }
    }

    pub(super) fn label(self) -> String {
        self.venue_order_id().to_string()
    }
}

impl Debug for InteractiveBrokersExecutionClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(InteractiveBrokersExecutionClient))
            .field("core", &self.core)
            .field("config", &self.config)
            .field("instrument_provider", &self.instrument_provider)
            .field(
                "session_established",
                &self.session_established.load(Ordering::Relaxed),
            )
            .field("ib_client", &self.ib_client.is_some())
            .finish_non_exhaustive()
    }
}

impl InteractiveBrokersExecutionClient {
    /// Creates a new [`InteractiveBrokersExecutionClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if client creation fails.
    pub fn new(
        core: ExecutionClientCore,
        config: InteractiveBrokersExecutionClientConfig,
        instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    ) -> anyhow::Result<Self> {
        config.validate()?;

        anyhow::ensure!(
            !config.client_id.unsigned_abs().is_multiple_of(1000),
            "Interactive Brokers execution client_id must not be a multiple of 1000 because order ID partitioning uses client_id % 1000, was {}",
            config.client_id
        );

        let ib_account = ib_account_code(config.account_id.as_deref(), core.account_id);
        let pending_tasks = TaskGroup::new();
        let session_tasks = TaskGroup::new();

        let orders = OrderTracker::new(config.client_id);
        Ok(Self {
            core,
            config,
            ib_account,
            instrument_provider,
            session_established: Arc::new(AtomicBool::new(false)),
            ib_client: None,
            instrument_subscription: None,
            pending_tasks,
            session_tasks,
            next_order_id: Arc::new(Mutex::new(0)),
            order_submit_lock: Arc::new(AsyncMutex::new(())),
            account_query_lock: Arc::new(AsyncMutex::new(())),
            orders,
            order_references: OrderReferences::default(),
            report_hold: ReportHold::default(),
            fill_matcher: Arc::new(Mutex::new(parse::fill_matcher())),
        })
    }

    // Reads the positions, order lists, and executions of a mass status. They are separate
    // requests, so a pass counts only when no execution appeared while it ran: the positions and
    // orders then show exactly the fills the executions list
    async fn read_mass_evidence(
        &self,
        order_cmd: &GenerateOrderStatusReports,
        fill_cmd: &GenerateFillReports,
        position_cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<(
        Vec<PositionStatusReport>,
        OrderEvidence,
        parse::FillEvidence,
    )> {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.request_timeout);

        loop {
            let listed_before = self
                .report_client()?
                .read_execution_ids(fill_cmd.start)
                .await?;
            // Position reports load the instruments of positions, flat ones included, and order
            // and fill reports resolve contracts through the loaded instruments: a fill resolved
            // before its instrument loads is dropped as not loaded, or an order gets another
            // venue's ID
            let position_reports = self.generate_position_status_reports(position_cmd).await?;
            let (order_evidence, fill_evidence) = self
                .report_client()?
                .generate_mass_evidence(order_cmd, fill_cmd.clone())
                .await?;
            self.await_order_updates().await?;

            if self.is_read_quiet(&fill_evidence.execution_ids, &listed_before, fill_cmd.start)? {
                return Ok((position_reports, order_evidence, fill_evidence));
            }
            self.ensure_read_again(deadline)?;
        }
    }

    // Whether IB made no execution while the account was read: the read that ends it lists none
    // but `listed_before`, and each one the stream delivered since `start`, the current UTC day
    // when no start bounds the read
    fn is_read_quiet(
        &self,
        listed: &AHashSet<String>,
        listed_before: &AHashSet<String>,
        start: Option<UnixNanos>,
    ) -> anyhow::Result<bool> {
        let listed_from = start.map_or_else(
            || {
                let now = get_atomic_clock_realtime().get_time_ns().as_u64();
                now - now % NANOSECONDS_IN_DAY
            },
            |start| start.as_u64(),
        );
        Ok(listed.is_subset(listed_before)
            && self
                .orders
                .lock()?
                .streamed_executions
                .iter()
                .all(|(id, ts_event)| ts_event.as_u64() < listed_from || listed.contains(id)))
    }

    // The stream can still hold an execution IB sent before an executions reply ended
    async fn await_order_updates(&self) -> anyhow::Result<()> {
        let timeout = Duration::from_secs(self.config.request_timeout);
        tokio::time::timeout(timeout, self.orders.update_sync.wait())
            .await
            .context("Timed out waiting for the IB order update task")
    }

    fn ensure_read_again(&self, deadline: tokio::time::Instant) -> anyhow::Result<()> {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "IB made a new execution during every read of the account for {:?}, so the positions \
             and orders cannot be matched to the executions; start the node again when the account \
             is quiet",
            Duration::from_secs(self.config.request_timeout)
        );
        log::info!("IB made a new execution while the account was read, reading it again");
        Ok(())
    }

    // The positions IB holds, and `executions` brought up to date with them, with no execution made
    // between the two reads
    async fn read_positions_with_executions(
        &self,
        mut executions: Vec<Executions>,
    ) -> anyhow::Result<(Vec<PositionStatusReport>, Vec<Executions>)> {
        let cmd = GeneratePositionStatusReportsBuilder::default()
            .ts_init(get_atomic_clock_realtime().get_time_ns())
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.request_timeout);
        let mut listed_before = execution_ids(&executions);

        loop {
            let positions = self.generate_position_status_reports(&cmd).await?;
            let latest = self.report_client()?.read_execution_rows(None).await?;
            self.await_order_updates().await?;
            let listed = execution_ids(&latest);
            merge_executions(&mut executions, latest);

            if self.is_read_quiet(&listed, &listed_before, None)? {
                return Ok((positions, executions));
            }
            listed_before.extend(listed);
            self.ensure_read_again(deadline)?;
        }
    }

    // The executions of the days IB serves, or of the current day alone when TWS does not list
    // those of earlier days
    async fn read_recent_executions(&self) -> anyhow::Result<Vec<Executions>> {
        let reports = self.report_client()?;
        // The most IB serves: the fills of a node that was down can be from earlier days
        let start = get_atomic_clock_realtime()
            .get_time_ns()
            .saturating_sub(DurationNanos::from_days(MAX_EXECUTION_DAYS as u64));

        let earlier = tokio::time::timeout(
            EARLIER_EXECUTIONS_TIMEOUT,
            reports.read_execution_rows(Some(start)),
        )
        .await
        .unwrap_or_else(|_| {
            Err(request_timeout_error(
                "executions",
                EARLIER_EXECUTIONS_TIMEOUT,
            ))
        });

        match earlier {
            Ok(executions) => Ok(executions),
            Err(e) => {
                log::warn!("Fills of earlier days were not read from IB: {e:#}");
                reports.read_execution_rows(None).await
            }
        }
    }

    // The listed fills of cached currency pair orders that the orders lack, by order. IB lists
    // the correction of an execution under an ID that differs in its last field only, so it is
    // the same fill, and its latest revision counts. An inferred fill that a position holds stands
    // for the executions made before it under an ID of its own, so none of those is lacking
    fn unapplied_currency_fills(
        &self,
        fill_reports: &[FillReport],
    ) -> anyhow::Result<IndexMap<VenueOrderId, (ClientOrderId, Vec<FillReport>)>> {
        let mut unapplied: IndexMap<VenueOrderId, (ClientOrderId, Vec<FillReport>)> =
            IndexMap::new();
        let held = self.held_trade_ids();
        let cache = self.core.cache();

        for fill in fill_reports {
            if !self.is_currency_pair(&fill.instrument_id) {
                continue;
            }
            let execution = execution_stem(&fill.trade_id);
            let Some(order) = fill
                .client_order_id
                .as_ref()
                .or_else(|| cache.client_order_id(&fill.venue_order_id))
                .and_then(|id| cache.order(id))
                .filter(|order| {
                    order
                        .trade_ids()
                        .into_iter()
                        .all(|trade_id| execution_stem(trade_id) != execution)
                })
            else {
                continue;
            };
            let inferred = inferred_reconciliation_trade_ids(&order)?;
            let is_covered = order.events().iter().any(|event| {
                matches!(
                    event,
                    OrderEventAny::Filled(covering)
                        if covering.ts_event >= fill.ts_event
                            && inferred.contains(&covering.trade_id)
                            && held.contains(&covering.trade_id)
                )
            });

            if is_covered {
                continue;
            }
            let (_, fills) = unapplied
                .entry(fill.venue_order_id)
                .or_insert_with(|| (order.client_order_id(), Vec::new()));

            match fills
                .iter_mut()
                .find(|other| execution_stem(&other.trade_id) == execution)
            {
                Some(other) if fill.trade_id.as_str() > other.trade_id.as_str() => {
                    *other = fill.clone();
                }
                Some(_) => {}
                None => fills.push(fill.clone()),
            }
        }
        Ok(unapplied)
    }

    fn is_currency_pair(&self, instrument_id: &InstrumentId) -> bool {
        matches!(
            self.instrument_provider.find(instrument_id),
            Some(InstrumentAny::CurrencyPair(_))
        )
    }

    // Publishes the fills of cached currency pair orders that the order update stream does not
    // deliver, such as one made while the node was down. IB sends no position row for a pair,
    // and with a lookback reconciliation applies a listed fill of one to its order only, so an
    // event is what gives it to the position. An order whose cached quantity cannot take its
    // fills is left to reconciliation, which brings the quantity up to date
    async fn publish_missed_currency_fills(&self, executions: &[Executions]) -> anyhow::Result<()> {
        let has_currency_order = self
            .core
            .cache()
            .orders_refs(None, None, None, None, None)
            .iter()
            .any(|order| {
                order.account_id() == Some(self.core.account_id)
                    && self.is_currency_pair(&order.instrument_id())
            });

        if !has_currency_order {
            return Ok(());
        }
        // The stream can still hold an execution IB sent before the reply ended
        self.await_order_updates().await?;
        let cmd = GenerateFillReportsBuilder::default()
            .ts_init(get_atomic_clock_realtime().get_time_ns())
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let evidence = self
            .report_client()?
            .generate_fill_evidence_of(executions.to_vec(), cmd)
            .await;

        for (client_order_id, mut fills) in self
            .unapplied_currency_fills(&evidence.reports)?
            .into_values()
        {
            fills.sort_by_key(|fill| fill.ts_event);
            let (quantity, filled) = {
                let cache = self.core.cache();
                let order = cache
                    .order(&client_order_id)
                    .with_context(|| format!("Order {client_order_id} is not cached"))?;
                (order.quantity(), order.filled_qty())
            };
            let total = fills.iter().fold(filled.as_decimal(), |total, fill| {
                total + fill.last_qty.as_decimal()
            });

            if total > quantity.as_decimal() {
                log::warn!(
                    "Fills of order {client_order_id} are not published: they would fill {} of \
                     its quantity {quantity}, so reconciliation settles the order",
                    total.normalize()
                );
                continue;
            }
            let mut state = self.orders.lock()?;
            let order_id = state.order_id_map.get(&client_order_id).copied();

            for fill in fills {
                // The order update stream publishes the fills it delivers
                if state
                    .streamed_executions
                    .contains_key(&fill.trade_id.to_string())
                {
                    continue;
                }
                let event = self.order_fill_event(
                    &client_order_id,
                    client_order_id,
                    fill.venue_order_id,
                    &fill,
                )?;

                if let Some(order) = order_id.and_then(|order_id| state.order_mut(order_id))
                    && order.filled_trade_ids.insert(fill.trade_id)
                {
                    order.filled += fill.last_qty.as_decimal();
                }
                get_exec_event_sender()
                    .send(ExecutionEvent::Order(OrderEventAny::Filled(event)))?;
            }
        }
        Ok(())
    }

    // With a lookback reconciliation applies a listed fill of a currency pair to its order only.
    // An order whose unapplied fills the order update stream all delivered gets no report, as
    // their events apply them to the order and the position. With some delivered and others not,
    // no report gives the others to the position, so the start fails: a new one has no delivered
    // fill, and publishes them
    fn exclude_streamed_currency_orders(
        &self,
        order_reports: &mut Vec<OrderStatusReport>,
        fill_reports: &mut Vec<FillReport>,
    ) -> anyhow::Result<()> {
        let unapplied = self.unapplied_currency_fills(fill_reports)?;
        let state = self.orders.lock()?;

        for (venue_order_id, (client_order_id, fills)) in unapplied {
            let delivered = fills
                .iter()
                .filter(|fill| {
                    state
                        .streamed_executions
                        .contains_key(&fill.trade_id.to_string())
                })
                .count();

            if delivered == 0 {
                continue;
            }
            anyhow::ensure!(
                delivered == fills.len(),
                "order {client_order_id} has fills the order update stream delivered during the \
                 start and fills it did not, so its position would miss the latter; start the \
                 node again"
            );
            order_reports.retain(|report| report.venue_order_id != venue_order_id);
            fill_reports.retain(|fill| fill.venue_order_id != venue_order_id);
        }
        Ok(())
    }

    // Publishes the leg fills of cached combo orders that IB's positions account for, so the leg
    // positions of the order's strategy get them: a leg has no order of its own, and a report of
    // its fill would make an external one. A contract whose cached positions and listed fills
    // that no position holds do not give IB's position keeps its leg fills unpublished, as an
    // earlier correction or a purge can hold them already
    async fn publish_missed_combo_leg_fills(
        &self,
        executions: Vec<Executions>,
    ) -> anyhow::Result<()> {
        let has_combo_order = self
            .core
            .cache()
            .orders_refs(None, None, None, None, None)
            .iter()
            .any(|order| {
                order.account_id() == Some(self.core.account_id)
                    && is_spread_instrument_id(&order.instrument_id())
            });

        if !has_combo_order {
            return Ok(());
        }
        let (position_reports, executions) =
            self.read_positions_with_executions(executions).await?;
        let cmd = GenerateFillReportsBuilder::default()
            .ts_init(get_atomic_clock_realtime().get_time_ns())
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let evidence = self
            .report_client()?
            .generate_fill_evidence_of(executions, cmd)
            .await;
        let held = self.held_trade_ids();
        let legs = {
            let cache = self.core.cache();
            self.cached_combo_leg_fills(&evidence, |id| cache.order(id).is_some())
        };
        let cached_combo: AHashSet<_> = legs.iter().map(|leg| leg.execution_id).collect();
        // The fills IB's positions hold and no cached position does, other than the leg fills to
        // publish: reconciliation applies or offsets them
        let mut unheld: Vec<FillReport> = evidence
            .reports
            .iter()
            .chain(&evidence.combo_leg_reports)
            .filter(|fill| {
                !is_spread_instrument_id(&fill.instrument_id)
                    && !cached_combo.contains(&fill.trade_id)
                    && !held.contains(&fill.trade_id)
            })
            .cloned()
            .collect();
        let mut unapplied: Vec<(InstrumentId, Vec<CachedLegFill>)> = Vec::new();
        {
            let state = self.orders.lock()?;

            for leg in legs {
                if held.contains(&leg.fill.trade_id) {
                    continue;
                }

                if Self::is_leg_fill_queued(&state, &leg) {
                    unheld.push(leg.fill);
                    continue;
                }

                match unapplied.iter_mut().find(|(instrument_id, _)| {
                    self.is_same_contract(instrument_id, &leg.fill.instrument_id)
                }) {
                    Some((_, legs)) => legs.push(leg),
                    None => unapplied.push((leg.fill.instrument_id, vec![leg])),
                }
            }
        }
        let mut events = Vec::new();

        for (instrument_id, mut legs) in unapplied {
            let is_contract = |id: &InstrumentId| self.is_same_contract(id, &instrument_id);
            // A fill made before a cached position's current cycle opened is history the
            // position left out: publishing or counting it would apply it on top
            let opened = self
                .core
                .cache()
                .positions(None, None, None, Some(&self.core.account_id), None)
                .iter()
                .filter(|position| is_contract(&position.instrument_id))
                .map(|position| position.ts_opened)
                .max()
                .unwrap_or_default();
            legs.retain(|leg| leg.fill.ts_event >= opened);

            if legs.is_empty() {
                continue;
            }
            let cached: Decimal = self
                .core
                .cache()
                .positions_open(None, None, None, Some(&self.core.account_id), None)
                .iter()
                .filter(|position| is_contract(&position.instrument_id))
                .map(|position| position.signed_decimal_qty())
                .sum();
            let pending: Decimal = unheld
                .iter()
                .chain(legs.iter().map(|leg| &leg.fill))
                .filter(|fill| is_contract(&fill.instrument_id) && fill.ts_event >= opened)
                .map(signed_fill_qty)
                .sum();
            let venue: Decimal = position_reports
                .iter()
                .filter(|report| is_contract(&report.instrument_id))
                .map(|report| report.signed_decimal_qty)
                .sum();

            if cached + pending != venue {
                log::warn!(
                    "Leg fills of {instrument_id} (contract ID {}) are not published: the cached \
                     positions and the fills they do not hold give {}, but IB holds {}, so \
                     reconciliation settles the position",
                    self.contract_id(&instrument_id).unwrap_or_default(),
                    (cached + pending).normalize(),
                    venue.normalize()
                );
                continue;
            }

            for leg in legs {
                let event = self.combo_leg_filled(&leg.spread_order_id, &leg.fill)?;
                events.push((leg, event));
            }
        }

        for (leg, event) in events {
            // The order update stream can have published it, or publish it later
            let publish = {
                let mut state = self.orders.lock()?;
                let publish = !Self::is_leg_fill_queued(&state, &leg);
                let order_id = state.order_id_map.get(&leg.spread_order_id).copied();

                if let Some(order) = order_id.and_then(|order_id| state.order_mut(order_id)) {
                    order.spread_fill_ids.insert(leg.execution_id.to_string());
                }
                publish
            };

            if publish {
                get_exec_event_sender()
                    .send(ExecutionEvent::Order(OrderEventAny::Filled(event)))?;
            }
        }
        Ok(())
    }

    // The leg fills of cached combo orders that the order update stream delivered and no cached
    // position holds yet, whose events apply after the reports of a read made since. The others
    // are left to the position reports
    fn settle_combo_leg_fills(
        &self,
        evidence: &parse::FillEvidence,
    ) -> anyhow::Result<Vec<FillReport>> {
        let held = self.held_trade_ids();
        let legs = {
            let cache = self.core.cache();
            self.cached_combo_leg_fills(evidence, |id| cache.order(id).is_some())
        };
        let mut state = self.orders.lock()?;
        let mut queued = Vec::new();

        for leg in legs {
            if held.contains(&leg.fill.trade_id) {
                continue;
            }

            if Self::is_leg_fill_queued(&state, &leg) {
                queued.push(leg.fill);
            } else {
                state
                    .leg_fills_left_to_positions
                    .add(leg.execution_id.to_string());
            }
        }
        Ok(queued)
    }

    // Whether the order update stream delivered the leg execution, or its fill went out before
    fn is_leg_fill_queued(state: &OrderTrackerState, leg: &CachedLegFill) -> bool {
        let execution_id = leg.execution_id.to_string();
        state.streamed_executions.contains_key(&execution_id)
            || state
                .order_id_map
                .get(&leg.spread_order_id)
                .and_then(|order_id| state.order(*order_id))
                .is_some_and(|order| order.spread_fill_ids.contains(&execution_id))
    }

    // The fill event of a combo leg, under the trader and strategy of the combo order
    fn combo_leg_filled(
        &self,
        spread_order_id: &ClientOrderId,
        fill: &FillReport,
    ) -> anyhow::Result<OrderFilled> {
        let cache = self.core.cache();
        let mut client_order_id = fill
            .client_order_id
            .context("Leg fill has no client order ID")?;
        let mut venue_order_id = fill.venue_order_id;

        // An earlier start that did not cache the combo order made an order of the leg, which
        // ended with the fills it had: a later fill needs IDs of its own
        if cache.order(&client_order_id).is_some()
            || cache.client_order_id(&venue_order_id).is_some()
        {
            client_order_id = ClientOrderId::from(format!("{client_order_id}-{}", fill.trade_id));
            venue_order_id = VenueOrderId::from(format!("{venue_order_id}-{}", fill.trade_id));
        }
        self.order_fill_event(spread_order_id, client_order_id, venue_order_id, fill)
    }

    // The fill event of `fill` under the trader, strategy, and type of the cached order `order_id`
    fn order_fill_event(
        &self,
        order_id: &ClientOrderId,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        fill: &FillReport,
    ) -> anyhow::Result<OrderFilled> {
        let cache = self.core.cache();
        let order = cache
            .order(order_id)
            .with_context(|| format!("Order {order_id} is not cached"))?;
        let instrument = self
            .instrument_provider
            .find(&fill.instrument_id)
            .with_context(|| format!("Instrument {} is not loaded", fill.instrument_id))?;

        Ok(OrderFilled::new(
            order.trader_id(),
            order.strategy_id(),
            fill.instrument_id,
            client_order_id,
            venue_order_id,
            fill.account_id,
            fill.trade_id,
            fill.order_side,
            order.order_type(),
            fill.last_qty,
            fill.last_px,
            instrument.quote_currency(),
            fill.liquidity_side,
            UUID4::new(),
            fill.ts_event,
            fill.ts_init,
            true,
            fill.venue_position_id,
            Some(fill.commission),
            None,
            None,
        ))
    }

    // The trade IDs the cached positions of the account hold, open, closed, or an archived cycle.
    // A combo leg's trade ID ends with the leg's position, so its execution ID is held too
    fn held_trade_ids(&self) -> AHashSet<TradeId> {
        let cache = self.core.cache();
        let account_id = Some(&self.core.account_id);
        let positions = cache.positions(None, None, None, account_id, None);
        let snapshots = cache.position_snapshots(None, account_id);
        let mut held = AHashSet::new();

        for position in positions
            .iter()
            .map(|position| &**position)
            .chain(&snapshots)
        {
            let replayed = position
                .replay_events
                .iter()
                .filter_map(|event| match event {
                    PositionReplayEvent::Filled(fill) => Some(fill.trade_id),
                    _ => None,
                });

            for trade_id in position.trade_ids.iter().copied().chain(replayed) {
                held.insert(trade_id);

                if let Some((execution_id, leg_position)) = trade_id.as_str().rsplit_once('-')
                    && leg_position.parse::<usize>().is_ok()
                {
                    held.insert(TradeId::new(execution_id));
                }
            }
        }
        held
    }

    pub(super) fn contract_id(&self, instrument_id: &InstrumentId) -> Option<i32> {
        self.instrument_provider
            .instrument_id_to_ib_contract(instrument_id)
            .map(|contract| contract.contract_id)
            .filter(|contract_id| *contract_id != 0)
    }

    // Whether the two IDs name one IB contract
    fn is_same_contract(&self, instrument_id: &InstrumentId, other: &InstrumentId) -> bool {
        instrument_id == other
            || self
                .contract_id(instrument_id)
                .is_some_and(|id| Some(id) == self.contract_id(other))
    }

    // Takes `fills` out of the positions IB reports, so reconciliation leaves them to their events
    fn exclude_from_position_reports(
        &self,
        reports: &mut Vec<PositionStatusReport>,
        fills: &[FillReport],
        ts_init: UnixNanos,
    ) {
        for fill in fills {
            // IB lists no row for a contract that went flat before today
            let index = reports.iter().position(|report| {
                self.is_same_contract(&report.instrument_id, &fill.instrument_id)
            });
            let held = index.map_or(Decimal::ZERO, |index| reports[index].signed_decimal_qty);
            let remaining = held - signed_fill_qty(fill);
            let side = match remaining.cmp(&Decimal::ZERO) {
                std::cmp::Ordering::Greater => PositionSide::Long,
                std::cmp::Ordering::Less => PositionSide::Short,
                std::cmp::Ordering::Equal => PositionSide::Flat,
            };
            let quantity = Quantity::from_decimal_dp(remaining.abs(), fill.last_qty.precision)
                .expect("a position quantity fits the precision of its fills");
            let instrument_id =
                index.map_or(fill.instrument_id, |index| reports[index].instrument_id);
            let report = PositionStatusReport::new(
                fill.account_id,
                instrument_id,
                side,
                quantity,
                ts_init,
                ts_init,
                None,
                None,
                None,
            );

            match index {
                Some(index) => reports[index] = report,
                None => reports.push(report),
            }
        }
    }

    async fn gate_mass_terminal_reports(
        &self,
        client: &Client,
        reports: &mut [OrderStatusReport],
        evidence: &mut parse::FillEvidence,
    ) -> anyhow::Result<()> {
        let timeout =
            updates::terminal_resolver_deadline(Duration::from_secs(self.config.request_timeout));
        let started = client.restored_outages();
        let gated = tokio::time::timeout(timeout, async {
            loop {
                // A resolver can finish between the lock release and the await.
                let notification = self.orders.terminal_resolved.notified();
                tokio::pin!(notification);
                notification.as_mut().enable();
                let unresolved = {
                    let mut state = self.orders.lock()?;
                    let mut unresolved = false;
                    for report in reports.iter_mut() {
                        unresolved |=
                            self.merge_mass_terminal_report(&mut state, report, evidence)?;
                    }
                    unresolved
                };

                if !unresolved {
                    return Ok(());
                }
                notification.await;
            }
        })
        .await;

        match gated {
            Ok(result) => result,
            Err(_) => {
                // A resolver stopped by an outage leaves its record to the restore pass
                if !updates::link_held_since(client, started) {
                    return Err(OrderListingLinkLost.into());
                }
                let state = self.orders.lock()?;
                for report in reports.iter() {
                    if Self::pending_terminal_for_report(&state, report)?.is_some() {
                        log::warn!(
                            "IB terminal recovery for {} did not finish within {timeout:?} of mass reconciliation, its venue state needs reconciliation: reporting the order as IB lists it",
                            report.venue_order_id
                        );
                    }
                }
                Ok(())
            }
        }
    }

    fn merge_mass_terminal_report(
        &self,
        state: &mut OrderTrackerState,
        report: &mut OrderStatusReport,
        evidence: &mut parse::FillEvidence,
    ) -> anyhow::Result<bool> {
        let target = IbOrderSelector::from_venue_order_id(&report.venue_order_id)?;
        state.record_report_fill_seen(report)?;

        if let Some(id) = Self::pending_terminal_for_report(state, report)? {
            let fills: Vec<_> = evidence
                .reports
                .iter()
                .filter(|fill| {
                    fill.venue_order_id == report.venue_order_id
                        && fill.instrument_id == report.instrument_id
                })
                .cloned()
                .collect();

            if let Err(e) = self
                .session(None)
                .merge_terminal_report(state, report, &fills)
            {
                log::warn!(
                    "Cannot merge IB mass report for {} into its terminal recovery: {e:#}",
                    report.venue_order_id
                );
            }

            if state.pending_terminal(id).is_some() {
                return Ok(true);
            }
        }
        let perm_id = match target {
            IbOrderSelector::PermId(perm_id) => perm_id,
            IbOrderSelector::OrderId(id) => state.order(id).map_or(0, |order| order.perm_id),
        };
        let Some(resolved) = state.terminal_recovery_resolved.get(&perm_id) else {
            return Ok(false);
        };

        if let Some(published) = &resolved.report
            && (!report.order_status.is_closed() || published.filled_qty >= report.filled_qty)
        {
            *report = published.clone();
        }

        for fill in &resolved.fills {
            if let Some(existing) = evidence
                .reports
                .iter_mut()
                .find(|existing| existing.trade_id == fill.trade_id)
            {
                if existing.commission.is_zero() {
                    existing.commission = fill.commission;
                }
            } else {
                evidence.reports.push(fill.clone());
            }
        }
        // Fills the engine already applied account for the reported quantity as well
        let cached = report.client_order_id.and_then(|id| {
            self.core.cache().order(&id).map(|order| {
                (
                    order.filled_qty().as_decimal(),
                    order
                        .trade_ids()
                        .into_iter()
                        .copied()
                        .collect::<AHashSet<_>>(),
                )
            })
        });
        let (accounted, mut seen) = cached.unwrap_or_default();
        let accounted = accounted
            + evidence
                .reports
                .iter()
                .filter(|fill| {
                    fill.venue_order_id == report.venue_order_id && seen.insert(fill.trade_id)
                })
                .map(|fill| fill.last_qty.as_decimal())
                .sum::<Decimal>();
        let exhausted =
            resolved.exhausted && report.filled_qty.as_decimal() <= resolved.reported_filled;
        if !exhausted && accounted < report.filled_qty.as_decimal() {
            log::warn!(
                "IB mass reconciliation lacks executions for {} that terminal recovery published, its venue state needs reconciliation: fills account for {accounted} of {}",
                report.venue_order_id,
                report.filled_qty
            );
        }
        Ok(false)
    }

    // Returns the IB order ID of the order pending terminal recovery that a mass report names
    fn pending_terminal_for_report(
        state: &OrderTrackerState,
        report: &OrderStatusReport,
    ) -> anyhow::Result<Option<i32>> {
        let (order_id, perm_id) =
            IbOrderSelector::from_venue_order_id(&report.venue_order_id)?.identities();
        Ok(state.pending_terminals().find_map(|(id, order, _)| {
            (order.named_by(id, order_id, report.client_order_id, perm_id)
                && report.instrument_id == order.instrument_id)
                .then_some(id)
        }))
    }

    // Captures the thread-local exec event sender, which tokio worker threads do not have
    pub(super) fn session(&self, venue: Option<NoticeVenueContext>) -> ExecutionSession {
        ExecutionSession {
            orders: self.orders.clone(),
            order_references: self.order_references.clone(),
            report_hold: self.report_hold.clone(),
            instrument_provider: Arc::clone(&self.instrument_provider),
            exec_sender: get_exec_event_sender(),
            clock: get_atomic_clock_realtime(),
            account_id: self.core.account_id,
            ib_account: self.ib_account,
            venue,
        }
    }

    // A session with venue access for the recovery of an order's fills from its executions, which
    // runs on a session task
    fn recovery_session(&self, client: &Arc<Client>) -> ExecutionSession {
        self.session(
            self.session_tasks
                .spawner()
                .ok()
                .map(|tasks| NoticeVenueContext {
                    client: Arc::clone(client),
                    request_timeout_secs: self.config.request_timeout,
                    fetch_all_open_orders: self.config.fetch_all_open_orders,
                    cancellation: tasks.cancellation_token(),
                    tasks,
                    recovery: Arc::default(),
                }),
        )
    }

    // Returns the record of `records` that `target` names, failing when an API order ID names
    // several permanent IDs
    pub(super) fn find_order_data(
        records: &[ibapi::orders::OrderData],
        target: IbOrderSelector,
        ib_account: Ustr,
        client_id: i32,
    ) -> anyhow::Result<Option<&ibapi::orders::OrderData>> {
        let mut found: Option<&ibapi::orders::OrderData> = None;

        for data in records.iter().filter(|data| {
            data.order.account == ib_account && target.matches_order(&data.order, client_id)
        }) {
            if let Some(previous) = found {
                anyhow::ensure!(
                    previous.order.perm_id == data.order.perm_id,
                    "IB API order ID identifies multiple permanent IDs"
                );
            }
            found = Some(data);
        }

        Ok(found)
    }

    fn submit_order_list_with_orders(
        &self,
        cmd: SubmitOrderList,
        orders: Vec<OrderAny>,
    ) -> anyhow::Result<()> {
        self.seed_instruments_from_cache(orders.iter().map(|order| order.instrument_id()));
        let client = self.ib_client.as_ref().context("IB client not connected")?;
        self.seed_price_magnifiers_from_cache(orders.iter().map(OrderAny::instrument_id));

        for order in &orders {
            Self::register_awaiting_submission(
                order.client_order_id(),
                AwaitingSubmission {
                    trader_id: order.trader_id(),
                    strategy_id: cmd.strategy_id,
                    instrument_id: order.instrument_id(),
                    order_side: order.order_side(),
                },
                &self.orders,
            )?;
        }
        let client_order_ids: Vec<_> = orders.iter().map(OrderAny::client_order_id).collect();

        let session = self.session(None);
        let next_order_id = Arc::clone(&self.next_order_id);
        let client_clone = client.as_arc().clone();
        let order_submit_lock = Arc::clone(&self.order_submit_lock);
        let request_timeout_secs = self.config.request_timeout;

        let future = async move {
            if let Err(e) = session
                .handle_submit_order_list_async(
                    &cmd,
                    &orders,
                    &client_clone,
                    &next_order_id,
                    &order_submit_lock,
                    request_timeout_secs,
                )
                .await
            {
                log::error!("Error submitting order list: {e}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            let mut state = self.orders.lock()?;
            for client_order_id in client_order_ids {
                state.take_awaiting_submission(client_order_id);
            }
            return Err(e).context("failed to register IB execution command task");
        }

        Ok(())
    }

    // The provider is seeded from the cache when the client is created, so an instrument loaded
    // later (by a data client, say) reaches the cache with its price magnifier but not the
    // provider. The command handlers request any magnifier still missing from IB.
    pub(super) fn seed_price_magnifiers_from_cache(
        &self,
        instrument_ids: impl IntoIterator<Item = InstrumentId>,
    ) {
        let cache = self.core.cache();

        for instrument_id in instrument_ids {
            self.instrument_provider
                .seed_price_magnifier_from_cache(&cache, &instrument_id);
        }
    }

    fn modify_display_size(&self, cmd: &ModifyOrder) -> anyhow::Result<Option<i32>> {
        let Some(quantity) = cmd.quantity else {
            return Ok(None);
        };

        match self.core.cache().order(&cmd.client_order_id) {
            Some(order) => requested_display_size(&order, quantity),
            None => Ok(None),
        }
    }

    pub(super) fn reserve_order_ids(
        next_order_id: &Mutex<i32>,
        client: &Client,
        count: usize,
    ) -> anyhow::Result<Range<i32>> {
        let mut guard = next_order_id.lock();
        anyhow::ensure!(
            *guard > 0,
            "No valid Interactive Brokers order ID available"
        );

        let first_id = (*guard).max(client.peek_next_order_id());
        let end = i32::try_from(count)
            .ok()
            .and_then(|count| first_id.checked_add(count))
            .context("Interactive Brokers order IDs are exhausted")?;
        *guard = end;
        Ok(first_id..end)
    }

    // IB refuses every order ID below the client's next valid ID (error 103), so an ID above the
    // client's partition is used as given. A lower one is moved into the partition
    fn apply_client_order_id_floor(next_id: i32, client_id: i32) -> i32 {
        if Self::is_order_id_above_client_floor(next_id, client_id) {
            next_id
        } else {
            Self::client_order_id_floor(client_id)
                + next_id.rem_euclid(ORDER_ID_PARTITION_SIZE).max(1)
        }
    }

    fn client_order_id_floor(client_id: i32) -> i32 {
        (client_id.unsigned_abs() % 1000) as i32 * ORDER_ID_PARTITION_SIZE
    }

    fn is_order_id_above_client_floor(order_id: i32, client_id: i32) -> bool {
        let floor = Self::client_order_id_floor(client_id);
        floor == 0 || order_id > floor
    }

    // IB refuses an order ID at or below one the same client already used (error 103). A next
    // valid ID below the client's partition says nothing about this client's IDs, so the start
    // also clears the highest ID this client has in orders IB lists
    fn initial_order_id(next_id: i32, client_id: i32, highest_used_order_id: Option<i32>) -> i32 {
        let client_scoped_next_id = Self::apply_client_order_id_floor(next_id, client_id);
        let order_id = highest_used_order_id.map_or(client_scoped_next_id, |order_id| {
            client_scoped_next_id.max(order_id.saturating_add(1))
        });

        let floor = Self::client_order_id_floor(client_id);
        let ceiling = floor + ORDER_ID_PARTITION_SIZE;

        if floor > 0 && order_id >= ceiling {
            log::warn!(
                "Interactive Brokers order IDs for client_id {client_id} start at {order_id}, above its partition ({} to {}): IB refuses every ID below its next valid ID (error 103)",
                floor + 1,
                ceiling - 1,
            );
        }

        order_id
    }

    /// Gets the next valid order ID from IB.
    ///
    /// # Errors
    ///
    /// Returns an error if getting the next order ID fails.
    async fn get_next_order_id(&self) -> anyhow::Result<i32> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;

        let timeout_dur = Duration::from_secs(self.config.request_timeout);
        let order_id = tokio::time::timeout(timeout_dur, client.next_valid_order_id())
            .await
            .context("Timeout getting next order ID")??;
        Ok(order_id)
    }

    // Orders need the account, which the engine registers from the first account state
    async fn await_account_registered(&self) -> anyhow::Result<()> {
        let account_id = self.core.account_id;
        tokio::time::timeout(ACCOUNT_REGISTRATION_TIMEOUT, async {
            while self.core.cache().account(&account_id).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .with_context(|| {
            format!(
                "Account {account_id} was not registered within {ACCOUNT_REGISTRATION_TIMEOUT:?}"
            )
        })
    }

    async fn get_highest_open_order_id(&self, client: &Client) -> anyhow::Result<Option<i32>> {
        let timeout_dur = Duration::from_secs(self.config.request_timeout);
        let subscription = tokio::time::timeout(
            timeout_dur,
            request_open_orders(client, self.config.fetch_all_open_orders),
        )
        .await
        .context("Timeout requesting open orders for next order ID initialization")??;
        let open_orders = collect_order_data(subscription, timeout_dur)
            .await
            .context("Failed to read open orders for next order ID initialization")?;
        let mut highest_order_id = None;
        let mut snapshots = Vec::new();
        // A live execution can precede the first report request
        self.bind_cached_order_references();

        for data in open_orders {
            if data.order.account == self.ib_account {
                snapshots.push(data.clone());
            }

            if data.order.client_id != self.config.client_id
                || !Self::is_order_id_above_client_floor(data.order.order_id, self.config.client_id)
            {
                continue;
            }

            highest_order_id = Some(
                highest_order_id.map_or(data.order.order_id, |current: i32| {
                    current.max(data.order.order_id)
                }),
            );
        }

        let cancel_again: Vec<(i32, ClientOrderId)> = {
            let cache = self.core.cache();
            let mut state = self.orders.lock()?;

            for data in &snapshots {
                let venue_id = parse::ib_venue_order_id(data.order.order_id, data.order.perm_id);

                let Some(id) = cache.client_order_id(&venue_id) else {
                    continue;
                };

                let Some(order) = cache.order(id) else {
                    continue;
                };

                if cache.client_id(id) != Some(&self.core.client_id)
                    || order.account_id() != Some(self.core.account_id)
                    || data.order.client_id != self.config.client_id
                {
                    continue;
                }

                if state
                    .pending_terminal_sharing(None, Some(*id), data.order.perm_id)
                    .is_some()
                    || state.terminal_orders.iter().any(|(_, tracked)| {
                        tracked.client_order_id == *id
                            && (tracked.perm_id == 0
                                || data.order.perm_id == 0
                                || tracked.perm_id == data.order.perm_id)
                    })
                {
                    continue;
                }

                if let Some(existing) = state.venue_order_id_map.get(&data.order.order_id)
                    && *existing != *id
                {
                    continue;
                }

                state.order_id_map.insert(*id, data.order.order_id);
                state.venue_order_id_map.insert(data.order.order_id, *id);
                state
                    .active_orders
                    .entry(data.order.order_id)
                    .or_insert_with(|| TrackedOrder::recovered(&order, data.order.perm_id));
            }

            for data in &snapshots {
                state.observe_order_data(data, self.core.account_id, false)?;
            }

            // A restart forgets which cancels TWS had not confirmed, and TWS can still send
            // such an order
            for order in cache.orders(None, None, None, Some(&self.core.account_id), None) {
                let id = order.client_order_id();

                if cache.client_id(&id) == Some(&self.core.client_id)
                    && !state.order_id_map.contains_key(&id)
                    && shows_unconfirmed_cancel(&order)
                {
                    state.cancel_when_worked.entry(id).or_insert(false);
                }
            }

            snapshots
                .iter()
                .filter_map(|data| {
                    state
                        .take_cancel_when_worked(data)
                        .map(|id| (data.order.order_id, id))
                })
                .collect()
        };

        // Created for every order before the first send, as all of them are marked sent
        let cancel_again: Vec<_> = cancel_again
            .into_iter()
            .map(|(order_id, client_order_id)| {
                let cancel = CancelWhenWorked::new(self.orders.clone(), client_order_id);
                (order_id, cancel)
            })
            .collect();

        for (order_id, cancel) in cancel_again {
            log::warn!(
                "TWS works IB order ID {order_id}, whose cancel it had not confirmed, so the cancel goes out again"
            );
            let send = async { client.cancel_order(order_id).await.map(drop) };

            let error = match tokio::time::timeout(timeout_dur, send).await {
                Ok(Ok(())) => {
                    cancel.sent();
                    continue;
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => "the send timed out".to_string(),
            };
            log::warn!("Cannot cancel IB order ID {order_id} again: {error}");
        }

        Ok(highest_order_id)
    }

    async fn get_highest_completed_order_id(&self, client: &Client) -> anyhow::Result<Option<i32>> {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.request_timeout);
        let subscription = tokio::time::timeout_at(
            deadline,
            client.completed_orders(ibapi::orders::ApiOnly::No),
        )
        .await
        .context("Timeout requesting completed orders for next order ID initialization")??;

        Self::highest_completed_order_id(subscription, self.config.client_id, deadline).await
    }

    // IB lists completed orders for a limited period only. A snapshot that fails, drops records,
    // or does not reach IB's end marker by the deadline is an error, since a missing order could
    // hold the highest ID
    pub(super) async fn highest_completed_order_id<S>(
        mut subscription: S,
        client_id: i32,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<Option<i32>>
    where
        S: futures_util::Stream<Item = Result<SubscriptionItem<CompletedOrder>, ibapi::Error>>
            + Unpin,
    {
        let read_snapshot = async {
            let mut highest_order_id = None;

            while let Some(item) = subscription.next().await {
                let data = match item? {
                    SubscriptionItem::Data(data) => data,
                    SubscriptionItem::Gap(gap @ Gap::Lagged { .. }) => {
                        anyhow::bail!("Completed orders snapshot dropped records: {gap}");
                    }
                    SubscriptionItem::Gap(gap) => {
                        log::warn!("IB gap on completed orders snapshot: {gap}");
                        continue;
                    }
                    SubscriptionItem::Notice(notice) => {
                        log::warn!("IB notice on completed orders snapshot: {notice}");
                        continue;
                    }
                };

                let order_id = data.order.order_id;
                if data.order.client_id == client_id
                    && Self::is_order_id_above_client_floor(order_id, client_id)
                {
                    highest_order_id = highest_order_id.max(Some(order_id));
                }
            }

            Ok(highest_order_id)
        };

        tokio::time::timeout_at(deadline, read_snapshot)
            .await
            .context("Timeout reading completed orders for next order ID initialization")?
            .context("Failed to read completed orders for next order ID initialization")
    }

    fn begin_task_shutdown(&self) {
        self.pending_tasks.begin_shutdown();
        self.session_tasks.begin_shutdown();
        self.session_established.store(false, Ordering::Release);
        self.core.clear_session_established();
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, pending_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.pending_tasks
                .finish_shutdown(Duration::from_secs(2), Duration::from_secs(2)),
        );
        session_result.context("failed to finish IB execution session tasks")?;
        pending_result.context("failed to finish IB execution command tasks")?;
        Ok(())
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.pending_tasks.is_open() {
            self.begin_task_shutdown();
            self.finish_tasks().await?;
            self.ib_client = None;
            self.session_tasks
                .start_generation()
                .context("failed to start IB execution session task generation")?;
            self.pending_tasks
                .start_generation()
                .context("failed to start IB execution command task generation")?;
        }

        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.begin_task_shutdown();
        self.ib_client = None;
        let tasks_result = self.finish_tasks().await;
        self.session_established.store(false, Ordering::Release);
        self.core.clear_session_established();
        tasks_result
    }

    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let core = self.core.clone();
        let provider = Arc::clone(&self.instrument_provider);
        let report_hold = self.report_hold.clone();

        let handler = TypedHandler::from(move |instrument: &InstrumentAny| {
            report_hold.instrument_cached(instrument.id());
            let venue = instrument.id().venue;
            if venue == core.venue
                || core.cache().client_id_for_venue(&venue) == Some(&core.client_id)
            {
                provider.update_cached_instrument(instrument.clone());
            }
        });

        self.instrument_subscription = Some(InstrumentSubscription::new(
            "data.instrument.*".into(),
            handler,
        ));
    }
}

// Implementation of ExecutionClient trait
#[async_trait::async_trait(?Send)]
impl ExecutionClient for InteractiveBrokersExecutionClient {
    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Relaxed)
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        self.core.venue
    }

    // IB uses a broker venue for the client while routing exchange-MIC instruments;
    // contract transformation remains the authority for actual venue support.
    fn handles_order_venue(&self, _venue: Venue) -> bool {
        true
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        self.instrument_provider
            .update_cached_instrument(instrument);
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn retain_unresolved_submissions(&self) -> bool {
        true
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    fn generate_account_state(
        &self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        reported: bool,
        ts_event: UnixNanos,
        info: Option<Params>,
    ) -> anyhow::Result<()> {
        let factory = OrderEventFactory::new(
            self.core.trader_id,
            self.core.account_id,
            self.core.account_type,
            self.core.base_currency,
        );
        let state = factory.generate_account_state(
            balances,
            margins,
            reported,
            ts_event,
            get_atomic_clock_realtime().get_time_ns(),
            info,
        );
        get_exec_event_sender()
            .send(ExecutionEvent::Account(state))
            .map_err(|e| anyhow::anyhow!("Failed to send account state: {e}"))
    }

    fn start(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();
        self.begin_task_shutdown();
        self.report_hold.stop();
        Ok(())
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let order = self.core.get_order(&cmd.client_order_id)?;
        if let Err(reason) = validate_order(&order) {
            let reason = reason.to_string();
            Self::send_order_denied(
                cmd.order_init.trader_id,
                cmd.strategy_id,
                cmd.instrument_id,
                cmd.order_init.client_order_id,
                &reason,
                Some(cmd.command_id),
            )?;
            return Ok(());
        }

        if let Err(reason) = self.ensure_client_ready_for_order_request("submit order") {
            self.deny_submit_order_not_ready(&cmd, &reason)?;
            return Ok(());
        }

        self.seed_instruments_from_cache([cmd.instrument_id]);
        self.seed_price_magnifiers_from_cache([cmd.instrument_id]);

        let client = self.ib_client.as_ref().context("IB client not connected")?;
        let client_order_id = cmd.order_init.client_order_id;
        Self::register_awaiting_submission(
            client_order_id,
            AwaitingSubmission {
                trader_id: cmd.order_init.trader_id,
                strategy_id: cmd.strategy_id,
                instrument_id: cmd.instrument_id,
                order_side: cmd.order_init.order_side,
            },
            &self.orders,
        )?;

        let session = self.session(None);
        let next_order_id = Arc::clone(&self.next_order_id);
        let order_submit_lock = Arc::clone(&self.order_submit_lock);
        let client_clone = client.as_arc().clone();
        let request_timeout_secs = self.config.request_timeout;

        let future = async move {
            if let Err(e) = session
                .handle_submit_order_async(
                    &cmd,
                    &client_clone,
                    &next_order_id,
                    &order_submit_lock,
                    request_timeout_secs,
                )
                .await
            {
                log::error!("Error submitting order: {e}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            self.orders
                .lock()?
                .take_awaiting_submission(client_order_id);
            return Err(e).context("failed to register IB execution command task");
        }

        Ok(())
    }

    fn provides_bulk_position_coverage(&self, instrument_id: InstrumentId) -> bool {
        self.instrument_provider
            .has_position_report_coverage(instrument_id)
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.session_established.load(Ordering::Relaxed)
            && self.session_tasks.is_open()
            && self.pending_tasks.is_open()
        {
            log::debug!("Interactive Brokers execution client already connected");
            return Ok(());
        }

        self.prepare_task_groups().await?;
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {});

        log::info!("Connecting Interactive Brokers execution client...");

        log::debug!(
            "Execution client config host={} port={} client_id={} account_id={:?} request_timeout={} connection_timeout={} fetch_all_open_orders={}",
            self.config.host,
            self.config.port,
            self.config.client_id,
            self.config.account_id,
            self.config.request_timeout,
            self.config.connection_timeout,
            self.config.fetch_all_open_orders
        );

        let pacing_account = self.config.account_id.as_ref().map(|_| self.ib_account);
        let handle = get_or_connect_for_account(
            &self.config.host,
            self.config.port,
            self.config.client_id,
            self.config.connection_timeout,
            Duration::from_secs(self.config.request_timeout),
            self.config.max_reconnect_attempts,
            pacing_account,
        )
        .await
        .context("Failed to connect to IB Gateway/TWS")?;
        let client = Arc::clone(handle.as_arc());
        let advertised_accounts = client.handshake_managed_accounts();
        if advertised_accounts.is_empty() {
            log::warn!(
                "IB handshake advertised no accounts; cannot verify configured account `{}`",
                self.ib_account
            );
        } else {
            anyhow::ensure!(
                advertised_accounts
                    .iter()
                    .any(|account| account == self.ib_account.as_str()),
                "IB account `{}` was not advertised by the session ({} account(s) advertised)",
                self.ib_account,
                advertised_accounts.len()
            );
        }

        log::info!(
            "Connected to IB Gateway/TWS at {}:{} (client_id: {})",
            self.config.host,
            self.config.port,
            self.config.client_id
        );

        // Initialize provider and load instruments from cache/config if configured
        log::debug!("Initializing IB execution instrument provider");
        self.instrument_provider.clear_lookups_failed();

        if let Err(e) = self
            .instrument_provider
            .initialize_with_client(client.as_ref())
            .await
        {
            if !self.config.instrument_provider.load_ids.is_empty()
                || !self.config.instrument_provider.load_contracts.is_empty()
            {
                // The engine logs only which client failed, so the cause is logged here
                let e = e.context("Failed to load configured IB instruments on startup");
                log::error!("{e:#}");
                return Err(e);
            }

            log::warn!("Failed to load instruments on startup: {e}");
        }

        self.ib_client = Some(handle);
        {
            let mut state = self.orders.lock()?;
            state.step_unconfirmed(UnconfirmedTrackerEvent::Connected);
            state.step_unconfirmed(UnconfirmedTrackerEvent::Link(UnconfirmedLink::of(
                &client.link_state(),
            )));
        }
        self.orders.unconfirmed_wake.notify_one();

        let session_result = async {

        self.instrument_provider
            .set_reported_instrument_sender(get_data_event_sender());
        self.report_hold
            .start(&self.core, get_data_event_sender());
        log::debug!("Preloading cached instruments for execution client");
        self.preload_cached_instruments(client.as_ref()).await;
        self.validate_cached_occ_listings();

        // Get initial next order ID (uses self.ib_client internally)
        log::debug!("Requesting next valid IB order ID");
        let next_id = self.get_next_order_id().await?;
        log::debug!("Requesting highest open IB order ID");
        let startup_outages = client.restored_outages();
        let highest_open_order_id = self.get_highest_open_order_id(client.as_ref()).await?;
        log::debug!("Requesting highest completed IB order ID");
        let highest_completed_order_id =
            self.get_highest_completed_order_id(client.as_ref()).await?;

        let starting_order_id = Self::initial_order_id(
            next_id,
            self.config.client_id,
            highest_open_order_id.max(highest_completed_order_id),
        );

        if starting_order_id == next_id {
            log::debug!(
                "Initialized next Interactive Brokers order ID to {starting_order_id}"
            );
        } else {
            log::debug!(
                "Adjusted next Interactive Brokers order ID from {next_id} to {starting_order_id} based on client ID/open and completed orders"
            );
        }

        {
            let mut id = self
                .next_order_id
                .lock();
            *id = starting_order_id;
        }

        // Start order update subscription (uses self.ib_client internally)
        log::debug!("Starting IB order update stream");
        self.start_order_updates_since(startup_outages).await?;

        // Subscribe to the account state and keep it open so it follows the broker
        // Wait for the initial account state to load before proceeding
        let account_id = self.core.account_id;
        log::debug!("Subscribing to IB account state for {account_id}");

        let send_account_state = self.account_state_sender();

        stream_account_state(
            &client,
            self.ib_account,
            self.core.base_currency,
            Duration::from_secs(self.config.request_timeout),
            &self.session_tasks,
            send_account_state,
        )
        .await
        .context("Failed to receive the initial IB account state")?;
        self.await_account_registered().await?;

        log::debug!("Requesting IB open position contracts");

        match open_position_contracts(
            &client,
            self.ib_account,
            Duration::from_secs(self.config.request_timeout),
        )
        .await
        {
            Ok(contracts) => {
                self.publish_position_instruments(client.as_ref(), contracts)
                    .await;
            }
            Err(e) => log::warn!("Failed to request IB open positions: {e}"),
        }

        let executions = match self.read_recent_executions().await {
            Ok(executions) => Some(executions),
            Err(e) => {
                log::warn!("Failed to read IB executions: {e:#}");
                None
            }
        };
        self.publish_order_and_fill_instruments(
            client.as_ref(),
            executions.as_deref().unwrap_or_default(),
        )
        .await;

        // Before startup reconciliation and the strategies start, so both see the positions
        if let Some(executions) = executions {
            if let Err(e) = self.publish_missed_currency_fills(&executions).await {
                log::warn!("Failed to publish the IB fills of cached currency pair orders: {e:#}");
            }

            if let Err(e) = self.publish_missed_combo_leg_fills(executions).await {
                log::warn!("Failed to publish the IB leg fills of cached combo orders: {e:#}");
            }
        }

        // Subscribe to PnL updates
        let client_for_pnl = Arc::clone(&client); // Clone Arc

        log::debug!("Subscribing to IB PnL updates");

        if let Err(e) = crate::execution::account::subscribe_pnl(
            &client_for_pnl,
            self.ib_account,
            &self.session_tasks,
        )
        .await
        {
            log::warn!("Failed to subscribe to PnL: {e}");
        }

        Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "IB execution startup teardown failed: {teardown_error}"
                )));
            }

            return Err(e);
        }

        self.session_established.store(true, Ordering::Relaxed);
        self.core.set_session_established();
        setup_guard.disarm();

        log::info!("Connected Interactive Brokers execution client");
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        if !self.session_established.load(Ordering::Relaxed)
            && self.ib_client.is_none()
            && self.session_tasks.is_open()
            && self.session_tasks.is_empty()
            && self.pending_tasks.is_open()
            && self.pending_tasks.is_empty()
        {
            log::debug!("Interactive Brokers execution client already disconnected");
            return Ok(());
        }

        log::info!("Disconnecting Interactive Brokers execution client...");

        self.teardown_partial_connect().await?;

        log::info!("Disconnected Interactive Brokers execution client");
        Ok(())
    }

    fn generate_order_status_report_task(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
        let report_client = self.report_client().ok()?;
        let command = cmd.clone();
        let core = self.core.clone();
        let orders = self.orders.clone();
        let provider = Arc::clone(&self.instrument_provider);
        let client_order_id = cmd.client_order_id;
        let venue_order_id = cmd.venue_order_id;
        Some(ExecutionReportTask::new(
            async move { report_client.generate_order_status_report(&command).await },
            move |report| {
                {
                    let state = orders.lock()?;
                    Self::ensure_order_not_pending(&state, client_order_id, venue_order_id)?;
                }

                if let Some(report) = &report {
                    Self::ensure_standalone_report_ready(&core, &orders, report)?;
                }
                let report =
                    report.filter(|report| Self::should_report_order_status(&core, report));
                let named = report.iter().map(|report| report.instrument_id);
                Self::publish_report_instruments(&core, &provider, named);
                Ok(report)
            },
        ))
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let report = self
            .report_client()?
            .generate_order_status_report(cmd)
            .await?;
        {
            let state = self.orders.lock()?;
            Self::ensure_order_not_pending(&state, cmd.client_order_id, cmd.venue_order_id)?;
        }

        if let Some(report) = &report {
            Self::ensure_standalone_report_ready(&self.core, &self.orders, report)?;
        }
        Ok(report.filter(|report| Self::should_report_order_status(&self.core, report)))
    }

    fn generate_order_status_reports_task(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
        let report_client = self.report_client().ok()?;
        let command = cmd.clone();
        let core = self.core.clone();
        let orders = self.orders.clone();
        let provider = Arc::clone(&self.instrument_provider);
        Some(ExecutionReportTask::new(
            async move { report_client.generate_order_status_reports(&command).await },
            move |mut reports| {
                Self::defer_unready_reports(&core, &orders, &mut reports);
                let named = reports.iter().map(|report| report.instrument_id);
                Self::publish_report_instruments(&core, &provider, named);
                Ok(reports)
            },
        ))
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let mut reports = self
            .report_client()?
            .generate_order_status_reports(cmd)
            .await?;
        Self::defer_unready_reports(&self.core, &self.orders, &mut reports);
        Ok(reports)
    }

    fn generate_fill_reports_task(
        &self,
        cmd: &GenerateFillReports,
    ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
        let report_client = self.report_client().ok()?;
        let command = cmd.clone();
        let core = self.core.clone();
        let provider = Arc::clone(&self.instrument_provider);
        Some(ExecutionReportTask::new(
            async move { report_client.generate_fill_reports(command).await },
            move |reports: Vec<FillReport>| {
                let named = reports.iter().map(|report| report.instrument_id);
                Self::publish_report_instruments(&core, &provider, named);
                Ok(reports)
            },
        ))
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        self.report_client()?.generate_fill_reports(cmd).await
    }

    fn generate_position_status_reports_task(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> Option<ExecutionReportTask<Vec<PositionStatusReport>>> {
        let report_client = self.report_client().ok()?;
        let command = cmd.clone();
        let core = self.core.clone();
        let provider = Arc::clone(&self.instrument_provider);

        Some(ExecutionReportTask::new(
            async move {
                report_client
                    .generate_position_status_reports(&command)
                    .await
            },
            move |reports: Vec<PositionStatusReport>| {
                let named = reports.iter().map(|report| report.instrument_id);
                Self::publish_report_instruments(&core, &provider, named);
                Ok(reports)
            },
        ))
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        self.report_client()?
            .generate_position_status_reports(cmd)
            .await
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;
        ensure_order_listing_link(client)?;

        let ts_now = get_atomic_clock_realtime().get_time_ns();
        let start = lookback_mins
            .map(DurationNanos::try_from_mins)
            .transpose()?
            .map(|lookback| ts_now.saturating_sub(lookback));

        let order_cmd = GenerateOrderStatusReportsBuilder::default()
            .ts_init(ts_now)
            .open_only(false)
            .start(start)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let fill_cmd = GenerateFillReportsBuilder::default()
            .ts_init(ts_now)
            .start(start)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let position_cmd = GeneratePositionStatusReportsBuilder::default()
            .ts_init(ts_now)
            .start(start)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let (mut position_reports, mut order_evidence, mut fill_evidence) = self
            .read_mass_evidence(&order_cmd, &fill_cmd, &position_cmd)
            .await?;
        parse::align_fill_instruments_to_orders(
            &order_evidence.reports,
            &mut fill_evidence.reports,
            &self.instrument_provider,
        );
        self.gate_mass_terminal_reports(client, &mut order_evidence.reports, &mut fill_evidence)
            .await?;
        order_evidence
            .check_startup_commissions(&fill_evidence.missing_commission_orders, |id| {
                self.cached_order_is_terminal(id)
            })?;
        let orders_skipped_in_window = order_evidence.orders_skipped_in_window;
        let mut order_reports = order_evidence.reports;
        {
            let state = self.orders.lock()?;
            order_reports.retain(|report| !Self::is_unconfirmed_cancel_report(&state, report));
        }

        log::info!(
            "generate_mass_status: {} order reports, {} fill reports, {} position reports",
            order_reports.len(),
            fill_evidence.reports.len(),
            position_reports.len()
        );

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            self.core.venue,
            ts_now,
            Some(UUID4::new()),
        );
        // IB `reqExecutions` and completed orders are session-scoped, so without a
        // configured lookback the actual venue bound is unknown and the report set
        // cannot be claimed complete.
        mass_status.set_report_window(
            start,
            start.is_some()
                && !orders_skipped_in_window
                && fill_evidence.missing_commission_orders.is_empty(),
        );

        if start.is_some() {
            self.exclude_streamed_currency_orders(&mut order_reports, &mut fill_evidence.reports)?;
        }
        parse::drop_exercise_order_reports(&mut order_reports, &fill_evidence);
        parse::align_fill_instruments_to_orders(
            &order_reports,
            &mut fill_evidence.reports,
            &self.instrument_provider,
        );
        parse::fill_missing_avg_px(&mut order_reports, &fill_evidence.reports);
        parse::attribute_stock_positions_to_fills(
            &mut position_reports,
            &fill_evidence,
            &self.instrument_provider,
            &self.open_position_instruments(),
        );
        parse::fill_position_avg_px_from_fills(
            &mut position_reports,
            &fill_evidence,
            &self.instrument_provider,
        );
        let queued_leg_fills = self.settle_combo_leg_fills(&fill_evidence)?;
        self.exclude_from_position_reports(&mut position_reports, &queued_leg_fills, ts_now);
        let (leg_order_reports, leg_fill_reports) = Self::spread_leg_reconciliation_reports(
            &fill_evidence,
            |client_order_id| self.core.cache().order(client_order_id).is_some(),
            ts_now,
        );
        order_reports.extend(leg_order_reports);
        let mut fill_reports = fill_evidence.reports;
        fill_reports.extend(leg_fill_reports);
        let named = order_reports
            .iter()
            .map(|report| report.instrument_id)
            .chain(fill_reports.iter().map(|report| report.instrument_id))
            .chain(position_reports.iter().map(|report| report.instrument_id));
        Self::publish_report_instruments(&self.core, &self.instrument_provider, named);
        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        Ok(Some(mass_status))
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;

        let client_clone = client.as_arc().clone();
        let ib_account = self.ib_account;
        let base_currency = self.core.base_currency;
        let request_timeout_secs = self.config.request_timeout;
        let send_account_state = self.account_state_sender();
        let account_query_lock = Arc::clone(&self.account_query_lock);

        let future = async move {
            let _turn = account_query_lock.lock().await;
            let timeout_dur = Duration::from_secs(request_timeout_secs);
            let state =
                subscribe_account_state(&client_clone, ib_account, base_currency, timeout_dur);

            match state.await {
                Ok(snapshot) => send_account_state(snapshot),
                Err(e) => log::error!("Failed to query account state: {e}"),
            }
        };

        self.pending_tasks
            .spawn(future)
            .context("failed to register IB execution command task")?;

        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;
        if ensure_order_listing_link(client).is_err() {
            return Ok(());
        }
        let client_order_id = cmd.client_order_id;
        let instrument_id = cmd.instrument_id;

        let client_id = self.orders.lock()?.client_id;
        let target_order = if let Some(venue_order_id) = &cmd.venue_order_id {
            IbOrderSelector::from_venue_order_id(venue_order_id)?
        } else {
            let state = self.orders.lock()?;
            IbOrderSelector::OrderId(
                *state
                    .order_id_map
                    .get(&cmd.client_order_id)
                    .context("No venue order id for client_order_id")?,
            )
        };
        let target_order = self.orders.lock()?.lookup_selector(target_order);

        // Executions are matched to the order, so the window opens at the start of the order's
        // UTC day: a local clock ahead of TWS's would drop a fill stamped before the order's
        // creation time
        let instrument_cached = self.core.cache().instrument(&instrument_id).is_some();
        let (order_quantity, executions_since) = self
            .core
            .cache()
            .order(&cmd.client_order_id)
            .map(|order| {
                let day = order.ts_init().as_u64() / NANOSECONDS_IN_DAY;
                (
                    order.quantity().as_decimal(),
                    UnixNanos::from(day * NANOSECONDS_IN_DAY),
                )
            })
            .unzip();

        let client_clone = client.as_arc().clone();
        let session = self.session(None);
        let ts_init = get_atomic_clock_realtime().get_time_ns();
        let request_timeout_secs = self.config.request_timeout;
        let fetch_all_open_orders = self.config.fetch_all_open_orders;
        // Venue access only for the query's terminal recovery, which retries a failed
        // executions read on a session task
        let recovery_session = self.recovery_session(&client_clone);

        let future = async move {
            let timeout_dur = Duration::from_secs(request_timeout_secs);
            // A read while TWS's link to IB is lost can omit executions, so one that overlaps a
            // loss or a new socket concludes nothing
            let started = client_clone.restored_outages();

            let details = tokio::time::timeout(
                timeout_dur,
                session.order_details_with_fills(
                    &client_clone,
                    target_order,
                    Some(instrument_id),
                    ts_init,
                    fetch_all_open_orders,
                    timeout_dur,
                    executions_since,
                ),
            )
            .await;

            match details {
                Ok(Ok(Some(_))) if !updates::link_held_since(&client_clone, started) => {
                    log::warn!(
                        "query_order: TWS's link to IB was lost while reading order {}, so nothing is reported",
                        target_order.label()
                    );
                    return;
                }
                Ok(Ok(Some((report, fills)))) => {
                    let report = report.named(client_order_id);

                    if session
                        .orders
                        .lock()
                        .is_ok_and(|state| Self::is_unconfirmed_cancel_report(&state, &report))
                    {
                        log::debug!(
                            "query_order: TWS has not confirmed the cancel of {client_order_id}, so its cancelled row is left out"
                        );
                        return;
                    }

                    let fills: Vec<_> = fills
                        .into_iter()
                        .map(|fill| fill.named(client_order_id))
                        .collect();
                    let filled_qty = report.filled_qty.as_decimal();
                    let trade_ids: Vec<TradeId> = fills.iter().map(|fill| fill.trade_id).collect();
                    let terminal = matches!(
                        report.order_status,
                        OrderStatus::Filled
                            | OrderStatus::Canceled
                            | OrderStatus::Rejected
                            | OrderStatus::Expired
                    );

                    let acknowledged = instrument_cached
                        && report.instrument_id == instrument_id
                        && matches!(
                            report.order_status,
                            OrderStatus::Accepted
                                | OrderStatus::PartiallyFilled
                                | OrderStatus::Filled
                        );
                    let venue_order_id = report.venue_order_id;
                    let retry = (|| -> anyhow::Result<Option<i32>> {
                        let mut state = session.orders.lock()?;
                        let order_id = state.order_id_map.get(&client_order_id).copied();

                        // Keep the acknowledgement and report in order on the execution channel.
                        if acknowledged
                            && let Some(order) =
                                order_id.and_then(|id| state.active_orders.get_mut(&id))
                            && order.terminal_pending.is_none()
                        {
                            session.emit_order_accepted(order, venue_order_id, ts_init)?;
                        }

                        match session.merge_terminal_report(&mut state, &report, &fills) {
                            Ok(Some((id, schedule))) => return Ok(schedule.then_some(id)),
                            Ok(None) => {}
                            Err(e) => log::warn!(
                                "query_order: cannot merge order {venue_order_id} into its terminal recovery, sending it with its fills: {e:#}"
                            ),
                        }

                        if !Self::is_unacknowledged_order_report(&report) || !fills.is_empty() {
                            session.send_report(ExecutionReport::OrderWithFills(
                                Box::new(report),
                                fills,
                            ))?;
                        }

                        if let Some(order_id) = order_id {
                            state.record_filled(order_id, filled_qty, trade_ids);

                            if acknowledged
                                && let Some(order) = state.active_orders.get_mut(&order_id)
                            {
                                session.emit_order_accepted_and_replay(
                                    order,
                                    venue_order_id,
                                    ts_init,
                                    ts_init,
                                )?;
                            }

                            if terminal {
                                state.evict_terminal(client_order_id, order_id);
                            }
                        }
                        Ok(None)
                    })();

                    match retry {
                        Ok(Some(id)) => {
                            let _recovery = session.orders.recovery_lock.lock().await;
                            let read_seq = session.orders.state.lock().next_terminal_evidence_seq();
                            recovery_session
                                .retry_terminal_recovery(
                                    &client_clone,
                                    client_clone.restored_outages().socket,
                                    timeout_dur,
                                    &[id],
                                    read_seq,
                                )
                                .await;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::error!(
                                "query_order: failed to publish order status report: {e:#}"
                            );
                        }
                    }

                    return;
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) if e.is::<OrderListingLinkLost>() => return,
                Ok(Err(e)) => {
                    log::warn!(
                        "query_order: failed to query order {}: {e:#}",
                        target_order.label()
                    );
                    return;
                }
                Err(_) => {
                    log::warn!(
                        "query_order: timeout querying order {}",
                        target_order.label()
                    );
                    return;
                }
            }

            let is_pending_cancel = session.orders.lock().is_ok_and(|state| {
                state
                    .order_by_client(client_order_id)
                    .is_some_and(|order| order.pending_cancel)
            });

            if is_pending_cancel {
                let filter = Self::execution_filter(
                    session.ib_account,
                    executions_since,
                    get_atomic_clock_realtime().get_time_ns(),
                );

                let mut executions = match tokio::time::timeout(
                    timeout_dur,
                    client_clone.executions(filter),
                )
                .await
                {
                    Ok(Ok(subscription)) => subscription,
                    Ok(Err(e)) => {
                        log::error!(
                            "query_order: failed to request executions before inferring cancel: {e}"
                        );
                        return;
                    }
                    Err(_) => {
                        log::error!(
                            "query_order: timeout requesting executions before inferring cancel"
                        );
                        return;
                    }
                };

                let executions = match executions.collect_to_end_within(timeout_dur).await {
                    Ok(executions) => executions,
                    Err(e) => {
                        log::error!(
                            "query_order: execution query failed before cancel resolution: {e}"
                        );
                        return;
                    }
                };
                let rows = executions
                    .into_iter()
                    .filter(|item| match item {
                        Executions::ExecutionData(data) => {
                            target_order.matches_execution(&data.execution, client_id)
                        }
                        Executions::CommissionAndFeesReport(_) => true,
                    })
                    .collect::<Vec<_>>();

                if let Ok(mut state) = session.orders.lock() {
                    state.record_executions_seen(&rows);
                }

                if !updates::link_held_since(&client_clone, started) {
                    log::warn!(
                        "query_order: TWS's link to IB was lost while reading executions, so the cancel of {client_order_id} remains unresolved"
                    );
                    return;
                }
                let fills = match session.order_fills(rows, instrument_id, false, ts_init) {
                    Ok(fills) => fills
                        .into_iter()
                        .map(|fill| fill.named(client_order_id))
                        .collect::<Vec<_>>(),
                    Err(e) => {
                        log::error!("query_order: {e:#}; cancel remains unresolved");
                        return;
                    }
                };

                let Ok(mut state) = session.orders.lock() else {
                    return;
                };
                let order_id = state.order_id_map.get(&client_order_id).copied();
                if let Some(id) = order_id
                    && let Some(pending) = state.pending_terminal_mut(id)
                {
                    pending.merge_fills(fills);

                    if let Err(e) = session.publish_terminal_locked(&mut state, id, false) {
                        log::error!("query_order: cannot publish terminal recovery: {e:#}");
                    }
                    return;
                }

                let Some(context) = state
                    .order_by_client(client_order_id)
                    .filter(|order| order.pending_cancel)
                    .cloned()
                else {
                    return;
                };

                if !fills.is_empty() {
                    let filled = fills
                        .iter()
                        .map(|fill| fill.last_qty.as_decimal())
                        .sum::<Decimal>();

                    for report in fills {
                        let trade_id = report.trade_id;
                        let qty = report.last_qty.as_decimal();

                        if order_id
                            .and_then(|id| state.order(id))
                            .is_some_and(|order| order.filled_trade_ids.contains(&trade_id))
                        {
                            continue;
                        }
                        let quote_currency = session
                            .instrument_provider
                            .find(&context.instrument_id)
                            .map_or(report.commission.currency, |instrument| {
                                instrument.quote_currency()
                            });
                        let event = ExecutionEvent::Order(OrderEventAny::Filled(
                            context.filled(&report, quote_currency),
                        ));

                        if session.exec_sender.send(event).is_err() {
                            log::error!(
                                "query_order: failed to send fill resolved from execution history"
                            );
                            return;
                        }

                        if let Some(order) = order_id.and_then(|id| state.order_mut(id)) {
                            order.filled += qty;
                            order.filled_trade_ids.insert(trade_id);
                        }
                    }

                    if let Some(order) = state.order_by_client_mut(client_order_id) {
                        if order.keeps_unconfirmed_cancel() {
                            return;
                        }
                        order.pending_cancel = false;
                        order.pending_cancel_command_id = None;
                        order.pending_cancel_ambiguous = false;
                    }
                    let size_precision = session
                        .instrument_provider
                        .find(&instrument_id)
                        .map(|instrument| u32::from(instrument.size_precision()));
                    let accounted = order_id
                        .and_then(|id| state.order(id))
                        .map_or(filled, |order| order.filled);
                    let remainder = order_quantity.map(|total| {
                        let remainder = total - accounted;
                        size_precision.map_or(remainder, |dp| remainder.round_dp(dp))
                    });

                    match remainder {
                        Some(remainder) if remainder > Decimal::ZERO => {
                            if let Some(order) = state.order_by_client(client_order_id) {
                                log::debug!(
                                    "query_order: inferred cancel for {client_order_id} (cancelled remainder after partial-fill recovery)"
                                );

                                if let Err(e) = session.emit_order_canceled(
                                    order,
                                    target_order.venue_order_id(),
                                    ts_init,
                                ) {
                                    log::error!("query_order: {e:#}");
                                }
                            }

                            if let Some(id) = order_id {
                                state.evict_terminal(client_order_id, id);
                            }
                        }
                        Some(_) => {}
                        None => log::debug!(
                            "query_order: cannot determine cancelled remainder for {client_order_id} (order not in cache)"
                        ),
                    }
                    return;
                }
            }

            let Ok(mut state) = session.orders.lock() else {
                return;
            };
            let was_pending_cancel =
                state
                    .order_by_client_mut(client_order_id)
                    .is_some_and(|order| {
                        if order.terminal_pending.is_some() || order.keeps_unconfirmed_cancel() {
                            return false;
                        }
                        order.pending_cancel_command_id = None;
                        order.pending_cancel_ambiguous = false;
                        std::mem::replace(&mut order.pending_cancel, false)
                    });

            if was_pending_cancel && let Some(order) = state.order_by_client(client_order_id) {
                log::debug!(
                    "query_order: inferred cancel for {client_order_id} (missing open order)"
                );

                if let Err(e) =
                    session.emit_order_canceled(order, target_order.venue_order_id(), ts_init)
                {
                    log::error!("query_order: {e:#}");
                }

                if let Some(id) = state.order_id_map.get(&client_order_id).copied() {
                    state.evict_terminal(client_order_id, id);
                }
                return;
            }

            log::debug!(
                "query_order: order {} not found in open or completed orders",
                target_order.label()
            );
        };

        self.pending_tasks
            .spawn(future)
            .context("failed to register IB execution command task")?;

        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        let orders = self.core.get_orders_for_list(&cmd.order_list)?;
        if let Some(reason) = orders.iter().find_map(|order| validate_order(order).err()) {
            self.deny_submit_order_list(&cmd, &reason.to_string())?;
            return Ok(());
        }

        if ouo_quantities_differ(&orders) {
            let reason = coded_denial_reason(
                DENIAL_ORDER_LIST_INVALID,
                "IB reduces one-updates-other orders without a parent in proportion to a fill, so their quantities must be equal",
            );
            self.deny_submit_order_list(&cmd, &reason)?;
            return Ok(());
        }

        if let Err(reason) = self.ensure_client_ready_for_order_request("submit order list") {
            let reason = coded_denial_reason(DENIAL_CLIENT_NOT_READY, &reason);
            self.deny_submit_order_list(&cmd, &reason)?;
            return Ok(());
        }

        self.submit_order_list_with_orders(cmd, orders)
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        if self
            .orders
            .lock()?
            .group_for_client(cmd.client_order_id)
            .is_some()
        {
            Self::send_order_modify_denied(
                &cmd,
                "Cannot modify an order with unresolved duplicate broker identities; cancel and reconcile it first",
                &get_exec_event_sender(),
                get_atomic_clock_realtime().get_time_ns(),
                self.core.account_id,
            )?;
            return Ok(());
        }

        if let Err(reason) = self.ensure_client_ready_for_order_request("modify order") {
            Self::send_order_modify_denied(
                &cmd,
                &reason,
                &get_exec_event_sender(),
                get_atomic_clock_realtime().get_time_ns(),
                self.core.account_id,
            )?;
            return Ok(());
        }

        self.seed_instruments_from_cache([cmd.instrument_id]);
        self.seed_price_magnifiers_from_cache([cmd.instrument_id]);

        let client = self.ib_client.as_ref().context("IB client not connected")?;

        let session = self.session(None);
        let client_clone = client.as_arc().clone();
        let request_timeout_secs = self.config.request_timeout;
        let display_size = match self.modify_display_size(&cmd) {
            Ok(display_size) => display_size,
            Err(e) => {
                Self::send_order_modify_denied(
                    &cmd,
                    &format!("{e:#}"),
                    &get_exec_event_sender(),
                    get_atomic_clock_realtime().get_time_ns(),
                    self.core.account_id,
                )?;
                return Ok(());
            }
        };
        let fetch_all_open_orders = self.config.fetch_all_open_orders;

        let future = async move {
            if let Err(e) = session
                .handle_modify_order_async(
                    &cmd,
                    display_size,
                    &client_clone,
                    request_timeout_secs,
                    fetch_all_open_orders,
                )
                .await
            {
                if e.is::<OrderListingLinkLost>() {
                    if let Err(send_error) = session.reject_modify_without_listing(&cmd, &e) {
                        log::error!("Failed to emit OrderModifyRejected: {send_error}");
                    }
                    return;
                }
                let reason = format!("Failed to route modify order to IB: {e:#}");

                if let Err(send_error) = Self::send_order_modify_denied(
                    &cmd,
                    &reason,
                    &session.exec_sender,
                    session.clock.get_time_ns(),
                    session.account_id,
                ) {
                    log::error!("{reason}; failed to emit OrderModifyDenied: {send_error}");
                }
            }
        };

        self.pending_tasks
            .spawn(future)
            .context("failed to register IB execution command task")?;

        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        let target_order = self.core.get_order(&cmd.client_order_id);
        let exec_sender = get_exec_event_sender();
        let clock = get_atomic_clock_realtime();
        let account_id = self.core.account_id;

        let target_order = match target_order {
            Ok(order) => Arc::new(order),
            Err(e) => {
                return Self::send_order_cancel_denied(
                    None,
                    &cmd,
                    &e.to_string(),
                    &exec_sender,
                    clock.get_time_ns(),
                    account_id,
                );
            }
        };

        if let Err(e) = Self::validate_cancel_order_target(&cmd, &target_order) {
            let reason = format!("Failed to resolve cancel order target: {e:#}");
            Self::send_order_cancel_denied(
                Some(&target_order),
                &cmd,
                &reason,
                &exec_sender,
                clock.get_time_ns(),
                account_id,
            )?;
            return Ok(());
        }

        // An order still awaiting submission (its price magnifier loading, say) has not reached
        // IB, so the cancel completes here and its submission stops before IB
        let awaiting = self
            .orders
            .lock()?
            .take_awaiting_submission(cmd.client_order_id);

        if let Some(submission) = awaiting {
            return Self::send_awaiting_order_canceled(
                cmd.client_order_id,
                submission,
                account_id,
                &exec_sender,
                clock.get_time_ns(),
                Some(cmd.command_id),
            );
        }

        if let Err(reason) = self.ensure_client_ready_for_order_request("cancel order") {
            Self::send_order_cancel_denied(
                Some(&target_order),
                &cmd,
                &reason,
                &exec_sender,
                clock.get_time_ns(),
                account_id,
            )?;
            return Ok(());
        }

        let client = self.ib_client.as_ref().context("IB client not connected")?;

        let client_clone = client.as_arc().clone();
        // A cancel with an unknown outcome can recover the fills of the order IB lists finished
        let session = self.recovery_session(&client_clone);
        let request_timeout_secs = self.config.request_timeout;
        let fetch_all_open_orders = self.config.fetch_all_open_orders;

        let future = async move {
            if let Err(e) = session
                .handle_cancel_order_async(
                    &cmd,
                    &target_order,
                    &client_clone,
                    session.clock.get_time_ns(),
                    request_timeout_secs,
                    fetch_all_open_orders,
                )
                .await
            {
                let reason = format!("Failed to route cancel order to IB: {e:#}");

                log::warn!("{reason}; cancellation remains unresolved");
            }
        };

        self.pending_tasks
            .spawn(future)
            .context("failed to register IB execution command task")?;

        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        let cancel_all_command_id = cmd.causation_id.unwrap_or(cmd.command_id);

        // Orders still awaiting submission have not reached IB, so they are canceled here and
        // their submissions stop before IB
        let awaiting = self
            .orders
            .lock()?
            .take_awaiting_submissions(cmd.instrument_id, cmd.order_side);

        if !awaiting.is_empty() {
            let exec_sender = get_exec_event_sender();
            let ts_event = get_atomic_clock_realtime().get_time_ns();

            for (client_order_id, submission) in awaiting {
                Self::send_awaiting_order_canceled(
                    client_order_id,
                    submission,
                    self.core.account_id,
                    &exec_sender,
                    ts_event,
                    Some(cancel_all_command_id),
                )?;
            }
        }

        if self
            .ensure_client_ready_for_order_request("cancel orders")
            .is_err()
        {
            return Ok(());
        }

        let client = self.ib_client.as_ref().context("IB client not connected")?;
        let orders_to_cancel = self.cancel_all_targets(&cmd)?;

        if orders_to_cancel.is_empty() {
            log::debug!("No open orders to cancel");
            return Ok(());
        }

        log::debug!(
            "Canceling {} open order(s) for instrument {}",
            orders_to_cancel.len(),
            cmd.instrument_id
        );

        let client_clone = client.as_arc().clone();
        let session = self.session(None);
        let request_timeout_secs = self.config.request_timeout;
        let fetch_all_open_orders = self.config.fetch_all_open_orders;

        let future = async move {
            if let Err(e) = session
                .handle_cancel_all_orders_async(
                    &client_clone,
                    session.clock.get_time_ns(),
                    request_timeout_secs,
                    fetch_all_open_orders,
                    orders_to_cancel,
                    cmd.order_side,
                    cancel_all_command_id,
                )
                .await
            {
                log::error!("Error canceling all orders: {e}");
            }
        };

        self.pending_tasks
            .spawn(future)
            .context("failed to register IB execution command task")?;

        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        // Cancel each order in the batch
        for cancel_cmd in cmd.cancels {
            self.cancel_order(cancel_cmd)?;
        }

        Ok(())
    }

    // Reconciliation creates orders a previous session left working at IB; without tracking,
    // their IB status updates are dropped as untracked.
    fn register_external_order(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        _instrument_id: InstrumentId,
        _strategy_id: StrategyId,
        _ts_init: UnixNanos,
    ) {
        let order = match self.core.get_order(&client_order_id) {
            Ok(order) if order.is_open() => order,
            Ok(_) => return,
            Err(e) => {
                log::warn!("Cannot track external IB order {client_order_id}: {e}");
                return;
            }
        };

        let order_selector = match IbOrderSelector::from_venue_order_id(&venue_order_id) {
            Ok(order_selector) => order_selector,
            Err(e) => {
                log::warn!("Cannot track external IB order {client_order_id}: {e}");
                return;
            }
        };

        let Some(client) = self.ib_client.as_ref() else {
            log::warn!("Cannot track external IB order {client_order_id}: IB client not connected");
            return;
        };

        let client = client.as_arc().clone();
        let orders = self.orders.clone();
        let ib_account = self.ib_account;
        let request_timeout_secs = self.config.request_timeout;
        let fetch_all_open_orders = self.config.fetch_all_open_orders;

        let future = async move {
            let result = Self::resolve_ib_order_id(
                &client,
                order_selector,
                ib_account,
                request_timeout_secs,
                fetch_all_open_orders,
            )
            .await
            .and_then(|ib_order_id| {
                Self::cache_recovered_order_tracking(ib_order_id, &order, &orders)
            });

            // A filled order awaiting its deferred fills is still open in the cache but no
            // longer listed by IB; cancels resolve `PERM-` IDs on demand either way
            if let Err(e) = result {
                log::debug!("Cannot track external IB order {client_order_id}: {e:#}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            log::warn!("Cannot track external IB order {client_order_id}: {e}");
        }
    }
}

/// Logs what the unconfirmed orders ask to log, for whoever stepped them; a pair of state and
/// event their specification does not cover is logged at warn with [`SPEC_GAP_LOG_PREFIX`].
pub(super) fn log_unconfirmed(log: UnconfirmedLog) {
    match log {
        UnconfirmedLog::Info(text) => log::info!("{text}"),
        UnconfirmedLog::Warn(text) => log::warn!("{text}"),
        UnconfirmedLog::Error(text) => log::error!("{text}"),
        UnconfirmedLog::SpecGap { state, event } => {
            log::warn!("{SPEC_GAP_LOG_PREFIX}: {state}; event {event}");
        }
    }
}

// The ID of an execution without the field that numbers its corrections
fn execution_stem(trade_id: &TradeId) -> &str {
    let id = trade_id.as_str();
    id.rsplit_once('.').map_or(id, |(stem, _)| stem)
}

// The quantity of `fill`, negative for a sell
fn signed_fill_qty(fill: &FillReport) -> Decimal {
    if fill.order_side == OrderSide::Buy {
        fill.last_qty.as_decimal()
    } else {
        -fill.last_qty.as_decimal()
    }
}

// TWS holds every order of a linked submit but the last, and the last releases only its parent
// and siblings, so only a parent followed by its children can go out linked
pub(super) fn is_linked_order_list(orders: &[OrderAny]) -> bool {
    let Some((parent, children)) = orders.split_first() else {
        return false;
    };

    parent.parent_order_id().is_none()
        && children
            .iter()
            .all(|child| child.parent_order_id() == Some(parent.client_order_id()))
}

// IB reduces the other orders of an OCA group in proportion to a fill, which matches
// one-updates-other only when the orders have equal quantities
fn ouo_quantities_differ(orders: &[OrderAny]) -> bool {
    let mut quantities = orders
        .iter()
        .filter(|order| {
            order.contingency_type() == Some(ContingencyType::Ouo)
                && order.parent_order_id().is_none()
        })
        .map(OrderAny::quantity);

    quantities
        .next()
        .is_some_and(|first| quantities.any(|quantity| quantity != first))
}

fn validate_order(order: &impl Order) -> Result<(), OrderDeniedReason> {
    if order.is_reduce_only() {
        return Err(OrderDeniedReason::UnsupportedReduceOnly);
    }

    Ok(())
}

impl InteractiveBrokersExecutionClient {
    // The node reconciles returned reports before it takes queued data events, so this sends the
    // instruments they name to the data engine at once, on the node thread
    fn publish_report_instruments(
        core: &ExecutionClientCore,
        provider: &InteractiveBrokersInstrumentProvider,
        instrument_ids: impl IntoIterator<Item = InstrumentId>,
    ) {
        for instrument_id in instrument_ids {
            if core.cache().instrument(&instrument_id).is_some() {
                continue;
            }

            if let Some(instrument) = provider.find(&instrument_id) {
                msgbus::send_data(
                    MessagingSwitchboard::data_engine_process_data(),
                    instrument.into(),
                );
            }
        }
    }

    // Captures the thread-local exec event sender here so tokio worker threads, which have no
    // sender or message bus of their own, can still deliver account states.
    fn account_state_sender(&self) -> impl Fn(AccountSnapshot) + Send + 'static {
        let factory = OrderEventFactory::new(
            self.core.trader_id,
            self.core.account_id,
            self.core.account_type,
            self.core.base_currency,
        );
        let base_currency = self.core.base_currency;
        let mismatch_logged = AtomicBool::new(false);
        let exec_sender = get_exec_event_sender();
        let clock = get_atomic_clock_realtime();
        move |(balances, margins, info)| {
            // IB reports the summary tags in the account's base currency, so a balance in
            // another currency means the configured base currency is not the account's
            if let Some(base_currency) = base_currency
                && let Some(balance) = balances.iter().find(|b| b.currency != base_currency)
                && !mismatch_logged.swap(true, Ordering::Relaxed)
            {
                log::error!(
                    "IB account summary reports a balance in {}, but the configured \
                     `base_currency` is {base_currency}",
                    balance.currency,
                );
            }

            let ts_now = clock.get_time_ns();
            let state =
                factory.generate_account_state(balances, margins, true, ts_now, ts_now, info);

            if let Err(e) = exec_sender.send(ExecutionEvent::Account(state)) {
                log::warn!("Failed to send account state: {e}");
            }
        }
    }

    // Returns an error while disconnected, so the report hooks fall back to the inline path
    // that reports the same error.
    fn report_client(&self) -> anyhow::Result<IbReportClient> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;

        Ok(IbReportClient::new(
            client.as_arc().clone(),
            self.report_context(),
            self.ib_account,
            Duration::from_secs(self.config.request_timeout),
            self.config.fetch_all_open_orders,
        ))
    }

    fn ensure_order_not_pending(
        state: &OrderTrackerState,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> anyhow::Result<()> {
        let target = venue_order_id
            .as_ref()
            .and_then(|id| IbOrderSelector::from_venue_order_id(id).ok());
        let (order_id, perm_id) = target.map_or((None, 0), IbOrderSelector::identities);
        anyhow::ensure!(
            state
                .pending_terminal_sharing(order_id, client_order_id, perm_id)
                .is_none(),
            "IB order has pending terminal recovery"
        );
        Ok(())
    }

    // Leaves out of a bulk listing the orders a terminal recovery still holds, or whose published
    // fills have yet to reach the cache, so one such order does not fail the whole listing. The
    // engine's next check reads them again.
    fn defer_unready_reports(
        core: &ExecutionClientCore,
        orders: &OrderTracker,
        reports: &mut Vec<OrderStatusReport>,
    ) {
        reports.retain(|report| {
            let ready = Self::ensure_standalone_report_ready(core, orders, report);
            if let Err(e) = &ready {
                log::debug!(
                    "Deferring IB order status report for {}: {e:#}",
                    report.venue_order_id
                );
            }
            ready.is_ok()
        });
    }

    fn ensure_standalone_report_ready(
        core: &ExecutionClientCore,
        orders: &OrderTracker,
        report: &OrderStatusReport,
    ) -> anyhow::Result<()> {
        let mut state = orders.lock()?;
        state.record_report_fill_seen(report)?;
        Self::ensure_order_not_pending(
            &state,
            report.client_order_id,
            Some(report.venue_order_id),
        )?;
        anyhow::ensure!(
            !Self::is_unconfirmed_cancel_report(&state, report),
            "TWS has not confirmed the cancel of this IB order"
        );
        let Ok(IbOrderSelector::PermId(perm_id)) =
            IbOrderSelector::from_venue_order_id(&report.venue_order_id)
        else {
            return Ok(());
        };
        let Some(resolved) = state.terminal_recovery_resolved.get(&perm_id) else {
            return Ok(());
        };

        if resolved.exhausted && report.filled_qty.as_decimal() <= resolved.reported_filled {
            return Ok(());
        }
        // A bare status report cannot carry the fills that the recovery gate has published.
        // Wait for the execution channel to deliver them before returning another status.
        let cache = core.cache();
        let filled = report
            .client_order_id
            .as_ref()
            .or_else(|| cache.client_order_id(&report.venue_order_id))
            .and_then(|id| cache.order(id))
            .map_or(Quantity::zero(report.filled_qty.precision), |order| {
                order.filled_qty()
            });
        anyhow::ensure!(
            filled >= report.filled_qty,
            "IB terminal recovery fills have not reached the execution cache"
        );
        Ok(())
    }

    // A cancelled row of an order TWS holds with its cancel unconfirmed shows no end of it
    fn is_unconfirmed_cancel_report(state: &OrderTrackerState, report: &OrderStatusReport) -> bool {
        report.order_status == OrderStatus::Canceled
            && report
                .client_order_id
                .and_then(|id| state.order_id_map.get(&id))
                .and_then(|order_id| state.active_orders.get(order_id))
                .is_some_and(TrackedOrder::keeps_unconfirmed_cancel)
    }

    // Bulk reconciliation still uses held rows as presence evidence
    fn should_report_order_status(core: &ExecutionClientCore, report: &OrderStatusReport) -> bool {
        if !Self::is_unacknowledged_order_report(report) {
            return true;
        }

        let cache = core.cache();
        report
            .client_order_id
            .as_ref()
            .or_else(|| cache.client_order_id(&report.venue_order_id))
            .and_then(|id| cache.order(id))
            .is_none_or(|order| match order.status() {
                OrderStatus::Submitted => false,
                OrderStatus::PendingCancel | OrderStatus::PendingUpdate => {
                    report.order_status != OrderStatus::Submitted
                }
                _ => true,
            })
    }

    fn is_unacknowledged_order_report(report: &OrderStatusReport) -> bool {
        matches!(
            report.order_status,
            OrderStatus::Submitted | OrderStatus::PendingCancel
        ) && report.filled_qty.is_zero()
    }

    // Each cached order keeps its client order ID as its order reference
    fn bind_cached_order_references(&self) {
        for order in self.core.cache().orders_refs(None, None, None, None, None) {
            self.order_references.bind_cached(&order);
        }
    }

    // Collection runs off the live cache, so it gets the instrument of each cached order and
    // open position
    pub(super) fn report_context(&self) -> IbReportContext {
        let cache = self.core.cache();
        let orders = cache.orders_refs(None, None, None, None, None);
        let order_instruments = orders
            .iter()
            .map(|order| (order.client_order_id().into(), order.instrument_id()))
            .collect();

        self.bind_cached_order_references();

        let combo_orders = orders
            .iter()
            .filter(|order| {
                order.account_id() == Some(self.core.account_id)
                    && is_spread_instrument_id(&order.instrument_id())
            })
            .filter_map(|order| {
                let venue_order_id = order.venue_order_id()?;
                let IbOrderSelector::PermId(perm_id) =
                    IbOrderSelector::from_venue_order_id(&venue_order_id).ok()?
                else {
                    return None;
                };

                if perm_id <= 0 {
                    return None;
                }
                Some((
                    (self.ib_account, perm_id),
                    (order.client_order_id(), order.instrument_id()),
                ))
            })
            .collect();

        IbReportContext::new(
            Arc::clone(&self.instrument_provider),
            self.core.account_id,
            order_instruments,
            self.open_position_instruments(),
        )
        .with_combo_orders(combo_orders)
        .with_order_references(self.order_references.clone())
        .with_order_tracker(self.orders.clone())
    }

    fn cached_order_is_terminal(&self, venue_order_id: &VenueOrderId) -> bool {
        if !matches!(
            IbOrderSelector::from_venue_order_id(venue_order_id),
            Ok(IbOrderSelector::PermId(id)) if id > 0
        ) {
            return false;
        }

        let cache = self.core.cache();
        cache
            .client_order_id(venue_order_id)
            .and_then(|id| cache.order_ref(id))
            .is_some_and(|order| {
                order.account_id() == Some(self.core.account_id)
                    && order.venue_order_id() == Some(*venue_order_id)
                    && order.is_closed()
            })
    }

    fn open_position_instruments(&self) -> AHashSet<InstrumentId> {
        self.core
            .cache()
            .positions_open(None, None, None, Some(&self.core.account_id), None)
            .iter()
            .map(|position| position.instrument_id)
            .collect()
    }

    /// Returns the filter for the executions of `ib_account` since `start`, or of the current
    /// UTC day when `start` is `None`.
    ///
    /// The `time` filter alone returns only the current UTC day's executions, so `last_n_days`
    /// reaches back to the day of `start`. IB returns no executions at all above 7 days, so the
    /// window is capped there, and a `start` before the window sends no `time`: it would filter
    /// nothing, and IB refuses an early one such as the Unix epoch (error 10314).
    pub(super) fn execution_filter(
        ib_account: Ustr,
        start: Option<UnixNanos>,
        now: UnixNanos,
    ) -> ExecutionFilter {
        // TWS lists the current day for 0 days back, and leaves a request for 1 day without an end
        let days_back = start.map(|start| {
            let days = (now.as_u64() / NANOSECONDS_IN_DAY)
                .saturating_sub(start.as_u64() / NANOSECONDS_IN_DAY);

            if days == 0 {
                0
            } else {
                i32::try_from(days).map_or(i32::MAX, |days| days.saturating_add(1))
            }
        });

        ExecutionFilter {
            account: ib_account.to_string(),
            time: start
                .filter(|_| days_back.is_some_and(|days| days <= MAX_EXECUTION_DAYS))
                .map(|start| jiff_to_ib_datetime(&start.to_datetime_utc())),
            last_n_days: days_back.map_or(0, |days| days.min(MAX_EXECUTION_DAYS)),
            ..Default::default()
        }
    }

    fn is_ready_for_order_request(&self) -> bool {
        if !self.session_established.load(Ordering::Relaxed) {
            return false;
        }

        if !self
            .ib_client
            .as_ref()
            .is_some_and(|client| client.is_connected())
        {
            return false;
        }

        *self.next_order_id.lock() > 0
    }

    // Selects open orders for the instrument and account from the cache, the tracker, and
    // incarnation groups, keeping only the requested side when one is set
    fn cancel_all_targets(
        &self,
        cmd: &CancelAllOrders,
    ) -> anyhow::Result<Vec<(ClientOrderId, Option<VenueOrderId>)>> {
        let cache = self.core.cache();
        let mut selected: Vec<_> = cache
            .orders_open(
                None,
                Some(&cmd.instrument_id),
                None,
                Some(&self.core.account_id),
                cmd.order_side,
            )
            .iter()
            .map(|order| (order.client_order_id(), order.venue_order_id()))
            .collect();
        let state = self.orders.lock()?;
        selected.extend(state.active_orders.iter().filter_map(|(order_id, order)| {
            (order.terminal_pending.is_none()
                && order.instrument_id == cmd.instrument_id
                && cmd.order_side.is_none_or(|side| side == order.order_side))
            .then_some((
                order.client_order_id,
                Some(parse::ib_venue_order_id(*order_id, order.perm_id)),
            ))
        }));

        selected.extend(
            state
                .group_cancel_candidates(cmd.instrument_id, self.core.account_id, cmd.order_side)
                .map(|parent| (parent, None)),
        );
        selected.sort_by_key(|(id, _)| id.to_string());
        selected.dedup_by_key(|(id, _)| *id);
        Ok(selected)
    }

    fn ensure_client_ready_for_order_request(&self, request: &str) -> Result<(), String> {
        if self.is_ready_for_order_request() {
            return Ok(());
        }

        let reason = format!("Interactive Brokers client is not ready; refusing to {request}");
        log::warn!("{reason}");
        Err(reason)
    }

    fn deny_submit_order_not_ready(&self, cmd: &SubmitOrder, reason: &str) -> anyhow::Result<()> {
        let reason = coded_denial_reason(DENIAL_CLIENT_NOT_READY, reason);
        Self::send_order_denied(
            cmd.order_init.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.order_init.client_order_id,
            &reason,
            Some(cmd.command_id),
        )
    }

    fn deny_submit_order_list(&self, cmd: &SubmitOrderList, reason: &str) -> anyhow::Result<()> {
        for order_init in &cmd.order_inits {
            Self::send_order_denied(
                order_init.trader_id,
                cmd.strategy_id,
                cmd.instrument_id,
                order_init.client_order_id,
                reason,
                Some(cmd.command_id),
            )?;
        }

        Ok(())
    }

    fn send_order_denied(
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        reason: &str,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let ts_event = get_atomic_clock_realtime().get_time_ns();
        let exec_sender = get_exec_event_sender();
        Self::send_order_denied_to(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            reason,
            &exec_sender,
            ts_event,
            causation_id,
        )
    }

    #[allow(clippy::too_many_arguments)] // Event construction preserves the submit context.
    pub(super) fn send_order_denied_to(
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        reason: &str,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_event: UnixNanos,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let event = OrderDenied::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_event,
            ts_event,
            causation_id,
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Denied(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order denied event: {e}"))
    }

    fn send_order_modify_denied(
        cmd: &ModifyOrder,
        reason: &str,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_event: UnixNanos,
        account_id: AccountId,
    ) -> anyhow::Result<()> {
        let event = OrderModifyDenied::new(
            cmd.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.client_order_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_event,
            ts_event,
            cmd.venue_order_id,
            Some(account_id),
            Some(cmd.command_id),
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order modify denied event: {e}"))
    }

    fn send_order_cancel_denied(
        target_order: Option<&OrderAny>,
        cmd: &CancelOrder,
        reason: &str,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_event: UnixNanos,
        account_id: AccountId,
    ) -> anyhow::Result<()> {
        let event = OrderCancelDenied::new(
            target_order.map_or(cmd.trader_id, |order| order.trader_id()),
            target_order.map_or(cmd.strategy_id, |order| order.strategy_id()),
            target_order.map_or(cmd.instrument_id, |order| order.instrument_id()),
            target_order.map_or(cmd.client_order_id, |order| order.client_order_id()),
            Ustr::from(reason),
            UUID4::new(),
            ts_event,
            ts_event,
            target_order
                .and_then(|order| order.venue_order_id())
                .or(cmd.venue_order_id),
            Some(account_id),
            Some(cmd.command_id),
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::CancelDenied(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order cancel denied event: {e}"))
    }

    fn send_order_cancel_rejected(
        target_order: &OrderAny,
        causation_id: UUID4,
        reason: &str,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_event: UnixNanos,
        account_id: AccountId,
    ) -> anyhow::Result<()> {
        let event = OrderCancelRejected::new(
            target_order.trader_id(),
            target_order.strategy_id(),
            target_order.instrument_id(),
            target_order.client_order_id(),
            Ustr::from(reason),
            UUID4::new(),
            ts_event,
            ts_event,
            false,
            target_order.venue_order_id(),
            Some(account_id),
            Some(causation_id),
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::CancelRejected(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order cancel rejected event: {e}"))
    }
}

impl InteractiveBrokersExecutionClient {
    fn validate_cancel_order_target(
        cmd: &CancelOrder,
        target_order: &OrderAny,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            cmd.client_order_id == target_order.client_order_id(),
            "command client order ID {} does not match cached order {}",
            cmd.client_order_id,
            target_order.client_order_id()
        );
        anyhow::ensure!(
            cmd.instrument_id == target_order.instrument_id(),
            "command instrument ID {} does not match cached order {}",
            cmd.instrument_id,
            target_order.instrument_id()
        );

        // Command actor IDs identify the requester and are not ownership evidence.
        if let (Some(command_venue_order_id), Some(target_venue_order_id)) =
            (cmd.venue_order_id.as_ref(), target_order.venue_order_id())
        {
            anyhow::ensure!(
                command_venue_order_id == &target_venue_order_id,
                "command venue order ID {command_venue_order_id} does not match cached order {target_venue_order_id}"
            );
        }

        Ok(())
    }

    pub(super) async fn resolve_ib_order_id(
        client: &Arc<Client>,
        order_selector: IbOrderSelector,
        ib_account: Ustr,
        request_timeout_secs: u64,
        fetch_all_open_orders: bool,
    ) -> anyhow::Result<i32> {
        let target_perm_id = match order_selector {
            IbOrderSelector::OrderId(order_id) => return Ok(order_id),
            IbOrderSelector::PermId(perm_id) => perm_id,
        };

        let timeout_dur = Duration::from_secs(request_timeout_secs);
        tokio::time::timeout(timeout_dur, async {
            let subscription = request_open_orders(client, fetch_all_open_orders).await?;
            let open_orders = collect_order_data(subscription, timeout_dur).await?;
            let mut routes = AHashMap::<(i32, i32), AHashSet<i64>>::new();
            let mut target_routes = AHashSet::new();

            for data in open_orders {
                if data.order.account != ib_account || !Self::is_active_open_order(&data.order) { continue; }
                let route = (data.order.client_id, data.order.order_id);
                routes.entry(route).or_default().insert(data.order.perm_id);
                if data.order.perm_id == target_perm_id { target_routes.insert(route); }
            }

            anyhow::ensure!(target_routes.len() == 1,
                "Cannot resolve PERM-{target_perm_id}: expected one broker route, found {}", target_routes.len());
            let route = *target_routes.iter().next().expect("one route was checked");
            anyhow::ensure!(route.0 == client.client_id() && route.1 != 0,
                "Cannot resolve PERM-{target_perm_id}: order is not bound to this API client");
            anyhow::ensure!(routes.get(&route).is_some_and(|ids| ids.len() == 1),
                "Cannot resolve PERM-{target_perm_id}: broker route is shared by distinct permanent IDs");
            Ok(route.1)
        }).await.context("timed out resolving IB permanent order identity")?
    }

    pub(super) fn is_active_open_order(order: &ibapi::orders::Order) -> bool {
        !order.deactivate
    }

    pub(super) fn classify_order_submit_error(error: &ibapi::Error) -> CommandFailure {
        let reason = error.to_string();
        if error.is_unsent() {
            CommandFailure::not_sent(reason)
        } else if matches!(
            error,
            ibapi::Error::Notice(notice)
                if notice.category() == ibapi::notices::NoticeCategory::OrderRejection
        ) {
            CommandFailure::venue_rejected(reason)
        } else {
            CommandFailure::ambiguous(reason)
        }
    }

    // Marks a tracked order as pending cancel, returning its identity when it was not already.
    pub(super) fn track_pending_cancel(
        client_order_id: ClientOrderId,
        orders: &OrderTracker,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<Option<(TraderId, StrategyId, InstrumentId)>> {
        let mut state = orders.lock()?;
        let order = state
            .order_by_client_mut(client_order_id)
            .context("Tracked state not found for pending cancel order")?;

        if order.pending_cancel {
            if let Some(new_id) = causation_id
                && (order.pending_cancel_ambiguous
                    || order.pending_cancel_command_id != Some(new_id))
            {
                order.pending_cancel_command_id = None;
                order.pending_cancel_ambiguous = true;
            }

            return Ok(None);
        }

        order.pending_cancel = true;
        order.pending_cancel_command_id = causation_id;
        order.pending_cancel_ambiguous = false;
        order.cancels_sent += 1;
        Ok(Some((
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
        )))
    }
}

impl ExecutionSession {
    fn reject_modify_without_listing(
        &self,
        cmd: &ModifyOrder,
        error: &anyhow::Error,
    ) -> anyhow::Result<()> {
        let ts_init = self.clock.get_time_ns();
        let event = OrderModifyRejected::new(
            cmd.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.client_order_id,
            Ustr::from(error.to_string().as_str()),
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            cmd.venue_order_id,
            Some(self.account_id),
            Some(cmd.command_id),
        );

        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)))?;
        Ok(())
    }

    pub(super) async fn order_details_with_fills(
        &self,
        client: &Client,
        target: IbOrderSelector,
        instrument_id: Option<InstrumentId>,
        ts_init: UnixNanos,
        fetch_all_open_orders: bool,
        timeout: Duration,
        executions_since: Option<UnixNanos>,
    ) -> anyhow::Result<
        Option<(
            Unidentified<OrderStatusReport>,
            Vec<Unidentified<FillReport>>,
        )>,
    > {
        let client_id = self.orders.lock()?.client_id;
        let open = collect_order_data(
            request_open_orders(client, fetch_all_open_orders).await?,
            timeout,
        )
        .await?;
        let mut found = InteractiveBrokersExecutionClient::find_order_data(
            &open,
            target,
            self.ib_account,
            client_id,
        )?
        .map(|data| (data.clone(), false));

        if found.is_none() {
            let completed = collect_completed_order_data(
                client.completed_orders(ibapi::orders::ApiOnly::No).await?,
                timeout,
            )
            .await?;
            found = InteractiveBrokersExecutionClient::find_order_data(
                &completed,
                target,
                self.ib_account,
                client_id,
            )?
            .map(|data| (data.clone(), true));
        }

        let Some((data, completed)) = found else {
            return Ok(None);
        };

        let deadline = tokio::time::Instant::now() + timeout;
        let filter = InteractiveBrokersExecutionClient::execution_filter(
            self.ib_account,
            executions_since,
            get_atomic_clock_realtime().get_time_ns(),
        );
        let read = || async {
            client
                .executions(filter.clone())
                .await?
                .collect_to_end_within(timeout)
                .await
        };
        let mut executions = read().await?;
        self.orders.lock()?.record_executions_seen(&executions);
        reread_execution_commissions(&mut executions, deadline, read, |data| {
            data.execution.account == self.ib_account
                && target.matches_execution(&data.execution, client_id)
        })
        .await;
        load_execution_contracts(&self.instrument_provider, client, &executions, timeout).await;

        self.order_details(
            &data,
            completed,
            &executions,
            target,
            instrument_id,
            ts_init,
        )
        .map(Some)
    }

    // Builds the report of the order IB lists as `data`, from a completed-orders reply when
    // `completed`, with the fills `executions` hold for it, on `instrument_id` or, without one,
    // on the instrument the order's echo names
    pub(super) fn order_details(
        &self,
        data: &ibapi::orders::OrderData,
        completed: bool,
        executions: &[Executions],
        target: IbOrderSelector,
        instrument_id: Option<InstrumentId>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<(
        Unidentified<OrderStatusReport>,
        Vec<Unidentified<FillReport>>,
    )> {
        // An order this client does not track takes the instrument its echo names
        let instrument_id = match instrument_id {
            Some(instrument_id) => instrument_id,
            None => self
                .instrument_provider
                .resolve_instrument_id_for_contract(&data.contract, ContractSource::OrderEcho)?,
        };
        anyhow::ensure!(
            self.instrument_provider.contract_identifies_instrument(
                &data.contract,
                instrument_id,
                ContractSource::OrderEcho,
            )?,
            "IB order query found contract ID {} on {}, not {instrument_id}",
            data.contract.contract_id,
            data.contract.exchange
        );
        let client_id = {
            let mut state = self.orders.lock()?;
            state.observe_order_data(data, self.account_id, completed)?;
            state.client_id
        };
        let mut report = parse_order_data_to_report(
            data,
            completed,
            instrument_id,
            self.account_id,
            &self.instrument_provider,
            ts_init,
        )?;
        let rows = executions
            .iter()
            .filter(|item| match item {
                Executions::ExecutionData(data) => {
                    data.execution.account == self.ib_account
                        && target.matches_execution(&data.execution, client_id)
                }
                Executions::CommissionAndFeesReport(_) => true,
            })
            .cloned()
            .collect();
        let fills = self.order_report_fills(report.report_mut(), rows, ts_init)?;
        Ok((report, fills))
    }

    pub(super) fn order_report_fills(
        &self,
        report: &mut OrderStatusReport,
        rows: Vec<Executions>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<Vec<Unidentified<FillReport>>> {
        let mut fills = self.order_fills(
            rows,
            report.instrument_id,
            report.order_status.is_closed(),
            ts_init,
        )?;
        fills.sort_by_key(|fill| (fill.report().ts_event, fill.report().trade_id));
        let mut seen = AHashSet::new();
        fills.retain(|fill| seen.insert(fill.report().trade_id));
        parse::align_fill_instruments_to_orders(
            std::slice::from_ref(&*report),
            fills.iter_mut().map(Unidentified::report_mut),
            &self.instrument_provider,
        );

        let filled = fills.iter().try_fold(Decimal::ZERO, |sum, fill| {
            sum.checked_add(fill.report().last_qty.as_decimal())
                .context("IB execution quantity overflow")
        })?;

        let filled = Quantity::from_decimal_dp(filled, report.quantity.precision)?;
        if filled > report.filled_qty {
            report.filled_qty = filled;
            report.avg_px = None;
        }

        if report.quantity.is_positive() && report.filled_qty >= report.quantity {
            report.order_status = OrderStatus::Filled;
        }

        Ok(fills)
    }

    // Turns the executions of one order on `instrument_id` into its fill reports as
    // reconciliation does: a combo fill is one fill of the spread at the combo's net price with
    // no commission, IB sending no commission report for it. Its leg fills are not reported:
    // the order is one this client tracks, whose leg positions reconciliation rebuilds from the
    // position reports, as it does for the cached combo orders of a mass status. Any other
    // execution IB sends a commission report for fails without it. A `closed` order with a leg
    // IB has no instrument for is reported with the fills that could be built.
    pub(super) fn order_fills(
        &self,
        rows: Vec<Executions>,
        instrument_id: InstrumentId,
        closed: bool,
        ts_init: UnixNanos,
    ) -> anyhow::Result<Vec<Unidentified<FillReport>>> {
        // The executions reply holds the commission reports of every order
        let execution_ids: AHashSet<String> = rows
            .iter()
            .filter_map(|row| match row {
                Executions::ExecutionData(data) => Some(data.execution.execution_id.clone()),
                Executions::CommissionAndFeesReport(_) => None,
            })
            .collect();
        let rows: Vec<Executions> = rows
            .into_iter()
            .filter(|row| match row {
                Executions::ExecutionData(_) => true,
                Executions::CommissionAndFeesReport(report) => {
                    execution_ids.contains(&report.execution_id)
                }
            })
            .collect();
        let (_, unpaired) = parse::fill_matcher().pair_executions(rows.iter().cloned());
        for report in &unpaired.pending {
            log::debug!(
                "Ignoring IB commissionReport for execution {} with the pending fee value",
                report.execution_id
            );
        }

        if let Some(data) = unpaired
            .executions
            .iter()
            .find(|data| parse::expects_commission_report(data))
        {
            anyhow::bail!(
                "IB execution {} has no commission report",
                data.execution.execution_id
            );
        }

        // The order reference of each execution names the queried order's instrument, as an
        // execution's exchange is the one that filled it
        let order_instruments = rows
            .iter()
            .filter_map(|row| match row {
                Executions::ExecutionData(data) => {
                    parse::order_reference(&data.execution.order_ref)
                }
                Executions::CommissionAndFeesReport(_) => None,
            })
            .map(|reference| (reference, instrument_id))
            .collect();
        let context = IbReportContext::new(
            Arc::clone(&self.instrument_provider),
            self.account_id,
            order_instruments,
            AHashSet::new(),
        );
        let cmd = GenerateFillReports {
            command_id: UUID4::new(),
            ts_init,
            instrument_id: None,
            venue_order_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Debug,
            correlation_id: None,
            causation_id: None,
        };
        // No later answer completes the leg fills of a combo leg IB cannot name, such as an
        // expired option, so a closed order is reported with the fills that could be built
        let unloadable_legs: Vec<i32> = rows
            .iter()
            .filter_map(|row| match row {
                Executions::ExecutionData(data)
                    if !parse::is_combo_execution(data)
                        && self
                            .instrument_provider
                            .contract_id_unloadable(data.contract.contract_id) =>
                {
                    Some(data.contract.contract_id)
                }
                _ => None,
            })
            .collect();
        // A combo fill whose spread its legs do not name leaves no report
        let combo_execution_ids: Vec<String> = rows
            .iter()
            .filter_map(|row| match row {
                Executions::ExecutionData(data) if parse::is_combo_execution(data) => {
                    Some(data.execution.execution_id.clone())
                }
                _ => None,
            })
            .collect();
        let mut collector = FillReportCollector::new(&context, &cmd, ts_init);
        for row in rows {
            collector.push(Ok(row));
        }
        let evidence = collector.finish();

        let combos_reported = combo_execution_ids.iter().all(|execution_id| {
            evidence
                .reports
                .iter()
                .any(|report| report.report().trade_id.as_str() == execution_id)
        });

        if combos_reported
            && !evidence.missing_all
            && !evidence.missing_instruments.contains(&instrument_id)
        {
            return Ok(evidence.reports);
        }
        anyhow::ensure!(
            closed && !evidence.missing_all && !unloadable_legs.is_empty(),
            "IB executions of {instrument_id} could not all be turned into fills"
        );
        log::warn!(
            "IB has no instrument for leg contract IDs {unloadable_legs:?} of the {instrument_id} order; reporting the closed order without their fills"
        );
        Ok(evidence.reports)
    }

    /// Handles a cancel order asynchronously.
    ///
    /// # Errors
    ///
    /// Returns an error if order resolution or identity caching fails.
    async fn handle_cancel_order_async(
        &self,
        cmd: &CancelOrder,
        target_order: &OrderAny,
        client: &Arc<Client>,
        ts_init: UnixNanos,
        request_timeout_secs: u64,
        fetch_all_open_orders: bool,
    ) -> anyhow::Result<()> {
        if self
            .orders
            .lock()?
            .groups
            .contains_key(&cmd.client_order_id)
        {
            if let Err(e) = ensure_order_listing_link(client) {
                return InteractiveBrokersExecutionClient::send_order_cancel_rejected(
                    target_order,
                    cmd.command_id,
                    &e.to_string(),
                    &self.exec_sender,
                    ts_init,
                    self.account_id,
                );
            }

            let result = self
                .cancel_incarnation_group(
                    cmd.client_order_id,
                    client,
                    ts_init,
                    request_timeout_secs,
                    fetch_all_open_orders,
                    None,
                    target_order.is_pending_cancel(),
                    Some(cmd.command_id),
                )
                .await;

            return match result {
                Ok(()) => Ok(()),
                Err(CommandFailure::NotSent(reason)) => {
                    InteractiveBrokersExecutionClient::send_order_cancel_denied(
                        Some(target_order),
                        cmd,
                        &reason,
                        &self.exec_sender,
                        ts_init,
                        self.account_id,
                    )
                }
                Err(CommandFailure::VenueRejected(reason)) => {
                    InteractiveBrokersExecutionClient::send_order_cancel_rejected(
                        target_order,
                        cmd.command_id,
                        &reason,
                        &self.exec_sender,
                        ts_init,
                        self.account_id,
                    )
                }
                Err(CommandFailure::Ambiguous(reason)) => {
                    log::warn!("Grouped cancel remains unresolved: {reason}");
                    Ok(())
                }
            };
        }

        let route = async {
            let order_selector = if let Some(venue_order_id) = &cmd.venue_order_id {
                IbOrderSelector::from_venue_order_id(venue_order_id)?
            } else {
                let state = self.orders.lock()?;
                IbOrderSelector::OrderId(
                    *state
                        .order_id_map
                        .get(&cmd.client_order_id)
                        .context("No IB order ID mapping found for client order ID")?,
                )
            };

            let ib_order_id = InteractiveBrokersExecutionClient::resolve_ib_order_id(
                client,
                order_selector,
                self.ib_account,
                request_timeout_secs,
                fetch_all_open_orders,
            )
            .await?;
            InteractiveBrokersExecutionClient::cache_recovered_order_tracking(
                ib_order_id,
                target_order,
                &self.orders,
            )?;
            Ok::<_, anyhow::Error>((order_selector, ib_order_id))
        }
        .await;

        let (order_selector, ib_order_id) = match route {
            Ok(route) => route,
            Err(e) if e.is::<OrderListingLinkLost>() => {
                return InteractiveBrokersExecutionClient::send_order_cancel_rejected(
                    target_order,
                    cmd.command_id,
                    &e.to_string(),
                    &self.exec_sender,
                    ts_init,
                    self.account_id,
                );
            }
            Err(e) => {
                return InteractiveBrokersExecutionClient::send_order_cancel_denied(
                    Some(target_order),
                    cmd,
                    &format!("Failed to resolve cancel route: {e:#}"),
                    &self.exec_sender,
                    ts_init,
                    self.account_id,
                );
            }
        };

        let venue_order_id = target_order
            .venue_order_id()
            .unwrap_or_else(|| VenueOrderId::from(ib_order_id.to_string()));

        let timeout_dur = Duration::from_secs(request_timeout_secs);

        {
            let mut state = self.orders.lock()?;
            if state.is_terminal_order(ib_order_id) {
                return Ok(());
            }
            state.open_request(ib_order_id, OrderRequest::Cancel);
        }

        // IB can refuse the cancel before its write returns
        let newly_pending = if target_order.is_pending_cancel() {
            InteractiveBrokersExecutionClient::track_pending_cancel(
                cmd.client_order_id,
                &self.orders,
                Some(cmd.command_id),
            )?
            .is_some()
        } else {
            self.emit_order_pending_cancel(
                cmd.client_order_id,
                venue_order_id,
                ts_init,
                Some(cmd.command_id),
            )?
        };

        // Send the strategy's cancel even with a cleanup mark, which can outlive a cleanup request
        let send_error = match tokio::time::timeout(timeout_dur, client.cancel_order(ib_order_id))
            .await
        {
            Ok(Ok(_subscription)) => None,
            Ok(Err(e)) => {
                match InteractiveBrokersExecutionClient::classify_order_submit_error(&e) {
                    CommandFailure::NotSent(reason) => {
                        self.close_unsent_cancel(ib_order_id, cmd.client_order_id, newly_pending)?;
                        return InteractiveBrokersExecutionClient::send_order_cancel_denied(
                            Some(target_order),
                            cmd,
                            &reason,
                            &self.exec_sender,
                            ts_init,
                            self.account_id,
                        );
                    }
                    CommandFailure::VenueRejected(reason) => {
                        self.close_unsent_cancel(ib_order_id, cmd.client_order_id, newly_pending)?;
                        return InteractiveBrokersExecutionClient::send_order_cancel_rejected(
                            target_order,
                            cmd.command_id,
                            &reason,
                            &self.exec_sender,
                            ts_init,
                            self.account_id,
                        );
                    }
                    CommandFailure::Ambiguous(reason) => Some(reason),
                }
            }
            Err(_) => Some(format!(
                "cancel request timed out after {request_timeout_secs} seconds"
            )),
        };

        if let Some(send_error) = send_error {
            log::warn!(
                "Cancel outcome is unknown after attempting to send order {} to IB: {}; querying venue state",
                cmd.client_order_id,
                send_error
            );
            let order_selector = self.orders.lock()?.lookup_selector(order_selector);
            return self
                .resolve_ambiguous_cancel(
                    target_order,
                    client,
                    order_selector,
                    request_timeout_secs,
                    &send_error,
                    ts_init,
                )
                .await;
        }

        Ok(())
    }

    fn close_unsent_cancel(
        &self,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        newly_pending: bool,
    ) -> anyhow::Result<()> {
        if let Some(order) = self
            .orders
            .lock()?
            .active_orders
            .get_mut(&ib_order_id)
            .filter(|order| order.client_order_id == client_order_id)
        {
            if newly_pending {
                order.pending_cancel = false;
                order.pending_cancel_command_id = None;
                order.pending_cancel_ambiguous = false;
            }
            order.close_unsent_request(OrderRequest::Cancel);
        }
        Ok(())
    }

    async fn resolve_ambiguous_cancel(
        &self,
        target_order: &OrderAny,
        client: &Arc<Client>,
        order_selector: IbOrderSelector,
        request_timeout_secs: u64,
        send_error: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let timeout_dur = Duration::from_secs(request_timeout_secs);

        let lookup = tokio::time::timeout(timeout_dur, order_selector.find(client, Duration::ZERO))
            .await
            .context("Timed out querying IB orders after ambiguous cancel")??;

        let completed_status = match lookup {
            OrderLookup::Working { .. } => {
                log::warn!(
                    "Cancel outcome remains unresolved after transport error; order {} remains open at IB: {send_error}",
                    target_order.client_order_id()
                );
                return Ok(());
            }
            OrderLookup::Finished { order, status }
                if matches!(
                    status.status,
                    OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled
                ) =>
            {
                let client_order_id = target_order.client_order_id();
                let order_id = {
                    let state = self.orders.lock()?;
                    state
                        .order_id_map
                        .get(&client_order_id)
                        .copied()
                        .filter(|id| {
                            state.active_orders.get(id).is_some_and(|tracked| {
                                tracked.client_order_id == client_order_id
                                    && (tracked.perm_id == 0 || tracked.perm_id == status.perm_id)
                            })
                        })
                };

                // A staged recovery ends the order, so the confirmation below leaves it
                if let Some(order_id) = order_id {
                    self.recover_listed_fills(
                        order_id,
                        &completed_order_data(order),
                        true,
                        &status.status,
                        status.filled,
                    );
                }
                return self.confirm_queried_order_canceled(client_order_id, &status, ts_init);
            }
            OrderLookup::Finished { status, .. } => Some(status.status),
            OrderLookup::NotFound => None,
        };

        let reason = completed_status.map_or_else(
            || {
                format!(
                    "Cancel outcome could not be resolved from IB open or completed orders: {send_error}"
                )
            },
            |status| {
                format!(
                    "Cancel did not complete; IB reports order status {}",
                    status.as_str()
                )
            },
        );

        log::warn!("{reason}");
        Ok(())
    }

    async fn handle_cancel_all_orders_async(
        &self,
        client: &Arc<Client>,
        ts_init: UnixNanos,
        request_timeout_secs: u64,
        fetch_all_open_orders: bool,
        orders_to_cancel: Vec<(ClientOrderId, Option<VenueOrderId>)>,
        order_side: Option<OrderSide>,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        let mut handled = AHashSet::new();
        let mut individual = Vec::new();
        let mut group_failures = Vec::new();

        for (id, venue_id) in orders_to_cancel {
            let parent = self.orders.lock()?.group_for_client(id);
            if let Some(parent) = parent {
                if handled.insert(parent)
                    && let Err(failure) = self
                        .cancel_incarnation_group(
                            parent,
                            client,
                            ts_init,
                            request_timeout_secs,
                            fetch_all_open_orders,
                            order_side,
                            false,
                            Some(command_id),
                        )
                        .await
                {
                    group_failures.push(failure);
                }
            } else {
                individual.push((id, venue_id));
            }
        }

        let orders_to_cancel = individual;

        // Get all IB order selectors first, then drop the guard before awaiting
        let order_selectors: Vec<(ClientOrderId, IbOrderSelector, Option<VenueOrderId>)> = {
            let state = self.orders.lock()?;
            orders_to_cancel
                .into_iter()
                .filter_map(|(client_order_id, venue_order_id)| {
                    match state.cancel_selector(client_order_id, venue_order_id.as_ref()) {
                        Ok(Some(order_selector)) => {
                            Some((client_order_id, order_selector, venue_order_id))
                        }
                        Ok(None) => None,
                        Err(e) => {
                            log::error!(
                                "Failed to resolve cancel-all order {client_order_id}: {e}"
                            );
                            None
                        }
                    }
                })
                .collect()
        };

        // Now cancel each order (guard is dropped, so we can await)
        for (client_order_id, order_selector, venue_order_id) in order_selectors {
            let ib_order_id = match InteractiveBrokersExecutionClient::resolve_ib_order_id(
                client,
                order_selector,
                self.ib_account,
                request_timeout_secs,
                fetch_all_open_orders,
            )
            .await
            {
                Ok(ib_order_id) => ib_order_id,
                Err(e) => {
                    log::error!("Failed resolve cancel-all order {client_order_id}: {e}");
                    continue;
                }
            };

            let venue_order_id =
                venue_order_id.unwrap_or_else(|| VenueOrderId::from(ib_order_id.to_string()));

            if let Ok(mut state) = self.orders.lock() {
                state.open_request(ib_order_id, OrderRequest::Cancel);
            }

            if let Err(e) = client.cancel_order(ib_order_id).await {
                if e.is_unsent()
                    && let Ok(mut state) = self.orders.lock()
                {
                    state.close_unsent_request(ib_order_id, OrderRequest::Cancel);
                }
                log::warn!(
                    "Failed to cancel order {client_order_id} (IB order ID: {ib_order_id}): {e}"
                );
            } else {
                if let Err(e) = self.emit_order_pending_cancel(
                    client_order_id,
                    venue_order_id,
                    ts_init,
                    Some(command_id),
                ) {
                    log::error!(
                        "Failed to emit pending cancel for order {client_order_id} (IB order ID: {ib_order_id}): {e}"
                    );
                }

                log::debug!("Canceled order {client_order_id} (IB order ID: {ib_order_id})");
            }
        }

        log::debug!("Finished canceling all orders");

        anyhow::ensure!(
            group_failures.is_empty(),
            "Grouped cancel-all failed: {group_failures:?}"
        );

        Ok(())
    }

    pub(super) fn emit_order_pending_cancel(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        ts_init: UnixNanos,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<bool> {
        let Some((trader_id, strategy_id, instrument_id)) =
            InteractiveBrokersExecutionClient::track_pending_cancel(
                client_order_id,
                &self.orders,
                causation_id,
            )?
        else {
            return Ok(false);
        };

        let event = OrderPendingCancel::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            Some(self.account_id),
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(venue_order_id),
            causation_id,
        );

        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::PendingCancel(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order pending cancel event: {e}"))?;

        Ok(true)
    }
}
