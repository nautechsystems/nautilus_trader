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

//! WebSocket dispatch state for tracked/external order routing.
//!
//! Orders submitted through this client and active local orders restored from the cache have their
//! identity registered in [`WsDispatchState`]. User data stream messages route by registered identity:
//! - Tracked orders produce typed order events (`OrderAccepted`, `OrderFilled`, etc.).
//! - Untracked orders fall back to execution reports for reconciliation.
//!
//! Tracked terminal orders retain bounded replay evidence: order status reports are suppressed,
//! and unseen late trades produce fill reports.

use std::sync::Arc;

use ahash::AHashSet;
use dashmap::{DashMap, mapref::entry::Entry};
use indexmap::IndexMap;
use nautilus_common::cache::fifo::{FifoCache, FifoCacheMap};
use nautilus_core::{AtomicSet, UUID4, UnixNanos};
use nautilus_live::ExecutionEventEmitter;
use nautilus_model::{
    enums::{OrderSide, OrderType},
    events::{OrderAccepted, OrderCanceled, OrderEventAny, OrderUpdated},
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, TraderId,
        VenueOrderId,
    },
    orders::{Order, OrderAny},
    reports::{FillReport, OrderStatusReport},
    types::{Price, Quantity},
};
use parking_lot::Mutex;
use ustr::Ustr;

pub(crate) const DEDUP_CAPACITY: usize = 10_000;

/// The type of operation a pending WS API request represents.
#[derive(Clone, Copy, Debug)]
pub enum PendingOperation {
    Place,
    Cancel,
    Modify,
}

/// A pending WS API request awaiting a response.
///
/// The client registers the request in [`WsDispatchState::pending_requests`] before
/// sending it. Spot cancels retain the strategy, instrument, and optional target
/// venue order ID in [`Self::cancel_identity`]. The client uses this fallback
/// for definitive rejections only when [`WsDispatchState::order_identities`]
/// has no entry for the order at reply time.
#[derive(Clone, Debug)]
pub struct PendingRequest {
    pub command_id: Option<UUID4>,
    pub client_order_id: ClientOrderId,
    pub venue_order_id: Option<VenueOrderId>,
    pub operation: PendingOperation,
    pub cancel_identity: Option<(StrategyId, InstrumentId, Option<VenueOrderId>)>,
}

/// Outcome of a cancel-replace request, tracked by its `cancelNewClientOrderId`.
///
/// The cancel half's `CANCELED` report and the venue's response arrive in either
/// order, so whichever comes second completes the picture.
#[derive(Clone, Debug)]
enum CancelReplaceOutcome {
    Pending,
    /// The cancel report arrived; withheld while the replacement is pending or succeeded.
    ///
    /// Parsed at that point so it can be replayed even for an order without a
    /// dispatch identity, such as an external order.
    Canceled(Box<OrderStatusReport>),
    /// The venue rejected the request before any cancel report arrived.
    Rejected,
}

/// Order identity context registered on submission or restored for an active local order.
///
/// Provides the strategy and instrument metadata needed to construct
/// typed order events without accessing the cache from the async dispatch task.
/// The quantity and quote-sizing flag retain the order's sizing intent.
#[derive(Clone, Debug)]
pub struct OrderIdentity {
    pub instrument_id: InstrumentId,
    pub strategy_id: StrategyId,
    pub order_side: OrderSide,
    pub order_type: OrderType,
    pub price: Option<Price>,
    pub quantity: Quantity,
    pub is_quote_quantity: bool,
    pub venue_position_id: Option<PositionId>,
}

#[derive(Clone, Copy, Debug)]
struct AlgoOrderIds {
    algo: Option<VenueOrderId>,
    current: VenueOrderId,
    recovered: bool,
}

impl AlgoOrderIds {
    fn validate_child(
        self,
        parent: Option<VenueOrderId>,
        child: VenueOrderId,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.algo
                .zip(parent)
                .is_none_or(|(known, reported)| known == reported)
                && (self.algo == Some(self.current) || self.current == child),
            "Conflicting Binance Futures Algo order IDs for child {child}"
        );
        Ok(())
    }
}

/// Tracks order lifecycle state for dispatch routing.
///
/// Orders with a registered identity produce typed order events. Untracked orders
/// fall back to execution reports for reconciliation. For restored orders, accepted and filled
/// state remains available until terminal cleanup, independent of the bounded deduplication caches.
/// Restored trade IDs remain available in the bounded terminal replay evidence after cleanup.
#[derive(Debug)]
pub struct WsDispatchState {
    pub order_identities: DashMap<ClientOrderId, OrderIdentity>,
    pub pending_requests: DashMap<String, PendingRequest>,
    pub pending_cancel_all_requests: DashMap<String, UUID4>,
    pub(crate) cancels_unresolved: Arc<AtomicSet<ClientOrderId>>,
    pub(crate) order_lists: DashMap<ClientOrderId, OrderListIdentity>,
    pub(crate) algo_order_resolved: tokio::sync::Notify,
    algo_order_ids: DashMap<ClientOrderId, AlgoOrderIds>,
    order_updates: DashMap<ClientOrderId, OrderBinding>,
    orders_restored: DashMap<ClientOrderId, RestoredOrderState>,
    orders_terminal: Mutex<FifoCacheMap<ClientOrderId, TerminalOrderState, DEDUP_CAPACITY>>,
    replacements: DashMap<ClientOrderId, PendingReplacement>,
    seen_trade_ids: Arc<Mutex<FifoCache<(Ustr, i64), DEDUP_CAPACITY>>>,
    emitted_accepted: Mutex<FifoCache<ClientOrderId, DEDUP_CAPACITY>>,
    filled_orders: Mutex<FifoCache<ClientOrderId, DEDUP_CAPACITY>>,
    /// Cancel-replace request IDs mapped to their `cancelNewClientOrderId`.
    pub cancel_replace_request_ids: DashMap<String, String>,
    cancel_replace_outcomes: Mutex<FifoCacheMap<String, CancelReplaceOutcome, DEDUP_CAPACITY>>,
}

impl Default for WsDispatchState {
    fn default() -> Self {
        Self {
            order_identities: DashMap::new(),
            pending_requests: DashMap::new(),
            pending_cancel_all_requests: DashMap::new(),
            cancels_unresolved: Arc::new(AtomicSet::new()),
            order_lists: DashMap::new(),
            algo_order_resolved: tokio::sync::Notify::new(),
            algo_order_ids: DashMap::new(),
            order_updates: DashMap::new(),
            orders_restored: DashMap::new(),
            orders_terminal: Mutex::new(FifoCacheMap::new()),
            replacements: DashMap::new(),
            seen_trade_ids: Arc::new(Mutex::new(FifoCache::new())),
            emitted_accepted: Mutex::new(FifoCache::new()),
            filled_orders: Mutex::new(FifoCache::new()),
            cancel_replace_request_ids: DashMap::new(),
            cancel_replace_outcomes: Mutex::new(FifoCacheMap::new()),
        }
    }
}

