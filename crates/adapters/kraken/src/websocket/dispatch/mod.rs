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

//! WebSocket execution dispatch for the Kraken Spot and Futures clients.
//!
//! Implements the two-tier execution dispatch contract from
//! `docs/developer_guide/adapters.md#tracked-and-external-execution-updates`:
//!
//! 1. The execution client registers an [`OrderIdentity`] in [`WsDispatchState`]
//!    when it submits an order. The Spot client also restores one at connect
//!    for each active order it submitted that the cache holds.
//! 2. WebSocket execution messages are routed through the per-product dispatch
//!    functions in [`futures`] and [`spot`]. For tracked orders the dispatch
//!    builds typed [`OrderEventAny`] events and emits them directly via
//!    [`ExecutionEventEmitter::send_order_event`]. For untracked / external
//!    orders the dispatch falls back to `OrderStatusReport` / `FillReport`
//!    so the engine can reconcile.
//!
//! The dispatch state lives in an `Arc<WsDispatchState>` shared between the
//! main client thread (which registers identities at submission and, on Spot,
//! restores them at connect) and the spawned WebSocket consumer task.
//! `DashMap`/`DashSet` provide lock-free concurrent access.

pub mod futures;
pub mod spot;
pub mod spot_orders;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use dashmap::{DashMap, DashSet, mapref::entry::Entry};
use indexmap::IndexSet;
use nautilus_common::cache::fifo::FifoCacheMap;
use nautilus_core::{AtomicMap, UUID4, UnixNanos};
use nautilus_live::ExecutionEventEmitter;
use nautilus_model::{
    enums::{OrderSide, OrderType},
    events::{OrderAccepted, OrderEventAny, OrderFilled},
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId, VenueOrderId,
    },
    orders::{Order, OrderAny},
    reports::{FillReport, OrderStatusReport},
    types::{Currency, Quantity},
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use spot::SpotOrderShape;

const DEDUP_CAPACITY: usize = 10_000;

/// A terminal open-orders removal whose fills have not all arrived yet.
///
/// The venue's cumulative filled quantity on an `is_cancel=true` order delta
/// is parked here until the fills feed accounts it, so cancellation of the remainder
/// cannot overtake its fills.
#[derive(Clone, Debug)]
pub struct PendingRemoval {
    /// Cumulative filled quantity reported by the venue on the removal delta.
    pub venue_filled: Quantity,
    /// Venue reason carried by the removal delta.
    pub reason: Option<String>,
    /// Venue event time of the removal delta.
    pub ts_event: UnixNanos,
}

/// Snapshot of the mutable fields seen on a tracked `OpenOrdersDelta`.
///
/// Used by the futures delta path to discriminate partial fills (filled
/// increased), modify acknowledgements (qty / price / `trigger_price` changed),
/// and no-op deltas (nothing changed) when a follow-up delta arrives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeltaSnapshot {
    pub qty: Quantity,
    pub filled: Quantity,
    pub limit_price: Option<Decimal>,
    pub stop_price: Option<Decimal>,
}

impl DeltaSnapshot {
    pub(crate) fn new(
        qty: Quantity,
        filled: Quantity,
        limit_price: Option<Decimal>,
        stop_price: Option<Decimal>,
    ) -> Self {
        Self {
            qty,
            filled,
            limit_price,
            stop_price,
        }
    }

    pub(crate) fn non_fill_fields_match(&self, other: &Self) -> bool {
        self.qty == other.qty
            && self.limit_price == other.limit_price
            && self.stop_price == other.stop_price
    }
}

/// Identity metadata of an order submitted through this client, captured at
/// submission or, on Spot, restored from the cache at connect.
///
/// Stored in [`WsDispatchState::order_identities`] keyed by the full Nautilus
/// [`ClientOrderId`]. The dispatch functions use the identity to build typed
/// order events for tracked orders without needing access to the engine cache
/// (which is `!Send` and unreachable from the spawned WebSocket task).
#[derive(Clone, Debug)]
pub struct OrderIdentity {
    /// Strategy that owns the order.
    pub strategy_id: StrategyId,
    /// Instrument the order targets.
    pub instrument_id: InstrumentId,
    /// Order side.
    pub order_side: OrderSide,
    /// Order type.
    pub order_type: OrderType,
    /// Order quantity. Used to detect terminal fills.
    pub quantity: Quantity,
}

