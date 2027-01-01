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

//! Shared state for the Derive execution WebSocket dispatch loop.
//!
//! Holds instrument precision, identity context for submitted orders and active
//! orders restored from the cache, and the cross-stream deduplication gates that
//! keep replay frames and concurrent `.orders` / `.trades` updates from emitting
//! duplicate events.
//!
//! Tracked orders (those whose identity was registered at submission or restored)
//! produce proper order events (`OrderAccepted`, `OrderFilled`, `OrderCanceled`,
//! `OrderExpired`, `OrderRejected`). Untracked frames fall back to execution
//! reports for downstream reconciliation.

use std::sync::Arc;

use ahash::{AHashMap, AHashSet};
use nautilus_common::cache::fifo::{FifoCache, FifoCacheMap};
use nautilus_core::UUID4;
use nautilus_model::{
    enums::{OrderSide, OrderStatus, OrderType},
    events::OrderEventAny,
    identifiers::{ClientOrderId, InstrumentId, StrategyId, TradeId, VenueOrderId},
    orders::{Order, OrderAny},
    types::{Price, Quantity},
};
use parking_lot::{Mutex, ReentrantMutex, ReentrantMutexGuard};
use rust_decimal::Decimal;

use crate::http::models::{DeriveReplaceResult, DeriveTrade};

/// Capacity for the cross-source trade-id dedup cache. Sized to cover any
/// reconciliation lookback window plausible for live trading.
pub const TRADE_DEDUP_CAPACITY: usize = 4_096;

/// Capacity for the per-order accepted / filled dedup caches. Tracks active
/// and recently-terminal orders so reconnect replays do not re-emit lifecycle
/// events; need only span the live-stream replay window plus a margin.
pub const ORDER_DEDUP_CAPACITY: usize = 1_024;

/// Order identity captured at submission or restored so the dispatch task can build
/// proper order events without consulting the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderIdentity {
    pub instrument_id: InstrumentId,
    pub strategy_id: StrategyId,
    pub order_side: OrderSide,
    pub order_type: OrderType,
}

#[derive(Clone, Debug)]
pub(crate) struct ReplaceCompletion {
    pub old_venue_order_id: VenueOrderId,
    pub nonce: u64,
    pub identity: OrderIdentity,
    pub result: Result<DeriveReplaceResult, String>,
    pub trades: Vec<DeriveTrade>,
    pub command_id: Option<UUID4>,
}

/// Shared dispatch state for the Derive WS execution loop.
///
/// Instrument precision populates from instrument definitions and governs
/// execution report values. `order_identities` populates on submission and from
/// active cached orders before streaming, and is consulted by both the `.orders`
/// and `.trades` dispatch paths to decide whether a frame belongs to a tracked or external
/// order. `pending_modifies` and `bound_venue_order_ids` track the in-flight
/// and current venue order id of a `private/replace` so the dispatch suppresses
/// events for the superseded leg.
#[derive(Debug)]
pub struct WsDispatchState {
    subaccount_id: u64,
    delivery: ReentrantMutex<()>,
    binding_updates: tokio::sync::Notify,
    inner: Mutex<DispatchInner>,
}

#[derive(Debug, Default)]
struct DispatchInner {
    order_identities: AHashMap<ClientOrderId, OrderIdentity>,
    instrument_precisions: AHashMap<InstrumentId, (u8, u8)>,
    emitted_accepted: AHashSet<ClientOrderId>,
    triggers_active: AHashSet<ClientOrderId>,
    terminal_orders: FifoCacheMap<ClientOrderId, OrderBinding, ORDER_DEDUP_CAPACITY>,
    terminal_revision: Arc<()>,
    order_shapes: AHashMap<ClientOrderId, OrderShape>,
    emitted_canceled: FifoCache<ClientOrderId, ORDER_DEDUP_CAPACITY>,
    filled_orders: FifoCache<ClientOrderId, ORDER_DEDUP_CAPACITY>,
    emitted_trades: FifoCache<TradeId, TRADE_DEDUP_CAPACITY>,
    bound_venue_order_ids: AHashMap<ClientOrderId, VenueOrderId>,
    submit_nonces: AHashMap<ClientOrderId, Option<u64>>,
    pending_modifies: AHashMap<ClientOrderId, VenueOrderId>,
    modify_nonces: AHashMap<ClientOrderId, u64>,
    deferred_trades: AHashMap<ClientOrderId, Vec<DeriveTrade>>,
    undelivered_trades: AHashMap<(String, String), DeriveTrade>,
    replace_completions: AHashMap<ClientOrderId, ReplaceCompletion>,
    venue_order_legs: AHashMap<ClientOrderId, AHashSet<VenueOrderId>>,
    modify_targets: AHashMap<ClientOrderId, PendingModifyTarget>,
    unresolved_bindings: AHashMap<ClientOrderId, AHashSet<VenueOrderId>>,
}

pub(crate) type PendingModifyTarget = (Quantity, Option<Price>, Option<UUID4>);

impl DispatchInner {
    fn register_identity(&mut self, client_order_id: ClientOrderId, identity: OrderIdentity) {
        self.terminal_orders.remove(&client_order_id);
        self.order_identities.insert(client_order_id, identity);
    }

    fn record_venue_leg(&mut self, client_order_id: ClientOrderId, venue_order_id: VenueOrderId) {
        self.venue_order_legs
            .entry(client_order_id)
            .or_default()
            .insert(venue_order_id);
    }

