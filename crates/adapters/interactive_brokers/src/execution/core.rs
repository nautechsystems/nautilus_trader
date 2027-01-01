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
    Notice, NoticeCategory,
    client::Client,
    contracts::{Contract, Exchange, SecurityType},
    orders::{
        ExecutionData, ExecutionFilter, Executions, OrderStatus as IBOrderStatus, OrderStatusKind,
        OrderUpdate, Orders,
    },
    prelude::{StreamExt, SubscriptionItemStreamExt},
    subscriptions::SubscriptionItem,
};
use nautilus_common::msgbus::{InstrumentSubscription, TypedHandler};
pub(super) use nautilus_common::{
    cache::{Cache, fifo::FifoCacheMap},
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
    time::{AtomicTime, get_atomic_clock_realtime},
};
pub(super) use nautilus_live::{
    ExecutionClientCore,
    execution::failure::CommandFailure,
    task::{TaskGroup, TaskGroupGuard, TaskSpawner},
};
pub(super) use nautilus_model::{
    accounts::AccountAny,
    enums::{
        LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide, TrailingOffsetType,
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
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
pub(super) use parking_lot::Mutex;
pub(super) use rust_decimal::Decimal;
pub(super) use tokio::sync::Mutex as AsyncMutex;
pub(super) use tokio_util::sync::CancellationToken;
pub(super) use ustr::Ustr;

pub(super) use super::{
    account::{
        AccountSnapshot, PositionTracker, create_position_tracker, ib_account_code,
        initialize_position_tracking, record_own_fill, stream_account_summary,
        subscribe_account_summary, subscribe_positions,
    },
    parse,
    parse::{
        ib_venue_order_id, parse_execution_time, parse_execution_to_fill_report,
        parse_order_status_to_report,
    },
    reports::{IbReportClient, IbReportContext, OrderEvidence},
    transform::{nautilus_order_to_ib_order, requested_display_size},
};
use super::{
    incarnations::OrderIncarnationGroup,
    parse::{FillEvidence, parse_order_data_to_report},
};
use crate::common::spreads::parse_spread_instrument_id_to_legs;
pub(super) use crate::{
    common::shared_client::{SharedClientHandle, get_or_connect},
    config::InteractiveBrokersExecutionClientConfig,
    providers::instruments::InteractiveBrokersInstrumentProvider,
};

pub(super) const MODIFY_TRAILING_OFFSET_PARAM: &str = "trailing_offset";

pub(super) const DENIAL_CLIENT_NOT_READY: &str = "IB_CLIENT_NOT_READY";
pub(super) const DENIAL_ORDER_INVALID: &str = "ORDER_INVALID";
pub(super) const DENIAL_ORDER_LIST_INVALID: &str = "ORDER_LIST_INVALID";
pub(super) const DENIAL_ORDER_LIST_SIBLING_SUBMIT_FAILED: &str = "ORDER_LIST_SIBLING_SUBMIT_FAILED";
pub(super) const DENIAL_TRAILING_OFFSET_TYPE_UNSUPPORTED: &str = "UNSUPPORTED_TRAILING_OFFSET_TYPE";
const ORDER_ID_PARTITION_SIZE: i32 = 1_000_000;

pub(super) fn coded_denial_reason(code: &str, detail: &str) -> String {
    format!("{code}: {detail}")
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
    /// Per-order state and indexes.
    pub(super) orders: OrderTracker,
    /// Commission cache by execution ID (to merge with fill reports).
    pub(super) commission_cache: Arc<Mutex<CommissionCache>>,
    /// Execution cache by execution ID while awaiting commission reports.
    pub(super) pending_execution_cache: Arc<Mutex<PendingExecutionCache>>,
    /// Position tracker for detecting external position changes (e.g., option exercises).
    pub(super) position_tracker: PositionTracker,
}

pub(super) type CommissionCache = FifoCacheMap<String, (f64, String), 10_000>;

pub(super) type PendingExecutionCache =
    FifoCacheMap<String, (tokio::time::Instant, ExecutionData), 10_000>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CommissionTimeout {
    OrderRecovery(Option<Money>),
    Emitted,
    Recovered,
}

#[derive(Clone)]
pub(super) struct OrderTracker {
    pub(super) state: Arc<Mutex<OrderTrackerState>>,
}

pub(super) struct OrderTrackerState {
    pub(super) groups: AHashMap<ClientOrderId, OrderIncarnationGroup>,
    pub(super) group_history: FifoCacheMap<ClientOrderId, OrderIncarnationGroup, 10_000>,
    pub(super) incarnation_parents: AHashMap<i64, ClientOrderId>,
    pub(super) order_snapshots: FifoCacheMap<i64, ibapi::orders::OrderData, 10_000>,
    pub(super) auxiliary_orders: AHashMap<ClientOrderId, TrackedOrder>,
    pub(super) client_id: i32,
    pub(super) order_id_map: AHashMap<ClientOrderId, i32>,
    pub(super) venue_order_id_map: AHashMap<i32, ClientOrderId>,
    pub(super) active_orders: AHashMap<i32, TrackedOrder>,
    pub(super) terminal_orders: FifoCacheMap<i32, TrackedOrder, 10_000>,
    /// Fills held for untracked orders while their details resolve; a key marks a resolution
    /// in flight.
    pub(super) fills_held: AHashMap<IbOrderSelector, Vec<FillReport>>,
    pub(super) commission_timeouts: FifoCacheMap<String, CommissionTimeout, 10_000>,
    /// Orders whose submission is under way but not yet tracked (while their price magnifier
    /// loads, say). A cancel takes an order from here, and its submission then stops before IB.
    pub(super) awaiting_submission: AHashMap<ClientOrderId, AwaitingSubmission>,
}

impl OrderTrackerState {
    pub(super) fn record_held_commission(
        &mut self,
        execution_id: &String,
        commission: f64,
        currency: &str,
    ) -> anyhow::Result<()> {
        if let Some(CommissionTimeout::OrderRecovery(fee)) =
            self.commission_timeouts.get_mut(execution_id)
        {
            let currency = Currency::from_str(currency)?;
            *fee = Some(Money::new_checked(commission, currency)?);
        }

        Ok(())
    }

    pub(super) fn order(&self, order_id: i32) -> Option<&TrackedOrder> {
        self.active_orders
            .get(&order_id)
            .or_else(|| self.terminal_orders.get(&order_id))
    }

    pub(super) fn order_mut(&mut self, order_id: i32) -> Option<&mut TrackedOrder> {
        if self.active_orders.contains_key(&order_id) {
            self.active_orders.get_mut(&order_id)
        } else {
            self.terminal_orders.get_mut(&order_id)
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
                order_id_map: AHashMap::new(),
                venue_order_id_map: AHashMap::new(),
                active_orders: AHashMap::new(),
                terminal_orders: FifoCacheMap::new(),
                fills_held: AHashMap::new(),
                commission_timeouts: FifoCacheMap::new(),
                awaiting_submission: AHashMap::new(),
            })),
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

#[derive(Clone, Copy)]
pub(super) struct SpreadFillContext<'a> {
    pub(super) order_id: i32,
    pub(super) venue_order_id: VenueOrderId,
    pub(super) client_order_id: ClientOrderId,
    pub(super) spread_instrument_id: InstrumentId,
    pub(super) commission: f64,
    pub(super) commission_currency: &'a str,
    pub(super) ts_init: UnixNanos,
    pub(super) account_id: AccountId,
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
        client_order_id: Option<ClientOrderId>,
    },
}

/// An order submitted to the client that has not yet reached IB order tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AwaitingSubmission {
    pub(super) trader_id: TraderId,
    pub(super) strategy_id: StrategyId,
    pub(super) instrument_id: InstrumentId,
    pub(super) order_side: OrderSide,
}

