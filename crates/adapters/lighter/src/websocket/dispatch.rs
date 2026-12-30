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

//! Per-client WebSocket dispatch state and pure translations.
//!
//! Owns the cloid translation tables, the optimistic nonce manager, and the
//! cached `AccountState` snapshot that backs `query_account` replays. Cloid
//! translation, terminal-state eviction, and tick conversion live alongside
//! the state so the execution-client lifecycle code stays focused on
//! `ExecutionClient` trait wiring.

use std::{
    collections::VecDeque,
    hash::{BuildHasher, Hasher},
    num::NonZeroU64,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use ahash::{AHashMap, AHashSet, RandomState};
use anyhow::Context;
use dashmap::{DashMap, DashSet, mapref::entry::Entry, try_result::TryResult};
use nautilus_common::{
    cache::fifo::FifoCacheMap,
    live::dst::time::{self, Duration, Instant},
    messages::execution::ModifyOrder,
};
use nautilus_core::{
    AtomicTime, UUID4, UnixNanos,
    datetime::{MILLISECONDS_IN_SECOND, NANOSECONDS_IN_MILLISECOND, SECONDS_IN_DAY},
    string::secret::SecretString,
};
use nautilus_execution::reconciliation::{
    inferred_reconciliation_trade_ids, is_inferred_reconciliation_trade_id_format,
};
use nautilus_model::{
    enums::{ContingencyType, OrderSide, OrderStatus, OrderType, TimeInForce},
    events::{AccountState, OrderEventAny, OrderFilled},
    identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny, STOP_ORDER_TYPES},
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{Price, Quantity},
};
use parking_lot::Mutex;
use rust_decimal::{Decimal, prelude::ToPrimitive};
use tokio_util::sync::{CancellationToken, DropGuard};
use zeroize::Zeroizing;

use crate::{
    collateral::BinaryOptionCollateralLedger,
    common::{
        credential::Credential,
        enums::{LighterOrderType, LighterProductType, LighterTimeInForce},
        settlement::BinaryOptionCloseBarrier,
        symbol::{MarketRegistry, product_type_from_instrument_id},
    },
    http::{
        client::{LIGHTER_REST_PAGE_SIZE, LighterHttpClient},
        models::{LighterOrder, LighterTrade},
        query::{
            LighterAccountActiveOrdersQuery, LighterAccountInactiveOrdersQuery,
            LighterAccountOrdersQuery,
        },
    },
    signing::{auth_token::build_auth_token_for, nonce::NonceManager, tx::MAX_ORDER_VERSION},
    websocket::parse::{ParsedOrderEvent, parse_lighter_trade_id, parse_ws_order_status_report},
};

/// Default GTC order lifetime when the caller did not specify an
/// explicit expire-time. The adapter uses an explicit 28-day window because
/// the venue has rejected `OrderExpiry = -1` in this path with
/// `21711 invalid expiry`; this matches the upstream venue convention.
pub(crate) const ORDER_EXPIRY_DEFAULT_GTC_MS: i64 = 28 * 24 * 60 * 60 * 1_000;

/// Venue minimum GTD lifetime plus one second for signing and transport.
pub(crate) const ORDER_EXPIRY_MIN_GTD_MS: i64 = 5 * 60 * 1_000 + 1_000;

/// Venue maximum GTD lifetime.
pub(crate) const ORDER_EXPIRY_MAX_GTD_MS: i64 = 30 * 24 * 60 * 60 * 1_000;

/// Sentinel used in `OrderInfo.order_expiry` for IOC orders, per the Lighter
/// Go signer's documented contract: `0` means "no expiry tracking, IOC
/// semantics".
pub(crate) const ORDER_EXPIRY_IOC: i64 = 0;

/// Defensive cap for authenticated reconciliation pagination.
pub(crate) const MAX_RECONCILIATION_PAGES: usize = 1_000;

/// Order identity context captured at submit time.
///
/// Used by the consumption loop to construct typed `OrderEventAny` variants
/// (`OrderAccepted`, `OrderFilled`, etc.) for tracked orders without a Cache
/// round-trip. Fields are immutable for the lifetime of an order.
#[derive(Clone, Debug)]
pub(crate) struct OrderIdentity {
    pub(crate) instrument_id: InstrumentId,
    pub(crate) strategy_id: StrategyId,
    pub(crate) order_side: OrderSide,
    pub(crate) order_type: OrderType,
    pub(crate) client_order_index: i64,
    contingency_type: Option<ContingencyType>,
    linked_order_ids: Option<Vec<ClientOrderId>>,
    parent_order_id: Option<ClientOrderId>,
    held_quantity: Option<Quantity>,
    binding: Arc<Mutex<OrderIdentityBinding>>,
    accepted_emitted: Arc<AtomicBool>,
    triggered_emitted: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct OrderIdentityBinding {
    venue_order_id: Option<VenueOrderId>,
    order_version: Option<NonZeroU64>,
    submission_nonce: Option<i64>,
    require_venue_order_id: bool,
    external_venue_ids: AHashSet<VenueOrderId>,
    create_resolution: CreateResolution,
    trigger_price: Option<Price>,
    publication: Option<OrderPublication>,
    child_fills: Option<ChildFillBaseline>,
    reduced_qty: Decimal,
    filled_qty: Decimal,
    fill_ids: AHashSet<TradeId>,
    fills_inferred: bool,
}

impl OrderIdentityBinding {
    fn confirm_venue_order_id(&mut self, venue_order_id: VenueOrderId) -> bool {
        if self.create_resolution == CreateResolution::Rejected
            || self
                .venue_order_id
                .is_some_and(|existing| existing != venue_order_id)
        {
            return false;
        }

        self.venue_order_id = Some(venue_order_id);
        self.create_resolution = CreateResolution::Confirmed;
        true
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChildFillBaseline {
    pub(crate) quantity: Quantity,
    pub(crate) trade_ids: AHashSet<TradeId>,
}

#[derive(Debug)]
enum OrderPublication {
    Update(UUID4),
    Fills(Vec<TradeId>),
    Child {
        quantity: Quantity,
        filled_qty: Quantity,
        trade_ids: Vec<TradeId>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CreateResolution {
    #[default]
    Pending,
    Confirmed,
    Rejected,
}

impl OrderIdentity {
    pub(crate) fn new(
        instrument_id: InstrumentId,
        strategy_id: StrategyId,
        order_side: OrderSide,
        order_type: OrderType,
        client_order_index: i64,
    ) -> Self {
        Self {
            instrument_id,
            strategy_id,
            order_side,
            order_type,
            client_order_index,
            contingency_type: None,
            linked_order_ids: None,
            parent_order_id: None,
            held_quantity: None,
            binding: Arc::new(Mutex::new(OrderIdentityBinding::default())),
            accepted_emitted: Arc::new(AtomicBool::new(false)),
            triggered_emitted: Arc::new(AtomicBool::new(false)),
        }
    }

    fn restored(order: &OrderAny, client_order_index: i64, venue_order_id: VenueOrderId) -> Self {
        let identity = Self::new(
            order.instrument_id(),
            order.strategy_id(),
            order.order_side(),
            order.order_type(),
            client_order_index,
        )
        .with_order(order);
        let mut binding = identity.binding.lock();
        binding.venue_order_id = Some(venue_order_id);
        binding.create_resolution = CreateResolution::Confirmed;
        drop(binding);
        identity.accepted_emitted.store(true, Ordering::Release);
        identity
            .triggered_emitted
            .store(order.is_triggered() == Some(true), Ordering::Release);
        identity
    }

    fn with_order(mut self, order: &OrderAny) -> Self {
        self.contingency_type = order.contingency_type();
        self.linked_order_ids = order.linked_order_ids().map(<[_]>::to_vec);
        self.parent_order_id = order.parent_order_id();
        self.held_quantity = self.parent_order_id.map(|_| order.quantity());
        let mut binding = self.binding.lock();
        binding.trigger_price = order.trigger_price();
        binding.child_fills = self.parent_order_id.map(|_| ChildFillBaseline {
            quantity: order.filled_qty(),
            trade_ids: order.trade_ids().into_iter().copied().collect(),
        });

        drop(binding);
        self.sync_fills(order);
        self
    }

    pub(crate) fn normalize_shape(&self, mut shape: OrderShapeSnapshot) -> OrderShapeSnapshot {
        if shape.quantity.is_zero()
            && let Some(quantity) = self.held_quantity
        {
            shape.quantity = quantity;
        }

        shape
    }

    pub(crate) fn reduced_qty(&self) -> Decimal {
        self.binding.lock().reduced_qty
    }

    pub(crate) fn trigger_price(&self) -> Option<Price> {
        self.binding.lock().trigger_price
    }

    pub(crate) fn record_reduction(&self, quantity: Decimal) {
        let mut binding = self.binding.lock();

        // Older HTTP snapshots cannot undo cumulative self-trade reductions
        binding.reduced_qty = binding.reduced_qty.max(quantity);
    }

    pub(crate) fn child_fill_baseline(&self) -> Option<ChildFillBaseline> {
        self.binding.lock().child_fills.clone()
    }

    pub(crate) fn publication_pending(&self, order: Option<&OrderAny>) -> bool {
        let mut binding = self.binding.lock();

        let Some(publication) = &binding.publication else {
            return false;
        };

        let applied = order.is_some_and(|order| match publication {
            OrderPublication::Update(id) => order.events().iter().any(
                |event| matches!(event, OrderEventAny::Updated(update) if update.event_id == *id),
            ),
            OrderPublication::Fills(ids) => ids.iter().all(|id| order.trade_ids().contains(&id)),
            OrderPublication::Child {
                quantity,
                filled_qty,
                trade_ids,
            } => {
                order.is_closed()
                    && order.quantity() == *quantity
                    && order.filled_qty() == *filled_qty
                    && trade_ids.iter().all(|id| order.trade_ids().contains(&id))
            }
        });

        if applied {
            binding.publication = None;
        }

        !applied
    }

    pub(crate) fn has_publication(&self) -> bool {
        self.binding.lock().publication.is_some()
    }

    pub(crate) fn has_child_publication(&self) -> bool {
        matches!(
            self.binding.lock().publication,
            Some(OrderPublication::Child { .. })
        )
    }

    fn publish_update(&self, event_id: UUID4) {
        self.binding.lock().publication = Some(OrderPublication::Update(event_id));
    }

    fn preserve_closing_fill_publication(&self, trade_id: TradeId) {
        let mut binding = self.binding.lock();
        if !matches!(binding.publication, Some(OrderPublication::Fills(_))) {
            binding.publication = Some(OrderPublication::Fills(vec![trade_id]));
        }
    }

    fn publish_child(&self, report: &OrderStatusReport, trade_ids: Vec<TradeId>) {
        let mut binding = self.binding.lock();
        binding.filled_qty = binding.filled_qty.max(report.filled_qty.as_decimal());
        binding.fill_ids.extend(trade_ids.iter().copied());
        if let Some(baseline) = &mut binding.child_fills {
            baseline.quantity = report.filled_qty;
            baseline.trade_ids.extend(trade_ids.iter().copied());
        }

        binding.publication = Some(OrderPublication::Child {
            quantity: report.quantity,
            filled_qty: report.filled_qty,
            trade_ids,
        });
    }

    fn publish_fill(&self, fill: &OrderFilled) -> bool {
        let mut binding = self.binding.lock();
        if binding.fills_inferred || !binding.fill_ids.insert(fill.trade_id) {
            return false;
        }

        binding.filled_qty += fill.last_qty.as_decimal();
        if let Some(baseline) = &mut binding.child_fills
            && baseline.trade_ids.insert(fill.trade_id)
        {
            baseline.quantity = baseline.quantity + fill.last_qty;
        }

        if let Some(OrderPublication::Fills(ids)) = &mut binding.publication {
            ids.push(fill.trade_id);
        } else {
            binding.publication = Some(OrderPublication::Fills(vec![fill.trade_id]));
        }

        true
    }

    pub(crate) fn filled_qty(&self) -> Decimal {
        self.binding.lock().filled_qty
    }

    pub(crate) fn child_fill_evidence_pending(&self, deferred: &DeferredOrderEvents) -> bool {
        let binding = self.binding.lock();
        !binding.fills_inferred
            && deferred
                .child_fill_evidence_pending(binding.filled_qty, |id| binding.fill_ids.contains(id))
    }

    pub(crate) fn sync_fills(&self, order: &OrderAny) {
        let inferred = inferred_reconciliation_trade_ids(order);
        let mut binding = self.binding.lock();

        let inferred = match inferred {
            Ok(ids) => ids,
            Err(e) => {
                binding.fills_inferred = true;
                log::error!(
                    "Cannot establish Lighter real fill coverage for {}: {e}",
                    order.client_order_id()
                );
                return;
            }
        };

        binding.fills_inferred = !inferred.is_empty();
        let mut active_ids = None;

        for event in order.events() {
            if let OrderEventAny::Filled(fill) = event
                && !binding.fill_ids.contains(&fill.trade_id)
                && !inferred.contains(&fill.trade_id)
                && active_ids
                    .get_or_insert_with(|| {
                        order
                            .trade_ids()
                            .into_iter()
                            .copied()
                            .collect::<AHashSet<_>>()
                    })
                    .contains(&fill.trade_id)
            {
                binding.fill_ids.insert(fill.trade_id);
                binding.filled_qty += fill.last_qty.as_decimal();
                if let Some(baseline) = &mut binding.child_fills
                    && baseline.trade_ids.insert(fill.trade_id)
                {
                    baseline.quantity = baseline.quantity + fill.last_qty;
                }
            }
        }
    }

    pub(crate) fn has_inferred_fills(&self) -> bool {
        self.binding.lock().fills_inferred
    }

    pub(crate) fn filled_qty_with_deferred(&self, fills: &[OrderFilled]) -> Option<Decimal> {
        let binding = self.binding.lock();
        (!binding.fills_inferred).then(|| {
            binding.filled_qty
                + fills
                    .iter()
                    .filter(|fill| !binding.fill_ids.contains(&fill.trade_id))
                    .map(|fill| fill.last_qty.as_decimal())
                    .sum::<Decimal>()
        })
    }

    pub(crate) fn report_fills_covered(
        &self,
        report: &OrderStatusReport,
        fills: &[FillReport],
    ) -> bool {
        let binding = self.binding.lock();
        if binding.fills_inferred {
            return false;
        }

        let mut quantity = binding.filled_qty;
        let mut seen = AHashSet::new();
        for fill in fills_for_order(report, fills) {
            if !binding.fill_ids.contains(&fill.trade_id) && seen.insert(fill.trade_id) {
                quantity += fill.last_qty.as_decimal();
            }
        }

        quantity >= report.filled_qty.as_decimal()
    }

    fn mark_submission(&self, nonce: i64) {
        self.binding.lock().submission_nonce = Some(nonce);
    }

    fn bind_venue_order_id(&self, venue_order_id: VenueOrderId) -> bool {
        let mut binding = self.binding.lock();
        if binding.create_resolution == CreateResolution::Rejected {
            return false;
        }

        if binding.venue_order_id.is_none()
            && (binding.external_venue_ids.contains(&venue_order_id)
                || binding.submission_nonce.is_none())
        {
            binding.external_venue_ids.insert(venue_order_id);
            return false;
        }

        binding.confirm_venue_order_id(venue_order_id)
    }

    pub(crate) fn bind_confirmed_venue_order_id(&self, venue_order_id: VenueOrderId) -> bool {
        self.binding.lock().confirm_venue_order_id(venue_order_id)
    }

    pub(crate) fn matches_venue_order_id(&self, venue_order_id: VenueOrderId) -> bool {
        self.binding.lock().venue_order_id == Some(venue_order_id)
    }

    pub(crate) fn venue_order_id(&self) -> Option<VenueOrderId> {
        self.binding.lock().venue_order_id
    }

    pub(crate) fn order_version(&self, venue_order_id: VenueOrderId) -> Option<u64> {
        let binding = self.binding.lock();
        binding
            .order_version
            .filter(|_| binding.venue_order_id == Some(venue_order_id))
            .map(NonZeroU64::get)
    }

    pub(crate) fn record_order_version(
        &self,
        venue_order_id: VenueOrderId,
        order_version: Option<u64>,
    ) -> Option<u64> {
        let version = order_version
            .filter(|&version| version <= MAX_ORDER_VERSION)
            .and_then(NonZeroU64::new)?;
        let mut binding = self.binding.lock();
        if binding.venue_order_id != Some(venue_order_id) {
            return None;
        }

        let previous = binding.order_version;
        binding.order_version = previous.max(Some(version));
        previous.map(NonZeroU64::get)
    }

    pub(crate) fn shares_submission(&self, other: &Self) -> bool {
        let nonce = self.binding.lock().submission_nonce;
        nonce.is_some() && nonce == other.binding.lock().submission_nonce
    }

    fn accepted_was_emitted(&self) -> bool {
        self.accepted_emitted.load(Ordering::Acquire)
    }

    fn claim_accepted_emission(&self) -> bool {
        let mut binding = self.binding.lock();
        if binding.create_resolution == CreateResolution::Rejected {
            return false;
        }

        binding.create_resolution = CreateResolution::Confirmed;
        drop(binding);
        !self.accepted_emitted.swap(true, Ordering::AcqRel)
    }

    fn submission_is_pending(&self, client_order_index: i64, nonce: i64) -> bool {
        if self.client_order_index != client_order_index {
            return false;
        }

        let binding = self.binding.lock();
        binding.submission_nonce == Some(nonce)
            && binding.create_resolution == CreateResolution::Pending
    }

    fn confirm_submission(&self, client_order_index: i64, nonce: i64) -> bool {
        if self.client_order_index != client_order_index {
            return false;
        }

        let mut binding = self.binding.lock();
        if binding.submission_nonce != Some(nonce)
            || binding.create_resolution == CreateResolution::Rejected
        {
            return false;
        }

        binding.create_resolution = CreateResolution::Confirmed;
        true
    }

    fn reject_submission(
        &self,
        client_order_index: i64,
        nonce: i64,
        connection_epoch: Option<(&AtomicU64, u64)>,
    ) -> bool {
        if self.client_order_index != client_order_index {
            return false;
        }

        let mut binding = self.binding.lock();
        if binding.submission_nonce != Some(nonce)
            || binding.create_resolution != CreateResolution::Pending
        {
            return false;
        }

        binding.create_resolution = CreateResolution::Rejected;
        if connection_epoch
            .is_some_and(|(current, expected)| current.load(Ordering::Acquire) != expected)
        {
            binding.create_resolution = CreateResolution::Pending;
            return false;
        }

        true
    }
}

pub(crate) fn fills_for_order<'a>(
    report: &'a OrderStatusReport,
    fills: impl IntoIterator<Item = &'a FillReport>,
) -> impl Iterator<Item = &'a FillReport> {
    fills.into_iter().filter(move |fill| {
        fill.venue_order_id == report.venue_order_id
            && fill.account_id == report.account_id
            && fill.instrument_id == report.instrument_id
            && Some(fill.order_side) == report.order_side
    })
}

pub(crate) const TX_EXPIRY_CLOCK_MARGIN_MS: i64 = 5_000;

/// In-flight sendTx awaiting a venue response.
///
/// Every signed sendTx (create, cancel, modify, `update_leverage`) enqueues an
/// entry keyed by the signed `tx_hash`, which the venue echoes in its ACK.
/// Responses that carry the hash remove their matching entry directly;
/// responses without one fall back to FIFO-head attribution, so the queue
/// order still matches the send order. The `kind` records whether the entry
/// has an originating Nautilus order that should receive a typed
/// order event on a venue rejection.
#[derive(Clone, Debug)]
pub(crate) struct PendingSendTx {
    pub(crate) batch_id: Option<String>,
    pub(crate) connection_epoch: u64,
    pub(crate) kind: PendingSendTxKind,
    pub(crate) submitted_at: UnixNanos,
    pub(crate) expected_delay_ms: u64,
    pub(crate) nonce: i64,
    pub(crate) nonce_hold_until: Option<i64>,
    pub(crate) nonce_allocation_id: u64,
    pub(crate) api_key_index: u8,
    pub(crate) tx_hash: String,
}

impl PendingSendTx {
    pub(crate) fn remaining_delay_ms(&self, now: UnixNanos) -> u64 {
        let elapsed_ms =
            now.as_u64().saturating_sub(self.submitted_at.as_u64()) / NANOSECONDS_IN_MILLISECOND;
        self.expected_delay_ms.saturating_sub(elapsed_ms)
    }
}

#[derive(Clone, Debug)]
struct AckedDelayedTx {
    pending: PendingSendTx,
    exec_until_ms: i64,
    reprobe_spawned: bool,
}

/// What kind of sendTx is sitting at this queue position, and whether the
/// consumption loop has anything cloid-bound to roll back on rejection.
#[derive(Clone, Debug)]
pub(crate) enum PendingSendTxKind {
    /// Create-order submit. On rejection: emit `OrderRejected`, evict the
    /// `cloid_map` slot, and forget the order identity.
    Create {
        command_id: Option<UUID4>,
        order: Box<OrderAny>,
        client_order_index: i64,
    },
    /// One native grouped transaction owning all of its order identities.
    CreateGroup {
        command_id: Option<UUID4>,
        orders: Vec<(OrderAny, i64)>,
    },
    /// Cancel-order submit. An implicit OCO peer has no command ID.
    Cancel {
        command_id: Option<UUID4>,
        emit_cancel_rejected: bool,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: Option<VenueOrderId>,
    },
    /// Modify-order submit. Emit a denial if not sent, or a rejection on a venue refusal.
    Modify {
        command_id: UUID4,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: Option<VenueOrderId>,
    },
    /// Non-order sendTx, such as update-leverage. Tracked for FIFO alignment
    /// so the venue's ACK or rejection pops the correct head.
    Other,
}

impl PendingSendTxKind {
    pub(crate) fn is_binary_option(&self) -> bool {
        match self {
            Self::Create { order, .. } => {
                product_type_from_instrument_id(&order.instrument_id())
                    == Some(LighterProductType::BinaryOptions)
            }
            Self::CreateGroup { orders, .. } => orders.iter().any(|(order, _)| {
                product_type_from_instrument_id(&order.instrument_id())
                    == Some(LighterProductType::BinaryOptions)
            }),
            Self::Cancel { instrument_id, .. } | Self::Modify { instrument_id, .. } => {
                product_type_from_instrument_id(instrument_id)
                    == Some(LighterProductType::BinaryOptions)
            }
            Self::Other => false,
        }
    }

    fn ioc_create(&self) -> Option<(&OrderAny, i64)> {
        let Self::Create {
            order,
            client_order_index,
            ..
        } = self
        else {
            return None;
        };

        (!order.is_post_only()
            && (order.order_type() == OrderType::Market
                || (order.order_type() == OrderType::Limit
                    && order.time_in_force() == TimeInForce::Ioc)))
            .then_some((order.as_ref(), *client_order_index))
    }

    pub(crate) fn is_ioc_create_for(
        &self,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
    ) -> bool {
        self.ioc_create().is_some_and(|(order, _)| {
            order.instrument_id() == instrument_id && order.client_order_id() == client_order_id
        })
    }

    pub(crate) fn create_command_id(&self) -> Option<UUID4> {
        match self {
            Self::Create { command_id, .. } | Self::CreateGroup { command_id, .. } => *command_id,
            _ => None,
        }
    }

    pub(crate) fn creates(&self) -> impl Iterator<Item = (&OrderAny, i64)> {
        let (single, grouped) = match self {
            Self::Create {
                order,
                client_order_index,
                ..
            } => (Some((order.as_ref(), *client_order_index)), &[][..]),
            Self::CreateGroup { orders, .. } => (None, orders.as_slice()),
            _ => (None, &[][..]),
        };

        single
            .into_iter()
            .chain(grouped.iter().map(|(order, index)| (order, *index)))
    }
}

/// Max probing attempts when [`WsDispatchState::register_cloid`] detects a
/// collision on the derived `client_order_index`. The 31-bit space makes a
/// collision improbable at session scale; bounding the probe ensures that a
/// degenerate seed never spins indefinitely while still leaving headroom.
pub(crate) const CLOID_INDEX_PROBE_LIMIT: usize = 16;

const CLOID_INDEX_MAX: u32 = 0x7fff_ffff;

/// Maximum terminal orders and trade ids retained for reconnect replay.
const REPLAY_CACHE_CAPACITY: usize = 100_000;

#[derive(Clone, Debug)]
struct RetiredOrderIdentity {
    cloid: ClientOrderId,
    identity: OrderIdentity,
}

#[derive(Debug)]
struct RetiredOrderCache {
    inner: Mutex<RetiredOrderCacheInner>,
    capacity: usize,
}

#[derive(Debug)]
struct RetiredOrderCacheInner {
    by_index: AHashMap<i64, AHashMap<Option<VenueOrderId>, (RetiredOrderIdentity, u64)>>,
    by_cloid: AHashMap<ClientOrderId, (i64, Option<VenueOrderId>)>,
    publications: AHashSet<ClientOrderId>,
    queue: VecDeque<(i64, Option<VenueOrderId>, u64)>,
    next_seq: u64,
}

impl RetiredOrderCache {
    fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(RetiredOrderCacheInner {
                by_index: AHashMap::with_capacity(capacity),
                by_cloid: AHashMap::with_capacity(capacity),
                publications: AHashSet::new(),
                queue: VecDeque::with_capacity(capacity),
                next_seq: 0,
            }),
            capacity,
        }
    }

    fn insert(&self, cloid: ClientOrderId, identity: OrderIdentity) {
        let index = identity.client_order_index;
        let venue_order_id = identity.venue_order_id();
        let binding = (index, venue_order_id);
        let mut inner = self.inner.lock();
        if identity.has_publication() {
            inner.publications.insert(cloid);
        } else {
            inner.publications.remove(&cloid);
        }

        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.wrapping_add(1);
        if let Some((old_index, old_venue_order_id)) = inner.by_cloid.get(&cloid).copied()
            && (old_index, old_venue_order_id) != binding
        {
            let remove_index = inner.by_index.get_mut(&old_index).is_some_and(|bindings| {
                bindings.remove(&old_venue_order_id);
                bindings.is_empty()
            });

            if remove_index {
                inner.by_index.remove(&old_index);
            }
        }

        let replaced = inner.by_index.entry(index).or_default().insert(
            venue_order_id,
            (RetiredOrderIdentity { cloid, identity }, seq),
        );

        if let Some((old, _)) = replaced
            && old.cloid != cloid
        {
            inner.by_cloid.remove(&old.cloid);
            inner.publications.remove(&old.cloid);
        }

        inner.by_cloid.insert(cloid, binding);
        inner.queue.push_back((index, venue_order_id, seq));
        while inner.queue.len() > self.capacity
            && let Some((old_index, old_venue_order_id, old_seq)) = inner.queue.pop_front()
        {
            let removed = inner.by_index.get_mut(&old_index).and_then(|bindings| {
                if bindings.get(&old_venue_order_id).map(|(_, seq)| *seq) != Some(old_seq) {
                    return None;
                }

                let (old, _) = bindings.remove(&old_venue_order_id)?;
                Some((old.cloid, bindings.is_empty()))
            });

            if let Some((old_cloid, remove_index)) = removed {
                inner.by_cloid.remove(&old_cloid);
                inner.publications.remove(&old_cloid);
                if remove_index {
                    inner.by_index.remove(&old_index);
                }

                log::debug!(
                    "Evicting retired Lighter order identity at replay-cache capacity: cloid={old_cloid}, client_order_index={old_index}",
                );
            }
        }
    }

    fn cloid_for_venue(&self, index: i64, venue_order_id: VenueOrderId) -> Option<ClientOrderId> {
        self.inner
            .lock()
            .by_index
            .get(&index)?
            .get(&Some(venue_order_id))
            .map(|(retired, _)| retired.cloid)
    }

    fn identity_for_cloid(&self, cloid: &ClientOrderId) -> Option<OrderIdentity> {
        let inner = self.inner.lock();
        let (index, venue_order_id) = inner.by_cloid.get(cloid)?;
        inner
            .by_index
            .get(index)
            .and_then(|bindings| bindings.get(venue_order_id))
            .map(|(retired, _)| retired.identity.clone())
    }

    fn track_publication(&self, cloid: ClientOrderId, identity: &OrderIdentity) {
        let mut inner = self.inner.lock();
        if let Some((index, venue)) = inner.by_cloid.get(&cloid)
            && inner.by_index[index]
                .get(venue)
                .is_some_and(|(retired, _)| {
                    Arc::ptr_eq(&retired.identity.binding, &identity.binding)
                })
        {
            inner.publications.insert(cloid);
        }
    }

    fn any_publication(
        &self,
        mut predicate: impl FnMut(&ClientOrderId, &OrderIdentity) -> bool,
    ) -> bool {
        let mut inner = self.inner.lock();
        let RetiredOrderCacheInner {
            by_index,
            by_cloid,
            publications,
            ..
        } = &mut *inner;
        let mut found = false;
        publications.retain(|cloid| {
            let (index, venue) = by_cloid[cloid];
            let identity = &by_index[&index][&venue].0.identity;
            if !found {
                found = predicate(cloid, identity);
            }

            identity.has_publication()
        });

        found
    }