/// Per-client dispatch state shared between order submission and the
/// WebSocket consumer task.
///
/// Tracks which orders were submitted through this client, including active
/// orders the Spot client restores from the cache at connect (so we can route
/// venue events to typed [`OrderEventAny`] emissions for tracked orders, and
/// fall back to reports for external orders), and provides cross-stream dedup
/// for `OrderAccepted`, `OrderTriggered` and `OrderFilled` emissions.
#[derive(Debug)]
pub struct WsDispatchState {
    /// Tracked orders keyed by full Nautilus [`ClientOrderId`].
    pub order_identities: DashMap<ClientOrderId, OrderIdentity>,
    /// Client order IDs for which an `OrderAccepted` event has been emitted,
    /// including restored orders the cache holds as accepted.
    pub emitted_accepted: DashSet<ClientOrderId>,
    /// Client order IDs for which an `OrderTriggered` event has been emitted,
    /// including restored orders the cache holds as triggered.
    emitted_triggered: DashSet<ClientOrderId>,
    /// Client order IDs that have reached the filled terminal state.
    pub filled_orders: DashSet<ClientOrderId>,
    /// Symbol captured from execution frames for a venue order id.
    ///
    /// Kraken's spot v2 executions channel sends a `pending_new` frame with
    /// full order details, then follow-up frames (`new`, `amended`,
    /// `restated`, `status`) that omit fields which have not changed -
    /// Kraken's docs show `symbol` omitted on the `new` delta. The dispatch
    /// needs the symbol to resolve the instrument, so we cache it here from
    /// any frame that carries it (first writer wins). Keyed by venue
    /// `order_id` because delta frames often lack `cl_ord_id` as well.
    ///
    /// Known limitation: the live spot execution client subscribes with
    /// `snap_orders=false` when it connects (see `execution/spot.rs`); only a
    /// subscription replayed after a reconnect asks for the open-orders
    /// snapshot. Orders that were already open at the venue before this
    /// process connected therefore do not receive an in-session
    /// `pending_new`. An active order the Spot client restores with a venue
    /// order id the cache holds is seeded with its symbol (`restore_order`);
    /// for any other, until a
    /// reconnect restates it, a delta frame that omits `symbol` is dropped at
    /// symbol resolution and its state is recovered via REST reconciliation
    /// (`request_order_status_reports`).
    ///
    /// Steady-state eviction happens on terminal exec types
    /// (`Canceled`/`Filled`/`Expired`). Bounded by `DEDUP_CAPACITY` as a
    /// safety net so missed terminal frames (reconnects, partial replays)
    /// cannot leak entries indefinitely.
    pub order_symbol_cache: DashMap<String, String>,
    /// `ClientOrderId` captured from execution frames for a venue order id.
    ///
    /// Kraken's `pending_new` echoes our submitted `cl_ord_id`, but follow-up
    /// delta frames (`new`, `amended`, `restated`, `status`) routinely omit
    /// it. Without this mapping the dispatch cannot resolve the tracked
    /// order from a delta and falls back to the untracked report path,
    /// which loses the typed `OrderAccepted` event - the symptom behind
    /// issue #4051.
    ///
    /// Populated whenever a frame resolves a `cl_ord_id`, and for a restored
    /// order whose venue order id the cache holds (first writer wins, keyed
    /// by venue `order_id`). Consulted before a frame's `cl_ord_id`, so a
    /// venue order keeps the client order ID it is bound to. Mirrors the
    /// `venue_client_map` used by the futures dispatch path.
    ///
    /// Eviction policy matches `order_symbol_cache`: cleared on terminal
    /// exec types and bounded by `DEDUP_CAPACITY` as a safety net.
    pub order_client_id_cache: DashMap<String, ClientOrderId>,
    /// Venue order ID of each active order the Spot client restored with one, keyed by client
    /// order ID, so a frame of another venue order that echoes the order's `cl_ord_id` is told
    /// apart from the order's own. Bounded by `DEDUP_CAPACITY` as a safety net.
    restored_venue_order_ids: DashMap<ClientOrderId, VenueOrderId>,
    /// Quantity each order restored at connect was seeded with, until the client's startup read
    /// of the open orders aligns the order with the venue. Bounded by `DEDUP_CAPACITY` as a safety
    /// net.
    restored_quantities: DashMap<ClientOrderId, Quantity>,
    /// Last snapshot of qty / filled / price / `trigger_price` seen on a
    /// tracked `OpenOrdersDelta`.
    ///
    /// The futures delta path uses this map to discriminate partial-fill
    /// notifications (the new delta carries `filled` greater than the
    /// previously seen value), modify acknowledgements (a non-fill field
    /// changed), and pure no-op deltas (nothing changed). It is updated only
    /// by the delta path so that the fill path's own cumulative is not
    /// double-counted.
    pub delta_snapshots: DashMap<ClientOrderId, DeltaSnapshot>,
    /// Cumulative filled quantity per tracked client order id, populated by
    /// the fill side of dispatch and seeded from the cache for a restored order.
    ///
    /// Compared against `OrderIdentity::quantity` to decide when to clean up
    /// tracked state on a terminal fill.
    pub order_filled_qty: DashMap<ClientOrderId, Quantity>,
    /// Terminal cancellations waiting for their fills to be accounted,
    /// populated by the futures delta side of dispatch and resolved by the
    /// fill side.
    pub pending_removals: DashMap<ClientOrderId, PendingRemoval>,
    /// Trade IDs for which an `OrderFilled` event has been emitted.
    ///
    /// Bounded FIFO dedup: when capacity is reached, the oldest entry is
    /// evicted on the next insert. A simple `clear()` at the threshold would
    /// drop all recent trade IDs at once, opening a window where a reconnect
    /// or replay immediately after the rollover could re-emit duplicate
    /// `OrderFilled` events.
    pub emitted_trades: Mutex<IndexSet<TradeId>>,
    /// Shapes of spot orders this client does not track, keyed by venue `order_id`.
    ///
    /// An entry starts at the order's `pending_new` frame or open-orders snapshot entry and ends at
    /// its `filled`, `canceled` or `expired` frame. Beyond `DEDUP_CAPACITY` the oldest entry is evicted, and that order's later
    /// frames are reported from what they state.
    spot_order_shapes: Mutex<FifoCacheMap<String, SpotOrderShape, DEDUP_CAPACITY>>,
    /// Set from connect until the client's startup mass status returns or the client handles a
    /// trading command, which the trader sends only after startup reconciliation. The node holds
    /// the stream's events back while it reconciles, so a tracked fill reported meanwhile reaches
    /// the engine as a fill report, and a position correction from a balance that already holds
    /// the trade leaves the position alone.
    startup_read: AtomicBool,
    clearing: AtomicBool,
}

/// Ends the startup read when dropped, so the mass status that holds it ends the read on every
/// return.
#[must_use]
pub(crate) struct StartupReadEnd<'a>(&'a WsDispatchState);

impl Drop for StartupReadEnd<'_> {
    fn drop(&mut self) {
        self.0.end_startup_read();
    }
}

