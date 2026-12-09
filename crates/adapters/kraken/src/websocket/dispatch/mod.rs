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

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ahash::AHashMap;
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
    types::{Currency, Price, Quantity},
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use spot::SpotOrderShape;

use crate::common::enums::KrakenOrderType;

const DEDUP_CAPACITY: usize = 10_000;

/// A terminal open-orders removal whose fills have not all arrived yet.
///
/// The venue's cumulative filled quantity on an `is_cancel=true` order delta is parked here until
/// the order's real fills cover it, so cancellation of the remainder cannot overtake a real fill.
/// The futures client looks up a fill that never arrives and, after a bounded number of lookups,
/// hands the removal to reconciliation.
#[derive(Clone, Debug)]
pub struct PendingRemoval {
    /// Canceled status report of the removal delta, naming the order, which the futures client
    /// sends for reconciliation when its lookups do not recover the order's fills.
    pub report: OrderStatusReport,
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

/// The last prices dispatch sent the engine and whether Kraken still reports an absolute trigger.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SentPrices {
    pub(crate) price: Option<Price>,
    pub(crate) trigger_price: Option<Price>,
    trigger_price_is_absolute: bool,
}

/// A fill of an order restored at connect that dispatch sent the engine as a fill report during the
/// startup read, with the cumulative filled quantity its frame stated.
#[derive(Clone, Debug)]
pub(crate) struct StartupReadFill {
    pub(crate) report: FillReport,
    pub(crate) cum_qty: Quantity,
}

/// The client's startup read of the venue while it is open, with the latest `DEDUP_CAPACITY` fills
/// it recorded.
#[derive(Debug, Default)]
pub(crate) struct StartupRead {
    fills: VecDeque<StartupReadFill>,
}

impl StartupRead {
    /// Records a fill, evicting the oldest one at capacity.
    pub(crate) fn record(&mut self, fill: StartupReadFill) {
        if self.fills.len() >= DEDUP_CAPACITY {
            self.fills.pop_front();
        }
        self.fills.push_back(fill);
    }
}

/// What dispatch holds of the client's startup read: the read while it is open, and, per
/// instrument, the time the wallet read of the startup mass status returned, which a balance can
/// hold a trade up to.
#[derive(Debug, Default)]
pub(crate) struct StartupReadState {
    read: Option<StartupRead>,
    wallet_cutoffs: AHashMap<InstrumentId, UnixNanos>,
}

impl StartupReadState {
    /// Returns the startup read while it is open.
    pub(crate) fn open_read(&mut self) -> Option<&mut StartupRead> {
        self.read.as_mut()
    }