    fn contains_index(&self, index: i64) -> bool {
        self.inner.lock().by_index.contains_key(&index)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TradeDedupSource {
    Live,
    LiveUnowned(UnownedTrade),
    Reconciliation,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UnownedTrade {
    pub(crate) fill: Arc<FillReport>,
    pub(crate) paired_status: Option<Arc<OrderStatusReport>>,
    pub(crate) position_before: Option<Decimal>,
}

impl UnownedTrade {
    pub(crate) fn signed_qty(&self) -> Decimal {
        fill_signed_qty(&self.fill)
    }
}

pub(crate) fn fill_signed_qty(fill: &FillReport) -> Decimal {
    let qty = fill.last_qty.as_decimal();
    match fill.order_side {
        OrderSide::Buy => qty,
        OrderSide::Sell => -qty,
    }
}

impl TradeDedupSource {
    pub(crate) fn is_live(&self) -> bool {
        !matches!(self, Self::Reconciliation)
    }
}

#[derive(Debug, Default)]
pub(crate) struct UnownedOrder {
    pub(crate) native_qty: Decimal,
    pub(crate) booked_qty: Decimal,
    pub(crate) pending_status: Option<Arc<OrderStatusReport>>,
}

type UnownedOrderKey = (VenueOrderId, InstrumentId, Option<OrderSide>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingOrderAction {
    Modify,
    Cancel,
    CancelUnmarked,
}

impl PendingOrderAction {
    pub(crate) fn cancel(emit_cancel_rejected: bool) -> Self {
        if emit_cancel_rejected {
            Self::Cancel
        } else {
            Self::CancelUnmarked
        }
    }
}

#[derive(Debug)]
struct PendingOrderActionState {
    action: PendingOrderAction,
    submission: Option<PendingCancel>,
    modify: Option<PendingModify>,
    cancel_commands: Vec<(UUID4, PendingOrderAction)>,
    cancel_ambiguous: bool,
}

impl PendingOrderActionState {
    fn refresh_action(&mut self) -> bool {
        let action = self
            .submission
            .as_ref()
            .map(|_| self.action)
            .or_else(|| self.cancel_commands.last().map(|(_, action)| *action))
            .or_else(|| self.modify.as_ref().map(|_| PendingOrderAction::Modify));

        if let Some(action) = action {
            self.action = action;
            true
        } else {
            false
        }
    }
}

// Pending state owns the probe lifetime, including waits for REST quota
#[derive(Debug)]
struct PendingCancel {
    command_id: UUID4,
    identity: (u64, i64),
    cancellation: DropGuard,
}

#[derive(Debug)]
struct PendingModify {
    command_id: UUID4,
    shape: Option<OrderShapeSnapshot>,
    order_version: Option<u64>,
    submission: Option<(u64, i64)>,
    transaction: Option<PendingSendTx>,
    executed: bool,
    probe_exhausted: bool,
    terminal_recovery_requested: bool,
}

#[derive(Debug, Default)]
pub(crate) struct DeferredOrderEvents {
    pub(crate) order: Option<LighterOrder>,
    pub(crate) fills: Vec<OrderFilled>,
    pub(crate) fill_sequence: AHashMap<TradeId, u64>,
    pub(crate) recovery_epoch: Option<u64>,
    observed_filled_qty: Decimal,
    observed_trade_ids: AHashSet<TradeId>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ObservedChildFill {
    Order(Decimal),
    Trade(TradeId),
}

#[derive(Debug)]
pub(crate) struct PendingTerminal {
    pub(crate) order: LighterOrder,
    pub(crate) event: Option<ParsedOrderEvent>,
    pub(crate) retry_at: Instant,
    pub(crate) attempts: usize,
}

impl PendingTerminal {
    pub(crate) fn requires_complete_fills(&self) -> bool {
        self.event.is_none()
    }
}

impl DeferredOrderEvents {
    pub(crate) fn record_child_recovery_fills(&mut self, observed: ObservedChildFill) {
        match observed {
            ObservedChildFill::Order(filled_qty) => {
                self.observed_filled_qty = self.observed_filled_qty.max(filled_qty);
            }
            ObservedChildFill::Trade(trade_id) => {
                self.observed_trade_ids.insert(trade_id);
            }
        }

        if self
            .order
            .as_ref()
            .is_some_and(|order| self.conflicts_with_child_fills(order))
        {
            self.order = None;
        }
    }

    pub(crate) fn child_recovery_has_fills(&self) -> bool {
        self.observed_filled_qty > Decimal::ZERO
            || !self.observed_trade_ids.is_empty()
            || !self.fills.is_empty()
            || self
                .order
                .as_ref()
                .is_some_and(|order| !order.filled_base_amount.is_zero())
    }

    pub(crate) fn child_fill_evidence_pending(
        &self,
        filled_qty: Decimal,
        mut has_trade: impl FnMut(&TradeId) -> bool,
    ) -> bool {
        self.observed_filled_qty > filled_qty
            || self.observed_trade_ids.iter().any(|id| !has_trade(id))
    }

    pub(crate) fn store_order(&mut self, order: &LighterOrder) {
        if !self.conflicts_with_child_fills(order)
            && self
                .order
                .as_ref()
                .is_none_or(|prior| !prior.status.is_terminal())
        {
            self.order = Some(order.clone());
        }
    }

    fn conflicts_with_child_fills(&self, order: &LighterOrder) -> bool {
        order.status.is_terminal()
            && (order.filled_base_amount < self.observed_filled_qty
                || (order.filled_base_amount.is_zero() && !self.observed_trade_ids.is_empty()))
    }
}

#[derive(Debug)]
struct TradeDedupCache {
    inner: Mutex<TradeDedupCacheInner>,
    capacity: usize,
}

#[derive(Debug)]
struct TradeDedupCacheInner {
    entries: AHashMap<TradeId, (TradeDedupSource, u64)>,
    queue: VecDeque<(TradeId, u64)>,
    next_seq: u64,
}

impl TradeDedupCache {
    fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(TradeDedupCacheInner {
                entries: AHashMap::with_capacity(capacity),
                queue: VecDeque::with_capacity(capacity),
                next_seq: 0,
            }),
            capacity,
        }
    }

    fn insert(&self, trade_id: TradeId, source: TradeDedupSource) -> Option<TradeDedupSource> {
        let mut inner = self.inner.lock();
        if let Some((existing, _)) = inner.entries.get_mut(&trade_id) {
            if matches!(source, TradeDedupSource::Reconciliation)
                && matches!(existing, TradeDedupSource::LiveUnowned(_))
            {
                return Some(std::mem::replace(existing, TradeDedupSource::Live));
            }

            return Some(existing.clone());
        }

        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.wrapping_add(1);
        inner.entries.insert(trade_id, (source, seq));
        inner.queue.push_back((trade_id, seq));
        while inner.queue.len() > self.capacity
            && let Some((old_trade_id, old_seq)) = inner.queue.pop_front()
        {
            if inner.entries.get(&old_trade_id).map(|(_, seq)| *seq) == Some(old_seq) {
                inner.entries.remove(&old_trade_id);
                log::debug!(
                    "Evicting Lighter trade id at replay-cache capacity: trade_id={old_trade_id}",
                );
            }
        }

        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VenueOrderBinding {
    Local(VenueOrderId),
    Observed(VenueOrderId),
}

impl VenueOrderBinding {
    fn venue_order_id(self) -> VenueOrderId {
        match self {
            Self::Local(id) | Self::Observed(id) => id,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PositionSnapshotCoverage {
    pub(crate) perp: Option<AHashSet<i64>>,
    pub(crate) bo: Option<AHashSet<i64>>,
}

impl PositionSnapshotCoverage {
    pub(crate) fn covers_market(&self, market_id: i64, is_bo: bool) -> bool {
        let skipped = if is_bo { &self.bo } else { &self.perp };
        skipped
            .as_ref()
            .is_some_and(|skipped| !skipped.contains(&market_id))
    }

    pub(crate) fn is_complete_unscoped(&self, binary_options_enabled: bool) -> bool {
        let perp_complete = self.perp.as_ref().is_some_and(|skipped| skipped.is_empty());
        if binary_options_enabled {
            perp_complete && self.bo.as_ref().is_some_and(|skipped| skipped.is_empty())
        } else {
            perp_complete
        }
    }

    pub(crate) fn mark_market_skipped(&mut self, market_id: i64, is_bo: bool) {
        let skipped = if is_bo { &mut self.bo } else { &mut self.perp };
        if let Some(set) = skipped.as_mut() {
            set.insert(market_id);
        }
    }
}

#[derive(Debug, Default)]
struct ProductPositionState {
    reports: AHashMap<InstrumentId, PositionStatusReport>,
    skipped_market_ids: Option<AHashSet<i64>>,
}

impl ProductPositionState {
    fn clear(&mut self) {
        self.reports.clear();
        self.skipped_market_ids = None;
    }

    fn replace(
        &mut self,
        reports: &[PositionStatusReport],
        retained: &[InstrumentId],
        skipped_market_ids: &[i64],
    ) -> Vec<InstrumentId> {
        let removed = replace_position_reports(&mut self.reports, reports, retained);
        self.skipped_market_ids = Some(skipped_market_ids.iter().copied().collect());
        removed
    }

    fn apply_update(
        &mut self,
        reports: &[PositionStatusReport],
        closed: &[InstrumentId],
        covered_market_ids: &[i64],
        skipped_market_ids: &[i64],
    ) -> Vec<InstrumentId> {
        let removed = update_position_reports(&mut self.reports, reports, closed);

        if let Some(skipped) = self.skipped_market_ids.as_mut() {
            for market_id in covered_market_ids {
                skipped.remove(market_id);
            }

            skipped.extend(skipped_market_ids.iter().copied());
        }

        removed
    }
}

#[derive(Debug, Default)]
struct PositionSnapshot {
    perp: ProductPositionState,
    bo: ProductPositionState,
}

/// Per-client WebSocket dispatch state.
///
/// Clones share state between the consumption loop and order-action methods
/// through per-field `Arc`s.
///
/// # Account State
///
/// Account and position queries use WebSocket snapshots because Lighter has no
/// equivalent REST snapshots. Connection readiness waits for every account stream's
/// first frame.
///
/// - **Snapshot consistency**: Position reports and coverage share one lock to keep
///   reconciliation from combining data from different frames.
/// - **Query scope**: Mass-status queries visit account-active markets to avoid a
///   full-market REST quota bottleneck.
///
/// # Order Lifecycle
///
/// - **Identity updates**: Create identity replacement and generation-checked
///   sequencer-rejection cleanup share a lock.
/// - **Pending actions**: Venue frames and reconciliation reports cannot bypass
///   a pending action's confirming event or rejection.
/// - **Shape changes**: Snapshots distinguish modifications from venue echoes,
///   reconnect replay, and partial-fill updates. `OrderAccepted` seeds the snapshot;
///   `OrderUpdated` refreshes it.
/// - **Response attribution**: Pending submissions retain attribution when sendTx
///   errors lack correlation fields.
///
/// # Replay Protection
///
/// - **Retired identities**: Late trade frames and reconnect replay retain attribution.
///   Client indices remain reserved while their retired entries are retained.
/// - **Fills**: Trade deduplication spans live frames, reconnect replay, and HTTP
///   reconciliation to prevent duplicate fills.
/// - **Triggers**: Trigger deduplication suppresses repeated `Ready` frames after
///   an order triggers.
#[derive(Clone, Debug)]
pub(crate) struct WsDispatchState {
    pub(crate) cloid_map: Arc<DashMap<i64, ClientOrderId>>,
    retired_orders: Arc<RetiredOrderCache>,
    pub(crate) venue_id_map: Arc<DashMap<ClientOrderId, VenueOrderBinding>>,
    pub(crate) nonce_manager: Arc<NonceManager>,
    last_account_state: Arc<Mutex<Option<AccountState>>>,
    pub(crate) active_markets: Arc<DashSet<i64>>,
    position_snapshot: Arc<Mutex<PositionSnapshot>>,
    pub(crate) order_identities: Arc<DashMap<ClientOrderId, OrderIdentity>>,
    order_restorations: Arc<DashMap<VenueOrderId, OrderAny>>,
    create_registry: Arc<Mutex<()>>,
    seen_trade_ids: Arc<TradeDedupCache>,
    pub(crate) unowned_orders:
        Arc<Mutex<FifoCacheMap<UnownedOrderKey, UnownedOrder, REPLAY_CACHE_CAPACITY>>>,
    pub(crate) startup_evidence_changed: Arc<tokio::sync::Notify>,
    triggered_emitted: Arc<DashSet<ClientOrderId>>,
    order_snapshots: Arc<DashMap<ClientOrderId, OrderShapeSnapshot>>,
    pub(crate) order_events: Arc<Mutex<AHashMap<ClientOrderId, DeferredOrderEvents>>>,
    pub(crate) terminals_pending: Arc<Mutex<AHashMap<ClientOrderId, PendingTerminal>>>,
    pub(crate) terminals_recover: Arc<tokio::sync::Notify>,
    fill_sequence: Arc<AtomicU64>,
    pending_order_actions: Arc<DashMap<ClientOrderId, PendingOrderActionState>>,
    ambiguous_cancels: Arc<DashSet<ClientOrderId>>,
    unanswered_creates: Arc<Mutex<UnansweredCreates>>,
    acked_delayed_txs: Arc<Mutex<Vec<AckedDelayedTx>>>,
    delayed_exec_until_ms: Arc<Mutex<AHashMap<(i64, u8), i64>>>,
    pub(crate) pending_sendtx: Arc<Mutex<VecDeque<PendingSendTx>>>,
    pub(crate) account_streams_ready: Arc<AccountStreamsReady>,
    pub(crate) bo_collateral: Arc<BinaryOptionCollateralLedger>,
    pub(crate) bo_settlement: Arc<Mutex<BinaryOptionCloseBarrier>>,
}

type UnansweredCreates = AHashMap<(u8, i64), Vec<PendingSendTx>>;

/// Compact snapshot of the mutable shape of a tracked order used by the
/// consumption loop to detect real modifies vs unchanged echoes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderShapeSnapshot {
    pub(crate) quantity: Quantity,
    pub(crate) price: Option<Price>,
    pub(crate) trigger_price: Option<Price>,
}

/// Fixed seed for the cloid hasher. Pinned at module load so the same
/// `ClientOrderId` always hashes to the same venue-side `client_order_index`
/// across operations, reconnects, AND fresh client instances after a
/// process restart. The seed must not change without coordinated cache
/// invalidation: if the engine restarts and recovers an order whose cloid
/// hashed to index N under the old seed, the new instance must derive the
/// same N to find that order via REST lookup.
static CLOID_HASHER: LazyLock<RandomState> = LazyLock::new(|| {
    RandomState::with_seeds(
        0x4c49_4748_5445_5253, // "LIGHTERS"
        0x434c_4f49_445f_4853, // "CLOID_HS"
        0x4e41_5554_494c_5553, // "NAUTILUS"
        0x5f4c_4f4f_4b5f_5550, // "_LOOK_UP"
    )
});

/// First-frame readiness flags for the five account-scoped WebSocket streams.
///
/// `connect()` blocks until every flag is set so strategies cannot race the
/// venue's initial frames. Lighter has no REST endpoint for account/position
/// state, so the WS frames are the only ground truth: returning before they
/// land risks `venue_id_map` and the position cache being empty on the first
/// strategy action.
#[derive(Debug)]
pub(crate) struct AccountStreamsReady {
    orders: AtomicBool,
    trades: AtomicBool,
    positions: AtomicBool,
    assets: AtomicBool,
    user_stats: AtomicBool,
    notify: tokio::sync::Notify,
}

impl AccountStreamsReady {
    pub(crate) fn new() -> Self {
        Self {
            orders: AtomicBool::new(false),
            trades: AtomicBool::new(false),
            positions: AtomicBool::new(false),
            assets: AtomicBool::new(false),
            user_stats: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    /// Reset every flag so a fresh connect attempt starts with no streams
    /// marked. Use before re-subscribing on a new WebSocket session.
    pub(crate) fn reset(&self) {
        self.orders.store(false, Ordering::Release);
        self.trades.store(false, Ordering::Release);
        self.positions.store(false, Ordering::Release);
        self.assets.store(false, Ordering::Release);
        self.user_stats.store(false, Ordering::Release);
    }

    /// Mark the `account_all_orders` stream as having delivered a frame.
    /// Idempotent: only the first call logs and notifies waiters.
    pub(crate) fn mark_orders(&self) {
        self.mark("orders", &self.orders);
    }

    /// Mark the `account_all_trades` stream as having delivered a frame.
    /// Idempotent: only the first call logs and notifies waiters.
    pub(crate) fn mark_trades(&self) {
        self.mark("trades", &self.trades);
    }

    /// Mark the `account_all_positions` stream as having delivered a frame.
    /// Idempotent: only the first call logs and notifies waiters.
    pub(crate) fn mark_positions(&self) {
        self.mark("positions", &self.positions);
    }

    /// Mark the `account_all_assets` stream as having delivered a frame.
    /// Idempotent: only the first call logs and notifies waiters.
    pub(crate) fn mark_assets(&self) {
        self.mark("assets", &self.assets);
    }

    /// Mark the `user_stats` stream as having delivered a frame.
    /// Idempotent: only the first call logs and notifies waiters.
    pub(crate) fn mark_user_stats(&self) {
        self.mark("user_stats", &self.user_stats);
    }

    fn mark(&self, name: &str, flag: &AtomicBool) {
        if !flag.swap(true, Ordering::AcqRel) {
            log::debug!("Lighter {name}: first frame received");
            self.notify.notify_waiters();
        }
    }

    /// Returns `true` once every account stream has delivered a frame.
    pub(crate) fn all_ready(&self) -> bool {
        self.orders.load(Ordering::Acquire)
            && self.trades.load(Ordering::Acquire)
            && self.positions.load(Ordering::Acquire)
            && self.assets.load(Ordering::Acquire)
            && self.user_stats.load(Ordering::Acquire)
    }

    fn pending(&self) -> Vec<&'static str> {
        let mut pending = Vec::new();
        if !self.orders.load(Ordering::Acquire) {
            pending.push("orders");
        }

        if !self.trades.load(Ordering::Acquire) {
            pending.push("trades");
        }

        if !self.positions.load(Ordering::Acquire) {
            pending.push("positions");
        }

        if !self.assets.load(Ordering::Acquire) {
            pending.push("assets");
        }

        if !self.user_stats.load(Ordering::Acquire) {
            pending.push("user_stats");
        }

        pending
    }

    /// Wait until every account stream has delivered a frame, or `timeout`
    /// elapses. Warns at 5s ticks with the list of pending streams; logs a
    /// success line with the total wait when all five have landed.
    pub(crate) async fn await_all(&self, timeout: Duration) -> anyhow::Result<()> {
        let start = Instant::now();
        let warn_interval = Duration::from_secs(5);
        let mut next_warn = start + warn_interval;

        loop {
            // Register interest before re-checking so a mark between the
            // `all_ready` test and the `.await` is still observed; with
            // `notify_waiters` the registration guarantees future notifies
            // reach us.
            let waiter = self.notify.notified();
            tokio::pin!(waiter);
            waiter.as_mut().enable();

            if self.all_ready() {
                log::debug!(
                    "All Lighter account streams ready in {:.1}s",
                    start.elapsed().as_secs_f64(),
                );
                return Ok(());
            }

            let now = Instant::now();
            let elapsed = now.duration_since(start);
            if elapsed >= timeout {
                anyhow::bail!(
                    "Timeout after {:.1}s awaiting Lighter account streams: pending={:?}",
                    timeout.as_secs_f64(),
                    self.pending(),
                );
            }

            // `elapsed < timeout` is established by the bail above, so the
            // subtraction never underflows. Use `saturating_sub` anyway to
            // satisfy `clippy::unchecked-time-subtraction`.
            let until_timeout = timeout.saturating_sub(elapsed);
            let until_warn = next_warn.saturating_duration_since(now);
            let wait = until_timeout.min(until_warn);

            let _ = time::timeout(wait, waiter).await;

            if !self.all_ready() && Instant::now() >= next_warn {
                log::warn!(
                    "Still awaiting Lighter account streams after {}s: pending={:?}",
                    start.elapsed().as_secs(),
                    self.pending(),
                );
                next_warn += warn_interval;
            }
        }
    }
}

impl WsDispatchState {
    /// Construct a fresh dispatch state with empty translation tables and a
    /// default-window nonce manager.
    pub(crate) fn new() -> Self {
        Self {
            cloid_map: Arc::new(DashMap::new()),
            retired_orders: Arc::new(RetiredOrderCache::new(REPLAY_CACHE_CAPACITY)),
            venue_id_map: Arc::new(DashMap::new()),
            nonce_manager: Arc::new(NonceManager::default()),
            last_account_state: Arc::new(Mutex::new(None)),
            active_markets: Arc::new(DashSet::new()),
            position_snapshot: Arc::new(Mutex::new(PositionSnapshot::default())),
            order_identities: Arc::new(DashMap::new()),
            order_restorations: Arc::new(DashMap::new()),
            create_registry: Arc::new(Mutex::new(())),
            seen_trade_ids: Arc::new(TradeDedupCache::new(REPLAY_CACHE_CAPACITY)),
            unowned_orders: Arc::new(Mutex::new(FifoCacheMap::new())),
            startup_evidence_changed: Arc::new(tokio::sync::Notify::new()),
            triggered_emitted: Arc::new(DashSet::new()),
            order_snapshots: Arc::new(DashMap::new()),
            order_events: Arc::new(Mutex::new(AHashMap::new())),
            terminals_pending: Arc::new(Mutex::new(AHashMap::new())),
            terminals_recover: Arc::new(tokio::sync::Notify::new()),
            fill_sequence: Arc::new(AtomicU64::new(0)),
            pending_order_actions: Arc::new(DashMap::new()),
            ambiguous_cancels: Arc::new(DashSet::new()),
            unanswered_creates: Arc::new(Mutex::new(AHashMap::new())),
            acked_delayed_txs: Arc::new(Mutex::new(Vec::new())),
            delayed_exec_until_ms: Arc::new(Mutex::new(AHashMap::new())),
            pending_sendtx: Arc::new(Mutex::new(VecDeque::new())),
            account_streams_ready: Arc::new(AccountStreamsReady::new()),
            bo_collateral: Arc::new(BinaryOptionCollateralLedger::new()),
            bo_settlement: Arc::new(Mutex::new(BinaryOptionCloseBarrier::default())),
        }
    }

    /// Append a submit to the FIFO pending-sendTx queue.
    ///
    /// No stale-entry pruning: silently dropping entries would misattribute
    /// a late venue ACK to the next-head. In normal operation ACKs arrive in
    /// milliseconds; sustained queue growth indicates a stuck WS read loop.
    pub(crate) fn enqueue_pending_sendtx(&self, pending: PendingSendTx) {
        self.record_pending_sendtx_metadata(&pending);
        self.pending_sendtx.lock().push_back(pending);
    }

    fn record_pending_sendtx_metadata(&self, pending: &PendingSendTx) {
        for (order, _) in pending.kind.creates() {
            self.mark_order_submission(&order.client_order_id(), pending.nonce);
        }

        if let PendingSendTxKind::Modify {
            client_order_id,
            command_id,
            ..
        } = pending.kind
            && let Some(mut state) = self.pending_order_actions.get_mut(&client_order_id)
            && let Some(modify) = state.modify.as_mut()
            && modify.command_id == command_id
            && modify.submission == Some((pending.connection_epoch, pending.nonce))
        {
            modify.transaction = Some(pending.clone());
        }
    }

    /// Pop a pending entry only when it is the sole possible match.
    ///
    /// Lighter does not always echo `tx_hash`. With two or more transactions
    /// in flight, FIFO attribution is unsafe because responses may arrive out
    /// of order.
    pub(crate) fn pop_pending_sendtx_if_only(
        &self,
        connection_epoch: u64,
    ) -> Option<PendingSendTx> {
        let mut queue = self.pending_sendtx.lock();
        Self::pop_pending_sendtx_locked(&mut queue, connection_epoch, None)
    }

    /// Pop the sole pending entry only if its `submitted_at` is within
    /// `max_age_ms + expected_delay_ms` of `now`.
    pub(crate) fn pop_pending_sendtx_if_only_within(
        &self,
        connection_epoch: u64,
        now: UnixNanos,
        max_age_ms: u64,
    ) -> Option<PendingSendTx> {
        let mut queue = self.pending_sendtx.lock();
        let position = Self::only_pending_sendtx_pos(&queue, connection_epoch)?;
        let pending = &queue[position];
        let effective_age_ms = max_age_ms.saturating_add(pending.expected_delay_ms);
        let cutoff_ns = now
            .as_u64()
            .saturating_sub(effective_age_ms.saturating_mul(NANOSECONDS_IN_MILLISECOND));

        if pending.submitted_at.as_u64() < cutoff_ns {
            return None;
        }

        queue.remove(position)
    }

    /// Atomically computes the effective delay for `(account_index, pending.api_key_index)` and
    /// enqueues `pending` while holding `pending_sendtx`, so a concurrent ACK delay extension
    /// cannot land between deadline inheritance and queue insertion.
    pub(crate) fn enqueue_pending_sendtx_with_delay(
        &self,
        account_index: i64,
        mut pending: PendingSendTx,
        now_ms: i64,
        own_delay_ms: u64,
    ) -> u64 {
        let mut queue = self.pending_sendtx.lock();
        let expected_delay_ms = self.reserve_api_key_delay_ms(
            account_index,
            pending.api_key_index,
            now_ms,
            own_delay_ms,
        );
        pending.expected_delay_ms = expected_delay_ms;
        self.record_pending_sendtx_metadata(&pending);
        queue.push_back(pending);
        expected_delay_ms
    }

    /// Computes the effective delay for a new transaction on `(account_index, api_key_index)`,
    /// incorporating any head-of-line delay from an earlier delayed transaction on the same key.
    pub(crate) fn reserve_api_key_delay_ms(
        &self,
        account_index: i64,
        api_key_index: u8,
        now_ms: i64,
        own_delay_ms: u64,
    ) -> u64 {
        let mut deadlines = self.delayed_exec_until_ms.lock();
        let key = (account_index, api_key_index);
        let head_of_line_ms = deadlines
            .get(&key)
            .copied()
            .map_or(0, |until| until.saturating_sub(now_ms).max(0) as u64);
        if own_delay_ms > 0 {
            let own_until = now_ms.saturating_add(own_delay_ms as i64);
            let entry = deadlines.entry(key).or_insert(own_until);
            *entry = (*entry).max(own_until);
        } else if head_of_line_ms == 0 {
            deadlines.remove(&key);
        }

        own_delay_ms.max(head_of_line_ms)
    }

    fn update_api_key_delay_until_ms(
        &self,
        account_index: i64,
        api_key_index: u8,
        exec_until_ms: i64,
    ) {
        let mut deadlines = self.delayed_exec_until_ms.lock();
        let entry = deadlines
            .entry((account_index, api_key_index))
            .or_insert(exec_until_ms);
        *entry = (*entry).max(exec_until_ms);
    }

    /// Atomically pops an acknowledged `sendTx` entry and, when it carried or received a taker
    /// delay, records its delayed execution hold and extends any higher-nonce entries queued on
    /// the same API key while still holding `pending_sendtx`.
    pub(crate) fn ack_pending_sendtx_with_delay(
        &self,
        account_index: Option<i64>,
        connection_epoch: u64,
        tx_hash: Option<&str>,
        predicted_execution_time_ms: Option<i64>,
        now: UnixNanos,
        max_delay_ms: u64,
    ) -> Option<PendingSendTx> {
        let mut queue = self.pending_sendtx.lock();
        let mut pending = Self::pop_pending_sendtx_locked(&mut queue, connection_epoch, tx_hash)?;

        self.apply_acked_tx_delay_locked(
            &mut queue,
            account_index,
            &mut pending,
            predicted_execution_time_ms,
            now,
            max_delay_ms,
        );

        Some(pending)
    }

    fn only_pending_sendtx_pos(
        queue: &VecDeque<PendingSendTx>,
        connection_epoch: u64,
    ) -> Option<usize> {
        let mut matches = queue
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.connection_epoch == connection_epoch);
        let (pos, entry) = matches.next()?;
        if entry.batch_id.is_some() || matches.next().is_some() {
            return None;
        }

        Some(pos)
    }

    fn pop_pending_sendtx_locked(
        queue: &mut VecDeque<PendingSendTx>,
        connection_epoch: u64,
        tx_hash: Option<&str>,
    ) -> Option<PendingSendTx> {
        let pos = match tx_hash {
            Some(hash) => queue.iter().position(|entry| {
                entry.connection_epoch == connection_epoch && tx_hash_matches(&entry.tx_hash, hash)
            })?,
            None => Self::only_pending_sendtx_pos(queue, connection_epoch)?,
        };

        queue.remove(pos)
    }

    fn apply_acked_tx_delay_locked(
        &self,
        queue: &mut VecDeque<PendingSendTx>,
        account_index: Option<i64>,
        pending: &mut PendingSendTx,
        predicted_execution_time_ms: Option<i64>,
        now: UnixNanos,
        max_delay_ms: u64,
    ) {
        if pending.nonce_hold_until.is_none() {
            return;
        }

        let effective_now = now.max(pending.submitted_at);
        let now_ms = effective_now.as_millis() as i64;
        let remaining_ms = pending.remaining_delay_ms(effective_now);

        let has_delayed_queued_predecessor = queue.iter().any(|q| {
            q.api_key_index == pending.api_key_index
                && q.nonce < pending.nonce
                && (q.expected_delay_ms > 0 || q.kind.is_binary_option())
        });

        let mut txs = self.acked_delayed_txs.lock();
        let expiry_cutoff_ms = now_ms.saturating_sub(TX_EXPIRY_CLOCK_MARGIN_MS);

        let predecessor_exec_until_ms = txs
            .iter()
            .filter(|entry| {
                entry.pending.api_key_index == pending.api_key_index
                    && entry.pending.nonce < pending.nonce
                    && self.is_acked_delayed_tx_held(entry, expiry_cutoff_ms)
            })
            .map(|entry| entry.exec_until_ms)
            .max();

        // Scope taker-delay tracking to binary option transactions and any higher-nonce
        // transaction queued behind a delayed predecessor on the same API key so pure
        // perpetual and spot traffic is unaffected by venue/local clock skew.
        let delay_eligible = pending.kind.is_binary_option()
            || pending.expected_delay_ms > 0
            || has_delayed_queued_predecessor
            || predecessor_exec_until_ms.is_some();

        if !delay_eligible {
            return;
        }

        let predicted_ms = predicted_execution_time_ms.map_or(0, |pred| {
            pred.saturating_sub(now_ms).clamp(0, max_delay_ms as i64) as u64
        });

        let effective_delay_ms = remaining_ms.max(predicted_ms).min(max_delay_ms);

        let effective_delay_ms = predecessor_exec_until_ms.map_or(effective_delay_ms, |pred| {
            let pred_ms = pred.saturating_sub(now_ms).clamp(0, max_delay_ms as i64) as u64;
            effective_delay_ms.max(pred_ms)
        });

        if pending.expected_delay_ms == 0
            && effective_delay_ms == 0
            && !has_delayed_queued_predecessor
            && predecessor_exec_until_ms.is_none()
        {
            return;
        }

        let exec_until_ms = now_ms.saturating_add(effective_delay_ms as i64);

        if effective_delay_ms > 0 {
            if let Some(account_index) = account_index {
                self.update_api_key_delay_until_ms(
                    account_index,
                    pending.api_key_index,
                    exec_until_ms,
                );
            }

            Self::extend_queued_api_key_delays_locked(
                queue,
                pending.api_key_index,
                pending.nonce,
                exec_until_ms,
                max_delay_ms,
            );
            Self::extend_acked_api_key_delays_locked(
                &mut txs,
                pending.api_key_index,
                pending.nonce,
                exec_until_ms,
            );
        }

        pending.submitted_at = effective_now;
        pending.expected_delay_ms = effective_delay_ms;

        self.insert_acked_delayed_tx_locked(&mut txs, pending.clone(), exec_until_ms, now_ms);
    }

    fn extend_queued_api_key_delays_locked(
        queue: &mut VecDeque<PendingSendTx>,
        api_key_index: u8,
        after_nonce: i64,
        exec_until_ms: i64,
        max_delay_ms: u64,
    ) {
        for queued in &mut *queue {
            if queued.api_key_index == api_key_index && queued.nonce > after_nonce {
                let queued_ms = queued.submitted_at.as_millis() as i64;
                let needed_ms = exec_until_ms
                    .saturating_sub(queued_ms)
                    .clamp(0, max_delay_ms as i64) as u64;
                queued.expected_delay_ms = queued.expected_delay_ms.max(needed_ms);
            }
        }
    }

    fn extend_acked_api_key_delays_locked(
        txs: &mut [AckedDelayedTx],
        api_key_index: u8,
        after_nonce: i64,
        exec_until_ms: i64,
    ) {
        for entry in txs {
            if entry.pending.api_key_index == api_key_index && entry.pending.nonce > after_nonce {
                entry.exec_until_ms = entry.exec_until_ms.max(exec_until_ms);
            }
        }
    }

    fn insert_acked_delayed_tx_locked(
        &self,
        txs: &mut Vec<AckedDelayedTx>,
        pending: PendingSendTx,
        exec_until_ms: i64,
        now_ms: i64,
    ) {
        if !self.is_acked_delayed_tx_unresolved(&pending) {
            return;
        }

        let expiry_cutoff_ms = now_ms.saturating_sub(TX_EXPIRY_CLOCK_MARGIN_MS);
        txs.retain(|entry| {
            self.is_acked_delayed_tx_held(entry, expiry_cutoff_ms)
                && !tx_hash_matches(&entry.pending.tx_hash, &pending.tx_hash)
        });

        txs.push(AckedDelayedTx {
            pending,
            exec_until_ms,
            reprobe_spawned: false,
        });
    }

    pub(crate) fn take_acked_delayed_txs_to_probe(
        &self,
        disconnected_epoch: u64,
        now_ms: i64,
    ) -> Vec<(PendingSendTx, i64)> {
        let mut txs = self.acked_delayed_txs.lock();
        let expiry_cutoff_ms = now_ms.saturating_sub(TX_EXPIRY_CLOCK_MARGIN_MS);
        txs.retain(|entry| self.is_acked_delayed_tx_held(entry, expiry_cutoff_ms));

        let mut to_probe = Vec::new();

        for entry in &mut *txs {
            if entry.pending.connection_epoch == disconnected_epoch && !entry.reprobe_spawned {
                entry.reprobe_spawned = true;
                to_probe.push((entry.pending.clone(), entry.exec_until_ms));
            }
        }

        to_probe
    }

    pub(crate) fn has_active_delayed_nonce_hold(
        &self,
        api_key_index: u8,
        next_nonce: i64,
        expiry_cutoff_ms: i64,
    ) -> bool {
        self.max_active_delayed_nonce_hold(api_key_index, expiry_cutoff_ms)
            .is_some_and(|nonce| nonce >= next_nonce)
    }

    pub(crate) fn max_active_delayed_nonce_hold(
        &self,
        api_key_index: u8,
        expiry_cutoff_ms: i64,
    ) -> Option<i64> {
        let mut txs = self.acked_delayed_txs.lock();
        txs.retain(|entry| self.is_acked_delayed_tx_held(entry, expiry_cutoff_ms));

        txs.iter()
            .filter(|entry| entry.pending.api_key_index == api_key_index)
            .map(|entry| entry.pending.nonce)
            .max()
    }

    pub(crate) fn release_acked_delayed_nonce(
        &self,
        api_key_index: u8,
        nonce: i64,
        tx_hash: &str,
    ) -> bool {
        let mut released_pending = false;
        let mut pending = self.pending_sendtx.lock();
        for entry in pending.iter_mut() {
            if entry.api_key_index == api_key_index
                && entry.nonce == nonce
                && tx_hash_matches(&entry.tx_hash, tx_hash)
                && (entry.expected_delay_ms > 0 || entry.kind.is_binary_option())
            {
                entry.nonce_hold_until = None;
                entry.expected_delay_ms = 0;
                released_pending = true;
            }
        }

        self.acked_delayed_txs.lock().retain(|entry| {
            !(entry.pending.api_key_index == api_key_index
                && entry.pending.nonce == nonce
                && tx_hash_matches(&entry.pending.tx_hash, tx_hash))
        });

        released_pending
    }

    pub(crate) fn tx_delayed_exec_until_ms(&self, tx_hash: &str) -> Option<i64> {
        let pending_until = self
            .pending_sendtx
            .lock()
            .iter()
            .find(|entry| entry.expected_delay_ms > 0 && tx_hash_matches(&entry.tx_hash, tx_hash))
            .map(|entry| {
                let submitted_ms = entry.submitted_at.as_millis() as i64;
                submitted_ms.saturating_add(entry.expected_delay_ms as i64)
            });

        let acked_until = self
            .acked_delayed_txs
            .lock()
            .iter()
            .find(|entry| tx_hash_matches(&entry.pending.tx_hash, tx_hash))
            .map(|entry| entry.exec_until_ms);

        match (pending_until, acked_until) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    pub(crate) fn clear_acked_delayed_txs(&self) {
        self.acked_delayed_txs.lock().clear();
        self.delayed_exec_until_ms.lock().clear();
    }

    fn is_acked_delayed_tx_held(&self, entry: &AckedDelayedTx, expiry_cutoff_ms: i64) -> bool {
        entry
            .pending
            .nonce_hold_until
            .is_some_and(|expiry| expiry >= expiry_cutoff_ms)
            && self.is_acked_delayed_tx_unresolved(&entry.pending)
    }

    fn is_acked_delayed_tx_unresolved(&self, pending: &PendingSendTx) -> bool {
        match &pending.kind {
            PendingSendTxKind::Create { .. } | PendingSendTxKind::CreateGroup { .. } => {
                pending.kind.creates().any(|(order, index)| {
                    self.create_submission_is_pending(
                        &order.client_order_id(),
                        index,
                        pending.nonce,
                    )
                })
            }
            // Modify, Cancel, and account-wide cancel-all nonces remain held until explicit
            // tx resolution (`release_acked_delayed_nonce` / definitive modify completion),
            // venue nextNonce advancement, or signed tx expiry (`nonce_hold_until`) so neither
            // pre-promotion ACKs nor unrelated target-order fills drop the nonce hold
            PendingSendTxKind::Modify { .. }
            | PendingSendTxKind::Cancel { .. }
            | PendingSendTxKind::Other => true,
        }
    }

    /// Remove a pending entry by its signed transaction hash
    /// (case-insensitive hex comparison, optional `0x` prefix tolerated).
    /// The venue echoes the hash the client computed at signing time, so a
    /// match is exact attribution regardless of queue position.
    pub(crate) fn remove_pending_sendtx_by_hash(
        &self,
        connection_epoch: u64,
        tx_hash: &str,
    ) -> Option<PendingSendTx> {
        let mut queue = self.pending_sendtx.lock();
        Self::pop_pending_sendtx_locked(&mut queue, connection_epoch, Some(tx_hash))
    }

    pub(crate) fn release_pending_nonce(&self, api_key_index: u8, nonce: i64, tx_hash: &str) {
        self.release_acked_delayed_nonce(api_key_index, nonce, tx_hash);

        if let Some(pending) = self.pending_sendtx.lock().iter_mut().find(|pending| {
            pending.api_key_index == api_key_index
                && pending.nonce == nonce
                && tx_hash_matches(&pending.tx_hash, tx_hash)
        }) {
            self.release_nonce_hold(pending);
        }
    }

    pub(crate) fn release_nonce_hold(&self, pending: &mut PendingSendTx) {
        if let Some((order, client_order_index)) = pending.kind.ioc_create()
            && let Some(identity) = self.order_identities.get(&order.client_order_id())
            && identity.client_order_index == client_order_index
        {
            let mut binding = identity.binding.lock();
            if binding.submission_nonce == Some(pending.nonce) {
                binding.require_venue_order_id = true;
            }
        }

        pending.nonce_hold_until = None;
    }

    pub(crate) fn take_pending_sendtx(&self) -> Vec<PendingSendTx> {
        std::mem::take(&mut *self.pending_sendtx.lock()).into()
    }

    pub(crate) fn retain_unanswered_creates(&self, drained: Vec<PendingSendTx>) {
        let is_unresolved = |tx: &PendingSendTx| {
            tx.kind.creates().next().is_some()
                && tx.kind.creates().all(|(order, index)| {
                    self.create_submission_is_pending(&order.client_order_id(), index, tx.nonce)
                })
        };

        let mut unanswered = self.unanswered_creates.lock();
        unanswered.retain(|_, txs| {
            txs.retain(is_unresolved);
            !txs.is_empty()
        });

        for tx in drained.into_iter().filter(is_unresolved) {
            unanswered
                .entry((tx.api_key_index, tx.nonce))
                .or_default()
                .push(tx);
        }
    }

    pub(crate) fn take_unanswered_creates(
        &self,
        api_key_index: u8,
        nonce: i64,
    ) -> Vec<PendingSendTx> {
        self.unanswered_creates
            .lock()
            .remove(&(api_key_index, nonce))
            .unwrap_or_default()
    }

    pub(crate) fn has_other_unanswered_create(
        &self,
        api_key_index: u8,
        nonce: i64,
        tx_hash: &str,
    ) -> bool {
        self.unanswered_creates
            .lock()
            .get(&(api_key_index, nonce))
            .is_some_and(|txs| txs.iter().any(|tx| !tx_hash_matches(&tx.tx_hash, tx_hash)))
    }

    pub(crate) fn clear_unanswered_creates(&self) {
        self.unanswered_creates.lock().clear();
    }

    /// First-time check for an `OrderTriggered` event for `cloid`. Returns
    /// `true` if `cloid` has not yet emitted `Triggered` and inserts it.
    pub(crate) fn mark_triggered_emitted(&self, cloid: ClientOrderId) -> bool {
        if let Some(identity) = self.order_identity(&cloid) {
            return !identity.triggered_emitted.swap(true, Ordering::AcqRel);
        }

        self.triggered_emitted.insert(cloid)
    }

    /// Returns `true` if `OrderTriggered` has already fired for `cloid`.
    pub(crate) fn triggered_was_emitted(&self, cloid: &ClientOrderId) -> bool {
        self.triggered_emitted.contains(cloid)
            || self
                .order_identity(cloid)
                .is_some_and(|identity| identity.triggered_emitted.load(Ordering::Acquire))
    }

    /// Read the last-known order shape for `cloid`, if any.
    pub(crate) fn snapshot_for(&self, cloid: &ClientOrderId) -> Option<OrderShapeSnapshot> {
        self.order_snapshots.get(cloid).map(|e| e.value().clone())
    }

    /// Replace the stored order-shape snapshot for `cloid`.
    pub(crate) fn store_snapshot(&self, cloid: ClientOrderId, snapshot: OrderShapeSnapshot) {
        if let Some(identity) = self.order_identity(&cloid) {
            let mut binding = identity.binding.lock();
            binding.trigger_price = snapshot.trigger_price.or(binding.trigger_price);
        }

        self.order_snapshots.insert(cloid, snapshot);
    }

    pub(crate) fn set_pending_modify_action(&self, cmd: &ModifyOrder) -> bool {
        let mut state = self
            .pending_order_actions
            .entry(cmd.client_order_id)
            .or_insert(PendingOrderActionState {
                action: PendingOrderAction::Modify,
                submission: None,
                modify: None,
                cancel_commands: Vec::new(),
                cancel_ambiguous: false,
            });

        if state.modify.is_some() || state.action != PendingOrderAction::Modify {
            return false;
        }

        state.modify = Some(PendingModify {
            command_id: cmd.command_id,
            shape: None,
            order_version: None,
            submission: None,
            transaction: None,
            executed: false,
            probe_exhausted: false,
            terminal_recovery_requested: false,
        });

        true
    }

    pub(crate) fn has_pending_modify(&self, cloid: &ClientOrderId) -> bool {
        self.pending_order_actions
            .get(cloid)
            .is_some_and(|state| state.modify.is_some())
    }

    pub(crate) fn position_modify_pending(
        &self,
        identity: &OrderIdentity,
        except: Option<&ClientOrderId>,
    ) -> bool {
        let same_position = |other: &OrderIdentity| {
            other.strategy_id == identity.strategy_id
                && other.instrument_id == identity.instrument_id
        };

        let mut contended = Vec::new();

        for state in self.pending_order_actions.iter() {
            let cloid = state.key();
            if Some(cloid) == except || state.modify.is_none() {
                continue;
            }

            // A blocking lookup would hold the action shard across an identity lock
            match self.order_identities.try_get(cloid) {
                TryResult::Present(other) if same_position(&other) => return true,
                TryResult::Locked => contended.push(*cloid),
                _ => {}
            }
        }

        contended.into_iter().any(|cloid| {
            let matches = self
                .order_identities
                .get(&cloid)
                .is_some_and(|other| same_position(&other));
            matches && self.has_pending_modify(&cloid)
        })
    }

    pub(crate) fn pending_modify_shape(&self, cloid: &ClientOrderId) -> Option<OrderShapeSnapshot> {
        self.pending_order_actions.get(cloid).and_then(|state| {
            state
                .modify
                .as_ref()
                .and_then(|modify| modify.shape.clone())
        })
    }

    pub(crate) fn pending_modify_order_version(&self, cloid: &ClientOrderId) -> Option<u64> {
        self.pending_order_actions.get(cloid).and_then(|state| {
            state
                .modify
                .as_ref()
                .and_then(|modify| modify.order_version)
        })
    }

    pub(crate) fn set_pending_modify_shape(
        &self,
        cmd: &ModifyOrder,
        shape: OrderShapeSnapshot,
        order_version: Option<u64>,
    ) {
        if let Some(mut state) = self.pending_order_actions.get_mut(&cmd.client_order_id)
            && let Some(modify) = state.modify.as_mut()
            && modify.command_id == cmd.command_id
        {
            modify.shape = Some(shape);
            modify.order_version = order_version;
        }
    }

    pub(crate) fn set_pending_modify_nonce(
        &self,
        cloid: &ClientOrderId,
        command_id: UUID4,
        connection_epoch: u64,
        nonce: i64,
    ) {
        if let Some(mut state) = self.pending_order_actions.get_mut(cloid)
            && let Some(modify) = state.modify.as_mut()
            && modify.command_id == command_id
        {
            modify.submission = Some((connection_epoch, nonce));
        }
    }

    pub(crate) fn pending_modify_nonce(&self, cloid: &ClientOrderId) -> Option<(u64, i64)> {
        self.pending_order_actions
            .get(cloid)
            .and_then(|state| state.modify.as_ref().and_then(|modify| modify.submission))
    }

    pub(crate) fn pending_modify_by_hash(&self, hash: &str) -> Option<PendingSendTx> {
        self.pending_order_actions.iter().find_map(|state| {
            state
                .modify
                .as_ref()?
                .transaction
                .as_ref()
                .filter(|tx| tx_hash_matches(&tx.tx_hash, hash))
                .cloned()
        })
    }

    pub(crate) fn set_pending_modify_executed(
        &self,
        cloid: &ClientOrderId,
        pending: &PendingSendTx,
    ) {
        self.update_pending_modify(cloid, pending, |modify| modify.executed = true);
    }

    pub(crate) fn pending_modify_executed(&self, cloid: &ClientOrderId) -> Option<PendingSendTx> {
        self.pending_order_actions.get(cloid).and_then(|state| {
            let modify = state.modify.as_ref()?;
            modify
                .executed
                .then(|| modify.transaction.clone())
                .flatten()
        })
    }

    pub(crate) fn mark_modify_probe_exhausted(&self, cloid: &ClientOrderId, tx: &PendingSendTx) {
        self.update_pending_modify(cloid, tx, |modify| modify.probe_exhausted = true);
    }

    pub(crate) fn request_terminal_modify_recovery(&self, cloid: &ClientOrderId) -> bool {
        if let Some(mut state) = self.pending_order_actions.get_mut(cloid)
            && let Some(modify) = state.modify.as_mut()
            && modify.probe_exhausted
            && modify.transaction.is_some()
        {
            modify.terminal_recovery_requested = true;
            return true;
        }

        false
    }

    pub(crate) fn terminal_modify_recoveries(
        &self,
        immediate: bool,
        stopping: bool,
    ) -> Vec<(ClientOrderId, PendingSendTx)> {
        let mut recoveries: Vec<_> = self
            .pending_order_actions
            .iter()
            .filter_map(|state| {
                let modify = state.modify.as_ref().filter(|modify| {
                    modify.terminal_recovery_requested
                        || (immediate && (modify.probe_exhausted || stopping))
                })?;

                Some((*state.key(), modify.transaction.clone()?))
            })
            .collect();

        recoveries.sort_unstable_by_key(|(cloid, _)| *cloid);
        recoveries
    }

    pub(crate) fn clear_terminal_modify_recovery_request(
        &self,
        cloid: &ClientOrderId,
        tx: &PendingSendTx,
    ) {
        self.update_pending_modify(cloid, tx, |modify| {
            modify.terminal_recovery_requested = false;
        });
    }

    fn update_pending_modify(
        &self,
        cloid: &ClientOrderId,
        tx: &PendingSendTx,
        update: impl FnOnce(&mut PendingModify),
    ) {
        if let Some(mut state) = self.pending_order_actions.get_mut(cloid)
            && let Some(modify) = state.modify.as_mut()
            && modify.submission == Some((tx.connection_epoch, tx.nonce))
            && modify
                .transaction
                .as_ref()
                .is_some_and(|pending| pending.tx_hash == tx.tx_hash)
        {
            update(modify);
        }
    }

    pub(crate) fn clear_pending_modify_if_nonce(
        &self,
        cloid: &ClientOrderId,
        connection_epoch: u64,
        nonce: i64,
    ) -> bool {
        self.clear_pending_modify_matching(cloid, true, |modify| {
            modify.submission == Some((connection_epoch, nonce))
        })
        .is_some()
    }

    pub(crate) fn clear_unconfirmed_modify_if_nonce(
        &self,
        cloid: &ClientOrderId,
        connection_epoch: u64,
        nonce: i64,
    ) -> bool {
        self.clear_pending_modify_matching(cloid, false, |modify| {
            !modify.executed && modify.submission == Some((connection_epoch, nonce))
        })
        .is_some()
    }

    pub(crate) fn clear_pending_modify_if_command(
        &self,
        cloid: &ClientOrderId,
        command_id: UUID4,
    ) -> bool {
        self.bo_collateral.rollback_modify(cloid, command_id);
        self.clear_pending_modify_matching(cloid, true, |modify| modify.command_id == command_id)
            .is_some()
    }

    pub(crate) fn clear_pending_modify_if_update(
        &self,
        cloid: &ClientOrderId,
        quantity: Quantity,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) -> Option<UUID4> {
        self.clear_pending_modify_matching(cloid, true, |modify| {
            modify.order_version.is_none()
                && modify.shape.as_ref()
                    == Some(&OrderShapeSnapshot {
                        quantity,
                        price,
                        trigger_price,
                    })
        })
    }

    fn clear_pending_modify_matching(
        &self,
        cloid: &ClientOrderId,
        release_delayed_hold: bool,
        matches: impl FnOnce(&PendingModify) -> bool,
    ) -> Option<UUID4> {
        let (submission, command_id) = {
            let Entry::Occupied(mut entry) = self.pending_order_actions.entry(*cloid) else {
                return None;
            };

            if !entry.get().modify.as_ref().is_some_and(matches) {
                return None;
            }

            let submission = entry.get().modify.as_ref().and_then(|m| m.submission);
            let command_id = entry.get().modify.as_ref().map(|m| m.command_id);
            if entry.get().action == PendingOrderAction::Modify {
                entry.remove();
            } else {
                entry.get_mut().modify = None;
            }

            (submission, command_id)
        };

        if let Some(command_id) = command_id {
            self.bo_collateral.rollback_modify(cloid, command_id);
        }

        if release_delayed_hold && let Some((connection_epoch, nonce)) = submission {
            self.acked_delayed_txs.lock().retain(|entry| {
                !(entry.pending.connection_epoch == connection_epoch
                    && entry.pending.nonce == nonce
                    && matches!(
                        entry.pending.kind,
                        PendingSendTxKind::Modify {
                            client_order_id,
                            ..
                        } if client_order_id == *cloid
                    ))
            });
        }

        command_id
    }

    pub(crate) fn pending_order_action(&self, cloid: &ClientOrderId) -> Option<PendingOrderAction> {
        self.pending_order_actions
            .get(cloid)
            .map(|entry| entry.action)
    }

    pub(crate) fn register_cancel_command(
        &self,
        cloid: ClientOrderId,
        command_id: UUID4,
        emit_cancel_rejected: bool,
    ) {
        let _events = self.order_events.lock();
        let action = PendingOrderAction::cancel(emit_cancel_rejected);

        let mut state =
            self.pending_order_actions
                .entry(cloid)
                .or_insert(PendingOrderActionState {
                    action,
                    submission: None,
                    modify: None,
                    cancel_commands: Vec::new(),
                    cancel_ambiguous: false,
                });

        if !state
            .cancel_commands
            .iter()
            .any(|(id, _)| *id == command_id)
        {
            state.cancel_commands.push((command_id, action));
        }

        state.refresh_action();
    }

    pub(crate) fn clear_pending_cancel_if_command(
        &self,
        cloid: &ClientOrderId,
        command_id: UUID4,
    ) -> bool {
        let Entry::Occupied(mut entry) = self.pending_order_actions.entry(*cloid) else {
            return false;
        };

        let mut removed = false;

        if let Some(index) = entry
            .get()
            .cancel_commands
            .iter()
            .position(|(id, _)| *id == command_id)
        {
            entry.get_mut().cancel_commands.remove(index);
            removed = true;
        }

        if entry
            .get()
            .submission
            .as_ref()
            .is_some_and(|submission| submission.command_id == command_id)
        {
            entry.get_mut().submission = None;
            removed = true;
        }

        if !removed {
            return false;
        }

        if !entry.get_mut().refresh_action() {
            entry.remove();
        }

        true
    }

    pub(crate) fn promote_pending_cancel(
        &self,
        cloid: &ClientOrderId,
        command_id: UUID4,
        connection_epoch: u64,
        nonce: i64,
        emit_cancel_rejected: bool,
    ) -> bool {
        let _events = self.order_events.lock();

        let Entry::Occupied(mut entry) = self.pending_order_actions.entry(*cloid) else {
            return false;
        };

        let Some(index) = entry
            .get()
            .cancel_commands
            .iter()
            .position(|(id, _)| *id == command_id)
        else {
            return false;
        };

        entry.get_mut().cancel_commands.remove(index);
        let state = entry.get_mut();
        if state
            .submission
            .as_ref()
            .is_some_and(|existing| existing.command_id != command_id)
        {
            state.cancel_ambiguous = true;
        }

        state.action = PendingOrderAction::cancel(emit_cancel_rejected);
        state.submission = Some(PendingCancel {
            command_id,
            identity: (connection_epoch, nonce),
            cancellation: CancellationToken::new().drop_guard(),
        });

        true
    }

    pub(crate) fn pending_cancel_nonce(&self, cloid: &ClientOrderId) -> Option<(u64, i64)> {
        self.pending_cancel_identity(cloid)
            .map(|(_, identity)| identity)
    }

    pub(crate) fn pending_cancel_identity(
        &self,
        cloid: &ClientOrderId,
    ) -> Option<(UUID4, (u64, i64))> {
        self.pending_order_actions
            .get(cloid)
            .filter(|state| {
                matches!(
                    state.action,
                    PendingOrderAction::Cancel | PendingOrderAction::CancelUnmarked
                )
            })
            .and_then(|state| {
                state
                    .submission
                    .as_ref()
                    .map(|submission| (submission.command_id, submission.identity))
            })
    }

    pub(crate) fn pending_cancel_token(
        &self,
        cloid: &ClientOrderId,
        connection_epoch: u64,
        nonce: i64,
    ) -> Option<CancellationToken> {
        self.pending_order_actions
            .get(cloid)
            .filter(|state| {
                matches!(
                    state.action,
                    PendingOrderAction::Cancel | PendingOrderAction::CancelUnmarked
                )
            })
            .and_then(|state| {
                state
                    .submission
                    .as_ref()
                    .filter(|submission| submission.identity == (connection_epoch, nonce))
                    .map(|submission| submission.cancellation.token().clone())
            })
    }

    pub(crate) fn stop_cancel_probes_before(&self, connection_epoch: u64) {
        // Keep submission identities for reconciliation after stopping old probes
        for state in self.pending_order_actions.iter() {
            if let Some(submission) = state.submission.as_ref()
                && submission.identity.0 < connection_epoch
            {
                submission.cancellation.token().cancel();
            }
        }
    }

    pub(crate) fn clear_pending_cancel_if_nonce(
        &self,
        cloid: &ClientOrderId,
        connection_epoch: u64,
        nonce: i64,
    ) -> bool {
        let Entry::Occupied(mut entry) = self.pending_order_actions.entry(*cloid) else {
            return false;
        };

        if entry
            .get()
            .submission
            .as_ref()
            .map(|submission| submission.identity)
            != Some((connection_epoch, nonce))
        {
            return false;
        }

        entry.get_mut().submission = None;
        if !entry.get_mut().refresh_action() {
            entry.remove();
        }

        true
    }

    pub(crate) fn mark_cancel_ambiguous(&self, cloid: &ClientOrderId) {
        self.ambiguous_cancels.insert(*cloid);

        if let Some(mut state) = self.pending_order_actions.get_mut(cloid) {
            state.cancel_ambiguous = true;
        }
    }

    pub(crate) fn take_unambiguous_cancel_command(&self, cloid: &ClientOrderId) -> Option<UUID4> {
        let had_unattributed_cancel = self.ambiguous_cancels.remove(cloid).is_some();

        let has_unattributed_sendtx_cancel = self.pending_sendtx.lock().iter().any(|tx| {
            matches!(
                &tx.kind,
                PendingSendTxKind::Cancel {
                    client_order_id,
                    command_id: None,
                    ..
                } if client_order_id == cloid
            )
        });

        let Entry::Occupied(mut entry) = self.pending_order_actions.entry(*cloid) else {
            return None;
        };

        let has_distinct_queued_cancel =
            entry.get().submission.as_ref().is_some_and(|submission| {
                entry
                    .get()
                    .cancel_commands
                    .iter()
                    .any(|(id, _)| *id != submission.command_id)
            });

        let command_id = if entry.get().cancel_ambiguous
            || had_unattributed_cancel
            || has_distinct_queued_cancel
            || has_unattributed_sendtx_cancel
        {
            None
        } else {
            entry
                .get()
                .submission
                .as_ref()
                .map(|submission| submission.command_id)
        };

        let state = entry.get_mut();
        state.submission = None;
        state.cancel_commands.clear();
        state.cancel_ambiguous = false;

        if !state.refresh_action() {
            entry.remove();
        }

        command_id
    }

    pub(crate) fn clear_pending_order_action(&self, cloid: &ClientOrderId) {
        self.pending_order_actions.remove(cloid);
        self.ambiguous_cancels.remove(cloid);
    }

    /// Register identity context for an order the client just dispatched.
    /// The consumption loop reads this to decide whether to emit typed events.
    pub(crate) fn register_order_identity(&self, cloid: ClientOrderId, identity: OrderIdentity) {
        self.order_identities.insert(cloid, identity);
    }

    /// Register the client index and identity for one create as one registry operation.
    pub(crate) fn register_create_identity(&self, order: &OrderAny) -> anyhow::Result<i64> {
        let _guard = self.create_registry.lock();
        let cloid = order.client_order_id();
        let client_order_index =
            self.register_cloid(self.derive_client_order_index(&cloid), cloid)?;
        self.register_order_identity(
            cloid,
            OrderIdentity::new(
                order.instrument_id(),
                order.strategy_id(),
                order.order_side(),
                order.order_type(),
                client_order_index,
            )
            .with_order(order),
        );
        Ok(client_order_index)
    }

    pub(crate) fn mark_order_submission(&self, cloid: &ClientOrderId, nonce: i64) {
        if let Some(identity) = self.order_identities.get(cloid) {
            identity.mark_submission(nonce);
        }
    }

    pub(crate) fn create_submission_is_pending(
        &self,
        cloid: &ClientOrderId,
        client_order_index: i64,
        nonce: i64,
    ) -> bool {
        self.order_identities
            .get(cloid)
            .is_some_and(|identity| identity.submission_is_pending(client_order_index, nonce))
    }

    pub(crate) fn confirm_create_submission(
        &self,
        cloid: &ClientOrderId,
        client_order_index: i64,
        nonce: i64,
    ) -> bool {
        let _guard = self.create_registry.lock();
        self.order_identities
            .get(cloid)
            .is_some_and(|identity| identity.confirm_submission(client_order_index, nonce))
    }

    pub(crate) fn observe_create_submission(
        &self,
        cloid: &ClientOrderId,
        client_order_index: i64,
        nonce: i64,
        venue_order_id: VenueOrderId,
    ) -> bool {
        let _guard = self.create_registry.lock();

        let Some(identity) = self
            .order_identities
            .get(cloid)
            .map(|entry| entry.value().clone())
        else {
            return false;
        };

        if !identity.confirm_submission(client_order_index, nonce)
            || !identity.bind_venue_order_id(venue_order_id)
        {
            return false;
        }

        self.venue_id_map
            .insert(*cloid, VenueOrderBinding::Local(venue_order_id));
        true
    }

    /// Atomically claim and remove the exact submitted create generation.
    pub(crate) fn reject_create_submission(
        &self,
        cloid: &ClientOrderId,
        client_order_index: i64,
        nonce: i64,
        connection_epoch: Option<(&AtomicU64, u64)>,
    ) -> bool {
        let _guard = self.create_registry.lock();

        let Some(identity) = self
            .order_identities
            .get(cloid)
            .map(|entry| entry.value().clone())
        else {
            return false;
        };

        if !identity.reject_submission(client_order_index, nonce, connection_epoch) {
            return false;
        }

        let removed = self
            .order_identities
            .remove_if(cloid, |_, current| {
                Arc::ptr_eq(&current.binding, &identity.binding)
            })
            .is_some();

        if !removed {
            return false;
        }

        self.cloid_map
            .remove_if(&client_order_index, |_, current| current == cloid);
        self.venue_id_map.remove(cloid);
        self.triggered_emitted.remove(cloid);
        self.order_snapshots.remove(cloid);
        self.clear_pending_order_action(cloid);
        self.bo_collateral.release_local_order(cloid);
        true
    }

    /// Drop the identity entry for `cloid` after a terminal event or
    /// failed dispatch.
    pub(crate) fn forget_order_identity(&self, cloid: &ClientOrderId) {
        self.order_identities.remove(cloid);
        self.triggered_emitted.remove(cloid);
        self.order_snapshots.remove(cloid);
        self.clear_pending_order_action(cloid);
        self.bo_collateral.release_local_order(cloid);
    }

    /// Move a terminal order from active maps into the bounded replay cache.
    pub(crate) fn retire_order_identity(&self, cloid: &ClientOrderId) {
        self.clear_pending_order_action(cloid);
        self.bo_collateral.release_local_order(cloid);

        let Entry::Occupied(entry) = self.order_identities.entry(*cloid) else {
            return;
        };

        self.retired_orders.insert(*cloid, entry.get().clone());
        let identity = entry.remove();
        self.cloid_map
            .remove_if(&identity.client_order_index, |_, current| current == cloid);
        self.venue_id_map.remove(cloid);
        self.triggered_emitted.remove(cloid);
        self.order_snapshots.remove(cloid);
    }

    /// Resolve active first, then terminal replay identity.
    pub(crate) fn order_identity(&self, cloid: &ClientOrderId) -> Option<OrderIdentity> {
        self.order_identities
            .get(cloid)
            .map(|entry| entry.value().clone())
            .or_else(|| self.retired_orders.identity_for_cloid(cloid))
    }

    pub(crate) fn any_order_identity(
        &self,
        mut predicate: impl FnMut(&ClientOrderId, &OrderIdentity, bool) -> bool,
    ) -> bool {
        if self
            .order_identities
            .iter()
            .any(|entry| predicate(entry.key(), entry.value(), false))
        {
            return true;
        }

        self.retired_orders
            .inner
            .lock()
            .by_index
            .values()
            .any(|bindings| {
                bindings
                    .values()
                    .any(|(retired, _)| predicate(&retired.cloid, &retired.identity, true))
            })
    }

    pub(crate) fn any_order_publication(
        &self,
        mut predicate: impl FnMut(&ClientOrderId, &OrderIdentity) -> bool,
    ) -> bool {
        self.order_identities
            .iter()
            .any(|entry| predicate(entry.key(), entry.value()))
            || self.retired_orders.any_publication(predicate)
    }

    pub(crate) fn publish_update(
        &self,
        cloid: ClientOrderId,
        identity: &OrderIdentity,
        event_id: UUID4,
    ) {
        identity.publish_update(event_id);
        self.track_retired_publication(cloid, identity);
    }

    pub(crate) fn publish_fill(&self, identity: &OrderIdentity, fill: &OrderFilled) -> bool {
        if !identity.publish_fill(fill) {
            return false;
        }

        self.track_retired_publication(fill.client_order_id, identity);
        true
    }

    pub(crate) fn publish_child(
        &self,
        cloid: ClientOrderId,
        identity: &OrderIdentity,
        report: &OrderStatusReport,
        trade_ids: Vec<TradeId>,
    ) {
        identity.publish_child(report, trade_ids);
        self.track_retired_publication(cloid, identity);
        self.retire_order_identity(&cloid);
    }

    pub(crate) fn preserve_closing_fill_publication(
        &self,
        identity: &OrderIdentity,
        fill: &OrderFilled,
    ) {
        identity.preserve_closing_fill_publication(fill.trade_id);
        self.track_retired_publication(fill.client_order_id, identity);
    }

    fn track_retired_publication(&self, cloid: ClientOrderId, identity: &OrderIdentity) {
        if !self
            .order_identities
            .get(&cloid)
            .is_some_and(|active| Arc::ptr_eq(&active.binding, &identity.binding))
        {
            self.retired_orders.track_publication(cloid, identity);
        }
    }

    pub(crate) fn defer_fill(&self, deferred: &mut DeferredOrderEvents, fill: OrderFilled) {
        if !deferred
            .fills
            .iter()
            .any(|prior| prior.trade_id == fill.trade_id)
        {
            let sequence = self.fill_sequence.fetch_add(1, Ordering::Relaxed);
            deferred.fill_sequence.insert(fill.trade_id, sequence);
            let cloid = fill.client_order_id;
            deferred.fills.push(fill);
            if let Some(order) = deferred
                .order
                .as_ref()
                .filter(|order| order.status.is_terminal())
                && self.order_identities.get(&cloid).is_some_and(|identity| {
                    identity.filled_qty_with_deferred(&deferred.fills)
                        == Some(order.filled_base_amount)
                })
            {
                self.request_terminal_modify_recovery(&cloid);
            }
        }
    }

    /// Returns `true` if an `OrderAccepted` has already been emitted for
    /// `cloid` on the live path. Drives the modify-as-restate branch and
    /// the `ensure_accepted_emitted` synthesis.
    pub(crate) fn accepted_was_emitted(&self, cloid: &ClientOrderId) -> bool {
        self.order_identity(cloid)
            .is_some_and(|identity| identity.accepted_was_emitted())
    }

    /// Atomically claim the right to emit `OrderAccepted` for `cloid`.
    pub(crate) fn claim_accepted_emission(&self, cloid: &ClientOrderId) -> bool {
        self.order_identity(cloid)
            .is_some_and(|identity| identity.claim_accepted_emission())
    }

    /// Record that an `OrderAccepted` has been emitted for `cloid`.
    pub(crate) fn mark_accepted_emitted(&self, cloid: ClientOrderId) {
        let _ = self.claim_accepted_emission(&cloid);
    }

    /// Seed the live accepted marker from a tracked order report.
    ///
    /// Reconciliation can turn any non-rejected tracked report into
    /// `OrderAccepted` for a locally submitted order before the typed
    /// WebSocket path receives a cancel, fill, or open frame. Marking here
    /// keeps that later typed path from synthesizing a second `OrderAccepted`.
    /// A `PendingCancel` report is excluded because reconciliation emits nothing for it.
    pub(crate) fn seed_accepted_from_report(&self, report: &OrderStatusReport) {
        if !matches!(
            report.order_status,
            OrderStatus::Submitted
                | OrderStatus::PendingUpdate
                | OrderStatus::Accepted
                | OrderStatus::Triggered
                | OrderStatus::PartiallyFilled
                | OrderStatus::Filled
                | OrderStatus::Canceled
                | OrderStatus::Expired
        ) {
            return;
        }

        let Some(cloid) = report.client_order_id else {
            return;
        };

        self.mark_accepted_emitted(cloid);
    }

    /// First-time check for a trade id: returns `true` if `trade_id` is new
    /// and inserts it, returns `false` if it was already routed.
    pub(crate) fn mark_trade_seen(&self, trade_id: TradeId) -> bool {
        let inserted = self
            .seen_trade_ids
            .insert(trade_id, TradeDedupSource::Live)
            .is_none();

        if inserted {
            self.startup_evidence_changed.notify_waiters();
        }

        inserted
    }

    pub(crate) fn mark_unowned_trade_seen(
        &self,
        fill: &FillReport,
        paired_status: Option<Arc<OrderStatusReport>>,
        position_before: Option<Decimal>,
    ) {
        self.seen_trade_ids.insert(
            fill.trade_id,
            TradeDedupSource::LiveUnowned(UnownedTrade {
                fill: Arc::new(fill.clone()),
                paired_status,
                position_before,
            }),
        );

        self.startup_evidence_changed.notify_waiters();
    }

    pub(crate) fn unowned_live_trades(&self) -> Vec<(TradeId, UnownedTrade)> {
        self.unowned_live_trades_matching(|_| true)
    }

    pub(crate) fn unowned_live_trades_matching(
        &self,
        mut predicate: impl FnMut(&UnownedTrade) -> bool,
    ) -> Vec<(TradeId, UnownedTrade)> {
        self.seen_trade_ids
            .inner
            .lock()
            .entries
            .iter()
            .filter_map(|(trade_id, (source, _))| match source {
                TradeDedupSource::LiveUnowned(trade) if predicate(trade) => {
                    Some((*trade_id, trade.clone()))
                }
                _ => None,
            })
            .collect()
    }

    pub(crate) fn trade_source(&self, trade_id: TradeId) -> Option<TradeDedupSource> {
        self.seen_trade_ids
            .inner
            .lock()
            .entries
            .get(&trade_id)
            .map(|(source, _)| source.clone())
    }

    /// Record a reconciliation fill and return its prior delivery source.
    pub(crate) fn mark_trade_reconciled(&self, trade_id: TradeId) -> Option<TradeDedupSource> {
        self.seen_trade_ids
            .insert(trade_id, TradeDedupSource::Reconciliation)
    }

    /// Record a `market_index` as having reported account activity.
    pub(crate) fn note_active_market(&self, market_index: i64) {
        self.active_markets.insert(market_index);
    }

    /// Hash a Nautilus [`ClientOrderId`] into a stable positive `i64` for use
    /// as the venue's `client_order_index`. Lighter reserves zero for orders without
    /// a client index.
    pub(crate) fn derive_client_order_index(&self, cloid: &ClientOrderId) -> i64 {
        let mut hasher = CLOID_HASHER.build_hasher();
        hasher.write(cloid.as_str().as_bytes());
        positive_client_order_index(hasher.finish() as u32)
    }

    /// Register a `(client_order_index, ClientOrderId)` mapping ahead of
    /// dispatch so the venue's later echo can be translated.
    ///
    /// When the derived `client_order_index` collides with an existing
    /// in-flight registration for a *different* cloid the call probes
    /// forward by 1 (wrapping inside the 31-bit venue-safe window) up to
    /// [`CLOID_INDEX_PROBE_LIMIT`] times to find a free slot. The chosen
    /// index is returned so the caller can use it as the venue-side
    /// `client_order_index`. A re-registration of the same cloid against
    /// its already-assigned index is a no-op and returns `index`.
    ///
    /// The 31-bit space is large enough that collisions are improbable at
    /// session scale; the probe protects against rare collisions without
    /// silently re-routing a later order's fill to a prior cloid.
    ///
    /// # Errors
    ///
    /// Returns an error if every bounded probe candidate is occupied. No existing mapping is
    /// changed on failure.
    pub(crate) fn register_cloid(&self, index: i64, cloid: ClientOrderId) -> anyhow::Result<i64> {
        let mut next = index;
        for attempt in 0..=CLOID_INDEX_PROBE_LIMIT {
            let candidate = next;
            next = positive_client_order_index(candidate as u32 + 1);
            match self.cloid_map.entry(candidate) {
                Entry::Vacant(entry) => {
                    if self.retired_orders.contains_index(candidate) {
                        continue;
                    }

                    entry.insert(cloid);

                    if attempt > 0 {
                        log::warn!(
                            "Lighter client_order_index collision at {index}: \
                             cloid {cloid} re-derived to {candidate} after {attempt} probe(s)",
                        );
                    }

                    return Ok(candidate);
                }
                Entry::Occupied(entry) => {
                    if *entry.get() == cloid {
                        return Ok(candidate);
                    }
                }
            }
        }

        anyhow::bail!(
            "Lighter client_order_index probe exhausted after {} attempts for cloid {cloid}",
            CLOID_INDEX_PROBE_LIMIT + 1,
        )
    }

    pub(crate) fn seed_order_restorations(&self, orders: Vec<OrderAny>) {
        self.order_restorations.clear();

        for order in orders {
            if order.strategy_id().is_external() {
                self.seed_unowned_order(&order);
            } else {
                self.seed_order_restoration(order);
            }
        }
    }

    fn seed_unowned_order(&self, order: &OrderAny) {
        let Some(venue_order_id) = order.venue_order_id() else {
            return;
        };

        let trade_ids = order.trade_ids();

        let key = (
            venue_order_id,
            order.instrument_id(),
            Some(order.order_side()),
        );

        let mut orders = self.unowned_orders.lock();
        if orders.contains_key(&key) {
            return;
        }

        let has_inferred = trade_ids
            .iter()
            .any(|id| is_inferred_reconciliation_trade_id_format(id));

        for trade_id in trade_ids
            .into_iter()
            .filter(|id| !is_inferred_reconciliation_trade_id_format(id))
        {
            self.mark_trade_reconciled(*trade_id);
        }

        let booked_qty = order.filled_qty().as_decimal();
        orders.insert(
            key,
            UnownedOrder {
                native_qty: if has_inferred {
                    Decimal::ZERO
                } else {
                    booked_qty
                },
                booked_qty,
                pending_status: None,
            },
        );
    }

    pub(crate) fn seed_order_restoration(&self, order: OrderAny) {
        if !order.strategy_id().is_external()
            && let Some(venue_order_id) = order.venue_order_id()
            && self.order_identity(&order.client_order_id()).is_none()
        {
            self.order_restorations.insert(venue_order_id, order);
        }
    }

    pub(crate) fn record_child_fill_evidence(
        &self,
        client_order_index: i64,
        venue_order_id: VenueOrderId,
        instrument_id: InstrumentId,
        observed: ObservedChildFill,
    ) {
        let Some(cloid) = self
            .order_restorations
            .get(&venue_order_id)
            .map(|order| order.client_order_id())
            .or_else(|| {
                self.active_child_fill_cloid(client_order_index, venue_order_id, instrument_id)
            })
        else {
            return;
        };

        let mut events = self.order_events.lock();
        if self.order_identities.get(&cloid).is_some_and(|identity| {
            identity.instrument_id == instrument_id
                && identity.matches_venue_order_id(venue_order_id)
                && identity.parent_order_id.is_some()
                && !identity.has_child_publication()
        }) || self
            .order_restorations
            .get(&venue_order_id)
            .is_some_and(|order| {
                order.client_order_id() == cloid
                    && order.instrument_id() == instrument_id
                    && order.parent_order_id().is_some()
                    && !order.is_closed()
            })
        {
            events
                .entry(cloid)
                .or_default()
                .record_child_recovery_fills(observed);
        }
    }

    fn active_child_fill_cloid(
        &self,
        client_order_index: i64,
        venue_order_id: VenueOrderId,
        instrument_id: InstrumentId,
    ) -> Option<ClientOrderId> {
        if let Some(cloid) = self.cloid_map.get(&client_order_index).map(|entry| *entry)
            && let Some(identity) = self.order_identities.get(&cloid)
            && identity.instrument_id == instrument_id
            && identity.matches_venue_order_id(venue_order_id)
        {
            return identity.parent_order_id.map(|_| cloid);
        }

        self.order_identities.iter().find_map(|entry| {
            let identity = entry.value();
            (identity.parent_order_id.is_some()
                && identity.instrument_id == instrument_id
                && identity.matches_venue_order_id(venue_order_id))
            .then_some(*entry.key())
        })
    }

    pub(crate) fn seeded_child_order(&self, cloid: &ClientOrderId) -> Option<OrderAny> {
        self.order_restorations.iter().find_map(|order| {
            (order.client_order_id() == *cloid && order.parent_order_id().is_some())
                .then(|| order.value().clone())
        })
    }

    pub(crate) fn seeded_order_venue_id(&self, cloid: ClientOrderId) -> Option<VenueOrderId> {
        self.order_restorations
            .iter()
            .find_map(|order| (order.client_order_id() == cloid).then_some(*order.key()))
    }

    pub(crate) fn restore_cached_order(
        &self,
        venue_order_id: VenueOrderId,
        client_order_index: i64,
        instrument_id: InstrumentId,
    ) -> bool {
        let Some(order) = self
            .order_restorations
            .get(&venue_order_id)
            .map(|entry| entry.value().clone())
        else {
            return true;
        };

        if order.instrument_id() != instrument_id {
            log::warn!(
                "Ignoring cached Lighter order with mismatched instrument: venue_order_id={venue_order_id}"
            );
            return false;
        }

        // Reconciliation can retire the order before its first live frame arrives.
        let terminal = self
            .retired_orders
            .identity_for_cloid(&order.client_order_id())
            .is_some();

        if let Err(e) =
            self.restore_reconciled_order(&order, client_order_index, venue_order_id, terminal)
        {
            log::warn!(
                "Deferring cached Lighter order restoration: venue_order_id={venue_order_id}, error={e}"
            );
            return false;
        }

        self.order_restorations.remove(&venue_order_id);
        true
    }

    /// Restore an exact order identity observed during reconciliation.
    ///
    /// `terminal` reflects the current venue report because the cached order can be stale after a
    /// restart.
    ///
    /// # Errors
    ///
    /// Returns an error if the cached order does not carry the same venue order ID, the client
    /// index is outside the venue-safe range, or the binding conflicts with existing local state.
    pub(crate) fn restore_reconciled_order(
        &self,
        order: &OrderAny,
        client_order_index: i64,
        venue_order_id: VenueOrderId,
        terminal: bool,
    ) -> anyhow::Result<()> {
        let cloid = order.client_order_id();
        anyhow::ensure!(
            order.venue_order_id() == Some(venue_order_id),
            "cached Lighter order {cloid} does not match venue order ID {venue_order_id}",
        );
        anyhow::ensure!(
            (0..=(1_i64 << 48) - 1).contains(&client_order_index),
            "Lighter client_order_index {client_order_index} is outside the venue range",
        );

        if let Some(existing) = self
            .order_identities
            .get(&cloid)
            .map(|entry| entry.value().clone())
        {
            anyhow::ensure!(
                existing.client_order_index == client_order_index
                    && existing.matches_venue_order_id(venue_order_id),
                "active Lighter order {cloid} conflicts with reconciliation binding",
            );

            if terminal {
                self.retire_order_identity(&cloid);
            } else if order.is_triggered() == Some(true) {
                self.mark_triggered_emitted(cloid);
            }

            return Ok(());
        }

        if let Some(existing) = self.retired_orders.identity_for_cloid(&cloid) {
            anyhow::ensure!(
                terminal
                    && existing.client_order_index == client_order_index
                    && existing.matches_venue_order_id(venue_order_id),
                "retired Lighter order {cloid} conflicts with reconciliation binding",
            );
            return Ok(());
        }

        let identity = OrderIdentity::restored(order, client_order_index, venue_order_id);

        let snapshot = OrderShapeSnapshot {
            quantity: order.quantity(),
            price: order.price(),
            trigger_price: order.trigger_price(),
        };

        if terminal {
            anyhow::ensure!(
                self.retired_orders
                    .cloid_for_venue(client_order_index, venue_order_id)
                    .is_none(),
                "retired Lighter binding conflicts at client_order_index {client_order_index} and venue order ID {venue_order_id}",
            );
            self.retired_orders.insert(cloid, identity);
        } else {
            if let Some(existing) = self.venue_id_map.get(&cloid) {
                anyhow::ensure!(
                    existing.venue_order_id() == venue_order_id,
                    "active Lighter order {cloid} conflicts with venue order ID {venue_order_id}",
                );
            }

            // Hold the `cloid_map` shard lock across publishing `order_identities` so a concurrent
            // `retire_order_identity` serializes index removal after insertion completes.
            let cloid_entry = self.cloid_map.entry(client_order_index);
            self.venue_id_map
                .insert(cloid, VenueOrderBinding::Local(venue_order_id));
            self.order_identities.insert(cloid, identity);
            self.order_snapshots.insert(cloid, snapshot);

            if let dashmap::mapref::entry::Entry::Vacant(entry) = cloid_entry {
                entry.insert(cloid);
            }
        }

        Ok(())
    }

    /// Drop a cloid registration (called from the spawn's error branch when
    /// the tx never reaches the wire).
    pub(crate) fn forget_cloid(&self, index: i64) {
        self.cloid_map.remove(&index);
    }

    /// Resolve and bind a live venue client id across active and replay caches.
    pub(crate) fn resolve_live_order_cloid(
        &self,
        raw_client_id: &str,
        venue_order_id: VenueOrderId,
    ) -> Option<ClientOrderId> {
        let parsed_index = raw_client_id.parse::<i64>().ok();

        if let Some(cloid) = self.venue_id_map.iter().find_map(|entry| {
            (entry.venue_order_id() == venue_order_id
                && self
                    .order_identity(entry.key())
                    .is_some_and(|identity| Some(identity.client_order_index) == parsed_index))
            .then_some(*entry.key())
        }) {
            return Some(cloid);
        }

        if raw_client_id.is_empty() || raw_client_id == "0" {
            return None;
        }

        let index = parsed_index?;
        if let Some(cloid) = self.cloid_map.get(&index).map(|entry| *entry.value())
            && let Some(identity) = self.order_identity(&cloid)
        {
            if identity.matches_venue_order_id(venue_order_id) {
                return Some(cloid);
            }

            if let Some(retired) = self.retired_orders.cloid_for_venue(index, venue_order_id) {
                return Some(retired);
            }

            return identity
                .bind_venue_order_id(venue_order_id)
                .then_some(cloid);
        }

        self.retired_orders.cloid_for_venue(index, venue_order_id)
    }

    pub(crate) fn resolve_live_trade_cloid(
        &self,
        raw_client_id: &str,
        venue_order_id: VenueOrderId,
    ) -> Option<ClientOrderId> {
        self.resolve_live_order_cloid(raw_client_id, venue_order_id)
    }

    pub(crate) fn resolve_client_order_index_for_market(
        &self,
        index: i64,
        venue_order_id: VenueOrderId,
        instrument_id: Option<InstrumentId>,
    ) -> Option<ClientOrderId> {
        if let Some(cloid) = self.resolve_client_order_index_for_venue(index, venue_order_id) {
            return Some(cloid);
        }

        let instrument_id = instrument_id?;
        let cloid = self.cloid_map.get(&index).map(|entry| *entry.value())?;
        self.order_identity(&cloid)
            .is_some_and(|identity| {
                identity.instrument_id == instrument_id && identity.venue_order_id().is_none()
            })
            .then_some(cloid)
    }

    pub(crate) fn resolve_client_order_index_for_venue(
        &self,
        index: i64,
        venue_order_id: VenueOrderId,
    ) -> Option<ClientOrderId> {
        if let Some(cloid) = self.venue_id_map.iter().find_map(|entry| {
            (entry.venue_order_id() == venue_order_id
                && self
                    .order_identity(entry.key())
                    .is_some_and(|identity| identity.client_order_index == index))
            .then_some(*entry.key())
        }) {
            return Some(cloid);
        }

        self.resolve_registered_cloid(index, venue_order_id)
    }

    pub(crate) fn resolve_local_order_binding(
        &self,
        index: i64,
        venue_order_id: VenueOrderId,
    ) -> Option<ClientOrderId> {
        local_order_cloid_for_venue(&self.venue_id_map, venue_order_id)
            .or_else(|| self.resolve_registered_cloid(index, venue_order_id))
    }

    fn resolve_registered_cloid(
        &self,
        index: i64,
        venue_order_id: VenueOrderId,
    ) -> Option<ClientOrderId> {
        if let Some(cloid) = self.cloid_map.get(&index).map(|entry| *entry.value())
            && self
                .order_identity(&cloid)
                .is_some_and(|identity| identity.matches_venue_order_id(venue_order_id))
        {
            return Some(cloid);
        }

        self.retired_orders.cloid_for_venue(index, venue_order_id)
    }

    pub(crate) fn record_order_reduction(
        &self,
        index: i64,
        venue_order_id: VenueOrderId,
        quantity: Decimal,
    ) {
        if let Some(cloid) = self.resolve_client_order_index_for_venue(index, venue_order_id)
            && let Some(identity) = self.order_identity(&cloid)
        {
            identity.record_reduction(quantity);
        }
    }

    pub(crate) fn record_order_version(
        &self,
        client_order_index: i64,
        venue_order_id: VenueOrderId,
        instrument_id: InstrumentId,
        order_version: Option<u64>,
    ) {
        self.record_order_version_for(
            client_order_index,
            venue_order_id,
            instrument_id,
            order_version,
            |cloid| self.order_identity(cloid),
        );
    }

    pub(crate) fn record_fill_order_version(
        &self,
        client_order_index: i64,
        venue_order_id: VenueOrderId,
        instrument_id: InstrumentId,
        order_version: Option<u64>,
    ) {
        self.record_order_version_for(
            client_order_index,
            venue_order_id,
            instrument_id,
            order_version,
            |cloid| {
                self.order_identities
                    .get(cloid)
                    .filter(|identity| !identity.strategy_id.is_external())
                    .map(|identity| identity.value().clone())
            },
        );
    }

    fn record_order_version_for(
        &self,
        client_order_index: i64,
        venue_order_id: VenueOrderId,
        instrument_id: InstrumentId,
        order_version: Option<u64>,
        identity_for_cloid: impl Fn(&ClientOrderId) -> Option<OrderIdentity>,
    ) {
        if !order_version.is_some_and(|version| (1..=MAX_ORDER_VERSION).contains(&version)) {
            return;
        }

        let identity = self
            .cloid_map
            .get(&client_order_index)
            .map(|entry| *entry.value())
            .and_then(|cloid| identity_for_cloid(&cloid))
            .filter(|identity| identity.matches_venue_order_id(venue_order_id))
            .or_else(|| {
                self.resolve_client_order_index_for_venue(client_order_index, venue_order_id)
                    .and_then(|cloid| identity_for_cloid(&cloid))
            });

        if let Some(identity) = identity
            && identity.instrument_id == instrument_id
        {
            identity.record_order_version(venue_order_id, order_version);
        }
    }

    /// Substitute a numeric venue cloid only when its venue order is bound.
    pub(crate) fn translate_order_cloid(&self, mut report: OrderStatusReport) -> OrderStatusReport {
        if let Some(cloid) = report.client_order_id
            && let Ok(index) = cloid.as_str().parse::<i64>()
        {
            let resolved = self
                .resolve_client_order_index_for_venue(index, report.venue_order_id)
                .unwrap_or_else(|| ClientOrderId::new(report.venue_order_id.as_str()));
            report = report.with_client_order_id(resolved);
        }

        if let Some(identity) = report
            .client_order_id
            .and_then(|cloid| self.order_identity(&cloid))
            && identity.matches_venue_order_id(report.venue_order_id)
        {
            if report.order_status == OrderStatus::Rejected && identity.accepted_was_emitted() {
                report.order_status = OrderStatus::Canceled;
            }

            if report.order_type == OrderType::Limit
                && STOP_ORDER_TYPES.contains(&identity.order_type)
                && report.order_status == OrderStatus::Accepted
            {
                report.order_status = OrderStatus::Triggered;
            }

            report.order_type = identity.order_type;
            report.trigger_price = report.trigger_price.or(identity.trigger_price());
            report.contingency_type = identity.contingency_type;
            report.linked_order_ids = identity.linked_order_ids.clone();
            report.parent_order_id = identity.parent_order_id;
            if report.quantity.is_zero()
                && let Some(quantity) = identity.held_quantity
            {
                report.quantity = quantity;
            }
        }

        report
    }

    pub(crate) fn apply_order_contingencies(
        &self,
        order: &LighterOrder,
        mut report: OrderStatusReport,
    ) -> OrderStatusReport {
        let triggers: Vec<_> = [&order.to_trigger_order_id_0, &order.to_trigger_order_id_1]
            .into_iter()
            .filter(|id| !id.is_empty() && id.as_str() != "0")
            .map(|id| self.client_order_id_for_link(id))
            .collect();

        if !triggers.is_empty() {
            report.contingency_type = Some(ContingencyType::Oto);
            report.linked_order_ids = Some(triggers);
        } else if !order.to_cancel_order_id_0.is_empty() && order.to_cancel_order_id_0 != "0" {
            report.contingency_type = Some(ContingencyType::Oco);
            report.linked_order_ids = Some(vec![
                self.client_order_id_for_link(&order.to_cancel_order_id_0),
            ]);
        }

        if !order.parent_order_id.is_empty() && order.parent_order_id != "0" {
            report.parent_order_id = Some(self.client_order_id_for_link(&order.parent_order_id));
        }

        report
    }

    fn client_order_id_for_link(&self, venue_id: &str) -> ClientOrderId {
        let venue_id = VenueOrderId::new(venue_id);
        self.venue_id_map
            .iter()
            .find_map(|entry| (entry.venue_order_id() == venue_id).then_some(*entry.key()))
            .unwrap_or_else(|| ClientOrderId::new(venue_id.as_str()))
    }

    /// Preserve pending status across working reports and retain unresolved
    /// modification context across terminal reports.
    pub(crate) fn preserve_pending_order_status(
        &self,
        mut report: OrderStatusReport,
    ) -> OrderStatusReport {
        let Some(cloid) = report.client_order_id else {
            return report;
        };

        if report.order_status.is_closed() {
            if !self.has_pending_modify(&cloid) {
                self.clear_pending_order_action(&cloid);
            }

            return report;
        }

        if !matches!(
            report.order_status,
            OrderStatus::Accepted | OrderStatus::Triggered | OrderStatus::PartiallyFilled,
        ) {
            return report;
        }

        report.order_status = match self.pending_order_action(&cloid) {
            Some(PendingOrderAction::Modify) => OrderStatus::PendingUpdate,
            Some(PendingOrderAction::Cancel) => OrderStatus::PendingCancel,
            Some(PendingOrderAction::CancelUnmarked) | None => return report,
        };

        report
    }

    /// Substitute a numeric venue cloid only when its venue order is bound.
    pub(crate) fn translate_fill_cloid(&self, mut report: FillReport) -> FillReport {
        if let Some(reported) = report.client_order_id {
            report.client_order_id =
                Some(self.resolve_fill_cloid(reported, report.venue_order_id).0);
        }

        report
    }

    pub(crate) fn resolve_fill_cloid(
        &self,
        reported: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> (ClientOrderId, bool) {
        let Ok(index) = reported.as_str().parse::<i64>() else {
            return (reported, false);
        };

        self.resolve_client_order_index_for_venue(index, venue_order_id)
            .map_or_else(
                || (ClientOrderId::new(venue_order_id.as_str()), false),
                |cloid| (cloid, true),
            )
    }

    /// Return the actual collision-probed index used for `cloid`.
    pub(crate) fn client_order_index(&self, cloid: &ClientOrderId) -> Option<i64> {
        self.order_identity(cloid)
            .map(|identity| identity.client_order_index)
    }

    /// Look up the venue-assigned [`VenueOrderId`] for a Nautilus cloid.
    pub(crate) fn lookup_venue_order_id(&self, cloid: &ClientOrderId) -> Option<VenueOrderId> {
        self.venue_id_map
            .get(cloid)
            .map(|entry| entry.venue_order_id())
    }

    pub(crate) fn pending_order_cloid_for_venue(
        &self,
        venue_order_id: VenueOrderId,
    ) -> Option<ClientOrderId> {
        self.pending_order_actions.iter().find_map(|pending| {
            let cloid = *pending.key();
            (cloid.as_str() != venue_order_id.as_str()
                && self.lookup_venue_order_id(&cloid) == Some(venue_order_id))
            .then_some(cloid)
        })
    }

    /// Cache the most recent [`AccountState`] from the WS feed so
    /// `query_account` can serve a snapshot synchronously.
    pub(crate) fn cache_account_state(&self, state: AccountState) {
        self.bo_collateral.update_account_state(&state);
        let mut guard = self.last_account_state.lock();
        *guard = Some(state);
    }

    /// Return a clone of the cached [`AccountState`], if any.
    pub(crate) fn snapshot_account_state(&self) -> Option<AccountState> {
        self.last_account_state.lock().clone()
    }

    /// Drop the cached `AccountState` snapshot. Used at connect time so a
    /// stale prior-session snapshot cannot satisfy the strict-await gate
    /// when an initial venue frame fails to parse or omits balances.
    pub(crate) fn clear_account_state_cache(&self) {
        self.bo_collateral.clear_account_state();
        let mut guard = self.last_account_state.lock();
        *guard = None;
    }

    /// Drop the cached position snapshot without emitting flat reports.
    /// Used at connect time so a stale prior-session entry cannot leak past
    /// the strict-await gate before the next `account_all_positions` frame
    /// replaces the cache.
    pub(crate) fn clear_position_cache(&self) {
        self.bo_collateral.apply_positions(&[], true);
        self.bo_collateral.clear_external_orders();
        let mut snapshot = self.position_snapshot.lock();
        snapshot.perp.clear();
        snapshot.bo.clear();
        self.bo_settlement.lock().clear_receipts();
    }

    pub(crate) fn invalidate_position_snapshot(&self) {
        let mut snapshot = self.position_snapshot.lock();
        snapshot.perp.skipped_market_ids = None;
        snapshot.bo.skipped_market_ids = None;
    }

    pub(crate) fn invalidate_bo_position_snapshot(&self) {
        self.position_snapshot.lock().bo.skipped_market_ids = None;
        self.startup_evidence_changed.notify_waiters();
    }

    /// Replace the perpetual cache and coverage from an `account_all_positions` snapshot
    /// and return the instrument ids that were present before but absent
    /// after. The caller is expected to emit a flat
    /// [`PositionStatusReport`] for each removed instrument; otherwise the
    /// execution engine won't observe externally-closed positions.
    /// Instruments absent from `reports` are evicted unless retained because
    /// their venue rows were skipped. An empty report set clears the cache
    /// when no instrument is retained.
    pub(crate) fn replace_position_snapshot(
        &self,
        reports: &[PositionStatusReport],
        retained: &[InstrumentId],
        skipped_market_ids: &[i64],
    ) -> Vec<InstrumentId> {
        let mut snapshot = self.position_snapshot.lock();
        let removed = snapshot.perp.replace(reports, retained, skipped_market_ids);
        self.startup_evidence_changed.notify_waiters();
        removed
    }

    /// Apply live perpetual position updates without evicting instruments omitted from the frame.
    /// The caller must emit a flat report for every returned removed instrument.
    pub(crate) fn apply_position_update(
        &self,
        reports: &[PositionStatusReport],
        closed: &[InstrumentId],
        covered_market_ids: &[i64],
        skipped_market_ids: &[i64],
    ) -> Vec<InstrumentId> {
        let mut snapshot = self.position_snapshot.lock();
        let removed =
            snapshot
                .perp
                .apply_update(reports, closed, covered_market_ids, skipped_market_ids);
        self.startup_evidence_changed.notify_waiters();
        removed
    }

    // Replaces binary option cache and coverage without affecting perpetual state
    pub(crate) fn replace_bo_position_snapshot(
        &self,
        reports: &[PositionStatusReport],
        retained: &[InstrumentId],
        skipped_market_ids: &[i64],
    ) -> Vec<InstrumentId> {
        let mut snapshot = self.position_snapshot.lock();
        let removed = snapshot.bo.replace(reports, retained, skipped_market_ids);
        self.startup_evidence_changed.notify_waiters();
        removed
    }

    // Applies live binary option updates; only explicit closures remove cached entries
    pub(crate) fn apply_bo_position_update(
        &self,
        reports: &[PositionStatusReport],
        closed: &[InstrumentId],
        covered_market_ids: &[i64],
        skipped_market_ids: &[i64],
    ) -> Vec<InstrumentId> {
        let mut snapshot = self.position_snapshot.lock();
        let removed =
            snapshot
                .bo
                .apply_update(reports, closed, covered_market_ids, skipped_market_ids);
        self.startup_evidence_changed.notify_waiters();
        removed
    }

    pub(crate) fn record_binary_option_settlement_receipt(&self, trade: &LighterTrade) -> bool {
        let Ok(trade_id) = parse_lighter_trade_id(trade) else {
            return false;
        };

        self.bo_settlement.lock().record_receipt(trade_id, trade)
    }

    pub(crate) fn has_binary_option_settlement_receipt(&self, market_id: i64) -> bool {
        self.bo_settlement.lock().has_receipt(market_id)
    }

    /// Snapshot cached position reports and product-independent coverage under one lock.
    pub(crate) fn snapshot_positions_with_coverage(
        &self,
    ) -> (Vec<PositionStatusReport>, PositionSnapshotCoverage) {
        let snapshot = self.position_snapshot.lock();
        let mut reports =
            Vec::with_capacity(snapshot.perp.reports.len() + snapshot.bo.reports.len());
        reports.extend(snapshot.perp.reports.values().cloned());
        reports.extend(snapshot.bo.reports.values().cloned());

        let coverage = PositionSnapshotCoverage {
            perp: snapshot.perp.skipped_market_ids.clone(),
            bo: snapshot.bo.skipped_market_ids.clone(),
        };

        (reports, coverage)
    }
}

fn replace_position_reports(
    current: &mut AHashMap<InstrumentId, PositionStatusReport>,
    snapshot: &[PositionStatusReport],
    retained: &[InstrumentId],
) -> Vec<InstrumentId> {
    let new_ids: AHashSet<InstrumentId> = snapshot.iter().map(|r| r.instrument_id).collect();
    let retained_ids: AHashSet<InstrumentId> = retained.iter().copied().collect();
    let mut removed: Vec<InstrumentId> = current
        .keys()
        .filter(|id| !new_ids.contains(id) && !retained_ids.contains(id))
        .copied()
        .collect();

    removed.sort_unstable();
    current.retain(|id, _| retained_ids.contains(id));
    for report in snapshot {
        current.insert(report.instrument_id, report.clone());
    }

    removed
}

fn update_position_reports(
    current: &mut AHashMap<InstrumentId, PositionStatusReport>,
    updates: &[PositionStatusReport],
    closed: &[InstrumentId],
) -> Vec<InstrumentId> {
    let removed = closed
        .iter()
        .filter_map(|instrument_id| current.remove(instrument_id).map(|_| *instrument_id))
        .collect();

    for report in updates {
        current.insert(report.instrument_id, report.clone());
    }

    removed
}

pub(crate) fn tx_hash_matches(left: &str, right: &str) -> bool {
    let left = left
        .strip_prefix("0x")
        .or_else(|| left.strip_prefix("0X"))
        .unwrap_or(left);
    let right = right
        .strip_prefix("0x")
        .or_else(|| right.strip_prefix("0X"))
        .unwrap_or(right);
    left.eq_ignore_ascii_case(right)
}

// Indexes above 31 bits can receive venue error 21727, and zero means no client index
fn positive_client_order_index(value: u32) -> i64 {
    i64::from((value & CLOID_INDEX_MAX).max(1))
}

/// Drops terminal order bindings by the reported client ID and exact venue ID.
///
/// The dispatch path separately moves terminal identity into the bounded
/// replay cache. That cache keeps the probed client index available when a
/// terminal status arrives before its trailing `account_all_trades` frame.
pub(crate) fn evict_terminal_mappings(
    report: &OrderStatusReport,
    venue_id_map: &Arc<DashMap<ClientOrderId, VenueOrderBinding>>,
) {
    let venue_order_id = report.venue_order_id;
    let local = VenueOrderBinding::Local(venue_order_id);

    let removed = report.client_order_id.and_then(|cloid| {
        venue_id_map.remove_if(&cloid, |_, binding| {
            binding.venue_order_id() == venue_order_id
        })
    });

    let fallback = ClientOrderId::new(venue_order_id.as_str());
    venue_id_map.remove_if(&fallback, |_, binding| {
        *binding == VenueOrderBinding::Observed(venue_order_id)
    });

    if removed.is_none_or(|(_, binding)| binding != local)
        && let Some(cloid) = local_order_cloid_for_venue(venue_id_map, venue_order_id)
    {
        venue_id_map.remove_if(&cloid, |_, binding| *binding == local);
    }
}

fn local_order_cloid_for_venue(
    venue_id_map: &DashMap<ClientOrderId, VenueOrderBinding>,
    venue_order_id: VenueOrderId,
) -> Option<ClientOrderId> {
    venue_id_map.iter().find_map(|entry| {
        (*entry.value() == VenueOrderBinding::Local(venue_order_id)).then_some(*entry.key())
    })
}

/// Process-global instrument cache used by the HTTP report-gen path.
///
/// Avoids threading the live engine cache through every report parser; populated by
/// the data and execution clients on bootstrap.
pub(crate) static LIGHTER_INSTRUMENT_CACHE: LazyLock<DashMap<InstrumentId, InstrumentAny>> =
    LazyLock::new(DashMap::new);

/// Populate [`LIGHTER_INSTRUMENT_CACHE`] for downstream report parsers.
pub(crate) fn cache_instruments_for_reports(instruments: &[InstrumentAny]) {
    for instrument in instruments {
        LIGHTER_INSTRUMENT_CACHE.insert(instrument.id(), instrument.clone());
    }
}

/// Convert a Lighter HTTP `LighterOrder` into a Nautilus
/// [`OrderStatusReport`], reusing the WS-side parser once the instrument has
/// been resolved out of the process-global cache. Order timestamps are
/// normalized inside the parser for either seconds or milliseconds input.
///
/// Translates the venue's numeric `client_order_index` echo back to the
/// originating Nautilus [`ClientOrderId`] when available, so HTTP-driven
/// reconciliation paths don't surface our own orders as external.
pub(crate) fn parse_http_order_to_report(
    order: &LighterOrder,
    registry: &Arc<MarketRegistry>,
    account_id: AccountId,
    ts_init: UnixNanos,
    dispatch: &WsDispatchState,
) -> Option<OrderStatusReport> {
    let instrument_id = registry.instrument_id(order.market_index)?;
    let instrument = match LIGHTER_INSTRUMENT_CACHE.get(&instrument_id) {
        Some(inst) => inst,
        None => {
            log::debug!("parse_http_order_to_report: instrument {instrument_id} not in cache");
            return None;
        }
    };

    match parse_ws_order_status_report(order, &instrument, account_id, ts_init) {
        Ok(report) => Some(dispatch.apply_order_contingencies(order, report)),
        Err(e) => {
            log::warn!(
                "parse_http_order_to_report: parse failed for order_index={}: {e}",
                order.order_index,
            );
            None
        }
    }
}

/// Look up an acknowledged create by its exact client index and submission nonce.
#[expect(
    clippy::too_many_arguments,
    reason = "exact create identity and report context cross the REST translation boundary"
)]
pub(crate) async fn lookup_create_order_status_report(
    http_client: &LighterHttpClient,
    registry: &Arc<MarketRegistry>,
    credential: &Credential,
    account_id: AccountId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    client_order_index: i64,
    nonce: i64,
    dispatch: &WsDispatchState,
    clock: &'static AtomicTime,
) -> anyhow::Result<Option<OrderStatusReport>> {
    let market_index = registry
        .market_index(&instrument_id)
        .ok_or_else(|| anyhow::anyhow!("no Lighter market_index for instrument {instrument_id}"))?;
    let auth = mint_auth_token(credential)?;

    let query = Zeroizing::new(LighterAccountActiveOrdersQuery {
        authorization: None,
        auth: Some(auth.clone()),
        account_index: credential.account_index(),
        market_id: market_index,
        market_type: None,
    });

    let active = http_client
        .get_account_active_orders(&query)
        .await
        .context("failed to fetch Lighter active orders")?;

    let mut matches = active
        .orders
        .iter()
        .filter(|order| order.client_order_index == client_order_index && order.nonce == nonce);

    let Some(order) = matches.next() else {
        return Ok(None);
    };

    anyhow::ensure!(
        matches.next().is_none(),
        "ambiguous Lighter active-order lookup for client_order_index {client_order_index} and nonce {nonce}",
    );

    let report =
        parse_http_order_to_report(order, registry, account_id, clock.get_time_ns(), dispatch)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "failed to parse Lighter active order {} for acknowledged create",
                    order.order_index,
                )
            })?;

    let report = dispatch
        .translate_order_cloid(report)
        .with_client_order_id(client_order_id);
    Ok(Some(dispatch.preserve_pending_order_status(report)))
}

pub(crate) struct OrderReportLookup {
    instrument_id: InstrumentId,
    target_venue_index: Option<i64>,
    target_client_index: Option<i64>,
    supplied_cloid: Option<ClientOrderId>,
    terminal_only: bool,
}

impl OrderReportLookup {
    pub(crate) fn new(
        registry: &Arc<MarketRegistry>,
        dispatch: &WsDispatchState,
        instrument_id: Option<InstrumentId>,
        client_order_id: Option<&ClientOrderId>,
        venue_order_id: Option<&VenueOrderId>,
    ) -> anyhow::Result<Self> {
        let instrument_id = instrument_id.ok_or_else(|| {
            anyhow::anyhow!(
                "Lighter order lookup requires an instrument_id (per-market REST query)"
            )
        })?;

        let target_venue_index: Option<i64> = venue_order_id
            .and_then(|voi| voi.as_str().parse::<i64>().ok())
            .or_else(|| {
                client_order_id
                    .and_then(|cloid| {
                        dispatch
                            .order_identity(cloid)
                            .filter(|identity| identity.instrument_id == instrument_id)
                            .and_then(|identity| identity.venue_order_id())
                            .or_else(|| {
                                dispatch
                                    .seeded_child_order(cloid)
                                    .filter(|order| order.instrument_id() == instrument_id)
                                    .and_then(|order| order.venue_order_id())
                            })
                            .or_else(|| dispatch.lookup_venue_order_id(cloid))
                    })
                    .and_then(|voi| voi.as_str().parse::<i64>().ok())
            });

        // Check the queue first so a concurrent acknowledgement cannot hide the guard
        if target_venue_index.is_none()
            && let Some(cloid) = client_order_id
            && (dispatch
                .pending_sendtx
                .lock()
                .iter()
                .any(|pending| pending.kind.is_ioc_create_for(instrument_id, *cloid))
                || dispatch.order_identity(cloid).is_some_and(|identity| {
                    identity.instrument_id == instrument_id
                        && identity.binding.lock().require_venue_order_id
                }))
        {
            anyhow::bail!("Lighter order report deferred pending the unanswered IOC receipt");
        }

        let target_client_index: Option<i64> = client_order_id.map(|cloid| {
            dispatch
                .client_order_index(cloid)
                .unwrap_or_else(|| dispatch.derive_client_order_index(cloid))
        });

        anyhow::ensure!(
            registry.market_index(&instrument_id).is_some(),
            "no Lighter market_index for instrument {instrument_id}"
        );
        Ok(Self {
            instrument_id,
            target_venue_index,
            target_client_index,
            supplied_cloid: client_order_id.copied(),
            terminal_only: false,
        })
    }

    pub(crate) fn with_terminal_only(mut self) -> Self {
        self.terminal_only = true;
        self
    }

    fn matches_order(&self, order: &LighterOrder) -> bool {
        (!self.terminal_only || order.status.is_terminal())
            && order_matches_lookup(
                order.order_index,
                order.client_order_index,
                self.target_venue_index,
                self.target_client_index,
            )
    }

    pub(crate) fn parse(
        &self,
        order: &LighterOrder,
        registry: &Arc<MarketRegistry>,
        account_id: AccountId,
        ts_init: UnixNanos,
        dispatch: &WsDispatchState,
    ) -> anyhow::Result<(OrderStatusReport, Option<ClientOrderId>)> {
        let market_index = registry
            .market_index(&self.instrument_id)
            .unwrap_or(order.market_index);

        let report = parse_http_order_to_report(order, registry, account_id, ts_init, dispatch)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "failed to parse matching Lighter order {} for market_index={market_index}",
                    order.order_id
                )
            })?;

        // A caller cloid needs its registered index; a derived index can identify a collision partner
        let supplied_cloid = self
            .supplied_cloid
            .filter(|cloid| dispatch.client_order_index(cloid) == Some(order.client_order_index));
        Ok((report, supplied_cloid))
    }

    pub(crate) fn translate(
        &self,
        dispatch: &WsDispatchState,
        (report, supplied): (OrderStatusReport, Option<ClientOrderId>),
    ) -> OrderStatusReport {
        let mut report = dispatch.translate_order_cloid(report);
        if let Some(cloid) = supplied {
            report = report.with_client_order_id(cloid);
        }

        report
    }
}

pub(crate) async fn collect_order(
    http_client: &LighterHttpClient,
    registry: &Arc<MarketRegistry>,
    credential: &Credential,
    lookup: &OrderReportLookup,
) -> anyhow::Result<Option<LighterOrder>> {
    collect_order_while_pending(http_client, registry, credential, lookup, || true).await
}

pub(crate) async fn collect_order_while_pending(
    http_client: &LighterHttpClient,
    registry: &Arc<MarketRegistry>,
    credential: &Credential,
    lookup: &OrderReportLookup,
    is_pending: impl Fn() -> bool,
) -> anyhow::Result<Option<LighterOrder>> {
    if !is_pending() {
        return Ok(None);
    }

    let market_index = registry
        .market_index(&lookup.instrument_id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no Lighter market_index for instrument {}",
                lookup.instrument_id
            )
        })?;