impl Default for WsDispatchState {
    fn default() -> Self {
        Self {
            order_identities: DashMap::new(),
            emitted_accepted: DashSet::default(),
            emitted_triggered: DashSet::default(),
            filled_orders: DashSet::default(),
            order_symbol_cache: DashMap::new(),
            order_client_id_cache: DashMap::new(),
            restored_venue_order_ids: DashMap::new(),
            restored_quantities: DashMap::new(),
            delta_snapshots: DashMap::new(),
            order_filled_qty: DashMap::new(),
            pending_removals: DashMap::new(),
            emitted_trades: Mutex::new(IndexSet::with_capacity(DEDUP_CAPACITY)),
            spot_order_shapes: Mutex::new(FifoCacheMap::new()),
            startup_read: AtomicBool::new(false),
            clearing: AtomicBool::new(false),
        }
    }
}

impl WsDispatchState {
    /// Creates a new empty dispatch state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an order identity. Called by the execution client at order
    /// submission time, before any WebSocket events for the order can arrive.
    pub fn register_identity(&self, client_order_id: ClientOrderId, identity: OrderIdentity) {
        self.order_identities.insert(client_order_id, identity);
    }

    /// Restores the dispatch context of an active cached order, so its stream
    /// updates dispatch as a tracked order: its identity, accepted and triggered
    /// state and filled quantity, and the client order ID and symbol of its
    /// venue order ID, which a sparse frame omits. The startup read aligns the
    /// restored order with the venue (`align_restored_orders`).
    ///
    /// Leaves an identity already registered in this session in place, and
    /// skips an order this dispatch has already filled.
    pub(crate) fn restore_order(&self, order: &OrderAny) {
        let client_order_id = order.client_order_id();

        if self.filled_orders.contains(&client_order_id) {
            return;
        }

        let Entry::Vacant(entry) = self.order_identities.entry(client_order_id) else {
            return;
        };

        if order.ts_accepted().is_some() {
            self.insert_accepted(client_order_id);
        }

        // A reconnect's open-orders snapshot restates a triggered order
        if order.is_triggered() == Some(true) {
            self.insert_triggered(client_order_id);
        }
        self.record_filled_qty(client_order_id, order.filled_qty());

        if let Some(venue_order_id) = order.venue_order_id() {
            self.cache_order_client_id(venue_order_id.as_str(), client_order_id);
            self.cache_order_symbol(
                venue_order_id.as_str(),
                order.instrument_id().symbol.as_str(),
            );
        }

        entry.insert(OrderIdentity {
            strategy_id: order.strategy_id(),
            instrument_id: order.instrument_id(),
            order_side: order.order_side(),
            order_type: order.order_type(),
            quantity: order.quantity(),
        });
        self.evict_map_if_full(&self.restored_quantities);
        self.restored_quantities
            .insert(client_order_id, order.quantity());
    }

    /// Aligns the orders restored at connect with the client's startup read of the venue, once.
    ///
    /// Startup reconciliation applies the venue's quantity to a cached order after the restore
    /// seeded its identity, and nothing reports it back to dispatch, so an open order takes the
    /// quantity its report states unless a venue notice has changed it since the restore. An order
    /// the read reports closed leaves dispatch, since one that closed while the node was down gets
    /// no terminal frame.
    pub(crate) fn align_restored_orders(&self, reports: &[OrderStatusReport]) {
        let restored = |report: &OrderStatusReport| {
            self.lookup_order_client_id(report.venue_order_id.as_str())
                .filter(|cid| self.restored_quantities.contains_key(cid))
        };

        // The closed rows are read after the open rows, so a closed row wins for an order that
        // closed between the reads
        for report in reports.iter().filter(|r| r.order_status.is_closed()) {
            if let Some(cid) = restored(report) {
                self.restored_quantities.remove(&cid);
                self.cleanup_terminal(&cid);
                self.forget_order_symbol(report.venue_order_id.as_str());
                self.forget_order_client_id(report.venue_order_id.as_str());
            }
        }

        for report in reports.iter().filter(|r| !r.order_status.is_closed()) {
            let Some(cid) = restored(report) else {
                continue;
            };
            let Some((_, seeded)) = self.restored_quantities.remove(&cid) else {
                continue;
            };

            if let Some(mut identity) = self.order_identities.get_mut(&cid)
                && identity.quantity == seeded
            {
                identity.quantity = report.quantity;
            }
        }
        self.restored_quantities.clear();
    }

    /// Returns a clone of the identity for the given client order id, if any.
    #[must_use]
    pub fn lookup_identity(&self, client_order_id: &ClientOrderId) -> Option<OrderIdentity> {
        self.order_identities
            .get(client_order_id)
            .map(|r| r.clone())
    }

    /// Atomically marks an `OrderAccepted` event as emitted for this order.
    ///
    /// Returns `true` when the entry was newly inserted (caller should emit the
    /// event), and `false` when an entry was already present (caller should
    /// skip emission). Replaces the racier "contains-then-insert" pattern,
    /// which allowed concurrent emitters to both observe `false` from
    /// `contains` and then both insert + emit duplicate `OrderAccepted` events.
    pub fn insert_accepted(&self, cid: ClientOrderId) -> bool {
        self.evict_if_full(&self.emitted_accepted);
        self.emitted_accepted.insert(cid)
    }

    /// Atomically marks an `OrderTriggered` event as emitted for this order, returning whether it
    /// was newly marked.
    pub(crate) fn insert_triggered(&self, cid: ClientOrderId) -> bool {
        self.evict_if_full(&self.emitted_triggered);
        self.emitted_triggered.insert(cid)
    }

    /// Returns whether an `OrderTriggered` was emitted for the order.
    pub(crate) fn is_triggered(&self, cid: &ClientOrderId) -> bool {
        self.emitted_triggered.contains(cid)
    }