#[derive(Clone, Debug)]
pub(super) struct TrackedOrder {
    pub(super) client_order_id: ClientOrderId,
    pub(super) trader_id: TraderId,
    pub(super) strategy_id: StrategyId,
    pub(super) instrument_id: InstrumentId,
    pub(super) order_side: OrderSide,
    pub(super) order_type: OrderType,
    pub(super) accepted: bool,
    pub(super) avg_px: Option<Price>,
    pub(super) pending_cancel: bool,
    pub(super) pending_cancel_command_id: Option<UUID4>,
    pub(super) pending_cancel_ambiguous: bool,
    pub(super) pending_modify: Option<PendingModifyValues>,
    pub(super) perm_id: i64,
    pub(super) spread_fill_ids: ahash::AHashSet<String>,
    pub(super) spread_fills_held: HeldSpreadFills,
    /// Quantity, price, and trigger price of the last `OrderUpdated` sent from an openOrder.
    pub(super) last_update: Option<(Quantity, Option<Price>, Option<Price>)>,
}

/// Spread fills waiting for their leg fills, so a spread fill is the last event of its group.
///
/// IB reports the combo execution before the leg executions, and leg fills carry the account
/// changes, so a spread fill only goes out once the legs cover its quantity.
#[derive(Clone, Debug, Default)]
pub(super) struct HeldSpreadFills {
    pub(super) fills: std::collections::VecDeque<(tokio::time::Instant, OrderFilled)>,
    /// Leg quantity sent but not yet matched to a spread fill.
    pub(super) leg_quantities: AHashMap<InstrumentId, f64>,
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

