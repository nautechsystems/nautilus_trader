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
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use ahash::AHashMap;
use dashmap::{DashMap, DashSet, mapref::entry::Entry};
use indexmap::IndexSet;
use nautilus_common::cache::fifo::FifoCacheMap;
use nautilus_core::{AtomicMap, UUID4, UnixNanos};
use nautilus_live::ExecutionEventEmitter;
use nautilus_model::{
    enums::{OrderSide, OrderStatus, OrderType},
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

use crate::{
    common::{enums::KrakenOrderType, parse::truncate_cl_ord_id},
    websocket::spot_v2::messages::KrakenWsExecutionData,
};

const DEDUP_CAPACITY: usize = 10_000;

#[derive(Debug)]
enum DeferredSpotExecution {
    Close(Box<KrakenWsExecutionData>),
    Ambiguous(VecDeque<KrakenWsExecutionData>),
}

type DeferredSpotExecutions = FifoCacheMap<String, DeferredSpotExecution, DEDUP_CAPACITY>;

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
    pub venue_order_id: Option<VenueOrderId>,
    pub qty: Quantity,
    pub filled: Quantity,
    pub limit_price: Option<Decimal>,
    pub stop_price: Option<Decimal>,
}

impl DeltaSnapshot {
    pub(crate) fn new(
        venue_order_id: VenueOrderId,
        qty: Quantity,
        filled: Quantity,
        limit_price: Option<Decimal>,
        stop_price: Option<Decimal>,
    ) -> Self {
        Self {
            venue_order_id: Some(venue_order_id),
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

/// Ownership of an order observed on the Spot executions stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpotOrderOwner {
    /// An order submitted by this client.
    Local(ClientOrderId),
    /// An order managed by another client.
    External,
}

impl SpotOrderOwner {
    fn client_order_id(self) -> Option<ClientOrderId> {
        match self {
            Self::Local(id) => Some(id),
            Self::External => None,
        }
    }
}

/// How a queried REST report's local client order ID was resolved before HTTP reads completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueriedOrderOwner {
    /// No local client order ID (external or unowned).
    External,
    /// Authoritatively linked to this venue order ID in cache or dispatch before the query.
    Known(ClientOrderId),
    /// Inferred from `cl_ord_id` matching against a pending submission snapshot.
    Inferred {
        client_order_id: ClientOrderId,
        pending_generation: Option<u64>,
    },
}

impl QueriedOrderOwner {
    pub(crate) fn client_order_id(self) -> Option<ClientOrderId> {
        match self {
            Self::External => None,
            Self::Known(cid)
            | Self::Inferred {
                client_order_id: cid,
                ..
            } => Some(cid),
        }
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
    /// Client order IDs of tracked orders for which an `OrderAccepted` event
    /// has been emitted, including restored orders the cache holds as accepted.
    ///
    /// Not bounded, since an accepted order's amendments dispatch as updates
    /// only while it is marked. `cleanup_terminal` removes the order's entry.
    pub emitted_accepted: DashSet<ClientOrderId>,
    /// Client order IDs of tracked orders for which an `OrderTriggered` event
    /// has been emitted, including restored orders the cache holds as
    /// triggered. Held as long as `emitted_accepted`.
    emitted_triggered: DashSet<ClientOrderId>,
    /// Client order IDs that have reached the filled terminal state.
    pub filled_orders: DashSet<ClientOrderId>,
    /// Client order IDs rejected before reaching the venue, bounded as a safety net.
    rejected_orders: DashSet<ClientOrderId>,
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
    /// Populated when a Spot frame's `cl_ord_id` names a pending submission,
    /// by the REST reply to a submission, by `query_order` or startup mass
    /// status recovering an open order, and for a restored order whose venue
    /// order id the cache holds (keyed by venue `order_id`). Consulted before a
    /// frame's `cl_ord_id`, so a venue order keeps the client order ID it is
    /// bound to. Mirrors the `venue_client_map` used by the futures dispatch
    /// path.
    ///
    /// Moved to the record of closed orders when the stream reports the order
    /// closed, `query_order` retires a closed order, or the startup read
    /// reports a restored order closed. Not bounded, since an open order's
    /// frames that omit `cl_ord_id` resolve only through it. An external order
    /// has an entry with no local client order ID.
    pub order_client_id_cache: DashMap<String, SpotOrderOwner>,
    /// Client order IDs of the orders this client submitted or restored whose venue order ID is not
    /// yet known, the only orders a Spot frame's `cl_ord_id` can name. Maps each ID to a monotonic
    /// submission generation so an in-flight `query_order` cannot claim a replacement submission.
    /// Removed when a venue order is bound to the ID or the order reaches a terminal state, and
    /// otherwise kept, since a submission whose outcome is unknown can still be acknowledged.
    pending_submissions: DashMap<ClientOrderId, u64>,
    next_pending_submission_generation: AtomicU64,
    /// Venue IDs of the latest `DEDUP_CAPACITY` closed Spot orders, including external orders.
    closed_orders: Mutex<FifoCacheMap<String, SpotOrderOwner, DEDUP_CAPACITY>>,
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
    /// Spot close frames without a symbol and executions of orders with ambiguous echoes, kept
    /// until an acknowledgment or `query_order` binds the venue order ID.
    ///
    /// Spot dispatch holds this lock through each frame, and REST replies or `query_order` hold it
    /// while linking or retiring an order and replaying deferred frames, so each frame either
    /// resolves through the link or is kept for it.
    deferred_spot_executions: Mutex<DeferredSpotExecutions>,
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
            rejected_orders: DashSet::default(),
            order_symbol_cache: DashMap::new(),
            order_client_id_cache: DashMap::new(),
            pending_submissions: DashMap::new(),
            next_pending_submission_generation: AtomicU64::new(1),
            closed_orders: Mutex::new(FifoCacheMap::new()),
            restored_orders: DashSet::default(),
            sent_prices: DashMap::new(),
            delta_snapshots: DashMap::new(),
            order_filled_qty: DashMap::new(),
            pending_removals: DashMap::new(),
            emitted_trades: Mutex::new(IndexSet::with_capacity(DEDUP_CAPACITY)),
            spot_order_shapes: Mutex::new(FifoCacheMap::new()),
            deferred_spot_executions: Mutex::new(FifoCacheMap::new()),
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

    /// Registers an order identity and its pending submission. Called by the
    /// execution client at order submission time, before any WebSocket events
    /// for the order can arrive.
    pub fn register_identity(&self, client_order_id: ClientOrderId, identity: OrderIdentity) {
        self.delta_snapshots.remove(&client_order_id);
        self.record_pending_submission(client_order_id);
        self.order_identities.insert(client_order_id, identity);
    }

    /// Restores the dispatch context of an active cached order, so its stream
    /// updates dispatch as a tracked order: its identity, accepted and triggered
    /// state, filled quantity and prices, and the client order ID and symbol of
    /// its venue order ID, which a sparse frame omits, or without one a pending
    /// submission. The startup read forgets a restored order the venue reports
    /// closed (`align_restored_orders`).
    ///
    /// Leaves an identity already registered in this session in place, and
    /// skips an order this dispatch has already filled.
    pub(crate) fn restore_order(&self, order: &OrderAny) {
        let client_order_id = order.client_order_id();
        if self.filled_orders.contains(&client_order_id)
            || self.rejected_orders.contains(&client_order_id)
        {
            return;
        }

        if let Some(venue_order_id) = order.venue_order_id() {
            if self.lookup_closed_order(venue_order_id.as_str()).is_some() {
                return;
            }
        } else if !self.is_pending_submission(&client_order_id)
            && !self.has_open_order_for_client(client_order_id)
            && self.has_closed_order_for_client(client_order_id)
        {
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
        self.seed_emitted_trades(order.trade_ids());
        self.record_sent_prices(client_order_id, order.price(), order.trigger_price());
        if let Some(venue_order_id) = order.venue_order_id() {
            self.cache_order_client_id(venue_order_id.as_str(), client_order_id);
            if self.lookup_order_client_id(venue_order_id.as_str()) == Some(client_order_id) {
                self.pending_submissions.remove(&client_order_id);
            }
            self.cache_order_symbol(
                venue_order_id.as_str(),
                order.instrument_id().symbol.as_str(),
            );
        } else if !self.has_open_order_for_client(client_order_id)
            && !self.is_pending_submission(&client_order_id)
        {
            self.record_pending_submission(client_order_id);
        }

        entry.insert(OrderIdentity {
            strategy_id: order.strategy_id(),
            instrument_id: order.instrument_id(),
            order_side: order.order_side(),
            order_type: order.order_type(),
            quantity: order.quantity(),
        });

        self.mark_restored_order(client_order_id);
    }

    /// Restores the dispatch routing of an active untracked (quote-quantity) cached order.
    ///
    /// Skips orders already filled, rejected, or closed in this session, and preserves existing
    /// venue bindings or pending submissions.
    pub(crate) fn restore_untracked_order(&self, order: &OrderAny) {
        let client_order_id = order.client_order_id();
        if self.filled_orders.contains(&client_order_id)
            || self.rejected_orders.contains(&client_order_id)
        {
            return;
        }

        if let Some(venue_order_id) = order.venue_order_id() {
            if self.lookup_closed_order(venue_order_id.as_str()).is_some() {
                return;
            }

            self.seed_emitted_trades(order.trade_ids());
            self.cache_order_client_id(venue_order_id.as_str(), client_order_id);
            if self.lookup_order_client_id(venue_order_id.as_str()) == Some(client_order_id) {
                self.pending_submissions.remove(&client_order_id);
            }
            self.cache_order_symbol(
                venue_order_id.as_str(),
                order.instrument_id().symbol.as_str(),
            );
        } else {
            let already_pending = self.is_pending_submission(&client_order_id);
            let already_open = self.has_open_order_for_client(client_order_id);

            if !already_pending
                && !already_open
                && self.has_closed_order_for_client(client_order_id)
            {
                return;
            }

            self.seed_emitted_trades(order.trade_ids());

            if !already_open && !already_pending {
                self.record_pending_submission(client_order_id);
            }
        }

        self.mark_restored_order(client_order_id);
    }

    fn seed_emitted_trades<'a>(&self, trade_ids: impl IntoIterator<Item = &'a TradeId>) {
        let mut iter = trade_ids.into_iter().peekable();
        if iter.peek().is_none() {
            return;
        }

        let mut emitted_trades = self.emitted_trades.lock();
        for &trade_id in iter {
            if !emitted_trades.contains(&trade_id) {
                Self::remember_trade(&mut emitted_trades, trade_id);
            }
        }
    }

    pub(crate) fn mark_restored_order(&self, client_order_id: ClientOrderId) {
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
        let mut deferred = self.deferred_spot_executions.lock();

        for report in reports.iter().filter(|r| r.order_status.is_closed()) {
            let venue_id = report.venue_order_id.as_str();
            let open_owner = self.lookup_open_order(venue_id);
            let Some(cid) = open_owner
                .and_then(SpotOrderOwner::client_order_id)
                .or_else(|| {
                    report
                        .client_order_id
                        .filter(|cid| self.is_pending_submission(cid))
                })
                .filter(|cid| self.restored_orders.contains(cid))
            else {
                continue;
            };

            let key = venue_id.to_string();
            deferred.remove(&key);
            self.closed_orders
                .lock()
                .insert(key, SpotOrderOwner::Local(cid));
            self.order_client_id_cache.remove(venue_id);

            if report.order_status == OrderStatus::Filled {
                self.insert_filled(cid);
            }

            self.cleanup_terminal(&cid);
            self.forget_order_symbol(venue_id);
            self.forget_spot_order_shape(venue_id);
            self.forget_venue_order_type(venue_id);
        }
    }

    pub(crate) fn retire_spot_order_owners(
        &self,
        closed_orders: impl Iterator<Item = (VenueOrderId, ClientOrderId)>,
    ) {
        let mut deferred = self.deferred_spot_executions.lock();

        for (venue_order_id, client_order_id) in closed_orders {
            let venue_id = venue_order_id.as_str();
            let bound_here = self.lookup_order_client_id(venue_id) == Some(client_order_id)
                && !self.is_pending_submission(&client_order_id);
            let pending_unbound = self.is_pending_submission(&client_order_id)
                && matches!(
                    self.lookup_open_order(venue_id),
                    None | Some(SpotOrderOwner::External)
                )
                && matches!(
                    self.lookup_closed_order(venue_id),
                    None | Some(SpotOrderOwner::External)
                );

            if bound_here {
                self.cleanup_terminal(&client_order_id);
                self.record_closed_order(venue_id);
            } else if pending_unbound {
                let key = venue_id.to_string();
                deferred.remove(&key);
                self.closed_orders
                    .lock()
                    .insert(key, SpotOrderOwner::Local(client_order_id));
                self.order_client_id_cache.remove(venue_id);
                self.cleanup_terminal(&client_order_id);
                self.forget_order_symbol(venue_id);
                self.forget_spot_order_shape(venue_id);
                self.forget_venue_order_type(venue_id);
            } else {
                self.record_closed_order(venue_id);
            }
        }
    }

    /// Checks whether a queried REST order report for `order_id` can be emitted for `owner`
    /// while holding `deferred_spot_executions`.
    ///
    /// Revalidates ownership in both directions: the venue order must not belong to another local
    /// order or already be closed (except a reclaimable deferred external close), and an inferred
    /// `client_order_id` must still be unbound (or already bound to this exact `order_id`).
    fn can_emit_queried_order(
        &self,
        order_id: &str,
        owner: QueriedOrderOwner,
        deferred: &DeferredSpotExecutions,
    ) -> bool {
        let open_owner = self.lookup_open_order(order_id);
        let closed_owner = self.lookup_closed_order(order_id);

        match owner {
            QueriedOrderOwner::External => {
                !matches!(open_owner, Some(SpotOrderOwner::Local(_))) && closed_owner.is_none()
            }
            QueriedOrderOwner::Known(cid) => {
                let other_open_owner = matches!(
                    open_owner,
                    Some(SpotOrderOwner::Local(existing)) if existing != cid
                );
                let reclaimable_external_close = closed_owner == Some(SpotOrderOwner::External)
                    && deferred.get(&order_id.to_string()).is_some()
                    && self.is_pending_submission(&cid);

                !other_open_owner && (closed_owner.is_none() || reclaimable_external_close)
            }
            QueriedOrderOwner::Inferred {
                client_order_id: cid,
                pending_generation,
            } => {
                let other_open_owner = matches!(
                    open_owner,
                    Some(SpotOrderOwner::Local(existing)) if existing != cid
                );
                let owns_open = open_owner == Some(SpotOrderOwner::Local(cid));
                let still_same_pending = pending_generation.is_some_and(|expected| {
                    self.pending_submission_generation(&cid) == Some(expected)
                });
                let reclaimable_external_close = closed_owner == Some(SpotOrderOwner::External)
                    && deferred.get(&order_id.to_string()).is_some()
                    && still_same_pending;

                if other_open_owner || (closed_owner.is_some() && !reclaimable_external_close) {
                    return false;
                }

                if !owns_open {
                    if let Some(expected) = pending_generation {
                        if self.pending_submission_generation(&cid) != Some(expected) {
                            return false;
                        }
                    } else if self.is_pending_submission(&cid)
                        || self.rejected_orders.contains(&cid)
                        || self.filled_orders.contains(&cid)
                        || self.has_other_venue_order_for_client(order_id, cid)
                    {
                        return false;
                    }
                }

                true
            }
        }
    }

    fn has_open_order_for_client(&self, client_order_id: ClientOrderId) -> bool {
        let local_owner = SpotOrderOwner::Local(client_order_id);
        self.order_client_id_cache
            .iter()
            .any(|entry| *entry.value() == local_owner)
    }

    pub(crate) fn has_closed_order_for_client(&self, client_order_id: ClientOrderId) -> bool {
        let local_owner = SpotOrderOwner::Local(client_order_id);
        self.closed_orders
            .lock()
            .iter()
            .any(|(_, owner)| *owner == local_owner)
    }

    fn unique_closed_venue_order_id_for_client(
        &self,
        client_order_id: ClientOrderId,
    ) -> Option<String> {
        let local_owner = SpotOrderOwner::Local(client_order_id);
        let closed = self.closed_orders.lock();
        let mut matches = closed
            .iter()
            .filter(|(_, owner)| **owner == local_owner)
            .map(|(vid, _)| vid);
        let first = matches.next()?.clone();
        matches.next().is_none().then_some(first)
    }

    /// Returns whether dispatch has already assigned `order_id` to a local order, and whether that
    /// assignment is closed. Returns `None` for external or unseen venue orders.
    fn local_venue_order_owner(&self, order_id: &str) -> Option<(ClientOrderId, bool)> {
        if let Some(cid) = self.lookup_order_client_id(order_id) {
            return Some((cid, false));
        }

        match self.lookup_closed_order(order_id) {
            Some(SpotOrderOwner::Local(cid)) => Some((cid, true)),
            _ => None,
        }
    }

    /// Returns whether `order_id` is already claimed by a local order in dispatch in a way that
    /// excludes matching it to a pending submission candidate.
    ///
    /// Allows a venue order that was bound to `candidate_id` while a spawned `query_order` was in
    /// flight, and leaves `SpotOrderOwner::External` or unseen venue orders eligible.
    pub(crate) fn is_venue_order_excluded_for_candidate(
        &self,
        order_id: &str,
        candidate_id: ClientOrderId,
        candidate_generation: Option<u64>,
    ) -> bool {
        let Some((dispatch_owner, is_closed)) = self.local_venue_order_owner(order_id) else {
            return false;
        };

        if dispatch_owner != candidate_id || candidate_generation.is_none() {
            return true;
        }

        if self.is_pending_submission(&dispatch_owner) || self.is_rejected(&dispatch_owner) {
            return true;
        }

        is_closed
            && (self.has_open_order_for_client(dispatch_owner)
                || self
                    .unique_closed_venue_order_id_for_client(dispatch_owner)
                    .as_deref()
                    != Some(order_id))
    }

    /// Returns the local client order ID that dispatch authoritatively links to `order_id`,
    /// checking open bindings first and then a unique non-superseded close.
    pub(crate) fn lookup_venue_order_owner(&self, order_id: &str) -> Option<ClientOrderId> {
        if let Some(cid) = self.lookup_order_client_id(order_id) {
            return Some(cid);
        }

        let Some(SpotOrderOwner::Local(cid)) = self.lookup_closed_order(order_id) else {
            return None;
        };

        if self.is_pending_submission(&cid) || self.has_open_order_for_client(cid) {
            return None;
        }

        (self.unique_closed_venue_order_id_for_client(cid).as_deref() == Some(order_id))
            .then_some(cid)
    }

    /// Returns the venue order ID that dispatch authoritatively links to `client_order_id`,
    /// checking open bindings first and then a unique non-superseded close.
    pub(crate) fn venue_order_id_for_client(
        &self,
        client_order_id: ClientOrderId,
    ) -> Option<VenueOrderId> {
        let local_owner = SpotOrderOwner::Local(client_order_id);

        if let Some(vid) = self
            .order_client_id_cache
            .iter()
            .find(|entry| *entry.value() == local_owner)
            .map(|entry| entry.key().clone())
        {
            return VenueOrderId::new_checked(&vid).ok();
        }

        if self.is_pending_submission(&client_order_id) {
            return None;
        }

        self.unique_closed_venue_order_id_for_client(client_order_id)
            .and_then(|vid| VenueOrderId::new_checked(&vid).ok())
    }

    fn has_other_venue_order_for_client(
        &self,
        order_id: &str,
        client_order_id: ClientOrderId,
    ) -> bool {
        let local_owner = SpotOrderOwner::Local(client_order_id);

        if self
            .order_client_id_cache
            .iter()
            .any(|entry| entry.key() != order_id && *entry.value() == local_owner)
        {
            return true;
        }

        self.closed_orders
            .lock()
            .iter()
            .any(|(vid, owner)| vid != order_id && *owner == local_owner)
    }

    /// Emits a `query_order` report for a closed Spot order and retires its dispatch state
    /// atomically so stream frames cannot race with the emission or replay its trades.
    ///
    /// Returns `Ok(false)` without emitting if ownership has changed or the venue order is
    /// already closed (except a reclaimable deferred external close).
    pub(crate) fn emit_and_retire_queried_closed_order(
        &self,
        order_id: &str,
        owner: QueriedOrderOwner,
        is_filled: bool,
        trade_ids: &[TradeId],
        emit: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        let mut deferred = self.deferred_spot_executions.lock();
        if !self.can_emit_queried_order(order_id, owner, &deferred) {
            return Ok(false);
        }

        let closed_owner = self.lookup_closed_order(order_id);
        let open_owner = self.lookup_open_order(order_id);
        let client_order_id = owner.client_order_id();

        if trade_ids.is_empty() {
            emit()?;
        } else {
            let mut emitted_trades = self.emitted_trades.lock();
            emit()?;

            for &trade_id in trade_ids {
                if !emitted_trades.contains(&trade_id) {
                    Self::remember_trade(&mut emitted_trades, trade_id);
                }
            }
        }

        let key = order_id.to_string();
        deferred.remove(&key);

        if let Some(cid) = client_order_id {
            let owns_open = open_owner == Some(SpotOrderOwner::Local(cid));

            if owns_open || self.is_pending_submission(&cid) {
                self.closed_orders
                    .lock()
                    .insert(key, SpotOrderOwner::Local(cid));
                self.order_client_id_cache.remove(order_id);

                if is_filled {
                    self.insert_filled(cid);
                }

                self.cleanup_terminal(&cid);
            } else if open_owner == Some(SpotOrderOwner::External) {
                self.closed_orders
                    .lock()
                    .insert(key, SpotOrderOwner::Local(cid));
                self.order_client_id_cache.remove(order_id);
            } else if open_owner.is_none() && closed_owner.is_none() {
                self.closed_orders
                    .lock()
                    .insert(key, SpotOrderOwner::Local(cid));
            }
        } else if open_owner == Some(SpotOrderOwner::External) {
            self.closed_orders
                .lock()
                .insert(key, SpotOrderOwner::External);
            self.order_client_id_cache.remove(order_id);
        } else if open_owner.is_none() && closed_owner.is_none() {
            self.closed_orders
                .lock()
                .insert(key, SpotOrderOwner::External);
        }

        self.forget_order_symbol(order_id);
        self.forget_spot_order_shape(order_id);
        self.forget_venue_order_type(order_id);

        Ok(true)
    }

    pub(crate) fn replace_spot_order(
        &self,
        client_order_id: ClientOrderId,
        register: impl FnOnce(),
    ) {
        let _executions = self.deferred_spot_executions.lock();
        let previous_venues: Vec<_> = self
            .order_client_id_cache
            .iter()
            .filter(|entry| *entry.value() == SpotOrderOwner::Local(client_order_id))
            .map(|entry| entry.key().clone())
            .collect();

        self.cleanup_terminal(&client_order_id);

        for order_id in previous_venues {
            self.record_closed_order(&order_id);
        }

        register();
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
        self.emitted_accepted.insert(cid)
    }

    /// Atomically marks an `OrderTriggered` event as emitted for this order, returning whether it
    /// was newly marked.
    pub(crate) fn insert_triggered(&self, cid: ClientOrderId) -> bool {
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

    /// Records a submission, or a restored order, whose venue order ID is not known.
    pub(crate) fn record_pending_submission(&self, client_order_id: ClientOrderId) {
        self.rejected_orders.remove(&client_order_id);
        self.filled_orders.remove(&client_order_id);
        let generation = self
            .next_pending_submission_generation
            .fetch_add(1, Ordering::Relaxed);
        self.pending_submissions.insert(client_order_id, generation);
    }

    /// Returns whether `client_order_id` was definitively rejected before reaching the venue.
    pub(crate) fn is_rejected(&self, client_order_id: &ClientOrderId) -> bool {
        self.rejected_orders.contains(client_order_id)
    }

    pub(crate) fn pending_submission_generation(
        &self,
        client_order_id: &ClientOrderId,
    ) -> Option<u64> {
        self.pending_submissions
            .get(client_order_id)
            .map(|entry| *entry.value())
    }

    pub(crate) fn has_pending_submissions(&self) -> bool {
        !self.pending_submissions.is_empty()
    }

    /// Returns whether a frame's `cl_ord_id` can name the order, since its venue order ID is not
    /// known.
    pub(crate) fn is_pending_submission(&self, client_order_id: &ClientOrderId) -> bool {
        self.pending_submissions.contains_key(client_order_id)
    }

    pub(crate) fn pending_submissions_for_echo<'a>(
        &'a self,
        echo: &'a str,
    ) -> impl Iterator<Item = ClientOrderId> + 'a {
        self.pending_submissions
            .iter()
            .map(|entry| *entry.key())
            .filter(move |id| truncate_cl_ord_id(id) == echo)
    }