    fn knows_venue_leg(
        &self,
        client_order_id: &ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> bool {
        self.venue_order_legs
            .get(client_order_id)
            .is_some_and(|legs| legs.contains(&venue_order_id))
    }

    fn binding_unresolved(&self, client_order_id: &ClientOrderId) -> bool {
        self.unresolved_bindings
            .get(client_order_id)
            .is_some_and(|legs| {
                legs.iter()
                    .any(|venue_order_id| !self.knows_venue_leg(client_order_id, *venue_order_id))
            })
    }

    fn order_binding(&self, client_order_id: &ClientOrderId) -> Option<OrderBinding> {
        self.order_identities
            .get(client_order_id)
            .copied()
            .map(|identity| {
                let mut venue_order_legs: Vec<_> = self
                    .venue_order_legs
                    .get(client_order_id)
                    .map_or_default(|legs| legs.iter().copied().collect());
                venue_order_legs.sort_unstable();

                OrderBinding {
                    identity,
                    venue_order_id: self.bound_venue_order_ids.get(client_order_id).copied(),
                    venue_order_legs,
                }
            })
            .or_else(|| self.terminal_orders.get(client_order_id).cloned())
    }

    fn is_terminal(&self, client_order_id: &ClientOrderId, instrument_id: InstrumentId) -> bool {
        self.terminal_orders
            .get(client_order_id)
            .is_some_and(|binding| binding.identity.instrument_id == instrument_id)
    }

    fn restore_order_events(&mut self, order: &OrderAny, client_order_id: ClientOrderId) -> bool {
        let mut current_filled = false;

        for event in order.events() {
            match event {
                OrderEventAny::Accepted(accepted) => {
                    self.emitted_accepted.insert(client_order_id);
                    self.record_venue_leg(client_order_id, accepted.venue_order_id);
                }
                OrderEventAny::Updated(updated) => {
                    if let Some(venue_order_id) = updated.venue_order_id {
                        self.record_venue_leg(client_order_id, venue_order_id);
                    }
                }
                OrderEventAny::Filled(fill) => {
                    self.record_venue_leg(client_order_id, fill.venue_order_id);
                    self.emitted_accepted.insert(client_order_id);

                    if !self.emitted_trades.contains(&fill.trade_id) {
                        self.emitted_trades.add(fill.trade_id);
                    }

                    current_filled |= order.venue_order_id() == Some(fill.venue_order_id);
                }
                _ => {}
            }
        }

        current_filled
    }

    fn forget(&mut self, client_order_id: &ClientOrderId) {
        if let Some(binding) = self.order_binding(client_order_id) {
            if self.terminal_orders.len() == self.terminal_orders.capacity()
                && !self.terminal_orders.contains_key(client_order_id)
            {
                self.terminal_revision = Arc::new(());
            }

            self.terminal_orders.insert(*client_order_id, binding);
        }

        self.order_identities.remove(client_order_id);
        self.order_shapes.remove(client_order_id);
        self.emitted_accepted.remove(client_order_id);
        self.triggers_active.remove(client_order_id);
        self.bound_venue_order_ids.remove(client_order_id);
        self.submit_nonces.remove(client_order_id);
        self.venue_order_legs.remove(client_order_id);
        self.pending_modifies.remove(client_order_id);
        self.modify_nonces.remove(client_order_id);
        self.modify_targets.remove(client_order_id);
        self.unresolved_bindings.remove(client_order_id);
    }
}

impl WsDispatchState {
    /// Creates dispatch state scoped to one native Derive subaccount.
    #[must_use]
    pub fn new(subaccount_id: u64) -> Self {
        Self {
            subaccount_id,
            delivery: ReentrantMutex::default(),
            binding_updates: tokio::sync::Notify::new(),
            inner: Mutex::default(),
        }
    }

    pub(crate) const fn subaccount_id(&self) -> u64 {
        self.subaccount_id
    }

    pub(crate) fn owns_subaccount(&self, subaccount_id: i64) -> bool {
        u64::try_from(subaccount_id).ok() == Some(self.subaccount_id)
    }

    pub(crate) fn delivery_guard(&self) -> ReentrantMutexGuard<'_, ()> {
        self.delivery.lock()
    }