    let auth = mint_auth_token(credential)?;

    if let Some(order) = collect_account_order(
        http_client,
        credential,
        lookup,
        market_index,
        &auth,
        &is_pending,
    )
    .await?
    {
        return Ok(Some(order));
    }

    if !is_pending() {
        return Ok(None);
    }

    if !lookup.terminal_only
        && let Some(order) = collect_active_order(
            http_client,
            credential,
            lookup,
            market_index,
            &auth,
            &is_pending,
        )
        .await?
    {
        return Ok(Some(order));
    }

    if lookup.target_venue_index.is_none() {
        // Lighter reuses client indexes, so paginated inactive history cannot safely
        // identify an order by client index alone.
        return Ok(None);
    }

    collect_inactive_order(
        http_client,
        credential,
        lookup,
        market_index,
        &auth,
        &is_pending,
    )
    .await
}

async fn collect_inactive_order(
    http_client: &LighterHttpClient,
    credential: &Credential,
    lookup: &OrderReportLookup,
    market_index: i64,
    auth: &SecretString,
    is_pending: impl Fn() -> bool,
) -> anyhow::Result<Option<LighterOrder>> {
    // Fall back to inactive orders (filled / canceled). Pagination is followed
    // because a single market can hold more than 200 historical inactive
    // orders for a long-running account.
    let mut cursor: Option<String> = None;
    let mut seen_cursors = AHashSet::new();
    let mut pages = 0_usize;

    loop {
        if !is_pending() {
            return Ok(None);
        }

        pages += 1;
        anyhow::ensure!(
            pages <= MAX_RECONCILIATION_PAGES,
            "Lighter inactive-order lookup exceeded {MAX_RECONCILIATION_PAGES} pages",
        );

        let query = Zeroizing::new(LighterAccountInactiveOrdersQuery {
            authorization: None,
            auth: Some(auth.clone()),
            account_index: credential.account_index(),
            market_id: Some(market_index),
            market_type: None,
            ask_filter: None,
            between_timestamps: None,
            cursor: cursor.clone(),
            limit: LIGHTER_REST_PAGE_SIZE,
        });

        let inactive = http_client
            .get_account_inactive_orders(&query)
            .await
            .context("failed to fetch Lighter inactive orders")?;

        if !is_pending() {
            return Ok(None);
        }

        for order in &inactive.orders {
            if lookup.matches_order(order) {
                return Ok(Some(order.clone()));
            }
        }

        match inactive.next_cursor {
            Some(next) if !next.is_empty() => {
                anyhow::ensure!(
                    seen_cursors.insert(next.clone()),
                    "Lighter inactive-order lookup repeated cursor `{next}`",
                );
                cursor = Some(next);
            }
            _ => break,
        }
    }

    Ok(None)
}