    fn is_current_submit_ack_locked(
        &self,
        order_id: &str,
        client_order_id: ClientOrderId,
        deferred: &DeferredSpotExecutions,
    ) -> bool {
        let pending = self.is_pending_submission(&client_order_id);
        if let Some(SpotOrderOwner::Local(owner)) = self.lookup_open_order(order_id) {
            return !pending && owner == client_order_id;
        }

        if !pending {
            return false;
        }

        match self.lookup_closed_order(order_id) {
            None => true,
            Some(SpotOrderOwner::External) => deferred.get(&order_id.to_string()).is_some(),
            Some(SpotOrderOwner::Local(_)) => false,
        }
    }

    /// Atomically checks that a WS `add_order` ack still belongs to the current submission,
    /// binds the venue order ID, and invokes `emit` once for `OrderAccepted` under
    /// `deferred_spot_executions`.
    pub(crate) fn accept_pending_submission(
        &self,
        order_id: &str,
        client_order_id: ClientOrderId,
        emit: impl FnOnce(&OrderIdentity),
    ) -> bool {
        let deferred = self.deferred_spot_executions.lock();
        let Some(identity) = self.lookup_identity(&client_order_id) else {
            return false;
        };

        if !self.is_current_submit_ack_locked(order_id, client_order_id, &deferred) {
            return false;
        }

        if self.is_pending_submission(&client_order_id) {
            if deferred.get(&order_id.to_string()).is_some() {
                self.forget_external_close(order_id);
            }

            if !self.bind_pending_submission(order_id, client_order_id) {
                return false;
            }
        }

        if self.insert_accepted(client_order_id) {
            emit(&identity);
        }

        true
    }