    /// Returns whether the startup wallet read of `instrument_id` returned at or after `ts_event`.
    pub(crate) fn wallet_read_covers(
        &self,
        instrument_id: &InstrumentId,
        ts_event: UnixNanos,
    ) -> bool {
        self.wallet_cutoffs
            .get(instrument_id)
            .is_some_and(|cutoff| ts_event <= *cutoff)
    }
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
    /// Known limitation: orders that were already open at the venue before
    /// this process connected do not receive an in-session `pending_new`.
    /// The live spot execution client asks for the open-orders snapshot when
    /// it connects only while it tracks an order, and dispatches only the
    /// entries of tracked orders from that snapshot (see `execution/spot.rs`);
    /// a subscription replayed after a reconnect always asks for it. An
    /// active order the Spot client restores with a venue order id the cache
    /// holds is seeded with its symbol (`restore_order`). For any other open
    /// order, until a reconnect restates it, a delta frame that omits
    /// `symbol` is dropped at symbol resolution and its state is recovered
    /// via REST reconciliation (`request_order_status_reports`).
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
    /// Client order IDs of the orders restored at the latest connect, until they leave dispatch.
    /// Bounded by `DEDUP_CAPACITY` as a safety net.
    restored_orders: DashSet<ClientOrderId>,
    /// Price and trigger price dispatch last sent the engine for each tracked Spot order, so an
    /// open-orders snapshot updates the engine only when it states a change. Retains the
    /// absolute trigger for sparse amendments until terminal cleanup.
    sent_prices: DashMap<ClientOrderId, SentPrices>,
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
    /// Real fills of each tracked futures order by trade ID, each with the quantity it holds: the
    /// fills this stream sent and the fills the engine holds from any other source except an
    /// inferred reconciliation fill, net of the fills the engine voided.
    ///
    /// Kept apart from `order_filled_qty`, which counts only the fills this stream sent. Not
    /// evicted: an entry lives only while its order is tracked, and `cleanup_terminal` removes it.
    real_fills: DashMap<ClientOrderId, AHashMap<TradeId, Quantity>>,
    /// Venue order ID of each futures order a frame echoing its `cli_ord_id` named while the
    /// order was tracked, so a frame without the echo applies to the order only under its own
    /// venue order ID. Outlives terminal cleanup, like `filled_orders`; beyond `DEDUP_CAPACITY`
    /// the links of untracked orders are dropped.
    linked_venue_order_ids: DashMap<ClientOrderId, VenueOrderId>,
    /// Terminal cancellations waiting for their fills, populated by the futures delta side of
    /// dispatch and resolved by the fill side, by a fill the engine applies, or by the futures
    /// client's fill recovery. Not evicted: each entry belongs to a tracked order and leaves at the
    /// latest when the recovery ends.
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
    /// The client's startup read, open from connect until the client's startup mass status takes
    /// it, or a failed mass status or a trading command, which the trader sends only after startup
    /// reconciliation, ends it. The node holds the stream's events back while it reconciles, so a
    /// tracked fill reported while the read is open reaches the engine as a fill report, and a
    /// position correction from a balance that already holds the trade leaves the position alone.
    /// A restored order's fill whose trade the startup wallet read can hold does too after the read.
    ///
    /// Dispatch holds this lock from a fill's route decision through its send and record, so the
    /// mass status takes every fill sent during the read. It takes the lock before
    /// `emitted_trades`, never after.
    startup_read: Mutex<StartupReadState>,
    /// Set from connect when the Spot client asks for the open-orders snapshot on its first
    /// executions subscription, until the stream reconnects. That snapshot dispatches only the
    /// entries of tracked orders, so any other open order stays with startup reconciliation as on a
    /// subscription without a snapshot, while a reconnect's snapshot dispatches every entry.
    connect_snapshot: AtomicBool,
    /// Kraken order type of a spot order, keyed by venue `order_id`.
    ///
    /// Reconciliation rebuilds a trailing stop as a fixed stop, so the modify guard checks the
    /// venue type. REST open-order reads and executions frames supply the type. The first type
    /// recorded for an ID survives reconnects, and a terminal frame removes it.
    /// Terminal REST reports also remove their entries.
    venue_order_types: DashMap<String, KrakenOrderType>,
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
            restored_orders: DashSet::default(),
            sent_prices: DashMap::new(),
            delta_snapshots: DashMap::new(),
            order_filled_qty: DashMap::new(),
            real_fills: DashMap::new(),
            linked_venue_order_ids: DashMap::new(),
            pending_removals: DashMap::new(),
            emitted_trades: Mutex::new(IndexSet::with_capacity(DEDUP_CAPACITY)),
            spot_order_shapes: Mutex::new(FifoCacheMap::new()),
            startup_read: Mutex::new(StartupReadState::default()),
            connect_snapshot: AtomicBool::new(false),
            venue_order_types: DashMap::new(),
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
    /// state, filled quantity and prices, and the client order ID and symbol of
    /// its venue order ID, which a sparse frame omits. The startup read forgets
    /// a restored order the venue reports closed (`align_restored_orders`).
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
        self.record_sent_prices(client_order_id, order.price(), order.trigger_price());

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
        self.evict_if_full(&self.restored_orders);
        self.restored_orders.insert(client_order_id);
    }

    /// Forgets which orders an earlier connect restored.
    pub(crate) fn forget_restored_orders(&self) {
        self.restored_orders.clear();
    }

    /// Aligns the orders restored at connect with the client's startup read of the venue: an order
    /// the read reports closed leaves dispatch, since one that closed while the node was down gets
    /// no terminal frame.
    ///
    /// An open order keeps the terms the stream states: the open-orders snapshot asked for at
    /// connect restates them in stream order, which a read racing the stream cannot.
    pub(crate) fn align_restored_orders(&self, reports: &[OrderStatusReport]) {
        for report in reports.iter().filter(|r| r.order_status.is_closed()) {
            let Some(cid) = self
                .lookup_order_client_id(report.venue_order_id.as_str())
                .filter(|cid| self.restored_orders.contains(cid))
            else {
                continue;
            };
            self.cleanup_terminal(&cid);
            self.forget_order_symbol(report.venue_order_id.as_str());
            self.forget_order_client_id(report.venue_order_id.as_str());
        }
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

    pub(crate) fn cache_submitted_order(
        &self,
        venue_order_id: VenueOrderId,
        client_order_id: ClientOrderId,
    ) {
        // Hold the identity through publication so terminal dispatch cannot remove it and
        // evict the venue ID before the REST task inserts the binding
        if let Some(_identity) = self.order_identities.get(&client_order_id) {
            self.cache_order_client_id(venue_order_id.as_str(), client_order_id);
        }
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

    /// Records the Kraken order type of a venue `order_id` if not already present.
    pub(crate) fn record_venue_order_type(&self, order_id: &str, order_type: KrakenOrderType) {
        self.venue_order_types
            .entry(order_id.to_string())
            .or_insert(order_type);
    }

    /// Records types from the open-order rows and forgets those with terminal REST evidence.
    pub(crate) fn record_order_report_types(
        &self,
        open_order_types: &[(VenueOrderId, KrakenOrderType)],
        reports: &[OrderStatusReport],
    ) {
        for (venue_order_id, order_type) in open_order_types {
            self.record_venue_order_type(venue_order_id.as_str(), *order_type);
        }

        for report in reports
            .iter()
            .filter(|report| report.order_status.is_closed())
        {
            self.forget_venue_order_type(report.venue_order_id.as_str());
        }
    }

    /// Returns the Kraken order type recorded for a venue `order_id`, if any.
    #[must_use]
    pub(crate) fn venue_order_type(&self, order_id: &str) -> Option<KrakenOrderType> {
        self.venue_order_types.get(order_id).map(|r| *r)
    }

    /// Removes the Kraken order type recorded for a venue `order_id`. Called when the order
    /// reaches a terminal state on the executions stream.
    pub(crate) fn forget_venue_order_type(&self, order_id: &str) {
        self.venue_order_types.remove(order_id);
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
        self.real_fills.remove(client_order_id);
        self.delta_snapshots.remove(client_order_id);
        self.pending_removals.remove(client_order_id);
        self.restored_orders.remove(client_order_id);
        self.sent_prices.remove(client_order_id);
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

    /// Records a fill this stream sent for a tracked order, unless the engine already reported the
    /// quantity the trade holds.
    pub fn record_sent_fill(
        &self,
        client_order_id: ClientOrderId,
        trade_id: TradeId,
        qty: Quantity,
    ) {
        self.real_fills
            .entry(client_order_id)
            .or_default()
            .entry(trade_id)
            .or_insert(qty);
        self.forget_if_untracked(&self.real_fills, &client_order_id);
    }

    /// Records the real fills the engine holds for a tracked order, each with the quantity it
    /// holds after the engine's voids.
    pub fn record_held_fills(&self, client_order_id: ClientOrderId, fills: &[(TradeId, Quantity)]) {
        if !self.order_identities.contains_key(&client_order_id) {
            return;
        }

        self.real_fills
            .entry(client_order_id)
            .or_default()
            .extend(fills.iter().copied());
        self.forget_if_untracked(&self.real_fills, &client_order_id);
    }

    /// Returns the quantity the order's real fills hold, if it has any.
    #[must_use]
    pub fn real_filled_qty(&self, client_order_id: &ClientOrderId) -> Option<Quantity> {
        self.real_fills
            .get(client_order_id)
            .and_then(|fills| fills.values().copied().reduce(|total, qty| total + qty))
    }

    /// Links a tracked futures order to the venue order ID a frame echoing its `cli_ord_id` names.
    pub fn link_venue_order_id(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) {
        if self.linked_venue_order_ids.get(&client_order_id).as_deref() == Some(&venue_order_id) {
            return;
        }

        if self.linked_venue_order_ids.len() >= DEDUP_CAPACITY
            && self
                .clearing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            self.linked_venue_order_ids
                .retain(|cid, _| self.order_identities.contains_key(cid));
            self.clearing.store(false, Ordering::Release);
        }

        self.linked_venue_order_ids
            .insert(client_order_id, venue_order_id);
    }

    /// Returns whether a frame echoing the order's `cli_ord_id` last linked it to `order_id`.
    #[must_use]
    pub fn is_linked_to(&self, client_order_id: &ClientOrderId, order_id: &str) -> bool {
        self.linked_venue_order_ids
            .get(client_order_id)
            .is_some_and(|venue_order_id| venue_order_id.as_str() == order_id)
    }

    /// Parks a terminal cancellation until the order's real fills cover its cumulative filled
    /// quantity, returning whether the order had none parked.
    pub fn insert_pending_removal(
        &self,
        client_order_id: ClientOrderId,
        removal: PendingRemoval,
    ) -> bool {
        let parked = self
            .pending_removals
            .insert(client_order_id, removal)
            .is_none();
        self.forget_if_untracked(&self.pending_removals, &client_order_id);
        parked
    }

    /// Returns the client order IDs of the parked removals.
    #[must_use]
    pub fn parked_removal_ids(&self) -> Vec<ClientOrderId> {
        self.pending_removals.iter().map(|r| *r.key()).collect()
    }

    /// Takes the order's parked removal, covered or not.
    pub fn take_pending_removal(&self, client_order_id: &ClientOrderId) -> Option<PendingRemoval> {
        self.pending_removals
            .remove(client_order_id)
            .map(|(_, removal)| removal)
    }

    /// Returns a clone of the parked removal for the order, if any.
    #[must_use]
    pub fn pending_removal(&self, client_order_id: &ClientOrderId) -> Option<PendingRemoval> {
        self.pending_removals
            .get(client_order_id)
            .map(|r| r.clone())
    }

    /// Takes the order's parked removal when its real fills cover the removal's cumulative filled
    /// quantity.
    ///
    /// The fills feed and the engine's applied fills release removals from different threads, so
    /// only the caller that takes the removal closes the order.
    pub fn take_covered_removal(&self, client_order_id: &ClientOrderId) -> Option<PendingRemoval> {
        self.pending_removals
            .remove_if(client_order_id, |_, removal| {
                self.real_filled_qty(client_order_id)
                    .is_some_and(|filled| filled >= removal.venue_filled)
            })
            .map(|(_, removal)| removal)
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

    /// Starts the startup read, during which tracked fills, amendments and triggers reach the
    /// engine as reports, and forgets the wallet cutoffs of an earlier one.
    pub(crate) fn begin_startup_read(&self) {
        let mut startup = self.startup_read.lock();
        startup.read = Some(StartupRead::default());
        startup.wallet_cutoffs.clear();
    }

    /// Ends the startup read, discarding the fills it recorded.
    pub(crate) fn end_startup_read(&self) {
        self.startup_read.lock().read = None;
    }

    /// Returns a guard that ends the startup read when dropped.
    pub(crate) fn end_startup_read_on_drop(&self) -> StartupReadEnd<'_> {
        StartupReadEnd(self)
    }

    /// Returns whether the startup read is in progress.
    pub(crate) fn in_startup_read(&self) -> bool {
        self.startup_read.lock().read.is_some()
    }

    /// Ends the startup read and returns the fills it recorded, publishing in the same step the
    /// time the startup wallet read of each instrument returned. A read already ended returns no
    /// fills and publishes nothing.
    pub(crate) fn take_startup_read(
        &self,
        wallet_cutoffs: AHashMap<InstrumentId, UnixNanos>,
    ) -> Vec<StartupReadFill> {
        let mut startup = self.startup_read.lock();
        let Some(read) = startup.read.take() else {
            return Vec::new();
        };
        startup.wallet_cutoffs = wallet_cutoffs;
        read.fills.into()
    }

    /// Runs `f` with the startup read locked.
    pub(crate) fn with_startup_read<R>(&self, f: impl FnOnce(&mut StartupReadState) -> R) -> R {
        f(&mut self.startup_read.lock())
    }

    /// Returns whether the latest connect restored the order and dispatch still tracks it.
    pub(crate) fn is_restored(&self, client_order_id: &ClientOrderId) -> bool {
        self.restored_orders.contains(client_order_id)
    }

    /// Sets whether a snapshot on the executions stream is the one asked for at connect.
    pub(crate) fn set_connect_snapshot(&self, requested: bool) {
        self.connect_snapshot.store(requested, Ordering::Release);
    }

    /// Returns whether a snapshot on the executions stream is the one asked for at connect.
    pub(crate) fn is_connect_snapshot(&self) -> bool {
        self.connect_snapshot.load(Ordering::Acquire)
    }

    /// Records the price and trigger price dispatch sent the engine for an order, keeping a term the
    /// call leaves `None`.
    pub(crate) fn record_sent_prices(
        &self,
        client_order_id: ClientOrderId,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) {
        let mut sent = self.sent_prices.entry(client_order_id).or_default();
        sent.price = price.or(sent.price);
        if let Some(trigger_price) = trigger_price {
            sent.trigger_price = Some(trigger_price);
            sent.trigger_price_is_absolute = true;
        }
    }

    /// Records Kraken's trigger price units while retaining the last price sent to the engine.
    pub(crate) fn record_trigger_price_type(&self, client_order_id: ClientOrderId, absolute: bool) {
        if let Some(mut sent) = self.sent_prices.get_mut(&client_order_id) {
            sent.trigger_price_is_absolute = absolute && sent.trigger_price.is_some();
        }
    }

    /// Returns the price and trigger price dispatch last sent the engine for an order, if recorded.
    pub(crate) fn sent_prices(&self, client_order_id: &ClientOrderId) -> Option<SentPrices> {
        self.sent_prices.get(client_order_id).map(|r| *r)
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

    /// Drops the order's entry from `map` when the order left dispatch while the caller recorded
    /// it, as `cleanup_terminal` on another thread can.
    fn forget_if_untracked<V>(
        &self,
        map: &DashMap<ClientOrderId, V>,
        client_order_id: &ClientOrderId,
    ) {
        if !self.order_identities.contains_key(client_order_id) {
            map.remove(client_order_id);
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

/// Resolves an echoed client order id to its full Nautilus form, or `None` when the echo names
/// no order.
///
/// An order sent with its client order id shortened by `truncate_cl_ord_id` is
/// echoed in that form; the truncation map, populated when such an order is
/// submitted, lets the WebSocket consumer recover the original id. An unmapped
/// echo becomes a fresh `ClientOrderId` (the order is then treated as external
/// by downstream lookup). Another tool on the account may echo an empty, blank
/// or non-ASCII id, which names no order.
pub(crate) fn resolve_client_order_id(
    truncated: &str,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
) -> Option<ClientOrderId> {
    if let Some(client_order_id) = truncated_id_map.load().get(truncated).copied() {
        return Some(client_order_id);
    }

    if truncated.is_empty() {
        return None;
    }

    ClientOrderId::new_checked(truncated)
        .inspect_err(|e| log::warn!("Ignoring invalid echoed client order id {truncated:?}: {e}"))
        .ok()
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
        enums::{LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce},
        identifiers::{ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId},
        instruments::{CurrencyPair, Instrument, InstrumentAny},
        orders::{
            OrderTestBuilder,
            stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
        },
        types::{Money, Price},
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
    #[case::still_tracked(false, Some(ClientOrderId::new("spot-submitted")))]
    #[case::terminal(true, None)]
    fn test_cache_submitted_order_only_while_tracked(
        #[case] terminal: bool,
        #[case] expected: Option<ClientOrderId>,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("spot-submitted");
        let vid = VenueOrderId::new("S-SUBMIT");
        state.register_identity(cid, make_identity());
        if terminal {
            state.cleanup_terminal(&cid);
        }

        state.cache_submitted_order(vid, cid);

        assert_eq!(state.lookup_order_client_id(vid.as_str()), expected);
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

    /// The startup read keeps the latest `DEDUP_CAPACITY` fills it records, evicting the oldest, as
    /// nothing takes them while startup reconciliation is off.
    #[rstest]
    fn test_startup_read_keeps_the_latest_fills_within_capacity() {
        let state = WsDispatchState::new();
        let fill = FillReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from("BTC/USDT.KRAKEN"),
            VenueOrderId::from(RESTORED_VENUE_ORDER_ID),
            TradeId::new("T-0"),
            OrderSide::Sell,
            Quantity::from("0.1"),
            Price::from("26599.9"),
            Money::from("0.01 USDT"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );
        state.begin_startup_read();

        state.with_startup_read(|startup| {
            let read = startup.open_read().unwrap();

            for i in 0..=DEDUP_CAPACITY {
                read.record(StartupReadFill {
                    report: FillReport {
                        trade_id: TradeId::new(format!("T-{i}").as_str()),
                        ..fill.clone()
                    },
                    cum_qty: Quantity::from("0.1"),
                });
            }
        });

        let trade_ids: Vec<TradeId> = state
            .take_startup_read(AHashMap::new())
            .iter()
            .map(|fill| fill.report.trade_id)
            .collect();
        assert_eq!(trade_ids.len(), DEDUP_CAPACITY);
        assert_eq!(trade_ids.first(), Some(&TradeId::new("T-1")));
        assert_eq!(
            trade_ids.last(),
            Some(&TradeId::new(format!("T-{DEDUP_CAPACITY}").as_str())),
        );
    }

    #[rstest]
    fn test_cleanup_terminal_removes_state() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("uuid-3");
        state.register_identity(cid, make_identity());
        state.insert_accepted(cid);
        state.record_filled_qty(cid, Quantity::from("0.0001"));
        state.record_sent_fill(cid, TradeId::new("T-1"), Quantity::from("0.0001"));
        state.link_venue_order_id(cid, VenueOrderId::new("V-1"));
        state.insert_pending_removal(cid, removal("V-1", "0.0002"));

        assert!(state.lookup_identity(&cid).is_some());
        assert!(state.emitted_accepted.contains(&cid));
        assert!(state.real_filled_qty(&cid).is_some());
        assert!(state.pending_removal(&cid).is_some());

        state.cleanup_terminal(&cid);

        assert!(state.lookup_identity(&cid).is_none());
        assert!(!state.emitted_accepted.contains(&cid));
        assert!(state.previous_filled_qty(&cid).is_none());
        assert!(state.real_filled_qty(&cid).is_none());
        assert!(state.pending_removal(&cid).is_none());
        assert!(state.is_linked_to(&cid, "V-1"));
    }

    /// An order's real fills hold one quantity per trade: the engine's quantity for a trade
    /// replaces the one this stream sent, as when the engine voids the fill, and a fill sent for a
    /// trade the engine already reported keeps the engine's quantity.
    #[rstest]
    fn test_real_fills_hold_the_engine_quantity_of_each_trade() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("uuid-real");
        state.register_identity(cid, make_identity());

        state.record_sent_fill(cid, TradeId::new("T-1"), Quantity::from("0.0002"));
        state.record_held_fills(
            cid,
            &[
                (TradeId::new("T-1"), Quantity::from("0.0002")),
                (TradeId::new("T-2"), Quantity::from("0.0001")),
            ],
        );
        assert_eq!(state.real_filled_qty(&cid), Some(Quantity::from("0.0003")));

        state.record_held_fills(cid, &[(TradeId::new("T-1"), Quantity::from("0.0000"))]);
        state.record_sent_fill(cid, TradeId::new("T-1"), Quantity::from("0.0002"));
        assert_eq!(state.real_filled_qty(&cid), Some(Quantity::from("0.0001")));
    }

    /// Real fills and a parked removal are recorded only for a tracked order.
    #[rstest]
    fn test_untracked_order_records_no_real_fills_or_removal() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("uuid-untracked");

        state.record_sent_fill(cid, TradeId::new("T-1"), Quantity::from("0.0001"));
        state.record_held_fills(cid, &[(TradeId::new("T-2"), Quantity::from("0.0001"))]);
        state.insert_pending_removal(cid, removal("V-1", "0.0002"));

        assert!(state.real_filled_qty(&cid).is_none());
        assert!(state.pending_removal(&cid).is_none());
    }

    /// A tracked order keeps its real fills and its parked removal however many other tracked
    /// orders hold them.
    #[rstest]
    fn test_tracked_order_keeps_real_fills_and_removal_beyond_capacity() {
        let state = WsDispatchState::new();
        let first = ClientOrderId::new("uuid-0");

        for i in 0..=DEDUP_CAPACITY {
            let cid = ClientOrderId::new(format!("uuid-{i}").as_str());
            state.register_identity(cid, make_identity());
            state.record_sent_fill(cid, TradeId::new("T-1"), Quantity::from("0.0001"));
            state.insert_pending_removal(cid, removal("V-1", "0.0002"));
        }

        assert_eq!(
            state.real_filled_qty(&first),
            Some(Quantity::from("0.0001"))
        );
        assert!(state.pending_removal(&first).is_some());
    }

    /// Beyond capacity a link outlives only while its order is tracked.
    #[rstest]
    fn test_tracked_order_keeps_its_link_beyond_capacity() {
        let state = WsDispatchState::new();
        let tracked = ClientOrderId::new("uuid-tracked");
        state.register_identity(tracked, make_identity());
        state.link_venue_order_id(tracked, VenueOrderId::new("V-tracked"));

        for i in 0..DEDUP_CAPACITY {
            let cid = ClientOrderId::new(format!("uuid-{i}").as_str());
            state.link_venue_order_id(cid, VenueOrderId::new(format!("V-{i}").as_str()));
        }

        assert!(state.is_linked_to(&tracked, "V-tracked"));
        assert!(!state.is_linked_to(&ClientOrderId::new("uuid-0"), "V-0"));
    }

    /// An order is linked only to the venue order ID the latest echoing frame named.
    #[rstest]
    fn test_link_venue_order_id_keeps_the_latest_link() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("uuid-linked");

        assert!(!state.is_linked_to(&cid, "V-1"));

        state.link_venue_order_id(cid, VenueOrderId::new("V-1"));
        assert!(state.is_linked_to(&cid, "V-1"));

        state.link_venue_order_id(cid, VenueOrderId::new("V-2"));
        assert!(!state.is_linked_to(&cid, "V-1"));
        assert!(state.is_linked_to(&cid, "V-2"));
    }

    /// A parked removal is taken only once the order's real fills cover the venue's cumulative
    /// filled quantity, and only once.
    #[rstest]
    #[case::below("0.0003", false)]
    #[case::equal("0.0004", true)]
    #[case::above("0.0005", true)]
    fn test_take_covered_removal_takes_only_a_covered_removal(
        #[case] filled: &str,
        #[case] taken: bool,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("uuid-covered");
        state.register_identity(cid, make_identity());
        state.insert_pending_removal(cid, removal("V-1", "0.0004"));
        state.record_held_fills(cid, &[(TradeId::new("T-1"), Quantity::from(filled))]);

        let first = state.take_covered_removal(&cid);
        let second = state.take_covered_removal(&cid);

        assert_eq!(first.is_some(), taken);
        assert!(second.is_none());
        assert_eq!(state.pending_removal(&cid).is_some(), !taken);
    }

    fn removal(venue_order_id: &str, venue_filled: &str) -> PendingRemoval {
        let identity = make_identity();
        let report = OrderStatusReport::new(
            AccountId::new("KRAKEN-001"),
            identity.instrument_id,
            None,
            VenueOrderId::new(venue_order_id),
            Some(identity.order_side),
            identity.order_type,
            TimeInForce::Gtc,
            OrderStatus::Canceled,
            identity.quantity,
            Quantity::from(venue_filled),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );
        PendingRemoval {
            report,
            venue_filled: Quantity::from(venue_filled),
            reason: Some("cancelled_by_user".to_string()),
            ts_event: UnixNanos::default(),
        }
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
        assert_eq!(
            state.sent_prices(&cid),
            Some(SentPrices {
                price: Some(Price::from("26599.9")),
                trigger_price: None,
                trigger_price_is_absolute: false,
            }),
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

    /// The startup read leaves the quantity of an order it reports open to the stream, which states
    /// it in stream order: a restored order keeps the quantity it was restored with or the latest a
    /// venue notice stated, also when the notice states the quantity the order was restored with,
    /// and stays in dispatch, as does an order registered in the session.
    #[rstest]
    #[case::restored(true, None, "1.0")]
    #[case::changed_by_a_venue_notice(true, Some("1.5"), "1.5")]
    #[case::venue_notice_of_the_restored_quantity(true, Some("1.0"), "1.0")]
    #[case::registered_in_session(false, None, "1.0")]
    fn test_align_restored_orders_leaves_an_open_order_quantity_to_the_stream(
        #[case] restored: bool,
        #[case] notice: Option<&str>,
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

        for read in ["2.0", "1.5"] {
            state.align_restored_orders(&[venue_report(OrderStatus::Accepted, read)]);
        }

        assert_eq!(
            state
                .lookup_identity(&cid)
                .map(|identity| identity.quantity),
            Some(Quantity::from(expected)),
        );
        assert_eq!(
            state.lookup_order_client_id(RESTORED_VENUE_ORDER_ID),
            Some(cid)
        );
    }

    /// How dispatch came to track an order.
    #[derive(Clone, Copy, Debug)]
    enum Tracking {
        /// Restored at the latest connect.
        Restored,
        /// Restored at an earlier connect and still tracked at the latest, which restores nothing
        /// for it.
        RestoredAtAnEarlierConnect,
        /// Registered in the session.
        InSession,
    }

    /// An order restored at the latest connect that the startup read reports closed leaves
    /// dispatch, also when the read holds its open row from before it closed. An order registered
    /// in the session or restored at an earlier connect stays.
    #[rstest]
    #[case::canceled(OrderStatus::Canceled, false, Tracking::Restored)]
    #[case::filled(OrderStatus::Filled, false, Tracking::Restored)]
    #[case::open_row_then_canceled(OrderStatus::Canceled, true, Tracking::Restored)]
    #[case::restored_at_an_earlier_connect(
        OrderStatus::Canceled,
        false,
        Tracking::RestoredAtAnEarlierConnect
    )]
    #[case::registered_in_session(OrderStatus::Canceled, false, Tracking::InSession)]
    fn test_align_restored_orders_forgets_an_order_the_startup_read_reports_closed(
        #[case] status: OrderStatus,
        #[case] open_row_first: bool,
        #[case] tracking: Tracking,
    ) {
        let state = WsDispatchState::new();
        let order = cached_order(true, Some("0.4"));
        let cid = order.client_order_id();

        if matches!(tracking, Tracking::InSession) {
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
        } else {
            state.restore_order(&order);
        }

        if matches!(tracking, Tracking::RestoredAtAnEarlierConnect) {
            state.forget_restored_orders();
            state.restore_order(&order);
        }
        let mut reports = Vec::new();

        if open_row_first {
            reports.push(venue_report(OrderStatus::Accepted, "1.0"));
        }
        reports.push(venue_report(status, "1.0"));

        state.align_restored_orders(&reports);

        let kept = !matches!(tracking, Tracking::Restored);
        assert_eq!(state.lookup_identity(&cid).is_some(), kept);
        assert_eq!(state.emitted_accepted.contains(&cid), kept);
        assert_eq!(state.previous_filled_qty(&cid).is_some(), kept);
        assert_eq!(
            state.sent_prices(&cid).is_some(),
            !matches!(tracking, Tracking::Restored | Tracking::InSession),
        );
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
    fn test_sent_prices_retain_active_trigger_evidence_until_terminal_cleanup() {
        let state = WsDispatchState::new();
        let stop_id = ClientOrderId::from("O-FIXED");
        let trigger = Price::from("48000");
        state.record_sent_prices(stop_id, None, Some(trigger));
        for index in 0..DEDUP_CAPACITY {
            state.record_sent_prices(ClientOrderId::new(format!("O-{index}")), None, None);
        }

        let active_trigger = state
            .sent_prices(&stop_id)
            .and_then(|sent| sent.trigger_price);
        state.cleanup_terminal(&stop_id);

        assert_eq!(active_trigger, Some(trigger));
        assert_eq!(state.sent_prices(&stop_id), None);
    }

    #[rstest]
    fn test_venue_order_types_retain_active_orders_until_terminal_evidence() {
        let state = WsDispatchState::new();
        state.record_venue_order_type("O-FIXED", KrakenOrderType::StopLoss);
        for index in 0..DEDUP_CAPACITY {
            state.record_venue_order_type(&format!("O-{index}"), KrakenOrderType::Limit);
        }

        let active = state.venue_order_type("O-FIXED");
        let mut terminal = venue_report(OrderStatus::Canceled, "1.0");
        terminal.venue_order_id = VenueOrderId::from("O-FIXED");
        state.record_order_report_types(&[], &[terminal]);

        assert_eq!(active, Some(KrakenOrderType::StopLoss));
        assert_eq!(state.venue_order_type("O-FIXED"), None);
        assert_eq!(state.venue_order_type("O-0"), Some(KrakenOrderType::Limit));
    }

    #[rstest]
    fn test_resolve_client_order_id_via_truncated_map() {
        let map: Arc<AtomicMap<String, ClientOrderId>> = Arc::new(AtomicMap::new());
        let full = ClientOrderId::new("full-uuid-12345");
        map.insert("trunc-id".to_string(), full);

        let resolved = resolve_client_order_id("trunc-id", &map);
        assert_eq!(resolved, Some(full));
    }

    #[rstest]
    fn test_resolve_client_order_id_falls_back_to_input() {
        let map: Arc<AtomicMap<String, ClientOrderId>> = Arc::new(AtomicMap::new());
        let resolved = resolve_client_order_id("unknown", &map);
        assert_eq!(resolved, Some(ClientOrderId::new("unknown")));
    }

    /// An unmapped echo that is not a valid client order id names no order instead of failing.
    #[rstest]
    #[case::empty("")]
    #[case::blank("   ")]
    #[case::non_ascii("ordre-\u{e9}t\u{e9}")]
    fn test_resolve_client_order_id_returns_none_for_invalid_echo(#[case] echoed: &str) {
        let map: Arc<AtomicMap<String, ClientOrderId>> = Arc::new(AtomicMap::new());
        assert_eq!(resolve_client_order_id(echoed, &map), None);
    }
}