    /// Marks an order as having reached the filled terminal state.
    pub fn insert_filled(&self, cid: ClientOrderId) {
        self.evict_if_full(&self.filled_orders);
        self.filled_orders.insert(cid);
    }

    /// Caches the symbol for a venue `order_id` if not already present.
    ///
    /// Atomic via [`DashMap::entry`] so concurrent callers cannot overwrite an
    /// existing cached value - first writer wins, all later writers no-op.
    /// The cheap `contains_key` fast path skips the key allocation when the
    /// entry already exists; the `or_insert_with` covers the race that opens
    /// between that check and the insert.
    pub fn cache_order_symbol(&self, order_id: &str, symbol: &str) {
        if self.order_symbol_cache.contains_key(order_id) {
            return;
        }
        self.evict_map_if_full(&self.order_symbol_cache);
        self.order_symbol_cache
            .entry(order_id.to_string())
            .or_insert_with(|| symbol.to_string());
    }

    /// Returns the symbol previously cached for a venue `order_id`, if any.
    #[must_use]
    pub fn lookup_order_symbol(&self, order_id: &str) -> Option<String> {
        self.order_symbol_cache
            .get(order_id)
            .map(|r| r.value().clone())
    }

    /// Removes any cached symbol for a venue `order_id`. Called when the order
    /// reaches a terminal state on the executions stream.
    pub fn forget_order_symbol(&self, order_id: &str) {
        self.order_symbol_cache.remove(order_id);
    }

    /// Caches the resolved `ClientOrderId` for a venue `order_id` if not
    /// already present.
    ///
    /// Atomic via [`DashMap::entry`] so concurrent callers cannot overwrite an
    /// existing cached value - first writer wins. The cheap `contains_key`
    /// fast path skips the key allocation when the entry already exists.
    pub fn cache_order_client_id(&self, order_id: &str, client_order_id: ClientOrderId) {
        if self.order_client_id_cache.contains_key(order_id) {
            return;
        }
        self.evict_map_if_full(&self.order_client_id_cache);
        self.order_client_id_cache
            .entry(order_id.to_string())
            .or_insert(client_order_id);
    }

    /// Returns the `ClientOrderId` previously cached for a venue `order_id`,
    /// if any.
    #[must_use]
    pub fn lookup_order_client_id(&self, order_id: &str) -> Option<ClientOrderId> {
        self.order_client_id_cache.get(order_id).map(|r| *r)
    }

    /// Removes any cached `ClientOrderId` for a venue `order_id`. Called when
    /// the order reaches a terminal state on the executions stream.
    pub fn forget_order_client_id(&self, order_id: &str) {
        self.order_client_id_cache.remove(order_id);
    }

    /// Records the venue order ID of an active order the Spot client restores.
    pub(crate) fn record_restored_venue_order_id(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) {
        self.evict_map_if_full(&self.restored_venue_order_ids);
        self.restored_venue_order_ids
            .insert(client_order_id, venue_order_id);
    }

    /// Returns whether `cid` names a restored order whose venue order ID is not `order_id`.
    pub(crate) fn is_restored_at_other_venue_order(
        &self,
        cid: &ClientOrderId,
        order_id: &str,
    ) -> bool {
        self.restored_venue_order_ids
            .get(cid)
            .is_some_and(|venue_order_id| venue_order_id.as_str() != order_id)
    }

    /// Atomically inserts a trade id into the dedup set.
    ///
    /// Returns `true` when the trade was already present (i.e. it is a
    /// duplicate), `false` otherwise. When the dedup set is at capacity the
    /// oldest entry is evicted to make room, preserving the `DEDUP_CAPACITY`
    /// most recently seen trade IDs.
    pub fn check_and_insert_trade(&self, trade_id: TradeId) -> bool {
        let mut set = self.emitted_trades.lock();

        if set.contains(&trade_id) {
            return true;
        }

        Self::remember_trade(&mut set, trade_id);
        false
    }

    pub(crate) fn route_trade(
        &self,
        trade_id: TradeId,
        route: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        let mut set = self.emitted_trades.lock();
        if set.contains(&trade_id) {
            return Ok(false);
        }

        route()?;
        Self::remember_trade(&mut set, trade_id);
        Ok(true)
    }

    fn remember_trade(set: &mut IndexSet<TradeId>, trade_id: TradeId) {
        if set.len() >= DEDUP_CAPACITY {
            set.shift_remove_index(0);
        }

        set.insert(trade_id);
    }

    /// Removes all dispatch state for an order that has reached a terminal state.
    pub fn cleanup_terminal(&self, client_order_id: &ClientOrderId) {
        self.order_identities.remove(client_order_id);
        self.emitted_accepted.remove(client_order_id);
        self.emitted_triggered.remove(client_order_id);
        self.order_filled_qty.remove(client_order_id);
        self.delta_snapshots.remove(client_order_id);
        self.pending_removals.remove(client_order_id);
    }

    /// Records cumulative filled quantity for a tracked order. Used by the
    /// fill side of dispatch and by `restore_order`.
    pub fn record_filled_qty(&self, client_order_id: ClientOrderId, qty: Quantity) {
        self.order_filled_qty.insert(client_order_id, qty);
    }

    /// Returns the previously recorded cumulative filled quantity, if any.
    #[must_use]
    pub fn previous_filled_qty(&self, client_order_id: &ClientOrderId) -> Option<Quantity> {
        self.order_filled_qty.get(client_order_id).map(|r| *r)
    }