impl WsDispatchState {
    pub(crate) fn restore_order(
        &self,
        order: &OrderAny,
        venue_position_id: Option<PositionId>,
        price_precision: u8,
    ) {
        let cid = order.client_order_id();

        let Entry::Vacant(entry) = self.order_identities.entry(cid) else {
            return;
        };

        if self.is_terminal(&cid) {
            return;
        }

        let accepted = order.ts_accepted().is_some();
        self.orders_restored.insert(
            cid,
            RestoredOrderState {
                trade_ids: order.trade_ids().into_iter().copied().collect(),
                accepted,
                filled: order.filled_qty().is_positive(),
                recovered_qty: None,
            },
        );

        if let Some(venue_order_id) = order.venue_order_id()
            && !order.is_quote_quantity()
        {
            let current = OrderUpdate {
                venue_order_id,
                quantity: order.quantity(),
                price: order
                    .price()
                    .unwrap_or_else(|| Price::zero(price_precision)),
                trigger_price: order.trigger_price(),
            };

            let superseded = order
                .venue_order_ids()
                .into_iter()
                .copied()
                .filter(|id| *id != venue_order_id)
                .collect();
            self.order_updates.insert(
                cid,
                OrderBinding {
                    published: Self::latest_order_update(order)
                        .filter(|update| update.venue_order_id == Some(venue_order_id))
                        .map(|update| (update.event_id, update.ts_event)),
                    current,
                    superseded,
                },
            );
        }

        entry.insert(OrderIdentity {
            instrument_id: order.instrument_id(),
            strategy_id: order.strategy_id(),
            order_side: order.order_side(),
            order_type: order.order_type(),
            price: order.price(),
            quantity: order.quantity(),
            is_quote_quantity: order.is_quote_quantity(),
            venue_position_id,
        });
    }

    pub(crate) fn restore_terminal_fills(
        &self,
        orders: &IndexMap<VenueOrderId, OrderStatusReport>,
        fills: &[FillReport],
    ) {
        for report in orders.values() {
            let Some(cid) = report
                .client_order_id
                .filter(|_| report.order_status.is_closed())
            else {
                continue;
            };

            if self
                .order_updates
                .get(&cid)
                .is_some_and(|binding| binding.superseded.contains(&report.venue_order_id))
            {
                continue;
            }

            self.cleanup_terminal_with_venue_order(
                cid,
                report.instrument_id,
                report.venue_order_id,
            );
            self.clear_terminal_status_pending(&cid);
        }

        let mut seen = self.seen_trade_ids.lock();

        for fill in fills {
            let Some(order) = orders.get(&fill.venue_order_id) else {
                continue;
            };

            if !order.order_status.is_closed()
                || order.instrument_id != fill.instrument_id
                || fill.ts_event > order.ts_last
            {
                continue;
            }

            if let Ok(trade_id) = fill.trade_id.as_str().parse::<i64>() {
                let symbol = super::symbol::format_binance_symbol(&fill.instrument_id);
                seen.add((Ustr::from(symbol.as_str()), trade_id));
            }
        }
    }

    pub fn has_emitted_accepted(&self, cid: &ClientOrderId) -> bool {
        self.orders_restored
            .get(cid)
            .is_some_and(|order| order.accepted)
            || self.order_lists.contains_key(cid)
            || self.emitted_accepted.lock().contains(cid)
    }

    /// Marks an order as having emitted an `OrderAccepted` event.
    pub fn insert_accepted(&self, cid: ClientOrderId) {
        if let Some(mut order) = self.orders_restored.get_mut(&cid) {
            order.accepted = true;
        }

        self.emitted_accepted.lock().add(cid);
    }

    pub fn has_filled(&self, cid: &ClientOrderId) -> bool {
        self.orders_restored
            .get(cid)
            .is_some_and(|order| order.filled)
            || self.filled_orders.lock().contains(cid)
    }

