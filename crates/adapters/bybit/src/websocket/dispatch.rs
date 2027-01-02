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

//! WebSocket message dispatch for the Bybit execution client.
//!
//! Routes incoming [`BybitWsMessage`] variants to the appropriate parsing and
//! event emission paths. Tracked orders (submitted through this client) produce
//! proper order events; untracked orders fall back to execution reports for
//! downstream reconciliation.

use std::{
    collections::VecDeque,
    hash::Hash,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use arc_swap::ArcSwapOption;
use dashmap::{DashMap, DashSet, mapref::entry::Entry};
use indexmap::IndexMap;
use nautilus_common::messages::execution::ModifyOrder;
use nautilus_core::{UUID4, UnixNanos, time::AtomicTime};
use nautilus_live::ExecutionEventEmitter;
use nautilus_model::{
    enums::{LiquiditySide, OrderSide, OrderStatus, OrderType},
    events::{
        OrderAccepted, OrderCanceled, OrderEventAny, OrderFilled, OrderTriggered, OrderUpdated,
    },
    fees::MakerTakerFeeRates,
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny, STOP_ORDER_TYPES, TRIGGERABLE_ORDER_TYPES},
    reports::{FillReport, OrderStatusReport},
    types::{Money, Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use super::{
    messages::{
        BybitWsAccountExecution, BybitWsAccountExecutionFast, BybitWsAccountOrder, BybitWsMessage,
        BybitWsOrderResponse,
    },
    parse::{
        parse_millis_i64, parse_ws_account_state, parse_ws_fill_report_fast,
        parse_ws_position_status_report,
    },
};
use crate::{
    common::{
        enums::{
            BybitExecType, BybitOrderStatus, BybitOrderType, BybitProductType, BybitStopOrderType,
        },
        parse::{
            bybit_rejection_due_post_only, extract_raw_symbol, get_currency, is_price_unset,
            make_bybit_symbol, parse_instrument_price, parse_millis_timestamp,
            parse_quantity_with_precision, spot_cancel_after_trigger,
        },
    },
    http::{error::is_bybit_ambiguous_order_error_code, models::BybitFeeRate},
    repay::RepayRequest,
};

const DEDUP_CAPACITY: usize = 10_000;

const BYBIT_OP_ORDER_CREATE: &str = "order.create";
const BYBIT_OP_ORDER_AMEND: &str = "order.amend";
const BYBIT_OP_ORDER_CANCEL: &str = "order.cancel";
const BYBIT_OP_ORDER_CREATE_BATCH: &str = "order.create-batch";
const BYBIT_OP_ORDER_AMEND_BATCH: &str = "order.amend-batch";
const BYBIT_OP_ORDER_CANCEL_BATCH: &str = "order.cancel-batch";
const BYBIT_WS_UNSUPPORTED_OPERATION_OR_CATEGORY: i64 = 10_404;

/// Order identity context stored at submission time, used by the WS dispatch
/// task to produce proper order events without Cache access.
#[derive(Clone, Debug)]
pub struct OrderIdentity {
    pub instrument_id: InstrumentId,
    pub strategy_id: StrategyId,
    pub order_side: OrderSide,
    pub order_type: OrderType,
    pub venue_position_id: Option<PositionId>,
}

/// Tracks which type of WS request is pending for a given `req_id`.
#[derive(Clone, Copy, Debug)]
pub enum PendingOperation {
    Place,
    Cancel,
    Amend,
}

/// Correlates WS requests to orders, command IDs, and option amendment owners.
pub type PendingRequestData = (
    Vec<ClientOrderId>,
    Vec<Option<VenueOrderId>>,
    PendingOperation,
    Vec<Option<UUID4>>,
    Option<(InstrumentId, Vec<StrategyId>)>,
);

#[derive(Debug, Default)]
pub(crate) struct PendingAmendRequests {
    requests: AHashMap<Arc<str>, PendingAmendRequest>,
    requests_by_order: AHashMap<ClientOrderId, AHashSet<Arc<str>>>,
}

impl PendingAmendRequests {
    pub(crate) fn insert(&mut self, request_id: &str, request: PendingAmendRequest) {
        let request_id: Arc<str> = Arc::from(request_id);

        for order in &request.orders {
            self.requests_by_order
                .entry(order.client_order_id)
                .or_default()
                .insert(Arc::clone(&request_id));
        }

        self.requests.insert(request_id, request);
    }

    pub(crate) fn remove(&mut self, request_id: &str) -> Option<PendingAmendRequest> {
        let request = self.requests.remove(request_id)?;
        for order in &request.orders {
            if let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.requests_by_order.entry(order.client_order_id)
            {
                entry.get_mut().remove(request_id);

                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }

        Some(request)
    }

    pub(crate) fn remove_batch(&mut self, request_ids: &[String]) {
        for request_id in request_ids {
            self.remove(request_id);
        }
    }

    fn update_orders(
        &mut self,
        client_order_id: ClientOrderId,
        mut update: impl FnMut(&mut PendingAmendOrder),
    ) {
        let Some(request_ids) = self.requests_by_order.get(&client_order_id) else {
            return;
        };

        for request_id in request_ids {
            let request = self
                .requests
                .get_mut(request_id)
                .expect("indexed amend request");

            for order in &mut request.orders {
                if order.client_order_id == client_order_id {
                    update(order);
                }
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct PendingAmendRequest {
    pub(crate) orders: Vec<PendingAmendOrder>,
    pub(crate) batch: bool,
    pub(crate) option_price_claimed: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingAmendOrder {
    pub(crate) client_order_id: ClientOrderId,
    pub(crate) venue_order_id: Option<VenueOrderId>,
    instrument_id: InstrumentId,
    pub(crate) strategy_id: StrategyId,
    pub(crate) command_id: UUID4,
    owner_strategy_id: Option<StrategyId>,
    bound_venue_order_id: Option<VenueOrderId>,
    refusal_retired: bool,
}

impl PendingAmendOrder {
    pub(crate) fn new(
        command: &ModifyOrder,
        owner_strategy_id: Option<StrategyId>,
        bound_venue_order_id: Option<VenueOrderId>,
    ) -> Self {
        Self {
            client_order_id: command.client_order_id,
            venue_order_id: command.venue_order_id,
            instrument_id: command.instrument_id,
            strategy_id: command.strategy_id,
            command_id: command.command_id,
            owner_strategy_id,
            bound_venue_order_id,
            refusal_retired: false,
        }
    }

    fn expected_venue_order_id(&self, observed: Option<VenueOrderId>) -> Option<VenueOrderId> {
        self.bound_venue_order_id
            .or(observed)
            .or(self.venue_order_id)
    }
}

/// Detects amendments to quantity, price, or trigger price when the order status stays the same.
///
/// The submission seed has no venue timestamp. Each supplied field advances its own Bybit
/// `updatedTime`. Equal timestamps apply in arrival order. Once a dated update arrives,
/// the adapter ignores undated updates.
#[derive(Clone, Debug, Default)]
pub struct OrderStateSnapshot {
    pub quantity: Quantity,
    pub price: Option<Price>,
    pub trigger_price: Option<Price>,
    pub ts_price: Option<UnixNanos>,
    pub ts_trigger_price: Option<UnixNanos>,
    pub ts_venue: Option<UnixNanos>,
}

impl OrderStateSnapshot {
    pub(crate) fn new(
        quantity: Quantity,
        price: Option<Price>,
        trigger_price: Option<Price>,
        ts_venue: Option<UnixNanos>,
    ) -> Self {
        Self {
            quantity,
            price,
            trigger_price,
            ts_price: price.and(ts_venue),
            ts_trigger_price: trigger_price.and(ts_venue),
            ts_venue,
        }
    }

    pub(crate) fn quantity_matches_report_status(&self, report: &OrderStatusReport) -> bool {
        match report.order_status {
            OrderStatus::Filled => self.quantity == report.filled_qty,
            OrderStatus::PartiallyFilled => self.quantity > report.filled_qty,
            _ => self.quantity >= report.filled_qty,
        }
    }

    pub(crate) fn matches_terms(&self, other: &Self) -> bool {
        self.quantity == other.quantity
            && self.price == other.price
            && self.trigger_price == other.trigger_price
    }

    pub(crate) fn merge_timestamps(&mut self, other: &Self) {
        self.ts_venue = self.ts_venue.max(other.ts_venue);
        self.ts_price = self.ts_price.max(other.ts_price);
        self.ts_trigger_price = self.ts_trigger_price.max(other.ts_trigger_price);
    }

    pub(crate) fn discard_older_report_terms(&self, report: &mut OrderStatusReport) {
        let mut snapshot = Self::new(
            report.quantity,
            report.price,
            report.trigger_price,
            Some(report.ts_last),
        );
        snapshot.discard_older_terms(self);

        if snapshot.quantity_matches_report_status(report) {
            report.quantity = snapshot.quantity;
        }
        report.price = snapshot.price;
        report.trigger_price = snapshot.trigger_price;
    }

    fn discard_older_terms(&mut self, previous: &Self) {
        if self.ts_venue < previous.ts_venue {
            self.quantity = previous.quantity;
        }

        if self.ts_venue < previous.ts_price {
            self.price = None;
        }

        if self.ts_venue < previous.ts_trigger_price {
            self.trigger_price = None;
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SpotRepayFill {
    quantity: Quantity,
    base_fee: Decimal,
}

#[derive(Debug)]
enum QuoteMarketFill {
    Standard(OrderFilled, bool),
    Fast(FillReport),
    Rest(FillReport),
}

#[derive(Debug)]
struct QuoteMarketFills {
    quote_qty: Quantity,
    pending: Vec<QuoteMarketFill>,
    trade_ids: AHashSet<TradeId>,
    filled_qty: Quantity,
    terminal_qty: Option<Quantity>,
    repay_pending: bool,
}

#[derive(Debug)]
struct RecentIds<T: Eq + Hash> {
    ids: DashSet<T>,
    order: Mutex<VecDeque<T>>,
}

impl<T: Eq + Hash> Default for RecentIds<T> {
    fn default() -> Self {
        Self {
            ids: DashSet::default(),
            order: Mutex::new(VecDeque::new()),
        }
    }
}

impl<T: Copy + Eq + Hash> RecentIds<T> {
    fn insert(&self, id: T) -> bool {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());

        if self.ids.contains(&id) {
            return false;
        }

        if order.len() == DEDUP_CAPACITY
            && let Some(oldest) = order.pop_front()
        {
            self.ids.remove(&oldest);
        }

        order.push_back(id);
        self.ids.insert(id)
    }

    fn contains(&self, id: &T) -> bool {
        self.ids.contains(id)
    }

    fn remove(&self, id: T) {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        self.ids.remove(&id);
        order.retain(|existing| *existing != id);
    }
}

#[derive(Debug)]
pub struct WsDispatchState {
    pub fast_execution: bool,
    order_lifecycle: parking_lot::Mutex<()>,
    pub order_identities: DashMap<ClientOrderId, OrderIdentity>,
    pub order_venue_ids: DashMap<ClientOrderId, VenueOrderId>,
    pub venue_order_ids: DashMap<VenueOrderId, ClientOrderId>,
    pub fee_rates: DashMap<InstrumentId, MakerTakerFeeRates>,
    pub pending_requests: DashMap<String, PendingRequestData>,
    pub(crate) pending_amend_requests: parking_lot::Mutex<PendingAmendRequests>,
    pub order_snapshots: DashMap<ClientOrderId, OrderStateSnapshot>,
    pub emitted_accepted: DashSet<ClientOrderId>,
    pub triggered_orders: DashSet<ClientOrderId>,
    pub filled_orders: DashSet<ClientOrderId>,
    execution_ids: RecentIds<TradeId>,
    // Base-quantity Spot fills only; two orders can report the same trade ID
    order_execution_ids: RecentIds<(VenueOrderId, TradeId)>,
    fast_filled_quantities: DashMap<ClientOrderId, Quantity>,
    pub terminal_order_quantities: DashMap<ClientOrderId, Quantity>,
    terminal_order_ids: RecentIds<ClientOrderId>,
    untracked_order_ids: RecentIds<VenueOrderId>,
    pending_fast_executions: DashMap<VenueOrderId, Vec<BybitWsAccountExecutionFast>>,
    quote_market_fills: DashMap<ClientOrderId, QuoteMarketFills>,
    spot_repay_fills: DashMap<ClientOrderId, SpotRepayFill>,
    repay_tx: ArcSwapOption<tokio::sync::mpsc::UnboundedSender<RepayRequest>>,
    clearing: AtomicBool,
}

impl Default for WsDispatchState {
    fn default() -> Self {
        Self {
            fast_execution: false,
            order_lifecycle: parking_lot::Mutex::new(()),
            order_identities: DashMap::new(),
            order_venue_ids: DashMap::new(),
            venue_order_ids: DashMap::new(),
            fee_rates: DashMap::new(),
            pending_requests: DashMap::new(),
            pending_amend_requests: parking_lot::Mutex::default(),
            order_snapshots: DashMap::new(),
            emitted_accepted: DashSet::default(),
            triggered_orders: DashSet::default(),
            filled_orders: DashSet::default(),
            execution_ids: RecentIds::default(),
            order_execution_ids: RecentIds::default(),
            fast_filled_quantities: DashMap::new(),
            terminal_order_quantities: DashMap::new(),
            terminal_order_ids: RecentIds::default(),
            untracked_order_ids: RecentIds::default(),
            pending_fast_executions: DashMap::new(),
            quote_market_fills: DashMap::new(),
            spot_repay_fills: DashMap::new(),
            repay_tx: ArcSwapOption::empty(),
            clearing: AtomicBool::new(false),
        }
    }
}

impl WsDispatchState {
    pub(crate) fn new(fast_execution: bool) -> Self {
        Self {
            fast_execution,
            ..Default::default()
        }
    }

    pub(crate) fn lock_order_lifecycle(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.order_lifecycle.lock()
    }

    pub(crate) fn retire_amend_refusals(&self, client_order_id: ClientOrderId) {
        self.pending_amend_requests
            .lock()
            .update_orders(client_order_id, |order| order.refusal_retired = true);
    }

    pub(crate) fn order_was_terminal(&self, client_order_id: ClientOrderId) -> bool {
        self.terminal_order_ids.contains(&client_order_id)
    }

    pub(crate) fn order_binding(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> (Option<VenueOrderId>, Option<ClientOrderId>) {
        (
            self.order_venue_ids.get(&client_order_id).map(|id| *id),
            self.venue_order_ids.get(&venue_order_id).map(|id| *id),
        )
    }

    pub(crate) fn validate_report_binding(
        &self,
        report: &OrderStatusReport,
    ) -> anyhow::Result<bool> {
        let Some(client_order_id) = report.client_order_id else {
            return Ok(false);
        };

        self.validate_order_binding(client_order_id, report.venue_order_id)
    }

    fn validate_order_binding(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> anyhow::Result<bool> {
        let (venue_id, client_id) = self.order_binding(client_order_id, venue_order_id);
        anyhow::ensure!(
            venue_id.is_none_or(|id| id == venue_order_id)
                && client_id.is_none_or(|id| id == client_order_id),
            "Bybit Spot order {venue_order_id} no longer matches its tracked identity",
        );
        Ok(venue_id.is_some() && client_id.is_some())
    }

    pub(crate) fn cleanup_rejected_order(&self, client_order_id: ClientOrderId) {
        let _guard = self.lock_order_lifecycle();
        self.retire_amend_refusals(client_order_id);
        cleanup_terminal(client_order_id, self);
    }

    pub(crate) fn seed_order_snapshot(&self, order: &OrderAny) {
        self.order_snapshots.insert(
            order.client_order_id(),
            OrderStateSnapshot::new(order.quantity(), order.price(), order.trigger_price(), None),
        );
    }

    pub(crate) fn seed_restored_order_snapshot(&self, order: &OrderAny, ts_last: UnixNanos) {
        self.order_snapshots
            .entry(order.client_order_id())
            .or_insert_with(|| {
                OrderStateSnapshot::new(
                    order.quantity(),
                    order.price(),
                    order.trigger_price(),
                    Some(ts_last),
                )
            });
    }

    pub(crate) fn seed_reconciled_order_snapshot(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        cached_amendment: Option<&OrderStateSnapshot>,
    ) {
        self.order_snapshots
            .entry(order.client_order_id())
            .or_insert_with(|| {
                let reported = OrderStateSnapshot::new(
                    report.quantity,
                    report.price,
                    report.trigger_price,
                    Some(report.ts_last),
                );
                let Some(amendment) = cached_amendment else {
                    return reported;
                };

                let mut snapshot = amendment.clone();
                if snapshot.matches_terms(&reported) {
                    snapshot.merge_timestamps(&reported);
                }
                snapshot
            });
    }

    pub(crate) fn discard_older_report_terms(
        &self,
        report: &mut OrderStatusReport,
    ) -> anyhow::Result<bool> {
        let _guard = self.lock_order_lifecycle();
        let bound = self.validate_report_binding(report)?;
        if bound
            && let Some(client_order_id) = report.client_order_id
            && let Some(previous) = self.order_snapshots.get(&client_order_id)
            && previous.ts_venue.is_some()
        {
            if report.order_status.is_closed() {
                return Ok(true);
            }

            previous.discard_older_report_terms(report);
            return Ok(true);
        }

        Ok(false)
    }

    pub(crate) fn order_snapshot(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> anyhow::Result<Option<OrderStateSnapshot>> {
        let _guard = self.lock_order_lifecycle();

        if !self.validate_order_binding(client_order_id, venue_order_id)? {
            return Ok(None);
        }

        Ok(self
            .order_snapshots
            .get(&client_order_id)
            .map(|snapshot| snapshot.value().clone()))
    }

    pub(crate) fn observe_reconciled_spot_stop(
        &self,
        event: &OrderEventAny,
        bound_venue: Option<VenueOrderId>,
    ) {
        let cid = event.client_order_id();
        let _guard = self.lock_order_lifecycle();

        let Some(identity) = self.order_identities.get(&cid) else {
            return;
        };

        if identity.instrument_id != event.instrument_id()
            || identity.strategy_id != event.strategy_id()
        {
            return;
        }

        if let (OrderEventAny::Accepted(_), Some(venue_order_id)) = (event, bound_venue) {
            record_venue_order_id_if_consistent(cid, venue_order_id, self);
        }

        let triggerable = TRIGGERABLE_ORDER_TYPES.contains(&identity.order_type);
        match event {
            OrderEventAny::Accepted(_) if triggerable => self.insert_accepted(cid),
            OrderEventAny::Triggered(_) | OrderEventAny::Filled(_) if triggerable => {
                self.insert_accepted(cid);
                self.insert_triggered(cid);
            }
            OrderEventAny::Updated(updated)
                if triggerable
                    || (STOP_ORDER_TYPES.contains(&identity.order_type)
                        && updated.venue_order_id.is_some_and(|venue_id| {
                            self.order_binding(cid, venue_id) == (Some(venue_id), Some(cid))
                        })) =>
            {
                let mut snapshot = OrderStateSnapshot::new(
                    updated.quantity,
                    updated.price,
                    updated.trigger_price,
                    Some(updated.ts_event),
                );

                record_order_snapshot(&mut snapshot, cid, !triggerable, self);
            }
            _ => {}
        }
    }

    pub(crate) fn track_quote_market_order(&self, order: &OrderAny, product: BybitProductType) {
        if product == BybitProductType::Spot
            && order.order_type() == OrderType::Market
            && order.is_quote_quantity()
        {
            self.seed_quote_market_fills(order, order.quantity(), true);
        }
    }

    pub(crate) fn restore_quote_market_order(&self, order: &OrderAny, quote_qty: Quantity) {
        let _guard = self.lock_order_lifecycle();
        let cid = order.client_order_id();
        self.seed_quote_market_fills(order, quote_qty, false);
        if order.ts_accepted().is_some() {
            self.insert_accepted(cid);
        }

        self.order_identities.entry(cid).or_insert(OrderIdentity {
            instrument_id: order.instrument_id(),
            strategy_id: order.strategy_id(),
            order_side: order.order_side(),
            order_type: order.order_type(),
            venue_position_id: None,
        });

        if let Some(vid) = order.venue_order_id() {
            record_venue_order_id(cid, vid, self);
        }

        for &trade_id in order.trade_ids() {
            self.insert_execution(trade_id);
        }
    }

    fn seed_quote_market_fills(&self, order: &OrderAny, quote_qty: Quantity, repay_pending: bool) {
        self.quote_market_fills
            .entry(order.client_order_id())
            .or_insert_with(|| QuoteMarketFills {
                quote_qty,
                pending: Vec::new(),
                trade_ids: order.trade_ids().into_iter().copied().collect(),
                filled_qty: order.filled_qty(),
                terminal_qty: (!order.is_quote_quantity()).then(|| order.quantity()),
                repay_pending,
            });
    }

    pub(crate) fn tracks_quote_market_order(&self, report: &OrderStatusReport) -> bool {
        report
            .client_order_id
            .is_some_and(|id| self.quote_market_fills.contains_key(&id))
    }

    pub(crate) fn needs_quote_market_executions(&self, report: &OrderStatusReport) -> bool {
        report.order_status == OrderStatus::Filled
            && report
                .client_order_id
                .and_then(|id| self.quote_market_fills.get(&id))
                .is_some_and(|fills| fills.filled_qty < report.filled_qty)
    }

    fn evict_if_full<T: Eq + Hash>(&self, set: &DashSet<T>) {
        if set.len() >= DEDUP_CAPACITY
            && self
                .clearing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            set.clear();
            self.clearing.store(false, Ordering::Release);
        }
    }

    pub(crate) fn insert_accepted(&self, cid: ClientOrderId) {
        if self.emitted_accepted.contains(&cid) {
            return;
        }

        self.evict_if_full(&self.emitted_accepted);
        self.emitted_accepted.insert(cid);
    }

    fn insert_filled(&self, cid: ClientOrderId) {
        self.evict_if_full(&self.filled_orders);
        self.filled_orders.insert(cid);
    }

    fn insert_execution(&self, trade_id: TradeId) -> bool {
        self.execution_ids.insert(trade_id)
    }

    fn contains_execution(&self, venue_order_id: Ustr, trade_id: TradeId) -> bool {
        self.execution_ids.contains(&trade_id)
            || VenueOrderId::new_checked(venue_order_id)
                .is_ok_and(|id| self.order_execution_ids.contains(&(id, trade_id)))
    }

    fn remove_execution(&self, trade_id: TradeId) {
        self.execution_ids.remove(trade_id);
    }

    pub(crate) fn insert_triggered(&self, cid: ClientOrderId) -> bool {
        if self.triggered_orders.contains(&cid) {
            return false;
        }

        self.evict_if_full(&self.triggered_orders);
        self.triggered_orders.insert(cid)
    }

    pub(crate) fn set_repay_sender(&self, tx: tokio::sync::mpsc::UnboundedSender<RepayRequest>) {
        self.repay_tx.store(Some(Arc::new(tx)));
    }

    pub(crate) fn clear_repay_sender(&self) {
        self.repay_tx.store(None);
    }

    fn enqueue_repay(&self, req: RepayRequest) {
        if let Some(tx) = self.repay_tx.load_full()
            && let Err(e) = tx.send(req)
        {
            log::warn!("Failed to enqueue spot borrow repayment: {e}");
        }
    }
}

/// Dispatches a WebSocket message with cross-stream deduplication.
///
/// For orders with a tracked identity (submitted through this client), produces
/// proper order events (`OrderAccepted`, `OrderCanceled`, `OrderFilled`, etc.).
/// For untracked orders (external or pre-existing), falls back to execution
/// reports for downstream reconciliation.
pub fn dispatch_ws_message(
    message: &BybitWsMessage,
    account_id: AccountId,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    clock: &AtomicTime,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    // Keep REST terminal reconciliation from overtaking order updates or fills mid-batch
    match message {
        BybitWsMessage::AccountOrder(msg) => {
            let _guard = state.lock_order_lifecycle();
            let ts_init = clock.get_time_ns();

            for order in &msg.data {
                let symbol = make_bybit_symbol(order.symbol, order.category);
                let Some(instrument) = instruments.get(&symbol) else {
                    log::warn!("No instrument for order update: {symbol}");
                    continue;
                };

                dispatch_order_update(order, instrument, account_id, ts_init, state, emitter);
            }
        }
        BybitWsMessage::AccountExecution(msg) => {
            let _guard = state.lock_order_lifecycle();
            let ts_init = clock.get_time_ns();
            dispatch_execution_batch(&msg.data, instruments, account_id, ts_init, state, emitter);
        }
        BybitWsMessage::AccountExecutionFast(msg) => {
            let _guard = state.lock_order_lifecycle();
            let ts_init = clock.get_time_ns();

            for exec in &msg.data {
                let symbol = make_bybit_symbol(exec.symbol, exec.category);
                let Some(instrument) = instruments.get(&symbol) else {
                    log::warn!("No instrument for fast-execution update: {symbol}");
                    continue;
                };

                dispatch_execution_fill_fast(
                    exec, instrument, account_id, ts_init, true, state, emitter,
                );
            }
        }
        BybitWsMessage::AccountWallet(msg) => {
            let ts_init = clock.get_time_ns();
            let ts_event = parse_millis_i64(msg.creation_time, "wallet.creation_time")
                .unwrap_or_else(|e| {
                    log::warn!("Failed to parse wallet creation_time, using ts_init: {e}");
                    ts_init
                });

            for wallet in &msg.data {
                match parse_ws_account_state(wallet, account_id, ts_event, ts_init) {
                    Ok(state) => emitter.send_account_state(state),
                    Err(e) => log::error!("Failed to parse account state: {e}"),
                }
            }
        }
        BybitWsMessage::AccountPosition(msg) => {
            let ts_init = clock.get_time_ns();

            for position in &msg.data {
                let symbol = make_bybit_symbol(position.symbol, position.category);
                let Some(instrument) = instruments.get(&symbol) else {
                    log::warn!("No instrument for position update: {symbol}");
                    continue;
                };

                match parse_ws_position_status_report(position, account_id, instrument, ts_init) {
                    Ok(report) => emitter.send_position_report(report),
                    Err(e) => log::error!("Failed to parse position status report: {e}"),
                }
            }
        }
        BybitWsMessage::OrderNotSent { request_id, reason } => {
            let _guard = state.lock_order_lifecycle();
            dispatch_order_not_sent(request_id, reason, emitter, state, clock.get_time_ns());
        }
        BybitWsMessage::OrderResponse(resp) => {
            let _guard = state.lock_order_lifecycle();
            let ts_init = clock.get_time_ns();
            dispatch_trade_response(resp, emitter, state, ts_init);
        }
        BybitWsMessage::Error(e) => {
            log::warn!("WebSocket error: code={} message={}", e.code, e.message);
        }
        BybitWsMessage::Reconnected => {
            log::info!("WebSocket reconnected");
            flush_pending_fast_executions(
                instruments,
                account_id,
                clock.get_time_ns(),
                state,
                emitter,
            );
        }
        BybitWsMessage::Auth(_)
        | BybitWsMessage::Orderbook(_)
        | BybitWsMessage::Trade(_)
        | BybitWsMessage::Liquidation(_)
        | BybitWsMessage::Kline(_)
        | BybitWsMessage::TickerLinear(_)
        | BybitWsMessage::TickerOption(_) => {}
    }
}

pub(crate) fn cache_execution_fee_rates(
    state: &WsDispatchState,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    product_type: BybitProductType,
    fee_rates: Vec<BybitFeeRate>,
) -> usize {
    let mut parsed_rates = AHashMap::new();

    for fee_rate in fee_rates {
        let key = if product_type == BybitProductType::Option {
            fee_rate.base_coin
        } else {
            Some(fee_rate.symbol)
        };

        let Some(key) = key.filter(|key| !key.is_empty()) else {
            log::warn!(
                "Skipping execution fee rate with no symbol or base coin for {product_type:?}"
            );
            continue;
        };

        match parse_execution_fee_rate(&fee_rate) {
            Ok(rates) => {
                parsed_rates.insert(key, rates);
            }
            Err(e) => log::warn!("Skipping invalid execution fee rate for {key}: {e}"),
        }
    }

    let mut cached = 0;

    for instrument in instruments.values().filter(|instrument| {
        BybitProductType::from_suffix(instrument.id().symbol.as_str()) == Some(product_type)
    }) {
        let key = if product_type == BybitProductType::Option {
            instrument.base_currency().map(|currency| currency.code)
        } else {
            Some(Ustr::from(extract_raw_symbol(
                instrument.id().symbol.as_str(),
            )))
        };

        let Some(rates) = key.and_then(|key| parsed_rates.get(&key)) else {
            continue;
        };

        state.fee_rates.insert(instrument.id(), *rates);
        cached += 1;
    }

    cached
}

fn parse_execution_fee_rate(fee_rate: &BybitFeeRate) -> anyhow::Result<MakerTakerFeeRates> {
    let maker = fee_rate
        .maker_fee_rate
        .parse::<Decimal>()
        .with_context(|| format!("invalid makerFeeRate '{}'", fee_rate.maker_fee_rate))?;
    let taker = fee_rate
        .taker_fee_rate
        .parse::<Decimal>()
        .with_context(|| format!("invalid takerFeeRate '{}'", fee_rate.taker_fee_rate))?;
    Ok(MakerTakerFeeRates::new(maker, taker))
}

fn is_spot_limit_or_stop(order: &BybitWsAccountOrder) -> bool {
    order.category.is_spot()
        && (order.order_type == BybitOrderType::Limit
            || order.stop_order_type == BybitStopOrderType::Stop)
}

fn is_spot_terminal_replay(
    order: &BybitWsAccountOrder,
    client_order_id: Option<ClientOrderId>,
    state: &WsDispatchState,
) -> bool {
    is_spot_limit_or_stop(order)
        && client_order_id.is_some_and(|cid| state.order_was_terminal(cid))
        && matches!(
            order.order_status,
            BybitOrderStatus::New
                | BybitOrderStatus::Triggered
                | BybitOrderStatus::Rejected
                | BybitOrderStatus::Canceled
                | BybitOrderStatus::PartiallyFilledCanceled
                | BybitOrderStatus::Deactivated
        )
}

/// Dispatches a single order status update.
///
/// Tracked orders produce lifecycle events (`OrderAccepted`, `OrderTriggered`,
/// `OrderCanceled`, `OrderRejected`). Untracked orders fall back to
/// `OrderStatusReport` for reconciliation.
fn dispatch_order_update(
    order: &BybitWsAccountOrder,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let client_order_id = if order.order_link_id.is_empty() {
        None
    } else {
        Some(ClientOrderId::new(order.order_link_id))
    };

    if is_spot_terminal_replay(order, client_order_id, state) {
        return;
    }

    let identity = client_order_id
        .as_ref()
        .and_then(|cid| state.order_identities.get(cid).map(|r| r.clone()));
    let venue_order_id = VenueOrderId::new(order.order_id);

    let (Some(client_order_id), Some(identity)) = (client_order_id, identity) else {
        state.untracked_order_ids.insert(venue_order_id);
        drain_pending_fast_executions(
            venue_order_id,
            instrument,
            account_id,
            ts_init,
            state,
            emitter,
        );

        // Untracked order: fall back to report for reconciliation
        match super::parse::parse_ws_order_status_report(order, instrument, account_id, ts_init) {
            Ok(report) => emitter.send_order_status_report(report),
            Err(e) => log::error!("Failed to parse order status report: {e}"),
        }

        return;
    };

    record_venue_order_id(client_order_id, venue_order_id, state);
    let drained = drain_pending_fast_executions(
        venue_order_id,
        instrument,
        account_id,
        ts_init,
        state,
        emitter,
    );

    if drained && !state.order_identities.contains_key(&client_order_id) {
        return;
    }

    match order.order_status {
        BybitOrderStatus::Created | BybitOrderStatus::New | BybitOrderStatus::Untriggered => {
            dispatch_order_created(
                order,
                instrument,
                client_order_id,
                &identity,
                account_id,
                ts_init,
                state,
                emitter,
            );
        }
        BybitOrderStatus::Triggered => {
            let triggerable = TRIGGERABLE_ORDER_TYPES.contains(&identity.order_type);
            if !triggerable
                && !matches!(
                    identity.order_type,
                    OrderType::StopMarket | OrderType::MarketIfTouched
                )
            {
                return;
            }

            if (triggerable || order.category.is_spot())
                && !state.filled_orders.contains(&client_order_id)
            {
                ensure_order_events(
                    client_order_id,
                    account_id,
                    venue_order_id,
                    &identity,
                    true,
                    ts_init,
                    state,
                    emitter,
                );
            }

            emit_order_updated_if_changed(
                order,
                instrument,
                client_order_id,
                &identity,
                account_id,
                ts_init,
                false,
                state,
                emitter,
            );
        }
        BybitOrderStatus::PartiallyFilled => {
            // Fills arrive on the execution channel; no event needed here.
            // Ensure accepted was emitted so the fill has a valid prior state.
            ensure_order_events(
                client_order_id,
                account_id,
                venue_order_id,
                &identity,
                order.category.is_spot(),
                ts_init,
                state,
                emitter,
            );

            // A successful amend on a partially filled order keeps the
            // PartiallyFilled status. Detect price/qty/trigger changes and
            // emit OrderUpdated so PendingUpdate resolves.
            emit_order_updated_if_changed(
                order,
                instrument,
                client_order_id,
                &identity,
                account_id,
                ts_init,
                false,
                state,
                emitter,
            );
        }
        BybitOrderStatus::Filled => {
            dispatch_order_filled(
                order,
                instrument,
                client_order_id,
                &identity,
                account_id,
                ts_init,
                state,
                emitter,
            );
        }
        BybitOrderStatus::Rejected
        | BybitOrderStatus::Canceled
        | BybitOrderStatus::PartiallyFilledCanceled
        | BybitOrderStatus::Deactivated => {
            dispatch_order_canceled_or_rejected(
                order,
                instrument,
                client_order_id,
                &identity,
                account_id,
                ts_init,
                state,
                emitter,
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "status handling shares the dispatcher's order context"
)]
fn dispatch_order_created(
    order: &BybitWsAccountOrder,
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    account_id: AccountId,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let first_accept = !state.emitted_accepted.contains(&client_order_id)
        && !state.filled_orders.contains(&client_order_id)
        && !state.triggered_orders.contains(&client_order_id);

    let triggered = order.category.is_spot()
        && order.order_status == BybitOrderStatus::New
        && TRIGGERABLE_ORDER_TYPES.contains(&identity.order_type);

    if first_accept || triggered {
        ensure_order_events(
            client_order_id,
            account_id,
            VenueOrderId::new(order.order_id),
            identity,
            triggered,
            ts_init,
            state,
            emitter,
        );
    }

    emit_order_updated_if_changed(
        order,
        instrument,
        client_order_id,
        identity,
        account_id,
        ts_init,
        first_accept,
        state,
        emitter,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "status handling shares the dispatcher's order context"
)]
fn dispatch_order_filled(
    order: &BybitWsAccountOrder,
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    account_id: AccountId,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    // Fills arrive on the execution channel; no event needed here.
    // Ensure accepted was emitted so the fill has a valid prior state.
    let venue_order_id = VenueOrderId::new(order.order_id);
    ensure_order_events(
        client_order_id,
        account_id,
        venue_order_id,
        identity,
        order.category.is_spot(),
        ts_init,
        state,
        emitter,
    );

    if state.quote_market_fills.contains_key(&client_order_id) {
        match super::parse::parse_ws_order_status_report(order, instrument, account_id, ts_init) {
            Ok(report) => {
                reconcile_quote_market_fills(&report, instrument, state, emitter);
            }
            Err(e) => {
                log::error!("Failed to parse filled quote market order {client_order_id}: {e}");
            }
        }

        return;
    }

    // Reconcile seed against venue values before the fill (BBO
    // orders may land directly on Filled).
    emit_order_updated_if_changed(
        order,
        instrument,
        client_order_id,
        identity,
        account_id,
        ts_init,
        false,
        state,
        emitter,
    );

    if let Ok(terminal_qty) = parse_quantity_with_precision(
        &order.cum_exec_qty,
        instrument.size_precision(),
        "order.cumExecQty",
    ) {
        state
            .terminal_order_quantities
            .insert(client_order_id, terminal_qty);
        if state.fast_execution && fast_fill_is_terminal(client_order_id, state) {
            cleanup_terminal(client_order_id, state);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "status handling shares the dispatcher's order context"
)]
fn dispatch_order_canceled_or_rejected(
    order: &BybitWsAccountOrder,
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    account_id: AccountId,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    // HTTP may have confirmed cancellation while fast fills still need the venue ID.
    if is_spot_limit_or_stop(order)
        && state
            .terminal_order_quantities
            .contains_key(&client_order_id)
    {
        return;
    }

    release_canceled_quote_market_fills(client_order_id, state, emitter);
    let filled_qty = parse_quantity_with_precision(
        &order.cum_exec_qty,
        instrument.size_precision(),
        "order.cumExecQty",
    )
    .unwrap_or_default();

    // Bybit reports a post-only order that would take liquidity as
    // Cancelled with rejectReason=EC_PostOnlyWillTakeLiquidity,
    // not Rejected. Surface it as OrderRejected carrying due_post_only.
    let due_post_only = bybit_rejection_due_post_only(order.reject_reason.as_str());
    let rejected =
        filled_qty.is_zero() && (order.order_status == BybitOrderStatus::Rejected || due_post_only);
    let triggered = order.category.is_spot()
        && TRIGGERABLE_ORDER_TYPES.contains(&identity.order_type)
        && spot_cancel_after_trigger(order.order_status, filled_qty);
    let venue_order_id = VenueOrderId::new(order.order_id);

    if !rejected || triggered {
        ensure_order_events(
            client_order_id,
            account_id,
            venue_order_id,
            identity,
            triggered,
            ts_init,
            state,
            emitter,
        );
    }

    state.retire_amend_refusals(client_order_id);

    if rejected {
        let reason = if order.reject_reason.is_empty() {
            "Order rejected by venue"
        } else {
            order.reject_reason.as_str()
        };

        cleanup_terminal_when_ready(client_order_id, filled_qty, state);
        emitter.emit_order_rejected_event(
            identity.strategy_id,
            identity.instrument_id,
            client_order_id,
            reason,
            ts_init,
            due_post_only,
            None,
        );
    } else {
        let canceled = OrderCanceled::new(
            emitter.trader_id(),
            identity.strategy_id,
            identity.instrument_id,
            client_order_id,
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(venue_order_id),
            Some(account_id),
            None,
            None,
        );
        cleanup_terminal_when_ready(client_order_id, filled_qty, state);
        emitter.send_order_event(OrderEventAny::Canceled(canceled));
    }
}

pub(crate) fn has_pending_fast_execution(
    venue_order_id: VenueOrderId,
    state: &WsDispatchState,
) -> bool {
    state.pending_fast_executions.contains_key(&venue_order_id)
}

pub(crate) fn drain_pending_fast_executions(
    venue_order_id: VenueOrderId,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> bool {
    let Some((_, executions)) = state.pending_fast_executions.remove(&venue_order_id) else {
        return false;
    };

    for exec in executions {
        dispatch_execution_fill_fast(
            &exec, instrument, account_id, ts_init, false, state, emitter,
        );
    }

    true
}

pub(crate) fn flush_pending_fast_executions(
    instruments: &AHashMap<Ustr, InstrumentAny>,
    account_id: AccountId,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let _guard = state.lock_order_lifecycle();
    let venue_order_ids = state
        .pending_fast_executions
        .iter()
        .map(|entry| *entry.key())
        .collect::<Vec<_>>();

    for venue_order_id in venue_order_ids {
        let Some(execution) = state
            .pending_fast_executions
            .get(&venue_order_id)
            .and_then(|executions| executions.first().cloned())
        else {
            continue;
        };

        let symbol = make_bybit_symbol(execution.symbol, execution.category);

        let Some(instrument) = instruments.get(&symbol) else {
            log::warn!("Cannot flush fast execution without instrument: {symbol}");
            continue;
        };

        drain_pending_fast_executions(
            venue_order_id,
            instrument,
            account_id,
            ts_init,
            state,
            emitter,
        );
    }
}

fn dispatch_execution_batch(
    executions: &[BybitWsAccountExecution],
    instruments: &AHashMap<Ustr, InstrumentAny>,
    account_id: AccountId,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let mut delivered = AHashSet::new();
    let mut terminal_orders = IndexMap::new();

    for exec in executions {
        let symbol = make_bybit_symbol(exec.symbol, exec.category);

        let Some(instrument) = instruments.get(&symbol) else {
            log::warn!("No instrument for execution update: {symbol}");
            continue;
        };

        let deduplicate = executions.len() > 1 && exec.category != BybitProductType::Spot;
        let execution_id = (exec.order_id, exec.exec_id.as_str());
        if deduplicate && delivered.contains(&execution_id) {
            continue;
        }

        let sent = dispatch_execution_fill(
            exec,
            instrument,
            emitter,
            state,
            account_id,
            ts_init,
            &mut terminal_orders,
        );

        if sent && deduplicate {
            delivered.insert(execution_id);
        }
    }

    // A zero-leaves execution can precede other trades for the same order
    for (client_order_id, repay_instrument) in terminal_orders {
        if let Some(instrument) = repay_instrument {
            enqueue_spot_repay(client_order_id, instrument, state);
        }

        cleanup_terminal(client_order_id, state);
    }
}

/// Dispatches a single execution (fill) message.
///
/// Tracked orders are parsed directly to [`OrderFilled`]. Untracked orders
/// fall back to [`FillReport`] for reconciliation.
fn dispatch_execution_fill<'a>(
    exec: &BybitWsAccountExecution,
    instrument: &'a InstrumentAny,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    ts_init: UnixNanos,
    terminal_orders: &mut IndexMap<ClientOrderId, Option<&'a InstrumentAny>>,
) -> bool {
    let spot = exec.category == BybitProductType::Spot;
    if spot
        && let Ok(trade_id) = TradeId::new_checked(exec.exec_id.as_str())
        && state.contains_execution(exec.order_id, trade_id)
    {
        return false;
    }

    if exec.exec_type == BybitExecType::Funding {
        log::debug!(
            "Skipping funding execution: symbol={}, order_id={}, exec_id={}",
            exec.symbol,
            exec.order_id,
            exec.exec_id,
        );
        return false;
    }

    if exec.exec_type.is_exchange_generated() {
        log::warn!(
            "Exchange-generated execution: exec_type={:?}, symbol={}, order_id={}, order_link_id={}, side={:?}, qty={}, price={}",
            exec.exec_type,
            exec.symbol,
            exec.order_id,
            exec.order_link_id,
            exec.side,
            exec.exec_qty,
            exec.exec_price,
        );
    }

    let client_order_id = if exec.order_link_id.is_empty() {
        None
    } else {
        Some(ClientOrderId::new(exec.order_link_id))
    };

    let identity = client_order_id
        .as_ref()
        .and_then(|cid| state.order_identities.get(cid).map(|r| r.clone()));

    let (Some(client_order_id), Some(identity)) = (client_order_id, identity) else {
        match super::parse::parse_ws_fill_report(exec, account_id, instrument, ts_init) {
            Ok(report) => emitter.send_fill_report(report),
            Err(e) => log::error!("Failed to parse fill report: {e}"),
        }

        return false;
    };

    let filled = match parse_order_filled(exec, instrument, &identity, emitter, account_id, ts_init)
    {
        Ok(filled) => filled,
        Err(e) => {
            log::error!("Failed to parse OrderFilled for {client_order_id}: {e}");
            return false;
        }
    };

    ensure_order_events(
        client_order_id,
        account_id,
        filled.venue_order_id,
        &identity,
        spot,
        ts_init,
        state,
        emitter,
    );

    let Some(QuoteMarketFill::Standard(filled, terminal)) = dispatch_quote_market_fill(
        client_order_id,
        QuoteMarketFill::Standard(filled, exec.leaves_qty == "0"),
        instrument,
        state,
        emitter,
    ) else {
        return false;
    };

    let execution_id = (filled.venue_order_id, filled.trade_id);
    let repay = spot && filled.order_side == OrderSide::Buy;
    let last_qty = filled.last_qty;
    let commission = filled.commission;

    if let Err(e) = emitter.try_send_order_event(OrderEventAny::Filled(filled)) {
        log::warn!("Failed to send fill for {client_order_id}: {e}");
        return false;
    }

    if spot {
        state.order_execution_ids.insert(execution_id);
    }

    state.insert_filled(client_order_id);
    state.triggered_orders.remove(&client_order_id);

    if repay {
        record_spot_repay_fill(client_order_id, last_qty, commission, instrument, state);
    }

    if terminal {
        let repay_instrument = repay.then_some(instrument);
        terminal_orders.insert(client_order_id, repay_instrument);
    }

    true
}

/// Dispatches a single fast-execution (fill) message.
///
/// The fast channel lacks fee and exec-type fields, so all fills route to
/// [`FillReport`]. Commission is derived from cached account fee rates. A fill whose
/// commission cannot be derived emits no report and releases its trade ID, leaving the
/// fill to execution reconciliation. Liquidity side is derived from
/// the payload's `isMaker` flag. Subscribe to the standard `execution` channel for
/// venue-authoritative fees.
fn dispatch_execution_fill_fast(
    exec: &BybitWsAccountExecutionFast,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
    defer_untracked: bool,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let Ok(trade_id) = TradeId::new_checked(exec.exec_id.as_str()) else {
        log::error!(
            "Invalid execId in Bybit WebSocket fast-execution payload: {}",
            exec.exec_id
        );
        return;
    };

    if defer_untracked && !state.insert_execution(trade_id) {
        log::debug!("Skipping duplicate fast execution: {trade_id}");
        return;
    }

    let venue_order_id = VenueOrderId::new(exec.order_id);
    let client_order_id = if exec.order_link_id.is_empty() {
        let venue_mapping = state.venue_order_ids.entry(venue_order_id);

        let client_order_id = match &venue_mapping {
            Entry::Occupied(entry) => Some(*entry.get()),
            Entry::Vacant(_) => None,
        };

        // Hold the mapping guard through any pending enqueue so REST correlation cannot interleave
        if client_order_id.is_none()
            && defer_untracked
            && !state.untracked_order_ids.contains(&venue_order_id)
        {
            state
                .pending_fast_executions
                .entry(venue_order_id)
                .or_default()
                .push(exec.clone());
            return;
        }

        client_order_id
    } else {
        Some(ClientOrderId::new(exec.order_link_id))
    };

    let identity = client_order_id
        .as_ref()
        .and_then(|cid| state.order_identities.get(cid).map(|r| r.clone()));

    let venue_position_id =
        if let (Some(client_order_id), Some(identity)) = (client_order_id, identity.as_ref()) {
            ensure_accepted_emitted(
                client_order_id,
                account_id,
                venue_order_id,
                identity,
                ts_init,
                state,
                emitter,
            );
            identity.venue_position_id
        } else {
            None
        };

    let fee_rates = state.fee_rates.get(&instrument.id()).map(|rates| *rates);

    match parse_ws_fill_report_fast(
        exec,
        account_id,
        instrument,
        fee_rates,
        client_order_id,
        venue_position_id,
        ts_init,
    ) {
        Ok(report) => {
            if exec.category.is_spot()
                && let (Some(client_order_id), Some(identity)) =
                    (client_order_id, identity.as_ref())
            {
                emit_triggered(
                    client_order_id,
                    account_id,
                    venue_order_id,
                    identity,
                    ts_init,
                    state,
                    emitter,
                );
            }

            dispatch_fast_fill_report(
                report,
                client_order_id.filter(|_| identity.is_some()),
                instrument,
                state,
                emitter,
            );
        }
        Err(e) => {
            state.remove_execution(trade_id);
            log::error!("Failed to parse fast fill report for {trade_id}: {e:#}");
        }
    }
}

fn dispatch_fast_fill_report(
    report: FillReport,
    tracked_id: Option<ClientOrderId>,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let Some(client_order_id) = tracked_id else {
        emitter.send_fill_report(report);
        return;
    };

    let Some(QuoteMarketFill::Fast(report)) = dispatch_quote_market_fill(
        client_order_id,
        QuoteMarketFill::Fast(report),
        instrument,
        state,
        emitter,
    ) else {
        return;
    };

    let last_qty = report.last_qty;
    emitter.send_fill_report(report);
    state.insert_filled(client_order_id);
    record_fast_fill(client_order_id, last_qty, state);
}

fn dispatch_quote_market_fill(
    client_order_id: ClientOrderId,
    fill: QuoteMarketFill,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> Option<QuoteMarketFill> {
    let (trade_id, last_qty) = match &fill {
        QuoteMarketFill::Standard(fill, _) => (fill.trade_id, fill.last_qty),
        QuoteMarketFill::Fast(fill) | QuoteMarketFill::Rest(fill) => (fill.trade_id, fill.last_qty),
    };

    let Some(mut fills) = state.quote_market_fills.get_mut(&client_order_id) else {
        let recovered = matches!(fill, QuoteMarketFill::Standard(..))
            && state.execution_ids.contains(&trade_id);
        return (!recovered).then_some(fill);
    };

    if fills.trade_ids.contains(&trade_id) {
        return None;
    }

    let Some(filled_qty) = fills.filled_qty.checked_add(last_qty) else {
        log::warn!("Quote market fill quantity overflow for {client_order_id}");
        return None;
    };

    if fills
        .terminal_qty
        .is_some_and(|terminal_qty| filled_qty > terminal_qty)
    {
        log::warn!(
            "Execution quantity exceeds the reported quote market fill for {client_order_id}"
        );
        return None;
    }

    fills.trade_ids.insert(trade_id);
    fills.filled_qty = filled_qty;

    if matches!(
        fill,
        QuoteMarketFill::Standard(..) | QuoteMarketFill::Rest(_)
    ) {
        state.insert_execution(trade_id);
    }

    if fills.repay_pending {
        record_quote_market_repay_fill(client_order_id, &fill, instrument, state);
        if fills.terminal_qty.is_none()
            && matches!(&fill, QuoteMarketFill::Standard(fill, true) if fill.order_side == OrderSide::Buy)
        {
            enqueue_quote_market_repay(client_order_id, &mut fills, instrument, state);
        }
    }

    // The engine compares numeric quantities even while the order is still in quote units
    if fills.terminal_qty.is_none() && filled_qty >= fills.quote_qty {
        fills.pending.push(fill);
        return None;
    }

    emit_quote_market_fill(client_order_id, fill, state, emitter);
    let is_terminal = fills.terminal_qty == Some(filled_qty);
    if is_terminal {
        enqueue_quote_market_repay(client_order_id, &mut fills, instrument, state);
    }

    drop(fills);

    if is_terminal {
        cleanup_terminal(client_order_id, state);
    }

    None
}

fn record_quote_market_repay_fill(
    client_order_id: ClientOrderId,
    fill: &QuoteMarketFill,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
) {
    match fill {
        QuoteMarketFill::Standard(fill, _) if fill.order_side == OrderSide::Buy => {
            record_spot_repay_fill(
                client_order_id,
                fill.last_qty,
                fill.commission,
                instrument,
                state,
            );
        }
        QuoteMarketFill::Rest(fill)
            if !state.fast_execution && fill.order_side == OrderSide::Buy =>
        {
            record_spot_repay_fill(
                client_order_id,
                fill.last_qty,
                Some(fill.commission),
                instrument,
                state,
            );
        }
        _ => {}
    }
}

fn enqueue_quote_market_repay(
    client_order_id: ClientOrderId,
    fills: &mut QuoteMarketFills,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
) {
    if fills.repay_pending {
        enqueue_spot_repay(client_order_id, instrument, state);
        fills.repay_pending = false;
    }
}

fn reconcile_quote_market_fills(
    report: &OrderStatusReport,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let Some(client_order_id) = report.client_order_id else {
        return;
    };

    if !report.filled_qty.is_positive() {
        return;
    }

    let Some(identity) = state
        .order_identities
        .get(&client_order_id)
        .map(|entry| entry.clone())
    else {
        return;
    };

    if state.quote_market_fills.contains_key(&client_order_id)
        && has_pending_fast_execution(report.venue_order_id, state)
    {
        record_venue_order_id(client_order_id, report.venue_order_id, state);
        drain_pending_fast_executions(
            report.venue_order_id,
            instrument,
            report.account_id,
            report.ts_init,
            state,
            emitter,
        );
    }

    let Some(mut fills) = state.quote_market_fills.get_mut(&client_order_id) else {
        return;
    };

    if fills.terminal_qty.is_some() || fills.filled_qty > report.filled_qty {
        return;
    }

    ensure_accepted_emitted(
        client_order_id,
        report.account_id,
        report.venue_order_id,
        &identity,
        report.ts_init,
        state,
        emitter,
    );

    emitter.send_order_event(OrderEventAny::Updated(OrderUpdated::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        report.filled_qty,
        UUID4::new(),
        report.ts_last,
        report.ts_init,
        true,
        Some(report.venue_order_id),
        Some(report.account_id),
        None,
        None,
        None,
        false,
        None,
    )));

    for fill in std::mem::take(&mut fills.pending) {
        emit_quote_market_fill(client_order_id, fill, state, emitter);
    }

    fills.terminal_qty = Some(report.filled_qty);
    let is_terminal = fills.filled_qty == report.filled_qty;
    if is_terminal {
        enqueue_quote_market_repay(client_order_id, &mut fills, instrument, state);
    }

    drop(fills);

    if is_terminal {
        cleanup_terminal(client_order_id, state);
    }
}

pub(crate) fn dispatch_quote_market_rest_report(
    report: &OrderStatusReport,
    recovered: Vec<FillReport>,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> bool {
    let Some(client_order_id) = report.client_order_id else {
        return true;
    };

    let _guard = state.lock_order_lifecycle();
    if !state.tracks_quote_market_order(report) {
        return true;
    }

    if !report.order_status.is_closed() {
        // A working snapshot can neither resize the order nor invent a fill while it is tracked
        let identity = state
            .order_identities
            .get(&client_order_id)
            .map(|entry| entry.clone());

        if let Some(identity) = identity
            && matches!(
                report.order_status,
                OrderStatus::Accepted | OrderStatus::PartiallyFilled
            )
            && let Some(_fills) = state.quote_market_fills.get(&client_order_id)
        {
            ensure_accepted_emitted(
                client_order_id,
                report.account_id,
                report.venue_order_id,
                &identity,
                report.ts_init,
                state,
                emitter,
            );
        }

        return false;
    }

    if report.order_status != OrderStatus::Filled {
        release_canceled_quote_market_fills(client_order_id, state, emitter);
        return true;
    }

    let Some(instrument) = instruments.get(&report.instrument_id.symbol.inner()) else {
        return false;
    };

    reconcile_quote_market_fills(report, instrument, state, emitter);
    if let Some(fills) = state.quote_market_fills.get(&client_order_id)
        && !quote_market_executions_cover(
            report,
            fills.filled_qty,
            fills.trade_ids.iter().copied(),
            &recovered,
        )
    {
        return false;
    }

    for fill in recovered {
        if dispatch_quote_market_fill(
            client_order_id,
            QuoteMarketFill::Rest(fill),
            instrument,
            state,
            emitter,
        )
        .is_some()
        {
            break;
        }
    }

    !state.tracks_quote_market_order(report)
}

pub(crate) fn quote_market_executions_cover(
    report: &OrderStatusReport,
    filled_qty: Quantity,
    trade_ids: impl Iterator<Item = TradeId>,
    fills: &[FillReport],
) -> bool {
    let mut seen: AHashSet<_> = trade_ids.collect();
    fills
        .iter()
        .filter(|fill| quote_market_fill_matches(report, fill) && seen.insert(fill.trade_id))
        .try_fold(filled_qty, |total, fill| total.checked_add(fill.last_qty))
        == Some(report.filled_qty)
}

pub(crate) fn quote_market_fill_matches(report: &OrderStatusReport, fill: &FillReport) -> bool {
    fill.account_id == report.account_id
        && fill.venue_order_id == report.venue_order_id
        && fill.instrument_id == report.instrument_id
        && report.order_side == Some(fill.order_side)
        && fill
            .client_order_id
            .is_none_or(|id| Some(id) == report.client_order_id)
}

fn emit_quote_market_fill(
    client_order_id: ClientOrderId,
    fill: QuoteMarketFill,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    match fill {
        QuoteMarketFill::Standard(fill, _) => {
            emitter.send_order_event(OrderEventAny::Filled(fill));
        }
        QuoteMarketFill::Fast(fill) | QuoteMarketFill::Rest(fill) => emitter.send_fill_report(fill),
    }

    state.insert_filled(client_order_id);
}

fn release_canceled_quote_market_fills(
    client_order_id: ClientOrderId,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let Some((_, fills)) = state.quote_market_fills.remove(&client_order_id) else {
        return;
    };

    if state.fast_execution {
        state
            .fast_filled_quantities
            .insert(client_order_id, fills.filled_qty);
    }

    for fill in fills.pending {
        match fill {
            QuoteMarketFill::Standard(fill, _) => {
                emitter.send_order_event(OrderEventAny::Filled(fill));
            }
            QuoteMarketFill::Fast(fill) | QuoteMarketFill::Rest(fill) => {
                emitter.send_fill_report(fill);
            }
        }
    }
}

/// Parses a Bybit execution message directly into an [`OrderFilled`] event.
fn parse_order_filled(
    exec: &BybitWsAccountExecution,
    instrument: &InstrumentAny,
    identity: &OrderIdentity,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderFilled> {
    let client_order_id = ClientOrderId::new(exec.order_link_id);
    let venue_order_id = VenueOrderId::new(exec.order_id);
    let trade_id =
        TradeId::new_checked(exec.exec_id.as_str()).context("invalid execId in Bybit execution")?;

    let last_qty = parse_quantity_with_precision(
        &exec.exec_qty,
        instrument.size_precision(),
        "execution.execQty",
    )?;
    let last_px = parse_instrument_price(&exec.exec_price, instrument, "execution.execPrice")?;

    let liquidity_side = if exec.is_maker {
        LiquiditySide::Maker
    } else {
        LiquiditySide::Taker
    };

    let fee_decimal: Decimal = exec
        .exec_fee
        .parse()
        .with_context(|| format!("failed to parse execFee='{}'", exec.exec_fee))?;
    let price_currency = instrument.quote_currency();
    let commission_currency = get_currency(&exec.fee_currency);

    let commission = Money::from_decimal(fee_decimal, commission_currency).with_context(|| {
        format!(
            "failed to create commission from execFee='{}'",
            exec.exec_fee
        )
    })?;

    let ts_event = parse_millis_timestamp(&exec.exec_time, "execution.execTime")?;

    Ok(OrderFilled::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        venue_order_id,
        account_id,
        trade_id,
        identity.order_side,
        identity.order_type,
        last_qty,
        last_px,
        price_currency,
        liquidity_side,
        UUID4::new(),
        ts_event,
        ts_init,
        false,
        identity.venue_position_id,
        Some(commission),
        None,
        None,
    ))
}

fn dispatch_trade_response(
    resp: &BybitWsOrderResponse,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    if let Some(request_id) = resp.req_id.as_deref().filter(|id| !id.is_empty()) {
        let mut requests = state.pending_amend_requests.lock();
        if let Some(request) = requests.requests.get(request_id) {
            let expected = if request.batch {
                BYBIT_OP_ORDER_AMEND_BATCH
            } else {
                BYBIT_OP_ORDER_AMEND
            };

            if resp.op.as_str() != expected {
                log::warn!("Amend response operation does not match request {request_id}");
                return;
            }

            let request = requests.remove(request_id).expect("matched amend request");
            drop(requests);
            dispatch_amend_response(resp, &request, state, emitter, ts_init);
            return;
        }

        if matches!(
            resp.op.as_str(),
            BYBIT_OP_ORDER_AMEND | BYBIT_OP_ORDER_AMEND_BATCH
        ) && !state.pending_requests.contains_key(request_id)
        {
            return;
        }
    }

    dispatch_order_response(resp, emitter, state, ts_init);
}

/// Handles a Bybit WS order command response.
fn dispatch_order_response(
    resp: &super::messages::BybitWsOrderResponse,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    if resp.ret_code == 0 {
        // Check for per-order failures in batch retExtInfo even on success
        let pending = resp
            .req_id
            .as_ref()
            .and_then(|rid| state.pending_requests.remove(rid))
            .map(|(_, v)| v);

        if let Some((cids, voids, pending_op, command_ids, _)) = pending {
            let batch_errors = resp.extract_batch_errors();
            let data_array = resp.data.as_array();

            for (idx, error) in batch_errors.iter().enumerate() {
                if error.code == 0 {
                    continue;
                }

                if is_bybit_ambiguous_order_error_code(error.code) {
                    log::warn!(
                        "Ambiguous batch order item failure at index {idx}: code={}, msg={}; awaiting reconciliation",
                        error.code,
                        error.msg,
                    );
                    continue;
                }

                // Extract orderLinkId from the corresponding data entry
                let cid = data_array
                    .and_then(|arr| arr.get(idx))
                    .and_then(extract_order_link_id_from_data)
                    .or_else(|| cids.get(idx).copied());

                let Some(cid) = cid else {
                    log::warn!(
                        "Batch error at index {idx} without correlation: code={}, msg={}",
                        error.code,
                        error.msg,
                    );
                    continue;
                };

                let Some(identity) = state.order_identities.get(&cid).map(|r| r.clone()) else {
                    log::warn!(
                        "Batch error for untracked order: client_order_id={cid}, msg={}",
                        error.msg,
                    );
                    continue;
                };

                let stored_void = voids.get(idx).and_then(|v| *v);

                emit_rejection_for_op(
                    &pending_op,
                    cid,
                    (identity.strategy_id, identity.instrument_id),
                    stored_void,
                    &error.msg,
                    emitter,
                    state,
                    ts_init,
                    command_ids.get(idx).copied().flatten(),
                );
            }
        }

        return;
    }

    // Remove the pending request entry (if any) to get client_order_ids and op
    let pending = resp
        .req_id
        .as_ref()
        .and_then(|rid| state.pending_requests.remove(rid))
        .map(|(_, v)| v);

    let is_batch_response = is_batch_order_op(resp.op.as_str())
        || pending.as_ref().is_some_and(|(cids, ..)| cids.len() > 1);

    if is_batch_response {
        if is_bybit_ambiguous_order_error_code(resp.ret_code) {
            let order_count = pending.as_ref().map_or(0, |(cids, ..)| cids.len());
            log::warn!(
                "Ambiguous batch order response failure for {order_count} orders: op={}, ret_code={}, ret_msg={}; awaiting reconciliation",
                resp.op,
                resp.ret_code,
                resp.ret_msg,
            );
            return;
        }

        let Some((client_order_ids, venue_order_ids, pending_op, command_ids, _)) = pending else {
            log::warn!(
                "Batch order response error without correlation: op={}, ret_code={}, ret_msg={}, req_id={:?}",
                resp.op,
                resp.ret_code,
                resp.ret_msg,
                resp.req_id,
            );
            return;
        };

        for (index, client_order_id) in client_order_ids.into_iter().enumerate() {
            let Some(identity) = state
                .order_identities
                .get(&client_order_id)
                .map(|identity| identity.clone())
            else {
                log::warn!(
                    "Batch order response error for untracked order: op={}, client_order_id={client_order_id}, ret_msg={}",
                    resp.op,
                    resp.ret_msg,
                );
                continue;
            };

            emit_rejection_for_op(
                &pending_op,
                client_order_id,
                (identity.strategy_id, identity.instrument_id),
                venue_order_ids.get(index).copied().flatten(),
                &resp.ret_msg,
                emitter,
                state,
                ts_init,
                command_ids.get(index).copied().flatten(),
            );
        }

        return;
    }

    if is_bybit_ambiguous_order_error_code(resp.ret_code) {
        log::warn!(
            "Ambiguous order response failure: op={}, ret_code={}, ret_msg={}; awaiting reconciliation",
            resp.op,
            resp.ret_code,
            resp.ret_msg,
        );
        return;
    }

    let effective_op = pending
        .as_ref()
        .map(|(_, _, op, ..)| *op)
        .or_else(|| pending_op_from_str(resp.op.as_str()))
        .unwrap_or_else(|| {
            log::warn!("Unknown order operation '{}', defaulting to Place", resp.op);
            PendingOperation::Place
        });

    // Single-order rejection path
    let client_order_id = extract_order_link_id_from_data(&resp.data).or_else(|| {
        pending
            .as_ref()
            .and_then(|(cids, ..)| cids.first().copied())
    });

    let stored_venue_order_id = pending
        .as_ref()
        .and_then(|(_, voids, ..)| voids.first().and_then(|v| *v));

    let Some(client_order_id) = client_order_id else {
        log::warn!(
            "Order response error without correlation: op={}, ret_code={}, ret_msg={}, req_id={:?}",
            resp.op,
            resp.ret_code,
            resp.ret_msg,
            resp.req_id,
        );
        return;
    };

    let Some(identity) = state
        .order_identities
        .get(&client_order_id)
        .map(|r| r.clone())
    else {
        log::warn!(
            "Order response error for untracked order: op={}, client_order_id={client_order_id}, ret_msg={}",
            resp.op,
            resp.ret_msg,
        );
        return;
    };

    let venue_order_id = extract_venue_order_id_from_data(&resp.data).or(stored_venue_order_id);

    emit_rejection_for_op(
        &effective_op,
        client_order_id,
        (identity.strategy_id, identity.instrument_id),
        venue_order_id,
        &resp.ret_msg,
        emitter,
        state,
        ts_init,
        pending.as_ref().and_then(|(cids, _, _, command_ids, _)| {
            cids.iter()
                .position(|id| *id == client_order_id)
                .and_then(|index| command_ids.get(index).copied().flatten())
        }),
    );
}

fn dispatch_amend_response(
    resp: &BybitWsOrderResponse,
    request: &PendingAmendRequest,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    ts_init: UnixNanos,
) {
    if is_bybit_ambiguous_order_error_code(resp.ret_code) {
        log::warn!(
            "Ambiguous amend response: op={}, ret_code={}, ret_msg={}; awaiting reconciliation",
            resp.op,
            resp.ret_code,
            resp.ret_msg,
        );
        return;
    }

    if request.batch {
        dispatch_batch_amend_response(resp, request, state, emitter, ts_init);
    } else if resp.ret_code != 0 {
        let order = &request.orders[0];
        emit_amend_rejection(
            order,
            validate_amend_response_identity(order, Some(&resp.data), &[], &AHashMap::new(), state),
            &resp.ret_msg,
            state,
            emitter,
            ts_init,
        );
    }
}

fn dispatch_batch_amend_response(
    resp: &BybitWsOrderResponse,
    request: &PendingAmendRequest,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    ts_init: UnixNanos,
) {
    let (data, statuses) = match amend_batch_rows(resp, request.orders.len()) {
        Ok(rows) => rows,
        Err(e) => {
            log::warn!("Uncorrelated amend batch response {:?}: {e}", resp.req_id);
            return;
        }
    };

    if statuses.is_empty() && resp.ret_code == 0 {
        return;
    }

    let venue_owners = amend_batch_venue_owners(&request.orders);

    let positions_match = data.iter().zip(&request.orders).all(|(row, order)| {
        let observed = state
            .order_venue_ids
            .get(&order.client_order_id)
            .map(|id| *id);
        validate_amend_response_row(order, Some(row), order.expected_venue_order_id(observed))
            .is_ok_and(|received| {
                received.is_none_or(|id| {
                    amend_venue_order_id_matches(id, order.client_order_id, &venue_owners, state)
                })
            })
    });

    let emit_rejection = |index, reason: &str| {
        let row = data.get(index);

        let Some(order) =
            select_amend_response_order(&request.orders, row, index, positions_match, state)
        else {
            return;
        };

        let venue_order_id = validate_amend_response_identity(
            order,
            row,
            data,
            &venue_owners,
            state,
        )
        .and_then(|venue_order_id| {
            if !positions_match {
                validate_misaligned_amend_reply(order, index, venue_order_id, data, statuses)?;
            }

            Ok(venue_order_id)
        });

        emit_amend_rejection(order, venue_order_id, reason, state, emitter, ts_init);
    };

    if statuses.is_empty() {
        for index in 0..request.orders.len() {
            emit_rejection(index, &resp.ret_msg);
        }

        return;
    }

    for (index, error) in resp.batch_errors() {
        if error.code == 0 {
            continue;
        }

        if is_bybit_ambiguous_order_error_code(error.code) {
            log::warn!(
                "Ambiguous batch amend item at index {index}: code={}, msg={}; awaiting reconciliation",
                error.code,
                error.msg,
            );
            continue;
        }

        emit_rejection(index, &error.msg);
    }
}

fn select_amend_response_order<'a>(
    orders: &'a [PendingAmendOrder],
    row: Option<&serde_json::Value>,
    index: usize,
    positions_match: bool,
    state: &WsDispatchState,
) -> Option<&'a PendingAmendOrder> {
    if positions_match {
        return orders.get(index);
    }

    let row = row?;

    let mut matches = orders.iter().filter(|order| {
        let bound = order.bound_venue_order_id.or_else(|| {
            state
                .order_venue_ids
                .get(&order.client_order_id)
                .map(|id| *id)
        });

        amend_response_identifies(row, order.client_order_id, bound, true)
    });

    let order = matches.next()?;
    matches.next().is_none().then_some(order)
}

fn validate_misaligned_amend_reply(
    order: &PendingAmendOrder,
    index: usize,
    venue_order_id: Option<VenueOrderId>,
    data: &[serde_json::Value],
    statuses: &[serde_json::Value],
) -> anyhow::Result<()> {
    let row_has_link = data[index]
        .get("orderLinkId")
        .and_then(serde_json::Value::as_str)
        == Some(order.client_order_id.as_str());

    anyhow::ensure!(
        !data.iter().enumerate().any(|(other, row)| {
            let reports_success = statuses
                .get(other)
                .and_then(|status| status.get("code"))
                .and_then(serde_json::Value::as_i64)
                == Some(0);
            other != index
                && amend_response_identifies(
                    row,
                    order.client_order_id,
                    venue_order_id,
                    !row_has_link || reports_success,
                )
        }),
        "amend reply rows do not uniquely identify the request leg",
    );
    Ok(())
}

fn amend_response_identifies(
    row: &serde_json::Value,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    accept_venue_only: bool,
) -> bool {
    let link = row.get("orderLinkId").and_then(serde_json::Value::as_str);
    let venue = row.get("orderId").and_then(serde_json::Value::as_str);

    match link.filter(|link| !link.is_empty()) {
        Some(link) => link == client_order_id.as_str(),
        None => accept_venue_only && venue_order_id.is_some_and(|id| venue == Some(id.as_str())),
    }
}

fn amend_batch_venue_owners(
    orders: &[PendingAmendOrder],
) -> AHashMap<VenueOrderId, Option<ClientOrderId>> {
    let mut venue_owners = AHashMap::new();

    for order in orders {
        if let Some(venue_order_id) = order.bound_venue_order_id {
            venue_owners
                .entry(venue_order_id)
                .and_modify(|owner| {
                    if *owner != Some(order.client_order_id) {
                        *owner = None;
                    }
                })
                .or_insert(Some(order.client_order_id));
        }
    }

    venue_owners
}

fn amend_batch_rows(
    resp: &BybitWsOrderResponse,
    count: usize,
) -> anyhow::Result<(&[serde_json::Value], &[serde_json::Value])> {
    let data = &resp.data;
    anyhow::ensure!(data.is_null() || data.is_object() || data.is_array());
    anyhow::ensure!(data.get("orderLinkId").is_none() && data.get("orderId").is_none());
    anyhow::ensure!(
        resp.ret_ext_info
            .as_ref()
            .is_none_or(serde_json::Value::is_object)
    );

    let data = data.get("list").or_else(|| data.is_array().then_some(data));
    let statuses = resp.ret_ext_info.as_ref().and_then(|ext| ext.get("list"));

    let rows = |value| -> anyhow::Result<&[_]> {
        let Some(value): Option<&serde_json::Value> = value else {
            return Ok(&[]);
        };

        let rows = value.as_array().context("expected amend batch rows")?;
        anyhow::ensure!(rows.is_empty() || rows.len() == count);
        Ok(rows)
    };

    let statuses = rows(statuses)?;
    anyhow::ensure!(
        !statuses.is_empty()
            || matches!(
                resp.ret_code,
                0 | BYBIT_WS_UNSUPPORTED_OPERATION_OR_CATEGORY
            ),
        "amend batch code {} lacks per-order outcomes: {}",
        resp.ret_code,
        resp.ret_msg,
    );
    Ok((rows(data)?, statuses))
}

fn emit_amend_rejection(
    order: &PendingAmendOrder,
    venue_order_id: anyhow::Result<Option<VenueOrderId>>,
    reason: &str,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    ts_init: UnixNanos,
) {
    if order.refusal_retired {
        return;
    }

    let Some(strategy_id) = order.owner_strategy_id.or_else(|| {
        state
            .order_identities
            .get(&order.client_order_id)
            .filter(|identity| identity.instrument_id == order.instrument_id)
            .map(|identity| identity.strategy_id)
    }) else {
        return;
    };

    let venue_order_id = match venue_order_id {
        Ok(venue_order_id) => venue_order_id,
        Err(e) => {
            log::warn!(
                "Uncorrelated amend response for {}: {e}",
                order.client_order_id
            );
            return;
        }
    };

    emitter.emit_order_modify_rejected_event(
        strategy_id,
        order.instrument_id,
        order.client_order_id,
        venue_order_id,
        reason,
        ts_init,
        Some(order.command_id),
    );
}

fn validate_amend_response_identity(
    order: &PendingAmendOrder,
    data: Option<&serde_json::Value>,
    response_rows: &[serde_json::Value],
    venue_owners: &AHashMap<VenueOrderId, Option<ClientOrderId>>,
    state: &WsDispatchState,
) -> anyhow::Result<Option<VenueOrderId>> {
    let observed = state
        .order_venue_ids
        .get(&order.client_order_id)
        .map(|id| *id);
    let expected = order.expected_venue_order_id(observed);
    let received = validate_amend_response_row(order, data, expected)?;

    anyhow::ensure!(
        [observed, order.venue_order_id]
            .into_iter()
            .flatten()
            .all(|id| Some(id) == expected),
        "venue order ID differs from the request",
    );

    if let Some(id) = received.filter(|_| expected.is_none()) {
        anyhow::ensure!(
            response_rows
                .iter()
                .filter(|row| row.get("orderId").and_then(serde_json::Value::as_str)
                    == Some(id.as_str()))
                .nth(1)
                .is_none(),
            "venue order ID appears in multiple amend reply rows",
        );
    }

    anyhow::ensure!(
        expected.or(received).is_none_or(|id| {
            amend_venue_order_id_matches(id, order.client_order_id, venue_owners, state)
        }),
        "venue order ID is bound to another order",
    );

    // A response-only venue ID could remap the event if its client order was purged.
    Ok(expected)
}

fn amend_venue_order_id_matches(
    venue_order_id: VenueOrderId,
    client_order_id: ClientOrderId,
    venue_owners: &AHashMap<VenueOrderId, Option<ClientOrderId>>,
    state: &WsDispatchState,
) -> bool {
    state
        .venue_order_ids
        .get(&venue_order_id)
        .is_none_or(|cid| *cid == client_order_id)
        && venue_owners
            .get(&venue_order_id)
            .is_none_or(|owner| *owner == Some(client_order_id))
}

fn validate_amend_response_row(
    order: &PendingAmendOrder,
    data: Option<&serde_json::Value>,
    expected: Option<VenueOrderId>,
) -> anyhow::Result<Option<VenueOrderId>> {
    anyhow::ensure!(data.is_none_or(|value| value.is_null() || value.is_object()));

    let link = data.and_then(|value| value.get("orderLinkId"));
    let link_matches =
        link.and_then(serde_json::Value::as_str) == Some(order.client_order_id.as_str());

    if let Some(link) = link {
        anyhow::ensure!(
            matches!(link.as_str(), Some("")) || link_matches,
            "client order ID differs from the request",
        );
    }

    let received = data
        .and_then(|value| value.get("orderId"))
        .map(|value| value.as_str().context("venue order ID must be a string"))
        .transpose()?
        .filter(|id| !id.is_empty())
        .map(VenueOrderId::new_checked)
        .transpose()?;

    if let Some(id) = received {
        anyhow::ensure!(
            expected.map_or(link_matches, |expected| expected == id),
            "venue order ID differs from the request",
        );
    }

    Ok(received)
}

fn dispatch_order_not_sent(
    request_id: &str,
    reason: &str,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    let request = state.pending_amend_requests.lock().remove(request_id);
    if let Some(request) = request {
        dispatch_amend_not_sent(request, reason, emitter, state, ts_init);
        return;
    }

    let Some((_, (client_order_ids, venue_order_ids, operation, command_ids, option_amend_owners))) =
        state.pending_requests.remove(request_id)
    else {
        log::warn!("Unsent order command has no request correlation: {request_id}");
        return;
    };

    for (index, client_order_id) in client_order_ids.into_iter().enumerate() {
        let option_owner = option_amend_owners
            .as_ref()
            .and_then(|(id, strategies)| strategies.get(index).map(|strategy| (*strategy, *id)));

        let Some((strategy_id, instrument_id)) = option_owner.or_else(|| {
            state
                .order_identities
                .get(&client_order_id)
                .map(|entry| (entry.strategy_id, entry.instrument_id))
        }) else {
            continue;
        };

        let venue_order_id = venue_order_ids.get(index).copied().flatten();
        let causation_id = command_ids.get(index).copied().flatten();

        match operation {
            PendingOperation::Place => emit_rejection_for_op(
                &operation,
                client_order_id,
                (strategy_id, instrument_id),
                venue_order_id,
                reason,
                emitter,
                state,
                ts_init,
                causation_id,
            ),
            PendingOperation::Amend => emitter.emit_order_modify_denied_event(
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                reason,
                ts_init,
                causation_id,
            ),
            PendingOperation::Cancel => emitter.emit_order_cancel_denied_event(
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                reason,
                ts_init,
                causation_id,
            ),
        }
    }
}

fn dispatch_amend_not_sent(
    request: PendingAmendRequest,
    reason: &str,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    for order in request.orders {
        let owner = if request.option_price_claimed {
            Some((order.strategy_id, order.instrument_id))
        } else {
            state
                .order_identities
                .get(&order.client_order_id)
                .map(|identity| (identity.strategy_id, identity.instrument_id))
        };

        if let Some((strategy_id, instrument_id)) = owner {
            emitter.emit_order_modify_denied_event(
                strategy_id,
                instrument_id,
                order.client_order_id,
                order.venue_order_id,
                reason,
                ts_init,
                Some(order.command_id),
            );
        }
    }
}

/// Emits the appropriate rejection event based on the pending operation type.
#[expect(clippy::too_many_arguments)]
fn emit_rejection_for_op(
    pending_op: &PendingOperation,
    client_order_id: ClientOrderId,
    owner: (StrategyId, InstrumentId),
    venue_order_id: Option<VenueOrderId>,
    reason: &str,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
    causation_id: Option<UUID4>,
) {
    let (strategy_id, instrument_id) = owner;

    match pending_op {
        PendingOperation::Place => {
            state.retire_amend_refusals(client_order_id);
            cleanup_terminal(client_order_id, state);
            emitter.emit_order_rejected_event(
                strategy_id,
                instrument_id,
                client_order_id,
                reason,
                ts_init,
                false,
                causation_id,
            );
        }
        PendingOperation::Cancel => {
            emitter.emit_order_cancel_rejected_event(
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                reason,
                ts_init,
                causation_id,
            );
        }
        PendingOperation::Amend => {
            emitter.emit_order_modify_rejected_event(
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                reason,
                ts_init,
                causation_id,
            );
        }
    }
}

/// Maps an operation string to a `PendingOperation`.
fn pending_op_from_str(op: &str) -> Option<PendingOperation> {
    match op {
        BYBIT_OP_ORDER_CREATE => Some(PendingOperation::Place),
        BYBIT_OP_ORDER_CANCEL => Some(PendingOperation::Cancel),
        BYBIT_OP_ORDER_AMEND => Some(PendingOperation::Amend),
        _ => None,
    }
}

fn is_batch_order_op(op: &str) -> bool {
    matches!(
        op,
        BYBIT_OP_ORDER_CREATE_BATCH | BYBIT_OP_ORDER_AMEND_BATCH | BYBIT_OP_ORDER_CANCEL_BATCH
    )
}

/// Parses an order snapshot from a WS order message for modification detection.
fn parse_order_snapshot(
    order: &BybitWsAccountOrder,
    instrument: &InstrumentAny,
) -> Option<OrderStateSnapshot> {
    let quantity =
        parse_quantity_with_precision(&order.qty, instrument.size_precision(), "order.qty").ok()?;

    let parse_price = |value: &str, field: &str| {
        if is_price_unset(value) {
            return Some(None);
        }

        match parse_instrument_price(value, instrument, field) {
            Ok(price) => Some(Some(price)),
            Err(e) if matches!(instrument, InstrumentAny::CryptoOption(_)) => {
                log::warn!(
                    "Discarding Bybit option order snapshot for {}: {e:#}",
                    instrument.id()
                );
                None
            }
            Err(_) => Some(None),
        }
    };

    let price = parse_price(&order.price, "order.price")?;
    let trigger_price = parse_price(&order.trigger_price, "order.triggerPrice")?;

    let ts_venue = parse_millis_timestamp(&order.updated_time, "order.updatedTime").ok();
    Some(OrderStateSnapshot::new(
        quantity,
        price,
        trigger_price,
        ts_venue,
    ))
}

fn is_snapshot_updated(snapshot: &OrderStateSnapshot, previous: &OrderStateSnapshot) -> bool {
    if let (Some(prev_price), Some(new_price)) = (previous.price, snapshot.price)
        && prev_price != new_price
    {
        return true;
    }

    if let (Some(prev_trigger), Some(new_trigger)) =
        (previous.trigger_price, snapshot.trigger_price)
        && prev_trigger != new_trigger
    {
        return true;
    }

    previous.quantity != snapshot.quantity
}

#[expect(
    clippy::too_many_arguments,
    reason = "updates share the dispatcher's order context"
)]
fn emit_order_updated_if_changed(
    order: &BybitWsAccountOrder,
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    account_id: AccountId,
    ts_init: UnixNanos,
    first_accept: bool,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    if state.quote_market_fills.contains_key(&client_order_id) {
        return;
    }

    let Some(mut snapshot) = parse_order_snapshot(order, instrument) else {
        return;
    };

    if matches!(
        identity.order_type,
        OrderType::StopMarket | OrderType::MarketIfTouched
    ) {
        snapshot.price = None;
        snapshot.ts_price = None;
    }

    if !record_order_snapshot(&mut snapshot, client_order_id, first_accept, state) {
        return;
    }

    let venue_order_id = VenueOrderId::new(order.order_id);

    let updated = OrderUpdated::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        snapshot.quantity,
        UUID4::new(),
        ts_init,
        ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        snapshot.price,
        snapshot.trigger_price,
        None,
        false,
        None,
    );

    emitter.send_order_event(OrderEventAny::Updated(updated));
}

fn record_order_snapshot(
    snapshot: &mut OrderStateSnapshot,
    client_order_id: ClientOrderId,
    first_accept: bool,
    state: &WsDispatchState,
) -> bool {
    let mut previous = match state.order_snapshots.entry(client_order_id) {
        Entry::Occupied(entry) => entry.into_ref(),
        Entry::Vacant(entry) => {
            if first_accept {
                entry.insert(snapshot.clone());
            }

            return false;
        }
    };

    if snapshot.ts_venue.is_none() && previous.ts_venue.is_some() {
        return false;
    }

    snapshot.discard_older_terms(&previous);

    let changed = is_snapshot_updated(snapshot, &previous);
    previous.quantity = snapshot.quantity;
    previous.price = snapshot.price.or(previous.price);
    previous.trigger_price = snapshot.trigger_price.or(previous.trigger_price);
    previous.merge_timestamps(snapshot);
    changed
}

pub(crate) fn record_venue_order_id(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    state: &WsDispatchState,
) {
    state
        .pending_amend_requests
        .lock()
        .update_orders(client_order_id, |order| {
            if state
                .venue_order_ids
                .get(&venue_order_id)
                .is_none_or(|id| *id == client_order_id)
            {
                order.bound_venue_order_id.get_or_insert(venue_order_id);
            }
        });

    state
        .order_venue_ids
        .insert(client_order_id, venue_order_id);
    state
        .venue_order_ids
        .insert(venue_order_id, client_order_id);
}

pub(crate) fn record_venue_order_id_if_consistent(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    state: &WsDispatchState,
) {
    let (current_venue, current_client) = state.order_binding(client_order_id, venue_order_id);
    if current_venue.is_none_or(|id| id == venue_order_id)
        && current_client.is_none_or(|id| id == client_order_id)
    {
        record_venue_order_id(client_order_id, venue_order_id, state);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "acceptance and trigger events share the tracked order context"
)]
pub(crate) fn ensure_order_events(
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    triggered: bool,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    ensure_accepted_emitted(
        client_order_id,
        account_id,
        venue_order_id,
        identity,
        ts_init,
        state,
        emitter,
    );

    if triggered {
        emit_triggered(
            client_order_id,
            account_id,
            venue_order_id,
            identity,
            ts_init,
            state,
            emitter,
        );
    }
}

fn emit_triggered(
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    if !TRIGGERABLE_ORDER_TYPES.contains(&identity.order_type)
        || state.filled_orders.contains(&client_order_id)
        || (!state.insert_triggered(client_order_id)
            && BybitProductType::from_suffix(identity.instrument_id.symbol.as_str())
                == Some(BybitProductType::Spot))
    {
        return;
    }

    let triggered = OrderTriggered::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        UUID4::new(),
        ts_init,
        ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        None,
    );

    emitter.send_order_event(OrderEventAny::Triggered(triggered));
}

/// Synthesizes and emits `OrderAccepted` if one has not yet been emitted for
/// this order. Handles fast-filling orders that skip the `New` state on Bybit.
fn ensure_accepted_emitted(
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    ts_init: UnixNanos,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    record_venue_order_id(client_order_id, venue_order_id, state);
    if state.emitted_accepted.contains(&client_order_id) {
        return;
    }

    // A private acceptance won the race, so the REST timestamp cannot suppress earlier amendments
    if TRIGGERABLE_ORDER_TYPES.contains(&identity.order_type)
        && BybitProductType::from_suffix(identity.instrument_id.symbol.as_str())
            == Some(BybitProductType::Spot)
        && let Some(mut snapshot) = state.order_snapshots.get_mut(&client_order_id)
    {
        snapshot.ts_venue = None;
        snapshot.ts_price = None;
        snapshot.ts_trigger_price = None;
    }

    state.insert_accepted(client_order_id);

    let accepted = OrderAccepted::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        venue_order_id,
        account_id,
        UUID4::new(),
        ts_init,
        ts_init,
        false,
        None,
    );
    emitter.send_order_event(OrderEventAny::Accepted(accepted));
}

pub(crate) fn cleanup_terminal_when_ready(
    client_order_id: ClientOrderId,
    terminal_qty: Quantity,
    state: &WsDispatchState,
) {
    state
        .terminal_order_quantities
        .insert(client_order_id, terminal_qty);
    if state.fast_execution && !fast_fill_is_terminal(client_order_id, state) {
        return;
    }

    cleanup_terminal(client_order_id, state);
}

fn record_fast_fill(client_order_id: ClientOrderId, last_qty: Quantity, state: &WsDispatchState) {
    let mut overflow = false;
    state
        .fast_filled_quantities
        .entry(client_order_id)
        .and_modify(|total| {
            if let Some(new_total) = total.checked_add(last_qty) {
                *total = new_total;
            } else {
                overflow = true;
            }
        })
        .or_insert(last_qty);

    if overflow {
        log::warn!("Fast fill quantity overflow for {client_order_id}, retaining order state");
        return;
    }

    if fast_fill_is_terminal(client_order_id, state) {
        cleanup_terminal(client_order_id, state);
    }
}

fn fast_fill_is_terminal(client_order_id: ClientOrderId, state: &WsDispatchState) -> bool {
    let Some(terminal_qty) = state.terminal_order_quantities.get(&client_order_id) else {
        return false;
    };

    if terminal_qty.is_zero() {
        return true;
    }

    state
        .fast_filled_quantities
        .get(&client_order_id)
        .is_some_and(|filled_qty| *filled_qty >= *terminal_qty)
}

/// Removes a terminal order from all tracking sets.
pub(crate) fn cleanup_terminal(client_order_id: ClientOrderId, state: &WsDispatchState) {
    if let Some((_, venue_order_id)) = state.order_venue_ids.remove(&client_order_id) {
        state.venue_order_ids.remove(&venue_order_id);
    }

    if state.order_identities.remove(&client_order_id).is_some() {
        state.terminal_order_ids.insert(client_order_id);
    }

    state.order_snapshots.remove(&client_order_id);
    state.emitted_accepted.remove(&client_order_id);
    state.triggered_orders.remove(&client_order_id);
    state.filled_orders.remove(&client_order_id);
    state.fast_filled_quantities.remove(&client_order_id);
    state.terminal_order_quantities.remove(&client_order_id);
    state.quote_market_fills.remove(&client_order_id);
    state.spot_repay_fills.remove(&client_order_id);
}

/// Tries to extract `orderLinkId` from the response data Value.
fn extract_order_link_id_from_data(data: &serde_json::Value) -> Option<ClientOrderId> {
    data.get("orderLinkId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ClientOrderId::new)
}

/// Tries to extract `orderId` from the response data Value.
fn extract_venue_order_id_from_data(data: &serde_json::Value) -> Option<VenueOrderId> {
    data.get("orderId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(VenueOrderId::new)
}

fn record_spot_repay_fill(
    client_order_id: ClientOrderId,
    quantity: Quantity,
    commission: Option<Money>,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
) {
    let Some(base_currency) = instrument.base_currency() else {
        return;
    };

    let base_fee = commission
        .filter(|fee| fee.currency.code == base_currency.code)
        .map_or(Decimal::ZERO, |fee| fee.as_decimal().max(Decimal::ZERO));

    let fill = SpotRepayFill { quantity, base_fee };
    state
        .spot_repay_fills
        .entry(client_order_id)
        .and_modify(|total| {
            total.quantity = total.quantity + fill.quantity;
            total.base_fee += fill.base_fee;
        })
        .or_insert(fill);
}

/// Enqueues an auto-repay for a fully-filled SPOT BUY.
fn enqueue_spot_repay(
    client_order_id: ClientOrderId,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
) {
    let Some(base_currency) = instrument.base_currency() else {
        return;
    };

    let Some((_, fill)) = state.spot_repay_fills.remove(&client_order_id) else {
        return;
    };

    state.enqueue_repay(RepayRequest {
        coin: base_currency.code,
        quantity: fill.quantity,
        base_fee: fill.base_fee,
        repayment_precision: fill.quantity.precision.max(base_currency.precision),
    });
}

#[cfg(test)]
mod tests {
    use ahash::AHashMap;
    use nautilus_common::messages::{ExecutionEvent, execution::ExecutionReport};
    use nautilus_core::{
        UnixNanos,
        time::{AtomicTime, get_atomic_clock_realtime},
    };
    use nautilus_live::{emitter::ExecutionEventEmitter, testing::ExecutionHarness};
    use nautilus_model::{
        accounts::MarginAccount,
        enums::{AccountType, OrderSide, OrderStatus, OrderType, TimeInForce},
        events::{OrderEventAny, OrderPendingUpdate},
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TraderId, VenueOrderId,
        },
        instruments::{Instrument, InstrumentAny},
        orders::{Order, builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        reports::FillReport,
        types::{Currency, fixed::FIXED_PRECISION},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::{
            enums::{
                BybitExecType, BybitMarketUnit, BybitOrderSide, BybitOrderType, BybitProductType,
                BybitStopOrderType,
            },
            parse::{
                parse_inverse_instrument, parse_linear_instrument, parse_option_instrument,
                parse_order_status_report, parse_spot_instrument,
            },
            testing::{eth_option_instrument, load_test_json},
        },
        http::models::{
            BybitInstrumentInverseResponse, BybitInstrumentLinearResponse,
            BybitInstrumentOptionResponse, BybitInstrumentSpotResponse, BybitOpenOrdersResponse,
        },
        websocket::messages::{
            BybitWsAccountExecutionFastMsg, BybitWsAccountExecutionMsg, BybitWsAccountOrderMsg,
            BybitWsMessage, BybitWsOrderResponse,
        },
    };

    fn linear_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        parse_linear_instrument(instrument, ts, ts).unwrap()
    }

    fn spot_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_spot.json");
        let response: BybitInstrumentSpotResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        parse_spot_instrument(instrument, ts, ts).unwrap()
    }

    fn xrpusdc_spot_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_spot.json");
        let mut response: BybitInstrumentSpotResponse = serde_json::from_str(&json).unwrap();
        let instrument = &mut response.result.list[0];
        instrument.symbol = Ustr::from("XRPUSDC");
        instrument.base_coin = Ustr::from("XRP");
        instrument.quote_coin = Ustr::from("USDC");
        instrument.lot_size_filter.base_precision = "0.01".to_string();
        instrument.price_filter.tick_size = "0.0001".to_string();
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        parse_spot_instrument(instrument, ts, ts).unwrap()
    }

    fn inverse_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_inverse.json");
        let response: BybitInstrumentInverseResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        parse_inverse_instrument(instrument, ts, ts).unwrap()
    }

    fn option_instrument_with_distinct_settlement() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_option_symbol_id.json");
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        parse_option_instrument(instrument, ts, ts).unwrap()
    }

    fn build_instruments(instruments: &[InstrumentAny]) -> AHashMap<Ustr, InstrumentAny> {
        let mut map = AHashMap::new();
        for inst in instruments {
            map.insert(inst.id().symbol.inner(), inst.clone());
        }

        map
    }

    fn test_account_id() -> AccountId {
        AccountId::from("BYBIT-001")
    }

    fn create_emitter() -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let clock = get_atomic_clock_realtime();
        let trader_id = TraderId::from("TESTER-001");
        let account_id = test_account_id();
        let mut emitter =
            ExecutionEventEmitter::new(clock, trader_id, account_id, AccountType::Margin, None);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(tx);
        (emitter, rx)
    }

    fn default_identity() -> OrderIdentity {
        OrderIdentity {
            instrument_id: InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
            strategy_id: StrategyId::from("S-001"),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
            venue_position_id: None,
        }
    }

    #[rstest]
    fn test_quote_recovered_execution_cannot_fall_through_after_cleanup() {
        let instrument = spot_instrument();
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("6"))
            .quote_quantity(true)
            .build();

        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            None,
            None,
            None,
            Some(Quantity::from("0.001")),
            None,
            None,
            None,
            Some(test_account_id()),
        ) else {
            unreachable!()
        };

        let dispatch = |fill| {
            dispatch_quote_market_fill(
                order.client_order_id(),
                QuoteMarketFill::Standard(fill, true),
                &instrument,
                &state,
                &emitter,
            )
        };

        assert!(dispatch(fill.clone()).is_some());
        state.insert_execution(fill.trade_id);
        assert!(dispatch(fill).is_none());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::base_fee("BTC", "0.0000015", "0.0000025", "0.000004")]
    #[case::base_rebate("BTC", "-0.0000015", "-0.0000025", "0")]
    #[case::quote_fee("USDT", "0.075", "0.125", "0")]
    fn test_spot_repay_uses_accumulated_execution_quantity(
        #[case] fee_currency: &str,
        #[case] first_fee: &str,
        #[case] second_fee: &str,
        #[case] expected_base_fee: &str,
    ) {
        let instrument = spot_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();
        let (repay_tx, mut repay_rx) = tokio::sync::mpsc::unbounded_channel();
        state.set_repay_sender(repay_tx);

        let json = load_test_json("ws_account_execution.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["category"] = serde_json::Value::String("spot".to_string());
        value["data"][0]["symbol"] = serde_json::Value::String("BTCUSDT".to_string());
        value["data"][0]["side"] = serde_json::Value::String("Buy".to_string());
        value["data"][0]["orderType"] = serde_json::Value::String("Market".to_string());
        value["data"][0]["orderQty"] = serde_json::Value::String("100".to_string());
        value["data"][0]["execQty"] = serde_json::Value::String("0.0015".to_string());
        value["data"][0]["leavesQty"] = serde_json::Value::String("0.0025".to_string());
        value["data"][0]["execFee"] = serde_json::Value::String(first_fee.to_string());
        value["data"][0]["feeCurrency"] = serde_json::Value::String(fee_currency.to_string());

        let first: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_value(value.clone()).unwrap();
        let client_order_id = ClientOrderId::new(first.data[0].order_link_id);
        state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id: InstrumentId::from("BTCUSDT-SPOT.BYBIT"),
                order_type: OrderType::Market,
                ..default_identity()
            },
        );

        let first = BybitWsMessage::AccountExecution(first);

        for _ in 0..2 {
            dispatch_ws_message(
                &first,
                test_account_id(),
                &instruments,
                clock,
                &state,
                &emitter,
            );
        }

        assert!(repay_rx.try_recv().is_err());

        value["data"][0]["execId"] = serde_json::Value::String("second-execution".to_string());
        value["data"][0]["execQty"] = serde_json::Value::String("0.0025".to_string());
        value["data"][0]["leavesQty"] = serde_json::Value::String("0".to_string());
        value["data"][0]["execFee"] = serde_json::Value::String(second_fee.to_string());
        let second: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_value(value).unwrap();

        let second = BybitWsMessage::AccountExecution(second);

        for _ in 0..2 {
            dispatch_ws_message(
                &second,
                test_account_id(),
                &instruments,
                clock,
                &state,
                &emitter,
            );
        }

        let repay = repay_rx.try_recv().expect("expected a repay request");
        assert_eq!(repay.coin, "BTC");
        assert_eq!(repay.quantity, Quantity::from("0.0040"));
        assert_eq!(
            repay.base_fee,
            expected_base_fee.parse::<Decimal>().unwrap()
        );
        assert_eq!(repay.repayment_precision, 8);
        assert!(repay_rx.try_recv().is_err());

        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        for (trade_id, last_qty) in [
            ("0ab1bdf7-4219-438b-b30a-32ec863018f7", "0.0015"),
            ("second-execution", "0.0025"),
        ] {
            let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = rx.try_recv().unwrap()
            else {
                panic!("expected Filled for {trade_id}");
            };

            assert_eq!(filled.trade_id, TradeId::from(trade_id));
            assert_eq!(filled.last_qty, Quantity::from(last_qty));
        }

        assert!(rx.try_recv().is_err());
    }

    fn spot_execution_msg(
        client_order_id: &str,
        venue_order_id: &str,
        trade_id: &str,
        side: &str,
        exec_qty: &str,
        leaves_qty: &str,
    ) -> BybitWsAccountExecutionMsg {
        let mut value: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_account_execution.json")).unwrap();
        let exec = &mut value["data"][0];
        exec["category"] = "spot".into();
        exec["orderLinkId"] = client_order_id.into();
        exec["orderId"] = venue_order_id.into();
        exec["execId"] = trade_id.into();
        exec["side"] = side.into();
        exec["execQty"] = exec_qty.into();
        exec["leavesQty"] = leaves_qty.into();
        exec["execFee"] = "0.0000015".into();
        exec["feeCurrency"] = "BTC".into();
        serde_json::from_value(value).unwrap()
    }

    fn spot_stop_message(status: &str, filled_qty: &str) -> BybitWsMessage {
        let mut msg = order_msg("spot-stop", status, filled_qty);
        let order = &mut msg.data[0];
        order.category = BybitProductType::Spot;
        order.stop_order_type = BybitStopOrderType::Stop;
        order.trigger_price = "51000.1".to_string();
        order.last_price_on_created = Ustr::from("49000.2");
        BybitWsMessage::AccountOrder(msg)
    }

    #[rstest]
    #[case::triggered("Triggered", "0")]
    #[case::post_only("Cancelled", "0")]
    #[case::active("New", "0")]
    #[case::partial("PartiallyFilled", "0.1")]
    #[case::filled("Filled", "0.5")]
    #[case::partial_cancel("PartiallyFilledCanceled", "0.1")]
    #[case::partial_reject("Rejected", "0.1")]
    fn test_spot_stop_trigger_on_first_active_update(
        #[case] status: &str,
        #[case] filled_qty: &str,
    ) {
        let instrument = spot_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        let cid = ClientOrderId::from("spot-stop");
        let vid = VenueOrderId::from("ord-1");
        state.order_identities.insert(
            cid,
            OrderIdentity {
                instrument_id: instrument.id(),
                order_type: OrderType::StopLimit,
                ..default_identity()
            },
        );

        let dispatch = |message: &BybitWsMessage| {
            dispatch_ws_message(
                message,
                test_account_id(),
                &instruments,
                get_atomic_clock_realtime(),
                &state,
                &emitter,
            );
        };

        dispatch(&spot_stop_message("Untriggered", "0"));

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = rx.try_recv().unwrap()
        else {
            panic!("expected acceptance");
        };

        assert_eq!(accepted.client_order_id, cid);
        assert_eq!(accepted.venue_order_id, vid);
        assert!(rx.try_recv().is_err());

        let mut update = spot_stop_message(status, filled_qty);

        if status == "Cancelled"
            && let BybitWsMessage::AccountOrder(msg) = &mut update
        {
            msg.data[0].reject_reason = Ustr::from("EC_PostOnlyWillTakeLiquidity");
        }

        dispatch(&update);

        let ExecutionEvent::Order(OrderEventAny::Triggered(triggered)) = rx.try_recv().unwrap()
        else {
            panic!("expected trigger");
        };

        assert_eq!(triggered.client_order_id, cid);
        assert_eq!(triggered.venue_order_id, Some(vid));
        assert_eq!(triggered.account_id, Some(test_account_id()));
        assert_eq!(triggered.instrument_id, instrument.id());
        assert_eq!(triggered.strategy_id, StrategyId::from("S-001"));

        if matches!(status, "Rejected" | "PartiallyFilledCanceled") {
            let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = rx.try_recv().unwrap()
            else {
                panic!("expected cancellation");
            };

            assert_eq!(canceled.client_order_id, cid);
            assert_eq!(canceled.venue_order_id, Some(vid));
            assert!(state.order_was_terminal(cid));
        } else if status == "Cancelled" {
            let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = rx.try_recv().unwrap()
            else {
                panic!("expected post-only rejection");
            };

            assert!(rejected.due_post_only);
            assert_eq!(rejected.client_order_id, cid);
            assert_eq!(rejected.reason, "EC_PostOnlyWillTakeLiquidity");
        }

        dispatch(&spot_stop_message("Triggered", "0"));
        dispatch(&spot_stop_message("New", "0"));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::stop_limit(OrderType::StopLimit, true)]
    #[case::limit_if_touched(OrderType::LimitIfTouched, true)]
    #[case::stop_market(OrderType::StopMarket, false)]
    #[case::market_if_touched(OrderType::MarketIfTouched, false)]
    fn test_spot_stop_fill_before_status(
        #[case] order_type: OrderType,
        #[case] triggerable: bool,
        #[values(false, true)] fast: bool,
    ) {
        let instrument = spot_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::new(fast);
        cache_fee_rates(&state, &instrument);
        let cid = ClientOrderId::from("spot-stop");
        let vid = VenueOrderId::from("ord-1");
        state.order_identities.insert(
            cid,
            OrderIdentity {
                instrument_id: instrument.id(),
                order_type,
                ..default_identity()
            },
        );

        let message = if fast {
            let mut msg = fast_execution_msg(false, cid.as_str());
            msg.data[0].category = BybitProductType::Spot;
            BybitWsMessage::AccountExecutionFast(msg)
        } else {
            let mut msg =
                spot_execution_msg(cid.as_str(), vid.as_str(), "fill-1", "Buy", "0.5", "0");

            if triggerable {
                msg.data[0].order_type = BybitOrderType::Limit;
            }

            BybitWsMessage::AccountExecution(msg)
        };

        for _ in 0..2 {
            dispatch_ws_message(
                &message,
                test_account_id(),
                &instruments,
                get_atomic_clock_realtime(),
                &state,
                &emitter,
            );
        }

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = rx.try_recv().unwrap()
        else {
            panic!("expected acceptance");
        };

        assert_eq!(accepted.client_order_id, cid);
        assert_eq!(accepted.venue_order_id, vid);

        if triggerable {
            let ExecutionEvent::Order(OrderEventAny::Triggered(triggered)) = rx.try_recv().unwrap()
            else {
                panic!("expected trigger");
            };

            assert_eq!(triggered.client_order_id, cid);
            assert_eq!(triggered.venue_order_id, Some(vid));
        }

        let event = rx.try_recv().unwrap();
        if fast {
            let ExecutionEvent::Report(ExecutionReport::Fill(report)) = event else {
                panic!("expected fast fill report");
            };

            assert_eq!(report.client_order_id, Some(cid));
            assert_eq!(report.venue_order_id, vid);
            assert_eq!(report.trade_id, TradeId::from("fast-1"));
            assert_eq!(report.last_qty, Quantity::from("0.5"));
        } else {
            let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = event else {
                panic!("expected fill event");
            };

            assert_eq!(filled.client_order_id, cid);
            assert_eq!(filled.venue_order_id, vid);
            assert_eq!(filled.order_type, order_type);
            assert_eq!(filled.trade_id, TradeId::from("fill-1"));
            assert_eq!(filled.last_qty, Quantity::from("0.5"));
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_spot_execution_parse_failure_allows_valid_replay() {
        let instrument = spot_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        let (repay_tx, mut repay_rx) = tokio::sync::mpsc::unbounded_channel();
        state.set_repay_sender(repay_tx);
        state.order_identities.insert(
            ClientOrderId::from("buy-1"),
            OrderIdentity {
                instrument_id: instrument.id(),
                ..default_identity()
            },
        );

        let valid = spot_execution_msg("buy-1", "venue-1", "trade-1", "Buy", "0.0015", "0");
        let mut invalid = valid.clone();
        invalid.data[0].exec_fee = "invalid".to_string();

        for msg in [invalid, valid.clone(), valid] {
            dispatch_ws_message(
                &BybitWsMessage::AccountExecution(msg),
                test_account_id(),
                &instruments,
                get_atomic_clock_realtime(),
                &state,
                &emitter,
            );
        }

        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = rx.try_recv().unwrap() else {
            panic!("expected Filled");
        };

        assert_eq!(filled.trade_id, TradeId::from("trade-1"));
        assert_eq!(filled.last_qty, Quantity::from("0.0015"));
        assert!(rx.try_recv().is_err());

        let repay = repay_rx.try_recv().unwrap();
        assert_eq!(repay.quantity, Quantity::from("0.0015"));
        assert_eq!(repay.base_fee, dec!(0.0000015));
        assert!(repay_rx.try_recv().is_err());
    }

    #[rstest]
    fn test_spot_execution_send_failure_allows_replay() {
        let instrument = spot_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (mut emitter, _) = create_emitter();
        let state = WsDispatchState::default();
        let (repay_tx, mut repay_rx) = tokio::sync::mpsc::unbounded_channel();
        state.set_repay_sender(repay_tx);
        state.order_identities.insert(
            ClientOrderId::from("buy-1"),
            OrderIdentity {
                instrument_id: instrument.id(),
                ..default_identity()
            },
        );

        let dispatch = |emitter: &ExecutionEventEmitter, trade_id, exec_qty, leaves_qty| {
            dispatch_ws_message(
                &BybitWsMessage::AccountExecution(spot_execution_msg(
                    "buy-1", "venue-1", trade_id, "Buy", exec_qty, leaves_qty,
                )),
                test_account_id(),
                &instruments,
                get_atomic_clock_realtime(),
                &state,
                emitter,
            );
        };

        dispatch(&emitter, "trade-1", "0.0015", "0.0025");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(tx);
        dispatch(&emitter, "trade-1", "0.0015", "0.0025");
        dispatch(&emitter, "trade-2", "0.0025", "0");

        let fills: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
                    Some((filled.trade_id, filled.last_qty))
                }
                _ => None,
            })
            .collect();

        assert_eq!(
            fills,
            vec![
                (TradeId::from("trade-1"), Quantity::from("0.0015")),
                (TradeId::from("trade-2"), Quantity::from("0.0025")),
            ]
        );
        let repay = repay_rx.try_recv().unwrap();
        assert_eq!(repay.quantity, Quantity::from("0.0040"));
        assert_eq!(repay.base_fee, dec!(0.0000030));
        assert!(repay_rx.try_recv().is_err());
    }

    #[rstest]
    fn test_spot_orders_sharing_execution_id_each_fill_once(#[values(1, 3)] batch_size: usize) {
        let instrument = spot_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        let (repay_tx, mut repay_rx) = tokio::sync::mpsc::unbounded_channel();
        state.set_repay_sender(repay_tx);

        let orders = [
            ("buy-1", "venue-1", "Buy", OrderSide::Buy, "0.0015"),
            ("buy-2", "venue-2", "Buy", OrderSide::Buy, "0.0025"),
            ("sell-1", "venue-3", "Sell", OrderSide::Sell, "0.0040"),
        ];

        for (client_order_id, _, _, order_side, _) in orders {
            state.order_identities.insert(
                ClientOrderId::from(client_order_id),
                OrderIdentity {
                    instrument_id: instrument.id(),
                    order_side,
                    ..default_identity()
                },
            );
        }

        for _ in 0..2 {
            for batch in orders.chunks(batch_size) {
                let mut messages = batch.iter().map(|(cid, venue_id, side, _, qty)| {
                    spot_execution_msg(cid, venue_id, "shared-trade", side, qty, "0")
                });

                let mut msg = messages.next().unwrap();
                msg.data.extend(messages.flat_map(|msg| msg.data));

                dispatch_ws_message(
                    &BybitWsMessage::AccountExecution(msg),
                    test_account_id(),
                    &instruments,
                    get_atomic_clock_realtime(),
                    &state,
                    &emitter,
                );
            }
        }

        for (client_order_id, _, _, order_side, qty) in orders {
            assert!(matches!(
                rx.try_recv().unwrap(),
                ExecutionEvent::Order(OrderEventAny::Accepted(_))
            ));

            let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = rx.try_recv().unwrap()
            else {
                panic!("expected Filled for {client_order_id}");
            };

            assert_eq!(filled.client_order_id, ClientOrderId::from(client_order_id));
            assert_eq!(filled.trade_id, TradeId::from("shared-trade"));
            assert_eq!(filled.order_side, order_side);
            assert_eq!(filled.last_qty, Quantity::from(qty));
        }

        assert!(rx.try_recv().is_err());

        for qty in ["0.0015", "0.0025"] {
            assert_eq!(repay_rx.try_recv().unwrap().quantity, Quantity::from(qty));
        }

        assert!(repay_rx.try_recv().is_err());
    }

    #[rstest]
    fn test_recorded_spot_execution_without_order_id_is_ignored() {
        let instrument = spot_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        state.insert_execution(TradeId::from("trade-1"));
        let msg = spot_execution_msg("buy-1", "", "trade-1", "Buy", "0.0015", "0");

        dispatch_ws_message(
            &BybitWsMessage::AccountExecution(msg),
            test_account_id(),
            &instruments,
            get_atomic_clock_realtime(),
            &state,
            &emitter,
        );

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_untracked_spot_execution_replay_emits_each_fill_report() {
        let instrument = spot_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        let msg = BybitWsMessage::AccountExecution(spot_execution_msg(
            "external-1",
            "venue-1",
            "trade-1",
            "Buy",
            "0.0015",
            "0",
        ));

        for _ in 0..2 {
            dispatch_ws_message(
                &msg,
                test_account_id(),
                &instruments,
                get_atomic_clock_realtime(),
                &state,
                &emitter,
            );

            let ExecutionEvent::Report(ExecutionReport::Fill(report)) = rx.try_recv().unwrap()
            else {
                panic!("expected FillReport");
            };

            assert_eq!(report.trade_id, TradeId::from("trade-1"));
            assert_eq!(report.last_qty, Quantity::from("0.0015"));
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_tracked_canceled_order_emits_accepted_then_canceled() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        // Fixture has orderStatus=Cancelled
        let json = load_test_json("ws_account_order.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();

        if let Some(order) = msg.data.first()
            && !order.order_link_id.is_empty()
        {
            let cid = ClientOrderId::new(order.order_link_id);
            state.order_identities.insert(cid, default_identity());
        }

        let ws_msg = BybitWsMessage::AccountOrder(msg);
        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        // First: synthesized Accepted
        let event1 = rx.try_recv().unwrap();
        assert!(
            matches!(event1, ExecutionEvent::Order(OrderEventAny::Accepted(ref a)) if a.strategy_id == StrategyId::from("S-001")),
            "Expected Accepted, found {event1:?}"
        );

        // Second: Canceled (from Cancelled status)
        let event2 = rx.try_recv().unwrap();
        assert!(
            matches!(event2, ExecutionEvent::Order(OrderEventAny::Canceled(_))),
            "Expected Canceled, found {event2:?}"
        );
    }

    #[rstest]
    fn test_dispatch_tracked_post_only_cancel_emits_rejected() {
        const BYBIT_POST_ONLY_REJECT_REASON: &str = "EC_PostOnlyWillTakeLiquidity";

        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        // Bybit reports a post-only order that would take liquidity as
        // orderStatus=Cancelled with rejectReason=EC_PostOnlyWillTakeLiquidity.
        let json = load_test_json("ws_account_order.json");
        let mut msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();

        let order = msg.data.first_mut().expect("fixture has an order");
        order.reject_reason = Ustr::from(BYBIT_POST_ONLY_REJECT_REASON);
        order.cum_exec_qty = "0".to_string();
        let cid = ClientOrderId::new(order.order_link_id);
        state.order_identities.insert(cid, default_identity());

        let ws_msg = BybitWsMessage::AccountOrder(msg);
        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event else {
            panic!("Expected Rejected, found {event:?}");
        };

        assert!(rejected.due_post_only);
        assert_eq!(rejected.reason, BYBIT_POST_ONLY_REJECT_REASON);
        assert_eq!(rejected.client_order_id, cid);
        assert!(rx.try_recv().is_err(), "expected only a single event");
    }

    #[rstest]
    fn test_dispatch_untracked_order_emits_report() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        let json = load_test_json("ws_account_order.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();

        // No identity registered → untracked
        let ws_msg = BybitWsMessage::AccountOrder(msg);
        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        let event = rx.try_recv().unwrap();
        assert!(matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::Order(_))
        ));
    }

    #[rstest]
    fn test_dispatch_tracked_execution_emits_order_filled() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        let json = load_test_json("ws_account_execution.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();

        // Register identity for the execution's orderLinkId
        if let Some(exec) = msg.data.first()
            && !exec.order_link_id.is_empty()
        {
            let cid = ClientOrderId::new(exec.order_link_id);
            state.order_identities.insert(cid, default_identity());
        }

        let ws_msg = BybitWsMessage::AccountExecution(msg);
        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        // First event should be synthesized Accepted
        let event1 = rx.try_recv().unwrap();
        assert!(
            matches!(event1, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
            "Expected Accepted, found {event1:?}"
        );

        // Second event should be OrderFilled
        let event2 = rx.try_recv().unwrap();
        match event2 {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
                assert_eq!(filled.strategy_id, StrategyId::from("S-001"));
                assert_eq!(filled.order_side, OrderSide::Buy);
                assert_eq!(filled.order_type, OrderType::Limit);
            }
            other => panic!("Expected Filled event, found {other:?}"),
        }
    }

    #[rstest]
    fn test_dispatch_terminal_execution_send_failure_allows_replay() {
        let instruments = build_instruments(&[linear_instrument()]);
        let (mut emitter, _) = create_emitter();
        let state = WsDispatchState::default();
        let mut msg: BybitWsAccountExecutionMsg =
            serde_json::from_str(&load_test_json("ws_account_execution.json")).unwrap();
        let cid = ClientOrderId::new(msg.data[0].order_link_id);
        let trade_id = TradeId::from(msg.data[0].exec_id.as_str());
        let mut other = msg.data[0].clone();
        other.order_link_id = Ustr::from("other-order");
        other.order_id = Ustr::from("other-venue");
        let other_cid = ClientOrderId::new(other.order_link_id);
        let mut malformed = msg.data[0].clone();
        malformed.exec_fee = "invalid".to_string();
        msg.data.insert(0, malformed);
        msg.data.push(other);
        let message = BybitWsMessage::AccountExecution(msg);

        for id in [cid, other_cid] {
            state.order_identities.insert(id, default_identity());
            state.insert_accepted(id);
        }

        let dispatch = |emitter: &ExecutionEventEmitter| {
            dispatch_ws_message(
                &message,
                test_account_id(),
                &instruments,
                get_atomic_clock_realtime(),
                &state,
                emitter,
            );
        };

        dispatch(&emitter);
        assert!(!state.order_was_terminal(cid));
        assert!(!state.filled_orders.contains(&cid));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(tx);
        dispatch(&emitter);

        for id in [cid, other_cid] {
            let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = rx.try_recv().unwrap() else {
                panic!("expected a tracked fill on replay");
            };

            assert_eq!(fill.client_order_id, id);
            assert_eq!(fill.trade_id, trade_id);
            assert!(state.order_was_terminal(id));
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::terminal_first(true)]
    #[case::terminal_last(false)]
    fn test_dispatch_tracked_execution_batch(
        #[case] terminal_first: bool,
        #[values(false, true)] spot: bool,
    ) {
        let instrument = if spot {
            spot_instrument()
        } else {
            linear_instrument()
        };

        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        let (repay_tx, mut repay_rx) = tokio::sync::mpsc::unbounded_channel();
        state.set_repay_sender(repay_tx);

        let mut msg: BybitWsAccountExecutionMsg =
            serde_json::from_str(&load_test_json("ws_account_execution.json")).unwrap();
        let terminal = &mut msg.data[0];
        terminal.side = BybitOrderSide::Buy;
        terminal.order_qty = "0.75".to_string();

        if spot {
            terminal.category = BybitProductType::Spot;
            terminal.fee_currency = Ustr::from("BTC");
            terminal.exec_fee = "0.000275".to_string();
        }

        let cid = ClientOrderId::new(terminal.order_link_id);
        let venue_order_id = VenueOrderId::new(terminal.order_id);

        let identity = OrderIdentity {
            instrument_id: instrument.id(),
            order_type: OrderType::Market,
            ..default_identity()
        };

        let other = ClientOrderId::from("other-order");
        state.order_identities.insert(cid, identity.clone());
        state.order_identities.insert(other, identity.clone());

        let mut order = OrderTestBuilder::new(identity.order_type)
            .trader_id(emitter.trader_id())
            .strategy_id(identity.strategy_id)
            .instrument_id(instrument.id())
            .client_order_id(cid)
            .side(identity.order_side)
            .quantity(Quantity::from("0.750"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, test_account_id());
        order.apply(submitted).unwrap();

        let mut partial = terminal.clone();
        partial.exec_id = "partial".to_string();
        partial.exec_qty = "0.25".to_string();
        partial.leaves_qty = "0.5".to_string();
        partial.exec_fee = if spot { "0.0001375" } else { "13.18626375" }.to_string();
        partial.exec_value = "23975.025".to_string();
        msg.data.insert(usize::from(terminal_first), partial);
        let duplicate = msg.data[0].clone();
        msg.data.push(duplicate);

        let dispatch = |msg| {
            dispatch_ws_message(
                &BybitWsMessage::AccountExecution(msg),
                test_account_id(),
                &instruments,
                get_atomic_clock_realtime(),
                &state,
                &emitter,
            );
        };

        dispatch(msg.clone());

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = rx.try_recv().unwrap()
        else {
            panic!("expected Accepted before batch fills");
        };

        order.apply(OrderEventAny::Accepted(accepted)).unwrap();

        for exec in &msg.data[..2] {
            let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = rx.try_recv().unwrap() else {
                panic!("expected tracked fill for {}", exec.exec_id);
            };

            assert_eq!(fill.trade_id, TradeId::from(exec.exec_id.as_str()));
            assert_eq!(fill.client_order_id, cid);
            assert_eq!(fill.venue_order_id, venue_order_id);
            assert_eq!(fill.strategy_id, identity.strategy_id);
            assert_eq!(fill.instrument_id, instrument.id());
            assert_eq!(fill.last_qty, Quantity::from(exec.exec_qty.as_str()));
            order.apply(OrderEventAny::Filled(fill)).unwrap();
        }

        if spot {
            let repay = repay_rx.try_recv().unwrap();
            assert_eq!(repay.coin, "BTC");
            assert_eq!(repay.quantity, Quantity::from("0.75"));
            assert_eq!(repay.base_fee, dec!(0.0004125));
            assert_eq!(repay.repayment_precision, 8);
        }

        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty(), Quantity::from("0.750"));
        assert!(rx.try_recv().is_err());
        assert!(state.order_was_terminal(cid));
        assert!(!state.order_identities.contains_key(&cid));
        assert!(!state.order_venue_ids.contains_key(&cid));
        assert!(!state.venue_order_ids.contains_key(&venue_order_id));
        assert!(state.order_identities.contains_key(&other));
        assert!(!state.order_was_terminal(other));

        msg.data.truncate(1);
        msg.data[0].exec_id = "late".to_string();
        dispatch(msg);

        let ExecutionEvent::Report(ExecutionReport::Fill(report)) = rx.try_recv().unwrap() else {
            panic!("expected a recovery report for a late execution");
        };

        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.venue_order_id, venue_order_id);
        assert_eq!(report.trade_id, TradeId::from("late"));
        assert!(rx.try_recv().is_err());
        assert!(repay_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::commission_overflow("execFee", "9999999999999999999999999999")]
    #[case::commission_parse("execFee", "invalid")]
    #[case::qty("execQty", "invalid")]
    #[case::price("execPrice", "invalid")]
    #[case::timestamp("execTime", "invalid")]
    #[case::trade_id("execId", "")]
    fn test_dispatch_invalid_execution_preserves_state(
        #[case] field: &str,
        #[case] value: &str,
        #[values(false, true)] spot: bool,
    ) {
        let instrument = if spot {
            spot_instrument()
        } else {
            linear_instrument()
        };

        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        let (repay_tx, mut repay_rx) = tokio::sync::mpsc::unbounded_channel();
        state.set_repay_sender(repay_tx);
        let mut payload: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_account_execution.json")).unwrap();
        payload["data"][0][field] = serde_json::Value::String(value.to_string());
        payload["data"][0]["side"] = serde_json::Value::String("Buy".to_string());
        if spot {
            payload["data"][0]["category"] = serde_json::Value::String("spot".to_string());
        }

        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_value(payload).unwrap();
        let cid = ClientOrderId::new(msg.data[0].order_link_id);

        let identity = OrderIdentity {
            instrument_id: instrument.id(),
            venue_position_id: Some(PositionId::from("P-001")),
            ..default_identity()
        };

        state.order_identities.insert(cid, identity.clone());
        state.order_snapshots.insert(
            cid,
            OrderStateSnapshot {
                quantity: Quantity::from("0.500"),
                price: Some(Price::from("95900.1")),
                trigger_price: Some(Price::from("95800.2")),
                ..Default::default()
            },
        );

        state.insert_triggered(cid);

        dispatch_ws_message(
            &BybitWsMessage::AccountExecution(msg),
            test_account_id(),
            &instruments,
            get_atomic_clock_realtime(),
            &state,
            &emitter,
        );

        assert!(rx.try_recv().is_err());
        assert!(repay_rx.try_recv().is_err());
        assert!(state.emitted_accepted.is_empty());
        assert!(state.filled_orders.is_empty());
        assert!(state.spot_repay_fills.is_empty());
        assert!(state.pending_requests.is_empty());
        assert_eq!(state.triggered_orders.len(), 1);
        assert!(state.triggered_orders.contains(&cid));
        assert_eq!(state.order_identities.len(), 1);
        let retained = state.order_identities.get(&cid).unwrap();
        assert_eq!(retained.instrument_id, identity.instrument_id);
        assert_eq!(retained.strategy_id, identity.strategy_id);
        assert_eq!(retained.order_side, identity.order_side);
        assert_eq!(retained.order_type, identity.order_type);
        assert_eq!(retained.venue_position_id, identity.venue_position_id);
        assert_eq!(state.order_snapshots.len(), 1);
        let snapshot = state.order_snapshots.get(&cid).unwrap();
        assert_eq!(snapshot.quantity, Quantity::from("0.500"));
        assert_eq!(snapshot.price, Some(Price::from("95900.1")));
        assert_eq!(snapshot.trigger_price, Some(Price::from("95800.2")));
    }

    #[rstest]
    #[case::partial("0.5", "1.000", OrderStatus::PartiallyFilled)]
    #[case::terminal("0", "0.500", OrderStatus::Filled)]
    fn test_dispatch_execution_commission_failure_recovery_and_replay(
        #[case] leaves_qty: &str,
        #[case] order_qty: &str,
        #[case] expected_status: OrderStatus,
    ) {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        let clock = AtomicTime::new(false, UnixNanos::new(1_746_270_400_400_000_000));
        let mut msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&load_test_json("ws_account_execution.json")).unwrap();
        msg.data[0].leaves_qty = leaves_qty.to_string();
        msg.data[0].side = BybitOrderSide::Buy;
        msg.data[0].exec_fee = "9999999999999999999999999999".to_string();
        let cid = ClientOrderId::new(msg.data[0].order_link_id);
        let identity = default_identity();
        state.order_identities.insert(cid, identity.clone());

        let harness = ExecutionHarness::new(
            emitter.trader_id(),
            *crate::common::consts::BYBIT_CLIENT_ID,
            test_account_id(),
            instrument.clone(),
        );
        let wallet: crate::websocket::messages::BybitWsAccountWalletMsg =
            serde_json::from_str(&load_test_json("ws_account_wallet.json")).unwrap();
        let account_state = parse_ws_account_state(
            &wallet.data[0],
            test_account_id(),
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let account = MarginAccount::new(account_state, false);
        harness
            .cache()
            .borrow_mut()
            .add_account(account.into())
            .unwrap();
        let mut order = OrderTestBuilder::new(identity.order_type)
            .trader_id(emitter.trader_id())
            .strategy_id(identity.strategy_id)
            .instrument_id(instrument.id())
            .client_order_id(cid)
            .side(identity.order_side)
            .quantity(Quantity::from(order_qty))
            .price(Price::from("94942.5"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, test_account_id());
        order.apply(submitted).unwrap();
        harness
            .cache()
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        dispatch_ws_message(
            &BybitWsMessage::AccountExecution(msg.clone()),
            test_account_id(),
            &instruments,
            &clock,
            &state,
            &emitter,
        );

        assert!(rx.try_recv().is_err());
        assert!(state.emitted_accepted.is_empty());
        assert!(state.filled_orders.is_empty());
        assert_eq!(state.order_identities.len(), 1);

        msg.data[0].exec_fee = "0.01234567".to_string();
        let message = BybitWsMessage::AccountExecution(msg);
        dispatch_ws_message(
            &message,
            test_account_id(),
            &instruments,
            &clock,
            &state,
            &emitter,
        );

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = rx.try_recv().unwrap()
        else {
            panic!("expected Accepted before Filled");
        };

        let expected_accepted = OrderAccepted::new(
            emitter.trader_id(),
            identity.strategy_id,
            instrument.id(),
            cid,
            VenueOrderId::from("9aac161b-8ed6-450d-9cab-c5cc67c21784"),
            test_account_id(),
            accepted.event_id,
            clock.get_time_ns(),
            clock.get_time_ns(),
            false,
            None,
        );
        assert_eq!(accepted, expected_accepted);
        harness
            .exec_engine()
            .borrow_mut()
            .process(&OrderEventAny::Accepted(accepted));

        let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = rx.try_recv().unwrap() else {
            panic!("expected Filled after Accepted");
        };

        let commission = Money::from("0.01234567 USDT");

        let expected_filled = OrderFilled::new(
            emitter.trader_id(),
            identity.strategy_id,
            instrument.id(),
            cid,
            VenueOrderId::from("9aac161b-8ed6-450d-9cab-c5cc67c21784"),
            test_account_id(),
            TradeId::from("0ab1bdf7-4219-438b-b30a-32ec863018f7"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("0.500"),
            Price::from("95900.1"),
            Currency::USDT(),
            LiquiditySide::Taker,
            filled.event_id,
            UnixNanos::new(1_746_270_400_353_000_000),
            clock.get_time_ns(),
            false,
            None,
            Some(commission),
            None,
            None,
        );
        assert_eq!(filled, expected_filled);
        assert!(rx.try_recv().is_err());
        harness
            .exec_engine()
            .borrow_mut()
            .process(&OrderEventAny::Filled(filled.clone()));
        let applied = harness.cache().borrow().order(&cid).unwrap().clone();
        assert_eq!(applied.status(), expected_status);
        assert_eq!(applied.filled_qty(), Quantity::from("0.500"));
        assert_eq!(
            applied.commissions().get(&Currency::USDT()),
            Some(&commission)
        );
        assert_eq!(applied.trade_ids(), vec![&filled.trade_id]);
        let position_id = *harness.cache().borrow().position_id(&cid).unwrap();
        let position = harness
            .cache()
            .borrow()
            .position(&position_id)
            .unwrap()
            .clone();
        assert_eq!(position.quantity, Quantity::from("0.500"));
        assert_eq!(position.commissions(), vec![commission]);
        let mut expected_position_fill = filled.clone();
        expected_position_fill.position_id = Some(position_id);
        assert_eq!(position.events, vec![expected_position_fill]);

        dispatch_ws_message(
            &message,
            test_account_id(),
            &instruments,
            &clock,
            &state,
            &emitter,
        );
        let replay = rx.try_recv().unwrap();
        match replay {
            ExecutionEvent::Order(OrderEventAny::Filled(replayed)) => {
                let expected_replay = OrderFilled {
                    event_id: replayed.event_id,
                    ..filled.clone()
                };

                assert_eq!(replayed, expected_replay);
                assert_eq!(leaves_qty, "0.5");
                harness
                    .exec_engine()
                    .borrow_mut()
                    .process(&OrderEventAny::Filled(replayed));
            }
            ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                let expected_report = FillReport::new(
                    filled.account_id,
                    filled.instrument_id,
                    filled.venue_order_id,
                    filled.trade_id,
                    filled.order_side,
                    filled.last_qty,
                    filled.last_px,
                    commission,
                    filled.liquidity_side,
                    Some(cid),
                    None,
                    filled.ts_event,
                    filled.ts_init,
                    Some(report.report_id),
                );
                assert_eq!(*report, expected_report);
                assert_eq!(leaves_qty, "0");
                harness
                    .exec_engine()
                    .borrow_mut()
                    .reconcile_fill_report(&report);
            }
            other => panic!("unexpected replay: {other:?}"),
        }

        harness
            .exec_engine()
            .borrow_mut()
            .process(&OrderEventAny::Filled(filled));

        assert!(rx.try_recv().is_err());
        assert_eq!(
            serde_json::to_value(harness.cache().borrow().order(&cid).unwrap().clone()).unwrap(),
            serde_json::to_value(&applied).unwrap()
        );
        assert_eq!(
            serde_json::to_value(
                harness
                    .cache()
                    .borrow()
                    .position(&position_id)
                    .unwrap()
                    .clone()
            )
            .unwrap(),
            serde_json::to_value(&position).unwrap()
        );
    }

    #[rstest]
    fn parse_order_filled_uses_payload_fee_currency() {
        let instrument = linear_instrument();
        let (emitter, _rx) = create_emitter();

        let json = load_test_json("ws_account_execution.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();

        let mut exec = msg.data[0].clone();
        exec.fee_currency = Ustr::from("BTC");

        let filled = parse_order_filled(
            &exec,
            &instrument,
            &default_identity(),
            &emitter,
            test_account_id(),
            UnixNanos::default(),
        )
        .unwrap();

        let commission = filled.commission.expect("commission present");
        assert_eq!(commission.currency.code, "BTC");
    }

    #[rstest]
    #[case::spot_base_fee(BybitProductType::Spot, "BTC", "0.000001", "USDT")]
    #[case::spot_quote_fee(BybitProductType::Spot, "USDT", "0.1", "USDT")]
    #[case::linear_fee(BybitProductType::Linear, "USDT", "0.1", "USDT")]
    #[case::inverse_fee(BybitProductType::Inverse, "BTC", "0.000001", "USD")]
    #[case::spot_zero_fee(BybitProductType::Spot, "BTC", "0", "USDT")]
    #[case::inverse_rebate(BybitProductType::Inverse, "BTC", "-0.000001", "USD")]
    fn parse_order_filled_separates_price_and_commission_currencies(
        #[case] category: BybitProductType,
        #[case] fee_currency: &str,
        #[case] fee: &str,
        #[case] expected_price_currency: &str,
    ) {
        let instrument = match category {
            BybitProductType::Spot => spot_instrument(),
            BybitProductType::Linear => linear_instrument(),
            BybitProductType::Inverse => inverse_instrument(),
            _ => unreachable!("unsupported test product"),
        };

        let (emitter, _rx) = create_emitter();
        let json = load_test_json("ws_account_execution.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();
        let mut exec = msg.data[0].clone();
        exec.category = category;
        exec.symbol = instrument.raw_symbol().inner();
        exec.exec_qty = "1".to_string();
        exec.exec_fee = fee.to_string();
        exec.fee_currency = Ustr::from(fee_currency);

        let identity = OrderIdentity {
            instrument_id: instrument.id(),
            order_side: OrderSide::Sell,
            order_type: OrderType::Market,
            ..default_identity()
        };

        let filled = parse_order_filled(
            &exec,
            &instrument,
            &identity,
            &emitter,
            test_account_id(),
            UnixNanos::default(),
        )
        .unwrap();

        let commission = filled.commission.expect("commission present");
        assert_eq!(commission.currency.code, fee_currency);
        assert_eq!(commission.as_decimal(), fee.parse::<Decimal>().unwrap());
        assert_eq!(filled.currency.code, expected_price_currency);
    }

    #[rstest]
    fn test_dispatch_tracked_execution_preserves_venue_position_id() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        let json = load_test_json("ws_account_execution.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();
        let venue_position_id = PositionId::from("BTCUSDT-LINEAR.BYBIT-LONG");

        if let Some(exec) = msg.data.first()
            && !exec.order_link_id.is_empty()
        {
            let cid = ClientOrderId::new(exec.order_link_id);
            state.order_identities.insert(
                cid,
                OrderIdentity {
                    venue_position_id: Some(venue_position_id),
                    ..default_identity()
                },
            );
        }

        let ws_msg = BybitWsMessage::AccountExecution(msg);
        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        let _accepted = rx.try_recv().unwrap();
        let event = rx.try_recv().unwrap();
        match event {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
                assert_eq!(filled.position_id, Some(venue_position_id));
            }
            other => panic!("Expected Filled event, found {other:?}"),
        }
    }

    fn fee_rate(symbol: &str, base_coin: Option<&str>, maker: &str, taker: &str) -> BybitFeeRate {
        BybitFeeRate {
            symbol: Ustr::from(symbol),
            taker_fee_rate: taker.to_string(),
            maker_fee_rate: maker.to_string(),
            base_coin: base_coin.map(Ustr::from),
        }
    }

    #[rstest]
    fn test_cache_execution_fee_rates_scopes_products_and_fans_out_options() {
        let linear = linear_instrument();
        let spot = spot_instrument();
        let option_1 = option_instrument_with_distinct_settlement();
        let mut option_2 = option_instrument_with_distinct_settlement();

        let InstrumentAny::CryptoOption(ref mut option) = option_2 else {
            panic!("expected crypto option");
        };

        option.id = InstrumentId::from("BTC-30JUN25-110000-C-OPTION.BYBIT");
        let instruments = build_instruments(&[
            linear.clone(),
            spot.clone(),
            option_1.clone(),
            option_2.clone(),
        ]);
        let state = WsDispatchState::default();

        let linear_cached = cache_execution_fee_rates(
            &state,
            &instruments,
            BybitProductType::Linear,
            vec![fee_rate("BTCUSDT", None, "0.0001", "0.0006")],
        );
        assert_eq!(linear_cached, 1);
        assert_eq!(
            *state.fee_rates.get(&linear.id()).unwrap(),
            MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0006),)
        );
        assert!(!state.fee_rates.contains_key(&spot.id()));

        let spot_cached = cache_execution_fee_rates(
            &state,
            &instruments,
            BybitProductType::Spot,
            vec![fee_rate("BTCUSDT", None, "0.001", "0.002")],
        );
        assert_eq!(spot_cached, 1);
        assert_eq!(
            *state.fee_rates.get(&spot.id()).unwrap(),
            MakerTakerFeeRates::new(dec!(0.001), dec!(0.002),)
        );
        assert_eq!(
            *state.fee_rates.get(&linear.id()).unwrap(),
            MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0006),)
        );

        let option_cached = cache_execution_fee_rates(
            &state,
            &instruments,
            BybitProductType::Option,
            vec![fee_rate("", Some("BTC"), "0.0002", "0.0003")],
        );
        assert_eq!(option_cached, 2);
        assert!(state.fee_rates.contains_key(&option_1.id()));
        assert!(state.fee_rates.contains_key(&option_2.id()));
    }

    #[rstest]
    fn test_cache_execution_fee_rates_skips_malformed_rates() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let state = WsDispatchState::default();

        let cached = cache_execution_fee_rates(
            &state,
            &instruments,
            BybitProductType::Linear,
            vec![fee_rate("BTCUSDT", None, "invalid", "0.0006")],
        );

        assert_eq!(cached, 0);
        assert!(state.fee_rates.is_empty());
    }

    fn fast_execution_msg(is_maker: bool, order_link_id: &str) -> BybitWsAccountExecutionFastMsg {
        BybitWsAccountExecutionFastMsg {
            topic: Ustr::from("execution.fast"),
            id: String::new(),
            creation_time: 1_716_800_399_338,
            data: vec![BybitWsAccountExecutionFast {
                category: BybitProductType::Linear,
                symbol: Ustr::from("BTCUSDT"),
                exec_id: "fast-1".to_string(),
                exec_price: "50000.0".to_string(),
                exec_qty: "0.5".to_string(),
                order_id: Ustr::from("ord-1"),
                order_link_id: Ustr::from(order_link_id),
                side: BybitOrderSide::Buy,
                exec_time: "1716800399334".to_string(),
                is_maker,
                seq: 42,
            }],
        }
    }

    fn cache_fee_rates(state: &WsDispatchState, instrument: &InstrumentAny) {
        state.fee_rates.insert(
            instrument.id(),
            MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0006)),
        );
    }

    #[rstest]
    fn test_dispatch_tracked_fast_execution_preserves_venue_position_id() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();
        cache_fee_rates(&state, &instrument);
        let venue_position_id = PositionId::from("BTCUSDT-LINEAR.BYBIT-LONG");

        // Taker fast fill (orderLinkId populated) so the identity lookup hits.
        let msg = fast_execution_msg(false, "link-1");
        let cid = ClientOrderId::new(msg.data[0].order_link_id);
        state.order_identities.insert(
            cid,
            OrderIdentity {
                venue_position_id: Some(venue_position_id),
                ..default_identity()
            },
        );

        let ws_msg = BybitWsMessage::AccountExecutionFast(msg);
        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        // First event: synthesized OrderAccepted from the identity hit.
        let event1 = rx.try_recv().unwrap();
        assert!(
            matches!(event1, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
            "Expected Accepted, found {event1:?}",
        );

        // Second event: FillReport carrying the hedge venue_position_id.
        let event2 = rx.try_recv().unwrap();
        match event2 {
            ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                assert_eq!(report.venue_position_id, Some(venue_position_id));
                assert_eq!(report.client_order_id, Some(cid));
            }
            other => panic!("Expected FillReport, found {other:?}"),
        }
    }

    fn order_msg(
        order_link_id: &str,
        status: &str,
        cum_exec_qty: &str,
    ) -> crate::websocket::messages::BybitWsAccountOrderMsg {
        let json = load_test_json("ws_account_order.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["orderId"] = serde_json::Value::String("ord-1".to_string());
        value["data"][0]["orderLinkId"] = serde_json::Value::String(order_link_id.to_string());
        value["data"][0]["orderStatus"] = serde_json::Value::String(status.to_string());
        value["data"][0]["price"] = serde_json::Value::String("50000.0".to_string());
        value["data"][0]["qty"] = serde_json::Value::String("0.5".to_string());
        value["data"][0]["cumExecQty"] = serde_json::Value::String(cum_exec_qty.to_string());
        serde_json::from_value(value).unwrap()
    }

    fn assert_fast_state_cleared(state: &WsDispatchState, client_order_id: ClientOrderId) {
        assert!(!state.order_identities.contains_key(&client_order_id));
        assert!(!state.order_venue_ids.contains_key(&client_order_id));
        assert!(
            !state
                .venue_order_ids
                .contains_key(&VenueOrderId::from("ord-1"))
        );
        assert!(!state.filled_orders.contains(&client_order_id));
        assert!(!state.fast_filled_quantities.contains_key(&client_order_id));
        assert!(
            !state
                .terminal_order_quantities
                .contains_key(&client_order_id)
        );
        assert!(state.pending_fast_executions.is_empty());
    }

    #[rstest]
    #[case::absent(None, None)]
    #[case::null(Some(serde_json::Value::Null), None)]
    #[case::empty(Some(serde_json::json!("")), None)]
    #[case::unknown(Some(serde_json::json!("other")), None)]
    #[case::base(Some(serde_json::json!("baseCoin")), Some(BybitMarketUnit::BaseCoin))]
    #[case::quote(Some(serde_json::json!("quoteCoin")), Some(BybitMarketUnit::QuoteCoin))]
    fn test_order_response_market_unit(
        #[case] wire_value: Option<serde_json::Value>,
        #[case] expected: Option<BybitMarketUnit>,
    ) {
        let mut rest: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        let mut ws: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_account_order.json")).unwrap();

        if let Some(wire_value) = wire_value {
            rest["result"]["list"][0]["marketUnit"] = wire_value.clone();
            ws["data"][0]["marketUnit"] = wire_value;
        }

        let rest: BybitOpenOrdersResponse = serde_json::from_value(rest).unwrap();
        let ws: BybitWsAccountOrderMsg = serde_json::from_value(ws).unwrap();
        assert_eq!(rest.result.list[0].market_unit, expected);
        assert_eq!(ws.data[0].market_unit, expected);
    }

    #[rstest]
    #[case::executions_first(false, None)]
    #[case::status_first(true, None)]
    #[case::first_fill_then_rest(false, Some("trade-2"))]
    #[case::status_then_first_fill_then_rest(true, Some("trade-2"))]
    #[case::status_then_final_fill_then_rest(true, Some("trade-1"))]
    fn test_dispatch_quote_market_order_fills_in_base_units(
        #[case] status_first: bool,
        #[case] rest_trade: Option<&str>,
        #[values(false, true)] fast: bool,
        #[values("5", "20")] quote_qty: &str,
    ) {
        let instrument = spot_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let account_id = test_account_id();
        let state = WsDispatchState::new(fast);
        let (repay_tx, mut repay_rx) = tokio::sync::mpsc::unbounded_channel();
        state.set_repay_sender(repay_tx);
        let clock = get_atomic_clock_realtime();
        let cid = ClientOrderId::from("quote-market-1");

        let identity = OrderIdentity {
            instrument_id: instrument.id(),
            order_type: OrderType::Market,
            ..default_identity()
        };

        let harness = ExecutionHarness::new(
            emitter.trader_id(),
            *crate::common::consts::BYBIT_CLIENT_ID,
            account_id,
            instrument.clone(),
        );

        let wallet: crate::websocket::messages::BybitWsAccountWalletMsg =
            serde_json::from_str(&load_test_json("ws_account_wallet.json")).unwrap();
        let now = clock.get_time_ns();

        let account = MarginAccount::new(
            parse_ws_account_state(&wallet.data[0], account_id, now, now).unwrap(),
            false,
        );

        harness
            .cache()
            .borrow_mut()
            .add_account(account.into())
            .unwrap();

        let mut order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(emitter.trader_id())
            .strategy_id(identity.strategy_id)
            .instrument_id(instrument.id())
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .quote_quantity(true)
            .quantity(Quantity::from(quote_qty))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        state.track_quote_market_order(&order, BybitProductType::Spot);
        state.order_identities.insert(cid, identity);
        harness
            .cache()
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        cache_fee_rates(&state, &instrument);

        let mut terminal = order_msg(cid.as_str(), "Filled", "11");
        terminal.data[0].category = BybitProductType::Spot;
        terminal.data[0].order_type = BybitOrderType::Market;
        terminal.data[0].market_unit = Some(BybitMarketUnit::QuoteCoin);
        terminal.data[0].qty = quote_qty.to_string();
        let terminal = BybitWsMessage::AccountOrder(terminal);

        let mut response: BybitOpenOrdersResponse =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        let mut venue_order = response.result.list.remove(0);
        venue_order.order_id = Ustr::from("ord-1");
        venue_order.order_link_id = Ustr::from(cid.as_str());
        venue_order.order_type = BybitOrderType::Market;
        venue_order.order_status = BybitOrderStatus::Filled;
        venue_order.qty = quote_qty.to_string();
        venue_order.market_unit = Some(BybitMarketUnit::QuoteCoin);
        venue_order.cum_exec_qty = "11".to_string();
        venue_order.avg_price = Some("0.4".to_string());
        let report = parse_order_status_report(&venue_order, &instrument, account_id, now).unwrap();

        let dispatch = |message: &BybitWsMessage| {
            dispatch_ws_message(message, account_id, &instruments, clock, &state, &emitter);
        };

        let dispatch_rest = |report: &OrderStatusReport, fills: Vec<FillReport>| {
            dispatch_quote_market_rest_report(report, fills, &instruments, &state, &emitter)
        };

        let test_stale_snapshot = || {
            let mut stale = report.clone();
            stale.order_status = OrderStatus::Accepted;
            stale.quantity = Quantity::from(quote_qty);
            stale.filled_qty = Quantity::zero(instrument.size_precision());
            assert!(!dispatch_rest(&stale, Vec::new()));
        };

        let rest_recovery = rest_trade.is_some();
        match (status_first, rest_recovery) {
            (true, true) => {
                assert!(!dispatch_rest(&report, Vec::new()));
                test_stale_snapshot();
            }
            (true, false) => {
                dispatch(&terminal);
            }
            (false, _) => {}
        }

        let [first, last] = quote_market_execution_messages(fast, cid);
        let (observed, missing, trade_ids) = if rest_trade == Some("trade-1") {
            (&last, &first, ["trade-2", "trade-1"])
        } else {
            (&first, &last, ["trade-1", "trade-2"])
        };

        dispatch(observed);
        dispatch(observed);

        if rest_recovery {
            assert!(repay_rx.try_recv().is_err());
            assert!(!dispatch_rest(&report, Vec::new()));
            test_stale_snapshot();
            assert!(dispatch_rest(&report, quote_market_fill_reports(&report)));
        }

        let events_before_replay = rx.len();
        dispatch(missing);
        dispatch(missing);

        if rest_recovery {
            assert_eq!(rx.len(), events_before_replay);
        }

        let repay_before_status = !fast && !status_first && !rest_recovery;
        if repay_before_status {
            let repay = repay_rx.try_recv().unwrap();
            assert_eq!(repay.quantity, Quantity::from("11"));
            assert_eq!(repay.base_fee, Decimal::ZERO);
        }

        dispatch(&terminal);

        let (base_fee, position_qty) = match (fast, rest_trade) {
            (true, _) => (Decimal::ZERO, "10.9934"),
            (false, Some("trade-1")) => (Decimal::new(3, 3), "10.997"),
            (false, Some("trade-2")) => (Decimal::new(36, 4), "10.9964"),
            _ => (Decimal::ZERO, "11"),
        };

        if !fast && !repay_before_status {
            let repay = repay_rx.try_recv().unwrap();
            assert_eq!(repay.quantity, Quantity::from("11"));
            assert_eq!(repay.base_fee, base_fee);
        }

        assert!(repay_rx.try_recv().is_err());

        while let Ok(event) = rx.try_recv() {
            let mut engine = harness.exec_engine().borrow_mut();
            match event {
                ExecutionEvent::Order(event) => engine.process(&event),
                ExecutionEvent::Report(report) => engine.reconcile_execution_report(&report),
                other => panic!("unexpected execution event: {other:?}"),
            }
        }

        harness
            .exec_engine()
            .borrow_mut()
            .reconcile_order_status_report(&report);

        let cache = harness.cache().borrow();
        let order = cache.order(&cid).unwrap();
        let position = cache.position(cache.position_id(&cid).unwrap()).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(report.quantity, Quantity::from("11"));
        assert_eq!(order.quantity(), Quantity::from("11"));
        assert_eq!(order.filled_qty(), Quantity::from("11"));
        assert_eq!(
            order.leaves_qty(),
            Quantity::zero(instrument.size_precision())
        );
        assert!(!order.is_quote_quantity());

        let trade_ids = trade_ids.map(TradeId::from);
        assert_eq!(order.trade_ids(), trade_ids.iter().collect::<Vec<_>>());
        assert_eq!(position.quantity, Quantity::from(position_qty));
        assert!(state.quote_market_fills.is_empty());
        assert_fast_state_cleared(&state, cid);
    }

    fn quote_market_fill_reports(report: &OrderStatusReport) -> Vec<FillReport> {
        [
            ("trade-1", "5", "0.003 BTC"),
            ("trade-2", "6", "0.0036 BTC"),
        ]
        .into_iter()
        .map(|(trade_id, qty, base_fee)| {
            FillReport::new(
                report.account_id,
                report.instrument_id,
                report.venue_order_id,
                TradeId::from(trade_id),
                OrderSide::Buy,
                Quantity::from(qty),
                Price::from("0.4"),
                Money::from(base_fee),
                LiquiditySide::Taker,
                report.client_order_id,
                None,
                report.ts_last,
                report.ts_init,
                None,
            )
        })
        .collect()
    }

    fn quote_market_execution_messages(fast: bool, cid: ClientOrderId) -> [BybitWsMessage; 2] {
        [("trade-1", "5"), ("trade-2", "6")].map(|(id, qty)| {
            if fast {
                let mut message = fast_execution_msg(false, cid.as_str());
                message.data[0].category = BybitProductType::Spot;
                message.data[0].exec_id = id.to_string();
                message.data[0].exec_qty = qty.to_string();
                message.data[0].exec_price = "0.4".to_string();
                BybitWsMessage::AccountExecutionFast(message)
            } else {
                let mut message: crate::websocket::messages::BybitWsAccountExecutionMsg =
                    serde_json::from_str(&load_test_json("ws_account_execution.json")).unwrap();
                let execution = &mut message.data[0];
                execution.category = BybitProductType::Spot;
                execution.side = BybitOrderSide::Buy;
                execution.order_id = Ustr::from("ord-1");
                execution.order_link_id = Ustr::from(cid.as_str());
                execution.exec_id = id.to_string();
                execution.exec_qty = qty.to_string();
                execution.exec_price = "0.4".to_string();
                execution.exec_fee = "0.001".to_string();
                execution.leaves_qty = if id == "trade-1" { "6" } else { "0" }.to_string();
                BybitWsMessage::AccountExecution(message)
            }
        })
    }

    #[rstest]
    #[case::fast_first(true)]
    #[case::order_first(false)]
    fn test_dispatch_untracked_fast_execution_emits_fill_report_without_position(
        #[case] fast_first: bool,
    ) {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();
        cache_fee_rates(&state, &instrument);

        let fast_msg = BybitWsMessage::AccountExecutionFast(fast_execution_msg(true, ""));
        let order_msg = BybitWsMessage::AccountOrder(order_msg("", "Filled", "0.5"));

        if fast_first {
            dispatch_ws_message(
                &fast_msg,
                test_account_id(),
                &instruments,
                clock,
                &state,
                &emitter,
            );
            assert!(rx.try_recv().is_err());
            assert_eq!(state.pending_fast_executions.len(), 1);
        }

        dispatch_ws_message(
            &order_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        if !fast_first {
            dispatch_ws_message(
                &fast_msg,
                test_account_id(),
                &instruments,
                clock,
                &state,
                &emitter,
            );
        }

        let first = rx.try_recv().unwrap();
        let second = rx.try_recv().unwrap();

        let report = if fast_first {
            assert!(matches!(
                second,
                ExecutionEvent::Report(ExecutionReport::Order(_))
            ));

            match first {
                ExecutionEvent::Report(ExecutionReport::Fill(report)) => report,
                other => panic!("Expected FillReport first, found {other:?}"),
            }
        } else {
            assert!(matches!(
                first,
                ExecutionEvent::Report(ExecutionReport::Order(_))
            ));

            match second {
                ExecutionEvent::Report(ExecutionReport::Fill(report)) => report,
                other => panic!("Expected FillReport second, found {other:?}"),
            }
        };

        assert_eq!(report.client_order_id, None);
        assert_eq!(report.venue_position_id, None);
        assert_eq!(report.liquidity_side, LiquiditySide::Maker);
        assert_eq!(report.commission, Money::from("2.50000000 USDT"));
        assert!(state.pending_fast_executions.is_empty());
    }

    #[rstest]
    fn test_dispatch_reconnected_flushes_pending_fast_execution() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::new(true);
        cache_fee_rates(&state, &instrument);
        let fast_msg = BybitWsMessage::AccountExecutionFast(fast_execution_msg(true, ""));
        dispatch_ws_message(
            &fast_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(state.pending_fast_executions.len(), 1);

        dispatch_ws_message(
            &BybitWsMessage::Reconnected,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                assert_eq!(report.client_order_id, None);
                assert_eq!(report.last_qty, Quantity::from("0.5"));
            }
            other => panic!("Expected FillReport, found {other:?}"),
        }

        assert!(state.pending_fast_executions.is_empty());
    }

    #[rstest]
    #[case::rejected("Rejected")]
    #[case::partially_filled_canceled("PartiallyFilledCanceled")]
    fn test_dispatch_partially_filled_terminal_defers_cleanup_until_fast_fill(
        #[case] status: &str,
    ) {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, _rx) = create_emitter();
        let clock = get_atomic_clock_realtime();

        let state = WsDispatchState {
            fast_execution: true,
            ..Default::default()
        };

        cache_fee_rates(&state, &instrument);

        let client_order_id = ClientOrderId::from("link-1");
        state
            .order_identities
            .insert(client_order_id, default_identity());
        let order_msg = BybitWsMessage::AccountOrder(order_msg("link-1", status, "0.5"));
        dispatch_ws_message(
            &order_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        assert!(state.order_identities.contains_key(&client_order_id));
        assert_eq!(
            *state
                .terminal_order_quantities
                .get(&client_order_id)
                .unwrap(),
            Quantity::from("0.5")
        );

        let fast_msg = BybitWsMessage::AccountExecutionFast(fast_execution_msg(true, ""));
        dispatch_ws_message(
            &fast_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        assert_fast_state_cleared(&state, client_order_id);
    }

    #[rstest]
    fn test_dispatch_tracked_terminal_emits_deferred_fill_before_cancel() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::new(true);
        cache_fee_rates(&state, &instrument);
        let client_order_id = ClientOrderId::from("link-1");
        state
            .order_identities
            .insert(client_order_id, default_identity());
        let fast_msg = BybitWsMessage::AccountExecutionFast(fast_execution_msg(true, ""));
        dispatch_ws_message(
            &fast_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );
        assert!(rx.try_recv().is_err());

        let order_msg =
            BybitWsMessage::AccountOrder(order_msg("link-1", "PartiallyFilledCanceled", "0.5"));
        dispatch_ws_message(
            &order_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Report(ExecutionReport::Fill(_))
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Canceled(_))
        ));
        assert_fast_state_cleared(&state, client_order_id);
    }

    #[rstest]
    fn test_dispatch_zero_terminal_cleans_immediately() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, _rx) = create_emitter();
        let clock = get_atomic_clock_realtime();

        let state = WsDispatchState {
            fast_execution: true,
            ..Default::default()
        };

        let client_order_id = ClientOrderId::from("link-1");
        state
            .order_identities
            .insert(client_order_id, default_identity());
        let order_msg = BybitWsMessage::AccountOrder(order_msg("link-1", "Cancelled", "0"));

        dispatch_ws_message(
            &order_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        assert_fast_state_cleared(&state, client_order_id);
    }

    #[rstest]
    fn test_dispatch_standard_rejected_cleans_venue_correlation() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, _rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();
        let client_order_id = ClientOrderId::from("link-1");
        state
            .order_identities
            .insert(client_order_id, default_identity());
        let order_msg = BybitWsMessage::AccountOrder(order_msg("link-1", "Rejected", "0"));

        dispatch_ws_message(
            &order_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        assert_fast_state_cleared(&state, client_order_id);
    }

    #[rstest]
    fn test_dispatch_fast_execution_parse_failure_allows_valid_replay() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();
        cache_fee_rates(&state, &instrument);
        let mut invalid = fast_execution_msg(false, "link-1");
        invalid.data[0].exec_qty = "invalid".to_string();
        let invalid = BybitWsMessage::AccountExecutionFast(invalid);

        dispatch_ws_message(
            &invalid,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );
        assert!(rx.try_recv().is_err());

        let valid = BybitWsMessage::AccountExecutionFast(fast_execution_msg(false, "link-1"));
        dispatch_ws_message(
            &valid,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                assert_eq!(report.trade_id.to_string(), "fast-1");
                assert_eq!(report.last_qty, Quantity::from("0.5"));
            }
            other => panic!("Expected FillReport, found {other:?}"),
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::missing_rates(BybitProductType::Linear, None)]
    #[case::failed_derivation(
        BybitProductType::Linear,
        Some(MakerTakerFeeRates::new(dec!(0.0001), Decimal::MAX))
    )]
    #[case::option(
        BybitProductType::Option,
        Some(MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0006)))
    )]
    fn test_dispatch_fast_execution_without_derivable_commission_releases_trade_id(
        #[case] category: BybitProductType,
        #[case] fee_rates: Option<MakerTakerFeeRates>,
    ) {
        let instrument = if category == BybitProductType::Option {
            option_instrument_with_distinct_settlement()
        } else {
            linear_instrument()
        };

        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::new(true);
        if let Some(fee_rates) = fee_rates {
            state.fee_rates.insert(instrument.id(), fee_rates);
        }

        let client_order_id = ClientOrderId::from("link-1");
        state
            .order_identities
            .insert(client_order_id, default_identity());
        let mut msg = fast_execution_msg(false, "link-1");
        msg.data[0].category = category;
        msg.data[0].symbol = instrument.raw_symbol().inner();

        dispatch_ws_message(
            &BybitWsMessage::AccountExecutionFast(msg),
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert!(rx.try_recv().is_err());
        assert!(!state.execution_ids.contains(&TradeId::from("fast-1")));
        assert!(!state.filled_orders.contains(&client_order_id));
        assert!(!state.fast_filled_quantities.contains_key(&client_order_id));
    }

    #[rstest]
    fn test_dispatch_fast_execution_replays_after_fee_rates_cached() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();
        let msg = BybitWsMessage::AccountExecutionFast(fast_execution_msg(false, "link-1"));

        dispatch_ws_message(
            &msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );
        assert!(rx.try_recv().is_err());

        cache_fee_rates(&state, &instrument);
        dispatch_ws_message(
            &msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                assert_eq!(report.trade_id, TradeId::from("fast-1"));
                assert_eq!(report.commission, Money::from("15.00000000 USDT"));
            }
            other => panic!("Expected FillReport, found {other:?}"),
        }

        assert!(rx.try_recv().is_err());
        assert!(state.execution_ids.contains(&TradeId::from("fast-1")));
    }

    #[rstest]
    fn test_recent_ids_evicts_oldest_without_clearing_history() {
        let state = WsDispatchState::default();
        let first = TradeId::from("first");
        assert!(state.insert_execution(first));

        for index in 0..DEDUP_CAPACITY {
            assert!(state.insert_execution(TradeId::from(format!("id-{index}"))));
        }

        assert!(!state.execution_ids.contains(&first));
        assert_eq!(state.execution_ids.ids.len(), DEDUP_CAPACITY);
        assert!(state.insert_execution(first));
        assert_eq!(state.execution_ids.ids.len(), DEDUP_CAPACITY);
        assert!(!state.insert_execution(first));
    }

    #[rstest]
    fn test_insert_accepted_keeps_markers_when_reobserved_at_capacity() {
        let state = WsDispatchState::default();
        for index in 0..DEDUP_CAPACITY {
            state.insert_accepted(ClientOrderId::from(format!("O-{index}").as_str()));
        }

        state.insert_accepted(ClientOrderId::from("O-0"));

        assert_eq!(state.emitted_accepted.len(), DEDUP_CAPACITY);
    }

    #[rstest]
    #[case::priced(Some("30000.5"), Some("29000.5"))]
    #[case::unpriced(None, None)]
    fn test_seed_reconciled_order_snapshot_uses_report_values_and_time(
        #[case] price: Option<&str>,
        #[case] trigger_price: Option<&str>,
    ) {
        let state = WsDispatchState::default();
        let client_order_id = ClientOrderId::from("client-1");
        let ts_last = UnixNanos::from(1_700_000_004_000_000_000);

        let mut report = OrderStatusReport::new(
            AccountId::from("BYBIT-001"),
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
            Some(client_order_id),
            VenueOrderId::from("abcdef123456"),
            Some(OrderSide::Buy),
            OrderType::StopLimit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("0.020"),
            Quantity::from("0.005"),
            UnixNanos::default(),
            ts_last,
            UnixNanos::default(),
            None,
        );

        report.price = price.map(Price::from);
        report.trigger_price = trigger_price.map(Price::from);

        let order = OrderTestBuilder::new(OrderType::StopLimit)
            .client_order_id(client_order_id)
            .instrument_id(report.instrument_id)
            .quantity(Quantity::from("0.030"))
            .price(Price::from("31000.9"))
            .trigger_price(Price::from("32000.1"))
            .build();
        state.seed_reconciled_order_snapshot(&order, &report, None);

        let snapshot = state.order_snapshots.get(&client_order_id).unwrap();
        assert_eq!(snapshot.quantity, Quantity::from("0.020"));
        assert_eq!(snapshot.price, price.map(Price::from));
        assert_eq!(snapshot.trigger_price, trigger_price.map(Price::from));
        assert_eq!(snapshot.ts_price, price.map(|_| ts_last));
        assert_eq!(snapshot.ts_trigger_price, trigger_price.map(|_| ts_last));
        assert_eq!(snapshot.ts_venue, Some(ts_last));
    }

    #[rstest]
    fn test_fast_execution_correlation_and_enqueue_are_atomic() {
        for _ in 0..32 {
            let instrument = linear_instrument();
            let instruments = build_instruments(std::slice::from_ref(&instrument));
            let (emitter, mut rx) = create_emitter();
            let clock = get_atomic_clock_realtime();
            let state = Arc::new(WsDispatchState::new(true));
            cache_fee_rates(&state, &instrument);
            let client_order_id = ClientOrderId::from("link-1");
            state
                .order_identities
                .insert(client_order_id, default_identity());
            let venue_order_id = VenueOrderId::from("ord-1");
            let barrier = Arc::new(std::sync::Barrier::new(2));

            std::thread::scope(|scope| {
                let state_ws = Arc::clone(&state);
                let barrier_ws = Arc::clone(&barrier);
                let emitter_ws = emitter.clone();
                let instruments_ws = &instruments;

                scope.spawn(move || {
                    barrier_ws.wait();
                    let msg = BybitWsMessage::AccountExecutionFast(fast_execution_msg(true, ""));
                    dispatch_ws_message(
                        &msg,
                        test_account_id(),
                        instruments_ws,
                        clock,
                        &state_ws,
                        &emitter_ws,
                    );
                });

                let state_rest = Arc::clone(&state);
                let barrier_rest = Arc::clone(&barrier);
                let emitter_rest = emitter.clone();

                scope.spawn(move || {
                    barrier_rest.wait();
                    record_venue_order_id(client_order_id, venue_order_id, &state_rest);
                    drain_pending_fast_executions(
                        venue_order_id,
                        &instrument,
                        test_account_id(),
                        clock.get_time_ns(),
                        &state_rest,
                        &emitter_rest,
                    );
                });
            });

            assert!(state.pending_fast_executions.is_empty());
            let mut fill_count = 0;

            while let Ok(event) = rx.try_recv() {
                if matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_))) {
                    fill_count += 1;
                }
            }

            assert_eq!(fill_count, 1);
        }
    }

    #[rstest]
    #[case::fast_first(true)]
    #[case::order_first(false)]
    fn test_dispatch_maker_fast_execution_correlates_and_cleans_terminal_state(
        #[case] fast_first: bool,
    ) {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::new(true);
        cache_fee_rates(&state, &instrument);
        let client_order_id = ClientOrderId::from("link-1");
        let venue_position_id = PositionId::from("BTCUSDT-LINEAR.BYBIT-LONG");
        state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                venue_position_id: Some(venue_position_id),
                ..default_identity()
            },
        );

        let fast_msg = BybitWsMessage::AccountExecutionFast(fast_execution_msg(true, ""));
        let order_msg = BybitWsMessage::AccountOrder(order_msg("link-1", "Filled", "0.5"));

        if fast_first {
            dispatch_ws_message(
                &fast_msg,
                test_account_id(),
                &instruments,
                clock,
                &state,
                &emitter,
            );
            assert!(rx.try_recv().is_err());
        }

        dispatch_ws_message(
            &order_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        if !fast_first {
            dispatch_ws_message(
                &fast_msg,
                test_account_id(),
                &instruments,
                clock,
                &state,
                &emitter,
            );
        }

        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                assert_eq!(report.client_order_id, Some(client_order_id));
                assert_eq!(report.venue_position_id, Some(venue_position_id));
            }
            other => panic!("Expected FillReport, found {other:?}"),
        }

        assert_fast_state_cleared(&state, client_order_id);
    }

    #[rstest]
    fn test_order_update_does_not_retrack_after_draining_terminal_fast_fill() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::new(true);
        let cid = ClientOrderId::from("link-1");
        state.order_identities.insert(cid, default_identity());
        state.insert_accepted(cid);
        state
            .terminal_order_quantities
            .insert(cid, Quantity::from("0.5"));
        cache_fee_rates(&state, &instrument);

        let fast = BybitWsMessage::AccountExecutionFast(fast_execution_msg(true, ""));
        dispatch_ws_message(
            &fast,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );
        let update = BybitWsMessage::AccountOrder(order_msg("link-1", "PartiallyFilled", "0.5"));
        dispatch_ws_message(
            &update,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
            panic!("expected the terminal fill report, found {event:?}");
        };

        assert_eq!(fill.client_order_id, Some(cid));
        assert_eq!(fill.venue_order_id, VenueOrderId::from("ord-1"));
        assert_eq!(fill.last_qty, Quantity::from("0.5"));
        assert!(rx.try_recv().is_err());
        assert_fast_state_cleared(&state, cid);
    }

    #[rstest]
    fn test_dispatch_fast_execution_waits_for_terminal_quantity_and_dedups() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, _rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();
        cache_fee_rates(&state, &instrument);
        let client_order_id = ClientOrderId::from("link-1");
        state
            .order_identities
            .insert(client_order_id, default_identity());
        let mut first = fast_execution_msg(false, "link-1");
        first.data[0].exec_qty = "0.25".to_string();
        let first = BybitWsMessage::AccountExecutionFast(first);

        dispatch_ws_message(
            &first,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );
        dispatch_ws_message(
            &first,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );
        assert_eq!(
            *state.fast_filled_quantities.get(&client_order_id).unwrap(),
            Quantity::from("0.25")
        );

        let order_msg = BybitWsMessage::AccountOrder(order_msg("link-1", "Filled", "0.5"));
        dispatch_ws_message(
            &order_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );
        assert!(state.order_identities.contains_key(&client_order_id));

        let mut second = fast_execution_msg(false, "link-1");
        second.data[0].exec_id = "fast-2".to_string();
        second.data[0].exec_qty = "0.25".to_string();
        let second = BybitWsMessage::AccountExecutionFast(second);
        dispatch_ws_message(
            &second,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        assert_fast_state_cleared(&state, client_order_id);
        assert_eq!(state.execution_ids.ids.len(), 2);
    }

    #[rstest]
    fn test_dispatch_untracked_execution_emits_fill_report() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        let json = load_test_json("ws_account_execution.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();

        // No identity registered → untracked
        let ws_msg = BybitWsMessage::AccountExecution(msg);
        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        let event = rx.try_recv().unwrap();
        assert!(matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::Fill(_))
        ));
    }

    #[rstest]
    #[case::below_scalar_tick("0.01", dec!(0.01))]
    #[case::beyond_order_precision("4.795", dec!(4.795))]
    fn test_dispatch_option_execution_preserves_price(
        #[case] price: &str,
        #[case] expected: Decimal,
        #[values(false, true)] tracked: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let instrument = eth_option_instrument(clock.get_time_ns());
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let state = WsDispatchState::default();
        let account_id = test_account_id();

        let json = load_test_json("ws_account_execution.json");
        let mut message: BybitWsAccountExecutionMsg = serde_json::from_str(&json).unwrap();
        let execution = &mut message.data[0];
        execution.symbol = instrument.raw_symbol().inner();
        execution.category = BybitProductType::Option;
        execution.exec_price = price.to_string();
        let client_order_id = ClientOrderId::new(execution.order_link_id);

        if tracked {
            let identity = OrderIdentity {
                instrument_id: instrument.id(),
                ..default_identity()
            };

            state.order_identities.insert(client_order_id, identity);
        }

        let message = BybitWsMessage::AccountExecution(message);
        dispatch_ws_message(&message, account_id, &instruments, clock, &state, &emitter);

        if tracked {
            assert!(matches!(
                rx.try_recv().unwrap(),
                ExecutionEvent::Order(OrderEventAny::Accepted(_))
            ));

            let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = rx.try_recv().unwrap() else {
                panic!("expected tracked option fill");
            };

            assert_eq!(fill.instrument_id, instrument.id());
            assert_eq!(fill.client_order_id, client_order_id);
            assert_eq!(fill.last_px.as_decimal(), expected);
        } else {
            let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = rx.try_recv().unwrap() else {
                panic!("expected untracked option fill report");
            };

            assert_eq!(fill.instrument_id, instrument.id());
            assert_eq!(fill.client_order_id, Some(client_order_id));
            assert_eq!(fill.last_px.as_decimal(), expected);
        }
    }

    #[rstest]
    #[case::untracked("")]
    #[case::tracked("test-order-link-001")]
    fn test_dispatch_funding_execution_emits_no_event(#[case] order_link_id: &str) {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        let json = load_test_json("ws_account_execution_funding.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["orderLinkId"] = serde_json::Value::String(order_link_id.to_string());
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_value(value).unwrap();
        let execution = &msg.data[0];

        assert_eq!(execution.exec_type, BybitExecType::Funding);

        if !execution.order_link_id.is_empty() {
            state.order_identities.insert(
                ClientOrderId::new(execution.order_link_id),
                default_identity(),
            );
        }

        dispatch_ws_message(
            &BybitWsMessage::AccountExecution(msg),
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    #[case::corporate_action("CorporateAction")]
    #[case::forward_split_settle("ForwardSplitSettle")]
    #[case::reverse_split_settle("ReverseSplitSettle")]
    #[case::dividend("Dividend")]
    #[case::unrecognized("StockMerger")]
    fn test_dispatch_venue_initiated_execution_emits_only_fill_report(#[case] exec_type: &str) {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        let json = load_test_json("ws_account_execution_adl.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["execType"] = serde_json::Value::String(exec_type.to_string());
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_value(value).unwrap();
        let execution = &msg.data[0];

        assert!(execution.order_link_id.is_empty());

        dispatch_ws_message(
            &BybitWsMessage::AccountExecution(msg),
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        let event = rx.try_recv().unwrap();
        match event {
            ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                assert_eq!(report.client_order_id, None);
                assert_eq!(
                    report.venue_order_id,
                    VenueOrderId::from("9aac161b-8ed6-450d-9cab-c5cc67c21785")
                );
            }
            other => panic!("Expected FillReport, found {other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_wallet_emits_account_state() {
        let instruments = AHashMap::new();
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        let json = load_test_json("ws_account_wallet.json");
        let msg: crate::websocket::messages::BybitWsAccountWalletMsg =
            serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::AccountWallet(msg);

        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        let event = rx.try_recv().unwrap();
        assert!(matches!(event, ExecutionEvent::Account(_)));
    }

    #[rstest]
    fn test_dispatch_data_message_ignored() {
        let instruments = AHashMap::new();
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        let json = load_test_json("ws_public_trade.json");
        let msg: crate::websocket::messages::BybitWsTradeMsg = serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::Trade(msg);

        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        rx.try_recv().unwrap_err();
    }

    #[rstest]
    fn test_accepted_dedup_prevents_duplicate() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (emitter, mut rx) = create_emitter();
        let clock = get_atomic_clock_realtime();
        let state = WsDispatchState::default();

        // Fixture has orderStatus=Cancelled. Patch to New for this dedup test.
        let json = load_test_json("ws_account_order.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["orderStatus"] = serde_json::Value::String("New".to_string());
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_value(value).unwrap();

        if let Some(order) = msg.data.first()
            && !order.order_link_id.is_empty()
        {
            let cid = ClientOrderId::new(order.order_link_id);
            state.order_identities.insert(cid, default_identity());
        }

        let ws_msg = BybitWsMessage::AccountOrder(msg.clone());
        dispatch_ws_message(
            &ws_msg,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        let event = rx.try_recv().unwrap();
        assert!(matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        // Dispatch the same message again: dedup should suppress the duplicate
        let ws_msg2 = BybitWsMessage::AccountOrder(msg);
        dispatch_ws_message(
            &ws_msg2,
            test_account_id(),
            &instruments,
            clock,
            &state,
            &emitter,
        );

        rx.try_recv().unwrap_err();
    }

    fn new_order_value() -> serde_json::Value {
        let json = load_test_json("ws_account_order.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["orderStatus"] = serde_json::Value::String("New".to_string());
        value
    }

    struct DispatchTestContext {
        instruments: AHashMap<Ustr, InstrumentAny>,
        emitter: ExecutionEventEmitter,
        rx: tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        clock: &'static AtomicTime,
        state: WsDispatchState,
    }

    impl DispatchTestContext {
        fn new() -> Self {
            let instrument = linear_instrument();
            let instruments = build_instruments(std::slice::from_ref(&instrument));
            let (emitter, rx) = create_emitter();
            let clock = get_atomic_clock_realtime();
            let state = WsDispatchState::default();
            Self {
                instruments,
                emitter,
                rx,
                clock,
                state,
            }
        }

        fn accept_order(&mut self, value: &serde_json::Value) {
            let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
                serde_json::from_value(value.clone()).unwrap();

            if let Some(order) = msg.data.first()
                && !order.order_link_id.is_empty()
                && !self
                    .state
                    .order_identities
                    .contains_key(&ClientOrderId::new(order.order_link_id))
            {
                let cid = ClientOrderId::new(order.order_link_id);
                self.state.order_identities.insert(cid, default_identity());
            }

            self.dispatch_value(value);

            let event = self.rx.try_recv().unwrap();
            assert!(
                matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
                "Expected Accepted, found {event:?}"
            );
        }

        fn dispatch_value(&self, value: &serde_json::Value) {
            let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
                serde_json::from_value(value.clone()).unwrap();
            let ws_msg = BybitWsMessage::AccountOrder(msg);
            dispatch_ws_message(
                &ws_msg,
                test_account_id(),
                &self.instruments,
                self.clock,
                &self.state,
                &self.emitter,
            );
        }

        fn recv_updated(&mut self) -> OrderUpdated {
            let event = self.rx.try_recv().unwrap();
            match event {
                ExecutionEvent::Order(OrderEventAny::Updated(updated)) => updated,
                other => panic!("Expected Updated event, found {other:?}"),
            }
        }
    }

    #[rstest]
    fn test_dispatch_order_updated_on_price_change() {
        let mut ctx = DispatchTestContext::new();
        let value = new_order_value();
        ctx.accept_order(&value);

        let mut amended = value;
        amended["data"][0]["price"] = serde_json::Value::String("31000".to_string());
        ctx.dispatch_value(&amended);

        let updated = ctx.recv_updated();
        assert_eq!(updated.client_order_id, ClientOrderId::from("client-1"));
        assert_eq!(updated.price, Some(Price::from("31000.00")));
        assert_eq!(updated.quantity, Quantity::from("0.010"));
        assert_eq!(updated.trigger_price, None);
        assert!(updated.venue_order_id.is_some());
    }

    #[rstest]
    #[case::price("0.7277", "7.60")]
    #[case::quantity("0.7269", "8.60")]
    fn test_dispatch_spot_amendment_updates_limit_order(#[case] price: &str, #[case] qty: &str) {
        let instrument = xrpusdc_spot_instrument();
        let mut ctx = DispatchTestContext::new();
        ctx.instruments = build_instruments(std::slice::from_ref(&instrument));
        let client_order_id = ClientOrderId::from("client-spot-1");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("7.60"))
            .price(Price::from("0.7269"))
            .submit(true)
            .build();
        ctx.state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id: instrument.id(),
                strategy_id: order.strategy_id(),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                venue_position_id: None,
            },
        );

        ctx.state.seed_order_snapshot(&order);

        let json = load_test_json("ws_account_order_spot.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        ctx.dispatch_value(&value);

        let ExecutionEvent::Order(accepted) = ctx.rx.try_recv().unwrap() else {
            panic!("Expected an order event");
        };

        order.apply(accepted).unwrap();
        order
            .apply(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                client_order_id,
                Some(test_account_id()),
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                false,
                order.venue_order_id(),
                None,
                None,
            )))
            .unwrap();
        assert_eq!(order.status(), OrderStatus::PendingUpdate);

        value["data"][0]["price"] = price.into();
        value["data"][0]["qty"] = qty.into();
        value["data"][0]["updatedTime"] = "1798488324688".into();
        ctx.dispatch_value(&value);
        let updated = ctx.recv_updated();
        order.apply(OrderEventAny::Updated(updated)).unwrap();

        assert_eq!(updated.trigger_price, None);
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.price(), Some(Price::from(price)));
        assert_eq!(order.quantity(), Quantity::from(qty));
        assert_eq!(order.trigger_price(), None);
    }

    #[rstest]
    fn test_dispatch_order_updated_on_quantity_change() {
        let mut ctx = DispatchTestContext::new();
        let value = new_order_value();
        ctx.accept_order(&value);

        let mut amended = value;
        amended["data"][0]["qty"] = serde_json::Value::String("0.020".to_string());
        ctx.dispatch_value(&amended);

        let updated = ctx.recv_updated();
        assert_eq!(updated.quantity, Quantity::from("0.020"));
        assert_eq!(updated.price, Some(Price::from("30000.00")));
    }

    #[rstest]
    fn test_dispatch_order_updated_on_trigger_price_change() {
        let mut ctx = DispatchTestContext::new();
        let mut value = new_order_value();
        value["data"][0]["triggerPrice"] = serde_json::Value::String("29000".to_string());
        ctx.accept_order(&value);

        let mut amended = value;
        amended["data"][0]["triggerPrice"] = serde_json::Value::String("28000".to_string());
        ctx.dispatch_value(&amended);

        let updated = ctx.recv_updated();
        assert_eq!(updated.trigger_price, Some(Price::from("28000.00")));
        assert_eq!(updated.price, Some(Price::from("30000.00")));
    }

    #[rstest]
    fn test_dispatch_dedup_suppresses_identical_after_snapshot() {
        let mut ctx = DispatchTestContext::new();
        let value = new_order_value();
        ctx.accept_order(&value);

        ctx.dispatch_value(&value);

        assert!(
            ctx.rx.try_recv().is_err(),
            "Expected no event for identical redelivery"
        );
    }

    #[rstest]
    fn test_dispatch_order_updated_stores_snapshot_for_subsequent_change() {
        let mut ctx = DispatchTestContext::new();
        let value = new_order_value();
        ctx.accept_order(&value);

        let mut amended1 = value.clone();
        amended1["data"][0]["price"] = serde_json::Value::String("31000".to_string());
        ctx.dispatch_value(&amended1);
        let _result = ctx.recv_updated();

        let mut amended2 = value;
        amended2["data"][0]["price"] = serde_json::Value::String("32000".to_string());
        ctx.dispatch_value(&amended2);

        let updated = ctx.recv_updated();
        assert_eq!(updated.price, Some(Price::from("32000.00")));
    }

    #[rstest]
    #[case::stale("1700000005000", false)]
    #[case::equal("1700000005002", true)]
    #[case::later("1700000005003", true)]
    #[case::malformed("invalid", false)]
    fn test_dispatch_amendment_redelivery(#[case] updated_time: &str, #[case] applies: bool) {
        let mut ctx = DispatchTestContext::new();
        let mut original = new_order_value();
        ctx.accept_order(&original);

        let mut amended = original.clone();
        amended["data"][0]["price"] = serde_json::json!("31000");
        amended["data"][0]["updatedTime"] = serde_json::json!("1700000005002");
        ctx.dispatch_value(&amended);
        assert_eq!(ctx.recv_updated().price, Some(Price::from("31000")));

        original["data"][0]["updatedTime"] = serde_json::json!(updated_time);
        ctx.dispatch_value(&original);

        let expected = if applies {
            let price = Price::from("30000");
            assert_eq!(ctx.recv_updated().price, Some(price));
            price
        } else {
            Price::from("31000")
        };

        let cid = ClientOrderId::from("client-1");
        assert_eq!(
            ctx.state.order_snapshots.get(&cid).unwrap().price,
            Some(expected)
        );
        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    #[case::partial("PartiallyFilled")]
    #[case::previously_accepted("New")]
    fn test_dispatch_reconciled_order_without_snapshot(#[case] status: &str) {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("client-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.insert_accepted(cid);
        let mut value = new_order_value();
        value["data"][0]["orderStatus"] = serde_json::json!(status);
        ctx.dispatch_value(&value);
        value["data"][0]["price"] = serde_json::json!("31000");
        value["data"][0]["updatedTime"] = serde_json::json!("1700000005002");
        ctx.dispatch_value(&value);

        assert!(ctx.rx.try_recv().is_err());
        assert!(!ctx.state.order_snapshots.contains_key(&cid));
    }

    #[rstest]
    #[case::same_quantity("0.010")]
    #[case::amended_quantity("0.020")]
    fn test_dispatch_partial_snapshot_retains_seeded_prices(#[case] quantity: &str) {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("client-1");
        ctx.state.order_snapshots.insert(
            cid,
            OrderStateSnapshot {
                quantity: Quantity::from("0.010"),
                price: Some(Price::from("30000")),
                trigger_price: Some(Price::from("29000")),
                ..Default::default()
            },
        );

        let mut value = new_order_value();
        value["data"][0]["orderStatus"] = serde_json::json!("PartiallyFilled");
        value["data"][0]["qty"] = serde_json::json!(quantity);
        value["data"][0]["price"] = serde_json::json!("");
        value["data"][0]["triggerPrice"] = serde_json::json!("");
        ctx.accept_order(&value);

        if quantity == "0.020" {
            assert_eq!(ctx.recv_updated().quantity, Quantity::from("0.020"));
        }

        {
            let previous = ctx.state.order_snapshots.get(&cid).unwrap();
            assert_eq!(previous.price, Some(Price::from("30000")));
            assert_eq!(previous.trigger_price, Some(Price::from("29000")));
        }

        value["data"][0]["price"] = serde_json::json!("31000");
        value["data"][0]["updatedTime"] = serde_json::json!("1700000005002");
        ctx.dispatch_value(&value);

        let update = ctx.recv_updated();
        assert_eq!(update.price, Some(Price::from("31000")));
        assert_eq!(update.quantity, Quantity::from(quantity));
        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    #[case::price("price", "triggerPrice", "31000", "29500")]
    #[case::trigger("triggerPrice", "price", "28500", "30500")]
    fn test_dispatch_delayed_amendment_after_partial_snapshot(
        #[case] omitted: &str,
        #[case] observed: &str,
        #[case] delayed_price: &str,
        #[case] latest_price: &str,
    ) {
        let mut ctx = DispatchTestContext::new();
        let mut original = new_order_value();
        original["data"][0]["triggerPrice"] = serde_json::json!("29000");
        ctx.accept_order(&original);

        let mut partial = original.clone();
        partial["data"][0]["orderStatus"] = serde_json::json!("PartiallyFilled");
        partial["data"][0]["updatedTime"] = serde_json::json!("1700000005002");
        partial["data"][0]["qty"] = serde_json::json!("0.020");
        partial["data"][0][omitted] = serde_json::json!("");
        partial["data"][0][observed] = serde_json::json!(latest_price);
        ctx.dispatch_value(&partial);
        assert_eq!(ctx.recv_updated().quantity, Quantity::from("0.020"));

        let mut delayed = original.clone();
        delayed["data"][0]["updatedTime"] = serde_json::json!("1700000005001");
        delayed["data"][0][omitted] = serde_json::json!(delayed_price);
        ctx.dispatch_value(&delayed);
        let update = ctx.recv_updated();

        ctx.dispatch_value(&original);
        let cid = ClientOrderId::from("client-1");
        let stored = ctx.state.order_snapshots.get(&cid).unwrap();

        let (updated_fields, stored_fields) = if omitted == "price" {
            (
                (update.price, update.trigger_price),
                (stored.price, stored.trigger_price),
            )
        } else {
            (
                (update.trigger_price, update.price),
                (stored.trigger_price, stored.price),
            )
        };

        let delayed = Some(Price::from(delayed_price));
        assert_eq!(update.quantity, Quantity::from("0.020"));
        assert_eq!(updated_fields, (delayed, None));
        assert_eq!(stored.quantity, Quantity::from("0.020"));
        assert_eq!(stored_fields, (delayed, Some(Price::from(latest_price))));
        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    #[case::unchanged("30000")]
    #[case::repriced("31000")]
    fn test_dispatch_triggered_snapshot_orders_amendments(#[case] trigger_limit_price: &str) {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("client-1");
        ctx.state.order_identities.insert(
            cid,
            OrderIdentity {
                order_type: OrderType::StopLimit,
                ..default_identity()
            },
        );

        let mut value = new_order_value();
        value["data"][0]["orderStatus"] = serde_json::json!("Untriggered");
        ctx.accept_order(&value);

        value["data"][0]["orderStatus"] = serde_json::json!("Triggered");
        value["data"][0]["updatedTime"] = serde_json::json!("1700000005003");
        value["data"][0]["price"] = serde_json::json!(trigger_limit_price);
        ctx.dispatch_value(&value);
        assert!(matches!(
            ctx.rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Triggered(_))
        ));

        if trigger_limit_price != "30000" {
            assert_eq!(
                ctx.recv_updated().price,
                Some(Price::from(trigger_limit_price))
            );
        }

        value["data"][0]["orderStatus"] = serde_json::json!("Untriggered");
        value["data"][0]["price"] = serde_json::json!("30500");
        value["data"][0]["updatedTime"] = serde_json::json!("1700000005002");
        ctx.dispatch_value(&value);
        assert!(ctx.rx.try_recv().is_err());
        assert_eq!(
            ctx.state.order_snapshots.get(&cid).unwrap().price,
            Some(Price::from(trigger_limit_price))
        );

        value["data"][0]["orderStatus"] = serde_json::json!("New");
        value["data"][0]["updatedTime"] = serde_json::json!("1700000005004");
        ctx.dispatch_value(&value);
        assert_eq!(ctx.recv_updated().price, Some(Price::from("30500")));
        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    #[case::unchanged("0.010", "30000", false)]
    #[case::amended("0.020", "30200", true)]
    fn test_dispatch_market_stop_trigger_orders_amendments(
        #[case] qty: &str,
        #[case] trigger: &str,
        #[case] updated: bool,
    ) {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("client-1");
        ctx.state.order_identities.insert(
            cid,
            OrderIdentity {
                order_type: OrderType::StopMarket,
                ..default_identity()
            },
        );

        let mut value = new_order_value();
        value["data"][0]["orderType"] = serde_json::json!("Market");
        value["data"][0]["orderStatus"] = serde_json::json!("Untriggered");
        value["data"][0]["price"] = serde_json::json!("0");
        value["data"][0]["triggerPrice"] = serde_json::json!("30000");
        ctx.accept_order(&value);

        value["data"][0]["orderStatus"] = serde_json::json!("Triggered");
        value["data"][0]["updatedTime"] = serde_json::json!("1700000005003");
        value["data"][0]["price"] = serde_json::json!("30300");
        value["data"][0]["qty"] = serde_json::json!(qty);
        value["data"][0]["triggerPrice"] = serde_json::json!(trigger);
        ctx.dispatch_value(&value);
        if updated {
            let amendment = ctx.recv_updated();
            assert_eq!(amendment.quantity, Quantity::from(qty));
            assert_eq!(amendment.trigger_price, Some(Price::from(trigger)));
            assert_eq!(amendment.price, None);
        }

        assert!(ctx.rx.try_recv().is_err());

        value["data"][0]["orderStatus"] = serde_json::json!("Untriggered");
        value["data"][0]["triggerPrice"] = serde_json::json!("31000");
        value["data"][0]["updatedTime"] = serde_json::json!("1700000005002");
        ctx.dispatch_value(&value);
        assert!(ctx.rx.try_recv().is_err());
        assert_eq!(
            ctx.state.order_snapshots.get(&cid).unwrap().trigger_price,
            Some(Price::from(trigger))
        );

        value["data"][0]["updatedTime"] = serde_json::json!("1700000005004");
        ctx.dispatch_value(&value);
        assert_eq!(ctx.recv_updated().trigger_price, Some(Price::from("31000")));
        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_trigger_after_partial_fill_applies_current_amendment() {
        let mut ctx = DispatchTestContext::new();
        let mut execution: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&load_test_json("ws_account_execution.json")).unwrap();
        let fill = &mut execution.data[0];
        fill.order_qty = "1.000".to_string();
        fill.leaves_qty = "0.500".to_string();
        fill.order_type = BybitOrderType::Limit;
        let cid = ClientOrderId::new(fill.order_link_id);
        ctx.state.order_identities.insert(
            cid,
            OrderIdentity {
                order_type: OrderType::StopLimit,
                order_side: OrderSide::Sell,
                ..default_identity()
            },
        );

        let mut value = new_order_value();
        let data = &mut value["data"][0];
        data["orderLinkId"] = serde_json::json!(fill.order_link_id);
        data["orderId"] = serde_json::json!(fill.order_id);
        data["qty"] = serde_json::json!(fill.order_qty);
        data["price"] = serde_json::json!(fill.order_price);
        data["side"] = serde_json::json!("Sell");
        data["orderStatus"] = serde_json::json!("Untriggered");
        data["updatedTime"] = serde_json::json!("1746270400350");
        ctx.accept_order(&value);
        dispatch_ws_message(
            &BybitWsMessage::AccountExecution(execution),
            test_account_id(),
            &ctx.instruments,
            ctx.clock,
            &ctx.state,
            &ctx.emitter,
        );
        assert!(
            matches!(ctx.rx.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Filled(fill)) if fill.last_qty == Quantity::from("0.500"))
        );

        value["data"][0]["orderStatus"] = serde_json::json!("Triggered");
        value["data"][0]["price"] = serde_json::json!("95000");
        value["data"][0]["updatedTime"] = serde_json::json!("1746270400356");
        ctx.dispatch_value(&value);
        assert_eq!(ctx.recv_updated().price, Some(Price::from("95000")));
        assert!(ctx.rx.try_recv().is_err());

        value["data"][0]["orderStatus"] = serde_json::json!("Untriggered");
        value["data"][0]["price"] = serde_json::json!("94950");
        value["data"][0]["updatedTime"] = serde_json::json!("1746270400354");
        ctx.dispatch_value(&value);
        assert!(ctx.rx.try_recv().is_err());
        assert_eq!(
            ctx.state.order_snapshots.get(&cid).unwrap().price,
            Some(Price::from("95000"))
        );

        value["data"][0]["orderStatus"] = serde_json::json!("PartiallyFilled");
        value["data"][0]["updatedTime"] = serde_json::json!("1746270400357");
        ctx.dispatch_value(&value);
        assert_eq!(ctx.recv_updated().price, Some(Price::from("94950")));
        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_identical_snapshot_advances_venue_time() {
        let mut ctx = DispatchTestContext::new();
        let mut value = new_order_value();
        ctx.accept_order(&value);

        value["data"][0]["updatedTime"] = serde_json::json!("1700000005002");
        ctx.dispatch_value(&value);
        value["data"][0]["updatedTime"] = serde_json::json!("1700000005001");
        value["data"][0]["price"] = serde_json::json!("31000");
        value["data"][0]["orderStatus"] = serde_json::json!("Filled");
        value["data"][0]["cumExecQty"] = serde_json::json!("0.010");
        ctx.dispatch_value(&value);

        let cid = ClientOrderId::from("client-1");
        assert_eq!(
            ctx.state.order_snapshots.get(&cid).unwrap().price,
            Some(Price::from("30000"))
        );
        assert_eq!(
            *ctx.state.terminal_order_quantities.get(&cid).unwrap(),
            Quantity::from("0.010")
        );
        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_accepted_with_seeded_snapshot_emits_updated_for_bbo() {
        let mut ctx = DispatchTestContext::new();
        let value = new_order_value();
        let cid = ClientOrderId::from("client-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.order_snapshots.insert(
            cid,
            OrderStateSnapshot {
                quantity: Quantity::from("0.010"),
                price: Some(Price::from("29000.00")),
                trigger_price: None,
                ..Default::default()
            },
        );

        ctx.dispatch_value(&value);

        let accepted = ctx.rx.try_recv().unwrap();
        assert!(
            matches!(accepted, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
            "Expected Accepted first, found {accepted:?}"
        );

        let updated = ctx.recv_updated();
        assert_eq!(updated.client_order_id, cid);
        assert_eq!(updated.price, Some(Price::from("30000.00")));
        assert_eq!(updated.quantity, Quantity::from("0.010"));
        assert!(updated.venue_order_id.is_some());
    }

    #[rstest]
    fn test_emit_rejection_for_place_clears_snapshot() {
        let ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("client-1");
        let identity = default_identity();
        ctx.state.order_identities.insert(cid, identity.clone());
        ctx.state.order_snapshots.insert(
            cid,
            OrderStateSnapshot {
                quantity: Quantity::from("0.010"),
                price: Some(Price::from("30000.00")),
                trigger_price: None,
                ..Default::default()
            },
        );

        emit_rejection_for_op(
            &PendingOperation::Place,
            cid,
            (identity.strategy_id, identity.instrument_id),
            None,
            "rejected",
            &ctx.emitter,
            &ctx.state,
            UnixNanos::from(1_u64),
            None,
        );

        assert!(!ctx.state.order_identities.contains_key(&cid));
        assert!(!ctx.state.order_snapshots.contains_key(&cid));
    }

    fn order_response(
        op: &str,
        ret_code: i64,
        ret_msg: &str,
        req_id: &str,
        data: serde_json::Value,
        ret_ext_info: Option<serde_json::Value>,
    ) -> BybitWsOrderResponse {
        BybitWsOrderResponse {
            op: Ustr::from(op),
            conn_id: Some("test-conn-id".to_string()),
            ret_code,
            ret_msg: ret_msg.to_string(),
            data,
            req_id: Some(req_id.to_string()),
            header: None,
            ret_ext_info,
        }
    }

    #[rstest]
    fn test_dispatch_local_not_sent_emits_order_rejected() {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("not-sent-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.pending_requests.insert(
            "req-not-sent".to_string(),
            (
                vec![cid],
                vec![None],
                PendingOperation::Place,
                Vec::new(),
                None,
            ),
        );
        dispatch_order_not_sent(
            "req-not-sent",
            "Order command was not written",
            &ctx.emitter,
            &ctx.state,
            UnixNanos::from(1_u64),
        );

        let event = ctx.rx.try_recv().expect("expected OrderRejected event");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(ref rejected))
                if rejected.client_order_id == cid
                    && rejected.reason == "Order command was not written"),
            "Expected OrderRejected for {cid}, found {event:?}"
        );
        assert!(!ctx.state.order_identities.contains_key(&cid));
        assert!(!ctx.state.pending_requests.contains_key("req-not-sent"));
    }

    #[rstest]
    #[case::modify(PendingOperation::Amend, false)]
    #[case::cancel(PendingOperation::Cancel, false)]
    #[case::claimed_option_modify(PendingOperation::Amend, true)]
    fn test_dispatch_local_refusal_preserves_each_command(
        #[case] operation: PendingOperation,
        #[case] claimed_option: bool,
    ) {
        let mut ctx = DispatchTestContext::new();
        let first = ClientOrderId::from("O-LOCAL-FIRST");
        let second = ClientOrderId::from("O-LOCAL-SECOND");
        let first_cause = UUID4::new();
        let second_cause = UUID4::new();
        let venue_order_id = VenueOrderId::from("V-LOCAL-FIRST");
        let mut strategies = [default_identity().strategy_id; 2];
        let mut instrument_id = default_identity().instrument_id;
        let option_amend_owners = if claimed_option {
            instrument_id = eth_option_instrument(0.into()).id();

            strategies = [
                StrategyId::from("OPTION-001"),
                StrategyId::from("OPTION-002"),
            ];

            Some((instrument_id, strategies.to_vec()))
        } else {
            ctx.state.order_identities.insert(first, default_identity());
            ctx.state
                .order_identities
                .insert(second, default_identity());
            None
        };

        let order_ids = [first, second];
        let venues = [Some(venue_order_id), None];
        let command_ids = [first_cause, second_cause];

        if matches!(operation, PendingOperation::Amend) {
            ctx.state.pending_amend_requests.lock().insert(
                "req-local",
                PendingAmendRequest {
                    orders: (0..2)
                        .map(|index| PendingAmendOrder {
                            client_order_id: order_ids[index],
                            venue_order_id: venues[index],
                            instrument_id,
                            strategy_id: strategies[index],
                            command_id: command_ids[index],
                            owner_strategy_id: None,
                            bound_venue_order_id: None,
                            refusal_retired: false,
                        })
                        .collect(),
                    batch: true,
                    option_price_claimed: option_amend_owners.is_some(),
                },
            );
        } else {
            ctx.state.pending_requests.insert(
                "req-local".to_string(),
                (
                    order_ids.to_vec(),
                    venues.to_vec(),
                    operation,
                    command_ids.into_iter().map(Some).collect(),
                    option_amend_owners,
                ),
            );
        }

        dispatch_order_not_sent(
            "req-local",
            "Command was not written",
            &ctx.emitter,
            &ctx.state,
            UnixNanos::from(17),
        );

        for ((client_order_id, cause, venue), strategy_id) in [
            (first, first_cause, Some(venue_order_id)),
            (second, second_cause, None),
        ]
        .into_iter()
        .zip(strategies)
        {
            let ExecutionEvent::Order(event) = ctx.rx.try_recv().unwrap() else {
                panic!("expected order outcome")
            };

            let (actual_cause, reason) = match (operation, &event) {
                (PendingOperation::Amend, OrderEventAny::ModifyDenied(event)) => {
                    (event.causation_id, event.reason.as_str())
                }
                (PendingOperation::Cancel, OrderEventAny::CancelDenied(event)) => {
                    (event.causation_id, event.reason.as_str())
                }
                _ => panic!("unexpected refusal {event:?}"),
            };

            assert_eq!(actual_cause, Some(cause));
            assert_eq!(reason, "Command was not written");
            assert_eq!(event.client_order_id(), client_order_id);
            assert_eq!(event.venue_order_id(), venue);
            assert_eq!(event.strategy_id(), strategy_id);
            assert_eq!(event.instrument_id(), instrument_id);
            assert_eq!(event.ts_event(), UnixNanos::from(17));
        }

        assert!(ctx.rx.try_recv().is_err());
        assert!(!ctx.state.pending_requests.contains_key("req-local"));
        assert_eq!(
            ctx.state.order_identities.contains_key(&first),
            !claimed_option
        );
        assert_eq!(
            ctx.state.order_identities.contains_key(&second),
            !claimed_option
        );
    }

    #[rstest]
    #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
    fn test_dispatch_single_cancel_rejection_emits_cancel_rejected() {
        let mut ctx = DispatchTestContext::new();
        let cause = UUID4::new();
        let cid = ClientOrderId::from("cancel-reject-1");
        let venue_order_id = VenueOrderId::from("venue-cancel-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.pending_requests.insert(
            "req-cancel".to_string(),
            (
                vec![cid],
                vec![Some(venue_order_id)],
                PendingOperation::Cancel,
                vec![Some(cause)],
                None,
            ),
        );

        let response = order_response(
            BYBIT_OP_ORDER_CANCEL,
            110001,
            "Order does not exist.",
            "req-cancel",
            serde_json::json!({
                "orderId": venue_order_id.to_string(),
                "orderLinkId": cid.to_string(),
            }),
            None,
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        let event = ctx.rx.try_recv().expect("expected CancelRejected event");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::CancelRejected(ref rejected)) if rejected.client_order_id == cid && rejected.causation_id == Some(cause)),
            "Expected CancelRejected for {cid}, found {event:?}"
        );
        assert!(
            ctx.rx.try_recv().is_err(),
            "Expected no extra events for single cancel rejection"
        );
    }

    #[rstest]
    #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
    fn test_dispatch_single_modify_rejection_emits_modify_rejected() {
        let mut ctx = DispatchTestContext::new();
        let cause = UUID4::new();
        let cid = ClientOrderId::from("modify-reject-1");
        let venue_order_id = VenueOrderId::from("venue-modify-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.pending_requests.insert(
            "req-modify".to_string(),
            (
                vec![cid],
                vec![Some(venue_order_id)],
                PendingOperation::Amend,
                vec![Some(cause)],
                None,
            ),
        );

        let response = order_response(
            BYBIT_OP_ORDER_AMEND,
            110003,
            "Order price exceeds allowable range.",
            "req-modify",
            serde_json::json!({
                "orderId": venue_order_id.to_string(),
                "orderLinkId": cid.to_string(),
            }),
            None,
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        let event = ctx.rx.try_recv().expect("expected ModifyRejected event");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyRejected(ref rejected)) if rejected.client_order_id == cid && rejected.causation_id == Some(cause)),
            "Expected ModifyRejected for {cid}, found {event:?}"
        );
        assert!(
            ctx.rx.try_recv().is_err(),
            "Expected no extra events for single modify rejection"
        );
    }

    #[rstest]
    #[case::absent(None, true)]
    #[case::empty(Some(""), true)]
    #[case::unknown(Some("req-amend-consumed"), false)]
    fn test_dispatch_amend_without_request_correlation(
        #[case] request_id: Option<&str>,
        #[case] legacy: bool,
    ) {
        let mut ctx = DispatchTestContext::new();
        let client_order_id = ClientOrderId::from("O-LEGACY-AMEND");
        let venue_order_id = VenueOrderId::from("V-LEGACY-AMEND");
        let identity = default_identity();
        ctx.state
            .order_identities
            .insert(client_order_id, identity.clone());
        let mut response = order_response(
            BYBIT_OP_ORDER_AMEND,
            110_001,
            "Order does not exist",
            "req-amend-consumed",
            serde_json::json!({"orderLinkId": client_order_id.as_str(), "orderId": venue_order_id.as_str()}),
            None,
        );
        response.req_id = request_id.map(str::to_owned);
        dispatch_trade_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(17));

        if legacy {
            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) =
                ctx.rx.try_recv().unwrap()
            else {
                panic!("expected the legacy amendment refusal");
            };

            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(venue_order_id));
            assert_eq!(event.strategy_id, identity.strategy_id);
            assert_eq!(event.instrument_id, identity.instrument_id);
            assert_eq!(event.reason.as_str(), "Order does not exist");
            assert_eq!(event.causation_id, None);
        }

        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    #[case::tracking_restored(true, "venue-modify-1")]
    #[case::untracked(false, "venue-modify-1")]
    #[case::conflicting_venue_binding(true, "venue-modify-other")]
    #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
    fn test_dispatch_single_modify_rejection_uses_order_ownership(
        #[case] tracked: bool,
        #[case] observed_venue_id: &str,
    ) {
        let mut ctx = DispatchTestContext::new();
        let cause = UUID4::new();
        let cid = ClientOrderId::from("modify-reject-1");
        let venue_order_id = VenueOrderId::from("venue-modify-1");
        let identity = default_identity();
        ctx.state.pending_amend_requests.lock().insert(
            "req-modify",
            PendingAmendRequest {
                orders: vec![PendingAmendOrder {
                    client_order_id: cid,
                    venue_order_id: Some(venue_order_id),
                    instrument_id: identity.instrument_id,
                    strategy_id: identity.strategy_id,
                    command_id: cause,
                    owner_strategy_id: None,
                    bound_venue_order_id: None,
                    refusal_retired: false,
                }],
                batch: false,
                option_price_claimed: false,
            },
        );

        if tracked {
            ctx.state.order_identities.insert(cid, identity);
            record_venue_order_id(cid, VenueOrderId::from(observed_venue_id), &ctx.state);
        }

        let response = order_response(
            BYBIT_OP_ORDER_AMEND,
            110_003,
            "Order price exceeds allowable range.",
            "req-modify",
            serde_json::json!({
                "orderId": venue_order_id.to_string(),
                "orderLinkId": cid.to_string(),
            }),
            None,
        );

        dispatch_trade_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        if tracked && observed_venue_id == venue_order_id.as_str() {
            let event = ctx.rx.try_recv().expect("expected ModifyRejected event");
            assert!(
                matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyRejected(ref rejected)) if rejected.client_order_id == cid && rejected.causation_id == Some(cause)),
                "Expected ModifyRejected for {cid}, found {event:?}"
            );
        }

        dispatch_trade_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));
        assert!(
            ctx.rx.try_recv().is_err(),
            "Expected no additional event on replay"
        );
    }

    #[rstest]
    #[case::single_identity_empty_list(serde_json::json!({"list": [], "orderLinkId": "O-ACTIVE", "orderId": "V-ACTIVE"}), None)]
    #[case::malformed_status_container(serde_json::json!({"list": []}), Some(serde_json::json!([{"code": 110_001, "msg": "Order does not exist"}])))]
    #[case::anonymous_failure_conflicts_with_success(
        serde_json::json!({"list":[{}, {"orderLinkId": "O-FILLED", "orderId": "V-FILLED"}]}),
        Some(serde_json::json!({"list":[{"code": 110_001, "msg": "Order does not exist"}, {"code": 0, "msg": "OK"}]})),
    )]
    #[case::identified_failure_conflicts_with_success(
        serde_json::json!({"list":[{"orderLinkId": "O-FILLED"}, {"orderId": "V-FILLED"}]}),
        Some(serde_json::json!({"list":[{"code": 110_001, "msg": "Order does not exist"}, {"code": 0, "msg": "OK"}]})),
    )]
    #[case::unidentified_lookup_error(serde_json::json!({}), None)]
    fn test_malformed_amend_batch_reply_does_not_refuse_any_leg(
        #[case] data: serde_json::Value,
        #[case] statuses: Option<serde_json::Value>,
    ) {
        let mut ctx = DispatchTestContext::new();
        let identity = default_identity();
        let filled = ClientOrderId::from("O-FILLED");
        let active = ClientOrderId::from("O-ACTIVE");
        let active_venue = VenueOrderId::from("V-ACTIVE");
        ctx.state.order_identities.insert(active, identity.clone());
        record_venue_order_id(active, active_venue, &ctx.state);

        let orders = [
            (filled, VenueOrderId::from("V-FILLED")),
            (active, active_venue),
        ]
        .into_iter()
        .map(|(client_order_id, venue_order_id)| PendingAmendOrder {
            client_order_id,
            venue_order_id: Some(venue_order_id),
            instrument_id: identity.instrument_id,
            strategy_id: identity.strategy_id,
            command_id: UUID4::new(),
            owner_strategy_id: Some(identity.strategy_id),
            bound_venue_order_id: Some(venue_order_id),
            refusal_retired: false,
        })
        .collect();

        ctx.state.pending_amend_requests.lock().insert(
            "req-malformed",
            PendingAmendRequest {
                orders,
                batch: true,
                option_price_claimed: false,
            },
        );

        let response = order_response(
            BYBIT_OP_ORDER_AMEND_BATCH,
            110_001,
            "Order does not exist",
            "req-malformed",
            data,
            statuses,
        );
        dispatch_trade_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(17));
        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    #[case::matching_link(Some("O-FIRST-VENUE"), "V-FIRST", false, true)]
    #[case::missing_link(None, "V-FIRST", false, false)]
    #[case::mismatched_link(Some("O-OTHER"), "V-FIRST", false, false)]
    #[case::invalid_venue(Some("O-FIRST-VENUE"), " ", false, false)]
    #[case::conflicting_venue(Some("O-FIRST-VENUE"), "V-FIRST", true, false)]
    fn test_dispatch_single_modify_rejection_with_first_venue_id(
        #[case] echoed_link: Option<&str>,
        #[case] echoed_venue: &str,
        #[case] conflicting_binding: bool,
        #[case] refused: bool,
    ) {
        let mut ctx = DispatchTestContext::new();
        let identity = default_identity();
        let client_order_id = ClientOrderId::from("O-FIRST-VENUE");
        let command_id = UUID4::new();

        if conflicting_binding {
            record_venue_order_id(
                ClientOrderId::from("O-OTHER"),
                VenueOrderId::from(echoed_venue),
                &ctx.state,
            );
        }

        ctx.state.pending_amend_requests.lock().insert(
            "req-first-venue",
            PendingAmendRequest {
                orders: vec![PendingAmendOrder {
                    client_order_id,
                    venue_order_id: None,
                    instrument_id: identity.instrument_id,
                    strategy_id: identity.strategy_id,
                    command_id,
                    owner_strategy_id: Some(identity.strategy_id),
                    bound_venue_order_id: None,
                    refusal_retired: false,
                }],
                batch: false,
                option_price_claimed: false,
            },
        );

        let mut data = serde_json::json!({"orderId": echoed_venue});
        if let Some(link) = echoed_link {
            data["orderLinkId"] = serde_json::json!(link);
        }

        let response = order_response(
            BYBIT_OP_ORDER_AMEND,
            110_001,
            "Order does not exist",
            "req-first-venue",
            data,
            None,
        );
        dispatch_trade_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(17));

        if refused {
            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) =
                ctx.rx.try_recv().unwrap()
            else {
                panic!("expected the amendment refusal");
            };

            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, None);
            assert_eq!(event.instrument_id, identity.instrument_id);
            assert_eq!(event.strategy_id, identity.strategy_id);
            assert_eq!(event.causation_id, Some(command_id));
            assert_eq!(event.reason.as_str(), "Order does not exist");
        }

        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    #[case::sibling_binding(false, false, true, true, false)]
    #[case::retired_sibling(true, false, true, true, false)]
    #[case::duplicated_response_only_venue(false, true, true, true, false)]
    #[case::anonymous_per_item(false, false, false, true, false)]
    #[case::whole_batch(false, false, false, false, false)]
    #[case::misaligned_venue_only_success(false, false, false, true, true)]
    fn test_dispatch_batch_amend_rejection_isolates_siblings(
        #[case] retire: bool,
        #[case] unbound: bool,
        #[case] identified: bool,
        #[case] per_item: bool,
        #[case] venue_success: bool,
    ) {
        let mut ctx = DispatchTestContext::new();
        let identity = default_identity();
        let active = ClientOrderId::from("O-ACTIVE");
        let sibling = ClientOrderId::from("O-SIBLING");
        let venue_order_id = VenueOrderId::from("V-SIBLING");

        let active_venue_order_id = if retire {
            VenueOrderId::from("V-ACTIVE")
        } else {
            venue_order_id
        };

        let sibling_command_id = UUID4::new();
        let orders = vec![
            PendingAmendOrder {
                client_order_id: active,
                venue_order_id: (!unbound).then_some(active_venue_order_id),
                instrument_id: identity.instrument_id,
                strategy_id: identity.strategy_id,
                command_id: UUID4::new(),
                owner_strategy_id: Some(identity.strategy_id),
                bound_venue_order_id: None,
                refusal_retired: false,
            },
            PendingAmendOrder {
                client_order_id: sibling,
                venue_order_id: None,
                instrument_id: identity.instrument_id,
                strategy_id: identity.strategy_id,
                command_id: sibling_command_id,
                owner_strategy_id: Some(identity.strategy_id),
                bound_venue_order_id: (!unbound).then_some(venue_order_id),
                refusal_retired: false,
            },
        ];
        ctx.state.pending_amend_requests.lock().insert(
            "req-batch-siblings",
            PendingAmendRequest {
                orders,
                batch: true,
                option_price_claimed: false,
            },
        );

        if retire {
            ctx.state.retire_amend_refusals(active);
        }

        let data = if identified {
            serde_json::json!({"list": [
                {"orderLinkId": active.as_str(), "orderId": active_venue_order_id.as_str()},
                {"orderLinkId": sibling.as_str(), "orderId": venue_order_id.as_str()},
            ]})
        } else if venue_success {
            serde_json::json!({"list": [{"orderId": venue_order_id.as_str()}, {}]})
        } else if per_item {
            serde_json::json!({"list": [{}, {"orderId": "", "orderLinkId": ""}]})
        } else {
            serde_json::json!({})
        };

        let expected_reason = if per_item {
            "Order does not exist"
        } else {
            "Category is not supported"
        };

        let response = order_response(
            BYBIT_OP_ORDER_AMEND_BATCH,
            if per_item { 0 } else { 10_404 },
            expected_reason,
            "req-batch-siblings",
            data,
            per_item.then(|| {
                serde_json::json!({"list": [
                    {"code": if venue_success { 0 } else { 110_001 }, "msg": "first leg"},
                    {"code": 110_001, "msg": "Order does not exist"},
                ]})
            }),
        );

        dispatch_trade_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(17));

        if unbound || venue_success {
            assert!(ctx.rx.try_recv().is_err());
            return;
        }

        let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) =
            ctx.rx.try_recv().unwrap()
        else {
            panic!("expected the sibling amendment refusal");
        };

        assert_eq!(event.client_order_id, sibling);
        assert_eq!(event.venue_order_id, Some(venue_order_id));
        assert_eq!(event.causation_id, Some(sibling_command_id));
        assert_eq!(event.reason.as_str(), expected_reason);
        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    #[case::whole_failure(None, None, true, true, true, None)]
    #[case::mixed_with_envelope_failure(Some(0), Some("V-AMEND-0"), true, false, true, None)]
    #[case::malformed_identifier(Some(110_001), Some(" "), true, false, true, None)]
    #[case::conflicting_identifier(Some(110_001), Some("V-AMEND-1"), true, false, true, None)]
    #[case::sibling_venue_binding(Some(110_001), Some("V-AMEND-1"), false, false, true, None)]
    #[case::malformed_status(None, Some("V-AMEND-0"), true, false, true, None)]
    #[case::short_statuses(Some(110_001), Some("V-AMEND-0"), true, false, false, None)]
    #[case::reordered_client_link(Some(110_001), Some("V-AMEND-0"), true, true, false, Some(true))]
    #[case::reordered_venue_id(Some(110_001), Some("V-AMEND-0"), true, true, false, Some(false))]
    fn test_dispatch_batch_amend_rejection_keeps_items_correlated(
        #[case] first_code: Option<i64>,
        #[case] first_response_id: Option<&str>,
        #[case] first_venue_known: bool,
        #[case] first_refused: bool,
        #[case] second_refused: bool,
        #[case] reordered_has_link: Option<bool>,
    ) {
        use serde_json::json;

        let mut ctx = DispatchTestContext::new();
        let instrument_id = default_identity().instrument_id;
        let mut orders = Vec::new();
        let mut expected = Vec::new();

        for index in 0..2 {
            let client_order_id = ClientOrderId::from(format!("O-AMEND-{index}"));
            let venue_order_id = VenueOrderId::from(format!("V-AMEND-{index}"));
            let strategy_id = StrategyId::from(format!("AMEND-00{index}"));
            let command_id = UUID4::new();
            ctx.state.order_identities.insert(
                client_order_id,
                OrderIdentity {
                    strategy_id,
                    ..default_identity()
                },
            );

            let venue_known = index == 1 || first_venue_known;
            if venue_known {
                record_venue_order_id(client_order_id, venue_order_id, &ctx.state);
            }

            orders.push(PendingAmendOrder {
                client_order_id,
                venue_order_id: venue_known.then_some(venue_order_id),
                instrument_id,
                strategy_id,
                command_id,
                owner_strategy_id: None,
                bound_venue_order_id: None,
                refusal_retired: false,
            });

            if [first_refused, second_refused][index] {
                expected.push((client_order_id, venue_order_id, strategy_id, command_id));
            }
        }

        ctx.state.pending_amend_requests.lock().insert(
            "req-batch-amend",
            PendingAmendRequest {
                orders,
                batch: true,
                option_price_claimed: false,
            },
        );

        let reason = if first_response_id.is_none() {
            "Category is not supported"
        } else {
            "Order does not exist"
        };

        let mut response = order_response(
            BYBIT_OP_ORDER_AMEND,
            10_404,
            "Category is not supported",
            "req-batch-amend",
            json!({}),
            None,
        );
        dispatch_trade_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(17));
        assert!(ctx.rx.try_recv().is_err());

        response.op = Ustr::from(BYBIT_OP_ORDER_AMEND_BATCH);

        if let Some(first_response_id) = first_response_id {
            response.data = json!({"list": [
                {"orderId": first_response_id, "orderLinkId": if first_venue_known { "O-AMEND-0" } else { "" }},
                {"orderId": "V-AMEND-1", "orderLinkId": "O-AMEND-1"},
            ]});
            response.ret_ext_info = Some(json!({"list": [
                {"code": first_code, "msg": "First item"},
                {"code": 110_001, "msg": reason},
            ]}));

            if let Some(has_link) = reordered_has_link {
                response.data["list"][0]["orderLinkId"] =
                    json!(if has_link { "O-AMEND-0" } else { "" });
                response.data["list"].as_array_mut().unwrap().swap(0, 1);
                let statuses = response.ret_ext_info.as_mut().unwrap()["list"]
                    .as_array_mut()
                    .unwrap();
                statuses[0]["msg"] = json!(reason);
                statuses[1] = json!({"code": 0, "msg": "OK"});
                statuses.swap(0, 1);
            } else if !second_refused {
                response.ret_ext_info.as_mut().unwrap()["list"]
                    .as_array_mut()
                    .unwrap()
                    .pop();
            }
        }

        dispatch_trade_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(17));

        for (client_order_id, venue_order_id, strategy_id, command_id) in expected {
            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) =
                ctx.rx.try_recv().unwrap()
            else {
                panic!("expected ModifyRejected for {client_order_id}");
            };

            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.strategy_id, strategy_id);
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(venue_order_id));
            assert_eq!(event.causation_id, Some(command_id));
            assert_eq!(event.reason.as_str(), reason);
        }

        assert!(ctx.rx.try_recv().is_err());
    }

    #[rstest]
    #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
    fn test_dispatch_single_place_rejection_emits_order_rejected() {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("place-reject-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.pending_requests.insert(
            "req-place".to_string(),
            (
                vec![cid],
                vec![None],
                PendingOperation::Place,
                Vec::new(),
                None,
            ),
        );

        let response = order_response(
            BYBIT_OP_ORDER_CREATE,
            110017,
            "orderQty will be truncated to zero",
            "req-place",
            serde_json::json!({
                "orderLinkId": cid.to_string(),
            }),
            None,
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        let event = ctx.rx.try_recv().expect("expected OrderRejected event");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(ref rejected))
                if rejected.client_order_id == cid
                    && rejected.reason == "orderQty will be truncated to zero"),
            "Expected OrderRejected for {cid}, found {event:?}"
        );
        assert!(ctx.rx.try_recv().is_err());
        assert!(!ctx.state.order_identities.contains_key(&cid));
    }

    #[rstest]
    #[case::place_frequency(PendingOperation::Place, BYBIT_OP_ORDER_CREATE, 10429)]
    #[case::amend_frequency(PendingOperation::Amend, BYBIT_OP_ORDER_AMEND, 10429)]
    #[case::cancel_frequency(PendingOperation::Cancel, BYBIT_OP_ORDER_CANCEL, 10429)]
    #[case::place_visits(PendingOperation::Place, BYBIT_OP_ORDER_CREATE, 10006)]
    #[case::amend_visits(PendingOperation::Amend, BYBIT_OP_ORDER_AMEND, 10006)]
    #[case::cancel_visits(PendingOperation::Cancel, BYBIT_OP_ORDER_CANCEL, 10006)]
    fn test_dispatch_single_rate_limit_emits_no_terminal_rejection(
        #[case] operation: PendingOperation,
        #[case] op: &str,
        #[case] ret_code: i64,
    ) {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("rate-limit-1");
        let venue_order_id = VenueOrderId::from("venue-rate-limit-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.pending_requests.insert(
            "req-rate-limit".to_string(),
            (
                vec![cid],
                vec![Some(venue_order_id)],
                operation,
                Vec::new(),
                None,
            ),
        );

        let response = order_response(
            op,
            ret_code,
            "rate limit",
            "req-rate-limit",
            serde_json::json!({
                "orderId": venue_order_id.to_string(),
                "orderLinkId": cid.to_string(),
            }),
            None,
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        assert!(
            ctx.rx.try_recv().is_err(),
            "Rate-limit response must not emit a terminal rejection"
        );
        assert!(ctx.state.order_identities.contains_key(&cid));
        assert!(!ctx.state.pending_requests.contains_key("req-rate-limit"));
    }

    #[rstest]
    fn test_dispatch_single_modify_server_error_keeps_outcome_unresolved() {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("modify-server-error-1");
        let venue_order_id = VenueOrderId::from("venue-modify-server-error-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.pending_requests.insert(
            "req-modify-server-error".to_string(),
            (
                vec![cid],
                vec![Some(venue_order_id)],
                PendingOperation::Amend,
                Vec::new(),
                None,
            ),
        );

        let response = order_response(
            BYBIT_OP_ORDER_AMEND,
            10016,
            "Internal server error.",
            "req-modify-server-error",
            serde_json::json!({
                "orderId": venue_order_id.to_string(),
                "orderLinkId": cid.to_string(),
            }),
            None,
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        assert!(
            ctx.rx.try_recv().is_err(),
            "Expected no ModifyRejected event for server error response"
        );
        assert!(ctx.state.order_identities.contains_key(&cid));
    }

    #[rstest]
    fn test_dispatch_batch_cancel_top_level_failure_does_not_emit_cancel_rejected() {
        let mut ctx = DispatchTestContext::new();
        let cid_1 = ClientOrderId::from("batch-cancel-1");
        let cid_2 = ClientOrderId::from("batch-cancel-2");
        ctx.state.order_identities.insert(cid_1, default_identity());
        ctx.state.order_identities.insert(cid_2, default_identity());
        ctx.state.pending_requests.insert(
            "req-batch-cancel".to_string(),
            (
                vec![cid_1, cid_2],
                vec![
                    Some(VenueOrderId::from("venue-batch-1")),
                    Some(VenueOrderId::from("venue-batch-2")),
                ],
                PendingOperation::Cancel,
                Vec::new(),
                None,
            ),
        );

        let response = order_response(
            BYBIT_OP_ORDER_CANCEL_BATCH,
            10016,
            "Internal server error.",
            "req-batch-cancel",
            serde_json::json!({}),
            None,
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        assert!(
            ctx.rx.try_recv().is_err(),
            "Expected no CancelRejected events for ambiguous batch failure"
        );
        assert!(ctx.state.order_identities.contains_key(&cid_1));
        assert!(ctx.state.order_identities.contains_key(&cid_2));
    }

    #[rstest]
    fn test_dispatch_single_item_batch_cancel_top_level_failure_does_not_emit_cancel_rejected() {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("batch-cancel-single");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.pending_requests.insert(
            "req-batch-cancel-single".to_string(),
            (
                vec![cid],
                vec![Some(VenueOrderId::from("venue-batch-single"))],
                PendingOperation::Cancel,
                Vec::new(),
                None,
            ),
        );

        let response = order_response(
            BYBIT_OP_ORDER_CANCEL_BATCH,
            10016,
            "Internal server error.",
            "req-batch-cancel-single",
            serde_json::json!({}),
            None,
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        assert!(
            ctx.rx.try_recv().is_err(),
            "Expected no CancelRejected event for ambiguous one-item batch failure"
        );
        assert!(ctx.state.order_identities.contains_key(&cid));
    }

    #[rstest]
    #[case::place(PendingOperation::Place, BYBIT_OP_ORDER_CREATE_BATCH, 10429)]
    #[case::amend(PendingOperation::Amend, BYBIT_OP_ORDER_AMEND_BATCH, 10429)]
    #[case::cancel(PendingOperation::Cancel, BYBIT_OP_ORDER_CANCEL_BATCH, 10006)]
    fn test_dispatch_batch_top_level_rate_limit_emits_no_terminal_rejection(
        #[case] operation: PendingOperation,
        #[case] op: &str,
        #[case] ret_code: i64,
    ) {
        let mut ctx = DispatchTestContext::new();
        let cid_1 = ClientOrderId::from("batch-rate-1");
        let cid_2 = ClientOrderId::from("batch-rate-2");
        ctx.state.order_identities.insert(cid_1, default_identity());
        ctx.state.order_identities.insert(cid_2, default_identity());
        ctx.state.pending_requests.insert(
            "req-batch-rate".to_string(),
            (
                vec![cid_1, cid_2],
                vec![
                    Some(VenueOrderId::from("venue-rate-1")),
                    Some(VenueOrderId::from("venue-rate-2")),
                ],
                operation,
                Vec::new(),
                None,
            ),
        );

        let response = order_response(
            op,
            ret_code,
            "rate limit",
            "req-batch-rate",
            serde_json::json!({}),
            None,
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        assert!(
            ctx.rx.try_recv().is_err(),
            "Batch rate-limit response must not emit a terminal rejection"
        );
        assert!(ctx.state.order_identities.contains_key(&cid_1));
        assert!(ctx.state.order_identities.contains_key(&cid_2));
        assert!(!ctx.state.pending_requests.contains_key("req-batch-rate"));
    }

    #[rstest]
    fn test_dispatch_batch_cancel_per_item_error_emits_only_failed_item(
        #[values(false, true)] repeated: bool,
    ) {
        let mut ctx = DispatchTestContext::new();
        let cid_1 = ClientOrderId::from("batch-cancel-ok");
        let cid_2 = if repeated {
            cid_1
        } else {
            ClientOrderId::from("batch-cancel-reject")
        };

        let causes = [UUID4::new(), UUID4::new()];
        ctx.state.order_identities.insert(cid_1, default_identity());
        ctx.state.order_identities.insert(cid_2, default_identity());
        ctx.state.pending_requests.insert(
            "req-batch-mixed".to_string(),
            (
                vec![cid_1, cid_2],
                vec![
                    Some(VenueOrderId::from("venue-batch-ok")),
                    Some(VenueOrderId::from("venue-batch-reject")),
                ],
                PendingOperation::Cancel,
                causes.into_iter().map(Some).collect(),
                None,
            ),
        );

        #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
        let response = order_response(
            BYBIT_OP_ORDER_CANCEL_BATCH,
            0,
            "OK",
            "req-batch-mixed",
            serde_json::json!({
                "list": [
                    {"orderId": "venue-batch-ok", "orderLinkId": cid_1.to_string()},
                    {"orderId": "venue-batch-reject", "orderLinkId": cid_2.to_string()}
                ]
            }),
            Some(serde_json::json!({
                "list": [
                    {"code": 0, "msg": "OK"},
                    {"code": 170213, "msg": "Order does not exist."}
                ]
            })),
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        let event = ctx.rx.try_recv().expect("expected CancelRejected event");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::CancelRejected(ref rejected)) if rejected.client_order_id == cid_2 && rejected.causation_id == Some(causes[1])),
            "Expected CancelRejected for failed batch item {cid_2}, found {event:?}"
        );
        assert!(
            ctx.rx.try_recv().is_err(),
            "Expected no CancelRejected event for successful batch item"
        );
    }

    #[rstest]
    #[case::place(PendingOperation::Place, BYBIT_OP_ORDER_CREATE_BATCH, 10006)]
    #[case::amend(PendingOperation::Amend, BYBIT_OP_ORDER_AMEND_BATCH, 10429)]
    #[case::cancel(PendingOperation::Cancel, BYBIT_OP_ORDER_CANCEL_BATCH, 10006)]
    fn test_dispatch_batch_per_item_rate_limit_emits_no_terminal_rejection(
        #[case] operation: PendingOperation,
        #[case] op: &str,
        #[case] code: i64,
    ) {
        let mut ctx = DispatchTestContext::new();
        let cid = ClientOrderId::from("batch-item-rate-limit");
        let venue_order_id = VenueOrderId::from("venue-batch-rate-limit");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.pending_requests.insert(
            "req-batch-item-rate-limit".to_string(),
            (
                vec![cid],
                vec![Some(venue_order_id)],
                operation,
                Vec::new(),
                None,
            ),
        );

        let response = order_response(
            op,
            0,
            "OK",
            "req-batch-item-rate-limit",
            serde_json::json!({
                "list": [
                    {"orderId": venue_order_id.to_string(), "orderLinkId": cid.to_string()}
                ]
            }),
            Some(serde_json::json!({
                "list": [
                    {"code": code, "msg": "rate limit"}
                ]
            })),
        );

        dispatch_order_response(&response, &ctx.emitter, &ctx.state, UnixNanos::from(1_u64));

        assert!(
            ctx.rx.try_recv().is_err(),
            "Per-item rate-limit response must not emit a terminal rejection"
        );
        assert!(ctx.state.order_identities.contains_key(&cid));
        assert!(
            !ctx.state
                .pending_requests
                .contains_key("req-batch-item-rate-limit")
        );
    }

    #[rstest]
    fn test_dispatch_filled_with_seeded_snapshot_emits_updated_for_bbo() {
        let mut ctx = DispatchTestContext::new();
        let mut value = new_order_value();
        value["data"][0]["orderStatus"] = serde_json::Value::String("Filled".to_string());
        value["data"][0]["cumExecQty"] = serde_json::Value::String("0.010".to_string());
        let cid = ClientOrderId::from("client-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.order_snapshots.insert(
            cid,
            OrderStateSnapshot {
                quantity: Quantity::from("0.010"),
                price: Some(Price::from("29000.00")),
                trigger_price: None,
                ..Default::default()
            },
        );

        ctx.dispatch_value(&value);

        let accepted_event = ctx.rx.try_recv().unwrap();
        let accepted = match accepted_event {
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) => accepted,
            other => panic!("Expected Accepted first, found {other:?}"),
        };
        assert_eq!(accepted.client_order_id, cid);
        assert!(!accepted.venue_order_id.to_string().is_empty());

        let updated = ctx.recv_updated();
        assert_eq!(updated.client_order_id, cid);
        assert_eq!(updated.price, Some(Price::from("30000.00")));
        assert_eq!(updated.quantity, Quantity::from("0.010"));
        assert_eq!(updated.trigger_price, None);
        assert_eq!(updated.venue_order_id, Some(accepted.venue_order_id));

        let stored = ctx.state.order_snapshots.get(&cid).unwrap();
        assert_eq!(stored.price, Some(Price::from("30000.00")));
    }

    #[rstest]
    fn test_dispatch_accepted_with_matching_seeded_snapshot_no_updated() {
        let mut ctx = DispatchTestContext::new();
        let value = new_order_value();
        let cid = ClientOrderId::from("client-1");
        ctx.state.order_identities.insert(cid, default_identity());
        ctx.state.order_snapshots.insert(
            cid,
            OrderStateSnapshot {
                quantity: Quantity::from("0.010"),
                price: Some(Price::from("30000.00")),
                trigger_price: None,
                ..Default::default()
            },
        );

        ctx.dispatch_value(&value);

        let accepted = ctx.rx.try_recv().unwrap();
        assert!(matches!(
            accepted,
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        assert!(
            ctx.rx.try_recv().is_err(),
            "Expected no OrderUpdated when seed matches venue snapshot"
        );
    }

    #[rstest]
    #[case::price_changed(
        Some(Price::from("100.00")),
        None,
        Quantity::from("1.000"),
        Some(Price::from("200.00")),
        None,
        Quantity::from("1.000"),
        true
    )]
    #[case::trigger_changed(
        None,
        Some(Price::from("100.00")),
        Quantity::from("1.000"),
        None,
        Some(Price::from("90.00")),
        Quantity::from("1.000"),
        true
    )]
    #[case::qty_changed(
        Some(Price::from("100.00")),
        None,
        Quantity::from("1.000"),
        Some(Price::from("100.00")),
        None,
        Quantity::from("2.000"),
        true
    )]
    #[case::no_change(
        Some(Price::from("100.00")),
        None,
        Quantity::from("1.000"),
        Some(Price::from("100.00")),
        None,
        Quantity::from("1.000"),
        false
    )]
    fn test_is_snapshot_updated(
        #[case] prev_price: Option<Price>,
        #[case] prev_trigger: Option<Price>,
        #[case] prev_qty: Quantity,
        #[case] new_price: Option<Price>,
        #[case] new_trigger: Option<Price>,
        #[case] new_qty: Quantity,
        #[case] expected: bool,
    ) {
        let previous = OrderStateSnapshot {
            quantity: prev_qty,
            price: prev_price,
            trigger_price: prev_trigger,
            ..Default::default()
        };

        let new_snapshot = OrderStateSnapshot {
            quantity: new_qty,
            price: new_price,
            trigger_price: new_trigger,
            ..Default::default()
        };

        assert_eq!(is_snapshot_updated(&new_snapshot, &previous), expected);
    }

    #[rstest]
    fn test_record_order_snapshot_no_previous() {
        let state = WsDispatchState::default();
        let cid = ClientOrderId::from("test-1");

        let mut new_snapshot = OrderStateSnapshot {
            quantity: Quantity::from("1.000"),
            price: Some(Price::from("100.00")),
            trigger_price: None,
            ..Default::default()
        };

        assert!(!record_order_snapshot(
            &mut new_snapshot,
            cid,
            false,
            &state
        ));
    }

    #[rstest]
    #[case::limit_order("30000", "0", Some(Price::from("30000.00")), None)]
    #[case::limit_order_padded_trigger("30000", "0.0000", Some(Price::from("30000.00")), None)]
    #[case::conditional("0", "29000", None, Some(Price::from("29000.00")))]
    #[case::conditional_padded_price("0.0000", "29000", None, Some(Price::from("29000.00")))]
    #[case::conditional_small_trigger("0.0000", "0.2", None, Some(Price::from("0.20")))]
    #[case::invalid_price("0.0.0", "29000", None, Some(Price::from("29000.00")))]
    #[case::invalid_trigger("30000", "0.0.0", Some(Price::from("30000.00")), None)]
    #[case::both(
        "30000",
        "29000",
        Some(Price::from("30000.00")),
        Some(Price::from("29000.00"))
    )]
    fn test_parse_order_snapshot(
        #[case] price: &str,
        #[case] trigger: &str,
        #[case] expected_price: Option<Price>,
        #[case] expected_trigger: Option<Price>,
    ) {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["price"] = serde_json::Value::String(price.to_string());
        value["data"][0]["triggerPrice"] = serde_json::Value::String(trigger.to_string());
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_value(value).unwrap();

        let snapshot = parse_order_snapshot(&msg.data[0], &instrument).unwrap();
        assert_eq!(snapshot.price, expected_price);
        assert_eq!(snapshot.trigger_price, expected_trigger);
        assert_eq!(snapshot.quantity, Quantity::from("0.010"));
    }

    #[rstest]
    fn test_parse_option_order_snapshot_preserves_price() {
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        let instrument = eth_option_instrument(ts);
        let json = load_test_json("ws_account_order_option.json");
        let mut msg: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        msg.data[0].price = "4.795".to_string();
        msg.data[0].qty = "0.5".to_string();

        let snapshot = parse_order_snapshot(&msg.data[0], &instrument).unwrap();

        assert_eq!(snapshot.price.unwrap().as_decimal(), dec!(4.795));
        assert_eq!(snapshot.quantity.as_decimal(), dec!(0.5));
    }

    #[rstest]
    #[case::order_price(false)]
    #[case::trigger_price(true)]
    fn test_option_snapshot_with_invalid_price_preserves_tracked_order(#[case] trigger: bool) {
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        let instrument = eth_option_instrument(ts);
        let instrument_id = instrument.id();

        let identity = OrderIdentity {
            instrument_id,
            ..default_identity()
        };

        let state = WsDispatchState::default();
        let (emitter, mut events) = create_emitter();
        let client_order_id = ClientOrderId::from("tracked-option");
        let quantity = Quantity::from("0.5");
        let price = Some(Price::from("4.79"));
        state.order_snapshots.insert(
            client_order_id,
            OrderStateSnapshot {
                quantity,
                price,
                trigger_price: price,
                ..Default::default()
            },
        );

        let json = load_test_json("ws_account_order_option.json");
        let mut message: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        let order = &mut message.data[0];
        let excess = "0".repeat(usize::from(FIXED_PRECISION) - 2);
        let invalid_price = format!("4.79{excess}1");
        order.qty = "0.6".to_string();
        order.price = "4.79".to_string();
        order.trigger_price = "4.79".to_string();
        if trigger {
            order.trigger_price = invalid_price;
        } else {
            order.price = invalid_price;
        }

        emit_order_updated_if_changed(
            order,
            &instrument,
            client_order_id,
            &identity,
            test_account_id(),
            ts,
            false,
            &state,
            &emitter,
        );

        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        let snapshot = state.order_snapshots.get(&client_order_id).unwrap();
        assert_eq!(snapshot.quantity, quantity);
        assert_eq!(snapshot.price, price);
        assert_eq!(snapshot.trigger_price, price);
    }

    #[rstest]
    fn test_parse_order_snapshot_invalid_qty_returns_none() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["qty"] = serde_json::Value::String(String::new());
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_value(value).unwrap();

        assert!(parse_order_snapshot(&msg.data[0], &instrument).is_none());
    }

    #[rstest]
    fn test_dispatch_order_updated_on_partially_filled_price_change() {
        let mut ctx = DispatchTestContext::new();
        let value = new_order_value();
        ctx.accept_order(&value);

        let mut amended = value;
        amended["data"][0]["orderStatus"] =
            serde_json::Value::String("PartiallyFilled".to_string());
        amended["data"][0]["cumExecQty"] = serde_json::Value::String("0.005".to_string());
        amended["data"][0]["price"] = serde_json::Value::String("31000".to_string());
        ctx.dispatch_value(&amended);

        let updated = ctx.recv_updated();
        assert_eq!(updated.client_order_id, ClientOrderId::from("client-1"));
        assert_eq!(updated.price, Some(Price::from("31000.00")));
    }
}