    /// Parks a terminal cancellation until the fills feed accounts its cumulative filled quantity.
    pub fn insert_pending_removal(&self, client_order_id: ClientOrderId, removal: PendingRemoval) {
        self.evict_map_if_full(&self.pending_removals);
        self.pending_removals.insert(client_order_id, removal);
    }

    /// Returns a clone of the parked removal for the order, if any.
    #[must_use]
    pub fn pending_removal(&self, client_order_id: &ClientOrderId) -> Option<PendingRemoval> {
        self.pending_removals
            .get(client_order_id)
            .map(|r| r.clone())
    }

    /// Removes the parked removal for the order, if any.
    pub fn remove_pending_removal(&self, client_order_id: &ClientOrderId) {
        self.pending_removals.remove(client_order_id);
    }

    /// Records the latest delta snapshot for a tracked order. Used by the
    /// delta side of dispatch only.
    pub fn record_delta_snapshot(&self, client_order_id: ClientOrderId, snapshot: DeltaSnapshot) {
        self.delta_snapshots.insert(client_order_id, snapshot);
    }

    /// Returns the previously recorded delta snapshot, if any.
    #[must_use]
    pub fn previous_delta_snapshot(
        &self,
        client_order_id: &ClientOrderId,
    ) -> Option<DeltaSnapshot> {
        self.delta_snapshots.get(client_order_id).map(|r| *r)
    }

    /// Returns the shape kept for an untracked spot order, if any.
    pub(crate) fn spot_order_shape(&self, order_id: &str) -> Option<SpotOrderShape> {
        self.spot_order_shapes
            .lock()
            .get(&order_id.to_string())
            .cloned()
    }

    /// Keeps the shape of an untracked spot order.
    pub(crate) fn store_spot_order_shape(&self, order_id: &str, shape: SpotOrderShape) {
        self.spot_order_shapes
            .lock()
            .insert(order_id.to_string(), shape);
    }

    /// Removes the shape kept for a spot order, if any.
    pub(crate) fn forget_spot_order_shape(&self, order_id: &str) {
        self.spot_order_shapes.lock().remove(&order_id.to_string());
    }

    /// Removes every kept spot order shape.
    pub(crate) fn forget_spot_order_shapes(&self) {
        self.spot_order_shapes.lock().clear();
    }

    /// Starts the startup read, during which tracked fills reach the engine as fill reports.
    pub(crate) fn begin_startup_read(&self) {
        self.startup_read.store(true, Ordering::Release);
    }

    /// Ends the startup read.
    pub(crate) fn end_startup_read(&self) {
        self.startup_read.store(false, Ordering::Release);
    }

    /// Returns a guard that ends the startup read when dropped.
    pub(crate) fn end_startup_read_on_drop(&self) -> StartupReadEnd<'_> {
        StartupReadEnd(self)
    }

    /// Returns whether the startup read is in progress.
    pub(crate) fn in_startup_read(&self) -> bool {
        self.startup_read.load(Ordering::Acquire)
    }

    /// Updates the tracked `quantity` for an order following a successful
    /// modify acknowledgement, leaving all other identity fields untouched.
    pub fn update_identity_quantity(&self, client_order_id: &ClientOrderId, quantity: Quantity) {
        if let Some(mut entry) = self.order_identities.get_mut(client_order_id) {
            entry.quantity = quantity;
        }
    }

    fn evict_if_full(&self, set: &DashSet<ClientOrderId>) {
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

    fn evict_map_if_full<K, V>(&self, map: &DashMap<K, V>)
    where
        K: Eq + std::hash::Hash,
    {
        if map.len() >= DEDUP_CAPACITY
            && self
                .clearing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            map.clear();
            self.clearing.store(false, Ordering::Release);
        }
    }
}

/// Resolves a shortened client order id to its full Nautilus form.
///
/// An order sent with its client order id shortened by `truncate_cl_ord_id` is
/// echoed in that form; the truncation map, populated when such an order is
/// submitted, lets the WebSocket consumer recover the original id. Falls back
/// to constructing a fresh `ClientOrderId` from the echoed string when no
/// mapping exists (the order is then treated as external by downstream lookup).
pub(crate) fn resolve_client_order_id(
    truncated: &str,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
) -> ClientOrderId {
    truncated_id_map
        .load()
        .get(truncated)
        .copied()
        .unwrap_or_else(|| ClientOrderId::new(truncated))
}

/// Synthesizes and emits an `OrderAccepted` event when one has not yet been
/// emitted for the given order.
///
/// Used before emitting non-Accepted events (Filled, Canceled, Expired,
/// Updated) so that strategies always observe the canonical
/// `Submitted -> Accepted -> ...` lifecycle even when the venue compresses
/// the acceptance and follow-up event into a single message (fast fills).
#[expect(clippy::too_many_arguments)]
pub(crate) fn ensure_accepted_emitted(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    account_id: AccountId,
    identity: &OrderIdentity,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) {
    if !state.insert_accepted(client_order_id) {
        return;
    }
    let accepted = OrderAccepted::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        venue_order_id,
        account_id,
        UUID4::new(),
        ts_event,
        ts_init,
        false,
    );
    emitter.send_order_event(OrderEventAny::Accepted(accepted));
}