    /// Atomically cleans up a still-pending submission on definitive rejection and invokes `emit`
    /// under `deferred_spot_executions` so concurrent `query_order` or stream frames cannot race.
    pub(crate) fn reject_pending_submission(
        &self,
        client_order_id: &ClientOrderId,
        emit: impl FnOnce(Option<OrderIdentity>),
    ) -> bool {
        let _deferred = self.deferred_spot_executions.lock();

        if !self.is_pending_submission(client_order_id) {
            return false;
        }

        let identity = self.lookup_identity(client_order_id);
        self.evict_if_full(&self.rejected_orders);
        self.rejected_orders.insert(*client_order_id);
        self.cleanup_terminal(client_order_id);
        emit(identity);
        true
    }

    /// Binds a pending submission if its venue order has no recorded close.
    pub(crate) fn bind_pending_submission(
        &self,
        order_id: &str,
        client_order_id: ClientOrderId,
    ) -> bool {
        if self.lookup_closed_order(order_id).is_some()
            || matches!(
                self.lookup_open_order(order_id),
                Some(SpotOrderOwner::Local(_))
            )
            || self.pending_submissions.remove(&client_order_id).is_none()
        {
            return false;
        }

        self.cache_order_client_id(order_id, client_order_id);
        true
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

    /// Binds a venue order to a local client order ID, retaining any existing local binding.
    pub fn cache_order_client_id(&self, order_id: &str, client_order_id: ClientOrderId) {
        let mut owner = self
            .order_client_id_cache
            .entry(order_id.to_string())
            .or_insert(SpotOrderOwner::External);

        if *owner == SpotOrderOwner::External {
            *owner = SpotOrderOwner::Local(client_order_id);
        }
    }

    pub(crate) fn cache_external_order(&self, order_id: &str) {
        self.order_client_id_cache
            .entry(order_id.to_string())
            .or_insert(SpotOrderOwner::External);
    }

    /// Returns the local client order ID bound to a venue order, if any.
    #[must_use]
    pub fn lookup_order_client_id(&self, order_id: &str) -> Option<ClientOrderId> {
        self.lookup_open_order(order_id)
            .and_then(SpotOrderOwner::client_order_id)
    }

    pub(crate) fn lookup_open_order(&self, order_id: &str) -> Option<SpotOrderOwner> {
        self.order_client_id_cache.get(order_id).map(|entry| *entry)
    }

    /// Moves a venue order from active dispatch into the close history.
    pub(crate) fn record_closed_order(&self, order_id: &str) {
        // Publish the close before removing the active entry. The startup read can run concurrently
        // with stream dispatch.
        if let Some(owner) = self.lookup_open_order(order_id) {
            self.closed_orders
                .lock()
                .insert(order_id.to_string(), owner);
            self.order_client_id_cache.remove(order_id);
        }
    }

    pub(crate) fn lookup_closed_order(&self, order_id: &str) -> Option<SpotOrderOwner> {
        self.closed_orders
            .lock()
            .get(&order_id.to_string())
            .copied()
    }

    pub(crate) fn forget_external_close(&self, order_id: &str) {
        let mut closed_orders = self.closed_orders.lock();
        let order_id = order_id.to_string();
        if closed_orders.get(&order_id) == Some(&SpotOrderOwner::External) {
            closed_orders.remove(&order_id);
        }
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

    pub(crate) fn remember_trade(set: &mut IndexSet<TradeId>, trade_id: TradeId) {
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
        self.restored_orders.remove(client_order_id);
        self.sent_prices.remove(client_order_id);
        self.pending_submissions.remove(client_order_id);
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

    pub(crate) fn invalidate_delta_links(&self) {
        // Keep the last terms for amendments that still echo a client order ID
        for mut snapshot in self.delta_snapshots.iter_mut() {
            snapshot.venue_order_id = None;
        }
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
        None,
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

    /// How a submission stands when a venue order would bind to it.
    #[derive(Clone, Copy, Debug)]
    enum Submission {
        Pending,
        /// Rejected or otherwise closed before its venue order ID was known.
        Terminal,
        /// Bound to another venue order already.
        Bound,
    }

    /// A venue order binds only to a pending submission, and binding ends the submission.
    #[rstest]
    #[case::pending(Submission::Pending, Some(ClientOrderId::new("spot-submitted")))]
    #[case::terminal(Submission::Terminal, None)]
    #[case::bound(Submission::Bound, None)]
    fn test_bind_pending_submission_only_while_pending(
        #[case] submission: Submission,
        #[case] expected: Option<ClientOrderId>,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("spot-submitted");
        let vid = VenueOrderId::new("S-SUBMIT");
        state.register_identity(cid, make_identity());

        match submission {
            Submission::Pending => {}
            Submission::Terminal => state.cleanup_terminal(&cid),
            Submission::Bound => assert!(state.bind_pending_submission("S-OTHER", cid)),
        }

        let bound = state.bind_pending_submission(vid.as_str(), cid);

        assert_eq!(bound, expected.is_some());
        assert_eq!(state.lookup_order_client_id(vid.as_str()), expected);
        assert!(!state.is_pending_submission(&cid));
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

    /// Beyond capacity the record of closed orders evicts the earliest close, and a venue order
    /// with no link records nothing, so a repeated close neither adds nor refreshes its entry.
    #[rstest]
    fn test_closed_orders_keep_the_latest_closes() {
        let state = WsDispatchState::new();
        let close = |order_id: &str, cid: &str| {
            state.cache_order_client_id(order_id, ClientOrderId::new(cid));
            state.record_closed_order(order_id);
        };

        close("V-0", "O-0");

        for i in 1..DEDUP_CAPACITY {
            close(&format!("V-{i}"), &format!("O-{i}"));
        }

        state.record_closed_order("V-0");
        let before = state.lookup_closed_order("V-0");
        close("V-LATEST", "O-LATEST");

        assert_eq!(
            before,
            Some(SpotOrderOwner::Local(ClientOrderId::new("O-0")))
        );
        assert_eq!(state.lookup_closed_order("V-0"), None);
        assert_eq!(
            state.lookup_closed_order("V-1"),
            Some(SpotOrderOwner::Local(ClientOrderId::new("O-1")))
        );
        assert_eq!(
            state.lookup_closed_order("V-LATEST"),
            Some(SpotOrderOwner::Local(ClientOrderId::new("O-LATEST")))
        );
        assert!(state.order_client_id_cache.is_empty());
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
            state.is_pending_submission(&cid),
            !accepted,
            "an order restored without a venue order ID is a pending submission",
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

    #[rstest]
    #[case::tracked_canceled(true, OrderStatus::Canceled)]
    #[case::tracked_filled(true, OrderStatus::Filled)]
    #[case::quote_quantity_canceled(false, OrderStatus::Canceled)]
    fn test_align_restored_orders_retires_restored_pending_order_without_venue_order_id(
        #[case] tracked: bool,
        #[case] status: OrderStatus,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-RESTORED-PENDING");

        if tracked {
            state.register_identity(
                cid,
                OrderIdentity {
                    strategy_id: StrategyId::new("S-001"),
                    instrument_id: InstrumentId::from("BTC/USDT.KRAKEN"),
                    order_side: OrderSide::Buy,
                    order_type: OrderType::Limit,
                    quantity: Quantity::from("1.0"),
                },
            );
        } else {
            state.record_pending_submission(cid);
        }

        state.mark_restored_order(cid);
        state.deferred_spot_executions.lock().insert(
            "O-CLOSED-WHILE-DOWN".to_string(),
            DeferredSpotExecution::Ambiguous(VecDeque::new()),
        );

        let mut report = venue_report(status, "1.0");
        report.venue_order_id = VenueOrderId::from("O-CLOSED-WHILE-DOWN");
        report.client_order_id = Some(cid);
        state.align_restored_orders(&[report]);

        assert!(!state.is_pending_submission(&cid));
        assert!(state.lookup_identity(&cid).is_none());
        assert!(!state.is_restored(&cid));
        assert_eq!(
            state.filled_orders.contains(&cid),
            status == OrderStatus::Filled
        );
        assert!(state.deferred_spot_executions.lock().is_empty());
        assert_eq!(
            state.lookup_closed_order("O-CLOSED-WHILE-DOWN"),
            Some(SpotOrderOwner::Local(cid))
        );
    }

    #[rstest]
    fn test_align_restored_orders_keeps_live_edited_order_when_previous_venue_id_is_closed() {
        let state = WsDispatchState::new();
        let order = cached_order(true, None);
        let cid = order.client_order_id();
        state.restore_order(&order);

        let mut previous = venue_report(OrderStatus::Canceled, "1.0");
        previous.venue_order_id = VenueOrderId::from("O-PREVIOUS-EDITED-ID");
        previous.client_order_id = Some(cid);
        state.align_restored_orders(&[previous]);

        assert!(state.lookup_identity(&cid).is_some());
        assert_eq!(
            state.lookup_order_client_id(RESTORED_VENUE_ORDER_ID),
            Some(cid)
        );
        assert!(state.is_restored(&cid));
    }

    #[rstest]
    fn test_retire_spot_order_owners_retires_unbound_pending_submission() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-UNBOUND-CLOSED");
        state.register_identity(
            cid,
            OrderIdentity {
                strategy_id: StrategyId::new("S-001"),
                instrument_id: InstrumentId::from("BTC/USDT.KRAKEN"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                quantity: Quantity::from("1.0"),
            },
        );
        state
            .retire_spot_order_owners(std::iter::once((VenueOrderId::from("O-VENUE-CLOSED"), cid)));

        assert!(!state.is_pending_submission(&cid));
        assert!(state.lookup_identity(&cid).is_none());
        assert_eq!(
            state.lookup_closed_order("O-VENUE-CLOSED"),
            Some(SpotOrderOwner::Local(cid))
        );
    }

    #[rstest]
    #[case::local_open(false)]
    #[case::local_closed(true)]
    fn test_emit_and_retire_queried_closed_order_skips_none_owner_for_local_venue_order(
        #[case] local_closed: bool,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-LOCAL");
        state.cache_order_client_id("O-LOCAL-VENUE", cid);

        if local_closed {
            state.record_closed_order("O-LOCAL-VENUE");
        }

        let mut emitted = false;
        let result = state
            .emit_and_retire_queried_closed_order(
                "O-LOCAL-VENUE",
                QueriedOrderOwner::External,
                true,
                &[TradeId::new("T-LOCAL-1")],
                || {
                    emitted = true;
                    Ok(())
                },
            )
            .unwrap();

        assert!(!result);
        assert!(!emitted);
        assert!(
            !state
                .emitted_trades
                .lock()
                .contains(&TradeId::new("T-LOCAL-1"))
        );
    }

    #[rstest]
    fn test_emit_and_retire_queried_closed_order_retires_external_open_entry() {
        let state = WsDispatchState::new();
        state.cache_external_order("O-EXT-OPEN");

        let emitted = state
            .emit_and_retire_queried_closed_order(
                "O-EXT-OPEN",
                QueriedOrderOwner::External,
                false,
                &[],
                || Ok(()),
            )
            .unwrap();

        assert!(emitted);
        assert_eq!(state.lookup_open_order("O-EXT-OPEN"), None);
        assert_eq!(
            state.lookup_closed_order("O-EXT-OPEN"),
            Some(SpotOrderOwner::External)
        );
    }

    #[rstest]
    fn test_emit_and_retire_queried_closed_order_rejects_inferred_owner_bound_elsewhere() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-LIVE");
        state.register_identity(
            cid,
            OrderIdentity {
                strategy_id: StrategyId::new("S-001"),
                instrument_id: InstrumentId::from("BTC/USDT.KRAKEN"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                quantity: Quantity::from("1.0"),
            },
        );
        let pending_generation = state.pending_submission_generation(&cid);
        assert!(pending_generation.is_some());

        // Live order binds to its real venue ID while query_order is in flight
        assert!(state.bind_pending_submission("O-REAL-LIVE", cid));

        let mut emitted = false;
        let result = state
            .emit_and_retire_queried_closed_order(
                "O-OLDER-CANCELED",
                QueriedOrderOwner::Inferred {
                    client_order_id: cid,
                    pending_generation,
                },
                false,
                &[TradeId::new("T-OLD-1")],
                || {
                    emitted = true;
                    Ok(())
                },
            )
            .unwrap();

        assert!(!result);
        assert!(!emitted);
        assert!(state.lookup_identity(&cid).is_some());
        assert_eq!(state.lookup_order_client_id("O-REAL-LIVE"), Some(cid));
        assert_eq!(state.lookup_closed_order("O-OLDER-CANCELED"), None);
        assert!(
            !state
                .emitted_trades
                .lock()
                .contains(&TradeId::new("T-OLD-1"))
        );
    }

    #[rstest]
    #[case::inferred_local(true)]
    #[case::external_none(false)]
    fn test_emit_and_retire_queried_closed_order_rejects_non_reclaimable_external_close(
        #[case] with_local_owner: bool,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-SUBMITTED");
        state.register_identity(
            cid,
            OrderIdentity {
                strategy_id: StrategyId::new("S-001"),
                instrument_id: InstrumentId::from("BTC/USDT.KRAKEN"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                quantity: Quantity::from("1.0"),
            },
        );
        let pending_generation = state.pending_submission_generation(&cid);

        // Simulate connect-snapshot order closing on the stream as External with no deferred entry
        state.cache_external_order("O-EXT-CLOSED");
        state.record_closed_order("O-EXT-CLOSED");

        let owner = if with_local_owner {
            QueriedOrderOwner::Inferred {
                client_order_id: cid,
                pending_generation,
            }
        } else {
            QueriedOrderOwner::External
        };

        let mut emitted = false;
        let result = state
            .emit_and_retire_queried_closed_order(
                "O-EXT-CLOSED",
                owner,
                true,
                &[TradeId::new("T-EXT-1")],
                || {
                    emitted = true;
                    Ok(())
                },
            )
            .unwrap();

        assert!(!result);
        assert!(!emitted);
        assert!(state.is_pending_submission(&cid));
        assert!(state.lookup_identity(&cid).is_some());
        assert_eq!(
            state.lookup_closed_order("O-EXT-CLOSED"),
            Some(SpotOrderOwner::External)
        );
        assert!(
            !state
                .emitted_trades
                .lock()
                .contains(&TradeId::new("T-EXT-1"))
        );
    }

    #[rstest]
    fn test_accept_and_reject_pending_submission_respect_terminal_retirement() {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-RACE");
        state.register_identity(
            cid,
            OrderIdentity {
                strategy_id: StrategyId::new("S-001"),
                instrument_id: InstrumentId::from("BTC/USDT.KRAKEN"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                quantity: Quantity::from("1.0"),
            },
        );
        let pending_generation = state.pending_submission_generation(&cid);

        assert!(
            state
                .emit_and_retire_queried_closed_order(
                    "O-CLOSED",
                    QueriedOrderOwner::Inferred {
                        client_order_id: cid,
                        pending_generation,
                    },
                    true,
                    &[],
                    || Ok(()),
                )
                .unwrap()
        );

        let mut accepted_emitted = false;
        assert!(!state.accept_pending_submission("O-CLOSED", cid, |_| {
            accepted_emitted = true;
        }));
        assert!(!accepted_emitted);
        assert!(!state.emitted_accepted.contains(&cid));

        let mut rejected_emitted = false;
        assert!(!state.reject_pending_submission(&cid, |_| {
            rejected_emitted = true;
        }));
        assert!(!rejected_emitted);
    }

    #[rstest]
    fn test_restore_untracked_order_skips_terminal_and_preserves_open_binding() {
        let instrument_id = InstrumentId::from("BTC/USDT.KRAKEN");

        // 1. Rejected quote-quantity order stays rejected and is not re-added to pending_submissions
        let state = WsDispatchState::new();
        let rejected_cid = ClientOrderId::new("O-QUOTE-REJ");
        let rejected_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(rejected_cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0"))
            .quote_quantity(true)
            .build();
        state.record_pending_submission(rejected_cid);
        assert!(state.reject_pending_submission(&rejected_cid, |_| {}));
        state.restore_untracked_order(&rejected_order);
        assert!(state.is_rejected(&rejected_cid));
        assert!(!state.is_pending_submission(&rejected_cid));
        assert!(!state.is_restored(&rejected_cid));

        // 2. Filled quote-quantity order is not resurrected into pending_submissions
        let filled_cid = ClientOrderId::new("O-QUOTE-FILLED");
        let filled_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(filled_cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0"))
            .quote_quantity(true)
            .build();
        state.insert_filled(filled_cid);
        state.restore_untracked_order(&filled_order);
        assert!(!state.is_pending_submission(&filled_cid));
        assert!(!state.is_restored(&filled_cid));

        // 3. Already-closed quote-quantity order (by venue_order_id or client_order_id) is skipped
        let closed_cid = ClientOrderId::new("O-QUOTE-CLOSED");
        let closed_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(closed_cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0"))
            .quote_quantity(true)
            .build();
        state.cache_order_client_id("O-V-CLOSED", closed_cid);
        state.record_closed_order("O-V-CLOSED");
        state.restore_untracked_order(&closed_order);
        assert!(!state.is_pending_submission(&closed_cid));
        assert!(!state.is_restored(&closed_cid));
        assert_eq!(state.lookup_order_client_id("O-V-CLOSED"), None);

        // 4. Already-bound quote-quantity order without cache venue_order_id stays bound, not pending
        let bound_cid = ClientOrderId::new("O-QUOTE-BOUND");
        let bound_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(bound_cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0"))
            .quote_quantity(true)
            .build();
        state.cache_order_client_id("O-V-OPEN", bound_cid);
        state.restore_untracked_order(&bound_order);
        assert_eq!(state.lookup_order_client_id("O-V-OPEN"), Some(bound_cid));
        assert!(!state.is_pending_submission(&bound_cid));
        assert!(state.is_restored(&bound_cid));

        // 5. Previously-pending quote-quantity order with cached venue_order_id clears pending_submissions
        let accepted_cid = ClientOrderId::new("O-QUOTE-ACCEPTED");
        let mut accepted_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(accepted_cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0"))
            .quote_quantity(true)
            .build();
        accepted_order
            .apply(TestOrderEventStubs::submitted(
                &accepted_order,
                AccountId::from("KRAKEN-001"),
            ))
            .unwrap();
        accepted_order
            .apply(TestOrderEventStubs::accepted(
                &accepted_order,
                AccountId::from("KRAKEN-001"),
                VenueOrderId::new("O-V-ACCEPTED"),
            ))
            .unwrap();
        state.record_pending_submission(accepted_cid);
        state.restore_untracked_order(&accepted_order);
        assert_eq!(
            state.lookup_order_client_id("O-V-ACCEPTED"),
            Some(accepted_cid)
        );
        assert!(!state.is_pending_submission(&accepted_cid));
        assert!(state.is_restored(&accepted_cid));
    }
}