async fn collect_active_order(
    http_client: &LighterHttpClient,
    credential: &Credential,
    lookup: &OrderReportLookup,
    market_index: i64,
    auth: &SecretString,
    is_pending: impl Fn() -> bool,
) -> anyhow::Result<Option<LighterOrder>> {
    let query = Zeroizing::new(LighterAccountActiveOrdersQuery {
        authorization: None,
        auth: Some(auth.clone()),
        account_index: credential.account_index(),
        market_id: market_index,
        market_type: None,
    });

    let active = http_client
        .get_account_active_orders(&query)
        .await
        .context("failed to fetch Lighter active orders")?;

    if !is_pending() {
        return Ok(None);
    }

    let mut active_matches = active
        .orders
        .iter()
        .filter(|order| lookup.matches_order(order));
    let active_match = active_matches.next();

    if lookup.target_venue_index.is_none() {
        anyhow::ensure!(
            active_matches.next().is_none(),
            "ambiguous Lighter active-order lookup for client_order_index {}",
            lookup.target_client_index.unwrap_or_default(),
        );
    }

    Ok(active_match.cloned())
}

async fn collect_account_order(
    http_client: &LighterHttpClient,
    credential: &Credential,
    lookup: &OrderReportLookup,
    market_index: i64,
    auth: &SecretString,
    is_pending: impl Fn() -> bool,
) -> anyhow::Result<Option<LighterOrder>> {
    let Some(client_order_index) = lookup.target_client_index else {
        return Ok(None);
    };

    let query = Zeroizing::new(LighterAccountOrdersQuery {
        authorization: None,
        auth: Some(auth.clone()),
        account_index: credential.account_index(),
        client_order_indexes: vec![client_order_index],
    });

    let response = match http_client.get_account_orders(&query).await {
        Ok(response) => response,
        Err(_) => {
            log::debug!(
                "Lighter accountOrders lookup failed, falling back to per-market order queries"
            );
            return Ok(None);
        }
    };

    if !is_pending() {
        return Ok(None);
    }

    let mut matches = response.orders.iter().filter(|order| {
        if order.market_index != market_index {
            return false;
        }

        if lookup.target_venue_index.is_none() && order.status.is_terminal() {
            return false;
        }

        lookup.matches_order(order)
    });

    let account_match = matches.next();

    if lookup.target_venue_index.is_none() {
        anyhow::ensure!(
            matches.next().is_none(),
            "ambiguous Lighter account-order lookup for client_order_index {client_order_index}",
        );
    }

    if let Some(order) = account_match {
        return Ok(Some(order.clone()));
    }

    Ok(None)
}