    pub(super) fn matches(self, order_id: i32, perm_id: i64) -> bool {
        match self {
            Self::OrderId(target_order_id) => order_id == target_order_id,
            Self::PermId(target_perm_id) => perm_id == target_perm_id,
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
            orders,
            commission_cache: Arc::new(Mutex::new(CommissionCache::new())),
            pending_execution_cache: Arc::new(Mutex::new(PendingExecutionCache::new())),
            position_tracker: create_position_tracker(),
        })
    }

    pub(super) async fn order_details_with_fills(
        client: &Client,
        target: IbOrderSelector,
        instrument_id: InstrumentId,
        account_id: AccountId,
        ib_account: Ustr,
        provider: &InteractiveBrokersInstrumentProvider,
        ts_init: UnixNanos,
        orders: &OrderTracker,
    ) -> anyhow::Result<Option<(OrderStatusReport, Vec<FillReport>)>> {
        let mut found = None;
        let mut found_completed = false;

        for completed in [false, true] {
            let subscription = if completed {
                client.completed_orders(false).await?
            } else {
                client.all_open_orders().await?
            };

            let mut subscription = subscription.filter_data();
            while let Some(item) = subscription.next().await {
                let Orders::OrderData(data) = item? else {
                    continue;
                };

                if data.order.account != ib_account
                    || !target.matches(data.order_id, data.order.perm_id)
                {
                    continue;
                }

                if let Some(previous) = &found {
                    let previous: &ibapi::orders::OrderData = previous;
                    anyhow::ensure!(
                        previous.order.perm_id == data.order.perm_id,
                        "IB API order ID identifies multiple permanent IDs"
                    );
                }

                found_completed = completed;
                found = Some(data);
            }

            if found.is_some() {
                break;
            }
        }

        let Some(data) = found else {
            return Ok(None);
        };

        let resolved = provider.resolve_instrument_id_for_contract(&data.contract)?;
        anyhow::ensure!(
            resolved == instrument_id,
            "IB order query resolved an unexpected instrument {resolved}"
        );
        orders
            .lock()?
            .observe_order_data(&data, account_id, found_completed)?;
        let mut report =
            parse_order_data_to_report(&data, instrument_id, account_id, provider, ts_init)?;
        let mut subscription = client
            .executions(Self::execution_filter(ib_account, None))
            .await?
            .filter_data();
        let mut executions = AHashMap::new();
        let mut commissions = AHashMap::new();

        while let Some(item) = subscription.next().await {
            match item? {
                Executions::ExecutionData(data)
                    if data.execution.account_number == ib_account
                        && target.matches(data.execution.order_id, data.execution.perm_id) =>
                {
                    executions.insert(data.execution.execution_id.clone(), data);
                }
                Executions::CommissionReport(commission)
                    if !parse::is_pending_commission(commission.commission) =>
                {
                    orders.lock()?.record_held_commission(
                        &commission.execution_id,
                        commission.commission,
                        &commission.currency,
                    )?;
                    commissions.insert(
                        commission.execution_id,
                        (commission.commission, commission.currency),
                    );
                }
                _ => {}
            }
        }

        let mut fills = Vec::with_capacity(executions.len());
        for (id, data) in executions {
            let (commission, currency) = commissions
                .remove(&id)
                .with_context(|| format!("IB execution {id} has no commission report"))?;
            fills.push(parse_execution_to_fill_report(
                &data.execution,
                &data.contract,
                commission,
                &currency,
                instrument_id,
                account_id,
                provider,
                ts_init,
                None,
            )?);
        }

        fills.sort_by_key(|fill| (fill.ts_event, fill.trade_id));

        let filled = fills.iter().try_fold(Decimal::ZERO, |sum, fill| {
            sum.checked_add(fill.last_qty.as_decimal())
                .context("IB execution quantity overflow")
        })?;

        let filled = Quantity::from_decimal_dp(filled, report.quantity.precision)?;
        report.filled_qty = report.filled_qty.max(filled);
        if report.quantity.is_positive() && report.filled_qty >= report.quantity {
            report.order_status = OrderStatus::Filled;
        }

        Ok(Some((report, fills)))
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

        let order_tracker = self.orders.clone();
        let next_order_id = Arc::clone(&self.next_order_id);
        let instrument_provider = Arc::clone(&self.instrument_provider);
        let exec_sender = get_exec_event_sender();
        let clock = get_atomic_clock_realtime();
        let account_id = self.core.account_id;
        let ib_account = self.ib_account;
        let strategy_id = cmd.strategy_id;
        let client_clone = client.as_arc().clone();
        let order_submit_lock = Arc::clone(&self.order_submit_lock);
        let request_timeout_secs = self.config.request_timeout;

        let future = async move {
            if let Err(e) = Self::handle_submit_order_list_async(
                &cmd,
                &orders,
                &client_clone,
                &order_tracker,
                &next_order_id,
                &instrument_provider,
                &exec_sender,
                clock,
                account_id,
                ib_account,
                strategy_id,
                &order_submit_lock,
                request_timeout_secs,
            )
            .await
            {
                tracing::error!("Error submitting order list: {e}");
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
        if cmd.quantity.is_none() {
            return Ok(None);
        }

        match self.core.cache().order(&cmd.client_order_id) {
            Some(order) => requested_display_size(&order),
            None => Ok(None),
        }
    }

    pub(super) fn reserve_next_local_order_id(
        next_order_id: &Arc<Mutex<i32>>,
    ) -> anyhow::Result<i32> {
        let mut guard = next_order_id.lock();
        anyhow::ensure!(
            *guard > 0,
            "No valid Interactive Brokers order ID available"
        );
        let order_id = *guard;
        *guard += 1;
        Ok(order_id)
    }

    // IB refuses every order ID below the client's next valid ID (error 103). When that ID lies
    // above the client's partition no ID in it can be used, so this fails instead of mapping
    fn apply_client_order_id_floor(next_id: i32, client_id: i32) -> anyhow::Result<i32> {
        let client_slot = client_id.unsigned_abs() % 1000;
        if client_slot == 0 {
            return Ok(next_id);
        }

        let order_id_floor = (client_slot as i32) * ORDER_ID_PARTITION_SIZE;
        let order_id_ceiling = order_id_floor + ORDER_ID_PARTITION_SIZE;
        anyhow::ensure!(
            next_id < order_id_ceiling,
            "IB next valid order ID {next_id} for client_id {client_id} is above its partition ({} to {}), so IB would refuse every order with error 103; use another client_id",
            order_id_floor + 1,
            order_id_ceiling - 1,
        );

        if next_id > order_id_floor {
            Ok(next_id)
        } else {
            Ok(order_id_floor + next_id.rem_euclid(ORDER_ID_PARTITION_SIZE).max(1))
        }
    }

    fn is_order_id_in_client_partition(order_id: i32, client_id: i32) -> bool {
        let client_slot = client_id.unsigned_abs() % 1000;
        if client_slot == 0 {
            return true;
        }

        let order_id_floor = (client_slot as i32) * ORDER_ID_PARTITION_SIZE;
        order_id > order_id_floor && order_id < order_id_floor + ORDER_ID_PARTITION_SIZE
    }

    // IB refuses an order ID at or below one the same client already used (error 103). A next
    // valid ID below the client's partition says nothing about this client's IDs, so the start
    // also clears the highest ID this client has in orders IB lists
    fn initial_order_id(
        next_id: i32,
        client_id: i32,
        highest_used_order_id: Option<i32>,
    ) -> anyhow::Result<i32> {
        let client_scoped_next_id = Self::apply_client_order_id_floor(next_id, client_id)?;
        Ok(
            highest_used_order_id.map_or(client_scoped_next_id, |order_id| {
                client_scoped_next_id.max(order_id.saturating_add(1))
            }),
        )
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

    async fn get_highest_open_order_id(&self, client: &Client) -> anyhow::Result<Option<i32>> {
        let timeout_dur = Duration::from_secs(self.config.request_timeout);
        let subscription = tokio::time::timeout(timeout_dur, client.all_open_orders())
            .await
            .context("Timeout requesting open orders for next order ID initialization")??;
        let mut subscription = subscription.filter_data();
        let mut highest_order_id = None;
        let mut snapshots = Vec::new();

        while let Some(order_result) = subscription.next().await {
            match order_result {
                Ok(Orders::OrderData(data)) => {
                    if data.order.account == self.ib_account {
                        snapshots.push(data.clone());
                    }

                    if data.order.client_id != self.config.client_id
                        || !Self::is_order_id_in_client_partition(
                            data.order_id,
                            self.config.client_id,
                        )
                    {
                        continue;
                    }

                    highest_order_id = Some(
                        highest_order_id
                            .map_or(data.order_id, |current: i32| current.max(data.order_id)),
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!(
                        "Ignoring open-order event while initializing next order ID: {e}"
                    );
                }
            }
        }

        {
            let cache = self.core.cache();
            let mut state = self.orders.lock()?;

            for data in &snapshots {
                let venue_id = parse::ib_venue_order_id(data.order_id, data.order.perm_id);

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

                if let Some(existing) = state.venue_order_id_map.get(&data.order_id)
                    && *existing != *id
                {
                    continue;
                }

                state.order_id_map.insert(*id, data.order_id);
                state.venue_order_id_map.insert(data.order_id, *id);
                state
                    .active_orders
                    .entry(data.order_id)
                    .or_insert_with(|| TrackedOrder {
                        client_order_id: *id,
                        trader_id: order.trader_id(),
                        strategy_id: order.strategy_id(),
                        instrument_id: order.instrument_id(),
                        order_side: order.order_side(),
                        order_type: order.order_type(),
                        accepted: true,
                        avg_px: None,
                        pending_cancel: false,
                        pending_cancel_command_id: None,
                        pending_cancel_ambiguous: false,
                        pending_modify: None,
                        perm_id: data.order.perm_id,
                        spread_fill_ids: AHashSet::new(),
                        spread_fills_held: HeldSpreadFills::default(),
                        last_update: Some((order.quantity(), order.price(), order.trigger_price())),
                    });
            }

            for data in &snapshots {
                state.observe_order_data(data, self.core.account_id, false)?;
            }
        }

        Ok(highest_order_id)
    }

    async fn get_highest_completed_order_id(&self, client: &Client) -> anyhow::Result<Option<i32>> {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.request_timeout);
        let subscription = tokio::time::timeout_at(deadline, client.completed_orders(false))
            .await
            .context("Timeout requesting completed orders for next order ID initialization")??;

        Self::highest_completed_order_id(subscription, self.config.client_id, deadline).await
    }

    // IB lists completed orders for a limited period only. A completed order's API order ID is on
    // the order itself because its top-level order ID is unset. A snapshot that fails, drops
    // records, or does not reach IB's end marker by the deadline is an error, since a missing
    // order could hold the highest ID
    pub(super) async fn highest_completed_order_id<S>(
        mut subscription: S,
        client_id: i32,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<Option<i32>>
    where
        S: futures_util::Stream<Item = Result<SubscriptionItem<Orders>, ibapi::Error>> + Unpin,
    {
        let read_snapshot = async {
            let mut highest_order_id = None;

            while let Some(item) = subscription.next().await {
                let data = match item? {
                    SubscriptionItem::Data(Orders::OrderData(data)) => data,
                    SubscriptionItem::Data(_) => continue,
                    SubscriptionItem::Notice(notice)
                        if notice.code == ibapi::SUBSCRIPTION_LAG_CODE =>
                    {
                        anyhow::bail!("Completed orders snapshot dropped records: {notice}");
                    }
                    SubscriptionItem::Notice(notice) => {
                        tracing::warn!("IB notice on completed orders snapshot: {notice}");
                        continue;
                    }
                };

                let order_id = data.order.order_id;
                if data.order.client_id == client_id
                    && Self::is_order_id_in_client_partition(order_id, client_id)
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

        let handler = TypedHandler::from(move |instrument: &InstrumentAny| {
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

    fn provides_bulk_position_coverage(&self, instrument_id: InstrumentId) -> bool {
        self.instrument_provider
            .has_position_report_coverage(instrument_id)
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        self.instrument_provider
            .update_cached_instrument(instrument);
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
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

        let orders = self.orders.clone();
        let next_order_id = Arc::clone(&self.next_order_id);
        let instrument_provider = Arc::clone(&self.instrument_provider);
        let exec_sender = get_exec_event_sender();
        let clock = get_atomic_clock_realtime();
        let order_submit_lock = Arc::clone(&self.order_submit_lock);

        let client_clone = client.as_arc().clone();

        let account_id = self.core.account_id;
        let ib_account = self.ib_account;
        let request_timeout_secs = self.config.request_timeout;

        let future = async move {
            if let Err(e) = Self::handle_submit_order_async(
                &cmd,
                &client_clone,
                &orders,
                &next_order_id,
                &instrument_provider,
                &exec_sender,
                clock,
                account_id,
                ib_account,
                &order_submit_lock,
                request_timeout_secs,
            )
            .await
            {
                tracing::error!("Error submitting order: {e}");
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

        tracing::info!("Connecting Interactive Brokers execution client...");

        log::debug!(
            "Execution client config host={} port={} client_id={} account_id={:?} request_timeout={} connection_timeout={} fetch_all_open_orders={} track_option_exercise_from_position_update={}",
            self.config.host,
            self.config.port,
            self.config.client_id,
            self.config.account_id,
            self.config.request_timeout,
            self.config.connection_timeout,
            self.config.fetch_all_open_orders,
            self.config.track_option_exercise_from_position_update
        );

        let handle = get_or_connect(
            &self.config.host,
            self.config.port,
            self.config.client_id,
            self.config.connection_timeout,
            self.config.max_reconnect_attempts,
        )
        .await
        .context("Failed to connect to IB Gateway/TWS")?;
        let client = Arc::clone(handle.as_arc());

        tracing::info!(
            "Connected to IB Gateway/TWS at {}:{} (client_id: {})",
            self.config.host,
            self.config.port,
            self.config.client_id
        );

        // Initialize provider and load instruments from cache/config if configured
        log::debug!("Initializing IB execution instrument provider");

        if let Err(e) = self
            .instrument_provider
            .initialize_with_client(client.as_ref())
            .await
        {
            if !self.config.instrument_provider.load_ids.is_empty()
                || !self.config.instrument_provider.load_contracts.is_empty()
            {
                return Err(e).context("Failed to load configured IB instruments on startup");
            }

            tracing::warn!("Failed to load instruments on startup: {}", e);
        }

        self.ib_client = Some(handle);

        let session_result = async {

        log::debug!("Preloading cached instruments for execution client");
        self.preload_cached_instruments(client.as_ref()).await?;

        // Get initial next order ID (uses self.ib_client internally)
        log::debug!("Requesting next valid IB order ID");
        let next_id = self.get_next_order_id().await?;
        log::debug!("Requesting highest open IB order ID");
        let highest_open_order_id = self.get_highest_open_order_id(client.as_ref()).await?;
        log::debug!("Requesting highest completed IB order ID");
        let highest_completed_order_id =
            self.get_highest_completed_order_id(client.as_ref()).await?;

        let starting_order_id = Self::initial_order_id(
            next_id,
            self.config.client_id,
            highest_open_order_id.max(highest_completed_order_id),
        )?;

        if starting_order_id == next_id {
            tracing::debug!(
                "Initialized next Interactive Brokers order ID to {}",
                starting_order_id
            );
        } else {
            tracing::debug!(
                "Adjusted next Interactive Brokers order ID from {} to {} based on client ID/open and completed orders",
                next_id,
                starting_order_id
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
        self.start_order_updates().await?;

        // Subscribe to account summary and keep it open so the account state follows the broker
        // Wait for the initial account summary to load before proceeding
        let account_id = self.core.account_id;
        log::debug!("Subscribing to IB account summary for {account_id}");

        let send_account_state = self.account_state_sender();

        if let Err(e) = stream_account_summary(
            &client,
            self.ib_account,
            Duration::from_secs(self.config.request_timeout),
            &self.session_tasks,
            send_account_state,
        )
        .await
        {
            tracing::warn!("Failed to subscribe to account summary: {}", e);
        }

        // Initialize position tracking with existing positions
        // This avoids processing duplicates from execDetails
        let client_for_positions_init = Arc::clone(&client);
        let position_tracker_init = Arc::clone(&self.position_tracker);

        log::debug!("Initializing IB execution position tracking");

        match initialize_position_tracking(
            &client_for_positions_init,
            self.ib_account,
            position_tracker_init,
        )
        .await
        {
            Ok(contracts) => {
                self.publish_position_instruments(client.as_ref(), contracts)
                    .await;
            }
            Err(e) => tracing::warn!("Failed to initialize position tracking: {}", e),
        }

        self.publish_combo_order_instruments(client.as_ref()).await;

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
            tracing::warn!("Failed to subscribe to PnL: {}", e);
        }

        // Subscribe to position updates for option exercise tracking if enabled
        if self.config.track_option_exercise_from_position_update {
            let client_for_positions = Arc::clone(&client);
            let position_tracker_clone = Arc::clone(&self.position_tracker);
            let instrument_provider_clone = Arc::clone(&self.instrument_provider);

            log::debug!("Subscribing to IB position updates for option exercise tracking");

            if let Err(e) = subscribe_positions(
                &client_for_positions,
                self.core.account_id,
                self.ib_account,
                position_tracker_clone,
                instrument_provider_clone,
                &self.session_tasks,
            )
            .await
            {
                tracing::warn!("Failed to subscribe to positions: {}", e);
            }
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

        tracing::info!("Connected Interactive Brokers execution client");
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

        tracing::info!("Disconnecting Interactive Brokers execution client...");

        self.teardown_partial_connect().await?;

        tracing::info!("Disconnected Interactive Brokers execution client");
        Ok(())
    }

    fn generate_order_status_report_task(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
        let report_client = self.report_client().ok()?;
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { report_client.generate_order_status_report(&command).await },
            Ok,
        ))
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        self.report_client()?
            .generate_order_status_report(cmd)
            .await
    }

    fn generate_order_status_reports_task(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
        let report_client = self.report_client().ok()?;
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { report_client.generate_order_status_reports(&command).await },
            Ok,
        ))
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.report_client()?
            .generate_order_status_reports(cmd)
            .await
    }

    fn generate_fill_reports_task(
        &self,
        cmd: &GenerateFillReports,
    ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
        let report_client = self.report_client().ok()?;
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { report_client.generate_fill_reports(command).await },
            Ok,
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

        Some(ExecutionReportTask::new(
            async move {
                report_client
                    .generate_position_status_reports(&command)
                    .await
            },
            Ok,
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

        let report_client = self.report_client()?;
        let (order_evidence, fill_evidence, position_reports) = tokio::try_join!(
            report_client.generate_mass_order_evidence(&order_cmd),
            report_client.generate_fill_evidence(fill_cmd),
            self.generate_position_status_reports(&position_cmd),
        )?;

        if !fill_evidence.missing_commissions.is_empty() {
            let confirmed = report_client
                .generate_position_status_reports(&position_cmd)
                .await?;
            Self::confirm_positions_stable(&position_reports, &confirmed)?;
        }

        let mass_status = self.assemble_mass_status(
            ts_now,
            start,
            order_evidence,
            fill_evidence,
            position_reports,
        )?;
        Ok(Some(mass_status))
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;

        let client_clone = client.as_arc().clone();
        let ib_account = self.ib_account;
        let request_timeout_secs = self.config.request_timeout;
        let send_account_state = self.account_state_sender();

        let future = async move {
            let timeout_dur = Duration::from_secs(request_timeout_secs);
            let result = tokio::time::timeout(
                timeout_dur,
                subscribe_account_summary(&client_clone, ib_account),
            )
            .await;

            match result {
                Ok(Ok(snapshot)) => send_account_state(snapshot),
                Ok(Err(e)) => {
                    tracing::error!("Failed to query account state: {e}");
                }
                Err(_) => {
                    tracing::error!("Timeout waiting for account summary");
                }
            }
        };

        self.pending_tasks
            .spawn(future)
            .context("failed to register IB execution command task")?;

        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;
        let client_order_id = cmd.client_order_id;
        let trader_id = cmd.trader_id;
        let strategy_id = cmd.strategy_id;
        let instrument_id = cmd.instrument_id;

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

        let order_quantity = self
            .core
            .cache()
            .order(&cmd.client_order_id)
            .map(|order| order.quantity().as_decimal());

        let client_clone = client.as_arc().clone();
        let orders = self.orders.clone();
        let instrument_provider = Arc::clone(&self.instrument_provider);
        let account_id = self.core.account_id;
        let exec_sender = get_exec_event_sender();
        let ts_init = get_atomic_clock_realtime().get_time_ns();
        let request_timeout_secs = self.config.request_timeout;
        let ib_account = self.ib_account;

        let future = async move {
            let timeout_dur = Duration::from_secs(request_timeout_secs);

            let subscription =
                match tokio::time::timeout(timeout_dur, client_clone.all_open_orders()).await {
                    Ok(Ok(s)) => s,
                    Ok(Err(e)) => {
                        tracing::warn!("query_order: failed to request open orders: {e}");
                        return;
                    }
                    Err(_) => {
                        tracing::warn!("query_order: timeout requesting open orders");
                        return;
                    }
                };

            let mut subscription = subscription.filter_data();

            while let Some(order_result) = subscription.next().await {
                if let Ok(Orders::OrderData(data)) = order_result {
                    if !data.order.account.is_empty() && data.order.account != ib_account {
                        continue;
                    }

                    if !target_order.matches(data.order_id, data.order.perm_id) {
                        continue;
                    }

                    let instrument_id = match orders.lock() {
                        Ok(state) => state.order(data.order_id).map(|order| order.instrument_id),
                        Err(_) => None,
                    };

                    let instrument_id = match instrument_id {
                        Some(id) => id,
                        None => match instrument_provider
                            .resolve_instrument_id_for_contract(&data.contract)
                        {
                            Ok(id) => id,
                            Err(e) => {
                                tracing::warn!("query_order: failed to convert contract: {e}");
                                return;
                            }
                        },
                    };

                    let report = match parse_order_data_to_report(
                        &data,
                        instrument_id,
                        account_id,
                        &instrument_provider,
                        ts_init,
                    ) {
                        Ok(r) => r,
                        Err(e) => {
                            tracing::warn!("query_order: failed to parse order status: {e}");
                            return;
                        }
                    };

                    if exec_sender
                        .send(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
                            report,
                        ))))
                        .is_err()
                    {
                        tracing::error!("query_order: failed to send order status report");
                    }

                    return;
                }
            }

            let is_pending_cancel = orders.lock().is_ok_and(|state| {
                state
                    .order_by_client(client_order_id)
                    .is_some_and(|order| order.pending_cancel)
            });

            if is_pending_cancel {
                let filter = Self::execution_filter(ib_account, None);

                let executions = match tokio::time::timeout(
                    timeout_dur,
                    client_clone.executions(filter),
                )
                .await
                {
                    Ok(Ok(subscription)) => subscription,
                    Ok(Err(e)) => {
                        tracing::error!(
                            "query_order: failed to request executions before inferring cancel: {e}"
                        );
                        return;
                    }
                    Err(_) => {
                        tracing::error!(
                            "query_order: timeout requesting executions before inferring cancel"
                        );
                        return;
                    }
                };

                let mut executions = executions.filter_data();
                let mut execution_data = AHashMap::new();
                let mut commissions = AHashMap::new();

                while let Some(result) = executions.next().await {
                    match result {
                        Ok(Executions::ExecutionData(data))
                            if target_order
                                .matches(data.execution.order_id, data.execution.perm_id) =>
                        {
                            execution_data.insert(data.execution.execution_id.clone(), data);
                        }
                        Ok(Executions::CommissionReport(commission))
                            if !parse::is_pending_commission(commission.commission) =>
                        {
                            commissions.insert(
                                commission.execution_id,
                                (commission.commission, commission.currency),
                            );
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::error!(
                                "query_order: execution query failed before cancel resolution: {e}"
                            );
                            return;
                        }
                    }
                }

                if !execution_data.is_empty() {
                    let cumulative_filled = execution_data
                        .values()
                        .map(|data| data.execution.cumulative_quantity)
                        .fold(0.0_f64, f64::max);

                    for (execution_id, data) in execution_data {
                        let Some((commission, currency)) = commissions.remove(&execution_id) else {
                            tracing::error!(
                                "query_order: execution {execution_id} has no commission report; cancel remains unresolved"
                            );
                            return;
                        };

                        let report = match parse_execution_to_fill_report(
                            &data.execution,
                            &data.contract,
                            commission,
                            &currency,
                            instrument_id,
                            account_id,
                            &instrument_provider,
                            ts_init,
                            None,
                        ) {
                            Ok(report) => report,
                            Err(e) => {
                                tracing::error!(
                                    "query_order: failed to parse execution {execution_id}: {e}"
                                );
                                return;
                            }
                        };

                        let context =
                            Self::get_tracked_order_context(data.execution.order_id, &orders)
                                .ok()
                                .flatten();

                        let event = if let Some(context) = context {
                            let quote_currency = instrument_provider
                                .find(&context.instrument_id)
                                .map_or(report.commission.currency, |instrument| {
                                    instrument.quote_currency()
                                });

                            ExecutionEvent::Order(OrderEventAny::Filled(OrderFilled::new(
                                context.trader_id,
                                context.strategy_id,
                                context.instrument_id,
                                context.client_order_id,
                                report.venue_order_id,
                                report.account_id,
                                report.trade_id,
                                context.order_side,
                                context.order_type,
                                report.last_qty,
                                report.last_px,
                                quote_currency,
                                report.liquidity_side,
                                UUID4::new(),
                                report.ts_event,
                                report.ts_init,
                                false,
                                report.venue_position_id,
                                Some(report.commission),
                                None,
                                None,
                            )))
                        } else {
                            ExecutionEvent::Report(ExecutionReport::Fill(Box::new(report)))
                        };

                        if exec_sender.send(event).is_err() {
                            tracing::error!(
                                "query_order: failed to send fill resolved from execution history"
                            );
                            return;
                        }
                    }

                    if let Ok(mut state) = orders.lock()
                        && let Some(order) = state.order_by_client_mut(client_order_id)
                    {
                        order.pending_cancel = false;
                        order.pending_cancel_ambiguous = false;
                        order.pending_cancel_command_id = None;
                    }

                    // The order is absent from open orders, so any unfilled remainder
                    // was cancelled at the venue. Quantize to the instrument's size
                    // precision so float dust from the f64 cumulative quantity cannot
                    // register as a phantom remainder after a full fill.
                    let size_precision = instrument_provider
                        .find(&instrument_id)
                        .map(|instrument| u32::from(instrument.size_precision()));

                    let remainder = order_quantity.and_then(|total| {
                        Decimal::from_f64_retain(cumulative_filled).map(|filled| {
                            let remainder = total - filled;
                            size_precision.map_or(remainder, |dp| remainder.round_dp(dp))
                        })
                    });

                    match remainder {
                        Some(remainder) if remainder > Decimal::ZERO => {
                            Self::send_inferred_order_canceled(
                                trader_id,
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                target_order.venue_order_id(),
                                account_id,
                                ts_init,
                                &exec_sender,
                                "cancelled remainder after partial-fill recovery",
                                None,
                            );
                        }
                        Some(_) => {}
                        None => {
                            tracing::debug!(
                                "query_order: cannot determine cancelled remainder for {} (order not in cache)",
                                client_order_id
                            );
                        }
                    }

                    return;
                }
            }

            let was_pending_cancel = orders.lock().is_ok_and(|mut state| {
                state
                    .order_by_client_mut(client_order_id)
                    .is_some_and(|order| {
                        order.pending_cancel_command_id = None;
                        order.pending_cancel_ambiguous = false;
                        std::mem::replace(&mut order.pending_cancel, false)
                    })
            });

            if was_pending_cancel {
                Self::send_inferred_order_canceled(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    target_order.venue_order_id(),
                    account_id,
                    ts_init,
                    &exec_sender,
                    "missing open order",
                    None,
                );
                return;
            }

            tracing::debug!(
                "query_order: order {} not found in open orders (may be filled or canceled)",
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

        let orders = self.orders.clone();
        let instrument_provider = Arc::clone(&self.instrument_provider);
        let exec_sender = get_exec_event_sender();
        let clock = get_atomic_clock_realtime();
        let account_id = self.core.account_id;
        let ib_account = self.ib_account;
        let client_clone = client.as_arc().clone();
        let request_timeout_secs = self.config.request_timeout;
        let display_size = self.modify_display_size(&cmd)?;

        let future = async move {
            if let Err(e) = Self::handle_modify_order_async(
                &cmd,
                display_size,
                &client_clone,
                &orders,
                &instrument_provider,
                ib_account,
                request_timeout_secs,
            )
            .await
            {
                let reason = format!("Failed to route modify order to IB: {e:#}");

                if let Err(send_error) = Self::send_order_modify_denied(
                    &cmd,
                    &reason,
                    &exec_sender,
                    clock.get_time_ns(),
                    account_id,
                ) {
                    tracing::error!("{reason}; failed to emit OrderModifyDenied: {send_error}");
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

        let orders = self.orders.clone();
        let instrument_provider = Arc::clone(&self.instrument_provider);
        let exec_sender = get_exec_event_sender();
        let clock = get_atomic_clock_realtime();
        let account_id = self.core.account_id;
        let ib_account = self.ib_account;
        let client_clone = client.as_arc().clone();
        let request_timeout_secs = self.config.request_timeout;

        let future = async move {
            if let Err(e) = Self::handle_cancel_order_async(
                &cmd,
                &target_order,
                &client_clone,
                &orders,
                &instrument_provider,
                &exec_sender,
                clock.get_time_ns(),
                account_id,
                ib_account,
                request_timeout_secs,
            )
            .await
            {
                let reason = format!("Failed to route cancel order to IB: {e:#}");

                tracing::warn!("{reason}; cancellation remains unresolved");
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
            tracing::debug!("No open orders to cancel");
            return Ok(());
        }

        tracing::debug!(
            "Canceling {} open order(s) for instrument {}",
            orders_to_cancel.len(),
            cmd.instrument_id
        );

        let client_clone = client.as_arc().clone();
        let orders = self.orders.clone();
        let exec_sender = get_exec_event_sender();
        let clock = get_atomic_clock_realtime();
        let account_id = self.core.account_id;
        let ib_account = self.ib_account;
        let request_timeout_secs = self.config.request_timeout;

        let provider = Arc::clone(&self.instrument_provider);

        let future = async move {
            if let Err(e) = Self::handle_cancel_all_orders_async(
                &client_clone,
                &orders,
                &exec_sender,
                clock.get_time_ns(),
                account_id,
                ib_account,
                request_timeout_secs,
                orders_to_cancel,
                &provider,
                cmd.order_side,
                cancel_all_command_id,
            )
            .await
            {
                tracing::error!("Error canceling all orders: {e}");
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
                tracing::warn!("Cannot track external IB order {client_order_id}: {e}");
                return;
            }
        };

        let order_selector = match IbOrderSelector::from_venue_order_id(&venue_order_id) {
            Ok(order_selector) => order_selector,
            Err(e) => {
                tracing::warn!("Cannot track external IB order {client_order_id}: {e}");
                return;
            }
        };

        let Some(client) = self.ib_client.as_ref() else {
            tracing::warn!(
                "Cannot track external IB order {client_order_id}: IB client not connected"
            );
            return;
        };

        let client = client.as_arc().clone();
        let orders = self.orders.clone();
        let ib_account = self.ib_account;
        let request_timeout_secs = self.config.request_timeout;

        let future = async move {
            let result = Self::resolve_ib_order_id(
                &client,
                order_selector,
                ib_account,
                request_timeout_secs,
            )
            .await
            .and_then(|ib_order_id| {
                Self::cache_recovered_order_tracking(ib_order_id, &order, &orders)
            });

            // A filled order awaiting its deferred fills is still open in the cache but no
            // longer listed by IB; cancels resolve `PERM-` IDs on demand either way
            if let Err(e) = result {
                tracing::debug!("Cannot track external IB order {client_order_id}: {e:#}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            tracing::warn!("Cannot track external IB order {client_order_id}: {e}");
        }
    }
}

const IB_SUPPORTED_ORDER_TYPES: &[OrderType] = &[
    OrderType::Market,
    OrderType::Limit,
    OrderType::StopMarket,
    OrderType::StopLimit,
    OrderType::MarketToLimit,
    OrderType::MarketIfTouched,
    OrderType::LimitIfTouched,
    OrderType::TrailingStopMarket,
    OrderType::TrailingStopLimit,
];

fn validate_order(order: &impl Order) -> Result<(), OrderDeniedReason> {
    let order_type = order.order_type();
    if !IB_SUPPORTED_ORDER_TYPES.contains(&order_type) {
        return Err(OrderDeniedReason::UnsupportedOrderType { order_type });
    }

    if order.is_reduce_only() {
        return Err(OrderDeniedReason::UnsupportedReduceOnly);
    }

    Ok(())
}

impl InteractiveBrokersExecutionClient {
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
                tracing::error!(
                    "IB account summary reports a balance in {}, but the configured \
                     `base_currency` is {base_currency}",
                    balance.currency,
                );
            }

            let ts_now = clock.get_time_ns();
            let state =
                factory.generate_account_state(balances, margins, true, ts_now, ts_now, info);

            if let Err(e) = exec_sender.send(ExecutionEvent::Account(state)) {
                tracing::warn!("Failed to send account state: {e}");
            }
        }
    }

    fn confirm_positions_stable(
        before: &[PositionStatusReport],
        after: &[PositionStatusReport],
    ) -> anyhow::Result<()> {
        let exposure = |reports: &[PositionStatusReport]| {
            reports
                .iter()
                .filter(|report| !report.signed_decimal_qty.is_zero())
                .map(|report| {
                    (
                        report.instrument_id,
                        (report.signed_decimal_qty, report.avg_px_open),
                    )
                })
                .collect::<AHashMap<_, _>>()
        };

        // Use the original snapshot so the refresh cannot absorb fills queued during startup
        anyhow::ensure!(
            exposure(before) == exposure(after),
            "IB positions changed while reconciling executions missing commission reports",
        );

        Ok(())
    }

    pub(super) fn assemble_mass_status(
        &self,
        ts_now: UnixNanos,
        start: Option<UnixNanos>,
        order_evidence: OrderEvidence,
        mut fill_evidence: FillEvidence,
        mut position_reports: Vec<PositionStatusReport>,
    ) -> anyhow::Result<ExecutionMassStatus> {
        let OrderEvidence {
            reports: mut order_reports,
            open_order_ids,
            skipped_completed_orders_in_window,
        } = order_evidence;
        let deferred_orders = fill_evidence.orders_missing_commission();
        if !deferred_orders.is_empty() {
            let positions_affected = Self::deferred_order_instruments(
                &order_reports,
                &open_order_ids,
                &deferred_orders,
            )?;
            let reported_instruments: AHashSet<InstrumentId> = position_reports
                .iter()
                .map(|report| report.instrument_id)
                .collect();
            let context =
                IbReportContext::new(self.instrument_provider.clone(), self.core.account_id);

            // PositionMultiEnd confirms coverage, including contracts omitted because they are flat
            for &instrument_id in positions_affected.difference(&reported_instruments) {
                if self
                    .instrument_provider
                    .has_position_report_coverage(instrument_id)
                {
                    let report = context.flat_position_report(instrument_id, ts_now);
                    position_reports.push(report);
                }
            }

            tracing::warn!(
                orders = ?deferred_orders,
                "Deferring IB orders with executions missing commission reports",
            );
            order_reports.retain(|report| !deferred_orders.contains(&report.venue_order_id));
            fill_evidence
                .reports
                .retain(|report| !deferred_orders.contains(&report.venue_order_id));
        }

        tracing::info!(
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
        // cannot be claimed complete. Deferred orders and skipped completed orders
        // inside the lookback also make it incomplete.
        mass_status.set_report_window(
            start,
            start.is_some()
                && fill_evidence.missing_commissions.is_empty()
                && !skipped_completed_orders_in_window,
        );

        parse::fill_missing_avg_px(&mut order_reports, &fill_evidence.reports);
        parse::fill_position_avg_px_from_fills(
            &mut position_reports,
            &fill_evidence,
            &self.instrument_provider,
        );
        let fill_reports = fill_evidence.reports;
        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        Ok(mass_status)
    }

    fn deferred_order_instruments(
        order_reports: &[OrderStatusReport],
        open_order_ids: &AHashSet<VenueOrderId>,
        deferred_orders: &AHashSet<VenueOrderId>,
    ) -> anyhow::Result<AHashSet<InstrumentId>> {
        let mut instruments = AHashSet::new();

        for venue_order_id in deferred_orders {
            anyhow::ensure!(
                !open_order_ids.contains(venue_order_id),
                "Cannot reconcile working IB order {venue_order_id} with a missing commission report",
            );

            let report = order_reports
                .iter()
                .find(|report| report.venue_order_id == *venue_order_id)
                .with_context(|| format!(
                    "Cannot confirm IB order {venue_order_id} with a missing commission report is terminal",
                ))?;

            anyhow::ensure!(
                report.order_status.is_closed(),
                "Cannot reconcile working IB order {venue_order_id} with a missing commission report",
            );

            if let Ok(legs) = parse_spread_instrument_id_to_legs(&report.instrument_id) {
                instruments.extend(legs.into_iter().map(|(instrument_id, _)| instrument_id));
            } else {
                instruments.insert(report.instrument_id);
            }
        }

        Ok(instruments)
    }

    // Returns an error while disconnected, so the report hooks fall back to the inline path
    // that reports the same error.
    fn report_client(&self) -> anyhow::Result<IbReportClient> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;

        Ok(IbReportClient::new(
            client.as_arc().clone(),
            IbReportContext::new(Arc::clone(&self.instrument_provider), self.core.account_id),
            self.ib_account,
            Duration::from_secs(self.config.request_timeout),
        ))
    }

    pub(super) fn execution_filter(ib_account: Ustr, start: Option<UnixNanos>) -> ExecutionFilter {
        let time = start.map_or_else(String::new, |start| {
            start
                .to_datetime_utc()
                .strftime("%Y%m%d-%H:%M:%S")
                .to_string()
        });

        ExecutionFilter {
            client_id: None,
            account_code: ib_account.to_string(),
            time,
            symbol: String::new(),
            security_type: String::new(),
            exchange: String::new(),
            side: None,
            last_n_days: 0,
            specific_dates: Vec::new(),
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
            (order.instrument_id == cmd.instrument_id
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
        tracing::warn!("{reason}");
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

    #[allow(clippy::too_many_arguments)] // Event construction preserves the query context.
    fn send_inferred_order_canceled(
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        ts_init: UnixNanos,
        exec_sender: &EventSender<ExecutionEvent>,
        context: &str,
        causation_id: Option<UUID4>,
    ) {
        let event = OrderCanceled::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(venue_order_id),
            Some(account_id),
            None,
            causation_id,
        );

        if exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Canceled(event)))
            .is_err()
        {
            tracing::error!("query_order: failed to send inferred order canceled event");
        } else {
            tracing::debug!(
                "query_order: inferred cancel for {} ({})",
                client_order_id,
                context
            );
        }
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

    /// Handles a cancel order asynchronously.
    ///
    /// # Errors
    ///
    /// Returns an error if order resolution or identity caching fails.
    #[allow(
        clippy::too_many_arguments,
        reason = "cancel routing requires the request, target order, venue client, and event context"
    )]
    async fn handle_cancel_order_async(
        cmd: &CancelOrder,
        target_order: &OrderAny,
        client: &Arc<Client>,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
        ib_account: Ustr,
        request_timeout_secs: u64,
    ) -> anyhow::Result<()> {
        if orders.lock()?.groups.contains_key(&cmd.client_order_id) {
            let result = Self::cancel_incarnation_group(
                cmd.client_order_id,
                client,
                orders,
                instrument_provider,
                exec_sender,
                ts_init,
                account_id,
                ib_account,
                request_timeout_secs,
                None,
                target_order.is_pending_cancel(),
                Some(cmd.command_id),
            )
            .await;

            return match result {
                Ok(()) => Ok(()),
                Err(CommandFailure::NotSent(reason)) => Self::send_order_cancel_denied(
                    Some(target_order),
                    cmd,
                    &reason,
                    exec_sender,
                    ts_init,
                    account_id,
                ),
                Err(CommandFailure::VenueRejected(reason)) => Self::send_order_cancel_rejected(
                    target_order,
                    cmd.command_id,
                    &reason,
                    exec_sender,
                    ts_init,
                    account_id,
                ),
                Err(CommandFailure::Ambiguous(reason)) => {
                    tracing::warn!("Grouped cancel remains unresolved: {reason}");
                    Ok(())
                }
            };
        }

        let route = async {
            let order_selector = if let Some(venue_order_id) = &cmd.venue_order_id {
                IbOrderSelector::from_venue_order_id(venue_order_id)?
            } else {
                let state = orders.lock()?;
                IbOrderSelector::OrderId(
                    *state
                        .order_id_map
                        .get(&cmd.client_order_id)
                        .context("No IB order ID mapping found for client order ID")?,
                )
            };

            let ib_order_id =
                Self::resolve_ib_order_id(client, order_selector, ib_account, request_timeout_secs)
                    .await?;
            Self::cache_recovered_order_tracking(ib_order_id, target_order, orders)?;
            Ok::<_, anyhow::Error>((order_selector, ib_order_id))
        }
        .await;

        let (order_selector, ib_order_id) = match route {
            Ok(route) => route,
            Err(e) => {
                return Self::send_order_cancel_denied(
                    Some(target_order),
                    cmd,
                    &format!("Failed to resolve cancel route: {e:#}"),
                    exec_sender,
                    ts_init,
                    account_id,
                );
            }
        };

        let venue_order_id = target_order
            .venue_order_id()
            .unwrap_or_else(|| VenueOrderId::from(ib_order_id.to_string()));

        let timeout_dur = Duration::from_secs(request_timeout_secs);

        let send_error =
            match tokio::time::timeout(timeout_dur, client.cancel_order(ib_order_id, "")).await {
                Ok(Ok(_subscription)) => None,
                Ok(Err(e)) => match Self::classify_order_submit_error(&e) {
                    CommandFailure::NotSent(reason) => {
                        return Self::send_order_cancel_denied(
                            Some(target_order),
                            cmd,
                            &reason,
                            exec_sender,
                            ts_init,
                            account_id,
                        );
                    }
                    CommandFailure::VenueRejected(reason) => {
                        return Self::send_order_cancel_rejected(
                            target_order,
                            cmd.command_id,
                            &reason,
                            exec_sender,
                            ts_init,
                            account_id,
                        );
                    }
                    CommandFailure::Ambiguous(reason) => Some(reason),
                },
                Err(_) => Some(format!(
                    "cancel request timed out after {request_timeout_secs} seconds"
                )),
            };

        if let Some(send_error) = send_error {
            tracing::warn!(
                "Cancel outcome is unknown after attempting to send order {} to IB: {}; querying venue state",
                cmd.client_order_id,
                send_error
            );
            return Self::resolve_ambiguous_cancel(
                target_order,
                client,
                order_selector,
                account_id,
                ib_account,
                request_timeout_secs,
                &send_error,
                exec_sender,
                ts_init,
            )
            .await;
        }

        // IB's terminal status can evict an order while its execution details still wait for
        // the commission report, so a cancel sent in that gap has no pending state to record
        if orders.lock()?.terminal_orders.contains_key(&ib_order_id) {
            tracing::debug!(
                "Cancel request for order {} was sent after IB reported it terminal",
                cmd.client_order_id
            );
            return Ok(());
        }

        // A strategy cancel already published PENDING_CANCEL, so only the tracking records it
        let result = if target_order.is_pending_cancel() {
            Self::track_pending_cancel(cmd.client_order_id, orders, Some(cmd.command_id))
                .map(|_| ())
        } else {
            Self::emit_order_pending_cancel(
                ib_order_id,
                cmd.client_order_id,
                venue_order_id,
                orders,
                exec_sender,
                ts_init,
                account_id,
                Some(cmd.command_id),
            )
        };

        if let Err(e) = result {
            tracing::error!(
                "Cancel request for order {} was sent, but OrderPendingCancel emission failed: {e}",
                cmd.client_order_id
            );
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // Resolution needs the original cancel context.
    async fn resolve_ambiguous_cancel(
        target_order: &OrderAny,
        client: &Arc<Client>,
        order_selector: IbOrderSelector,
        account_id: AccountId,
        ib_account: Ustr,
        request_timeout_secs: u64,
        send_error: &str,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let timeout_dur = Duration::from_secs(request_timeout_secs);

        let remains_open = tokio::time::timeout(timeout_dur, async {
            let mut subscription = client.all_open_orders().await?.filter_data();
            while let Some(result) = subscription.next().await {
                let Orders::OrderData(data) = result? else {
                    continue;
                };

                if !data.order.account.is_empty() && data.order.account != ib_account {
                    continue;
                }

                if order_selector.matches(data.order_id, data.order.perm_id) {
                    return Ok::<bool, ibapi::Error>(true);
                }
            }

            Ok(false)
        })
        .await
        .context("Timed out querying open orders after ambiguous cancel")??;

        if remains_open {
            tracing::warn!(
                "Cancel outcome remains unresolved after transport error; order {} remains open at IB: {send_error}",
                target_order.client_order_id()
            );
            return Ok(());
        }

        let completed_status = tokio::time::timeout(timeout_dur, async {
            let mut subscription = client.completed_orders(false).await?.filter_data();
            while let Some(result) = subscription.next().await {
                let Orders::OrderData(data) = result? else {
                    continue;
                };

                if !data.order.account.is_empty() && data.order.account != ib_account {
                    continue;
                }

                let matches_order = order_selector.matches(data.order_id, data.order.perm_id);
                if matches_order {
                    return Ok::<Option<OrderStatusKind>, ibapi::Error>(Some(
                        data.order_state.status,
                    ));
                }
            }

            Ok(None)
        })
        .await
        .context("Timed out querying completed orders after ambiguous cancel")??;

        if completed_status.as_ref().is_some_and(|status| {
            matches!(
                status,
                OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled
            )
        }) {
            let event = OrderCanceled::new(
                target_order.trader_id(),
                target_order.strategy_id(),
                target_order.instrument_id(),
                target_order.client_order_id(),
                UUID4::new(),
                ts_init,
                ts_init,
                false,
                Some(order_selector.venue_order_id()),
                Some(account_id),
                None,
                None,
            );
            exec_sender
                .send(ExecutionEvent::Order(OrderEventAny::Canceled(event)))
                .map_err(|e| {
                    anyhow::anyhow!("Failed to send resolved order canceled event: {e}")
                })?;

            return Ok(());
        }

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

        tracing::warn!("{reason}");
        Ok(())
    }

    pub(super) async fn resolve_ib_order_id(
        client: &Arc<Client>,
        order_selector: IbOrderSelector,
        ib_account: Ustr,
        request_timeout_secs: u64,
    ) -> anyhow::Result<i32> {
        let target_perm_id = match order_selector {
            IbOrderSelector::OrderId(order_id) => return Ok(order_id),
            IbOrderSelector::PermId(perm_id) => perm_id,
        };

        let timeout_dur = Duration::from_secs(request_timeout_secs);
        tokio::time::timeout(timeout_dur, async {
            let mut subscription = client.all_open_orders().await?.filter_data();
            let mut routes = AHashMap::<(i32, i32), AHashSet<i64>>::new();
            let mut target_routes = AHashSet::new();

            while let Some(result) = subscription.next().await {
                let Orders::OrderData(data) = result? else { continue; };
                if data.order.account != ib_account || !Self::is_active_open_order(&data.order) { continue; }
                let route = (data.order.client_id, data.order_id);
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

    pub(super) fn is_definitive_order_submit_error(error: &ibapi::Error) -> bool {
        matches!(
            error,
            ibapi::Error::InvalidArgument(_) | ibapi::Error::ServerVersion(_, _, _)
        )
    }

    pub(super) fn classify_order_submit_error(error: &ibapi::Error) -> CommandFailure {
        let reason = error.to_string();
        if Self::is_definitive_order_submit_error(error) {
            CommandFailure::not_sent(reason)
        } else if matches!(
            error,
            ibapi::Error::Notice(notice)
                if notice.category() == ibapi::NoticeCategory::OrderRejection
        ) {
            CommandFailure::venue_rejected(reason)
        } else {
            CommandFailure::ambiguous(reason)
        }
    }

    #[allow(clippy::too_many_arguments)] // Cancel-all routing preserves the command context.
    async fn handle_cancel_all_orders_async(
        client: &Arc<Client>,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
        ib_account: Ustr,
        request_timeout_secs: u64,
        orders_to_cancel: Vec<(ClientOrderId, Option<VenueOrderId>)>,
        provider: &Arc<InteractiveBrokersInstrumentProvider>,
        order_side: Option<OrderSide>,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        let mut handled = AHashSet::new();
        let mut individual = Vec::new();

        for (id, venue_id) in orders_to_cancel {
            let parent = orders.lock()?.group_for_client(id);
            if let Some(parent) = parent {
                if handled.insert(parent) {
                    Self::cancel_incarnation_group(
                        parent,
                        client,
                        orders,
                        provider,
                        exec_sender,
                        ts_init,
                        account_id,
                        ib_account,
                        request_timeout_secs,
                        order_side,
                        false,
                        Some(command_id),
                    )
                    .await
                    .map_err(|failure| anyhow::anyhow!("Grouped cancel-all failed: {failure:?}"))?;
                }
            } else {
                individual.push((id, venue_id));
            }
        }

        let orders_to_cancel = individual;

        // Get all IB order selectors first, then drop the guard before awaiting
        let order_selectors: Vec<(ClientOrderId, IbOrderSelector, Option<VenueOrderId>)> = {
            let state = orders.lock()?;
            orders_to_cancel
                .into_iter()
                .filter_map(|(client_order_id, venue_order_id)| {
                    match state.cancel_selector(client_order_id, venue_order_id.as_ref()) {
                        Ok(Some(order_selector)) => {
                            Some((client_order_id, order_selector, venue_order_id))
                        }
                        Ok(None) => None,
                        Err(e) => {
                            tracing::error!(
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
            let ib_order_id = match Self::resolve_ib_order_id(
                client,
                order_selector,
                ib_account,
                request_timeout_secs,
            )
            .await
            {
                Ok(ib_order_id) => ib_order_id,
                Err(e) => {
                    tracing::error!("Failed resolve cancel-all order {client_order_id}: {e}");
                    continue;
                }
            };

            let venue_order_id =
                venue_order_id.unwrap_or_else(|| VenueOrderId::from(ib_order_id.to_string()));

            if let Err(e) = client.cancel_order(ib_order_id, "").await {
                tracing::warn!(
                    "Failed to cancel order {} (IB order ID: {}): {e}",
                    client_order_id,
                    ib_order_id
                );
            } else {
                if let Err(e) = Self::emit_order_pending_cancel(
                    ib_order_id,
                    client_order_id,
                    venue_order_id,
                    orders,
                    exec_sender,
                    ts_init,
                    account_id,
                    Some(command_id),
                ) {
                    tracing::error!(
                        "Failed to emit pending cancel for order {} (IB order ID: {}): {e}",
                        client_order_id,
                        ib_order_id
                    );
                }

                tracing::debug!(
                    "Canceled order {} (IB order ID: {})",
                    client_order_id,
                    ib_order_id
                );
            }
        }

        tracing::debug!("Finished canceling all orders");

        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // Pending cancel emission preserves command correlation.
    pub(super) fn emit_order_pending_cancel(
        _order_id: i32,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let Some((trader_id, strategy_id, instrument_id)) =
            Self::track_pending_cancel(client_order_id, orders, causation_id)?
        else {
            return Ok(());
        };

        let event = OrderPendingCancel::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            Some(account_id),
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(venue_order_id),
            causation_id,
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::PendingCancel(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order pending cancel event: {e}"))?;

        Ok(())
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
        Ok(Some((
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
        )))
    }
}