/// Builds an [`OrderFilled`] event from a [`FillReport`] and tracked
/// [`OrderIdentity`].
pub(crate) fn fill_report_to_order_filled(
    report: &FillReport,
    trader_id: TraderId,
    identity: &OrderIdentity,
    quote_currency: Currency,
    client_order_id: ClientOrderId,
) -> OrderFilled {
    OrderFilled::new(
        trader_id,
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        report.venue_order_id,
        report.account_id,
        report.trade_id,
        identity.order_side,
        identity.order_type,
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
    )
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
        identifiers::{ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId},
        instruments::{CurrencyPair, Instrument, InstrumentAny},
        orders::{
            OrderTestBuilder,
            stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
        },
        types::Price,
    };
    use rstest::rstest;

    use super::*;

    const RESTORED_VENUE_ORDER_ID: &str = "ORESTO-AAAAA-AAAAAA";

    fn make_identity() -> OrderIdentity {
        OrderIdentity {
            strategy_id: StrategyId::new("EXEC_TESTER-001"),
            instrument_id: InstrumentId::from("PF_XBTUSD.KRAKEN"),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
            quantity: Quantity::from("0.0001"),
        }
    }

    #[rstest]
    fn test_register_and_lookup_identity() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("uuid-1");
        state.register_identity(cid, make_identity());

        let found = state.lookup_identity(&cid);
        assert!(found.is_some());
        let identity = found.unwrap();
        assert_eq!(identity.strategy_id.as_str(), "EXEC_TESTER-001");
        assert_eq!(identity.order_side, OrderSide::Buy);
    }

    #[rstest]
    fn test_lookup_identity_missing_returns_none() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("not-tracked");
        assert!(state.lookup_identity(&cid).is_none());
    }

    #[rstest]
    fn test_insert_accepted_dedup() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("uuid-2");
        assert!(!state.emitted_accepted.contains(&cid));
        state.insert_accepted(cid);
        assert!(state.emitted_accepted.contains(&cid));
        // Second insert is a no-op.
        state.insert_accepted(cid);
        assert!(state.emitted_accepted.contains(&cid));
    }

    #[rstest]
    fn test_insert_accepted_returns_true_on_first_insert_false_on_repeat() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("uuid-atomic");

        assert!(
            state.insert_accepted(cid),
            "first insert must report newly inserted",
        );
        assert!(
            !state.insert_accepted(cid),
            "second insert must report already present (atomic dedup)",
        );
    }

    #[rstest]
    fn test_cache_order_symbol_first_write_wins() {
        let state = WsDispatchState::new();
        state.cache_order_symbol("v-order-1", "BTC/USD");
        state.cache_order_symbol("v-order-1", "ETH/USD");

        assert_eq!(
            state.lookup_order_symbol("v-order-1").as_deref(),
            Some("BTC/USD"),
            "later writes must not overwrite the original cached symbol",
        );
    }

    #[rstest]
    fn test_cache_order_symbol_bounded_by_capacity() {
        let state = WsDispatchState::new();
        for i in 0..DEDUP_CAPACITY {
            state.cache_order_symbol(format!("v-order-{i}").as_str(), "BTC/USD");
        }
        // At capacity; the next insert triggers a `clear()` before insertion.
        state.cache_order_symbol("v-order-overflow", "BTC/USD");

        assert!(
            state.order_symbol_cache.len() <= DEDUP_CAPACITY,
            "cache must stay within DEDUP_CAPACITY after overflow",
        );
        assert_eq!(
            state.lookup_order_symbol("v-order-overflow").as_deref(),
            Some("BTC/USD"),
            "the overflow entry was inserted after eviction",
        );
    }

    #[rstest]
    fn test_check_and_insert_trade_detects_duplicates() {
        let state = WsDispatchState::new();
        let trade = TradeId::new("trade-1");
        // First insert: not a duplicate.
        assert!(!state.check_and_insert_trade(trade));
        // Second insert: duplicate.
        assert!(state.check_and_insert_trade(trade));
    }

    #[rstest]
    fn test_check_and_insert_trade_fifo_eviction_preserves_recent_ids() {
        // Verifies the dedup window slides rather than collapsing to zero at
        // the capacity threshold. Overshooting by one entry must evict only
        // the oldest (`trade-0`), leaving every other ID still deduped.
        let state = WsDispatchState::new();
        for i in 0..DEDUP_CAPACITY {
            let trade = TradeId::new(format!("trade-{i}").as_str());
            assert!(!state.check_and_insert_trade(trade));
        }
        // At capacity; the next insert evicts `trade-0`.
        let overflow = TradeId::new(format!("trade-{DEDUP_CAPACITY}").as_str());
        assert!(!state.check_and_insert_trade(overflow));

        // Inspect the dedup set directly to confirm FIFO behavior without
        // perturbing state via another `check_and_insert_trade` call.
        let set = state.emitted_trades.lock();
        assert_eq!(set.len(), DEDUP_CAPACITY);
        assert!(
            !set.contains(&TradeId::new("trade-0")),
            "oldest entry should have been evicted",
        );
        assert!(
            set.contains(&TradeId::new("trade-1")),
            "second-oldest remains"
        );
        assert!(
            set.contains(&TradeId::new(
                format!("trade-{}", DEDUP_CAPACITY - 1).as_str(),
            )),
            "most-recent pre-overflow entry remains",
        );
        assert!(
            set.contains(&overflow),
            "the overflow entry was inserted after eviction",
        );
    }

    /// Beyond capacity the shape cache evicts only its oldest entry, not every shape it holds.
    #[rstest]
    fn test_spot_order_shapes_evict_oldest_beyond_capacity() {
        let state = WsDispatchState::new();
        for i in 0..=DEDUP_CAPACITY {
            state.store_spot_order_shape(&format!("v-order-{i}"), SpotOrderShape::default());
        }

        assert!(state.spot_order_shape("v-order-0").is_none());
        assert!(state.spot_order_shape("v-order-1").is_some());
        assert!(
            state
                .spot_order_shape(&format!("v-order-{}", DEDUP_CAPACITY / 2))
                .is_some()
        );
        assert!(
            state
                .spot_order_shape(&format!("v-order-{DEDUP_CAPACITY}"))
                .is_some()
        );
    }

    #[rstest]
    fn test_cleanup_terminal_removes_state() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("uuid-3");
        state.register_identity(cid, make_identity());
        state.insert_accepted(cid);
        state.record_filled_qty(cid, Quantity::from("0.0001"));
        state.insert_pending_removal(
            cid,
            PendingRemoval {
                venue_filled: Quantity::from("0.0001"),
                reason: Some("partial_fill".to_string()),
                ts_event: UnixNanos::default(),
            },
        );

        assert!(state.lookup_identity(&cid).is_some());
        assert!(state.emitted_accepted.contains(&cid));
        assert!(state.pending_removal(&cid).is_some());

        state.cleanup_terminal(&cid);

        assert!(state.lookup_identity(&cid).is_none());
        assert!(!state.emitted_accepted.contains(&cid));
        assert!(state.previous_filled_qty(&cid).is_none());
        assert!(state.pending_removal(&cid).is_none());
    }

    fn btc_usdt() -> InstrumentAny {
        InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(InstrumentId::from("BTC/USDT.KRAKEN"))
                .raw_symbol(Symbol::new("XBTUSDT"))
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USDT())
                .price_precision(1)
                .size_precision(1)
                .price_increment(Price::from("0.1"))
                .size_increment(Quantity::from("0.1"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    /// A SELL limit of 1.0 the cache holds as submitted, then accepted as
    /// `RESTORED_VENUE_ORDER_ID` when `accepted`, then filled `filled_qty`.
    fn cached_order(accepted: bool, filled_qty: Option<&str>) -> OrderAny {
        let instrument = btc_usdt();
        let account_id = AccountId::from("KRAKEN-001");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("26599.9"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        if accepted {
            let accepted = TestOrderEventStubs::accepted(
                &order,
                account_id,
                VenueOrderId::from(RESTORED_VENUE_ORDER_ID),
            );
            order.apply(accepted).unwrap();
        }

        if let Some(filled_qty) = filled_qty {
            let fill = OrderFilledTestBuilder::new(&order, &instrument)
                .last_qty(Quantity::from(filled_qty))
                .build();
            order.apply(fill).unwrap();
        }
        order
    }

    #[rstest]
    #[case::submitted(false, None)]
    #[case::accepted(true, None)]
    #[case::partially_filled(true, Some("0.4"))]
    fn test_restore_order_seeds_context_from_cached_order(
        #[case] accepted: bool,
        #[case] filled_qty: Option<&str>,
    ) {
        let state = WsDispatchState::new();
        let order = cached_order(accepted, filled_qty);
        let cid = order.client_order_id();

        state.restore_order(&order);

        let identity = state.lookup_identity(&cid).expect("restored identity");
        assert_eq!(identity.strategy_id, order.strategy_id());
        assert_eq!(identity.instrument_id, order.instrument_id());
        assert_eq!(identity.order_side, OrderSide::Sell);
        assert_eq!(identity.order_type, OrderType::Limit);
        assert_eq!(identity.quantity, Quantity::from("1.0"));
        assert_eq!(
            state.emitted_accepted.contains(&cid),
            accepted,
            "accepted is seeded exactly when the cached order is accepted",
        );
        assert_eq!(
            state.previous_filled_qty(&cid),
            Some(Quantity::from(filled_qty.unwrap_or("0.0"))),
        );
        assert_eq!(
            state.lookup_order_client_id(RESTORED_VENUE_ORDER_ID),
            accepted.then_some(cid),
        );
        assert_eq!(
            state.lookup_order_symbol(RESTORED_VENUE_ORDER_ID),
            accepted.then(|| order.instrument_id().symbol.to_string()),
        );
        assert!(
            state.insert_triggered(cid),
            "an untriggered order is not seeded as triggered",
        );
    }

    #[rstest]
    fn test_restore_order_keeps_identity_registered_in_session() {
        let state = WsDispatchState::new();
        let order = cached_order(true, None);
        let cid = order.client_order_id();
        state.register_identity(
            cid,
            OrderIdentity {
                strategy_id: order.strategy_id(),
                instrument_id: order.instrument_id(),
                order_side: order.order_side(),
                order_type: order.order_type(),
                quantity: order.quantity(),
            },
        );
        state.update_identity_quantity(&cid, Quantity::from("0.5"));
        state.record_filled_qty(cid, Quantity::from("0.2"));

        state.restore_order(&order);

        assert_eq!(
            state.lookup_identity(&cid).unwrap().quantity,
            Quantity::from("0.5"),
        );
        assert_eq!(state.previous_filled_qty(&cid), Some(Quantity::from("0.2")));
        assert!(!state.emitted_accepted.contains(&cid));
    }

    #[rstest]
    fn test_restore_order_skips_order_this_dispatch_filled() {
        let state = WsDispatchState::new();
        let order = cached_order(true, Some("0.4"));
        let cid = order.client_order_id();
        state.insert_filled(cid);

        state.restore_order(&order);

        assert!(state.lookup_identity(&cid).is_none());
        assert!(!state.emitted_accepted.contains(&cid));
        assert!(state.previous_filled_qty(&cid).is_none());
        assert!(
            state
                .lookup_order_client_id(RESTORED_VENUE_ORDER_ID)
                .is_none()
        );
    }

    /// Only a venue order other than the one a restored order holds is told apart from it.
    #[rstest]
    #[case::own_venue_order(RESTORED_VENUE_ORDER_ID, true, false)]
    #[case::other_venue_order("ONEWVO-BBBBB-BBBBBB", true, true)]
    #[case::not_restored("ONEWVO-BBBBB-BBBBBB", false, false)]
    fn test_is_restored_at_other_venue_order(
        #[case] order_id: &str,
        #[case] restored: bool,
        #[case] expected: bool,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-20260515-120000-001-001-1");

        if restored {
            state.record_restored_venue_order_id(cid, VenueOrderId::from(RESTORED_VENUE_ORDER_ID));
        }

        assert_eq!(
            state.is_restored_at_other_venue_order(&cid, order_id),
            expected
        );
    }

    /// Kraken's report of `RESTORED_VENUE_ORDER_ID` in `status` at `quantity`.
    fn venue_report(status: OrderStatus, quantity: &str) -> OrderStatusReport {
        OrderStatusReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from("BTC/USDT.KRAKEN"),
            None,
            VenueOrderId::from(RESTORED_VENUE_ORDER_ID),
            Some(OrderSide::Sell),
            OrderType::Limit,
            TimeInForce::Gtc,
            status,
            Quantity::from(quantity),
            Quantity::from("0.0"),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
    }

    /// The startup read gives a restored order the quantity its open row states, once, unless a
    /// venue notice stated the order's quantity since the restore, also when the notice states the
    /// quantity the order was restored with, and leaves an order registered in the session alone.
    #[rstest]
    #[case::restored(true, None, Some("2.0"), Some("3.0"), "2.0")]
    #[case::changed_by_a_venue_notice(true, Some("1.5"), Some("2.0"), None, "1.5")]
    #[case::venue_notice_of_the_restored_quantity(true, Some("1.0"), Some("1.5"), None, "1.0")]
    #[case::absent_from_the_first_read(true, None, None, Some("2.0"), "1.0")]
    #[case::registered_in_session(false, None, Some("2.0"), None, "1.0")]
    fn test_align_restored_orders_takes_the_startup_read_quantity_once(
        #[case] restored: bool,
        #[case] notice: Option<&str>,
        #[case] first_read: Option<&str>,
        #[case] second_read: Option<&str>,
        #[case] expected: &str,
    ) {
        let state = WsDispatchState::new();
        let order = cached_order(true, None);
        let cid = order.client_order_id();

        if restored {
            state.restore_order(&order);
        } else {
            state.register_identity(
                cid,
                OrderIdentity {
                    strategy_id: order.strategy_id(),
                    instrument_id: order.instrument_id(),
                    order_side: order.order_side(),
                    order_type: order.order_type(),
                    quantity: order.quantity(),
                },
            );
            state.cache_order_client_id(RESTORED_VENUE_ORDER_ID, cid);
        }

        if let Some(quantity) = notice {
            state.update_identity_quantity(&cid, Quantity::from(quantity));
        }

        for read in [first_read, second_read] {
            let reports: Vec<OrderStatusReport> = read
                .map(|quantity| venue_report(OrderStatus::Accepted, quantity))
                .into_iter()
                .collect();
            state.align_restored_orders(&reports);
        }

        assert_eq!(
            state.lookup_identity(&cid).unwrap().quantity,
            Quantity::from(expected),
        );
    }

    /// A restored order the startup read reports closed leaves dispatch, also when the read holds
    /// its open row from before it closed. An order registered in the session stays.
    #[rstest]
    #[case::canceled(OrderStatus::Canceled, false, true)]
    #[case::filled(OrderStatus::Filled, false, true)]
    #[case::open_row_then_canceled(OrderStatus::Canceled, true, true)]
    #[case::registered_in_session(OrderStatus::Canceled, false, false)]
    fn test_align_restored_orders_forgets_an_order_the_startup_read_reports_closed(
        #[case] status: OrderStatus,
        #[case] open_row_first: bool,
        #[case] restored: bool,
    ) {
        let state = WsDispatchState::new();
        let order = cached_order(true, Some("0.4"));
        let cid = order.client_order_id();

        if restored {
            state.restore_order(&order);
        } else {
            state.register_identity(
                cid,
                OrderIdentity {
                    strategy_id: order.strategy_id(),
                    instrument_id: order.instrument_id(),
                    order_side: order.order_side(),
                    order_type: order.order_type(),
                    quantity: order.quantity(),
                },
            );
            state.insert_accepted(cid);
            state.record_filled_qty(cid, order.filled_qty());
            state.cache_order_client_id(RESTORED_VENUE_ORDER_ID, cid);
            state.cache_order_symbol(
                RESTORED_VENUE_ORDER_ID,
                order.instrument_id().symbol.as_str(),
            );
        }
        let mut reports = Vec::new();

        if open_row_first {
            reports.push(venue_report(OrderStatus::Accepted, "1.0"));
        }
        reports.push(venue_report(status, "1.0"));

        state.align_restored_orders(&reports);

        let kept = !restored;
        assert_eq!(state.lookup_identity(&cid).is_some(), kept);
        assert_eq!(state.emitted_accepted.contains(&cid), kept);
        assert_eq!(state.previous_filled_qty(&cid).is_some(), kept);
        assert_eq!(
            state.lookup_order_client_id(RESTORED_VENUE_ORDER_ID),
            kept.then_some(cid),
        );
        assert_eq!(
            state.lookup_order_symbol(RESTORED_VENUE_ORDER_ID).is_some(),
            kept,
        );
    }

    #[rstest]
    fn test_resolve_client_order_id_via_truncated_map() {
        let map: Arc<AtomicMap<String, ClientOrderId>> = Arc::new(AtomicMap::new());
        let full = ClientOrderId::new("full-uuid-12345");
        map.insert("trunc-id".to_string(), full);

        let resolved = resolve_client_order_id("trunc-id", &map);
        assert_eq!(resolved, full);
    }

    #[rstest]
    fn test_resolve_client_order_id_falls_back_to_input() {
        let map: Arc<AtomicMap<String, ClientOrderId>> = Arc::new(AtomicMap::new());
        let resolved = resolve_client_order_id("unknown", &map);
        assert_eq!(resolved.as_str(), "unknown");
    }
}