    pub(crate) fn is_order_new_stale(
        &self,
        cid: &ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> bool {
        self.has_filled(cid)
            && self
                .order_updates
                .get(cid)
                .is_none_or(|binding| binding.current.venue_order_id == venue_order_id)
    }

    pub(crate) fn seen_trade_ids(&self) -> Arc<Mutex<FifoCache<(Ustr, i64), DEDUP_CAPACITY>>> {
        self.seen_trade_ids.clone()
    }

    pub(crate) fn record_stream_fills(
        &self,
        cid: ClientOrderId,
        quantity: Quantity,
        trades: Vec<TradeId>,
    ) {
        let mut order = self
            .orders_restored
            .entry(cid)
            .or_insert_with(|| RestoredOrderState {
                recovered_qty: None,
                trade_ids: AHashSet::new(),
                accepted: true,
                filled: true,
            });

        order.accepted = true;
        order.filled = true;
        order.trade_ids.extend(trades);
        // A buffered amendment cannot reduce an open order below trades already reconciled.
        order.recovered_qty = Some(
            order
                .recovered_qty
                .map_or(quantity, |prior| prior.max(quantity)),
        );
    }

    pub(crate) fn recovered_order_qty(&self, cid: &ClientOrderId) -> Option<Quantity> {
        self.orders_restored
            .get(cid)
            .and_then(|order| order.recovered_qty)
    }

    pub(crate) fn has_trade(
        &self,
        cid: &ClientOrderId,
        key: &(Ustr, i64),
        seen_trade_ids: &Mutex<FifoCache<(Ustr, i64), DEDUP_CAPACITY>>,
    ) -> bool {
        self.orders_restored.get(cid).is_some_and(|order| {
            let trade_id = TradeId::new(key.1.to_string());
            order.trade_ids.contains(&trade_id)
        }) || self.orders_terminal.lock().get(cid).is_some_and(|order| {
            let trade_id = TradeId::new(key.1.to_string());
            order.trade_ids.contains(&trade_id)
        }) || seen_trade_ids.lock().contains(key)
    }

    /// Marks an order as having received a fill.
    pub fn insert_filled(&self, cid: ClientOrderId) {
        if let Some(mut order) = self.orders_restored.get_mut(&cid) {
            order.filled = true;
        }

        self.filled_orders.lock().add(cid);
    }

    /// Records the `cancelNewClientOrderId` sent with a cancel-replace request.
    pub fn insert_cancel_replace(&self, cancel_id: String) {
        self.cancel_replace_outcomes
            .lock()
            .insert(cancel_id, CancelReplaceOutcome::Pending);
    }

    /// Returns `true` when `cancel_id` belongs to a cancel-replace this client issued.
    pub fn has_cancel_replace(&self, cancel_id: &str) -> bool {
        self.cancel_replace_outcomes
            .lock()
            .contains_key(&cancel_id.to_string())
    }

    /// Records the cancel half's `CANCELED` report for a cancel-replace request.
    ///
    /// Returns `true` when the report must be withheld because the replacement is
    /// pending or succeeded, and `false` when it should dispatch as a standalone
    /// cancel because the venue already rejected the replacement or the ID is not
    /// one this client issued.
    pub fn on_cancel_replace_canceled(&self, cancel_id: &str, report: OrderStatusReport) -> bool {
        let mut outcomes = self.cancel_replace_outcomes.lock();
        let Some(outcome) = outcomes.get_mut(&cancel_id.to_string()) else {
            return false;
        };

        match outcome {
            CancelReplaceOutcome::Pending => {
                *outcome = CancelReplaceOutcome::Canceled(Box::new(report));
                true
            }
            CancelReplaceOutcome::Canceled(_) => true,
            CancelReplaceOutcome::Rejected => false,
        }
    }

    /// Records a rejected cancel-replace request.
    ///
    /// Returns the withheld cancel report when it already arrived, so the caller
    /// can emit the confirmed cancellation for the original order.
    pub fn on_cancel_replace_rejected(&self, cancel_id: &str) -> Option<OrderStatusReport> {
        let mut outcomes = self.cancel_replace_outcomes.lock();
        let outcome = outcomes.get_mut(&cancel_id.to_string())?;

        match outcome {
            CancelReplaceOutcome::Pending => {
                *outcome = CancelReplaceOutcome::Rejected;
                None
            }
            CancelReplaceOutcome::Canceled(report) => Some((**report).clone()),
            CancelReplaceOutcome::Rejected => None,
        }
    }

    pub fn insert_algo_order_id(&self, cid: ClientOrderId, venue_order_id: VenueOrderId) {
        self.algo_order_ids
            .entry(cid)
            .and_modify(|ids| {
                ids.algo.get_or_insert(venue_order_id);
            })
            .or_insert_with(|| AlgoOrderIds {
                algo: Some(venue_order_id),
                // Restoration can bind the matching-engine child before the first Algo event
                current: self.current_venue_order_id(&cid).unwrap_or(venue_order_id),
                recovered: false,
            });
    }

    pub(crate) fn record_recovered_order(
        &self,
        cid: ClientOrderId,
        identity: &mut OrderIdentity,
        update: Option<&OrderUpdated>,
        filled: bool,
    ) {
        if let Some(update) = update {
            identity.quantity = update.quantity;
            if identity.order_type == OrderType::Limit {
                identity.price = update.price;
            }
        }

        self.insert_accepted(cid);

        if filled {
            self.insert_filled(cid);
        }
    }

    pub(crate) fn recover_algo_order_id(
        &self,
        order: &OrderAny,
        parent: Option<VenueOrderId>,
        child: VenueOrderId,
        quantity: Quantity,
        executed: bool,
        identity: Option<&OrderIdentity>,
    ) -> anyhow::Result<bool> {
        let cid = order.client_order_id();

        let Some(identity) = identity else {
            return self
                .orders_terminal
                .lock()
                .get_mut(&cid)
                .map_or(Ok(true), |state| {
                    state.recover_algo_order_id(order.venue_order_id(), parent, child, quantity)
                });
        };

        let changed =
            self.recover_active_algo_order_id(cid, parent, child, quantity, executed, identity)?;

        if changed {
            self.algo_order_resolved.notify_one();
        }

        Ok(changed)
    }

    pub(crate) fn recover_active_algo_order_id(
        &self,
        cid: ClientOrderId,
        parent: Option<VenueOrderId>,
        child: VenueOrderId,
        quantity: Quantity,
        executed: bool,
        identity: &OrderIdentity,
    ) -> anyhow::Result<bool> {
        match self.algo_order_ids.entry(cid) {
            Entry::Occupied(mut entry) => {
                let ids = entry.get_mut();
                ids.validate_child(parent, child)?;
                let changed = ids.current != child || identity.quantity != quantity;
                ids.current = child;
                ids.recovered |= executed;
                Ok(changed)
            }
            Entry::Vacant(entry) => {
                entry.insert(AlgoOrderIds {
                    algo: parent,
                    current: child,
                    recovered: executed,
                });

                Ok(true)
            }
        }
    }

    /// Promotes a known Algo order to its matching-engine venue order ID.
    ///
    /// Returns `None` for an unknown order or a conflicting child ID, `Some(true)` for a new
    /// ID, and `Some(false)` when the ID was already current.
    pub fn promote_algo_order_id(
        &self,
        cid: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> Option<bool> {
        self.promote_algo_order_id_with(cid, venue_order_id, || {})
            .ok()
            .flatten()
    }

    pub(crate) fn promote_algo_order_id_with(
        &self,
        cid: ClientOrderId,
        venue_order_id: VenueOrderId,
        on_change: impl FnOnce(),
    ) -> anyhow::Result<Option<bool>> {
        let Some(mut ids) = self.algo_order_ids.get_mut(&cid) else {
            return Ok(None);
        };

        ids.validate_child(None, venue_order_id)?;

        if ids.current == venue_order_id {
            return Ok(Some(false));
        }

        // Queue the update before a concurrent recovery can observe the child and send fills
        on_change();
        ids.current = venue_order_id;
        ids.recovered = false;
        Ok(Some(true))
    }

    /// Returns the matching-engine venue order ID for a promoted Algo order.
    pub fn promoted_algo_order_id(&self, cid: &ClientOrderId) -> Option<VenueOrderId> {
        self.promoted_algo_order(cid).map(|(id, _)| id)
    }

    pub(crate) fn terminal_algo_client_order_id(
        &self,
        instrument_id: InstrumentId,
        child: VenueOrderId,
    ) -> Option<ClientOrderId> {
        self.orders_terminal.lock().iter().find_map(|(&id, order)| {
            let binding = order.cancel_binding?;
            let ids = binding.algo_order_ids?;

            // A pending terminal quantity alone does not establish child ownership.
            (binding.instrument_id == instrument_id
                && (ids.algo.is_some() || ids.recovered)
                && ids.algo != Some(child)
                && (binding.venue_order_id == Some(child) || ids.current == child))
                .then_some(id)
        })
    }

    pub(crate) fn bound_algo_order_id(&self, target: CancelTarget) -> Option<VenueOrderId> {
        if let Some(child) = self.promoted_algo_order_id(&target.client_order_id) {
            return Some(child);
        }

        // FINISHED can retire the active identity before the queued child update reaches callbacks
        let child = target.venue_order_id?;
        let terminal = self.orders_terminal.lock();
        let binding = terminal.get(&target.client_order_id)?.cancel_binding?;
        let ids = binding.algo_order_ids?;
        (binding.matches(&target) && ids.algo != Some(child)).then_some(child)
    }

    pub(crate) fn promoted_algo_order(&self, cid: &ClientOrderId) -> Option<(VenueOrderId, bool)> {
        self.algo_order_ids
            .get(cid)
            .filter(|ids| Some(ids.current) != ids.algo)
            .map(|ids| (ids.current, ids.recovered))
    }

    pub(crate) fn current_venue_order_id(&self, cid: &ClientOrderId) -> Option<VenueOrderId> {
        self.order_updates
            .get(cid)
            .map(|binding| binding.current.venue_order_id)
    }

    pub(crate) fn current_order_update(
        &self,
        cid: &ClientOrderId,
    ) -> (Option<OrderUpdate>, Option<UUID4>) {
        if let Some(binding) = self.order_updates.get(cid) {
            return (Some(binding.current), binding.published.map(|(id, _)| id));
        }

        (
            None,
            self.orders_terminal
                .lock()
                .get(cid)
                .and_then(|order| order.update_id),
        )
    }

    pub(crate) fn has_pending_limit_update(&self, order: &OrderAny) -> bool {
        if order.order_type() != OrderType::Limit {
            return false;
        }

        let (_, published) = self.current_order_update(&order.client_order_id());

        let Some(id) = published else {
            return false;
        };

        // An amendment can restore the original price and size before the cache sees either event
        !order
            .events_ref()
            .iter()
            .rev()
            .any(|event| matches!(event, OrderEventAny::Updated(update) if update.event_id == id))
    }

    pub(crate) fn last_order_update_ts(&self, cid: &ClientOrderId) -> Option<UnixNanos> {
        self.order_updates
            .get(cid)
            .and_then(|binding| binding.published)
            .map(|(_, ts)| ts)
    }

    pub(crate) fn has_later_order_update(&self, cid: &ClientOrderId, ts: UnixNanos) -> bool {
        self.last_order_update_ts(cid).is_some_and(|last| last > ts)
    }

    fn latest_order_update(order: &OrderAny) -> Option<&OrderUpdated> {
        order
            .events_ref()
            .iter()
            .rev()
            .find_map(|event| match event {
                OrderEventAny::Updated(update) => Some(update),
                _ => None,
            })
    }

    pub(crate) fn sync_reconciled_limit(&self, order: &OrderAny) {
        if order.order_type() != OrderType::Limit || order.is_closed() {
            return;
        }

        let (Some(venue_id), Some(price)) = (order.venue_order_id(), order.price()) else {
            return;
        };

        let latest = Self::latest_order_update(order);

        let Some(update) =
            latest.filter(|u| u.reconciliation && u.venue_order_id == Some(venue_id))
        else {
            return;
        };

        let cid = order.client_order_id();

        let Some(mut identity) = self.order_identities.get_mut(&cid) else {
            return;
        };

        if identity.order_type != OrderType::Limit
            || identity.instrument_id != order.instrument_id()
            || self
                .current_venue_order_id(&cid)
                .is_some_and(|id| id != venue_id)
            || self.has_pending_limit_update(order)
            || self.has_later_order_update(&cid, update.ts_event)
        {
            return;
        }

        self.record_order_update(cid, venue_id, order.quantity(), price, None);

        if let Some(mut binding) = self.order_updates.get_mut(&cid) {
            binding.published = Some((update.event_id, update.ts_event));
            identity.quantity = order.quantity();
            identity.price = Some(price);
        }
    }

    pub(crate) fn send_order_update(
        &self,
        emitter: &ExecutionEventEmitter,
        update: OrderUpdated,
        ts_transaction: UnixNanos,
    ) {
        if let Err(e) = self.try_send_order_update(emitter, update, ts_transaction) {
            log::warn!("{e}");
        }
    }

    pub(crate) fn try_send_order_update(
        &self,
        emitter: &ExecutionEventEmitter,
        update: OrderUpdated,
        ts_transaction: UnixNanos,
    ) -> anyhow::Result<()> {
        let cid = update.client_order_id;
        let id = update.event_id;
        let event = OrderEventAny::Updated(update);
        if let Some(mut binding) = self.order_updates.get_mut(&cid) {
            emitter.try_send_order_event(event)?;
            binding.published = Some((id, ts_transaction));
        } else {
            let mut terminal = self.orders_terminal.lock();
            emitter.try_send_order_event(event)?;

            if let Some(order) = terminal.get_mut(&cid) {
                order.update_id = Some(id);
                order.qty_pending = None;
            }
        }

        Ok(())
    }

    /// Returns `None` for a superseded venue order ID.
    ///
    /// Otherwise, returns `Some(true)` for the first update or a changed venue order ID,
    /// quantity, price, or trigger price, and `Some(false)` for unchanged values.
    pub(crate) fn record_order_update(
        &self,
        cid: ClientOrderId,
        venue_order_id: VenueOrderId,
        quantity: Quantity,
        price: Price,
        trigger_price: Option<Price>,
    ) -> Option<bool> {
        let update = OrderUpdate {
            venue_order_id,
            quantity,
            price,
            trigger_price,
        };

        let changed = match self.order_updates.entry(cid) {
            Entry::Occupied(mut entry) => {
                let binding = entry.get_mut();
                if binding.superseded.contains(&venue_order_id) {
                    return None;
                }

                let changed = binding.current != update;
                if binding.current.venue_order_id != venue_order_id {
                    binding.superseded.push(binding.current.venue_order_id);
                }

                binding.current = update;
                changed
            }
            Entry::Vacant(entry) => {
                entry.insert(OrderBinding {
                    published: None,
                    current: update,
                    superseded: Vec::new(),
                });

                true
            }
        };

        self.replacements
            .remove_if(&cid, |_, pending| pending.venue_order_id != venue_order_id);
        Some(changed)
    }

    pub(crate) fn record_order_update_from_fill(
        &self,
        cid: ClientOrderId,
        venue_order_id: VenueOrderId,
        quantity: Quantity,
        price: Price,
        trigger_price: Option<Price>,
        identity: &OrderIdentity,
    ) -> Option<bool> {
        if !identity.is_quote_quantity {
            self.order_updates
                .entry(cid)
                .or_insert_with(|| OrderBinding {
                    published: None,
                    current: OrderUpdate {
                        venue_order_id,
                        quantity: identity.quantity,
                        price: identity.price.unwrap_or(price),
                        trigger_price,
                    },
                    superseded: Vec::new(),
                });
        }

        self.record_order_update(cid, venue_order_id, quantity, price, trigger_price)
    }

    pub(crate) fn begin_replace(&self, cid: ClientOrderId, venue_order_id: VenueOrderId) {
        self.replacements.insert(
            cid,
            PendingReplacement {
                venue_order_id,
                canceled: None,
            },
        );
    }

    pub(crate) fn defer_replace_cancel(&self, canceled: DeferredReplaceCancel) -> bool {
        let cid = canceled.client_order_id;

        if self.order_updates.get(&cid).is_some_and(|binding| {
            canceled
                .venue_order_id
                .is_some_and(|venue_order_id| binding.superseded.contains(&venue_order_id))
        }) {
            return true;
        }

        if let Some(mut pending) = self.replacements.get_mut(&cid)
            && Some(pending.venue_order_id) == canceled.venue_order_id
        {
            pending.canceled = Some(canceled);
            return true;
        }
        false
    }

    pub(crate) fn reject_replace(
        &self,
        cid: ClientOrderId,
        causation_id: Option<UUID4>,
    ) -> Option<OrderCanceled> {
        self.replacements
            .remove(&cid)
            .and_then(|(_, pending)| pending.canceled)
            .map(|deferred| deferred.into_event(causation_id))
    }

    pub(crate) fn is_terminal(&self, cid: &ClientOrderId) -> bool {
        self.orders_terminal.lock().contains_key(cid)
    }

    pub(crate) fn is_terminal_order(
        &self,
        cid: &ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> anyhow::Result<bool> {
        let terminal = self.orders_terminal.lock();

        let Some(order) = terminal.get(cid) else {
            return Ok(false);
        };

        if let Some(binding) = order.cancel_binding
            && binding.algo_order_ids.is_some()
        {
            binding.validate_child(None, venue_order_id)?;
        }

        Ok(true)
    }

    pub(crate) fn register_cancels(&self, targets: impl Iterator<Item = CancelTarget> + Clone) {
        // Publish first so concurrent terminal cleanup can see the registrations
        let mut inserted = AHashSet::new();
        self.cancels_unresolved.rcu(|pending| {
            inserted.clear();

            for target in targets.clone() {
                if pending.insert(target.client_order_id) {
                    inserted.insert(target.client_order_id);
                }
            }
        });

        for target in targets {
            if inserted.contains(&target.client_order_id) && !self.is_cancel_terminal(&target) {
                inserted.remove(&target.client_order_id);
            }
        }

        // The execution client registers commands synchronously, so these insertions cannot race another registration
        if !inserted.is_empty() {
            self.cancels_unresolved.rcu(|pending| {
                for cid in &inserted {
                    pending.remove(cid);
                }
            });
        }
    }

    fn is_cancel_terminal(&self, target: &CancelTarget) -> bool {
        !self.order_identities.contains_key(&target.client_order_id)
            && self
                .orders_terminal
                .lock()
                .get(&target.client_order_id)
                .and_then(|order| order.cancel_binding)
                .is_some_and(|binding| binding.matches(target))
    }

    /// Removes active order context, retaining bounded replay evidence for tracked orders.
    pub fn cleanup_terminal(&self, cid: ClientOrderId) {
        self.cleanup_terminal_bound(cid, None);
    }

    pub(crate) fn cleanup_terminal_with_venue_order(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
    ) {
        let binding = TerminalCancelBinding {
            instrument_id,
            venue_order_id: Some(venue_order_id),
            algo_order_ids: None,
        };

        self.cleanup_terminal_bound(cid, Some(binding));
    }

    pub(crate) fn cleanup_unfilled_algo_order(
        &self,
        client_order_id: Option<ClientOrderId>,
        algo_order_id: Option<VenueOrderId>,
        report: &OrderStatusReport,
    ) {
        let (Some(id), Some(parent)) = (client_order_id, algo_order_id) else {
            return;
        };

        if report.client_order_id == Some(id)
            && report.venue_order_id == parent
            && report.order_status.is_closed()
            && report.filled_qty.is_zero()
            && self
                .current_venue_order_id(&id)
                .is_none_or(|known| known == parent)
            && self
                .algo_order_ids
                .get(&id)
                .is_none_or(|ids| ids.algo == Some(parent) && ids.current == parent)
            && self.order_identities.get(&id).is_some_and(|order| {
                order.instrument_id == report.instrument_id && order.order_type == report.order_type
            })
        {
            self.cleanup_terminal_with_algo_order(id, report.instrument_id, parent, None);
        }
    }

    pub(crate) fn cleanup_terminal_with_algo_order(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        algo_order_id: VenueOrderId,
        actual_order_id: Option<VenueOrderId>,
    ) {
        // Keep the reported child separate from the ID already promoted on the stream
        let current = self
            .algo_order_ids
            .get(&cid)
            .filter(|ids| ids.algo.is_none_or(|id| id == algo_order_id))
            .map_or(algo_order_id, |ids| ids.current);

        let binding = TerminalCancelBinding {
            instrument_id,
            venue_order_id: actual_order_id,
            algo_order_ids: Some(AlgoOrderIds {
                algo: Some(algo_order_id),
                current,
                recovered: false,
            }),
        };

        self.cleanup_terminal_bound(cid, Some(binding));
    }

    pub(crate) fn record_terminal_algo_parent(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        algo_order_id: VenueOrderId,
        actual_order_id: VenueOrderId,
    ) {
        if let Some(binding) = self
            .orders_terminal
            .lock()
            .get_mut(&cid)
            .and_then(|order| order.cancel_binding.as_mut())
            && binding.instrument_id == instrument_id
            && binding.venue_order_id == Some(actual_order_id)
        {
            let ids = binding.algo_order_ids.get_or_insert(AlgoOrderIds {
                algo: None,
                current: actual_order_id,
                recovered: false,
            });

            ids.algo.get_or_insert(algo_order_id);
        }
    }

    fn cleanup_terminal_bound(&self, cid: ClientOrderId, binding: Option<TerminalCancelBinding>) {
        if let Entry::Occupied(entry) = self.order_identities.entry(cid) {
            let mut binding = binding.unwrap_or(TerminalCancelBinding {
                instrument_id: entry.get().instrument_id,
                venue_order_id: None,
                algo_order_ids: None,
            });

            binding.algo_order_ids = binding
                .algo_order_ids
                .or_else(|| self.algo_order_ids.get(&cid).map(|ids| *ids));

            self.mark_terminal_status(cid, Some(binding), None, None);
            entry.remove();
            self.algo_order_resolved.notify_one();
        }

        if self.cancels_unresolved.contains(&cid) {
            self.cancels_unresolved.remove(&cid);
        }

        self.order_lists.remove(&cid);
        self.algo_order_ids.remove(&cid);
        self.order_updates.remove(&cid);
        self.orders_restored.remove(&cid);
        self.replacements.remove(&cid);
        self.emitted_accepted.lock().remove(&cid);
        self.filled_orders.lock().remove(&cid);
    }

    pub(crate) fn mark_terminal(&self, cid: ClientOrderId) {
        self.mark_terminal_status(cid, None, None, None);
    }

    pub(crate) fn mark_terminal_status_pending(
        &self,
        cid: ClientOrderId,
        strategy_id: StrategyId,
        qty_pending: Option<Quantity>,
    ) {
        self.mark_terminal_status(
            cid,
            None,
            Some(strategy_id),
            qty_pending.map(|qty| (strategy_id, qty)),
        );
    }

    pub(crate) fn mark_terminal_qty_pending(
        &self,
        cid: ClientOrderId,
        child: VenueOrderId,
        identity: &OrderIdentity,
    ) {
        self.algo_order_ids.entry(cid).or_insert(AlgoOrderIds {
            algo: None,
            current: child,
            recovered: false,
        });

        self.mark_terminal_status(
            cid,
            None,
            None,
            Some((identity.strategy_id, identity.quantity)),
        );
    }

    pub(crate) fn terminal_orders_pending_qty(
        &self,
        instrument_id: InstrumentId,
    ) -> Vec<ClientOrderId> {
        self.orders_terminal
            .lock()
            .iter()
            .filter(|(_, order)| {
                order.qty_pending.is_some()
                    && order
                        .cancel_binding
                        .is_some_and(|binding| binding.instrument_id == instrument_id)
            })
            .map(|(cid, _)| *cid)
            .collect()
    }

    pub(crate) fn has_terminal_qty_pending(&self, cid: &ClientOrderId) -> bool {
        self.orders_terminal
            .lock()
            .get(cid)
            .is_some_and(|order| order.qty_pending.is_some())
    }

    pub(crate) fn take_terminal_update(
        &self,
        cid: &ClientOrderId,
        child: VenueOrderId,
        quantity: Quantity,
        restored: Option<OrderUpdate>,
    ) -> Option<StrategyId> {
        let mut terminal = self.orders_terminal.lock();
        let order = terminal.get_mut(cid)?;
        let (strategy_id, previous) = order.qty_pending.take()?;

        if let Some(ids) = order
            .cancel_binding
            .as_mut()
            .and_then(|binding| binding.algo_order_ids.as_mut())
        {
            if ids.algo == Some(ids.current) && ids.current != child {
                ids.current = child;
                return Some(strategy_id);
            }

            if restored.is_some_and(|update| update.venue_order_id != child) {
                return Some(strategy_id);
            }
        }

        (previous != quantity).then_some(strategy_id)
    }

    pub(crate) fn take_terminal_status_pending(&self, cid: &ClientOrderId) -> Option<StrategyId> {
        let mut terminal = self.orders_terminal.lock();
        let order = terminal.get_mut(cid)?;
        order.strategy_pending.take()
    }

    pub(crate) fn clear_terminal_status_pending(&self, cid: &ClientOrderId) {
        if let Some(order) = self.orders_terminal.lock().get_mut(cid) {
            order.strategy_pending = None;
            order.qty_pending = None;
        }
    }

    fn mark_terminal_status(
        &self,
        cid: ClientOrderId,
        cancel_binding: Option<TerminalCancelBinding>,
        strategy_pending: Option<StrategyId>,
        qty_pending: Option<(StrategyId, Quantity)>,
    ) {
        let update_id = self
            .order_updates
            .get(&cid)
            .and_then(|binding| binding.published.map(|(id, _)| id));
        let mut terminal = self.orders_terminal.lock();
        if let Some(order) = terminal.get_mut(&cid) {
            order.update_id = update_id.or(order.update_id);

            if cancel_binding.is_some() {
                order.cancel_binding = cancel_binding;
            }

            return;
        }

        let trade_ids = self
            .orders_restored
            .remove(&cid)
            .map_or_else(AHashSet::new, |(_, order)| order.trade_ids);
        terminal.insert(
            cid,
            TerminalOrderState {
                update_id,
                cancel_binding,
                trade_ids,
                strategy_pending,
                qty_pending,
            },
        );
    }
}

#[derive(Debug)]
struct TerminalOrderState {
    update_id: Option<UUID4>,
    cancel_binding: Option<TerminalCancelBinding>,
    trade_ids: AHashSet<TradeId>,
    strategy_pending: Option<StrategyId>,
    qty_pending: Option<(StrategyId, Quantity)>,
}

impl TerminalOrderState {
    fn recover_algo_order_id(
        &mut self,
        cached: Option<VenueOrderId>,
        parent: Option<VenueOrderId>,
        child: VenueOrderId,
        quantity: Quantity,
    ) -> anyhow::Result<bool> {
        if let Some(binding) = self.cancel_binding {
            binding.validate_child(parent, child)?;
        }

        let resized = self
            .qty_pending
            .is_some_and(|(_, previous)| previous != quantity);

        if !resized {
            self.qty_pending = None;
        }

        // REST can accept the parent before FINISHED retires it without a stream promotion
        if let Some(ids) = self
            .cancel_binding
            .as_mut()
            .and_then(|binding| binding.algo_order_ids.as_mut())
            && ids.algo == parent
            && cached == parent
            && Some(ids.current) == parent
            && ids.current != child
        {
            ids.current = child;
            return Ok(true);
        }

        Ok(resized)
    }
}

#[derive(Clone, Copy, Debug)]
struct TerminalCancelBinding {
    instrument_id: InstrumentId,
    venue_order_id: Option<VenueOrderId>,
    algo_order_ids: Option<AlgoOrderIds>,
}

impl TerminalCancelBinding {
    fn validate_child(
        self,
        parent: Option<VenueOrderId>,
        child: VenueOrderId,
    ) -> anyhow::Result<()> {
        if let Some(reported) = self.venue_order_id {
            anyhow::ensure!(
                reported == child,
                "Binance Futures child {child} conflicts with terminal order {reported}"
            );
        }

        if let Some(ids) = self.algo_order_ids {
            ids.validate_child(parent, child)?;
        }

        Ok(())
    }

    fn matches(self, target: &CancelTarget) -> bool {
        self.instrument_id == target.instrument_id
            && target.venue_order_id.is_none_or(|venue_id| {
                self.venue_order_id == Some(venue_id)
                    || self
                        .algo_order_ids
                        .is_some_and(|ids| ids.algo == Some(venue_id) || ids.current == venue_id)
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CancelTarget {
    pub(crate) client_order_id: ClientOrderId,
    pub(crate) instrument_id: InstrumentId,
    pub(crate) venue_order_id: Option<VenueOrderId>,
}

impl From<&OrderAny> for CancelTarget {
    fn from(order: &OrderAny) -> Self {
        Self {
            client_order_id: order.client_order_id(),
            instrument_id: order.instrument_id(),
            venue_order_id: order.venue_order_id(),
        }
    }
}

#[derive(Debug)]
struct RestoredOrderState {
    recovered_qty: Option<Quantity>,
    trade_ids: AHashSet<TradeId>,
    accepted: bool,
    filled: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct OrderListIdentity {
    pub order_list_id: i64,
    pub venue_order_id: VenueOrderId,
    pub execution_report_seen: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DeferredReplaceCancel {
    pub trader_id: TraderId,
    pub strategy_id: StrategyId,
    pub instrument_id: InstrumentId,
    pub client_order_id: ClientOrderId,
    pub event_id: UUID4,
    pub ts_event: UnixNanos,
    pub ts_init: UnixNanos,
    pub venue_order_id: Option<VenueOrderId>,
    pub account_id: Option<AccountId>,
}

impl DeferredReplaceCancel {
    pub(crate) fn into_event(self, causation_id: Option<UUID4>) -> OrderCanceled {
        OrderCanceled::new(
            self.trader_id,
            self.strategy_id,
            self.instrument_id,
            self.client_order_id,
            self.event_id,
            self.ts_event,
            self.ts_init,
            false,
            self.venue_order_id,
            self.account_id,
            None,
            causation_id,
        )
    }
}

#[derive(Debug)]
struct PendingReplacement {
    venue_order_id: VenueOrderId,
    canceled: Option<DeferredReplaceCancel>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OrderUpdate {
    pub(crate) venue_order_id: VenueOrderId,
    pub(crate) quantity: Quantity,
    pub(crate) price: Price,
    pub(crate) trigger_price: Option<Price>,
}

#[derive(Debug)]
struct OrderBinding {
    published: Option<(UUID4, UnixNanos)>,
    current: OrderUpdate,
    superseded: Vec<VenueOrderId>,
}

/// Synthesizes and emits `OrderAccepted` if one has not yet been emitted.
///
/// Handles fast-filling orders that skip the New state on Binance.
pub fn ensure_accepted_emitted(
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    if state.has_emitted_accepted(&client_order_id) {
        return;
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

#[cfg(test)]
mod tests {
    use std::{thread, time::Duration};

    use nautilus_common::testing::wait_until;
    use nautilus_model::{
        enums::{OrderStatus, OrderType},
        events::order::spec::{OrderFilledSpec, OrderUpdatedSpec},
        identifiers::AccountId,
        orders::{OrderTestBuilder, stubs::TestOrderEventStubs},
    };
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::reused_venue("SOLUSDC.BINANCE", Some("671208"), false, true)]
    #[case::reused_instrument("ADAUSDC.BINANCE", Some("930584"), false, true)]
    #[case::client_id_only("SOLUSDC.BINANCE", None, false, false)]
    #[case::active_identity("SOLUSDC.BINANCE", Some("930584"), true, true)]
    fn test_cancel_registration_retains_reused_and_unknown_ids(
        #[case] instrument: &str,
        #[case] venue_id: Option<&str>,
        #[case] active: bool,
        #[case] unresolved: bool,
    ) {
        let state = WsDispatchState::default();
        let reused = ClientOrderId::from("reused");
        let closed = ClientOrderId::from("closed");
        let unknown = ClientOrderId::from("unknown");
        let instrument_id = InstrumentId::from("SOLUSDC.BINANCE");
        let venue_order_id = VenueOrderId::from("930584");
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .instrument_id(instrument_id)
            .quantity(Quantity::from("3.75"))
            .price(Price::from("142.37"));

        let order = builder.client_order_id(reused).build();
        state.restore_order(&order, None, 2);
        let identity = state.order_identities.get(&reused).unwrap().clone();
        let order = builder.client_order_id(closed).build();
        state.restore_order(&order, None, 2);
        state.cleanup_terminal_with_venue_order(reused, instrument_id, venue_order_id);
        state.cleanup_terminal_with_venue_order(closed, instrument_id, venue_order_id);
        if active {
            state.order_identities.insert(reused, identity);
        }

        let reused = CancelTarget {
            client_order_id: reused,
            instrument_id: InstrumentId::from(instrument),
            venue_order_id: venue_id.map(VenueOrderId::from),
        };

        let closed = CancelTarget {
            client_order_id: closed,
            instrument_id,
            venue_order_id: Some(venue_order_id),
        };

        let unknown = CancelTarget {
            client_order_id: unknown,
            instrument_id,
            venue_order_id: None,
        };

        let replayed = CancelTarget {
            client_order_id: reused.client_order_id,
            ..closed
        };

        state.register_cancels([replayed, reused, closed, unknown].into_iter());
        state.register_cancels(std::iter::once(replayed));

        let mut expected = AHashSet::from_iter([unknown.client_order_id]);
        expected.extend(unresolved.then_some(reused.client_order_id));
        assert_eq!(**state.cancels_unresolved.load(), expected);
    }

    #[rstest]
    #[case::publication_only(false)]
    #[case::registration(true)]
    fn test_terminal_cleanup_clears_cancel_published_during_removal(#[case] register: bool) {
        let state = WsDispatchState::default();
        let order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::from("cancel-in-terminal-window"))
            .instrument_id(InstrumentId::from("AVAXUSDT.BINANCE"))
            .quantity(Quantity::from("4.25"))
            .build();
        let cid = order.client_order_id();
        let target = CancelTarget::from(&order);
        state.restore_order(&order, None, 2);

        thread::scope(|scope| {
            let terminal = state.orders_terminal.lock();

            scope.spawn(|| state.cleanup_terminal(cid));
            let timeout = Duration::from_secs(2);
            wait_until(|| state.order_identities.try_get(&cid).is_locked(), timeout);
            if register {
                scope.spawn(|| state.register_cancels(std::iter::once(target)));
                wait_until(|| state.cancels_unresolved.contains(&cid), timeout);
            } else {
                // Isolate cleanup's ordering from the registration recheck
                state.cancels_unresolved.insert(cid);
            }

            drop(terminal);
        });

        assert!(state.cancels_unresolved.is_empty());
    }

    #[rstest]
    #[case::submitted(false)]
    #[case::accepted(true)]
    fn test_restore_order_retains_identity_and_lifecycle_beyond_replay_capacity(
        #[case] accepted: bool,
        #[values(false, true)] quote_quantity: bool,
    ) {
        let order_type = if quote_quantity {
            OrderType::Market
        } else {
            OrderType::Limit
        };

        let mut order = OrderTestBuilder::new(order_type)
            .client_order_id(ClientOrderId::from("restored-active"))
            .strategy_id(StrategyId::from("RETAINED-007"))
            .instrument_id(InstrumentId::from("ETHUSDT.BINANCE"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.003"))
            .price(Price::from("3456.78"))
            .quote_quantity(quote_quantity)
            .build();
        let account_id = AccountId::from("BINANCE-009");
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        order.apply(submitted).unwrap();

        if accepted {
            let event =
                TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("9182"));
            order.apply(event).unwrap();
        }

        let cid = order.client_order_id();
        let position_id = Some(PositionId::from("ETHUSDT.BINANCE-SHORT"));
        let state = WsDispatchState::default();
        state.restore_order(&order, position_id, 2);

        assert_eq!(state.has_emitted_accepted(&cid), accepted);
        assert!(!state.has_filled(&cid));
        state.insert_accepted(cid);
        state.insert_filled(cid);

        for index in 0..=DEDUP_CAPACITY {
            let other = ClientOrderId::from(format!("other-{index}"));
            state.insert_accepted(other);
            state.insert_filled(other);
        }

        state.restore_order(&order, None, 2);

        let identity = state.order_identities.get(&cid).unwrap().clone();
        assert_eq!(identity.instrument_id, order.instrument_id());
        assert_eq!(identity.strategy_id, order.strategy_id());
        assert_eq!(identity.order_side, OrderSide::Sell);
        assert_eq!(identity.order_type, order_type);
        assert_eq!(
            identity.price,
            (!quote_quantity).then(|| Price::from("3456.78"))
        );
        assert_eq!(identity.quantity, Quantity::from("2.003"));
        assert_eq!(identity.is_quote_quantity, quote_quantity);
        assert_eq!(identity.venue_position_id, position_id);
        assert!(state.has_emitted_accepted(&cid));
        assert!(state.has_filled(&cid));

        state.cancels_unresolved.insert(cid);
        state.cleanup_terminal(cid);
        assert!(!state.cancels_unresolved.contains(&cid));
        assert!(!state.order_identities.contains_key(&cid));
        assert!(!state.orders_restored.contains_key(&cid));
        assert!(!state.has_emitted_accepted(&cid));
        assert!(!state.has_filled(&cid));
    }

    #[rstest]
    fn test_restore_market_order_seeds_zero_price_update(
        #[values(false, true)] quote_quantity: bool,
    ) {
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .quantity(Quantity::from("0.002"))
            .quote_quantity(quote_quantity)
            .build();
        let event = TestOrderEventStubs::accepted(
            &order,
            AccountId::from("BINANCE-001"),
            VenueOrderId::from("312"),
        );
        order.apply(event).unwrap();
        let state = WsDispatchState::default();
        state.restore_order(&order, None, 2);

        assert_eq!(
            state.record_order_update(
                order.client_order_id(),
                VenueOrderId::from("312"),
                order.quantity(),
                Price::zero(2),
                None
            ),
            Some(quote_quantity)
        );
    }

    #[rstest]
    fn test_terminal_child_without_parent_id_retains_owner() {
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(InstrumentId::from("BTCUSDT-PERP.BINANCE"))
            .quantity(Quantity::from("0.003"))
            .trigger_price(Price::from("7100.50"))
            .build();
        let id = order.client_order_id();
        let child = VenueOrderId::from("801");
        let state = WsDispatchState::default();
        state.restore_order(&order, None, 2);

        {
            let identity = state.order_identities.get(&id).unwrap();
            state
                .recover_active_algo_order_id(id, None, child, order.quantity(), true, &identity)
                .unwrap();
        }

        state.cleanup_terminal_with_venue_order(id, order.instrument_id(), child);

        assert_eq!(
            state.terminal_algo_client_order_id(order.instrument_id(), child),
            Some(id)
        );
    }

    #[rstest]
    fn test_terminal_recovery_keeps_reported_child_on_conflict(
        #[values(false, true)] promoted: bool,
    ) {
        let mut order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(InstrumentId::from("BTCUSDT-PERP.BINANCE"))
            .quantity(Quantity::from("0.003"))
            .trigger_price(Price::from("7100.50"))
            .build();
        let cid = order.client_order_id();
        let parent = VenueOrderId::from("800");
        let child = VenueOrderId::from("801");
        let other = VenueOrderId::from("802");
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                AccountId::from("BINANCE-001"),
                parent,
            ))
            .unwrap();
        let state = WsDispatchState::default();
        state.restore_order(&order, None, 2);
        state.insert_algo_order_id(cid, parent);

        if promoted {
            state.promote_algo_order_id(cid, child);
        }

        state.cleanup_terminal_with_algo_order(cid, order.instrument_id(), parent, Some(child));

        let result =
            state.recover_algo_order_id(&order, Some(parent), other, order.quantity(), true, None);

        let cancel = |id| {
            state.bound_algo_order_id(CancelTarget {
                client_order_id: cid,
                instrument_id: order.instrument_id(),
                venue_order_id: Some(id),
            })
        };

        assert!(result.is_err());
        assert_eq!(cancel(child), Some(child));
        assert_eq!(cancel(other), None);
    }

    #[rstest]
    fn test_terminal_eviction_preserves_active_context(
        #[values(false, true)] status_pending: bool,
    ) {
        let state = WsDispatchState::default();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::from("active-retained"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .quantity(Quantity::from("3"))
            .price(Price::from("50000.00"))
            .build();
        let accepted = TestOrderEventStubs::accepted(
            &order,
            AccountId::from("BINANCE-001"),
            VenueOrderId::from("312"),
        );
        order.apply(accepted).unwrap();
        state.restore_order(&order, None, 2);
        let identity = state
            .order_identities
            .get(&order.client_order_id())
            .unwrap()
            .clone();

        for index in 0..=DEDUP_CAPACITY {
            let cid = ClientOrderId::from(format!("terminal-{index}"));
            state.order_identities.insert(cid, identity.clone());
            if status_pending {
                state.mark_terminal_status_pending(
                    cid,
                    identity.strategy_id,
                    Some(identity.quantity),
                );
            }

            state.cleanup_terminal(cid);
        }

        state.cleanup_terminal(ClientOrderId::from("external"));
        assert_eq!(state.orders_terminal.lock().len(), DEDUP_CAPACITY);
        assert!(!state.is_terminal(&ClientOrderId::from("terminal-0")));
        assert!(state.is_terminal(&ClientOrderId::from("terminal-1")));
        assert_eq!(
            state.take_terminal_status_pending(&ClientOrderId::from("terminal-0")),
            None
        );
        assert_eq!(
            state.take_terminal_status_pending(&ClientOrderId::from("terminal-1")),
            status_pending.then_some(identity.strategy_id)
        );
        assert_eq!(
            state.take_terminal_status_pending(&ClientOrderId::from("terminal-1")),
            None
        );
        assert!(state.is_terminal(&ClientOrderId::from(format!("terminal-{DEDUP_CAPACITY}"))));
        assert!(!state.is_terminal(&ClientOrderId::from("external")));
        assert!(!state.is_terminal(&order.client_order_id()));
        assert_eq!(state.order_identities.len(), 1);
        assert!(state.has_emitted_accepted(&order.client_order_id()));
        assert_eq!(
            state.record_order_update(
                order.client_order_id(),
                VenueOrderId::from("312"),
                Quantity::from("3"),
                Price::from("50000.00"),
                None
            ),
            Some(false)
        );
    }

    #[rstest]
    fn test_restore_order_retains_partial_fills() {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .quantity(Quantity::from("3"))
            .price(Price::from("50000.00"))
            .build();
        let accepted = TestOrderEventStubs::accepted(
            &order,
            AccountId::from("BINANCE-001"),
            VenueOrderId::from("312"),
        );
        order.apply(accepted).unwrap();
        let fill = OrderFilledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(VenueOrderId::from("312"))
            .account_id(AccountId::from("BINANCE-001"))
            .trade_id(TradeId::from("9182"))
            .last_qty(Quantity::from("1"))
            .last_px(Price::from("50000.00"))
            .build();
        order.apply(OrderEventAny::Filled(fill)).unwrap();
        let state = WsDispatchState::default();
        state.restore_order(&order, None, 2);

        assert!(state.has_emitted_accepted(&order.client_order_id()));
        assert!(state.has_filled(&order.client_order_id()));
        let seen_trade_ids = Mutex::new(FifoCache::new());
        assert!(state.has_trade(
            &order.client_order_id(),
            &(Ustr::from("BTCUSDT"), 9182),
            &seen_trade_ids
        ));
        assert!(!state.has_trade(
            &order.client_order_id(),
            &(Ustr::from("BTCUSDT"), 9183),
            &seen_trade_ids
        ));
        state.mark_terminal(order.client_order_id());
        state.cleanup_terminal(order.client_order_id());
        state.cleanup_terminal(order.client_order_id());
        assert!(state.is_terminal(&order.client_order_id()));
        state.restore_order(&order, None, 2);
        assert!(
            !state
                .order_identities
                .contains_key(&order.client_order_id())
        );
        assert!(state.has_trade(
            &order.client_order_id(),
            &(Ustr::from("BTCUSDT"), 9182),
            &seen_trade_ids
        ));
        assert!(!state.has_trade(
            &order.client_order_id(),
            &(Ustr::from("BTCUSDT"), 9183),
            &seen_trade_ids
        ));
    }

    #[rstest]
    fn test_restore_order_same_shape_replacement_updates_venue_id() {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .quantity(Quantity::from("3"))
            .price(Price::from("50000.00"))
            .build();
        let account_id = AccountId::from("BINANCE-001");
        let old_id = VenueOrderId::from("312");
        let current_id = VenueOrderId::from("313");
        let accepted = TestOrderEventStubs::accepted(&order, account_id, old_id);
        order.apply(accepted).unwrap();
        let state = WsDispatchState::default();
        state.restore_order(&order, None, 2);

        let canceled = DeferredReplaceCancel {
            trader_id: order.trader_id(),
            strategy_id: order.strategy_id(),
            instrument_id: order.instrument_id(),
            client_order_id: order.client_order_id(),
            event_id: UUID4::new(),
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
            venue_order_id: Some(current_id),
            account_id: Some(account_id),
        };

        assert!(!state.defer_replace_cancel(canceled));
        assert_eq!(
            state.record_order_update(
                order.client_order_id(),
                current_id,
                order.quantity(),
                order.price().unwrap(),
                None
            ),
            Some(true)
        );
        assert_eq!(
            state.record_order_update(
                order.client_order_id(),
                current_id,
                order.quantity(),
                order.price().unwrap(),
                None
            ),
            Some(false)
        );

        let stale_canceled = DeferredReplaceCancel {
            trader_id: order.trader_id(),
            strategy_id: order.strategy_id(),
            instrument_id: order.instrument_id(),
            client_order_id: order.client_order_id(),
            event_id: UUID4::new(),
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
            venue_order_id: Some(old_id),
            account_id: Some(account_id),
        };

        assert!(state.defer_replace_cancel(stale_canceled));
        assert!(!state.defer_replace_cancel(canceled));
    }

    #[rstest]
    fn test_restore_order_retains_superseded_venue_ids() {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .quantity(Quantity::from("3"))
            .price(Price::from("50000.00"))
            .build();
        let account_id = AccountId::from("BINANCE-001");
        let old_id = VenueOrderId::from("312");
        let current_id = VenueOrderId::from("313");
        let unknown_id = VenueOrderId::from("314");
        let accepted = TestOrderEventStubs::accepted(&order, account_id, old_id);
        order.apply(accepted).unwrap();
        let updated = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .quantity(order.quantity())
            .price(order.price().unwrap())
            .venue_order_id(current_id)
            .account_id(account_id)
            .build();
        order.apply(OrderEventAny::Updated(updated)).unwrap();
        let state = WsDispatchState::default();
        state.restore_order(&order, None, 2);

        for (venue_order_id, suppressed) in
            [(old_id, true), (current_id, false), (unknown_id, false)]
        {
            let canceled = DeferredReplaceCancel {
                trader_id: order.trader_id(),
                strategy_id: order.strategy_id(),
                instrument_id: order.instrument_id(),
                client_order_id: order.client_order_id(),
                event_id: UUID4::new(),
                ts_event: UnixNanos::default(),
                ts_init: UnixNanos::default(),
                venue_order_id: Some(venue_order_id),
                account_id: Some(account_id),
            };

            assert_eq!(state.defer_replace_cancel(canceled), suppressed);
        }

        state.begin_replace(order.client_order_id(), current_id);

        let pending = DeferredReplaceCancel {
            trader_id: order.trader_id(),
            strategy_id: order.strategy_id(),
            instrument_id: order.instrument_id(),
            client_order_id: order.client_order_id(),
            event_id: UUID4::new(),
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
            venue_order_id: Some(current_id),
            account_id: Some(account_id),
        };

        assert!(state.defer_replace_cancel(pending));
        assert_eq!(
            state.record_order_update(
                order.client_order_id(),
                old_id,
                Quantity::from("2"),
                Price::from("49000.00"),
                None
            ),
            None
        );
        let cause = UUID4::new();
        assert_eq!(
            state.reject_replace(order.client_order_id(), Some(cause)),
            Some(pending.into_event(Some(cause)))
        );

        let mut report = OrderStatusReport::new(
            account_id,
            order.instrument_id(),
            Some(order.client_order_id()),
            old_id,
            Some(order.order_side()),
            order.order_type(),
            order.time_in_force(),
            OrderStatus::Canceled,
            order.quantity(),
            Quantity::from("0"),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        let cancel = CancelTarget::from(&order);
        state.register_cancels(std::iter::once(cancel));
        state.restore_terminal_fills(&IndexMap::from([(old_id, report.clone())]), &[]);
        assert!(state.cancels_unresolved.contains(&order.client_order_id()));
        assert!(!state.is_terminal(&order.client_order_id()));
        assert!(
            state
                .order_identities
                .contains_key(&order.client_order_id())
        );
        report.venue_order_id = current_id;
        state.restore_terminal_fills(&IndexMap::from([(current_id, report)]), &[]);
        assert!(state.is_terminal(&order.client_order_id()));
        assert!(state.cancels_unresolved.is_empty());
        state.register_cancels(std::iter::once(cancel));
        assert!(state.cancels_unresolved.is_empty());
        assert!(
            !state
                .order_identities
                .contains_key(&order.client_order_id())
        );
    }
}