    pub(crate) fn binding_updated(&self) -> tokio::sync::futures::Notified<'_> {
        self.binding_updates.notified()
    }

    /// Records price and size precision for execution report parsing.
    pub(crate) fn register_instrument_precision(
        &self,
        instrument_id: InstrumentId,
        price_precision: u8,
        size_precision: u8,
    ) {
        self.inner
            .lock()
            .instrument_precisions
            .insert(instrument_id, (price_precision, size_precision));
    }

    /// Returns price and size precision for an instrument, when registered.
    #[must_use]
    pub(crate) fn instrument_precision(&self, instrument_id: &InstrumentId) -> Option<(u8, u8)> {
        self.inner
            .lock()
            .instrument_precisions
            .get(instrument_id)
            .copied()
    }

    /// Registers an order identity captured at submission so subsequent WS
    /// frames for the same `client_order_id` resolve to the tracked path.
    pub fn register_identity(&self, client_order_id: ClientOrderId, identity: OrderIdentity) {
        self.inner
            .lock()
            .register_identity(client_order_id, identity);
    }

    /// Returns the registered identity for a client order, when one was
    /// captured at submission time.
    #[must_use]
    pub fn identity(&self, client_order_id: &ClientOrderId) -> Option<OrderIdentity> {
        self.inner
            .lock()
            .order_identities
            .get(client_order_id)
            .copied()
    }

    pub(crate) fn register_submit(&self, client_order_id: ClientOrderId, identity: OrderIdentity) {
        let _delivery = self.delivery_guard();
        let mut inner = self.inner.lock();
        inner.submit_nonces.insert(client_order_id, None);
        inner.register_identity(client_order_id, identity);
    }

    pub(crate) fn record_submit_nonce(&self, client_order_id: ClientOrderId, nonce: u64) {
        let _delivery = self.delivery_guard();

        if let Some(pending) = self.inner.lock().submit_nonces.get_mut(&client_order_id) {
            *pending = Some(nonce);
        }
    }

    pub(crate) fn submit_nonce_matches(&self, client_order_id: &ClientOrderId, nonce: u64) -> bool {
        self.inner
            .lock()
            .submit_nonces
            .get(client_order_id)
            .is_none_or(|pending| *pending == Some(nonce))
    }

    pub(crate) fn submit_binding_unproved(&self, client_order_id: &ClientOrderId) -> bool {
        self.inner
            .lock()
            .submit_nonces
            .contains_key(client_order_id)
    }

    pub(crate) fn has_unproved_submit(&self, instrument_id: Option<InstrumentId>) -> bool {
        let inner = self.inner.lock();
        inner.submit_nonces.keys().any(|client_order_id| {
            inner
                .order_identities
                .get(client_order_id)
                .is_some_and(|identity| instrument_id.is_none_or(|id| id == identity.instrument_id))
        })
    }

    pub(crate) fn confirm_submit_binding(
        &self,
        client_order_id: &ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> bool {
        let _delivery = self.delivery_guard();
        let mut inner = self.inner.lock();

        let confirmed = !inner.binding_unresolved(client_order_id)
            && inner.bound_venue_order_ids.get(client_order_id).copied() == Some(venue_order_id)
            && inner.submit_nonces.remove(client_order_id).is_some();
        drop(inner);

        if confirmed {
            self.binding_updates.notify_waiters();
        }

        confirmed
    }

    pub(crate) fn restore_order(&self, order: &OrderAny, recover_pending_modify: bool) {
        let _delivery = self.delivery_guard();
        let client_order_id = order.client_order_id();
        let mut inner = self.inner.lock();
        if inner.order_identities.contains_key(&client_order_id)
            || inner.is_terminal(&client_order_id, order.instrument_id())
        {
            return;
        }

        inner.register_identity(
            client_order_id,
            OrderIdentity {
                instrument_id: order.instrument_id(),
                strategy_id: order.strategy_id(),
                order_side: order.order_side(),
                order_type: order.order_type(),
            },
        );

        let quantity = order.filled_qty() + order.leaves_qty();
        inner.order_shapes.insert(
            client_order_id,
            OrderShape {
                quantity,
                price: order.price(),
                filled_qty: order.filled_qty().as_decimal(),
                filled_qty_expected: quantity.as_decimal(),
            },
        );

        let notify_binding = if let Some(venue_order_id) = order.venue_order_id() {
            inner.record_venue_leg(client_order_id, venue_order_id);
            inner
                .bound_venue_order_ids
                .insert(client_order_id, venue_order_id);

            if recover_pending_modify && order.status() == OrderStatus::PendingUpdate {
                inner
                    .pending_modifies
                    .entry(client_order_id)
                    .or_insert(venue_order_id);
            }

            true
        } else {
            false
        };

        let current_filled = inner.restore_order_events(order, client_order_id);
        if order.is_triggered() == Some(true) || (order.is_triggered().is_some() && current_filled)
        {
            inner.triggers_active.insert(client_order_id);
        }

        drop(inner);

        if notify_binding {
            self.binding_updates.notify_waiters();
        }
    }

    /// Retires active ownership and preserves bounded terminal replay state.
    pub fn forget(&self, client_order_id: &ClientOrderId) {
        let _delivery = self.delivery_guard();
        self.inner.lock().forget(client_order_id);
        self.binding_updates.notify_waiters();
    }

    pub(crate) fn mark_trigger_active(&self, client_order_id: ClientOrderId) {
        self.inner.lock().triggers_active.insert(client_order_id);
    }

    pub(crate) fn trigger_active(&self, client_order_id: &ClientOrderId) -> bool {
        let _delivery = self.delivery_guard();
        self.inner.lock().triggers_active.contains(client_order_id)
    }

    pub(crate) fn take_identity(&self, client_order_id: &ClientOrderId) -> Option<OrderIdentity> {
        let _delivery = self.delivery_guard();
        let mut inner = self.inner.lock();
        let identity = inner.order_identities.get(client_order_id).copied();
        if identity.is_some() {
            inner.forget(client_order_id);
            drop(inner);
            self.binding_updates.notify_waiters();
        }

        identity
    }

    pub(crate) fn terminal_revision(&self) -> Arc<()> {
        Arc::clone(&self.inner.lock().terminal_revision)
    }

    pub(crate) fn known_instrument(&self, client_order_id: &ClientOrderId) -> Option<InstrumentId> {
        let inner = self.inner.lock();
        inner
            .order_identities
            .get(client_order_id)
            .map(|identity| identity.instrument_id)
            .or_else(|| {
                inner
                    .terminal_orders
                    .get(client_order_id)
                    .map(|binding| binding.identity.instrument_id)
            })
    }

    pub(crate) fn is_terminal(
        &self,
        client_order_id: &ClientOrderId,
        instrument_id: InstrumentId,
    ) -> bool {
        self.inner
            .lock()
            .is_terminal(client_order_id, instrument_id)
    }

    pub(crate) fn is_cancel_terminal(
        &self,
        client_order_id: &ClientOrderId,
        instrument_id: InstrumentId,
    ) -> bool {
        let inner = self.inner.lock();
        inner.is_terminal(client_order_id, instrument_id)
            || inner.emitted_canceled.contains(client_order_id)
            || inner.filled_orders.contains(client_order_id)
    }

    pub(crate) fn record_order_shape(
        &self,
        client_order_id: ClientOrderId,
        quantity: Quantity,
        price: Option<Price>,
    ) {
        self.inner
            .lock()
            .order_shapes
            .entry(client_order_id)
            .and_modify(|entry| {
                entry.quantity = quantity;
                entry.price = price;
                entry.filled_qty_expected = quantity.as_decimal();
            })
            .or_insert(OrderShape {
                quantity,
                price,
                filled_qty: Decimal::ZERO,
                filled_qty_expected: quantity.as_decimal(),
            });
    }

    pub(crate) fn order_shape(
        &self,
        client_order_id: &ClientOrderId,
    ) -> Option<(Quantity, Option<Price>)> {
        self.inner
            .lock()
            .order_shapes
            .get(client_order_id)
            .map(|entry| (entry.quantity, entry.price))
    }

    pub(crate) fn record_fill(&self, client_order_id: ClientOrderId, quantity: Quantity) {
        let _delivery = self.delivery_guard();
        let mut inner = self.inner.lock();

        let complete = inner
            .order_shapes
            .get_mut(&client_order_id)
            .is_some_and(|entry| {
                entry.filled_qty += quantity.as_decimal();
                entry.filled_qty >= entry.filled_qty_expected
            });

        if complete
            && !inner.pending_modifies.contains_key(&client_order_id)
            && !inner.binding_unresolved(&client_order_id)
        {
            inner.forget(&client_order_id);
            drop(inner);
            self.binding_updates.notify_waiters();
        }
    }

    pub(crate) fn record_canceled(
        &self,
        client_order_id: ClientOrderId,
        quantity: Quantity,
        filled_qty: Quantity,
    ) {
        let _delivery = self.delivery_guard();
        let mut inner = self.inner.lock();

        let pending_fills = inner
            .order_shapes
            .get_mut(&client_order_id)
            .is_some_and(|entry| {
                // Native amounts cover this leg; the logical quantity includes prior legs' fills
                entry.filled_qty_expected =
                    entry.quantity.as_decimal() - quantity.as_decimal() + filled_qty.as_decimal();
                entry.filled_qty < entry.filled_qty_expected
            });

        if !pending_fills {
            inner.forget(&client_order_id);
            drop(inner);
            self.binding_updates.notify_waiters();
        }
    }

    /// Records the venue order id currently bound to a tracked client order.
    pub fn record_venue_order_id(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) {
        let mut inner = self.inner.lock();
        inner.record_venue_leg(client_order_id, venue_order_id);
        inner
            .bound_venue_order_ids
            .insert(client_order_id, venue_order_id);
        drop(inner);
        self.binding_updates.notify_waiters();
    }

    pub(crate) fn record_venue_leg(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) {
        self.inner
            .lock()
            .record_venue_leg(client_order_id, venue_order_id);
    }

    pub(crate) fn knows_venue_leg(
        &self,
        client_order_id: &ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> bool {
        self.inner
            .lock()
            .knows_venue_leg(client_order_id, venue_order_id)
    }

    pub(crate) fn venue_order_legs(&self, client_order_id: &ClientOrderId) -> Vec<VenueOrderId> {
        self.inner
            .lock()
            .venue_order_legs
            .get(client_order_id)
            .map_or_default(|legs| legs.iter().copied().collect())
    }

    pub(crate) fn order_binding(&self, client_order_id: &ClientOrderId) -> Option<OrderBinding> {
        let _delivery = self.delivery_guard();
        self.inner.lock().order_binding(client_order_id)
    }

    pub(crate) fn defer_binding(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) {
        self.inner
            .lock()
            .unresolved_bindings
            .entry(client_order_id)
            .or_default()
            .insert(venue_order_id);
    }

    pub(crate) fn binding_unresolved(&self, client_order_id: &ClientOrderId) -> bool {
        self.inner.lock().binding_unresolved(client_order_id)
    }

    pub(crate) fn binding_deferred(
        &self,
        client_order_id: &ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> bool {
        self.inner
            .lock()
            .unresolved_bindings
            .get(client_order_id)
            .is_some_and(|legs| legs.contains(&venue_order_id))
    }

    pub(crate) fn unresolved_client_order_id(
        &self,
        instrument_id: Option<InstrumentId>,
        include_unproved_submits: bool,
    ) -> Option<ClientOrderId> {
        let inner = self.inner.lock();
        let mut ids: Vec<_> = inner.unresolved_bindings.keys().copied().collect();
        ids.extend(inner.pending_modifies.keys().copied());
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter().find(|client_order_id| {
            (include_unproved_submits
                || !inner.submit_nonces.contains_key(client_order_id)
                || !inner.venue_order_legs.contains_key(client_order_id))
                && inner
                    .order_identities
                    .get(client_order_id)
                    .is_some_and(|identity| {
                        instrument_id
                            .is_none_or(|instrument_id| identity.instrument_id == instrument_id)
                    })
                && (inner.binding_unresolved(client_order_id)
                    || inner.pending_modifies.contains_key(client_order_id))
        })
    }

    pub(crate) fn has_active_orders(&self) -> bool {
        !self.inner.lock().order_identities.is_empty()
    }

    pub(crate) fn defer_trade(&self, client_order_id: ClientOrderId, trade: DeriveTrade) {
        let mut inner = self.inner.lock();
        let trades = inner.deferred_trades.entry(client_order_id).or_default();
        if !trades.iter().any(|existing| {
            existing.trade_id == trade.trade_id && existing.order_id == trade.order_id
        }) {
            trades.push(trade);
        }
    }

    pub(crate) fn has_deferred_trade(
        &self,
        client_order_id: &ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> bool {
        self.inner
            .lock()
            .deferred_trades
            .get(client_order_id)
            .is_some_and(|trades| {
                trades
                    .iter()
                    .any(|trade| trade.order_id == venue_order_id.as_str())
            })
    }

    pub(crate) fn take_deferred_trades(&self, client_order_id: &ClientOrderId) -> Vec<DeriveTrade> {
        self.inner
            .lock()
            .deferred_trades
            .remove(client_order_id)
            .unwrap_or_default()
    }

    pub(crate) fn retain_trade(&self, trade: DeriveTrade) {
        self.inner
            .lock()
            .undelivered_trades
            .insert((trade.order_id.clone(), trade.trade_id.clone()), trade);
    }

    pub(crate) fn take_undelivered_trades(&self) -> Vec<DeriveTrade> {
        let mut trades: Vec<_> = self
            .inner
            .lock()
            .undelivered_trades
            .drain()
            .map(|(_, trade)| trade)
            .collect();
        trades.sort_unstable_by(|a, b| {
            (a.timestamp, &a.order_id, &a.trade_id).cmp(&(b.timestamp, &b.order_id, &b.trade_id))
        });

        trades
    }

    pub(crate) fn record_replace_completion(
        &self,
        client_order_id: ClientOrderId,
        completion: ReplaceCompletion,
    ) {
        self.inner
            .lock()
            .replace_completions
            .insert(client_order_id, completion);
    }

    pub(crate) fn replace_completions(&self) -> Vec<(ClientOrderId, ReplaceCompletion)> {
        let mut completions: Vec<_> = self
            .inner
            .lock()
            .replace_completions
            .iter()
            .map(|(cid, completion)| (*cid, completion.clone()))
            .collect();
        completions.sort_unstable_by_key(|(cid, _)| *cid);
        completions
    }

    pub(crate) fn clear_replace_completion(&self, client_order_id: &ClientOrderId) {
        self.inner
            .lock()
            .replace_completions
            .remove(client_order_id);
    }

    /// Returns the venue order id currently bound to a tracked client order.
    #[must_use]
    pub fn bound_venue_order_id(&self, client_order_id: &ClientOrderId) -> Option<VenueOrderId> {
        self.inner
            .lock()
            .bound_venue_order_ids
            .get(client_order_id)
            .copied()
    }

    /// Records the old venue order id of an in-flight `private/replace`, set
    /// before the request so the cancel leg is suppressed.
    pub fn mark_pending_modify(
        &self,
        client_order_id: ClientOrderId,
        old_venue_order_id: VenueOrderId,
    ) -> bool {
        let mut inner = self.inner.lock();
        if inner.pending_modifies.contains_key(&client_order_id) {
            return false;
        }

        inner
            .pending_modifies
            .insert(client_order_id, old_venue_order_id);
        true
    }

    /// Clears the in-flight modify marker once the replace resolves.
    pub fn clear_pending_modify(&self, client_order_id: &ClientOrderId) {
        let mut inner = self.inner.lock();
        inner.pending_modifies.remove(client_order_id);
        inner.modify_nonces.remove(client_order_id);
        inner.modify_targets.remove(client_order_id);
        drop(inner);
        self.binding_updates.notify_waiters();
    }

    pub(crate) fn record_modify_nonce(&self, client_order_id: ClientOrderId, nonce: u64) {
        self.inner
            .lock()
            .modify_nonces
            .insert(client_order_id, nonce);
    }

    pub(crate) fn modify_nonce(&self, client_order_id: &ClientOrderId) -> Option<u64> {
        self.inner
            .lock()
            .modify_nonces
            .get(client_order_id)
            .copied()
    }

    pub(crate) fn record_modify_target(
        &self,
        client_order_id: ClientOrderId,
        quantity: Quantity,
        price: Option<Price>,
        command_id: Option<UUID4>,
    ) {
        self.inner
            .lock()
            .modify_targets
            .insert(client_order_id, (quantity, price, command_id));
    }

    pub(crate) fn modify_target(
        &self,
        client_order_id: &ClientOrderId,
    ) -> Option<PendingModifyTarget> {
        self.inner
            .lock()
            .modify_targets
            .get(client_order_id)
            .copied()
    }

    pub(crate) fn take_modify_target(
        &self,
        client_order_id: &ClientOrderId,
    ) -> Option<PendingModifyTarget> {
        self.inner.lock().modify_targets.remove(client_order_id)
    }

    /// Returns the old venue order id of an in-flight modify, when one is set.
    #[must_use]
    pub fn pending_modify(&self, client_order_id: &ClientOrderId) -> Option<VenueOrderId> {
        self.inner
            .lock()
            .pending_modifies
            .get(client_order_id)
            .copied()
    }

    /// Rebinds an in-flight modify when a frame for its replacement arrives
    /// before the `private/replace` response.
    pub fn bind_incoming_modify(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        terminal: bool,
    ) -> bool {
        let mut inner = self.inner.lock();

        let Some(old_venue_order_id) = inner.pending_modifies.get(&client_order_id).copied() else {
            return false;
        };

        if old_venue_order_id == venue_order_id {
            return false;
        }

        if inner
            .bound_venue_order_ids
            .get(&client_order_id)
            .is_some_and(|current| *current != old_venue_order_id)
        {
            return false;
        }

        inner
            .bound_venue_order_ids
            .insert(client_order_id, venue_order_id);

        if terminal {
            inner.pending_modifies.remove(&client_order_id);
            drop(inner);
            self.binding_updates.notify_waiters();
        }

        true
    }

    /// Atomically claims a pending modify for its RPC response, optionally
    /// rebinding the replacement venue order id before clearing the marker.
    /// Returns `false` when an incoming terminal frame already resolved it.
    pub fn take_pending_modify(
        &self,
        client_order_id: &ClientOrderId,
        old_venue_order_id: VenueOrderId,
        new_venue_order_id: Option<VenueOrderId>,
    ) -> bool {
        let mut inner = self.inner.lock();
        if inner.pending_modifies.get(client_order_id) != Some(&old_venue_order_id) {
            return false;
        }

        if let Some(new_venue_order_id) = new_venue_order_id {
            inner.record_venue_leg(*client_order_id, new_venue_order_id);
            inner
                .bound_venue_order_ids
                .insert(*client_order_id, new_venue_order_id);
        }

        inner.pending_modifies.remove(client_order_id);
        inner.modify_nonces.remove(client_order_id);
        drop(inner);
        self.binding_updates.notify_waiters();
        true
    }

    /// Returns `true` when an `OrderAccepted` has already been emitted for
    /// this client order in the current process lifetime.
    #[must_use]
    pub fn contains_accepted(&self, client_order_id: &ClientOrderId) -> bool {
        self.inner.lock().emitted_accepted.contains(client_order_id)
    }

    /// Records that `OrderAccepted` has been emitted for this client order.
    /// Returns `true` when the marker was already present (duplicate).
    pub fn mark_accepted(&self, client_order_id: ClientOrderId) -> bool {
        !self.inner.lock().emitted_accepted.insert(client_order_id)
    }

    pub(crate) fn contains_canceled(&self, client_order_id: &ClientOrderId) -> bool {
        self.inner.lock().emitted_canceled.contains(client_order_id)
    }

    /// Records that `OrderCanceled` has been emitted for this client order.
    /// Returns `true` when the marker was already present (duplicate).
    pub fn mark_canceled(&self, client_order_id: ClientOrderId) -> bool {
        let mut inner = self.inner.lock();
        if inner.emitted_canceled.contains(&client_order_id) {
            return true;
        }

        inner.emitted_canceled.add(client_order_id);
        drop(inner);
        self.binding_updates.notify_waiters();
        false
    }

    /// Returns `true` when this client order has reached a terminal filled
    /// state, used to suppress stale Accepted frames replayed on reconnect.
    #[must_use]
    pub fn contains_filled(&self, client_order_id: &ClientOrderId) -> bool {
        self.inner.lock().filled_orders.contains(client_order_id)
    }

    /// Marks the client order as terminally filled. Idempotent.
    pub fn mark_filled(&self, client_order_id: ClientOrderId) {
        let mut inner = self.inner.lock();
        if !inner.filled_orders.contains(&client_order_id) {
            inner.filled_orders.add(client_order_id);
            drop(inner);
            self.binding_updates.notify_waiters();
        }
    }

    /// Inserts the trade id atomically. Returns `true` when the id was
    /// already present (i.e., this fill should be skipped as a duplicate).
    pub fn check_and_insert_trade(&self, trade_id: TradeId) -> bool {
        let mut inner = self.inner.lock();
        if inner.emitted_trades.contains(&trade_id) {
            return true;
        }

        inner.emitted_trades.add(trade_id);
        false
    }

    /// Returns `true` when this trade id has already been seen, without
    /// mutating state.
    #[must_use]
    pub fn contains_trade(&self, trade_id: &TradeId) -> bool {
        self.inner.lock().emitted_trades.contains(trade_id)
    }
}

#[derive(Debug)]
struct OrderShape {
    quantity: Quantity,
    price: Option<Price>,
    filled_qty: Decimal,
    filled_qty_expected: Decimal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderBinding {
    pub identity: OrderIdentity,
    pub venue_order_id: Option<VenueOrderId>,
    pub venue_order_legs: Vec<VenueOrderId>,
}

#[cfg(test)]
mod tests {
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        enums::{LiquiditySide, OrderSide, OrderType, TriggerType},
        events::{
            OrderAccepted, OrderEventAny, OrderFilled, OrderPendingUpdate, OrderTriggered,
            OrderUpdated,
        },
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId, VenueOrderId,
        },
        orders::OrderTestBuilder,
        types::Currency,
    };
    use rstest::rstest;

    use super::*;

    fn sample_identity() -> OrderIdentity {
        OrderIdentity {
            instrument_id: InstrumentId::from("ETH-PERP.DERIVE"),
            strategy_id: StrategyId::from("S-1"),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
        }
    }

    #[rstest]
    #[case(Decimal::ZERO, Decimal::ZERO)]
    #[case(Decimal::new(4, 1), Decimal::ZERO)]
    #[case(Decimal::new(4, 1), Decimal::new(4, 1))]
    fn test_canceled_fill_target_includes_prior_legs(
        #[case] prior_fills: Decimal,
        #[case] delivered_prior_fills: Decimal,
    ) {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("CANCELED-REPLACEMENT");
        let identity = sample_identity();
        let quantity = Quantity::from_decimal_dp(Decimal::ONE + prior_fills, 3).unwrap();
        let price = Some(Price::from("3501.00"));
        state.register_identity(cid, identity);
        state.record_order_shape(cid, quantity, price);
        state.record_fill(
            cid,
            Quantity::from_decimal_dp(delivered_prior_fills, 3).unwrap(),
        );
        state.record_canceled(cid, Quantity::from("1.000"), Quantity::from("0.500"));

        assert_eq!(state.identity(&cid), Some(identity));
        assert_eq!(state.order_shape(&cid), Some((quantity, price)));
        state.record_fill(cid, Quantity::from("0.200"));
        state.record_canceled(cid, Quantity::from("1.000"), Quantity::from("0.500"));

        assert_eq!(state.identity(&cid), Some(identity));
        state.record_fill(cid, Quantity::from("0.300"));

        let pending_prior_fills = prior_fills - delivered_prior_fills;
        assert_eq!(
            state.identity(&cid),
            (!pending_prior_fills.is_zero()).then_some(identity),
        );

        if !pending_prior_fills.is_zero() {
            state.record_fill(
                cid,
                Quantity::from_decimal_dp(pending_prior_fills, 3).unwrap(),
            );
        }

        assert_eq!(state.identity(&cid), None);
        assert_eq!(state.order_shape(&cid), None);
    }

    #[rstest]
    #[case("0.000")]
    #[case("0.500")]
    fn test_canceled_without_pending_fills_retires_identity(#[case] filled_qty: &str) {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("CANCELED-COMPLETE");
        let filled_qty = Quantity::from(filled_qty);
        state.register_identity(cid, sample_identity());
        state.record_order_shape(cid, Quantity::from("1.000"), None);
        state.record_fill(cid, filled_qty);
        state.record_canceled(cid, Quantity::from("1.000"), filled_qty);

        assert_eq!(state.identity(&cid), None);
        assert_eq!(state.order_shape(&cid), None);
    }

    #[rstest]
    fn test_instrument_precision_roundtrip() {
        let state = WsDispatchState::new(42);
        let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

        assert_eq!(state.instrument_precision(&instrument_id), None);
        state.register_instrument_precision(instrument_id, 2, 3);
        assert_eq!(state.instrument_precision(&instrument_id), Some((2, 3)));
    }

    #[rstest]
    fn test_register_and_identity_roundtrip() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("STRAT-O-1");
        let identity = sample_identity();

        assert!(state.identity(&cid).is_none());
        state.register_identity(cid, identity);
        assert_eq!(state.identity(&cid), Some(identity));

        state.forget(&cid);
        assert!(state.identity(&cid).is_none());
    }

    #[rstest]
    fn test_mark_accepted_dedupes_second_call() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("STRAT-O-1");

        assert!(!state.mark_accepted(cid));
        assert!(state.contains_accepted(&cid));
        assert!(state.mark_accepted(cid));
    }

    #[rstest]
    fn test_active_acceptance_survives_replay_cache_eviction() {
        let state = WsDispatchState::new(42);
        let client_order_id = ClientOrderId::from("ACTIVE-0");
        state.register_identity(client_order_id, sample_identity());
        state.mark_accepted(client_order_id);

        for n in 1..=ORDER_DEDUP_CAPACITY {
            let other = ClientOrderId::new(format!("ACTIVE-{n}"));
            state.register_identity(other, sample_identity());
            state.mark_accepted(other);
        }

        assert_eq!(state.identity(&client_order_id), Some(sample_identity()));
        assert!(state.contains_accepted(&client_order_id));
        assert!(state.mark_accepted(client_order_id));
    }

    #[rstest]
    fn test_check_and_insert_trade_returns_true_on_duplicate() {
        let state = WsDispatchState::new(42);
        let trade_id = TradeId::new("T-1");

        assert!(!state.check_and_insert_trade(trade_id));
        assert!(state.contains_trade(&trade_id));
        assert!(state.check_and_insert_trade(trade_id));
    }

    #[rstest]
    fn test_forget_clears_accepted_marker() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("STRAT-O-1");

        state.mark_accepted(cid);
        state.forget(&cid);
        assert!(!state.contains_accepted(&cid));
    }

    #[rstest]
    fn test_bound_venue_order_id_records_and_advances() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("STRAT-O-1");
        let voi1 = VenueOrderId::from("voi-1");
        let voi2 = VenueOrderId::from("voi-2");

        assert!(state.bound_venue_order_id(&cid).is_none());
        state.record_venue_order_id(cid, voi1);
        assert_eq!(state.bound_venue_order_id(&cid), Some(voi1));
        // A modify rebinds the order to the replacement venue order id.
        state.record_venue_order_id(cid, voi2);
        assert_eq!(state.bound_venue_order_id(&cid), Some(voi2));
    }

    #[rstest]
    fn test_pending_modify_admission_does_not_replace_existing_operation() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("MODIFY-SERIAL");
        let old_id = VenueOrderId::from("original-leg");
        let command_id = UUID4::new();
        state.mark_pending_modify(cid, old_id);
        state.record_modify_target(
            cid,
            Quantity::from("2.000"),
            Some(Price::from("3505.00")),
            Some(command_id),
        );
        state.mark_pending_modify(cid, VenueOrderId::from("overlapping-leg"));
        assert_eq!(state.pending_modify(&cid), Some(old_id));
        assert_eq!(
            state.modify_target(&cid),
            Some((
                Quantity::from("2.000"),
                Some(Price::from("3505.00")),
                Some(command_id),
            ))
        );
    }

    #[rstest]
    fn test_pending_modify_marker_set_and_cleared() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("STRAT-O-1");
        let old_voi = VenueOrderId::from("voi-1");

        assert!(state.pending_modify(&cid).is_none());
        state.mark_pending_modify(cid, old_voi);
        assert_eq!(state.pending_modify(&cid), Some(old_voi));
        state.clear_pending_modify(&cid);
        assert!(state.pending_modify(&cid).is_none());
    }

    #[rstest]
    fn test_bind_incoming_modify_advances_bound_venue_order_id() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("STRAT-O-1");
        let old_voi = VenueOrderId::from("voi-old");
        let new_voi = VenueOrderId::from("voi-new");
        state.record_venue_order_id(cid, old_voi);
        state.mark_pending_modify(cid, old_voi);

        assert!(state.bind_incoming_modify(cid, new_voi, false));
        assert_eq!(state.bound_venue_order_id(&cid), Some(new_voi));
        assert!(!state.bind_incoming_modify(cid, VenueOrderId::from("voi-other"), true));
        assert_eq!(state.bound_venue_order_id(&cid), Some(new_voi));
        assert!(state.take_pending_modify(&cid, old_voi, None));
        assert!(!state.take_pending_modify(&cid, old_voi, None));
    }

    #[rstest]
    fn test_terminal_incoming_modify_claims_pending_response() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("STRAT-O-1");
        let old_voi = VenueOrderId::from("voi-old");
        state.record_venue_order_id(cid, old_voi);
        state.mark_pending_modify(cid, old_voi);

        assert!(state.bind_incoming_modify(cid, VenueOrderId::from("voi-rejected"), true));
        assert!(state.pending_modify(&cid).is_none());
        assert!(!state.take_pending_modify(&cid, old_voi, None));
    }

    #[rstest]
    fn test_response_claim_rebinds_before_clearing_pending_modify() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("STRAT-O-1");
        let old_voi = VenueOrderId::from("voi-old");
        let new_voi = VenueOrderId::from("voi-new");
        state.record_venue_order_id(cid, old_voi);
        state.mark_pending_modify(cid, old_voi);

        assert!(state.take_pending_modify(&cid, old_voi, Some(new_voi)));
        assert_eq!(state.bound_venue_order_id(&cid), Some(new_voi));
        assert!(state.pending_modify(&cid).is_none());
    }

    #[rstest]
    fn test_forget_clears_bound_and_pending() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("STRAT-O-1");

        let identity = OrderIdentity {
            instrument_id: InstrumentId::from("ETH-PERP.DERIVE"),
            strategy_id: StrategyId::from("S-1"),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
        };

        state.register_identity(cid, identity);
        state.record_venue_order_id(cid, VenueOrderId::from("voi-0"));
        state.record_venue_order_id(cid, VenueOrderId::from("voi-1"));
        state.mark_pending_modify(cid, VenueOrderId::from("voi-1"));
        state.forget(&cid);
        assert!(state.bound_venue_order_id(&cid).is_none());
        assert!(state.pending_modify(&cid).is_none());
        assert_eq!(state.identity(&cid), None);
        assert_eq!(state.known_instrument(&cid), Some(identity.instrument_id));
        assert!(state.is_terminal(&cid, identity.instrument_id));
        assert_eq!(
            state.order_binding(&cid),
            Some(OrderBinding {
                identity,
                venue_order_id: Some(VenueOrderId::from("voi-1")),
                venue_order_legs: vec![VenueOrderId::from("voi-0"), VenueOrderId::from("voi-1")]
            })
        );
    }

    fn sample_stop_limit_order(
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        voi: VenueOrderId,
    ) -> OrderAny {
        let mut order = OrderTestBuilder::new(OrderType::StopLimit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("S-1"))
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("3500.00"))
            .trigger_price(Price::from("3490.00"))
            .trigger_type(TriggerType::MarkPrice)
            .build();
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                instrument_id,
                cid,
                voi,
                AccountId::from("DERIVE-001"),
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(2),
                false,
                None,
            )))
            .unwrap();
        order
    }

    #[rstest]
    #[case::triggered_flag(true, false, false, true)]
    #[case::current_leg_fill(false, true, false, true)]
    #[case::prior_leg_fill_only(false, false, true, false)]
    fn test_restore_order_trigger_activation(
        #[case] triggered: bool,
        #[case] current_leg_filled: bool,
        #[case] prior_leg_filled: bool,
        #[case] expected_active: bool,
    ) {
        let state = WsDispatchState::new(42);
        let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
        let cid = ClientOrderId::from("TRIGGER-RESTORE");
        let leg0 = VenueOrderId::from("voi-0");
        let leg1 = VenueOrderId::from("voi-1");
        let mut order = sample_stop_limit_order(cid, instrument_id, leg0);
        if triggered {
            order
                .apply(OrderEventAny::Triggered(OrderTriggered::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument_id,
                    cid,
                    UUID4::new(),
                    UnixNanos::from(3),
                    UnixNanos::from(4),
                    false,
                    Some(leg0),
                    Some(AccountId::from("DERIVE-001")),
                    None,
                )))
                .unwrap();
        }

        if prior_leg_filled {
            order
                .apply(OrderEventAny::Filled(OrderFilled::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument_id,
                    cid,
                    leg0,
                    AccountId::from("DERIVE-001"),
                    TradeId::from("trade-prior"),
                    OrderSide::Buy,
                    OrderType::StopLimit,
                    Quantity::from("0.200"),
                    Price::from("3500.00"),
                    Currency::USDC(),
                    LiquiditySide::Taker,
                    UUID4::new(),
                    UnixNanos::from(5),
                    UnixNanos::from(6),
                    false,
                    None,
                    None,
                    None,
                    None,
                )))
                .unwrap();
            order
                .apply(OrderEventAny::Updated(OrderUpdated::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument_id,
                    cid,
                    Quantity::from("1.000"),
                    UUID4::new(),
                    UnixNanos::from(7),
                    UnixNanos::from(8),
                    false,
                    Some(leg1),
                    Some(AccountId::from("DERIVE-001")),
                    Some(Price::from("3505.00")),
                    Some(Price::from("3495.00")),
                    None,
                    false,
                    None,
                )))
                .unwrap();
        }

        if current_leg_filled {
            let fill_voi = order.venue_order_id().unwrap();
            order
                .apply(OrderEventAny::Filled(OrderFilled::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument_id,
                    cid,
                    fill_voi,
                    AccountId::from("DERIVE-001"),
                    TradeId::from("trade-current"),
                    OrderSide::Buy,
                    OrderType::StopLimit,
                    Quantity::from("0.200"),
                    Price::from("3500.00"),
                    Currency::USDC(),
                    LiquiditySide::Taker,
                    UUID4::new(),
                    UnixNanos::from(9),
                    UnixNanos::from(10),
                    false,
                    None,
                    None,
                    None,
                    None,
                )))
                .unwrap();
        }

        state.restore_order(&order, false);
        assert_eq!(state.trigger_active(&cid), expected_active);
    }

    #[rstest]
    #[case::recover_enabled(true, true)]
    #[case::recover_disabled(false, false)]
    fn test_restore_order_respects_recover_pending_modify(
        #[case] recover_pending_modify: bool,
        #[case] expected_pending: bool,
    ) {
        let state = WsDispatchState::new(42);
        let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
        let cid = ClientOrderId::from("PENDING-MOD-RESTORE");
        let voi = VenueOrderId::from("voi-pending");
        let mut order = sample_stop_limit_order(cid, instrument_id, voi);
        order
            .apply(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                instrument_id,
                cid,
                Some(AccountId::from("DERIVE-001")),
                UUID4::new(),
                UnixNanos::from(3),
                UnixNanos::from(4),
                false,
                Some(voi),
                None,
                None,
            )))
            .unwrap();

        state.restore_order(&order, recover_pending_modify);
        assert_eq!(state.pending_modify(&cid), expected_pending.then_some(voi));
    }

    #[rstest]
    fn test_restore_order_skips_same_instrument_terminal_but_allows_foreign() {
        let state = WsDispatchState::new(42);
        let cid = ClientOrderId::from("TERMINAL-RESTORE");
        let eth = InstrumentId::from("ETH-PERP.DERIVE");
        let btc = InstrumentId::from("BTC-PERP.DERIVE");
        let eth_order = sample_stop_limit_order(cid, eth, VenueOrderId::from("voi-eth"));
        let btc_order = sample_stop_limit_order(cid, btc, VenueOrderId::from("voi-btc"));

        state.register_identity(cid, sample_identity());
        state.forget(&cid);
        assert!(state.is_terminal(&cid, eth));

        state.restore_order(&eth_order, false);
        assert_eq!(state.identity(&cid), None);

        state.restore_order(&btc_order, false);
        assert_eq!(state.identity(&cid).map(|id| id.instrument_id), Some(btc));
    }
}