fn order_matches_lookup(
    order_index: i64,
    client_order_index: i64,
    target_venue_index: Option<i64>,
    target_client_index: Option<i64>,
) -> bool {
    match target_venue_index {
        Some(target) => order_index == target,
        None => target_client_index == Some(client_order_index),
    }
}

fn mint_auth_token(credential: &Credential) -> anyhow::Result<SecretString> {
    build_auth_token_for(credential).context("failed to mint Lighter auth token for order lookup")
}

/// Translate a Nautilus [`TimeInForce`] into the venue's `LighterTimeInForce`.
///
/// For limit-style orders, `Day` uses `GoodTillTime` with a venue expiry at
/// the next UTC midnight.
///
/// `post_only` overrides the TIF mapping when set: Lighter exposes a
/// dedicated `PostOnly` TIF (slot 2) which the venue treats as a maker-only
/// order, so post-only takes precedence over the order's nominal TIF.
///
/// Plain market orders use IOC on the wire. Conditional market orders
/// (`STOP_MARKET` / `MARKET_IF_TOUCHED`) also use IOC as the post-trigger
/// execution instruction, but their trigger lifetime is controlled by a
/// positive `OrderExpiry`.
///
/// FOK ("fill or kill") is rejected because Lighter has no native
/// fill-or-kill primitive: routing FOK as IOC would let a partial fill
/// satisfy the request, violating the FOK guarantee.
pub(crate) fn nautilus_to_lighter_tif(
    order_type: OrderType,
    tif: TimeInForce,
    post_only: bool,
) -> anyhow::Result<LighterTimeInForce> {
    if post_only {
        return Ok(LighterTimeInForce::PostOnly);
    }

    if order_type == OrderType::Market {
        return match tif {
            TimeInForce::Gtc | TimeInForce::Ioc => Ok(LighterTimeInForce::ImmediateOrCancel),
            TimeInForce::Fok => anyhow::bail!(
                "Lighter has no fill-or-kill TIF; reject FOK at the strategy or use IOC explicitly",
            ),
            other => anyhow::bail!(
                "Lighter market orders support only TimeInForce::Gtc or TimeInForce::Ioc, was TimeInForce::{other:?}",
            ),
        };
    }

    if is_conditional_market_order(order_type) {
        return match tif {
            TimeInForce::Gtc | TimeInForce::Day | TimeInForce::Gtd => {
                Ok(LighterTimeInForce::ImmediateOrCancel)
            }
            TimeInForce::Ioc => anyhow::bail!(
                "Lighter conditional market orders require a positive expiry; Nautilus IOC cannot be represented because the venue uses IOC for post-trigger execution",
            ),
            TimeInForce::Fok => anyhow::bail!(
                "Lighter has no fill-or-kill TIF; reject FOK at the strategy or use IOC explicitly",
            ),
            other => anyhow::bail!(
                "Lighter conditional market orders do not support TimeInForce::{other:?}",
            ),
        };
    }

    match tif {
        TimeInForce::Ioc => Ok(LighterTimeInForce::ImmediateOrCancel),
        TimeInForce::Fok => anyhow::bail!(
            "Lighter has no fill-or-kill TIF; reject FOK at the strategy or use IOC explicitly",
        ),
        TimeInForce::Gtc | TimeInForce::Day | TimeInForce::Gtd => {
            Ok(LighterTimeInForce::GoodTillTime)
        }
        other => anyhow::bail!("Lighter does not support TimeInForce::{other:?}"),
    }
}

/// Translate a Nautilus [`OrderType`] into the venue's [`LighterOrderType`]
/// discriminant for use in `CreateOrder` tx bodies.
pub(crate) fn nautilus_to_lighter_order_type(
    order_type: OrderType,
) -> anyhow::Result<LighterOrderType> {
    LighterOrderType::try_from(order_type)
        .map_err(|e| anyhow::anyhow!("unsupported Nautilus order type for Lighter: {e}"))
}

/// Compute the venue-side `order_expiry` (millis) for a Nautilus order.
///
/// - `MARKET`: `ORDER_EXPIRY_IOC` (`0`) because it has no resting trigger
///   lifetime.
/// - Conditional orders: positive expiry from `DAY`, `GTD`, or the default GTC window.
///   Lighter uses `TimeInForce` as the post-trigger execution instruction,
///   while `OrderExpiry` controls how long the trigger can rest.
/// - `Day`: the next UTC midnight, subject to the native minimum lifetime.
/// - `Gtd` with an explicit `expire_time`: the millisecond timestamp, provided
///   it is within the venue's 5-minute to 30-day lifetime range. When
///   `use_gtd` is false, the strategy expiry must fit within the venue's
///   default 28-day fallback window; the strategy's local GTD manager
///   (`manage_gtd_expiry`) sends the cancel. The native 5-minute lower bound
///   is intentionally not applied in this mode.
/// - `Ioc` / `Fok`: `ORDER_EXPIRY_IOC` (`0`): Lighter requires this exact
///   value for IOC semantics; any other value is rejected by the sequencer.
/// - `Gtc` / `Gtd` without expiry: `now_ms + ORDER_EXPIRY_DEFAULT_GTC_MS`.
///   The adapter uses an explicit 28-day expiry for these TIFs because the
///   venue has rejected `-1` with `21711 invalid expiry`.
pub(crate) fn order_expiry_for(
    order_type: OrderType,
    tif: &TimeInForce,
    expire_time: Option<UnixNanos>,
    now: UnixNanos,
    use_gtd: bool,
) -> anyhow::Result<i64> {
    if order_type == OrderType::Market {
        return Ok(ORDER_EXPIRY_IOC);
    }

    let now_ms = now.as_millis() as i64;

    if *tif == TimeInForce::Day {
        let day_ms = (SECONDS_IN_DAY * MILLISECONDS_IN_SECOND) as i64;
        let expiry_ms = now_ms + (day_ms - now_ms.rem_euclid(day_ms));
        validate_day_order_expiry(now, expiry_ms)?;
        return Ok(expiry_ms);
    }

    if matches!(tif, TimeInForce::Gtd)
        && let Some(ts) = expire_time
    {
        let expiry_ms = ts.as_millis() as i64;

        if !use_gtd {
            // Lighter has no GTC wire discriminant for resting limit orders: the
            // venue TIF stays `GoodTillTime`. The strategy expiry must fit in
            // the fallback window so the venue cannot cancel it first. The
            // local manager still owns the actual strategy expiry, including
            // expiries shorter than the venue's native minimum.
            let default_expiry_ms = now_ms.saturating_add(ORDER_EXPIRY_DEFAULT_GTC_MS);
            anyhow::ensure!(
                expiry_ms <= default_expiry_ms,
                "Lighter locally managed GTD expire_time must be no more than 28 days from now; use native GTD for longer expiries",
            );
            log::warn!(
                "Lighter GTD submitted with default expiry because use_gtd=false. Enable manage_gtd_expiry on the submitting strategy"
            );
            return Ok(default_expiry_ms);
        }

        let min_expiry_ms = now_ms.saturating_add(ORDER_EXPIRY_MIN_GTD_MS);
        let max_expiry_ms = now_ms.saturating_add(ORDER_EXPIRY_MAX_GTD_MS);
        anyhow::ensure!(
            expiry_ms >= min_expiry_ms,
            "Lighter GTD expire_time must be at least 5 minutes from now (plus 1 second transport margin)",
        );
        anyhow::ensure!(
            expiry_ms <= max_expiry_ms,
            "Lighter GTD expire_time must be no more than 30 days from now",
        );
        return Ok(expiry_ms);
    }

    if STOP_ORDER_TYPES.contains(&order_type) && matches!(tif, TimeInForce::Ioc) {
        return Ok(now_ms.saturating_add(ORDER_EXPIRY_DEFAULT_GTC_MS));
    }

    if matches!(tif, TimeInForce::Ioc | TimeInForce::Fok) {
        return Ok(ORDER_EXPIRY_IOC);
    }

    Ok(now_ms.saturating_add(ORDER_EXPIRY_DEFAULT_GTC_MS))
}

pub(crate) fn validate_day_order_expiry(now: UnixNanos, expiry_ms: i64) -> anyhow::Result<()> {
    let now_ms_ceil = now.as_u64().div_ceil(NANOSECONDS_IN_MILLISECOND) as i64;
    anyhow::ensure!(
        expiry_ms - now_ms_ceil >= ORDER_EXPIRY_MIN_GTD_MS,
        "Lighter DAY order expiry must be at least 5 minutes from now (plus 1 second transport margin)",
    );
    Ok(())
}

fn is_conditional_market_order(order_type: OrderType) -> bool {
    matches!(
        order_type,
        OrderType::StopMarket | OrderType::MarketIfTouched
    )
}

/// Convert a Nautilus [`Quantity`] to the venue's signed-i64 base-asset tick
/// representation, given the instrument's size precision.
pub(crate) fn quantity_to_ticks(quantity: &Quantity, decimals: u8) -> anyhow::Result<i64> {
    let scaled = quantity.as_decimal() * Decimal::from(10_i64.pow(u32::from(decimals)));
    decimal_trunc_to_i64(scaled)
        .with_context(|| format!("quantity `{quantity}` overflows i64 at precision {decimals}"))
}

/// Convert a Nautilus [`Price`] to the venue's `u32` quote-asset tick
/// representation, given the instrument's price precision.
pub(crate) fn price_to_ticks(price: &Price, decimals: u8) -> anyhow::Result<u32> {
    let scaled = price.as_decimal() * Decimal::from(10_i64.pow(u32::from(decimals)));
    let value = decimal_trunc_to_i64(scaled)
        .with_context(|| format!("price `{price}` overflows i64 at precision {decimals}"))?;
    u32::try_from(value).with_context(|| {
        format!("price `{price}` overflows u32 (Lighter limit) at precision {decimals}")
    })
}

/// Truncate a [`Decimal`] toward zero and convert to `i64`, returning an
/// error if the truncated value does not fit.
fn decimal_trunc_to_i64(value: Decimal) -> anyhow::Result<i64> {
    value
        .trunc()
        .to_i64()
        .ok_or_else(|| anyhow::anyhow!("decimal `{value}` does not fit in i64"))
}

/// Derive a worst-acceptable price (in venue ticks) for `MARKET` /
/// `STOP_MARKET` / `MARKET_IF_TOUCHED` orders. Buys widen `base` upward,
/// sells downward, by `slippage_bps`; the result rounds conservatively at
/// `price_precision` so the venue cap never under-shoots the budget.
pub(crate) fn derive_market_order_price_ticks(
    base: Decimal,
    is_buy: bool,
    price_precision: u8,
    slippage_bps: u32,
) -> anyhow::Result<u32> {
    let (widened, value) = widened_market_price_ticks(base, is_buy, price_precision, slippage_bps)?;

    // Lighter rejects `price = 0` as `21702 invalid price`.
    anyhow::ensure!(
        value > 0,
        "derived market price `{widened}` rounds to 0 ticks at precision {price_precision} (slippage_bps={slippage_bps}); reduce slippage or increase price precision",
    );
    u32::try_from(value).with_context(|| {
        format!("derived market price `{widened}` overflows u32 at precision {price_precision}",)
    })
}

/// Derive a worst-acceptable YES price (in venue ticks) for binary option
/// `MARKET` orders, clamped strictly inside `(0, settlement_cap)`.
pub(crate) fn derive_binary_option_market_order_price_ticks(
    base: Decimal,
    is_buy: bool,
    price_precision: u8,
    slippage_bps: u32,
    settlement_cap: i32,
) -> anyhow::Result<u32> {
    anyhow::ensure!(
        settlement_cap > 1,
        "binary option settlement_cap `{settlement_cap}` must exceed 1 tick",
    );

    let max_ticks = u32::try_from(settlement_cap - 1)
        .context("binary option settlement_cap exceeds u32 range")?;
    let full_payout = Decimal::new(i64::from(settlement_cap), u32::from(price_precision));
    anyhow::ensure!(
        base > Decimal::ZERO && base < full_payout,
        "binary option market reference price `{base}` must be strictly inside (0, {full_payout})",
    );

    let (_, value) = widened_market_price_ticks(base, is_buy, price_precision, slippage_bps)?;
    let clamped = value.clamp(1, i64::from(max_ticks));
    u32::try_from(clamped).context("clamped binary option market price overflows u32")
}

fn widened_market_price_ticks(
    base: Decimal,
    is_buy: bool,
    price_precision: u8,
    slippage_bps: u32,
) -> anyhow::Result<(Decimal, i64)> {
    let slippage = Decimal::new(i64::from(slippage_bps), 4);
    let widened = if is_buy {
        base * (Decimal::ONE + slippage)
    } else {
        base * (Decimal::ONE - slippage)
    };

    let scale = Decimal::from(10_i64.pow(u32::from(price_precision)));
    let scaled = widened * scale;
    let rounded = if is_buy {
        scaled.ceil()
    } else {
        scaled.floor()
    };

    let value = decimal_trunc_to_i64(rounded).with_context(|| {
        format!("derived market price `{widened}` overflows i64 at precision {price_precision}")
    })?;

    Ok((widened, value))
}

#[cfg(test)]
mod tests {
    use std::{future::Future, str::FromStr, thread};

    use nautilus_common::testing::wait_until;
    use nautilus_core::UUID4;
    use nautilus_model::{
        enums::{AccountType, LiquiditySide, OrderSide, OrderStatus, OrderType, PositionSide},
        identifiers::{AccountId, StrategyId, TradeId, TraderId},
        orders::Order,
        reports::FillReport,
        types::{AccountBalance, Currency, Money},
    };
    use rstest::rstest;

    use super::*;
    use crate::{
        collateral::{CollateralCreateReservation, CollateralOrderKey, CollateralOrderUpdate},
        http::models::LighterBinaryOptionPosition,
    };

    impl RetiredOrderCache {
        fn cloid_for_index(&self, index: i64) -> Option<ClientOrderId> {
            let inner = self.inner.lock();
            let bindings = inner.by_index.get(&index)?;
            if bindings.len() != 1 {
                return None;
            }

            bindings.values().next().map(|(retired, _)| retired.cloid)
        }
    }

    impl TradeDedupCache {
        fn contains(&self, trade_id: &TradeId) -> bool {
            self.inner.lock().entries.contains_key(trade_id)
        }
    }

    impl WsDispatchState {
        pub(crate) fn resolve_client_order_index(&self, index: i64) -> Option<ClientOrderId> {
            self.cloid_map
                .get(&index)
                .map(|entry| *entry.value())
                .or_else(|| self.retired_orders.cloid_for_index(index))
        }

        pub(crate) fn pop_pending_sendtx_head(&self) -> Option<PendingSendTx> {
            self.pending_sendtx.lock().pop_front()
        }

        /// Drain pending entries owned by one disconnected connection.
        pub(crate) fn drain_pending_sendtx(&self, connection_epoch: u64) -> Vec<PendingSendTx> {
            let mut queue = self.pending_sendtx.lock();
            let (drained, retained) = std::mem::take(&mut *queue)
                .into_iter()
                .partition(|pending| pending.connection_epoch == connection_epoch);
            *queue = retained;
            drained.into()
        }

        pub(crate) fn pending_sendtx_len(&self) -> usize {
            self.pending_sendtx.lock().len()
        }

        pub(crate) fn set_pending_order_action(
            &self,
            cloid: ClientOrderId,
            action: PendingOrderAction,
        ) {
            let mut state =
                self.pending_order_actions
                    .entry(cloid)
                    .or_insert(PendingOrderActionState {
                        action,
                        submission: None,
                        modify: None,
                        cancel_commands: Vec::new(),
                        cancel_ambiguous: false,
                    });

            state.action = action;
            state.submission = None;
        }

        pub(crate) fn clear_pending_order_action_if(
            &self,
            cloid: &ClientOrderId,
            action: PendingOrderAction,
        ) -> bool {
            let Entry::Occupied(mut entry) = self.pending_order_actions.entry(*cloid) else {
                return false;
            };

            if entry.get().action != action {
                return false;
            }

            if action != PendingOrderAction::Modify && entry.get().modify.is_some() {
                entry.get_mut().action = PendingOrderAction::Modify;
                entry.get_mut().submission = None;
            } else {
                entry.remove();
            }

            true
        }

        pub(crate) fn set_pending_cancel_nonce(
            &self,
            cloid: &ClientOrderId,
            connection_epoch: u64,
            nonce: i64,
            emit_cancel_rejected: bool,
        ) {
            if let Some(mut state) = self.pending_order_actions.get_mut(cloid)
                && state.action == PendingOrderAction::cancel(emit_cancel_rejected)
            {
                if state
                    .submission
                    .as_ref()
                    .is_some_and(|submission| submission.identity == (connection_epoch, nonce))
                {
                    return;
                }

                state.submission = Some(PendingCancel {
                    command_id: UUID4::new(),
                    identity: (connection_epoch, nonce),
                    cancellation: CancellationToken::new().drop_guard(),
                });
            }
        }
    }

    fn cloid(s: &str) -> ClientOrderId {
        ClientOrderId::new(s)
    }

    fn voi(s: &str) -> VenueOrderId {
        VenueOrderId::new(s)
    }

    fn stub_open_order_status_report(client_order_id_str: &str) -> OrderStatusReport {
        OrderStatusReport::new(
            AccountId::from("LIGHTER-TEST"),
            InstrumentId::from("ETH-PERP.LIGHTER"),
            Some(ClientOrderId::new(client_order_id_str)),
            VenueOrderId::new("281476929510110"),
            OrderSide::Sell.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("0.01"),
            Quantity::from("0"),
            UnixNanos::from(1),
            UnixNanos::from(2),
            UnixNanos::from(3),
            None,
        )
    }

    fn stub_canceled_status_report(client_order_id_str: &str) -> OrderStatusReport {
        let mut r = stub_open_order_status_report(client_order_id_str);
        r.order_status = OrderStatus::Canceled;
        r
    }

    fn stub_position_report(instrument: &str, qty: &str) -> PositionStatusReport {
        PositionStatusReport::new(
            AccountId::from("LIGHTER-TEST"),
            InstrumentId::from(instrument),
            PositionSide::Long,
            Quantity::from(qty),
            UnixNanos::from(1),
            UnixNanos::from(2),
            None,
            None,
            None,
        )
    }

    /// `snapshots` are applied in order; the cache is queried with `filter`
    /// after the last and compared against `expected`.
    #[rstest]
    #[case::empty_unfiltered(vec![vec![]], None, vec![])]
    #[case::empty_filtered(vec![vec![]], Some("ETH-PERP.LIGHTER"), vec![])]
    #[case::single_unfiltered(
        vec![vec![("ETH-PERP.LIGHTER", "1.5")]],
        None,
        vec![("ETH-PERP.LIGHTER", "1.5")],
    )]
    #[case::single_filtered_matching(
        vec![vec![("ETH-PERP.LIGHTER", "1.5")]],
        Some("ETH-PERP.LIGHTER"),
        vec![("ETH-PERP.LIGHTER", "1.5")],
    )]
    #[case::single_filtered_nonmatching(
        vec![vec![("ETH-PERP.LIGHTER", "1.5")]],
        Some("DOGE-PERP.LIGHTER"),
        vec![],
    )]
    #[case::successive_snapshots_overwrite_same_instrument(
        vec![
            vec![("ETH-PERP.LIGHTER", "1.5")],
            vec![("ETH-PERP.LIGHTER", "2.5")],
        ],
        None,
        vec![("ETH-PERP.LIGHTER", "2.5")],
    )]
    #[case::multi_instrument_filter_matches_one(
        vec![vec![("ETH-PERP.LIGHTER", "1.0"), ("BTC-PERP.LIGHTER", "0.1")]],
        Some("BTC-PERP.LIGHTER"),
        vec![("BTC-PERP.LIGHTER", "0.1")],
    )]
    #[case::closed_position_evicted_by_subsequent_snapshot(
        vec![
            vec![("ETH-PERP.LIGHTER", "1.0"), ("BTC-PERP.LIGHTER", "0.1")],
            vec![("BTC-PERP.LIGHTER", "0.1")],
        ],
        None,
        vec![("BTC-PERP.LIGHTER", "0.1")],
    )]
    #[case::all_positions_closed_by_empty_snapshot(
        vec![
            vec![("ETH-PERP.LIGHTER", "1.0")],
            vec![],
        ],
        None,
        vec![],
    )]
    fn replace_positions_matrix(
        #[case] snapshots: Vec<Vec<(&str, &str)>>,
        #[case] filter: Option<&str>,
        #[case] expected: Vec<(&str, &str)>,
    ) {
        let state = WsDispatchState::new();

        for snapshot in snapshots {
            let frame: Vec<PositionStatusReport> = snapshot
                .into_iter()
                .map(|(instrument, qty)| stub_position_report(instrument, qty))
                .collect();
            state.replace_position_snapshot(&frame, &[], &[]);
        }

        let (mut result, _) = state.snapshot_positions_with_coverage();
        if let Some(instrument_id) = filter.map(InstrumentId::from) {
            result.retain(|report| report.instrument_id == instrument_id);
        }

        let mut actual: Vec<(String, String)> = result
            .into_iter()
            .map(|r| (r.instrument_id.to_string(), r.quantity.to_string()))
            .collect();
        let mut expected_owned: Vec<(String, String)> = expected
            .into_iter()
            .map(|(i, q)| (i.to_string(), q.to_string()))
            .collect();
        actual.sort();
        expected_owned.sort();
        assert_eq!(actual, expected_owned);
    }

    #[rstest]
    fn replace_positions_with_empty_input_clears_cache() {
        // Anchors the contract the consumption loop relies on for the
        // `Reconnected` and `connect()` cache-drop paths.
        let state = WsDispatchState::new();
        state.replace_position_snapshot(
            &[stub_position_report("ETH-PERP.LIGHTER", "1.0")],
            &[],
            &[],
        );
        assert_eq!(state.snapshot_positions_with_coverage().0.len(), 1);

        state.replace_position_snapshot(&[], &[], &[]);

        assert!(state.snapshot_positions_with_coverage().0.is_empty());
    }

    #[rstest]
    fn replace_positions_except_keeps_only_retained_absent_positions() {
        let state = WsDispatchState::new();
        state.replace_position_snapshot(
            &[
                stub_position_report("ETH-PERP.LIGHTER", "1.0"),
                stub_position_report("BTC-PERP.LIGHTER", "2.0"),
                stub_position_report("DOGE-PERP.LIGHTER", "4.0"),
            ],
            &[],
            &[],
        );

        let removed = state.replace_position_snapshot(
            &[stub_position_report("ETH-PERP.LIGHTER", "3.0")],
            &[InstrumentId::from("BTC-PERP.LIGHTER")],
            &[],
        );

        let mut actual: Vec<(String, String)> = state
            .snapshot_positions_with_coverage()
            .0
            .into_iter()
            .map(|r| (r.instrument_id.to_string(), r.quantity.to_string()))
            .collect();
        actual.sort();

        assert_eq!(removed, vec![InstrumentId::from("DOGE-PERP.LIGHTER")]);
        assert_eq!(
            actual,
            vec![
                ("BTC-PERP.LIGHTER".to_string(), "2.0".to_string()),
                ("ETH-PERP.LIGHTER".to_string(), "3.0".to_string()),
            ],
        );
    }

    #[rstest]
    fn update_positions_merges_rows_and_removes_only_explicit_closures() {
        let state = WsDispatchState::new();
        state.replace_position_snapshot(
            &[
                stub_position_report("ETH-PERP.LIGHTER", "1.0"),
                stub_position_report("BTC-PERP.LIGHTER", "2.0"),
            ],
            &[],
            &[],
        );

        let removed = state.apply_position_update(
            &[stub_position_report("ETH-PERP.LIGHTER", "3.0")],
            &[InstrumentId::from("DOGE-PERP.LIGHTER")],
            &[],
            &[],
        );

        assert!(removed.is_empty());

        let mut actual: Vec<(String, String)> = state
            .snapshot_positions_with_coverage()
            .0
            .into_iter()
            .map(|report| {
                (
                    report.instrument_id.to_string(),
                    report.quantity.to_string(),
                )
            })
            .collect();

        actual.sort();
        assert_eq!(
            actual,
            vec![
                ("BTC-PERP.LIGHTER".to_string(), "2.0".to_string()),
                ("ETH-PERP.LIGHTER".to_string(), "3.0".to_string()),
            ],
        );

        let removed =
            state.apply_position_update(&[], &[InstrumentId::from("BTC-PERP.LIGHTER")], &[], &[]);

        assert_eq!(removed, vec![InstrumentId::from("BTC-PERP.LIGHTER")]);
        let positions = state.snapshot_positions_with_coverage().0;
        assert_eq!(positions.len(), 1);
        assert_eq!(
            positions[0].instrument_id,
            InstrumentId::from("ETH-PERP.LIGHTER")
        );
        assert_eq!(positions[0].quantity, Quantity::from("3.0"));
    }

    #[rstest]
    #[case::nil(0, 1)]
    #[case::masked_nil(0x8000_0000, 1)]
    #[case::maximum(0xffff_ffff, 0x7fff_ffff)]
    fn client_order_index_excludes_nil(#[case] bits: u32, #[case] expected: i64) {
        assert_eq!(positive_client_order_index(bits), expected);
    }

    #[rstest]
    fn derive_client_order_index_is_deterministic_within_state() {
        let state = WsDispatchState::new();
        let cid = cloid("MY-ORDER-001");
        let a = state.derive_client_order_index(&cid);
        let b = state.derive_client_order_index(&cid);
        assert_eq!(a, b);
        assert!((1..=i64::from(CLOID_INDEX_MAX)).contains(&a));
    }

    #[rstest]
    fn derive_client_order_index_is_stable_across_instances() {
        // The hasher uses a fixed seed so a fresh client (after a process
        // restart) derives the same `client_order_index` for the same
        // ClientOrderId. Without this, REST-based query_order cannot
        // recover orders submitted by a prior instance.
        let cid = cloid("RESTART-RECOVERY-ORDER");
        let a = WsDispatchState::new().derive_client_order_index(&cid);
        let b = WsDispatchState::new().derive_client_order_index(&cid);
        assert_eq!(a, b);
    }

    #[rstest]
    fn derive_client_order_index_separates_distinct_cloids() {
        let state = WsDispatchState::new();
        let a = state.derive_client_order_index(&cloid("ORDER-A"));
        let b = state.derive_client_order_index(&cloid("ORDER-B"));
        assert_ne!(a, b, "distinct cloids should map to distinct indexes");
    }

    #[rstest]
    fn register_cloid_returns_index_on_first_registration() {
        let state = WsDispatchState::new();
        let cid = cloid("ORDER-A");
        let derived = state.derive_client_order_index(&cid);

        let chosen = state.register_cloid(derived, cid).unwrap();

        assert_eq!(chosen, derived);
        assert_eq!(state.cloid_map.get(&chosen).map(|e| *e.value()), Some(cid));
    }

    #[rstest]
    fn register_cloid_is_idempotent_for_same_cloid() {
        // A retry of the same submit must reuse the assigned slot, not
        // probe forward (which would waste 31-bit space and break the
        // reverse lookup for the venue's echo).
        let state = WsDispatchState::new();
        let cid = cloid("ORDER-A");
        let derived = state.derive_client_order_index(&cid);

        let first = state.register_cloid(derived, cid).unwrap();
        let second = state.register_cloid(derived, cid).unwrap();

        assert_eq!(first, second);
        assert_eq!(state.cloid_map.len(), 1);
    }

    #[rstest]
    #[case::adjacent(42, 43)]
    #[case::wraps_to_first(i64::from(CLOID_INDEX_MAX), 1)]
    fn register_cloid_probes_forward_on_collision(
        #[case] collision_index: i64,
        #[case] expected: i64,
    ) {
        // Two distinct cloids with the same derived index: the second must
        // probe to a different slot rather than overwrite the first.
        let state = WsDispatchState::new();
        let first_cid = cloid("ORDER-A");
        let second_cid = cloid("ORDER-B");
        // Force a collision by inserting at the same index the second
        // registration will derive.
        state.cloid_map.insert(collision_index, first_cid);

        let chosen = state.register_cloid(collision_index, second_cid).unwrap();

        assert_eq!(chosen, expected);
        assert_eq!(
            state.cloid_map.get(&collision_index).map(|e| *e.value()),
            Some(first_cid),
        );
        assert_eq!(
            state.cloid_map.get(&chosen).map(|e| *e.value()),
            Some(second_cid)
        );
    }

    #[rstest]
    fn register_cloid_probe_exhaustion_preserves_existing_mappings() {
        let state = WsDispatchState::new();
        let initial_index = 42;
        let existing: Vec<_> = (0..=CLOID_INDEX_PROBE_LIMIT)
            .map(|attempt| {
                let index = initial_index + i64::try_from(attempt).unwrap();
                let cid = cloid(&format!("EXISTING-{attempt}"));
                state.cloid_map.insert(index, cid);
                (index, cid)
            })
            .collect();

        let result = state.register_cloid(initial_index, cloid("NEW-ORDER"));

        assert!(result.is_err());
        assert_eq!(state.cloid_map.len(), existing.len());

        for (index, cid) in existing {
            assert_eq!(
                state.cloid_map.get(&index).map(|entry| *entry.value()),
                Some(cid),
            );
        }
    }

    #[rstest]
    fn store_snapshot_is_idempotent_for_same_shape() {
        // The dispatcher compares against the stored snapshot to decide
        // whether an Open frame is a modify ack. Storing the same shape
        // twice must surface no diff.
        let state = WsDispatchState::new();
        let cid = cloid("SNAPSHOT-CLOID");

        let shape = OrderShapeSnapshot {
            quantity: Quantity::from("0.01"),
            price: Some(Price::from("2352.74")),
            trigger_price: None,
        };

        state.store_snapshot(cid, shape.clone());

        assert_eq!(state.snapshot_for(&cid).as_ref(), Some(&shape));
    }

    #[rstest]
    fn store_snapshot_replaces_on_modify() {
        let state = WsDispatchState::new();
        let cid = cloid("SNAPSHOT-CLOID-2");

        let first = OrderShapeSnapshot {
            quantity: Quantity::from("0.01"),
            price: Some(Price::from("2352.74")),
            trigger_price: None,
        };

        let second = OrderShapeSnapshot {
            quantity: Quantity::from("0.02"),
            price: Some(Price::from("2400.00")),
            trigger_price: None,
        };

        state.store_snapshot(cid, first);
        state.store_snapshot(cid, second.clone());

        assert_eq!(state.snapshot_for(&cid).as_ref(), Some(&second));
    }

    #[rstest]
    fn triggered_emitted_dedupes_repeats() {
        let state = WsDispatchState::new();
        let cid = cloid("TRIGGER-CLOID");

        assert!(state.mark_triggered_emitted(cid), "first mark inserts");
        assert!(
            !state.mark_triggered_emitted(cid),
            "second mark is suppressed",
        );
        assert!(state.triggered_was_emitted(&cid));
    }

    #[rstest]
    fn trade_dedup_cache_evicts_oldest_marker() {
        let dedup = TradeDedupCache::new(2);
        let first = TradeId::new("1");
        let second = TradeId::new("2");
        let third = TradeId::new("3");

        dedup.insert(first, TradeDedupSource::Live);
        dedup.insert(second, TradeDedupSource::Live);
        dedup.insert(third, TradeDedupSource::Live);

        assert!(!dedup.contains(&first));
        assert!(dedup.contains(&second));
        assert!(dedup.contains(&third));
    }

    #[rstest]
    fn retired_order_cache_evicts_oldest_identity_and_index() {
        let cache = RetiredOrderCache::new(2);

        let identities = [
            (cloid("RETIRED-1"), 1),
            (cloid("RETIRED-2"), 2),
            (cloid("RETIRED-3"), 3),
        ];

        for (cid, index) in identities {
            cache.insert(
                cid,
                OrderIdentity::new(
                    InstrumentId::from("ETH-PERP.LIGHTER"),
                    StrategyId::new("S-T"),
                    OrderSide::Buy,
                    OrderType::Limit,
                    index,
                ),
            );
        }

        assert_eq!(cache.cloid_for_index(1), None);
        assert!(cache.identity_for_cloid(&cloid("RETIRED-1")).is_none());
        assert_eq!(cache.cloid_for_index(2), Some(cloid("RETIRED-2")));
        assert_eq!(cache.cloid_for_index(3), Some(cloid("RETIRED-3")));
    }

    #[rstest]
    fn retired_publication_tracks_current_binding_until_eviction() {
        let mut state = WsDispatchState::new();
        state.retired_orders = Arc::new(RetiredOrderCache::new(1));
        let id = cloid("LATE-PUBLICATION");

        let make_identity = |index| {
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                index,
            )
        };

        let identity = make_identity(1);
        state.register_order_identity(id, identity.clone());
        state.retire_order_identity(&id);

        let has_publication =
            || state.any_order_publication(|_, identity| identity.has_publication());
        assert!(!has_publication());
        state.publish_update(id, &identity, UUID4::new());
        assert!(has_publication());

        let replacement = make_identity(2);
        state.retired_orders.insert(id, replacement.clone());
        state.publish_update(id, &identity, UUID4::new());
        assert!(!has_publication());

        state.publish_update(id, &replacement, UUID4::new());
        assert!(has_publication());
        state
            .retired_orders
            .insert(cloid("NEXT-RETIRED"), make_identity(3));
        state.publish_update(id, &replacement, UUID4::new());
        assert!(!has_publication());
        assert!(!state.any_order_publication(|_, _| true));
    }

    #[rstest]
    fn retiring_order_remains_visible_while_index_is_in_use() {
        let state = WsDispatchState::new();
        let cloid = cloid("RETIRING");
        let index = 42;

        let identity = OrderIdentity::new(
            InstrumentId::from("ETH-PERP.LIGHTER"),
            StrategyId::new("S-T"),
            OrderSide::Buy,
            OrderType::Limit,
            index,
        );

        state.register_cloid(index, cloid).unwrap();
        state.register_order_identity(cloid, identity.clone());

        thread::scope(|scope| {
            let index_guard = state.cloid_map.get(&index).unwrap();

            scope.spawn(|| state.retire_order_identity(&cloid));
            wait_until(
                || !state.order_identities.contains_key(&cloid),
                Duration::from_secs(5),
            );

            let visible = state.order_identity(&cloid);
            drop(index_guard);
            assert!(visible.is_some_and(|replay| Arc::ptr_eq(&replay.binding, &identity.binding)));
        });
    }

    #[rstest]
    fn register_cloid_does_not_reuse_retired_index() {
        let state = WsDispatchState::new();
        let retired = cloid("RETIRED");
        let replacement = cloid("REPLACEMENT");
        let retired_index = 42;

        state.register_cloid(retired_index, retired).unwrap();
        state.register_order_identity(
            retired,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                retired_index,
            ),
        );
        state.retire_order_identity(&retired);

        let chosen = state.register_cloid(retired_index, replacement).unwrap();

        assert_ne!(chosen, retired_index);
        assert_eq!(
            state.resolve_client_order_index(retired_index),
            Some(retired)
        );
        assert_eq!(state.resolve_client_order_index(chosen), Some(replacement));
    }

    #[rstest]
    fn seed_accepted_from_report_requires_tracked_identity() {
        let state = WsDispatchState::new();
        let cid = cloid("REPORT-ACCEPTED");
        let report = stub_open_order_status_report(cid.as_str());

        state.seed_accepted_from_report(&report);
        assert!(!state.accepted_was_emitted(&cid));

        state.register_order_identity(
            cid,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                1,
            ),
        );
        state.seed_accepted_from_report(&report);

        assert!(state.accepted_was_emitted(&cid));
    }

    #[rstest]
    #[case::submitted(OrderStatus::Submitted)]
    #[case::pending_update(OrderStatus::PendingUpdate)]
    #[case::accepted(OrderStatus::Accepted)]
    #[case::triggered(OrderStatus::Triggered)]
    #[case::partially_filled(OrderStatus::PartiallyFilled)]
    #[case::filled(OrderStatus::Filled)]
    #[case::canceled(OrderStatus::Canceled)]
    #[case::expired(OrderStatus::Expired)]
    fn seed_accepted_from_report_marks_accepted_lifecycle_statuses(#[case] status: OrderStatus) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new(format!("REPORT-{status:?}"));
        state.register_order_identity(
            cid,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                1,
            ),
        );

        let mut report = stub_open_order_status_report(cid.as_str());
        report.order_status = status;
        state.seed_accepted_from_report(&report);

        assert!(state.accepted_was_emitted(&cid));
    }

    #[rstest]
    fn seed_accepted_from_report_skips_rejected_report() {
        let state = WsDispatchState::new();
        let cid = cloid("REPORT-REJECTED");
        state.register_order_identity(
            cid,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                1,
            ),
        );

        let mut report = stub_open_order_status_report(cid.as_str());
        report.order_status = OrderStatus::Rejected;
        state.seed_accepted_from_report(&report);

        assert!(!state.accepted_was_emitted(&cid));
    }

    #[rstest]
    fn accepted_state_survives_more_than_ten_thousand_newer_orders() {
        let state = WsDispatchState::new();
        let early = cloid("EARLY-RESTING-ORDER");
        state.register_order_identity(
            early,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                1,
            ),
        );
        assert!(state.claim_accepted_emission(&early));

        for index in 2..=10_002 {
            let newer = ClientOrderId::new(format!("NEWER-{index}"));
            state.register_order_identity(
                newer,
                OrderIdentity::new(
                    InstrumentId::from("ETH-PERP.LIGHTER"),
                    StrategyId::new("S-T"),
                    OrderSide::Buy,
                    OrderType::Limit,
                    index,
                ),
            );
            assert!(state.claim_accepted_emission(&newer));
        }

        assert!(state.accepted_was_emitted(&early));
        assert!(
            !state.claim_accepted_emission(&early),
            "the still-active early order must not emit a second OrderAccepted",
        );
    }

    #[rstest]
    fn active_context_survives_terminal_and_trade_replay_eviction() {
        let mut state = WsDispatchState::new();
        state.retired_orders = Arc::new(RetiredOrderCache::new(2));
        state.seen_trade_ids = Arc::new(TradeDedupCache::new(2));
        let active = cloid("ACTIVE-CONTEXT");
        let instrument_id = InstrumentId::from("ETH-PERP.LIGHTER");
        let strategy_id = StrategyId::from("REPLAY-001");
        let venue_order_id = VenueOrderId::from("501");

        let identity = OrderIdentity::new(
            instrument_id,
            strategy_id,
            OrderSide::Sell,
            OrderType::StopLimit,
            1,
        );

        let shape = OrderShapeSnapshot {
            quantity: Quantity::from("0.0420"),
            price: Some(Price::from("2345.67")),
            trigger_price: Some(Price::from("2350.12")),
        };

        state.register_cloid(1, active).unwrap();
        state.register_order_identity(active, identity.clone());
        state.mark_order_submission(&active, 41);
        state.store_snapshot(active, shape.clone());
        assert_eq!(
            state.resolve_live_order_cloid("1", venue_order_id),
            Some(active)
        );
        assert!(state.claim_accepted_emission(&active));
        assert!(state.mark_triggered_emitted(active));

        for index in 2..=4 {
            let retired = ClientOrderId::new(format!("RETIRED-{index}"));
            state.register_cloid(index, retired).unwrap();
            state.register_order_identity(
                retired,
                OrderIdentity::new(
                    instrument_id,
                    strategy_id,
                    OrderSide::Buy,
                    OrderType::Limit,
                    index,
                ),
            );
            state.retire_order_identity(&retired);
            assert!(state.mark_trade_seen(TradeId::new(index.to_string())));
        }

        assert!(
            state
                .retired_orders
                .identity_for_cloid(&cloid("RETIRED-2"))
                .is_none()
        );
        assert!(!state.seen_trade_ids.contains(&TradeId::from("2")));
        let retained = state.order_identities.get(&active).unwrap();
        assert!(retained.shares_submission(&identity));
        assert_eq!(retained.instrument_id, instrument_id);
        assert_eq!(retained.strategy_id, strategy_id);
        assert_eq!(retained.order_side, OrderSide::Sell);
        assert_eq!(retained.order_type, OrderType::StopLimit);
        assert_eq!(retained.client_order_index, 1);
        assert_eq!(retained.venue_order_id(), Some(venue_order_id));
        assert_eq!(state.snapshot_for(&active), Some(shape));
        assert_eq!(
            state.resolve_client_order_index_for_venue(1, venue_order_id),
            Some(active)
        );
        assert!(state.accepted_was_emitted(&active));
        assert!(state.triggered_was_emitted(&active));
        assert!(!state.claim_accepted_emission(&active));
    }

    #[rstest]
    fn seed_accepted_from_report_marks_submitted_report() {
        let state = WsDispatchState::new();
        let cid = cloid("REPORT-SUBMITTED");
        state.register_order_identity(
            cid,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                1,
            ),
        );

        let mut report = stub_open_order_status_report(cid.as_str());
        report.order_status = OrderStatus::Submitted;
        state.seed_accepted_from_report(&report);

        assert!(state.accepted_was_emitted(&cid));
    }

    #[rstest]
    fn forget_order_identity_clears_snapshot_and_triggered() {
        // Failed dispatch cleanup clears all per-order state. Terminal venue
        // events use `retire_order_identity` instead so trailing fills retain
        // their identity and accepted marker.
        let state = WsDispatchState::new();
        let cid = cloid("TERMINAL-CLEANUP");

        let identity = OrderIdentity::new(
            InstrumentId::from("ETH-PERP.LIGHTER"),
            StrategyId::new("S-T"),
            OrderSide::Buy,
            OrderType::Limit,
            1,
        );

        state.register_order_identity(cid, identity);
        state.mark_accepted_emitted(cid);
        state.mark_triggered_emitted(cid);
        state.store_snapshot(
            cid,
            OrderShapeSnapshot {
                quantity: Quantity::from("0.01"),
                price: Some(Price::from("2352.74")),
                trigger_price: None,
            },
        );

        state.forget_order_identity(&cid);

        assert!(state.snapshot_for(&cid).is_none());
        assert!(!state.triggered_was_emitted(&cid));
        assert!(!state.accepted_was_emitted(&cid));
    }

    #[rstest]
    fn mark_trade_seen_dedupes_repeats() {
        let state = WsDispatchState::new();
        let trade_id = TradeId::new("19209006902");

        let first = state.mark_trade_seen(trade_id);
        let second = state.mark_trade_seen(trade_id);

        assert!(first, "first observation is new");
        assert!(!second, "repeat observation is suppressed");
    }

    #[rstest]
    fn order_identity_lifecycle_register_then_forget() {
        let state = WsDispatchState::new();
        let cid = cloid("ORDER-LIFECYCLE");

        let identity = OrderIdentity::new(
            InstrumentId::from("ETH-PERP.LIGHTER"),
            StrategyId::new("S-T"),
            OrderSide::Buy,
            OrderType::Limit,
            1,
        );

        state.register_order_identity(cid, identity);
        assert!(state.order_identities.contains_key(&cid));

        state.mark_accepted_emitted(cid);
        assert!(state.accepted_was_emitted(&cid));

        state.forget_order_identity(&cid);
        assert!(!state.order_identities.contains_key(&cid));
        assert!(!state.accepted_was_emitted(&cid));
    }

    #[rstest]
    fn stale_create_rejection_preserves_replacement_generation() {
        let state = WsDispatchState::new();
        let cid = cloid("CREATE-GENERATION");
        let index = 42;
        state.register_cloid(index, cid).unwrap();
        state.register_order_identity(
            cid,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                index,
            ),
        );
        state.mark_order_submission(&cid, 10);

        state.register_order_identity(
            cid,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                index,
            ),
        );
        state.mark_order_submission(&cid, 11);

        assert!(!state.observe_create_submission(&cid, index, 10, voi("281476929510110")));
        assert!(state.lookup_venue_order_id(&cid).is_none());
        assert!(!state.reject_create_submission(&cid, index, 10, None));
        assert!(state.cloid_map.contains_key(&index));
        assert!(state.create_submission_is_pending(&cid, index, 11));
        let reconnected_epoch = AtomicU64::new(1);
        assert!(!state.reject_create_submission(&cid, index, 11, Some((&reconnected_epoch, 0)),));
        assert!(state.create_submission_is_pending(&cid, index, 11));
        assert!(state.reject_create_submission(&cid, index, 11, None));
        assert!(!state.cloid_map.contains_key(&index));
        assert!(state.order_identity(&cid).is_none());
    }

    #[rstest]
    fn translate_order_cloid_substitutes_known_index() {
        let state = WsDispatchState::new();
        let original = cloid("MY-ORDER-001");
        state.register_cloid(42, original).unwrap();
        state.register_order_identity(
            original,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                42,
            ),
        );
        state.mark_order_submission(&original, 9);

        let report = stub_open_order_status_report("42");
        assert_eq!(
            state.resolve_live_order_cloid("42", report.venue_order_id),
            Some(original),
        );
        let translated = state.translate_order_cloid(report);

        assert_eq!(translated.client_order_id, Some(original));
    }

    #[rstest]
    fn translate_order_cloid_uses_venue_id_for_unknown_index() {
        let state = WsDispatchState::new();
        let report = stub_open_order_status_report("99");
        let translated = state.translate_order_cloid(report);

        assert_eq!(
            translated.client_order_id.map(|c| c.to_string()),
            Some("281476929510110".to_string()),
        );
    }

    #[rstest]
    fn translate_order_cloid_passes_through_non_integer_cloid() {
        let state = WsDispatchState::new();
        let report = stub_open_order_status_report("not-an-int");
        let translated = state.translate_order_cloid(report);

        assert_eq!(
            translated.client_order_id.map(|c| c.to_string()),
            Some("not-an-int".to_string()),
        );
    }

    #[rstest]
    #[case(
        PendingOrderAction::Modify,
        OrderStatus::Accepted,
        OrderStatus::PendingUpdate
    )]
    #[case(
        PendingOrderAction::Modify,
        OrderStatus::Triggered,
        OrderStatus::PendingUpdate
    )]
    #[case(
        PendingOrderAction::Modify,
        OrderStatus::PartiallyFilled,
        OrderStatus::PendingUpdate
    )]
    #[case(
        PendingOrderAction::Cancel,
        OrderStatus::Accepted,
        OrderStatus::PendingCancel
    )]
    #[case(
        PendingOrderAction::Cancel,
        OrderStatus::Triggered,
        OrderStatus::PendingCancel
    )]
    #[case(
        PendingOrderAction::Cancel,
        OrderStatus::PartiallyFilled,
        OrderStatus::PendingCancel
    )]
    fn preserve_pending_order_status_maps_working_report(
        #[case] action: PendingOrderAction,
        #[case] venue_status: OrderStatus,
        #[case] expected: OrderStatus,
    ) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new(format!("PENDING-{action:?}-{venue_status:?}"));
        state.set_pending_order_action(cid, action);
        let mut report = stub_open_order_status_report(cid.as_str());
        report.order_status = venue_status;

        let preserved = state.preserve_pending_order_status(report);

        assert_eq!(preserved.client_order_id, Some(cid));
        assert_eq!(
            preserved.venue_order_id,
            VenueOrderId::new("281476929510110"),
        );
        assert_eq!(preserved.order_status, expected);
        assert_eq!(preserved.quantity, Quantity::from("0.01"));
        assert_eq!(preserved.price, None);
        assert_eq!(preserved.trigger_price, None);
        assert_eq!(state.pending_order_action(&cid), Some(action));
    }

    #[rstest]
    fn preserve_pending_order_status_clears_terminal_action() {
        let state = WsDispatchState::new();
        let cid = cloid("PENDING-TERMINAL");
        state.set_pending_order_action(cid, PendingOrderAction::Modify);
        let mut report = stub_open_order_status_report(cid.as_str());
        report.order_status = OrderStatus::Filled;

        let preserved = state.preserve_pending_order_status(report);

        assert_eq!(preserved.client_order_id, Some(cid));
        assert_eq!(preserved.order_status, OrderStatus::Filled);
        assert_eq!(preserved.quantity, Quantity::from("0.01"));
        assert_eq!(preserved.price, None);
        assert_eq!(preserved.trigger_price, None);
        assert_eq!(state.pending_order_action(&cid), None);
    }

    #[rstest]
    fn clear_pending_order_action_if_keeps_different_action() {
        let state = WsDispatchState::new();
        let cid = cloid("PENDING-DIFFERENT");
        state.set_pending_order_action(cid, PendingOrderAction::Cancel);

        assert!(!state.clear_pending_order_action_if(&cid, PendingOrderAction::Modify));
        assert_eq!(
            state.pending_order_action(&cid),
            Some(PendingOrderAction::Cancel),
        );
    }

    fn stub_fill_report(client_order_id_str: &str) -> FillReport {
        FillReport::new(
            AccountId::from("LIGHTER-TEST"),
            InstrumentId::from("ETH-PERP.LIGHTER"),
            VenueOrderId::new("281476929510102"),
            TradeId::new("19209006902"),
            OrderSide::Buy,
            Quantity::from("0.1336"),
            Price::from("2352.73"),
            Money::from("0.000196 USDC"),
            LiquiditySide::Taker,
            Some(ClientOrderId::new(client_order_id_str)),
            None,
            UnixNanos::from(1),
            UnixNanos::from(2),
            Some(UUID4::new()),
        )
    }

    // Fill-side cloid translation mirrors the order-side path: a numeric
    // client id substitutes to the originating Nautilus cloid only when the
    // venue order id matches its bound identity. Unknown numerics use the
    // venue order id because Lighter can reuse client indexes over time.
    #[rstest]
    fn translate_fill_cloid_substitutes_known_index() {
        let state = WsDispatchState::new();
        let original = cloid("MY-ORDER-001");
        state.register_cloid(42, original).unwrap();
        state.register_order_identity(
            original,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                42,
            ),
        );
        state.mark_order_submission(&original, 9);

        let report = stub_fill_report("42");
        assert_eq!(
            state.resolve_live_trade_cloid("42", report.venue_order_id),
            Some(original),
        );
        let translated = state.translate_fill_cloid(report);

        assert_eq!(translated.client_order_id, Some(original));
    }

    #[rstest]
    fn translate_fill_cloid_uses_venue_id_for_unknown_index() {
        let state = WsDispatchState::new();
        let report = stub_fill_report("99");
        let translated = state.translate_fill_cloid(report);

        assert_eq!(
            translated.client_order_id.map(|c| c.to_string()),
            Some("281476929510102".to_string()),
        );
    }

    #[rstest]
    fn translate_fill_cloid_passes_through_non_integer_cloid() {
        let state = WsDispatchState::new();
        let report = stub_fill_report("not-an-int");
        let translated = state.translate_fill_cloid(report);

        assert_eq!(
            translated.client_order_id.map(|c| c.to_string()),
            Some("not-an-int".to_string()),
        );
    }

    #[rstest]
    fn reused_unknown_index_produces_distinct_external_cloids() {
        let state = WsDispatchState::new();
        let first = state.translate_order_cloid(stub_open_order_status_report("99"));
        let mut second_report = stub_open_order_status_report("99");
        second_report.venue_order_id = VenueOrderId::new("281476929510111");
        let second = state.translate_order_cloid(second_report);

        assert_eq!(
            first.client_order_id,
            Some(ClientOrderId::new("281476929510110")),
        );
        assert_eq!(
            second.client_order_id,
            Some(ClientOrderId::new("281476929510111")),
        );
        assert_ne!(first.client_order_id, second.client_order_id);
    }

    #[rstest]
    fn known_index_with_wrong_venue_id_uses_external_cloid() {
        let state = WsDispatchState::new();
        let original = cloid("MY-ORDER-001");
        state.register_cloid(42, original).unwrap();
        state.register_order_identity(
            original,
            OrderIdentity::new(
                InstrumentId::from("ETH-PERP.LIGHTER"),
                StrategyId::new("S-T"),
                OrderSide::Buy,
                OrderType::Limit,
                42,
            ),
        );
        state.mark_order_submission(&original, 9);
        assert_eq!(
            state.resolve_live_order_cloid("42", VenueOrderId::new("281476929510109")),
            Some(original),
        );

        let translated = state.translate_order_cloid(stub_open_order_status_report("42"));

        assert_eq!(
            translated.client_order_id,
            Some(ClientOrderId::new("281476929510110")),
        );
    }

    #[rstest]
    fn explicit_venue_lookup_does_not_fall_through_to_client_index() {
        assert!(!order_matches_lookup(100, 42, Some(101), Some(42)));
        assert!(order_matches_lookup(101, 99, Some(101), Some(42)));
        assert!(order_matches_lookup(100, 42, None, Some(42)));
    }

    #[rstest]
    #[case::reported_cloid(true)]
    #[case::missing_cloid(false)]
    fn evict_terminal_mappings_drops_venue_id_map_only(#[case] reported_cloid: bool) {
        // cloid_map is intentionally retained so a trailing
        // account_all_trades frame can still translate its numeric
        // client_order_index back to the original cloid even after the
        // terminal-status frame arrived first.
        let cloid_map: Arc<DashMap<i64, ClientOrderId>> = Arc::new(DashMap::new());
        let venue_id_map: Arc<DashMap<ClientOrderId, VenueOrderBinding>> = Arc::new(DashMap::new());
        let original = cloid("MY-ORDER-001");
        cloid_map.insert(42, original);
        venue_id_map.insert(original, VenueOrderBinding::Local(voi("281476929510110")));

        let mut report = stub_canceled_status_report("MY-ORDER-001");
        report.client_order_id = reported_cloid.then_some(original);
        evict_terminal_mappings(&report, &venue_id_map);

        assert!(
            cloid_map.get(&42).is_some(),
            "cloid_map must survive terminal status to translate trailing fills",
        );
        assert!(venue_id_map.get(&original).is_none());
    }

    #[rstest]
    fn evict_terminal_mappings_preserves_other_venue_binding() {
        let venue_id_map: Arc<DashMap<ClientOrderId, VenueOrderBinding>> = Arc::new(DashMap::new());
        let cloid = cloid("MY-ORDER-001");
        let binding = VenueOrderBinding::Local(voi("281476929510111"));
        venue_id_map.insert(cloid, binding);

        let report = stub_canceled_status_report("MY-ORDER-001");
        evict_terminal_mappings(&report, &venue_id_map);

        assert_eq!(
            venue_id_map.get(&cloid).map(|entry| *entry.value()),
            Some(binding)
        );
    }

    #[rstest]
    #[case(TimeInForce::Ioc, LighterTimeInForce::ImmediateOrCancel)]
    #[case(TimeInForce::Gtc, LighterTimeInForce::GoodTillTime)]
    #[case(TimeInForce::Day, LighterTimeInForce::GoodTillTime)]
    #[case(TimeInForce::Gtd, LighterTimeInForce::GoodTillTime)]
    fn nautilus_to_lighter_tif_supported_variants(
        #[case] input: TimeInForce,
        #[case] expected: LighterTimeInForce,
    ) {
        assert_eq!(
            nautilus_to_lighter_tif(OrderType::Limit, input, false).unwrap(),
            expected
        );
    }

    #[rstest]
    fn nautilus_to_lighter_tif_market_orders_use_ioc() {
        assert_eq!(
            nautilus_to_lighter_tif(OrderType::Market, TimeInForce::Gtc, false).unwrap(),
            LighterTimeInForce::ImmediateOrCancel,
        );
        assert_eq!(
            nautilus_to_lighter_tif(OrderType::Market, TimeInForce::Ioc, false).unwrap(),
            LighterTimeInForce::ImmediateOrCancel,
        );
    }

    #[rstest]
    #[case(TimeInForce::Day)]
    #[case(TimeInForce::Gtd)]
    fn nautilus_to_lighter_tif_market_orders_reject_resting_tifs(#[case] tif: TimeInForce) {
        let err = nautilus_to_lighter_tif(OrderType::Market, tif, false).unwrap_err();
        assert!(err.to_string().contains("market orders"));
    }

    #[rstest]
    #[case(OrderType::StopMarket)]
    #[case(OrderType::MarketIfTouched)]
    fn nautilus_to_lighter_tif_conditional_market_orders_use_ioc_wire_tif(
        #[case] order_type: OrderType,
    ) {
        for tif in [TimeInForce::Gtc, TimeInForce::Day, TimeInForce::Gtd] {
            assert_eq!(
                nautilus_to_lighter_tif(order_type, tif, false).unwrap(),
                LighterTimeInForce::ImmediateOrCancel,
            );
        }
    }

    #[rstest]
    fn nautilus_to_lighter_tif_conditional_market_orders_reject_nautilus_ioc() {
        let err =
            nautilus_to_lighter_tif(OrderType::StopMarket, TimeInForce::Ioc, false).unwrap_err();
        assert!(err.to_string().contains("positive expiry"));
    }

    #[rstest]
    #[case(OrderType::StopLimit)]
    #[case(OrderType::LimitIfTouched)]
    fn nautilus_to_lighter_tif_conditional_limit_orders_allow_ioc(#[case] order_type: OrderType) {
        assert_eq!(
            nautilus_to_lighter_tif(order_type, TimeInForce::Ioc, false).unwrap(),
            LighterTimeInForce::ImmediateOrCancel,
        );
    }

    #[rstest]
    #[case(TimeInForce::Gtc)]
    #[case(TimeInForce::Gtd)]
    #[case(TimeInForce::Ioc)]
    fn nautilus_to_lighter_tif_post_only_overrides_base_tif(#[case] tif: TimeInForce) {
        // post_only=true must take precedence regardless of the nominal TIF
        // because Lighter exposes a dedicated PostOnly slot.
        assert_eq!(
            nautilus_to_lighter_tif(OrderType::Limit, tif, true).unwrap(),
            LighterTimeInForce::PostOnly,
        );
    }

    #[rstest]
    fn nautilus_to_lighter_tif_rejects_fok() {
        // Lighter has no fill-or-kill primitive; mapping FOK to IOC would
        // let a partial fill satisfy the order. Reject explicitly.
        let err = nautilus_to_lighter_tif(OrderType::Limit, TimeInForce::Fok, false).unwrap_err();
        assert!(err.to_string().contains("fill-or-kill"));
    }

    #[rstest]
    #[case(TimeInForce::AtTheOpen)]
    #[case(TimeInForce::AtTheClose)]
    fn nautilus_to_lighter_tif_unsupported_variants_error(#[case] tif: TimeInForce) {
        let err = nautilus_to_lighter_tif(OrderType::Limit, tif, false).unwrap_err();
        assert!(err.to_string().contains("does not support"));
    }

    const NOW: UnixNanos = UnixNanos::from_millis(1_700_000_000_000);
    const NOW_MS: i64 = NOW.as_millis() as i64;

    #[rstest]
    fn order_expiry_for_gtd_with_expiry_returns_millis() {
        let expiry_ms = NOW_MS + ORDER_EXPIRY_MIN_GTD_MS + 123;
        let ts = UnixNanos::from((expiry_ms as u64) * 1_000_000);
        assert_eq!(
            order_expiry_for(OrderType::Limit, &TimeInForce::Gtd, Some(ts), NOW, true).unwrap(),
            expiry_ms,
        );
    }

    #[rstest]
    #[case::too_short(ORDER_EXPIRY_MIN_GTD_MS - 1, "at least 5 minutes")]
    #[case::too_long(ORDER_EXPIRY_MAX_GTD_MS + 1, "no more than 30 days")]
    fn order_expiry_for_rejects_gtd_outside_venue_range(
        #[case] offset_ms: i64,
        #[case] expected: &str,
    ) {
        let ts = UnixNanos::from(((NOW_MS + offset_ms) as u64) * 1_000_000);
        let error =
            order_expiry_for(OrderType::Limit, &TimeInForce::Gtd, Some(ts), NOW, true).unwrap_err();

        assert!(error.to_string().contains(expected));
    }

    #[rstest]
    fn order_expiry_for_managed_gtd_ignores_short_strategy_expiry() {
        // With use_gtd=false the strategy's short expire_time must not be used as
        // the venue expiry: the order rests on the default 28-day window and the
        // strategy's manage_gtd_expiry timer cancels it locally.
        let expiry_ms = NOW_MS + 60_000; // 1 minute: below the venue minimum
        let ts = UnixNanos::from((expiry_ms as u64) * 1_000_000);

        assert_eq!(
            order_expiry_for(OrderType::Limit, &TimeInForce::Gtd, Some(ts), NOW, false).unwrap(),
            NOW_MS + ORDER_EXPIRY_DEFAULT_GTC_MS,
        );
    }

    #[rstest]
    fn order_expiry_for_managed_gtd_rejects_expiry_beyond_fallback_window() {
        // A local timer cannot preserve an expiry after the venue has already
        // removed the order, so an expiry beyond the 28-day fallback is denied.
        let expiry_ms = NOW_MS + ORDER_EXPIRY_DEFAULT_GTC_MS + 1;
        let ts = UnixNanos::from((expiry_ms as u64) * 1_000_000);

        let error = order_expiry_for(OrderType::Limit, &TimeInForce::Gtd, Some(ts), NOW, false)
            .unwrap_err();

        assert!(error.to_string().contains("locally managed GTD"));
        assert!(error.to_string().contains("28 days"));
    }

    #[rstest]
    #[case(OrderType::StopMarket)]
    #[case(OrderType::MarketIfTouched)]
    fn order_expiry_for_managed_gtd_applies_to_conditional_orders(#[case] order_type: OrderType) {
        let expiry_ms = NOW_MS + 60_000;
        let ts = UnixNanos::from((expiry_ms as u64) * 1_000_000);

        assert_eq!(
            order_expiry_for(order_type, &TimeInForce::Gtd, Some(ts), NOW, false).unwrap(),
            NOW_MS + ORDER_EXPIRY_DEFAULT_GTC_MS,
        );
    }

    #[rstest]
    fn order_expiry_for_managed_gtd_leaves_other_tifs_unchanged() {
        // The opt-out only rewrites the explicit GTD expiry path; GTC and IOC
        // never carried a strategy expiry and must keep their existing values.
        assert_eq!(
            order_expiry_for(OrderType::Limit, &TimeInForce::Gtc, None, NOW, false).unwrap(),
            NOW_MS + ORDER_EXPIRY_DEFAULT_GTC_MS,
        );
        assert_eq!(
            order_expiry_for(OrderType::Limit, &TimeInForce::Ioc, None, NOW, false).unwrap(),
            ORDER_EXPIRY_IOC,
        );
    }

    #[rstest]
    #[case(TimeInForce::Gtc, None)]
    #[case(TimeInForce::Gtd, None)]
    fn order_expiry_for_default_returns_now_plus_28d(
        #[case] tif: TimeInForce,
        #[case] expire: Option<UnixNanos>,
    ) {
        assert_eq!(
            order_expiry_for(OrderType::Limit, &tif, expire, NOW, true).unwrap(),
            NOW_MS + ORDER_EXPIRY_DEFAULT_GTC_MS,
        );
    }

    #[rstest]
    #[case::midnight(1_700_006_400_000, 1_700_092_800_000, OrderType::Limit, true)]
    #[case::limit_at_minimum(1_700_006_099_000, 1_700_006_400_000, OrderType::Limit, true)]
    #[case::conditional(1_700_000_000_000, 1_700_006_400_000, OrderType::StopMarket, false)]
    fn order_expiry_for_day_returns_next_utc_midnight(
        #[case] now_ms: u64,
        #[case] expiry_ms: i64,
        #[case] order_type: OrderType,
        #[case] use_gtd: bool,
    ) {
        assert_eq!(
            order_expiry_for(
                order_type,
                &TimeInForce::Day,
                None,
                UnixNanos::from_millis(now_ms),
                use_gtd,
            )
            .unwrap(),
            expiry_ms,
        );
    }

    #[rstest]
    fn order_expiry_for_day_denies_lifetime_below_minimum() {
        let cutoff = UnixNanos::from_millis(1_700_006_099_000);
        let now = UnixNanos::from(cutoff.as_u64() + 1);
        let error =
            order_expiry_for(OrderType::Limit, &TimeInForce::Day, None, now, false).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Lighter DAY order expiry must be at least 5 minutes from now (plus 1 second transport margin)",
        );
    }

    #[rstest]
    #[case(TimeInForce::Ioc)]
    #[case(TimeInForce::Fok)]
    fn order_expiry_for_ioc_returns_zero(#[case] tif: TimeInForce) {
        // Lighter requires `0` for IOC semantics; -1 is rejected as an
        // invalid expiry timestamp by the sequencer.
        assert_eq!(
            order_expiry_for(OrderType::Limit, &tif, None, NOW, true).unwrap(),
            ORDER_EXPIRY_IOC
        );
    }

    #[rstest]
    fn order_expiry_for_market_orders_returns_zero() {
        assert_eq!(
            order_expiry_for(OrderType::Market, &TimeInForce::Gtc, None, NOW, true).unwrap(),
            ORDER_EXPIRY_IOC
        );
    }

    #[rstest]
    #[case(OrderType::StopMarket)]
    #[case(OrderType::MarketIfTouched)]
    fn order_expiry_for_conditional_market_orders_uses_positive_expiry(
        #[case] order_type: OrderType,
    ) {
        assert_eq!(
            order_expiry_for(order_type, &TimeInForce::Gtc, None, NOW, true).unwrap(),
            NOW_MS + ORDER_EXPIRY_DEFAULT_GTC_MS,
        );
    }

    #[rstest]
    #[case(OrderType::StopMarket)]
    #[case(OrderType::MarketIfTouched)]
    fn order_expiry_for_conditional_market_gtd_with_expiry_returns_millis(
        #[case] order_type: OrderType,
    ) {
        let expiry_ms = NOW_MS + ORDER_EXPIRY_MIN_GTD_MS + 456;
        let ts = UnixNanos::from((expiry_ms as u64) * 1_000_000);
        assert_eq!(
            order_expiry_for(order_type, &TimeInForce::Gtd, Some(ts), NOW, true).unwrap(),
            expiry_ms,
        );
    }

    #[rstest]
    #[case(OrderType::StopLimit)]
    #[case(OrderType::LimitIfTouched)]
    fn order_expiry_for_conditional_limit_ioc_uses_positive_expiry(#[case] order_type: OrderType) {
        assert_eq!(
            order_expiry_for(order_type, &TimeInForce::Ioc, None, NOW, true).unwrap(),
            NOW_MS + ORDER_EXPIRY_DEFAULT_GTC_MS,
        );
    }

    fn position_at(instrument: &str) -> PositionStatusReport {
        stub_position_report(instrument, "1")
    }

    #[rstest]
    #[case::empty_to_single(&[], &["ETH-PERP.LIGHTER"], &[])]
    #[case::one_removed(
        &["ETH-PERP.LIGHTER", "BTC-PERP.LIGHTER"],
        &["ETH-PERP.LIGHTER"],
        &["BTC-PERP.LIGHTER"],
    )]
    #[case::all_closed(&["ETH-PERP.LIGHTER"], &[], &["ETH-PERP.LIGHTER"])]
    #[case::two_removed(
        &["ETH-PERP.LIGHTER", "BTC-PERP.LIGHTER", "DOGE-PERP.LIGHTER"],
        &["DOGE-PERP.LIGHTER"],
        &["BTC-PERP.LIGHTER", "ETH-PERP.LIGHTER"],
    )]
    #[case::full_swap(
        &["ETH-PERP.LIGHTER"],
        &["BTC-PERP.LIGHTER"],
        &["ETH-PERP.LIGHTER"],
    )]
    fn replace_positions_returns_removed_ids(
        #[case] prior: &[&str],
        #[case] next: &[&str],
        #[case] expected_removed: &[&str],
    ) {
        // Pins the contract the consumption loop relies on to emit flat
        // PositionStatusReports for externally-closed positions.
        // Regression to `Vec::new()` would silently swallow closures.
        let state = WsDispatchState::new();
        let prior_reports: Vec<PositionStatusReport> =
            prior.iter().map(|i| position_at(i)).collect();
        state.replace_position_snapshot(&prior_reports, &[], &[]);

        let next_reports: Vec<PositionStatusReport> = next.iter().map(|i| position_at(i)).collect();
        let removed = state.replace_position_snapshot(&next_reports, &[], &[]);
        let expected: Vec<InstrumentId> = expected_removed
            .iter()
            .map(|i| InstrumentId::from(*i))
            .collect();

        assert_eq!(removed, expected);
    }

    #[rstest]
    fn derive_client_order_index_fits_in_31_bits() {
        // Venue rejects values above 2^31-1 with `21727 invalid client
        // order index`. Property-style: derive a wide range of distinct
        // cloids and assert each result stays inside the venue-safe
        // window. A mask widening regression would fail here even with
        // a single value out of bounds.
        let state = WsDispatchState::new();

        for n in 0..512_u32 {
            let cid = ClientOrderId::new(format!("ORDER-{n}").as_str());
            let derived = state.derive_client_order_index(&cid);
            assert!(derived >= 0, "negative derived index: {derived}");
            assert!(
                derived <= 0x7fff_ffff,
                "index {derived} exceeds 31-bit venue cap",
            );
        }
    }

    #[rstest]
    fn quantity_to_ticks_scales_by_decimals() {
        let qty = Quantity::from("0.1336");
        assert_eq!(quantity_to_ticks(&qty, 4).unwrap(), 1_336);
    }

    // Sanity check: an i64-overflowing quantity must surface the i64-stage
    // error rather than silently truncating. The Decimal multiplication
    // pushes well past i64::MAX so `decimal_trunc_to_i64` short-circuits.
    // A precision-0 quantity at 1e10 is well inside the Nautilus
    // `Quantity` raw cap (~3.4e29 with high-precision), but scaling by
    // `10^16` pushes it to 1e26 - far past i64::MAX (~9.22e18). The
    // wrapping `with_context` must surface the typed overflow message
    // rather than silently truncating.
    #[rstest]
    fn quantity_to_ticks_rejects_i64_overflow() {
        let qty = Quantity::from_decimal_dp(Decimal::from(10_000_000_000_i64), 0).unwrap();
        let err = quantity_to_ticks(&qty, 16).unwrap_err();
        assert!(
            err.to_string().contains("overflows i64"),
            "expected i64 overflow error, was: {err}",
        );
    }

    #[rstest]
    fn price_to_ticks_scales_by_decimals() {
        let price = Price::from("2352.74");
        assert_eq!(price_to_ticks(&price, 2).unwrap(), 235_274);
    }

    #[rstest]
    fn price_to_ticks_rejects_overflow_above_u32() {
        let price = Price::from("100000000.00");
        let err = price_to_ticks(&price, 2).unwrap_err();
        assert!(err.to_string().contains("overflows u32"));
    }

    // Pins `decimal_trunc_to_i64` semantics directly so its truncation
    // (toward zero) and overflow contract is asserted independently of any
    // caller that happens to feed it integer-valued Decimals.
    #[rstest]
    #[case::positive_fractional_truncs_toward_zero("3.9", 3)]
    #[case::negative_fractional_truncs_toward_zero("-3.9", -3)]
    #[case::integer_passes_through("42", 42)]
    #[case::zero("0", 0)]
    fn decimal_trunc_to_i64_truncates_toward_zero(#[case] input: &str, #[case] expected: i64) {
        let d = Decimal::from_str(input).unwrap();
        assert_eq!(decimal_trunc_to_i64(d).unwrap(), expected);
    }

    #[rstest]
    fn decimal_trunc_to_i64_rejects_above_i64_max() {
        // i64::MAX is 9223372036854775807; 9.3e18 is above it.
        let d = Decimal::from_str("9300000000000000000").unwrap();
        let err = decimal_trunc_to_i64(d).unwrap_err();
        assert!(
            err.to_string().contains("does not fit in i64"),
            "expected i64 fit error, was: {err}",
        );
    }

    #[rstest]
    #[case::buy_widen(Decimal::new(10_000, 2), true, 2, 50, 10_050)]
    #[case::sell_widen(Decimal::new(10_000, 2), false, 2, 50, 9_950)]
    #[case::buy_ceil(Decimal::new(7_915_055, 2), true, 2, 1, 7_915_847)]
    #[case::sell_floor(Decimal::new(7_915_055, 2), false, 2, 1, 7_914_263)]
    #[case::zero_bps_buy(Decimal::new(123_456, 2), true, 2, 0, 123_456)]
    #[case::zero_bps_sell(Decimal::new(123_456, 2), false, 2, 0, 123_456)]
    #[case::maximum_bps_buy(Decimal::new(10_000, 2), true, 2, 9_999, 19_999)]
    #[case::maximum_bps_sell(Decimal::new(10_000, 2), false, 2, 9_999, 1)]
    fn derive_market_order_price_ticks_cases(
        #[case] base: Decimal,
        #[case] is_buy: bool,
        #[case] price_precision: u8,
        #[case] slippage_bps: u32,
        #[case] expected: u32,
    ) {
        let ticks =
            derive_market_order_price_ticks(base, is_buy, price_precision, slippage_bps).unwrap();
        assert_eq!(ticks, expected);
    }

    #[rstest]
    #[case::excess_sell_slippage(Decimal::new(10_000, 2), false, 2, 10_000)]
    #[case::underflow_at_precision(Decimal::new(5, 6), false, 4, 50)]
    fn derive_market_order_price_ticks_rejects_zero_cap(
        #[case] base: Decimal,
        #[case] is_buy: bool,
        #[case] price_precision: u8,
        #[case] slippage_bps: u32,
    ) {
        let err = derive_market_order_price_ticks(base, is_buy, price_precision, slippage_bps)
            .unwrap_err();
        assert!(err.to_string().contains("rounds to 0 ticks"));
    }

    #[rstest]
    #[case::buy_mid_2dp(Decimal::new(50, 2), true, 2, 50, 100, 51)]
    #[case::sell_mid_2dp(Decimal::new(50, 2), false, 2, 50, 100, 49)]
    #[case::buy_clamped_below_cap_2dp(Decimal::new(98, 2), true, 2, 500, 100, 99)]
    #[case::buy_at_max_tick_clamped_2dp(Decimal::new(99, 2), true, 2, 50, 100, 99)]
    #[case::sell_at_min_tick_clamped_2dp(Decimal::new(1, 2), false, 2, 50, 100, 1)]
    #[case::sell_heavy_slippage_clamped_2dp(Decimal::new(2, 2), false, 2, 9_999, 100, 1)]
    #[case::buy_clamped_below_cap_3dp(Decimal::new(999, 3), true, 3, 50, 1_000, 999)]
    #[case::sell_at_min_tick_clamped_3dp(Decimal::new(1, 3), false, 3, 50, 1_000, 1)]
    fn derive_binary_option_market_order_price_ticks_clamps_inside_payout(
        #[case] base: Decimal,
        #[case] is_buy: bool,
        #[case] price_precision: u8,
        #[case] slippage_bps: u32,
        #[case] settlement_cap: i32,
        #[case] expected: u32,
    ) {
        let ticks = derive_binary_option_market_order_price_ticks(
            base,
            is_buy,
            price_precision,
            slippage_bps,
            settlement_cap,
        )
        .unwrap();
        assert_eq!(ticks, expected);
    }

    #[rstest]
    #[case::zero_quote(Decimal::ZERO, true, 2, 50, 100)]
    #[case::negative_quote(Decimal::new(-1, 2), false, 2, 50, 100)]
    #[case::at_full_payout_2dp(Decimal::ONE, true, 2, 50, 100)]
    #[case::above_full_payout_2dp(Decimal::new(101, 2), true, 2, 50, 100)]
    #[case::at_full_payout_3dp(Decimal::ONE, false, 3, 50, 1_000)]
    fn derive_binary_option_market_order_price_ticks_rejects_out_of_bounds_reference(
        #[case] base: Decimal,
        #[case] is_buy: bool,
        #[case] price_precision: u8,
        #[case] slippage_bps: u32,
        #[case] settlement_cap: i32,
    ) {
        let err = derive_binary_option_market_order_price_ticks(
            base,
            is_buy,
            price_precision,
            slippage_bps,
            settlement_cap,
        )
        .unwrap_err();
        assert!(err.to_string().contains("strictly inside"));
    }

    #[rstest]
    fn pop_pending_sendtx_if_only_within_respects_expected_delay_ms() {
        let dispatch = WsDispatchState::new();
        let mut pending = stub_pending_other(7, 1_000_000_000);
        pending.expected_delay_ms = 2_500;
        dispatch.enqueue_pending_sendtx(pending);

        // At +3000ms (1000ms base + 2500ms expected delay = 3500ms window): still attributable
        let popped =
            dispatch.pop_pending_sendtx_if_only_within(0, UnixNanos::from(4_000_000_000), 1_000);
        assert_eq!(popped.map(|p| p.nonce), Some(7));

        // Past 3500ms window: not attributed
        let mut expired = stub_pending_other(8, 1_000_000_000);
        expired.expected_delay_ms = 2_500;
        dispatch.enqueue_pending_sendtx(expired);
        assert!(
            dispatch
                .pop_pending_sendtx_if_only_within(0, UnixNanos::from(4_600_000_000), 1_000)
                .is_none()
        );
    }

    #[rstest]
    fn ack_pending_sendtx_with_delay_holds_until_signed_expiry_and_extends_queued_key() {
        let dispatch = WsDispatchState::new();
        let start_ms = 1_700_000_000_000_i64;
        let signed_expiry_ms = start_ms + 300_000;

        let mut taker = stub_pending_create("BO-DELAY-HOLD-1", 10, (start_ms as u64) * 1_000_000);
        taker.expected_delay_ms = 500;
        taker.nonce_hold_until = Some(signed_expiry_ms);

        if let PendingSendTxKind::Create {
            order,
            client_order_index,
            ..
        } = &mut taker.kind
        {
            *client_order_index = dispatch.register_create_identity(order).unwrap();
        }

        dispatch.enqueue_pending_sendtx(taker.clone());

        // Higher-nonce cancel queued on the same API key before taker ACK extends delay
        let mut cancel = stub_pending_other(11, ((start_ms + 100) as u64) * 1_000_000);
        cancel.expected_delay_ms = 400;
        dispatch.enqueue_pending_sendtx(cancel);

        // Late ACK arrives at start + 600ms (remaining_ms == 0) with predicted execution at +4000ms
        let ack_now = UnixNanos::from_millis((start_ms + 600) as u64);
        let acked = dispatch
            .ack_pending_sendtx_with_delay(
                Some(42),
                0,
                Some(&taker.tx_hash),
                Some(start_ms + 4_000),
                ack_now,
                15_000,
            )
            .unwrap();
        assert_eq!(acked.nonce, 10);
        assert_eq!(acked.expected_delay_ms, 3_400);

        // Higher-nonce queued tx inherited the extended deadline (start + 4000 - (start + 100) = 3900ms)
        let queued_cancel = dispatch.pending_sendtx.lock().front().unwrap().clone();
        assert_eq!(queued_cancel.nonce, 11);
        assert_eq!(queued_cancel.expected_delay_ms, 3_900);

        // Hold persists well past exec_until_ms + 5s while signed transaction has not expired
        assert!(dispatch.has_active_delayed_nonce_hold(0, 10, start_ms + 60_000));
        // Hold drops only once expiry_cutoff_ms passes signed_expiry_ms
        assert!(!dispatch.has_active_delayed_nonce_hold(0, 10, signed_expiry_ms + 1));
    }

    #[rstest]
    fn acked_delayed_modify_hold_is_scoped_to_submission_epoch_and_nonce() {
        let dispatch = WsDispatchState::new();
        let cloid = ClientOrderId::new("BO-MOD-SCOPE-1");
        let instrument_id = InstrumentId::from("ETH-PERP.LIGHTER");
        let start_ms = 1_700_000_000_000_i64;

        let cmd1 = ModifyOrder::new(
            TraderId::from("TRADER-001"),
            None,
            StrategyId::from("S-001"),
            instrument_id,
            cloid,
            None,
            Some(Quantity::from("10.0000")),
            Some(Price::from("0.55")),
            None,
            UUID4::new(),
            UnixNanos::from_millis(start_ms as u64),
            None,
            None,
            None,
        );

        let cmd2 = ModifyOrder::new(
            TraderId::from("TRADER-001"),
            None,
            StrategyId::from("S-001"),
            instrument_id,
            cloid,
            None,
            Some(Quantity::from("12.0000")),
            Some(Price::from("0.56")),
            None,
            UUID4::new(),
            UnixNanos::from_millis((start_ms + 100) as u64),
            None,
            None,
            None,
        );

        assert!(dispatch.set_pending_modify_action(&cmd1));
        dispatch.set_pending_modify_nonce(&cloid, cmd1.command_id, 0, 20);

        let modify_tx = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Modify {
                command_id: cmd1.command_id,
                client_order_id: cloid,
                strategy_id: StrategyId::from("S-001"),
                instrument_id,
                venue_order_id: None,
            },
            submitted_at: UnixNanos::from_millis(start_ms as u64),
            expected_delay_ms: 1_000,
            nonce: 20,
            nonce_hold_until: Some(start_ms + 300_000),
            nonce_allocation_id: 1,
            api_key_index: 0,
            tx_hash: "mod-hash-20".to_string(),
        };

        dispatch.enqueue_pending_sendtx(modify_tx);
        dispatch
            .ack_pending_sendtx_with_delay(
                None,
                0,
                Some("mod-hash-20"),
                Some(start_ms + 1_000),
                UnixNanos::from_millis(start_ms as u64),
                15_000,
            )
            .unwrap();
        assert!(dispatch.has_active_delayed_nonce_hold(0, 20, start_ms));

        // First modify resolves and a second modify starts on the same cloid with nonce 21
        assert!(dispatch.clear_pending_modify_if_command(&cloid, cmd1.command_id));
        assert!(dispatch.set_pending_modify_action(&cmd2));
        dispatch.set_pending_modify_nonce(&cloid, cmd2.command_id, 0, 21);

        // Earlier delayed modify (nonce 20) was definitively cleared, so cmd2 (nonce 21) does not keep it held
        assert!(!dispatch.has_active_delayed_nonce_hold(0, 20, start_ms));

        // Unconfirmed terminal recovery clears pending_order_actions without releasing the delayed nonce hold
        let modify_tx_2 = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Modify {
                command_id: cmd2.command_id,
                client_order_id: cloid,
                strategy_id: StrategyId::from("S-001"),
                instrument_id,
                venue_order_id: None,
            },
            submitted_at: UnixNanos::from_millis((start_ms + 100) as u64),
            expected_delay_ms: 1_000,
            nonce: 21,
            nonce_hold_until: Some(start_ms + 300_000),
            nonce_allocation_id: 2,
            api_key_index: 0,
            tx_hash: "mod-hash-21".to_string(),
        };

        dispatch.enqueue_pending_sendtx(modify_tx_2);
        dispatch
            .ack_pending_sendtx_with_delay(
                None,
                0,
                Some("mod-hash-21"),
                Some(start_ms + 1_100),
                UnixNanos::from_millis((start_ms + 100) as u64),
                15_000,
            )
            .unwrap();
        assert!(dispatch.clear_unconfirmed_modify_if_nonce(&cloid, 0, 21));
        assert!(dispatch.has_active_delayed_nonce_hold(0, 21, start_ms + 100));
        dispatch.release_acked_delayed_nonce(0, 21, "mod-hash-21");
        assert!(!dispatch.has_active_delayed_nonce_hold(0, 21, start_ms + 100));
    }

    #[rstest]
    fn ack_pending_sendtx_with_delay_retains_unpromoted_delayed_cancel_hold() {
        let dispatch = WsDispatchState::new();
        let cloid = ClientOrderId::new("BO-UNPROMOTED-CANCEL-1");
        let cmd_id = UUID4::new();
        let start_ms = 1_700_000_000_000_i64;

        dispatch.register_cancel_command(cloid, cmd_id, true);

        let cancel_tx = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(cmd_id),
                client_order_id: cloid,
                strategy_id: StrategyId::from("S-001"),
                instrument_id: InstrumentId::from("ETH-PERP.LIGHTER"),
                venue_order_id: None,
                emit_cancel_rejected: true,
            },
            submitted_at: UnixNanos::from_millis(start_ms as u64),
            expected_delay_ms: 0,
            nonce: 30,
            nonce_hold_until: Some(start_ms + 300_000),
            nonce_allocation_id: 1,
            api_key_index: 0,
            tx_hash: "unpromoted-cancel-hash".to_string(),
        };

        let inherited = dispatch.enqueue_pending_sendtx_with_delay(42, cancel_tx, start_ms, 1_500);
        assert_eq!(inherited, 1_500);

        // ACK arrives before promote_pending_cancel runs
        let acked = dispatch
            .ack_pending_sendtx_with_delay(
                Some(42),
                0,
                Some("unpromoted-cancel-hash"),
                None,
                UnixNanos::from_millis((start_ms + 100) as u64),
                15_000,
            )
            .unwrap();
        assert_eq!(acked.nonce, 30);
        assert!(dispatch.has_active_delayed_nonce_hold(0, 30, start_ms));
        assert!(
            dispatch
                .tx_delayed_exec_until_ms("unpromoted-cancel-hash")
                .is_some()
        );

        // Unrelated order retirement clears pending_order_actions, yet cancel nonce hold persists
        // until explicit tx release or signed expiry
        dispatch.pending_order_actions.remove(&cloid);
        assert!(dispatch.has_active_delayed_nonce_hold(0, 30, start_ms));
        dispatch.release_acked_delayed_nonce(0, 30, "unpromoted-cancel-hash");
        assert!(!dispatch.has_active_delayed_nonce_hold(0, 30, start_ms));
    }

    #[rstest]
    fn higher_nonce_zero_delay_ack_before_predecessor_retains_hold_and_receives_extension() {
        let dispatch = WsDispatchState::new();
        let start_ms = 1_700_000_000_000_i64;
        let signed_expiry_ms = start_ms + 300_000;

        let mut taker = stub_pending_create("BO-OOO-ACK-1", 40, (start_ms as u64) * 1_000_000);
        taker.nonce_hold_until = Some(signed_expiry_ms);

        if let PendingSendTxKind::Create {
            order,
            client_order_index,
            ..
        } = &mut taker.kind
        {
            *client_order_index = dispatch.register_create_identity(order).unwrap();
        }

        dispatch.enqueue_pending_sendtx_with_delay(42, taker.clone(), start_ms, 140);

        // Cancel N+1 arrives after local 140ms elapsed -> 0 local delay
        let cancel_ts = start_ms + 200;

        let cancel = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(UUID4::new()),
                client_order_id: ClientOrderId::new("BO-OOO-CANCEL-1"),
                strategy_id: StrategyId::from("S-001"),
                instrument_id: InstrumentId::from("ETH-PERP.LIGHTER"),
                venue_order_id: None,
                emit_cancel_rejected: true,
            },
            submitted_at: UnixNanos::from_millis(cancel_ts as u64),
            expected_delay_ms: 0,
            nonce: 41,
            nonce_hold_until: Some(signed_expiry_ms),
            nonce_allocation_id: 2,
            api_key_index: 0,
            tx_hash: "ooo-cancel-41".to_string(),
        };

        let inherited = dispatch.enqueue_pending_sendtx_with_delay(42, cancel, cancel_ts, 0);
        assert_eq!(inherited, 0);

        // Cancel 41 ACKs FIRST with no prediction while taker 40 is still pending in queue
        let ack_41 = dispatch
            .ack_pending_sendtx_with_delay(
                Some(42),
                0,
                Some("ooo-cancel-41"),
                None,
                UnixNanos::from_millis((cancel_ts + 10) as u64),
                15_000,
            )
            .unwrap();
        assert_eq!(ack_41.nonce, 41);
        assert!(dispatch.has_active_delayed_nonce_hold(0, 41, cancel_ts));

        // Taker 40 ACKs LATER with predicted execution at start + 5000ms -> extends cancel 41 too
        let ack_40 = dispatch
            .ack_pending_sendtx_with_delay(
                Some(42),
                0,
                Some(&taker.tx_hash),
                Some(start_ms + 5_000),
                UnixNanos::from_millis((cancel_ts + 20) as u64),
                15_000,
            )
            .unwrap();
        assert_eq!(ack_40.nonce, 40);
        assert_eq!(
            dispatch.tx_delayed_exec_until_ms("ooo-cancel-41"),
            Some(start_ms + 5_000),
        );
    }

    #[rstest]
    fn test_perp_ack_with_future_predicted_time_and_queued_predecessor_skips_delayed_hold() {
        let dispatch = WsDispatchState::new();
        let start_ms = 1_700_000_000_000_i64;
        let signed_expiry_ms = start_ms + 300_000;

        let mut perp_1 = stub_pending_create("PERP-NO-DELAY-1", 50, (start_ms as u64) * 1_000_000);
        perp_1.nonce_hold_until = Some(signed_expiry_ms);

        let mut perp_2 =
            stub_pending_create("PERP-NO-DELAY-2", 51, ((start_ms + 10) as u64) * 1_000_000);
        perp_2.nonce_hold_until = Some(signed_expiry_ms);

        assert_eq!(
            dispatch.enqueue_pending_sendtx_with_delay(42, perp_1.clone(), start_ms, 0),
            0,
        );
        assert_eq!(
            dispatch.enqueue_pending_sendtx_with_delay(42, perp_2.clone(), start_ms + 10, 0),
            0,
        );

        // Even with a queued lower-nonce perp tx and a future predicted_execution_time_ms
        // (e.g. venue/local clock skew), pure perp ACKs must not enter acked_delayed_txs.
        let ack_2 = dispatch
            .ack_pending_sendtx_with_delay(
                Some(42),
                0,
                Some(&perp_2.tx_hash),
                Some(start_ms + 5_000),
                UnixNanos::from_millis((start_ms + 20) as u64),
                15_000,
            )
            .unwrap();
        assert_eq!(ack_2.nonce, 51);
        assert!(!dispatch.has_active_delayed_nonce_hold(0, 50, start_ms));
        assert_eq!(dispatch.tx_delayed_exec_until_ms(&perp_2.tx_hash), None);

        let ack_1 = dispatch
            .ack_pending_sendtx_with_delay(
                Some(42),
                0,
                Some(&perp_1.tx_hash),
                Some(start_ms + 5_000),
                UnixNanos::from_millis((start_ms + 30) as u64),
                15_000,
            )
            .unwrap();
        assert_eq!(ack_1.nonce, 50);
        assert!(!dispatch.has_active_delayed_nonce_hold(0, 50, start_ms));
        assert_eq!(dispatch.tx_delayed_exec_until_ms(&perp_1.tx_hash), None);
    }

    fn stub_pending_create(
        client_order_id: &str,
        nonce: i64,
        submitted_at_ns: u64,
    ) -> PendingSendTx {
        use nautilus_model::orders::builder::OrderTestBuilder;

        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(InstrumentId::from("ETH-PERP.LIGHTER"))
            .client_order_id(ClientOrderId::new(client_order_id))
            .quantity(Quantity::from("0.01"))
            .build();

        PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Create {
                command_id: None,
                order: Box::new(order),
                client_order_index: nonce,
            },
            submitted_at: UnixNanos::from(submitted_at_ns),
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: 0,
            tx_hash: format!("hash{nonce:02x}"),
        }
    }

    fn stub_pending_other(nonce: i64, submitted_at_ns: u64) -> PendingSendTx {
        PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Other,
            submitted_at: UnixNanos::from(submitted_at_ns),
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: 0,
            tx_hash: format!("hash{nonce:02x}"),
        }
    }

    fn pending_cloid(p: &PendingSendTx) -> Option<ClientOrderId> {
        match &p.kind {
            PendingSendTxKind::Create { order, .. } => Some(order.client_order_id()),
            PendingSendTxKind::Cancel {
                client_order_id, ..
            }
            | PendingSendTxKind::Modify {
                client_order_id, ..
            } => Some(*client_order_id),
            PendingSendTxKind::CreateGroup { .. } | PendingSendTxKind::Other => None,
        }
    }

    #[rstest]
    fn enqueue_then_pop_head_is_fifo_across_kinds() {
        // Pins FIFO order across mixed kinds: cancel/modify/leverage entries
        // share the queue with creates so the venue ACK order is preserved.
        // Without this, a non-create ACK would pop a pending create and the
        // real create rejection would land unattributed.
        let state = WsDispatchState::new();
        let now = UnixNanos::from(1_000_000_000);

        state.enqueue_pending_sendtx(stub_pending_create("A", 10, now.as_u64()));
        state.enqueue_pending_sendtx(stub_pending_other(11, now.as_u64() + 1));
        state.enqueue_pending_sendtx(stub_pending_create("B", 12, now.as_u64() + 2));

        let first = state.pop_pending_sendtx_head().expect("head present");
        assert_eq!(pending_cloid(&first), Some(cloid("A")));
        let second = state.pop_pending_sendtx_head().expect("second present");
        assert!(matches!(second.kind, PendingSendTxKind::Other));
        let third = state.pop_pending_sendtx_head().expect("third present");
        assert_eq!(pending_cloid(&third), Some(cloid("B")));
        assert!(state.pop_pending_sendtx_head().is_none());
    }

    #[rstest]
    #[case::ack(false)]
    #[case::rejection(true)]
    fn hashless_response_preserves_single_batch_member(#[case] within_window: bool) {
        let state = WsDispatchState::new();
        let mut pending = stub_pending_other(17, 1_000_000_000);
        pending.batch_id = Some("cancel-batch:member".to_string());
        state.enqueue_pending_sendtx(pending);
        let popped = if within_window {
            state.pop_pending_sendtx_if_only_within(0, UnixNanos::from(1_500_000_000), 1_000)
        } else {
            state.pop_pending_sendtx_if_only(0)
        };

        assert!(popped.is_none());
        let remaining = state.drain_pending_sendtx(0);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].nonce, 17);
        assert_eq!(
            remaining[0].batch_id.as_deref(),
            Some("cancel-batch:member")
        );
        assert_eq!(remaining[0].tx_hash, "hash11");
    }

    #[rstest]
    fn pop_within_window_attributes_only_recent_head() {
        let state = WsDispatchState::new();
        let submitted_ns = 1_000_000_000_u64;
        state.enqueue_pending_sendtx(stub_pending_create("A", 1, submitted_ns));

        let within = UnixNanos::from(submitted_ns + 500 * 1_000_000);
        assert!(
            state
                .pop_pending_sendtx_if_only_within(0, within, 1_000)
                .is_some(),
        );

        state.enqueue_pending_sendtx(stub_pending_create("B", 2, submitted_ns));
        let outside = UnixNanos::from(submitted_ns + 1_500 * 1_000_000);
        assert!(
            state
                .pop_pending_sendtx_if_only_within(0, outside, 1_000)
                .is_none(),
            "outside the attribution window the head must not pop",
        );
        assert_eq!(state.pending_sendtx_len(), 1, "head must remain queued");
    }

    #[rstest]
    fn enqueue_does_not_prune_stale_entries() {
        // A stale head must be preserved so a late ACK / rejection still pops
        // the entry it belongs to.
        let state = WsDispatchState::new();
        state.enqueue_pending_sendtx(stub_pending_create("stale", 1, 0));
        state.enqueue_pending_sendtx(stub_pending_create("fresh", 2, 600_000 * 1_000_000));

        assert_eq!(
            state.pending_sendtx_len(),
            2,
            "stale head must be preserved"
        );
        let head = state.pop_pending_sendtx_head().expect("stale at head");
        assert_eq!(pending_cloid(&head), Some(cloid("stale")));
    }

    #[rstest]
    fn remove_pending_by_hash_targets_the_matching_entry() {
        // Hash removal must attribute regardless of queue position so an
        // out-of-order venue response never pops the wrong entry.
        let state = WsDispatchState::new();
        let now = UnixNanos::from(1_000_000_000);
        state.enqueue_pending_sendtx(stub_pending_create("A", 10, now.as_u64()));
        state.enqueue_pending_sendtx(stub_pending_other(11, now.as_u64() + 1));
        state.enqueue_pending_sendtx(stub_pending_create("B", 12, now.as_u64() + 2));

        let removed = state
            .remove_pending_sendtx_by_hash(0, "hash0b")
            .expect("hash for nonce 11 removed");
        assert_eq!(removed.nonce, 11);
        assert_eq!(state.pending_sendtx_len(), 2);

        assert!(
            state.remove_pending_sendtx_by_hash(0, "hash0b").is_none(),
            "removed hash must not match again",
        );

        let upper = state
            .remove_pending_sendtx_by_hash(0, "0xHASH0C")
            .expect("hash comparison is case-insensitive and prefix-tolerant");
        assert_eq!(pending_cloid(&upper), Some(cloid("B")));

        let head = state.pop_pending_sendtx_head().expect("A still queued");
        assert_eq!(pending_cloid(&head), Some(cloid("A")));
    }

    #[rstest]
    fn drain_pending_returns_all_entries_in_order() {
        let state = WsDispatchState::new();
        let now = UnixNanos::from(1_000_000_000);
        state.enqueue_pending_sendtx(stub_pending_create("A", 10, now.as_u64()));
        state.enqueue_pending_sendtx(stub_pending_other(11, now.as_u64() + 1));

        let drained = state.drain_pending_sendtx(0);

        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].nonce, 10);
        assert_eq!(drained[1].nonce, 11);
        assert_eq!(state.pending_sendtx_len(), 0);
        assert!(state.drain_pending_sendtx(0).is_empty());
    }

    #[rstest]
    fn reconnect_drain_keeps_replacement_epoch_enqueues_on_both_sides_of_cleanup() {
        let state = WsDispatchState::new();
        let mut disconnected = stub_pending_create("OLD", 10, 10);
        disconnected.connection_epoch = 4;
        let mut replacement_before_cleanup = stub_pending_other(11, 11);
        replacement_before_cleanup.connection_epoch = 5;

        state.enqueue_pending_sendtx(disconnected);
        state.enqueue_pending_sendtx(replacement_before_cleanup);

        let drained = state.drain_pending_sendtx(4);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].connection_epoch, 4);
        assert_eq!(drained[0].nonce, 10);
        assert_eq!(pending_cloid(&drained[0]), Some(cloid("OLD")));

        {
            let queue = state.pending_sendtx.lock();
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].connection_epoch, 5);
            assert_eq!(queue[0].nonce, 11);
            assert!(matches!(queue[0].kind, PendingSendTxKind::Other));
        }

        let mut replacement_after_cleanup = stub_pending_create("NEW", 12, 12);
        replacement_after_cleanup.connection_epoch = 5;
        state.enqueue_pending_sendtx(replacement_after_cleanup);

        let queue = state.pending_sendtx.lock();
        assert_eq!(queue.len(), 2);
        assert_eq!(
            queue
                .iter()
                .map(|pending| (pending.connection_epoch, pending.nonce))
                .collect::<Vec<_>>(),
            vec![(5, 11), (5, 12)],
        );
        assert!(matches!(queue[0].kind, PendingSendTxKind::Other));
        assert_eq!(pending_cloid(&queue[1]), Some(cloid("NEW")));
    }

    #[rstest]
    fn account_streams_ready_starts_pending() {
        let ready = AccountStreamsReady::new();
        assert!(!ready.all_ready());
        assert_eq!(
            ready.pending(),
            vec!["orders", "trades", "positions", "assets", "user_stats"]
        );
    }

    #[rstest]
    fn account_streams_ready_all_marked_is_ready() {
        let ready = AccountStreamsReady::new();
        ready.mark_orders();
        ready.mark_trades();
        ready.mark_positions();
        ready.mark_assets();
        ready.mark_user_stats();
        assert!(ready.all_ready());
        assert!(ready.pending().is_empty());
    }

    #[rstest]
    fn account_streams_ready_partial_marks_keep_pending_list() {
        let ready = AccountStreamsReady::new();
        ready.mark_orders();
        ready.mark_positions();
        assert!(!ready.all_ready());
        assert_eq!(ready.pending(), vec!["trades", "assets", "user_stats"]);
    }

    #[tokio::test]
    async fn account_streams_ready_await_all_returns_when_all_marked() {
        let ready = AccountStreamsReady::new();
        ready.mark_orders();
        ready.mark_trades();
        ready.mark_positions();
        ready.mark_assets();
        ready.mark_user_stats();
        ready
            .await_all(Duration::from_millis(50))
            .await
            .expect("await_all should return immediately when all flags are set");
    }

    #[tokio::test]
    async fn account_streams_ready_await_all_wakes_when_streams_arrive() {
        let ready = std::sync::Arc::new(AccountStreamsReady::new());
        let producer = std::sync::Arc::clone(&ready);
        let (pending_tx, pending_rx) = tokio::sync::oneshot::channel();
        let mut pending_tx = Some(pending_tx);
        let wait = ready.await_all(Duration::from_secs(30));
        tokio::pin!(wait);

        let producer = tokio::spawn(async move {
            pending_rx.await.expect("readiness waiter parked");
            producer.mark_orders();
            producer.mark_trades();
            producer.mark_positions();
            producer.mark_assets();
            producer.mark_user_stats();
        });

        // Await the waiter before the producer so its completion cannot supply the wakeup
        tokio::time::timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| {
                let result = wait.as_mut().poll(cx);
                if result.is_pending()
                    && let Some(tx) = pending_tx.take()
                {
                    tx.send(()).expect("readiness producer alive");
                }

                result
            }),
        )
        .await
        .expect("marks must wake the waiter before its deadline")
        .expect("await_all should observe the marks");

        assert!(pending_tx.is_none(), "waiter must initially be pending");
        producer.await.unwrap();
    }

    #[tokio::test]
    async fn account_streams_ready_await_all_times_out_with_pending_list() {
        let ready = AccountStreamsReady::new();
        ready.mark_orders();
        ready.mark_trades();

        let err = ready
            .await_all(Duration::from_millis(20))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("positions"),
            "should list pending streams: {msg}"
        );
        assert!(msg.contains("assets"), "should list pending streams: {msg}");
    }

    #[rstest]
    fn account_streams_ready_mark_is_idempotent() {
        let ready = AccountStreamsReady::new();
        ready.mark_orders();
        // Second call must not panic and must not change readiness state.
        ready.mark_orders();
        assert!(!ready.all_ready());
        assert!(!ready.pending().contains(&"orders"));
    }

    #[rstest]
    fn clear_position_cache_drops_entries_without_emitting() {
        // Pins the connect-time clear used to keep stale prior-session
        // positions from leaking past the strict-await gate when the
        // venue's initial `account_all_positions` frame is empty.
        let state = WsDispatchState::new();
        state.replace_position_snapshot(
            &[stub_position_report("ETH-PERP.LIGHTER", "1.0")],
            &[],
            &[],
        );
        assert!(!state.snapshot_positions_with_coverage().0.is_empty());

        state.clear_position_cache();

        let (reports, coverage) = state.snapshot_positions_with_coverage();
        assert!(reports.is_empty());
        assert_eq!(coverage, PositionSnapshotCoverage::default());
    }

    #[rstest]
    fn clear_position_cache_resets_binary_option_positions_and_external_orders() {
        let state = WsDispatchState::new();
        let usdc = Currency::USDC();
        let forty = Money::from("40.000000 USDC");
        state.cache_account_state(AccountState::new(
            AccountId::from("LIGHTER-001"),
            AccountType::Margin,
            vec![AccountBalance::new(forty, Money::zero(usdc), forty)],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ));

        // Seed a prior-session external BO order reserving 35 USDC and a held YES position
        state.bo_collateral.apply_positions(
            &[LighterBinaryOptionPosition {
                market_id: 4206,
                sign: 1,
                size: Decimal::new(100, 0),
                entry_quote: Decimal::ZERO,
                avg_entry_price: Decimal::ZERO,
            }],
            true,
        );

        state
            .bo_collateral
            .apply_order_update(CollateralOrderUpdate {
                key: CollateralOrderKey::External(VenueOrderId::from("ext-9001")),
                venue_order_id: Some(VenueOrderId::from("ext-9001")),
                market_id: 4207,
                side: OrderSide::Sell,
                remaining_qty: Decimal::new(100, 0),
                price: Decimal::new(65, 2),
                full_payout: Decimal::ONE,
                order_version: None,
                updated_at_ns: 0,
                is_resting: true,
                is_open: true,
            });

        // Clear session position cache (as `connect()` does on a new session)
        state.clear_position_cache();

        // Prior external order on 4207 was cleared, so a fresh 35 USDC sell on 4208 fits inside 40 USDC
        state
            .bo_collateral
            .reserve_create(CollateralCreateReservation {
                client_order_id: ClientOrderId::from("BO-NEW-SESSION-OK"),
                instrument_id: InstrumentId::from("ETH-UPDOWN-5M-1-4208-BO.LIGHTER"),
                market_id: 4208,
                side: OrderSide::Sell,
                quantity: Decimal::new(100, 0),
                price: Decimal::new(65, 2),
                full_payout: Decimal::ONE,
                is_resting: true,
            })
            .unwrap();

        // Prior YES position on 4206 was cleared, so a 100 @ 0.65 sell on 4206 needs 35 USDC (total 70 > 40)
        let err = state
            .bo_collateral
            .reserve_create(CollateralCreateReservation {
                client_order_id: ClientOrderId::from("BO-OLD-POS-CLEARED"),
                instrument_id: InstrumentId::from("ETH-UPDOWN-5M-1-4206-BO.LIGHTER"),
                market_id: 4206,
                side: OrderSide::Sell,
                quantity: Decimal::new(100, 0),
                price: Decimal::new(65, 2),
                full_payout: Decimal::ONE,
                is_resting: true,
            })
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral"),
            "expected cleared position to deny unfunded sell, was {err}",
        );
    }

    #[rstest]
    fn position_snapshot_coverage_requires_current_complete_market_row() {
        let state = WsDispatchState::new();

        assert_eq!(state.snapshot_positions_with_coverage().1.perp, None);
        assert_eq!(state.snapshot_positions_with_coverage().1.bo, None);

        state.replace_position_snapshot(&[], &[], &[]);
        assert_eq!(
            state.snapshot_positions_with_coverage().1.perp,
            Some(AHashSet::new()),
        );
        assert_eq!(state.snapshot_positions_with_coverage().1.bo, None);

        state.replace_position_snapshot(&[], &[], &[0]);
        assert_eq!(
            state.snapshot_positions_with_coverage().1.perp,
            Some(AHashSet::from_iter([0])),
        );

        state.apply_position_update(&[], &[], &[0], &[1]);
        assert_eq!(
            state.snapshot_positions_with_coverage().1.perp,
            Some(AHashSet::from_iter([1])),
        );

        state.apply_position_update(&[], &[], &[1], &[]);
        assert_eq!(
            state.snapshot_positions_with_coverage().1.perp,
            Some(AHashSet::new()),
        );

        state.invalidate_position_snapshot();
        state.apply_position_update(&[], &[], &[0], &[]);
        assert_eq!(state.snapshot_positions_with_coverage().1.perp, None);
        assert_eq!(state.snapshot_positions_with_coverage().1.bo, None);
    }

    #[rstest]
    fn position_snapshot_updates_reports_and_coverage_together() {
        let state = WsDispatchState::new();
        let initial = stub_position_report("ETH-PERP.LIGHTER", "1.0");

        state.replace_position_snapshot(std::slice::from_ref(&initial), &[], &[1]);
        let (reports, coverage) = state.snapshot_positions_with_coverage();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].instrument_id, initial.instrument_id);
        assert_eq!(reports[0].quantity, initial.quantity);
        assert_eq!(coverage.perp, Some(AHashSet::from_iter([1])));

        let updated = stub_position_report("ETH-PERP.LIGHTER", "2.0");
        state.apply_position_update(std::slice::from_ref(&updated), &[], &[1], &[2]);
        let (reports, coverage) = state.snapshot_positions_with_coverage();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].instrument_id, updated.instrument_id);
        assert_eq!(reports[0].quantity, updated.quantity);
        assert_eq!(coverage.perp, Some(AHashSet::from_iter([2])));
    }

    #[rstest]
    fn position_snapshot_tracks_perp_and_bo_coverage_independently() {
        let state = WsDispatchState::new();
        let perp = stub_position_report("ETH-PERP.LIGHTER", "1.0");
        let bo_a = stub_position_report("BTC-UPDOWN-15M-4206-BO.LIGHTER", "10.0");
        let bo_b = stub_position_report("ETH-UPDOWN-15M-4207-BO.LIGHTER", "5.0");

        // Perp snapshot alone does not establish BO coverage.
        state.replace_position_snapshot(std::slice::from_ref(&perp), &[], &[]);
        let (_, cov) = state.snapshot_positions_with_coverage();
        assert!(cov.covers_market(0, false));
        assert!(!cov.covers_market(4206, true));
        assert!(cov.is_complete_unscoped(false));
        assert!(!cov.is_complete_unscoped(true));

        // BO snapshot with skipped market 4208 leaves BO incomplete without poisoning perp.
        state.replace_bo_position_snapshot(&[bo_a.clone(), bo_b.clone()], &[], &[4208]);
        let (reports, cov) = state.snapshot_positions_with_coverage();
        assert_eq!(reports.len(), 3);
        assert!(cov.covers_market(0, false));
        assert!(cov.covers_market(4206, true));
        assert!(!cov.covers_market(4208, true));
        assert!(!cov.is_complete_unscoped(true));

        // Incremental BO update retains omitted market bo_b and clears skipped market 4208.
        let bo_a_reduced = stub_position_report("BTC-UPDOWN-15M-4206-BO.LIGHTER", "4.0");
        let removed = state.apply_bo_position_update(
            std::slice::from_ref(&bo_a_reduced),
            &[],
            &[4206, 4208],
            &[],
        );
        assert!(removed.is_empty());
        let (reports, cov) = state.snapshot_positions_with_coverage();
        assert_eq!(reports.len(), 3);
        assert!(cov.is_complete_unscoped(true));

        // Malformed BO invalidates only BO coverage; perp stays intact.
        state.invalidate_bo_position_snapshot();
        let (reports, cov) = state.snapshot_positions_with_coverage();
        assert_eq!(reports.len(), 3);
        assert!(cov.covers_market(0, false));
        assert!(!cov.covers_market(4206, true));

        // Explicit closure removes bo_a while retaining bo_b.
        let removed = state.apply_bo_position_update(&[], &[bo_a.instrument_id], &[4206], &[]);
        assert_eq!(removed, vec![bo_a.instrument_id]);

        // Empty authoritative BO snapshot evicts bo_b without touching perp.
        let removed = state.replace_bo_position_snapshot(&[], &[], &[]);
        assert_eq!(removed, vec![bo_b.instrument_id]);
        let (reports, cov) = state.snapshot_positions_with_coverage();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].instrument_id, perp.instrument_id);
        assert!(cov.is_complete_unscoped(true));
    }

    #[rstest]
    fn clear_account_state_cache_drops_snapshot() {
        // Pins the connect-time clear that prevents a stale account state
        // from satisfying `query_account` after the new session's initial
        // assets frame failed to parse.
        let state = WsDispatchState::new();

        let account_state = AccountState::new(
            AccountId::from("LIGHTER-TEST"),
            AccountType::Margin,
            vec![],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(2),
            None,
        );

        state.cache_account_state(account_state);
        assert!(state.snapshot_account_state().is_some());

        state.clear_account_state_cache();

        assert!(state.snapshot_account_state().is_none());
    }

    #[rstest]
    fn account_streams_ready_reset_clears_flags() {
        // Pins the contract `connect()` relies on for retry / reconnect:
        // a fully-marked handle must clear back to pending so a new WS
        // session does not short-circuit the gate with stale state.
        let ready = AccountStreamsReady::new();
        ready.mark_orders();
        ready.mark_trades();
        ready.mark_positions();
        ready.mark_assets();
        ready.mark_user_stats();
        assert!(ready.all_ready());

        ready.reset();
        assert!(!ready.all_ready());
        assert_eq!(
            ready.pending(),
            vec!["orders", "trades", "positions", "assets", "user_stats"]
        );
    }

    #[rstest]
    #[case(PendingOrderAction::Cancel, true)]
    #[case(PendingOrderAction::CancelUnmarked, false)]
    fn pending_cancel_nonce_does_not_clear_a_newer_action(
        #[case] action: PendingOrderAction,
        #[case] emit_cancel_rejected: bool,
    ) {
        let state = WsDispatchState::new();
        let id = ClientOrderId::from("CANCEL-GENERATION");
        state.set_pending_order_action(id, action);
        state.set_pending_cancel_nonce(&id, 3, 41, emit_cancel_rejected);
        assert_eq!(state.pending_cancel_nonce(&id), Some((3, 41)));
        let old = state.pending_cancel_token(&id, 3, 41).unwrap();
        assert!(!old.is_cancelled());
        state.set_pending_order_action(id, action);
        assert_eq!(state.pending_cancel_nonce(&id), None);
        assert!(old.is_cancelled());
        state.set_pending_cancel_nonce(&id, 3, 42, emit_cancel_rejected);
        let current = state.pending_cancel_token(&id, 3, 42).unwrap();
        state.set_pending_cancel_nonce(&id, 3, 42, emit_cancel_rejected);
        assert!(!state.clear_pending_cancel_if_nonce(&id, 3, 41));
        assert!(!state.clear_pending_cancel_if_nonce(&id, 2, 42));
        assert_eq!(state.pending_cancel_nonce(&id), Some((3, 42)));
        assert!(!current.is_cancelled());
        assert!(state.pending_cancel_token(&id, 2, 42).is_none());
        assert!(state.pending_cancel_token(&id, 3, 41).is_none());
        assert!(state.clear_pending_cancel_if_nonce(&id, 3, 42));
        assert!(current.is_cancelled());
        assert_eq!(state.pending_order_action(&id), None);
        state.set_pending_order_action(id, PendingOrderAction::Modify);
        state.set_pending_cancel_nonce(&id, 3, 43, emit_cancel_rejected);
        assert_eq!(state.pending_cancel_nonce(&id), None);
        assert!(!state.clear_pending_cancel_if_nonce(&id, 3, 43));
        assert_eq!(
            state.pending_order_action(&id),
            Some(PendingOrderAction::Modify)
        );
    }

    #[rstest]
    #[case::new_nonce(42)]
    #[case::reused_nonce(41)]
    fn cancel_promotion_consumes_command_once(#[case] nonce: i64) {
        let state = WsDispatchState::new();
        let id = cloid("CANCEL-PROMOTION");
        let first = UUID4::new();
        let second = UUID4::new();
        state.register_cancel_command(id, first, true);
        assert!(state.promote_pending_cancel(&id, first, 3, 41, true));
        let old = state.pending_cancel_token(&id, 3, 41).unwrap();
        state.register_cancel_command(id, second, false);

        assert_eq!(state.pending_cancel_identity(&id), Some((first, (3, 41))));
        assert_eq!(
            state.pending_order_action(&id),
            Some(PendingOrderAction::Cancel)
        );
        assert!(!old.is_cancelled());
        assert!(state.promote_pending_cancel(&id, second, 3, nonce, false));

        let current = state.pending_cancel_token(&id, 3, nonce).unwrap();
        assert!(!state.promote_pending_cancel(&id, second, 3, nonce, false));
        assert!(!state.promote_pending_cancel(&id, first, 3, 41, true));
        assert!(!state.clear_pending_cancel_if_command(&id, first));
        assert_eq!(
            state.pending_cancel_identity(&id),
            Some((second, (3, nonce)))
        );
        assert_eq!(
            state.pending_order_action(&id),
            Some(PendingOrderAction::CancelUnmarked)
        );
        assert!(old.is_cancelled());
        assert!(!current.is_cancelled());
    }

    #[rstest]
    #[case::marked(true)]
    #[case::unmarked(false)]
    fn cancel_refusal_preserves_submitted_and_queued_commands(#[case] marked: bool) {
        let state = WsDispatchState::new();
        let id = cloid("CANCEL-QUEUED");
        let first = UUID4::new();
        let refused = UUID4::new();
        let queued = UUID4::new();

        let modification = ModifyOrder::new(
            TraderId::from("TESTER-001"),
            None,
            StrategyId::from("S-001"),
            InstrumentId::from("ETH-PERP.LIGHTER"),
            id,
            Some(VenueOrderId::from("789")),
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        state.register_cancel_command(id, first, marked);
        state.promote_pending_cancel(&id, first, 3, 41, marked);
        let token = state.pending_cancel_token(&id, 3, 41).unwrap();
        state.register_cancel_command(id, refused, !marked);
        state.register_cancel_command(id, queued, !marked);

        assert!(state.clear_pending_cancel_if_command(&id, refused));
        assert!(!state.promote_pending_cancel(&id, refused, 3, 42, !marked));
        assert_eq!(state.pending_cancel_identity(&id), Some((first, (3, 41))));
        assert_eq!(
            state.pending_order_action(&id),
            Some(PendingOrderAction::cancel(marked))
        );
        assert!(!token.is_cancelled());
        assert!(state.clear_pending_cancel_if_command(&id, first));
        assert_eq!(state.pending_cancel_identity(&id), None);
        assert_eq!(
            state.pending_order_action(&id),
            Some(PendingOrderAction::cancel(!marked))
        );
        assert!(!state.set_pending_modify_action(&modification));
        assert!(token.is_cancelled());
        assert!(state.clear_pending_cancel_if_command(&id, queued));
        assert_eq!(state.pending_order_action(&id), None);
        assert!(state.set_pending_modify_action(&modification));
    }

    #[rstest]
    fn cancel_terminal_report_invalidates_queued_promotions() {
        let state = WsDispatchState::new();
        let id = cloid("CANCEL-TERMINAL");
        let first = UUID4::new();
        let second = UUID4::new();
        state.register_cancel_command(id, first, true);
        state.promote_pending_cancel(&id, first, 3, 41, true);
        let token = state.pending_cancel_token(&id, 3, 41).unwrap();
        state.register_cancel_command(id, second, false);
        let mut report = stub_open_order_status_report(id.as_str());
        report.order_status = OrderStatus::Canceled;
        let report = state.preserve_pending_order_status(report);

        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert!(!state.promote_pending_cancel(&id, second, 3, 42, false));
        assert_eq!(state.pending_cancel_identity(&id), None);
        assert_eq!(state.pending_order_action(&id), None);
        assert!(token.is_cancelled());
    }

    #[rstest]
    #[case::marked(PendingOrderAction::Cancel, true)]
    #[case::unmarked(PendingOrderAction::CancelUnmarked, false)]
    fn cancel_probe_retirement_preserves_current_and_newer_submissions(
        #[case] action: PendingOrderAction,
        #[case] emit_rejected: bool,
    ) {
        let state = WsDispatchState::new();

        let ids = [
            ClientOrderId::from("CANCEL-OLD"),
            ClientOrderId::from("CANCEL-CURRENT"),
            ClientOrderId::from("CANCEL-NEWER"),
        ];

        let mut tokens = Vec::new();

        for (i, id) in ids.iter().enumerate() {
            let epoch = i as u64 + 1;
            let nonce = i as i64 + 41;
            state.set_pending_order_action(*id, action);
            state.set_pending_cancel_nonce(id, epoch, nonce, emit_rejected);
            tokens.push(state.pending_cancel_token(id, epoch, nonce).unwrap());
        }

        state.stop_cancel_probes_before(2);
        state.stop_cancel_probes_before(1);
        assert_eq!(
            tokens
                .iter()
                .map(CancellationToken::is_cancelled)
                .collect::<Vec<_>>(),
            vec![true, false, false]
        );

        for (i, id) in ids.iter().enumerate() {
            assert_eq!(
                state.pending_cancel_nonce(id),
                Some((i as u64 + 1, i as i64 + 41))
            );
            assert_eq!(state.pending_order_action(id), Some(action));
        }

        state.clear_pending_order_action(&ids[1]);
        assert_eq!(
            tokens
                .iter()
                .map(CancellationToken::is_cancelled)
                .collect::<Vec<_>>(),
            vec![true, true, false]
        );
        assert_eq!(state.pending_cancel_nonce(&ids[1]), None);
        assert_eq!(state.pending_cancel_nonce(&ids[2]), Some((3, 43)));
    }

    #[rstest]
    fn cancel_probe_retirement_preserves_overlapping_modify() {
        let state = WsDispatchState::new();
        let id = ClientOrderId::from("CANCEL-WITH-MODIFY");

        let command = ModifyOrder::new(
            TraderId::from("TESTER-001"),
            None,
            StrategyId::from("S-001"),
            InstrumentId::from("ETH-PERP.LIGHTER"),
            id,
            Some(VenueOrderId::from("789")),
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        assert!(state.set_pending_modify_action(&command));
        state.set_pending_modify_nonce(&id, command.command_id, 1, 40);
        state.set_pending_order_action(id, PendingOrderAction::Cancel);
        state.set_pending_cancel_nonce(&id, 1, 41, true);
        let token = state.pending_cancel_token(&id, 1, 41).unwrap();
        state.stop_cancel_probes_before(2);
        assert!(token.is_cancelled());
        assert_eq!(state.pending_cancel_nonce(&id), Some((1, 41)));
        assert_eq!(state.pending_modify_nonce(&id), Some((1, 40)));
        assert_eq!(
            state.pending_order_action(&id),
            Some(PendingOrderAction::Cancel)
        );
        assert!(state.clear_pending_cancel_if_nonce(&id, 1, 41));
        assert_eq!(
            state.pending_order_action(&id),
            Some(PendingOrderAction::Modify)
        );
        assert_eq!(state.pending_modify_nonce(&id), Some((1, 40)));
    }

    #[rstest]
    fn restore_reconciled_order_serializes_cloid_insertion_with_retirement() {
        use std::sync::Arc;

        use nautilus_model::{
            events::{OrderAccepted, OrderEventAny, OrderSubmitted},
            identifiers::{AccountId, StrategyId, TraderId},
            orders::{Order, OrderTestBuilder},
        };

        let state = Arc::new(WsDispatchState::new());
        let cloid = ClientOrderId::from("O-RESTORE-RACE");
        let venue_order_id = VenueOrderId::from("90001");
        let client_order_index = 10_001_i64;
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("ETH-PERP.LIGHTER"))
            .client_order_id(cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("2300.00"))
            .build();
        order
            .apply(OrderEventAny::Submitted(OrderSubmitted::new(
                TraderId::from("TRADER-001"),
                StrategyId::from("S-001"),
                order.instrument_id(),
                cloid,
                AccountId::from("LIGHTER-001"),
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                TraderId::from("TRADER-001"),
                StrategyId::from("S-001"),
                order.instrument_id(),
                cloid,
                venue_order_id,
                AccountId::from("LIGHTER-001"),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                None,
            )))
            .unwrap();

        // Hold `order_snapshots` shard lock so `restore_reconciled_order` pauses after publishing
        // `order_identities` and before completing `cloid_map` insertion.
        let snapshot_guard = state.order_snapshots.entry(cloid);

        let state_restore = Arc::clone(&state);

        let restore_handle = std::thread::spawn(move || {
            state_restore
                .restore_reconciled_order(&order, client_order_index, venue_order_id, false)
                .unwrap();
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

        while state.order_identity(&cloid).is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for restore_reconciled_order to publish identity",
            );
            std::thread::yield_now();
        }

        // Verify restoration still holds the `cloid_map` shard lock after publishing identity.
        assert!(
            matches!(
                state.cloid_map.try_get(&client_order_index),
                dashmap::try_result::TryResult::Locked,
            ),
            "restore_reconciled_order must hold cloid_map shard lock across identity publication",
        );

        // Start retirement while restoration holds the `cloid_map` shard lock.
        let state_retire = Arc::clone(&state);

        let retire_handle = std::thread::spawn(move || {
            state_retire.retire_order_identity(&cloid);
        });

        // Wait until retirement has moved the identity into `retired_orders` and reached `cloid_map`.
        let retire_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

        while state.retired_orders.identity_for_cloid(&cloid).is_none() {
            assert!(
                std::time::Instant::now() < retire_deadline,
                "timed out waiting for retire_order_identity to record replay entry",
            );
            std::thread::yield_now();
        }

        // Release `order_snapshots` so restoration finishes inserting into `cloid_map`, then
        // retirement unblocks and removes that index.
        drop(snapshot_guard);

        restore_handle.join().unwrap();
        retire_handle.join().unwrap();

        assert!(state.retired_orders.identity_for_cloid(&cloid).is_some());
        assert!(state.order_identities.get(&cloid).is_none());
        assert_eq!(
            state.cloid_map.get(&client_order_index).map(|v| *v),
            None,
            "retired order must not leave a stale active cloid_map index",
        );
    }

    #[cfg(all(feature = "simulation", madsim))]
    mod dst {
        use super::*;

        #[madsim::test]
        async fn account_stream_deadline_uses_virtual_time() {
            let ready = AccountStreamsReady::new();
            ready.mark_orders();
            ready.mark_positions();
            ready.mark_assets();
            ready.mark_user_stats();
            let result = ready.await_all(Duration::from_secs(12)).await;
            assert_eq!(
                result.unwrap_err().to_string(),
                r#"Timeout after 12.0s awaiting Lighter account streams: pending=["trades"]"#
            );
            ready.mark_trades();
            ready.await_all(Duration::ZERO).await.unwrap();
        }
    }
}
