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

//! WebSocket message dispatch for the OKX execution client.
//!
//! Routes incoming [`OKXWsMessage`] variants to the appropriate parsing and
//! event emission paths. Orders with a tracked identity, including submitted
//! orders and registered external limit orders, produce order events. Untracked
//! orders fall back to execution reports for downstream reconciliation.

use std::{collections::VecDeque, fmt::Debug, hash::Hash, ops::ControlFlow, sync::Arc};

use ahash::{AHashMap, AHashSet};
use dashmap::{DashMap, mapref::entry::Entry};
use nautilus_common::{
    cache::fifo::{FifoCache, FifoCacheMap},
    live::dst::time::{self, Duration, Instant},
};
use nautilus_core::{AtomicMap, UUID4, UnixNanos, time::AtomicTime};
use nautilus_live::{
    ExecutionEventEmitter,
    execution::{
        context::{OrderContext, OrderIdentity},
        failure::CommandFailure,
    },
};
use nautilus_model::{
    enums::{AccountType, OrderSide, OrderStatus, OrderType},
    events::{
        OrderAccepted, OrderCanceled, OrderEventAny, OrderFilled, OrderRejected, OrderTriggered,
        OrderUpdated,
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::TRIGGERABLE_ORDER_TYPES,
    reports::{FillReport, OrderStatusReport},
    types::{Currency, Quantity},
};
use parking_lot::{Mutex, MutexGuard};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        consts::{
            OKX_CONDITIONAL_ORDER_TYPES, OKX_FIELD_CLORDID, OKX_FIELD_SCODE, OKX_FIELD_SMSG,
            OKX_FIELD_SUBCODE, OKX_POST_ONLY_CANCEL_REASON, OKX_POST_ONLY_CANCEL_SOURCE,
            OKX_SUCCESS_CODE, validate_okx_client_order_id,
        },
        enums::{
            OKXAdvanceOrderType, OKXAlgoOrderStatus, OKXAlgoOrderType, OKXOrderStatus,
            OKXOrderType, OKXSide,
        },
        failure::{classify_okx_http_failure, classify_okx_venue_code, classify_okx_ws_failure},
        parse::{
            is_market_price, parse_client_order_id, parse_millisecond_timestamp, parse_price,
            parse_quantity,
        },
    },
    http::{
        client::ChaseOrderLink,
        error::OKXHttpError,
        models::{
            OKXAccount, OKXCancelAlgoOrderResponse, OKXOrderAlgo, OKXPosition, OKXSpreadOrder,
        },
    },
    websocket::{
        client::PendingOrderInfo,
        enums::OKXWsOperation,
        handler::{is_post_only_auto_cancel, is_unfilled_rpi_cancel},
        messages::{ExecutionReport, OKXAlgoOrderMsg, OKXOrderMsg, OKXWsMessage},
        parse::{
            FeeCache, FilledQtyCache, OrderStateSnapshot, ParsedOrderEvent, is_quote_sized_order,
            is_terminal_order_state, parse_algo_order_msg, parse_algo_order_status_report,
            parse_cumulative_fill_quantity, parse_order_event, parse_order_msg,
            parse_order_status_report, parse_quote_order_quantity, parse_spread_order_event,
            parse_spread_order_msg, per_fill_fee, update_fee_fill_caches,
            update_fee_fill_caches_if_increased, update_fee_fill_caches_with_quantity,
        },
    },
};

/// Maximum entries held by the dedup sets before the oldest is evicted.
const DEDUP_CAPACITY: usize = 10_000;
const CHASE_CHILD_BIND_TIMEOUT: Duration = Duration::from_secs(2);
const CHASE_ORDER_SOURCE: &str = "34";
const MAX_PENDING_LINKED_CHILDREN: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OrderVenueBinding {
    pub(crate) parent: VenueOrderId,
    pub(crate) chase: Option<VenueOrderId>,
    pub(crate) child: Option<VenueOrderId>,
}

impl OrderVenueBinding {
    fn has_spawned_order(&self) -> bool {
        self.chase.is_some() || self.child.is_some()
    }
}

#[derive(Debug)]
struct OrderLifecycleBindings {
    client_by_parent: AHashMap<VenueOrderId, ClientOrderId>,
    venue_by_client: AHashMap<ClientOrderId, OrderVenueBinding>,
    terminal_client_by_parent: FifoCacheMap<VenueOrderId, ClientOrderId, DEDUP_CAPACITY>,
    algo_parent_lookups: FifoCacheMap<VenueOrderId, Option<RecoveredAlgoParent>, DEDUP_CAPACITY>,
}

impl Default for OrderLifecycleBindings {
    fn default() -> Self {
        Self {
            client_by_parent: AHashMap::new(),
            venue_by_client: AHashMap::new(),
            terminal_client_by_parent: FifoCacheMap::new(),
            algo_parent_lookups: FifoCacheMap::new(),
        }
    }
}

impl OrderLifecycleBindings {
    fn client_order_id(&self, parent: &VenueOrderId) -> Option<ClientOrderId> {
        self.client_by_parent
            .get(parent)
            .or_else(|| self.terminal_client_by_parent.get(parent))
            .copied()
    }

    fn has_other_owner(&self, parent: VenueOrderId, client_order_id: ClientOrderId) -> bool {
        self.client_order_id(&parent)
            .or_else(|| {
                self.recovered_algo_parent(&parent)
                    .map(|order| order.client_order_id)
            })
            .is_some_and(|owner| owner != client_order_id)
    }

    fn has_terminal_owner(&self, client_order_id: ClientOrderId) -> bool {
        self.terminal_client_by_parent
            .iter()
            .any(|(_, owner)| *owner == client_order_id)
    }

    fn recovered_algo_parent(&self, parent_id: &VenueOrderId) -> Option<&RecoveredAlgoParent> {
        self.algo_parent_lookups.get(parent_id)?.as_ref()
    }

    fn allows_algo_child(&self, parent_id: &VenueOrderId, child: &OKXOrderMsg) -> bool {
        self.recovered_algo_parent(parent_id)
            .filter(|parent| {
                matches!(parent.ownership, AlgoChildOwnership::Tracked)
                    && child.source.as_deref() != Some(CHASE_ORDER_SOURCE)
            })
            .is_none_or(|parent| {
                parent.matches_identity(child)
                    && (parent.contains_child(child)
                        || self
                            .venue_by_client
                            .get(&parent.client_order_id)
                            .and_then(|binding| binding.child)
                            .is_some_and(|id| id.as_str() == child.ord_id.as_str()))
            })
    }

    fn allows_terminal_algo_child(
        &self,
        client_order_id: ClientOrderId,
        child: &OKXOrderMsg,
    ) -> bool {
        self.algo_parent_lookups.iter().all(|(id, proof)| {
            proof.as_ref().is_none_or(|parent| {
                parent.client_order_id != client_order_id || self.allows_algo_child(id, child)
            })
        })
    }

    fn recovered_external_algo_child(
        &self,
        parent_id: VenueOrderId,
        child: &OKXOrderMsg,
    ) -> Option<ClientOrderId> {
        let parent = self.recovered_algo_parent(&parent_id)?;

        if matches!(parent.ownership, AlgoChildOwnership::Tracked)
            || self.client_order_id(&parent_id).is_some()
            || !parent.matches_identity(child)
            || (child.algo_cl_ord_id.is_none() && !parent.contains_child(child))
        {
            return None;
        }

        Some(parent.client_order_id)
    }

    fn bind(&mut self, client_order_id: ClientOrderId, venue_order_id: VenueOrderId) -> bool {
        let binding = self.venue_by_client.get(&client_order_id).copied();
        if binding.is_some_and(|binding| binding.parent != venue_order_id) {
            log::error!(
                "Ignoring conflicting order binding for {client_order_id}: expected={:?} received={venue_order_id}",
                binding.map(|binding| binding.parent),
            );
            return false;
        }

        self.client_by_parent
            .insert(venue_order_id, client_order_id);
        self.venue_by_client.insert(
            client_order_id,
            binding.unwrap_or(OrderVenueBinding {
                parent: venue_order_id,
                chase: None,
                child: None,
            }),
        );

        true
    }

    fn finish(&mut self, client_order_id: ClientOrderId, binding: OrderVenueBinding) {
        self.venue_by_client.remove(&client_order_id);

        for id in [
            Some(binding.parent),
            binding.chase,
            binding.child.filter(|_| binding.chase.is_some()),
        ]
        .into_iter()
        .flatten()
        {
            self.client_by_parent.remove(&id);
            self.terminal_client_by_parent.insert(id, client_order_id);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecutionUpdateRoute {
    Tracked(ClientOrderId, OrderContext),
    External,
    Suppressed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkedChildResolution {
    Bound(ClientOrderId),
    Held,
    External,
    Unresolved,
}

#[derive(Clone, Copy, Debug)]
enum AlgoChildOwnership {
    Tracked,
    External,
}

#[derive(Debug)]
struct RecoveredAlgoParent {
    client_order_id: ClientOrderId,
    ownership: AlgoChildOwnership,
    inst_id: Ustr,
    side: OKXSide,
    children: Vec<String>,
}

impl RecoveredAlgoParent {
    fn matches_identity(&self, child: &OKXOrderMsg) -> bool {
        self.inst_id == child.inst_id
            && self.side == child.side
            && child
                .algo_cl_ord_id
                .as_deref()
                .is_none_or(|id| id == self.client_order_id.as_str())
    }

    fn contains_child(&self, child: &OKXOrderMsg) -> bool {
        self.children.iter().any(|id| id == child.ord_id.as_str())
    }
}

#[derive(Debug)]
struct PendingLinkedChild {
    parent_venue_order_id: VenueOrderId,
    candidate_client_order_ids: Vec<ClientOrderId>,
    message: OKXOrderMsg,
    chase_deadline: Option<Instant>,
}

#[derive(Debug)]
struct DedupCache<K>
where
    K: Clone + Debug + Eq + Hash,
{
    inner: Mutex<FifoCache<K, DEDUP_CAPACITY>>,
}

impl<K> DedupCache<K>
where
    K: Clone + Debug + Eq + Hash,
{
    fn new() -> Self {
        Self {
            inner: Mutex::new(FifoCache::new()),
        }
    }

    fn contains(&self, key: &K) -> bool {
        self.inner.lock().contains(key)
    }

    fn insert(&self, key: K) -> bool {
        self.inner.lock().insert(key)
    }

    fn remove(&self, key: &K) {
        self.inner.lock().remove(key);
    }
}

/// Shared state for cross-stream event deduplication between the private
/// and business WebSocket dispatch loops.
#[derive(Debug)]
pub struct WsDispatchState {
    pub order_identities: DashMap<ClientOrderId, OrderIdentity>,
    order_contexts: DashMap<ClientOrderId, OrderContext>,
    regular_order_updates: DashMap<ClientOrderId, RegularOrderUpdate>,
    pub(crate) algo_order_states: DashMap<ClientOrderId, AlgoOrderState>,
    pub(crate) pending_orders: Arc<DashMap<String, PendingOrderInfo>>,
    pub(crate) pending_cancels: Arc<DashMap<String, PendingOrderInfo>>,
    pub(crate) pending_amends: Arc<DashMap<String, PendingOrderInfo>>,
    pub(crate) pending_command_ids: Arc<DashMap<String, Vec<(ClientOrderId, UUID4)>>>,
    accepted_venue_order_ids: Mutex<FifoCacheMap<ClientOrderId, VenueOrderId, DEDUP_CAPACITY>>,
    triggered_orders: DedupCache<ClientOrderId>,
    filled_orders: DedupCache<ClientOrderId>,
    terminal_orders: DedupCache<ClientOrderId>,
    emitted_trades: DedupCache<(InstrumentId, TradeId)>,
    post_only_rejections: DedupCache<Ustr>,
    lifecycle_bindings: Mutex<OrderLifecycleBindings>,
    pending_linked_children: Mutex<VecDeque<PendingLinkedChild>>,
    linked_child_notify: tokio::sync::Notify,
}

#[derive(Clone, Copy, Debug)]
struct RegularOrderUpdate {
    ord_id: Ustr,
    ts_last: UnixNanos,
    wire_size: Option<Decimal>,
}

#[derive(Debug)]
pub(crate) struct AlgoOrderState {
    pub(crate) order_type: OKXAlgoOrderType,
    pub(crate) ts_last: UnixNanos,
    pub(crate) advance_ord_type: Option<OKXAdvanceOrderType>,
    pub(crate) submit_ack_ambiguous: bool,
}

impl Default for WsDispatchState {
    fn default() -> Self {
        Self {
            order_identities: DashMap::new(),
            order_contexts: DashMap::new(),
            regular_order_updates: DashMap::new(),
            algo_order_states: DashMap::new(),
            pending_orders: Arc::new(DashMap::new()),
            pending_cancels: Arc::new(DashMap::new()),
            pending_amends: Arc::new(DashMap::new()),
            pending_command_ids: Arc::new(DashMap::new()),
            accepted_venue_order_ids: Mutex::new(FifoCacheMap::new()),
            triggered_orders: DedupCache::new(),
            filled_orders: DedupCache::new(),
            terminal_orders: DedupCache::new(),
            emitted_trades: DedupCache::new(),
            post_only_rejections: DedupCache::new(),
            lifecycle_bindings: Mutex::new(OrderLifecycleBindings::default()),
            pending_linked_children: Mutex::new(VecDeque::new()),
            linked_child_notify: tokio::sync::Notify::new(),
        }
    }
}

impl WsDispatchState {
    // Creates a dispatch state sharing the pending operation maps
    // with the WebSocket client that populates them
    pub(crate) fn with_pending_maps(
        pending_orders: Arc<DashMap<String, PendingOrderInfo>>,
        pending_cancels: Arc<DashMap<String, PendingOrderInfo>>,
        pending_amends: Arc<DashMap<String, PendingOrderInfo>>,
        pending_command_ids: Arc<DashMap<String, Vec<(ClientOrderId, UUID4)>>>,
    ) -> Self {
        Self {
            pending_orders,
            pending_cancels,
            pending_amends,
            pending_command_ids,
            ..Default::default()
        }
    }

    pub(crate) fn track_order_context(&self, context: OrderContext) {
        self.order_contexts
            .insert(context.identity.client_order_id, context);
    }

    pub(crate) fn register_external_order(
        &self,
        context: OrderContext,
        venue_order_id: VenueOrderId,
    ) {
        let client_order_id = context.identity.client_order_id;
        self.track_order_context(context);
        self.bind_order(client_order_id, venue_order_id);
        self.insert_accepted(client_order_id, venue_order_id);
    }

    pub(crate) fn restore_chase_order(
        &self,
        mut context: OrderContext,
        link: ChaseOrderLink,
        report: &OrderStatusReport,
    ) {
        let client_order_id = context.identity.client_order_id;
        let venue_order_id = link.regular.or(link.chase).unwrap_or(link.parent);

        if !report.order_status.is_open()
            || context.identity.order_type != OrderType::StopMarket
            || report.order_type != context.identity.order_type
            || report.order_side != Some(context.identity.order_side)
            || report.client_order_id != Some(client_order_id)
            || report.venue_order_id != venue_order_id
            || report.instrument_id != link.instrument_id
            || context.identity.instrument_id != link.instrument_id
        {
            return;
        }

        let ts_last = report.ts_last;
        let mut bindings = self.lifecycle_bindings.lock();

        if self.contains_terminal(&client_order_id) {
            return;
        }

        if let Some(current) = bindings.venue_by_client.get(&client_order_id)
            && (current.parent != link.parent
                || current.chase.is_some_and(|id| link.chase != Some(id))
                || current.child.is_some_and(|id| link.regular != Some(id))
                || self
                    .algo_order_states
                    .get(&client_order_id)
                    .is_some_and(|state| state.ts_last > ts_last))
        {
            return;
        }

        let ids = [Some(link.parent), link.chase, link.regular];
        if ids.iter().flatten().any(|id| {
            bindings
                .client_order_id(id)
                .is_some_and(|id| id != client_order_id)
        }) {
            log::warn!("Ignoring conflicting recovered OKX chase binding for {client_order_id}");
            return;
        }

        context.quantity = report.quantity;
        context.trigger_price = report.trigger_price;
        context.trigger_type = report.trigger_type;
        self.track_order_context(context);
        self.algo_order_states.insert(
            client_order_id,
            AlgoOrderState {
                order_type: OKXAlgoOrderType::Trigger,
                ts_last,
                advance_ord_type: Some(OKXAdvanceOrderType::Chase),
                submit_ack_ambiguous: false,
            },
        );

        for id in ids.into_iter().flatten() {
            bindings.client_by_parent.insert(id, client_order_id);
        }

        bindings.venue_by_client.insert(
            client_order_id,
            OrderVenueBinding {
                parent: link.parent,
                chase: link.chase,
                child: link.regular,
            },
        );

        self.insert_accepted(client_order_id, venue_order_id);
        if link.chase.is_some() {
            self.insert_triggered(client_order_id);
        }

        self.linked_child_notify.notify_one();
    }

    pub(crate) fn bind_order(&self, client_order_id: ClientOrderId, venue_order_id: VenueOrderId) {
        if self
            .lifecycle_bindings
            .lock()
            .bind(client_order_id, venue_order_id)
        {
            self.linked_child_notify.notify_one();
        }
    }

    pub(crate) fn bind_algo_submit(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) {
        let mut bindings = self.lifecycle_bindings.lock();

        if self.contains_terminal(&client_order_id) {
            return;
        }

        if bindings.has_other_owner(venue_order_id, client_order_id) {
            self.mark_algo_submit_ack_ambiguous(client_order_id);
            log::warn!(
                "Ignoring conflicting algo submit acknowledgment for {client_order_id}: algo order ID {venue_order_id} belongs to another order"
            );
        } else if bindings.bind(client_order_id, venue_order_id) {
            self.linked_child_notify.notify_one();
        }
    }

    pub(crate) fn order_venue_binding(
        &self,
        client_order_id: ClientOrderId,
    ) -> Option<(VenueOrderId, bool)> {
        self.order_binding(client_order_id).map(|binding| {
            (
                binding.child.or(binding.chase).unwrap_or(binding.parent),
                binding.child.is_some(),
            )
        })
    }

    pub(crate) fn spawned_chase_id(&self, client_order_id: ClientOrderId) -> Option<VenueOrderId> {
        self.order_binding(client_order_id)
            .and_then(|binding| binding.chase)
    }

    pub(crate) fn attribute_chase_fills(&self, reports: &mut [FillReport]) {
        let bindings = self.lifecycle_bindings.lock();
        for report in reports {
            if let Some(id) = bindings.client_by_parent.get(&report.venue_order_id)
                && bindings.venue_by_client.get(id).is_some_and(|binding| {
                    binding.chase.is_some() && binding.child == Some(report.venue_order_id)
                })
                && self.order_context(*id).is_some_and(|context| {
                    context.identity.instrument_id == report.instrument_id
                        && context.identity.order_side == report.order_side
                })
            {
                report.client_order_id = Some(*id);
            }
        }
    }

    pub(crate) fn order_binding(
        &self,
        client_order_id: ClientOrderId,
    ) -> Option<OrderVenueBinding> {
        self.lifecycle_bindings
            .lock()
            .venue_by_client
            .get(&client_order_id)
            .copied()
    }

    pub(crate) fn allows_regular_child_query(&self, client_order_id: ClientOrderId) -> bool {
        // The algo status lookup already follows the chase and its regular child
        !self.is_chase_trigger(client_order_id)
    }

    fn is_chase_trigger(&self, client_order_id: ClientOrderId) -> bool {
        self.algo_order_states
            .get(&client_order_id)
            .is_some_and(|state| state.advance_ord_type == Some(OKXAdvanceOrderType::Chase))
    }

    pub(crate) fn order_identity(&self, client_order_id: ClientOrderId) -> Option<OrderIdentity> {
        self.order_context(client_order_id)
            .map(|context| context.identity)
            .or_else(|| {
                self.order_identities
                    .get(&client_order_id)
                    .map(|entry| *entry)
            })
    }

    pub(crate) fn order_context(&self, client_order_id: ClientOrderId) -> Option<OrderContext> {
        self.order_contexts
            .get(&client_order_id)
            .map(|entry| *entry)
    }

    pub(crate) fn remove_order_tracking(&self, client_order_id: ClientOrderId) {
        self.pending_command_ids.retain(|_, commands| {
            commands.retain(|(id, _)| *id != client_order_id);
            !commands.is_empty()
        });

        let pending = self.pending_linked_children.lock();
        let removed_context = self.order_contexts.remove(&client_order_id);
        self.order_identities.remove(&client_order_id);
        self.regular_order_updates.remove(&client_order_id);
        self.algo_order_states.remove(&client_order_id);
        drop(pending);

        let Some((_, context)) = removed_context else {
            return;
        };

        if context.identity.order_type != OrderType::Limit {
            self.linked_child_notify.notify_one();
            return;
        }

        let mut bindings = self.lifecycle_bindings.lock();
        if let Some(binding) = bindings.venue_by_client.remove(&client_order_id) {
            bindings.client_by_parent.remove(&binding.parent);
        }
    }

    pub(crate) fn resolve_algo_submit_failure(
        &self,
        client_order_id: ClientOrderId,
        error: &OKXHttpError,
    ) -> CommandFailure {
        let failure = classify_okx_http_failure(error);

        match error {
            OKXHttpError::EmptyResponse
            | OKXHttpError::MalformedResponse(_)
            | OKXHttpError::ResponseDecoding(_) => {
                self.mark_algo_submit_ack_ambiguous(client_order_id);
            }
            _ => {
                let bindings = self.lifecycle_bindings.lock();

                if !matches!(failure, CommandFailure::Ambiguous(_))
                    || !bindings.venue_by_client.contains_key(&client_order_id)
                {
                    self.remove_order_tracking(client_order_id);
                }
            }
        }

        failure
    }

    fn mark_algo_submit_ack_ambiguous(&self, client_order_id: ClientOrderId) {
        let _pending = self.pending_linked_children.lock();

        if let Some(mut state) = self.algo_order_states.get_mut(&client_order_id) {
            state.submit_ack_ambiguous = true;
            self.linked_child_notify.notify_one();
        }
    }

    fn matches_algo_submit(&self, identity: &OrderIdentity, inst_id: Ustr, side: OKXSide) -> bool {
        (identity.instrument_id.symbol.as_str() == inst_id.as_str()
            && identity.order_side == OrderSide::from(side))
            || self
                .algo_order_states
                .get(&identity.client_order_id)
                .is_none_or(|order| !order.submit_ack_ambiguous)
    }

    pub(crate) async fn wait_for_linked_child_route(&self) {
        let deadline = self
            .pending_linked_children
            .lock()
            .iter()
            .filter_map(|child| child.chase_deadline)
            .min();

        if let Some(deadline) = deadline {
            tokio::select! {
                biased;
                () = self.linked_child_notify.notified() => {},
                () = time::sleep_until(deadline) => {},
            }
        } else {
            self.linked_child_notify.notified().await;
        }
    }

    fn resolve_or_hold_linked_child(
        &self,
        parent_venue_order_id: VenueOrderId,
        instrument_id: InstrumentId,
        message: &OKXOrderMsg,
        allow_chase_hold: bool,
    ) -> LinkedChildResolution {
        let candidate_client_order_ids = self
            .order_contexts
            .iter()
            .filter_map(|entry| {
                (entry.identity.instrument_id == instrument_id
                    && OKX_CONDITIONAL_ORDER_TYPES.contains(&entry.identity.order_type))
                .then_some(entry.identity.client_order_id)
            })
            .collect::<Vec<_>>();

        let bindings = self.lifecycle_bindings.lock();
        if let Some(client_order_id) = bindings.client_order_id(&parent_venue_order_id) {
            return LinkedChildResolution::Bound(client_order_id);
        }

        if bindings
            .recovered_external_algo_child(parent_venue_order_id, message)
            .is_some()
        {
            return LinkedChildResolution::External;
        }

        let mut pending = self.pending_linked_children.lock();
        let is_chase_order = message.source.as_deref() == Some(CHASE_ORDER_SOURCE);
        let can_hold_chase = allow_chase_hold && is_chase_order;

        let candidate_client_order_ids = candidate_client_order_ids
            .iter()
            .filter(|client_order_id| {
                self.order_contexts.contains_key(client_order_id)
                    && if is_chase_order {
                        can_hold_chase && self.awaiting_chase_binding(**client_order_id, &bindings)
                    } else {
                        !bindings.venue_by_client.contains_key(client_order_id)
                    }
            })
            .copied()
            .collect::<Vec<_>>();

        if candidate_client_order_ids.is_empty() {
            return LinkedChildResolution::External;
        }

        if pending.len() >= MAX_PENDING_LINKED_CHILDREN {
            log::warn!(
                "OKX linked child {} requires reconciliation, pending child limit reached",
                message.ord_id,
            );
            return LinkedChildResolution::Unresolved;
        }

        pending.push_back(PendingLinkedChild {
            parent_venue_order_id,
            candidate_client_order_ids,
            message: message.clone(),
            chase_deadline: can_hold_chase.then(|| Instant::now() + CHASE_CHILD_BIND_TIMEOUT),
        });

        self.linked_child_notify.notify_one();
        LinkedChildResolution::Held
    }

    fn awaiting_chase_binding(
        &self,
        client_order_id: ClientOrderId,
        bindings: &OrderLifecycleBindings,
    ) -> bool {
        self.is_chase_trigger(client_order_id)
            && bindings
                .venue_by_client
                .get(&client_order_id)
                .is_none_or(|binding| binding.chase.is_none())
    }

    pub(crate) fn reserve_algo_parent_lookups(&self, limit: usize) -> AHashSet<VenueOrderId> {
        let mut parents = AHashSet::new();
        if limit == 0 {
            return parents;
        }

        let mut bindings = self.lifecycle_bindings.lock();

        for child in self.pending_linked_children.lock().iter() {
            let parent = child.parent_venue_order_id;

            if child.chase_deadline.is_some()
                || bindings.algo_parent_lookups.contains_key(&parent)
                || bindings.client_order_id(&parent).is_some()
            {
                continue;
            }

            let mut unbound = child
                .candidate_client_order_ids
                .iter()
                .filter(|id| {
                    self.order_contexts.contains_key(id)
                        && !bindings.venue_by_client.contains_key(id)
                })
                .peekable();

            if unbound.peek().is_some()
                && unbound.all(|id| {
                    self.algo_order_states
                        .get(id)
                        .is_some_and(|state| state.submit_ack_ambiguous)
                })
            {
                parents.insert(parent);

                if parents.len() == limit {
                    break;
                }
            }
        }

        for parent in &parents {
            bindings.algo_parent_lookups.insert(*parent, None);
        }

        parents
    }

    pub(crate) fn take_recovered_algo_children(
        &self,
        parent_id: VenueOrderId,
        mut parent: OKXOrderAlgo,
    ) -> Vec<OKXOrderMsg> {
        if parent.ord_id_list.is_empty() && !parent.ord_id.is_empty() {
            parent.ord_id_list.push(std::mem::take(&mut parent.ord_id));
        }

        let mut bindings = self.lifecycle_bindings.lock();
        let mut pending = self.pending_linked_children.lock();
        let mut recovered = Vec::new();
        let mut remaining = VecDeque::with_capacity(pending.len());
        let mut recovered_owner = None;

        while let Some(mut child) = pending.pop_front() {
            if child.parent_venue_order_id != parent_id || child.chase_deadline.is_some() {
                remaining.push_back(child);
                continue;
            }

            let owner = self.resolve_algo_child_owner(&parent, &child.message, &bindings);
            if let Some((client_order_id, ownership)) = owner
                && !bindings.has_other_owner(parent_id, client_order_id)
                && (matches!(ownership, AlgoChildOwnership::External)
                    || bindings.bind(client_order_id, parent_id))
            {
                recovered_owner = Some((client_order_id, ownership));
                child.message.algo_cl_ord_id = Some(client_order_id.to_string());
                recovered.push(child.message);
            } else {
                log::warn!(
                    "OKX linked child {} requires reconciliation, ownership of parent {} is unresolved",
                    child.message.ord_id,
                    parent.algo_id,
                );
                remaining.push_back(child);
            }
        }

        *pending = remaining;

        if let Some((client_order_id, ownership)) = recovered_owner {
            bindings.algo_parent_lookups.insert(
                parent_id,
                Some(RecoveredAlgoParent {
                    client_order_id,
                    ownership,
                    inst_id: parent.inst_id,
                    side: parent.side,
                    children: parent.ord_id_list,
                }),
            );
        }

        recovered
    }

    fn resolve_algo_child_owner(
        &self,
        parent: &OKXOrderAlgo,
        child: &OKXOrderMsg,
        bindings: &OrderLifecycleBindings,
    ) -> Option<(ClientOrderId, AlgoChildOwnership)> {
        if !parent
            .ord_id_list
            .iter()
            .any(|id| id == child.ord_id.as_str())
            || parent.inst_id != child.inst_id
            || parent.side != child.side
            || child
                .algo_cl_ord_id
                .as_deref()
                .is_some_and(|id| id != parent.algo_cl_ord_id)
            || validate_okx_client_order_id(&parent.algo_cl_ord_id).is_err()
        {
            return None;
        }

        let Ok(client_order_id) = ClientOrderId::new_checked(&parent.algo_cl_ord_id) else {
            return None;
        };

        if let Some(context) = self.order_context(client_order_id) {
            let algo_type_matches = self
                .algo_order_states
                .get(&client_order_id)
                .is_some_and(|state| state.order_type == parent.ord_type);

            return if algo_type_matches
                && context.identity.instrument_id.symbol.as_str() == child.inst_id.as_str()
                && context.identity.order_side == OrderSide::from(child.side)
            {
                Some((client_order_id, AlgoChildOwnership::Tracked))
            } else {
                None
            };
        }

        if self.order_identity(client_order_id).is_none()
            && (!self.contains_terminal(&client_order_id)
                || !bindings.has_terminal_owner(client_order_id))
        {
            Some((client_order_id, AlgoChildOwnership::External))
        } else {
            None
        }
    }

    fn take_routable_linked_children(&self) -> Vec<OKXOrderMsg> {
        if self.pending_linked_children.lock().is_empty() {
            return Vec::new();
        }

        let bindings = self.lifecycle_bindings.lock();
        let mut pending = self.pending_linked_children.lock();
        let mut held = VecDeque::with_capacity(pending.len());
        let mut routable = Vec::new();
        let now = Instant::now();

        while let Some(child) = pending.pop_front() {
            if !bindings.allows_algo_child(&child.parent_venue_order_id, &child.message) {
                log::warn!(
                    "Ignoring held linked child {} with conflicting evidence for algo parent {}",
                    child.message.ord_id,
                    child.parent_venue_order_id,
                );
                continue;
            }

            let is_bound = bindings
                .client_order_id(&child.parent_venue_order_id)
                .is_some();

            let is_pending = child
                .candidate_client_order_ids
                .iter()
                .any(|client_order_id| {
                    self.order_contexts.contains_key(client_order_id)
                        && if child.chase_deadline.is_some() {
                            self.awaiting_chase_binding(*client_order_id, &bindings)
                        } else {
                            !bindings.venue_by_client.contains_key(client_order_id)
                        }
                });

            if is_bound
                || !is_pending
                || child.chase_deadline.is_some_and(|deadline| now >= deadline)
            {
                routable.push(child.message);
            } else {
                held.push_back(child);
            }
        }

        *pending = held;
        routable
    }
}

impl WsDispatchState {
    /// Returns whether acceptance was already emitted for the order.
    #[must_use]
    pub fn contains_accepted(&self, cid: &ClientOrderId) -> bool {
        self.accepted_venue_order_ids.lock().contains_key(cid)
    }

    /// Records that acceptance was emitted for the order.
    pub fn insert_accepted(&self, cid: ClientOrderId, venue_order_id: VenueOrderId) {
        self.accepted_venue_order_ids
            .lock()
            .insert(cid, venue_order_id);
    }

    fn accepted_venue_order_id(&self, cid: &ClientOrderId) -> Option<VenueOrderId> {
        self.accepted_venue_order_ids.lock().get(cid).copied()
    }

    /// Returns whether the order was already triggered.
    #[must_use]
    pub fn contains_triggered(&self, cid: &ClientOrderId) -> bool {
        self.triggered_orders.contains(cid)
    }

    /// Records that the order was triggered.
    pub fn insert_triggered(&self, cid: ClientOrderId) {
        let _ = self.triggered_orders.insert(cid);
    }

    /// Returns whether the order was already filled.
    #[must_use]
    pub fn contains_filled(&self, cid: &ClientOrderId) -> bool {
        self.filled_orders.contains(cid)
    }

    /// Records that the order was filled.
    pub fn insert_filled(&self, cid: ClientOrderId) {
        let _ = self.filled_orders.insert(cid);
    }

    /// Returns whether the order already reached a terminal state.
    #[must_use]
    pub fn contains_terminal(&self, cid: &ClientOrderId) -> bool {
        self.terminal_orders.contains(cid)
    }

    /// Records that the order reached a terminal state.
    pub fn insert_terminal(&self, cid: ClientOrderId) {
        let _ = self.terminal_orders.insert(cid);
    }

    /// Atomically records a trade for the instrument, returning `true` if it was already recorded.
    ///
    /// OKX trade IDs are unique per instrument, not across instruments.
    pub fn check_and_insert_trade(&self, instrument_id: InstrumentId, trade_id: TradeId) -> bool {
        !self.emitted_trades.insert((instrument_id, trade_id))
    }

    /// Returns whether the trade is recorded for the instrument.
    #[must_use]
    pub fn contains_trade(&self, instrument_id: InstrumentId, trade_id: TradeId) -> bool {
        self.emitted_trades.contains(&(instrument_id, trade_id))
    }

    fn remove_accepted(&self, cid: &ClientOrderId) {
        self.accepted_venue_order_ids.lock().remove(cid);
    }

    fn remove_triggered(&self, cid: &ClientOrderId) {
        self.triggered_orders.remove(cid);
    }

    fn remove_filled(&self, cid: &ClientOrderId) {
        self.filled_orders.remove(cid);
    }

    fn insert_post_only_rejection(&self, order_id: Ustr) {
        let _ = self.post_only_rejections.insert(order_id);
    }

    fn contains_post_only_rejection(&self, order_id: &Ustr) -> bool {
        self.post_only_rejections.contains(order_id)
    }
}

/// Dispatches a WebSocket message with cross-stream deduplication.
///
/// Orders with a tracked identity, including submitted orders and registered
/// external limit orders, produce order events (`OrderAccepted`, `OrderCanceled`,
/// `OrderFilled`, etc.). Untracked orders produce execution reports for downstream
/// reconciliation.
#[expect(clippy::too_many_arguments)]
pub fn dispatch_ws_message(
    message: OKXWsMessage,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    account_type: AccountType,
    instruments: &AtomicMap<Ustr, InstrumentAny>,
    fee_cache: &mut FeeCache,
    filled_qty_cache: &mut FilledQtyCache,
    order_state_cache: &mut AHashMap<ClientOrderId, OrderStateSnapshot>,
    clock: &AtomicTime,
) {
    let guard = instruments.load();
    let instruments: &AHashMap<Ustr, InstrumentAny> = &guard;

    match message {
        OKXWsMessage::Orders(order_msgs) => {
            let ts_init = clock.get_time_ns();
            let pending_order_msgs = state.take_routable_linked_children();
            if !pending_order_msgs.is_empty() {
                dispatch_order_messages(
                    &pending_order_msgs,
                    emitter,
                    state,
                    account_id,
                    instruments,
                    fee_cache,
                    filled_qty_cache,
                    order_state_cache,
                    ts_init,
                    false,
                );
            }

            dispatch_order_messages(
                &order_msgs,
                emitter,
                state,
                account_id,
                instruments,
                fee_cache,
                filled_qty_cache,
                order_state_cache,
                ts_init,
                true,
            );
        }
        OKXWsMessage::SpreadOrders(order_msgs) => {
            let ts_init = clock.get_time_ns();
            dispatch_spread_order_messages(
                &order_msgs,
                emitter,
                state,
                account_id,
                instruments,
                filled_qty_cache,
                order_state_cache,
                ts_init,
            );
        }
        OKXWsMessage::AlgoOrders(algo_msgs) => {
            let ts_init = clock.get_time_ns();
            for msg in &algo_msgs {
                dispatch_algo_order_message(msg, emitter, state, account_id, instruments, ts_init);
            }
        }
        OKXWsMessage::Account(data) => {
            let ts_init = clock.get_time_ns();

            match serde_json::from_value::<Vec<OKXAccount>>(data) {
                Ok(accounts) => {
                    for account in &accounts {
                        match crate::common::parse::parse_account_state(
                            account,
                            account_id,
                            account_type,
                            ts_init,
                        ) {
                            Ok(account_state) => emitter.send_account_state(account_state),
                            Err(e) => log::error!("Failed to parse account state: {e}"),
                        }
                    }
                }
                Err(e) => log::error!("Failed to deserialize account data: {e}"),
            }
        }
        OKXWsMessage::Positions(data) => {
            let ts_init = clock.get_time_ns();

            match serde_json::from_value::<Vec<OKXPosition>>(data) {
                Ok(positions) => {
                    for position in positions {
                        let Some(instrument) = instruments.get(&position.inst_id) else {
                            log::warn!("No cached instrument for position: {}", position.inst_id);
                            continue;
                        };

                        let instrument_id = instrument.id();
                        let size_precision = instrument.size_precision();

                        match crate::common::parse::parse_position_status_report(
                            &position,
                            account_id,
                            instrument_id,
                            size_precision,
                            ts_init,
                        ) {
                            Ok(report) => emitter.send_position_report(report),
                            Err(e) => log::error!("Failed to parse position report: {e}"),
                        }
                    }
                }
                Err(e) => log::error!("Failed to deserialize positions data: {e}"),
            }
        }
        OKXWsMessage::OrderResponse {
            id,
            op,
            code,
            msg,
            mut data,
            client_order_ids,
        } => {
            let command_ids = id
                .as_ref()
                .and_then(|id| state.pending_command_ids.remove(id))
                .map_or_default(|(_, ids)| ids);
            let ts_init = clock.get_time_ns();

            if code != OKX_SUCCESS_CODE && data.is_empty() {
                log::warn!(
                    "Order response error (no data): id={id:?} op={op:?} code={code} msg={msg}"
                );

                // Aggregate batch codes cannot establish each command's outcome without item details
                if code != "1" && code != "2" {
                    data = client_order_ids
                        .into_iter()
                        .map(|client_order_id| {
                            serde_json::json!({
                                "clOrdId": client_order_id.as_str(),
                                "sCode": code,
                                "sMsg": msg,
                            })
                        })
                        .collect();
                }
            }

            for item in &data {
                let s_code = item
                    .get(OKX_FIELD_SCODE)
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let s_msg = item
                    .get(OKX_FIELD_SMSG)
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let sub_code = item
                    .get(OKX_FIELD_SUBCODE)
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let reason = format_order_response_reason(s_code, s_msg, sub_code);
                let cl_ord_id = item
                    .get(OKX_FIELD_CLORDID)
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                if s_code == OKX_SUCCESS_CODE {
                    log::debug!("Order response ok: op={op:?} cl_ord_id={cl_ord_id}");

                    match op {
                        OKXWsOperation::Order
                        | OKXWsOperation::BatchOrders
                        | OKXWsOperation::OrderAlgo => {
                            state.pending_orders.remove(cl_ord_id);
                        }
                        OKXWsOperation::CancelOrder
                        | OKXWsOperation::BatchCancelOrders
                        | OKXWsOperation::MassCancel
                        | OKXWsOperation::CancelAlgos => {
                            state.pending_cancels.remove(cl_ord_id);
                        }
                        OKXWsOperation::AmendOrder | OKXWsOperation::BatchAmendOrders => {
                            state.pending_amends.remove(cl_ord_id);
                        }
                        _ => {}
                    }

                    continue;
                }

                let Some(client_order_id) = parse_client_order_id(cl_ord_id) else {
                    log::warn!(
                        "Order response error without client_order_id: \
                         op={op:?} s_code={s_code} s_msg={s_msg}"
                    );
                    continue;
                };

                let Some(ident) = state.order_identity(client_order_id) else {
                    log::warn!(
                        "Order response error for untracked order: \
                         op={op:?} cl_ord_id={cl_ord_id} s_code={s_code} s_msg={s_msg}"
                    );
                    continue;
                };

                let venue_order_id = item
                    .get("ordId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(VenueOrderId::new);

                match classify_okx_venue_code(s_code, reason.clone()) {
                    CommandFailure::Ambiguous(reason) => {
                        log::warn!(
                            "Ambiguous order response for {client_order_id}, awaiting reconciliation: \
                             op={op:?} s_code={s_code} {reason}"
                        );
                        continue;
                    }
                    CommandFailure::NotSent(_) => {
                        log::warn!(
                            "Unexpected NotSent classification for venue order response: \
                             op={op:?} cl_ord_id={cl_ord_id} s_code={s_code}"
                        );
                        continue;
                    }
                    CommandFailure::VenueRejected(_) => {}
                }

                match op {
                    OKXWsOperation::Order | OKXWsOperation::BatchOrders => {
                        state.remove_order_tracking(client_order_id);
                        state.pending_orders.remove(cl_ord_id);
                        emitter.emit_order_rejected_event(
                            ident.strategy_id,
                            ident.instrument_id,
                            client_order_id,
                            &reason,
                            ts_init,
                            false,
                            command_ids
                                .iter()
                                .find(|(id, _)| *id == client_order_id)
                                .map(|(_, cause)| *cause),
                        );
                    }
                    OKXWsOperation::CancelOrder
                    | OKXWsOperation::BatchCancelOrders
                    | OKXWsOperation::MassCancel => {
                        state.pending_cancels.remove(cl_ord_id);
                        emitter.emit_order_cancel_rejected_event(
                            ident.strategy_id,
                            ident.instrument_id,
                            client_order_id,
                            venue_order_id,
                            &reason,
                            ts_init,
                            command_ids
                                .iter()
                                .find(|(id, _)| *id == client_order_id)
                                .map(|(_, cause)| *cause),
                        );
                    }
                    OKXWsOperation::AmendOrder | OKXWsOperation::BatchAmendOrders => {
                        state.pending_amends.remove(cl_ord_id);
                        emitter.emit_order_modify_rejected_event(
                            ident.strategy_id,
                            ident.instrument_id,
                            client_order_id,
                            venue_order_id,
                            &reason,
                            ts_init,
                            command_ids
                                .iter()
                                .find(|(id, _)| *id == client_order_id)
                                .map(|(_, cause)| *cause),
                        );
                    }
                    _ => {
                        log::warn!(
                            "Order response error for unhandled op: \
                             op={op:?} cl_ord_id={cl_ord_id} s_code={s_code} s_msg={s_msg}"
                        );
                    }
                }
            }
        }
        OKXWsMessage::SendFailed {
            request_id,
            client_order_ids,
            op,
            error,
        } => {
            dispatch_send_failure(
                &request_id,
                client_order_ids,
                op.as_ref(),
                &error,
                emitter,
                state,
                clock,
            );
        }
        OKXWsMessage::ChannelData { channel, .. } => {
            log::debug!("Ignoring data channel message on execution client: {channel:?}");
        }
        OKXWsMessage::SubscriptionFailed {
            channel,
            inst_id,
            code,
            msg,
        } => {
            log::error!(
                "OKX rejected {channel:?} subscription for {inst_id:?} \
                 (code={code}, msg={msg}); execution updates for it will not flow"
            );
        }
        OKXWsMessage::LiquidationWarnings(warnings) => {
            for warning in warnings {
                log::warn!(
                    "Liquidation warning: inst_id={}, pos_side={:?}, pos={}, mgn_ratio={}, mark_px={}, mgn_mode={:?}",
                    warning.inst_id,
                    warning.pos_side,
                    warning.pos,
                    warning.mgn_ratio,
                    warning.mark_px,
                    warning.mgn_mode,
                );
            }
        }
        OKXWsMessage::BookData { .. }
        | OKXWsMessage::RpiBookData { .. }
        | OKXWsMessage::Instruments(_) => {
            log::debug!("Ignoring data message on execution client");
        }
        OKXWsMessage::Error(_) => {}
        OKXWsMessage::Reconnected => {
            log::info!("Websocket reconnected");
        }
        OKXWsMessage::Authenticated => {
            log::debug!("Websocket authenticated");
        }
    }
}

fn dispatch_send_failure(
    request_id: &str,
    client_order_ids: Vec<ClientOrderId>,
    op: Option<&OKXWsOperation>,
    error: &crate::websocket::error::OKXWsError,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    clock: &AtomicTime,
) {
    let failure = classify_okx_ws_failure(error);
    let is_ambiguous = matches!(failure, CommandFailure::Ambiguous(_));
    let command_ids = if is_ambiguous {
        state
            .pending_command_ids
            .get(request_id)
            .map_or_default(|entry| entry.clone())
    } else {
        state
            .pending_command_ids
            .remove(request_id)
            .map_or_default(|(_, ids)| ids)
    };

    log::warn!(
        "WebSocket send failed without structured venue response: \
                 request_id={request_id}, client_order_ids={client_order_ids:?}, \
                 op={op:?}, {failure:?}"
    );

    for client_order_id in client_order_ids {
        let key = client_order_id.as_str();
        let causation_id = command_ids
            .iter()
            .find(|(id, _)| *id == client_order_id)
            .map(|(_, cause)| *cause);

        match op {
            Some(
                OKXWsOperation::Order | OKXWsOperation::BatchOrders | OKXWsOperation::OrderAlgo,
            ) => {
                if !is_ambiguous {
                    state.pending_orders.remove(key);
                }

                emit_send_failed_submit(
                    &failure,
                    state,
                    emitter,
                    clock,
                    client_order_id,
                    causation_id,
                );
            }
            Some(
                OKXWsOperation::CancelOrder
                | OKXWsOperation::BatchCancelOrders
                | OKXWsOperation::MassCancel
                | OKXWsOperation::CancelAlgos,
            ) => {
                if !is_ambiguous {
                    state.pending_cancels.remove(key);
                }

                emit_send_failed_cancel(
                    &failure,
                    state,
                    emitter,
                    clock,
                    client_order_id,
                    None,
                    causation_id,
                );
            }
            Some(OKXWsOperation::AmendOrder | OKXWsOperation::BatchAmendOrders) => {
                if !is_ambiguous {
                    state.pending_amends.remove(key);
                }

                emit_send_failed_modify(
                    &failure,
                    state,
                    emitter,
                    clock,
                    client_order_id,
                    causation_id,
                );
            }
            _ => {}
        }
    }
}

fn route_algo_order_message(
    msg: &OKXAlgoOrderMsg,
    state: &WsDispatchState,
) -> ExecutionUpdateRoute {
    if matches!(
        msg.ord_type,
        OKXAlgoOrderType::Iceberg
            | OKXAlgoOrderType::SmartIceberg
            | OKXAlgoOrderType::Twap
            | OKXAlgoOrderType::Other
    ) || msg.state == OKXAlgoOrderStatus::Unknown
    {
        return ExecutionUpdateRoute::Suppressed;
    }

    if msg.ord_type == OKXAlgoOrderType::Chase {
        let chase_id = VenueOrderId::new(msg.algo_id.as_str());
        let bindings = state.lifecycle_bindings.lock();
        return bindings
            .client_order_id(&chase_id)
            .and_then(|client_order_id| {
                let binding = bindings.venue_by_client.get(&client_order_id)?;
                (binding.chase == Some(chase_id) && !state.contains_terminal(&client_order_id))
                    .then(|| state.order_context(client_order_id))
                    .flatten()
                    .map(|context| ExecutionUpdateRoute::Tracked(client_order_id, context))
            })
            .unwrap_or(ExecutionUpdateRoute::Suppressed);
    }

    let direct_client_order_id = parse_client_order_id(&msg.algo_cl_ord_id)
        .or_else(|| parse_client_order_id(&msg.cl_ord_id));

    if let Some(client_order_id) = direct_client_order_id {
        if state.contains_terminal(&client_order_id) {
            return ExecutionUpdateRoute::Suppressed;
        }

        if let Some(context) = state
            .order_contexts
            .get(&client_order_id)
            .filter(|entry| OKX_CONDITIONAL_ORDER_TYPES.contains(&entry.identity.order_type))
            .map(|entry| *entry)
        {
            return ExecutionUpdateRoute::Tracked(client_order_id, context);
        }

        if state.order_identity(client_order_id).is_some() {
            return ExecutionUpdateRoute::Suppressed;
        }
    }

    let parent_venue_order_id = VenueOrderId::new(msg.algo_id.as_str());

    let client_order_id = {
        let bindings = state.lifecycle_bindings.lock();
        bindings.client_order_id(&parent_venue_order_id)
    };

    let Some(client_order_id) = client_order_id else {
        return ExecutionUpdateRoute::External;
    };

    if state.contains_terminal(&client_order_id) {
        return ExecutionUpdateRoute::Suppressed;
    }

    state
        .order_contexts
        .get(&client_order_id)
        .filter(|entry| OKX_CONDITIONAL_ORDER_TYPES.contains(&entry.identity.order_type))
        .map_or(ExecutionUpdateRoute::Suppressed, |entry| {
            ExecutionUpdateRoute::Tracked(client_order_id, *entry)
        })
}

fn dispatch_algo_order_message(
    msg: &OKXAlgoOrderMsg,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    ts_init: UnixNanos,
) {
    let route = route_algo_order_message(msg, state);
    match route {
        ExecutionUpdateRoute::External => {
            match parse_algo_order_msg(msg, account_id, instruments, ts_init) {
                Ok(Some(report)) => dispatch_execution_reports(vec![report], emitter, state),
                Ok(None) => {}
                Err(e) => log::error!("Failed to parse external algo order message: {e}"),
            }
        }
        ExecutionUpdateRoute::Suppressed => {
            log::debug!(
                "Suppressing algo order update: algo_id={} state={:?}",
                msg.algo_id,
                msg.state,
            );
        }
        ExecutionUpdateRoute::Tracked(client_order_id, context) => {
            let Some(instrument) = instruments.get(&msg.inst_id) else {
                log::warn!(
                    "No instrument for {}, skipping algo order message",
                    msg.inst_id
                );
                return;
            };

            if !state.matches_algo_submit(&context.identity, msg.inst_id, msg.side) {
                log::warn!(
                    "Suppressing algo update for {client_order_id}: instrument or side disagrees"
                );
                return;
            }

            let parent_id = VenueOrderId::new(msg.algo_id.as_str());
            let bindings = state.lifecycle_bindings.lock();
            if bindings.has_other_owner(parent_id, client_order_id) {
                log::warn!(
                    "Suppressing algo update for {client_order_id}: algo order ID {parent_id} belongs to another order"
                );
                return;
            }

            dispatch_tracked_algo_order_message(
                msg, context, parent_id, bindings, instrument, emitter, state, account_id, ts_init,
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "tracked routing requires the resolved context, venue state, and event timestamps"
)]
fn dispatch_tracked_algo_order_message(
    msg: &OKXAlgoOrderMsg,
    mut context: OrderContext,
    parent_venue_order_id: VenueOrderId,
    mut bindings: MutexGuard<'_, OrderLifecycleBindings>,
    instrument: &InstrumentAny,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let client_order_id = context.identity.client_order_id;
    let ts_event = parse_millisecond_timestamp(msg.u_time);
    let mut is_terminal = false;

    let mut binding = bindings
        .venue_by_client
        .get(&client_order_id)
        .copied()
        .unwrap_or(OrderVenueBinding {
            parent: parent_venue_order_id,
            chase: None,
            child: None,
        });

    if binding.chase == Some(parent_venue_order_id) {
        dispatch_spawned_chase_order(
            msg,
            context,
            &mut binding,
            &mut bindings,
            account_id,
            ts_event,
            ts_init,
            emitter,
            state,
        );
        return;
    }

    if binding.parent != parent_venue_order_id {
        log::error!(
            "Suppressing conflicting algo parent binding for {client_order_id}: expected={} received={parent_venue_order_id}",
            binding.parent,
        );
        return;
    }

    if !binding.has_spawned_order() {
        let Some(refreshed) = dispatch_pending_algo_order(
            msg, context, instrument, account_id, ts_event, ts_init, emitter, state,
        ) else {
            return;
        };

        context = refreshed;
    }

    bindings
        .client_by_parent
        .insert(parent_venue_order_id, client_order_id);

    match msg.state {
        OKXAlgoOrderStatus::Live | OKXAlgoOrderStatus::Pause => {}
        OKXAlgoOrderStatus::Effective
        | OKXAlgoOrderStatus::OrderPlaced
        | OKXAlgoOrderStatus::PartiallyEffective
        | OKXAlgoOrderStatus::Filled
        | OKXAlgoOrderStatus::PartiallyFailed => {
            dispatch_effective_algo_order(
                msg,
                context,
                &mut binding,
                &mut bindings,
                account_id,
                ts_event,
                ts_init,
                emitter,
                state,
            );
        }
        OKXAlgoOrderStatus::Canceled => {
            if binding.has_spawned_order() {
                log::debug!(
                    "Suppressing stale canceled algo parent for triggered order {client_order_id}"
                );
            } else {
                ensure_accepted_emitted(
                    client_order_id,
                    account_id,
                    parent_venue_order_id,
                    &context.identity,
                    emitter,
                    state,
                    ts_event,
                    ts_init,
                );

                let canceled = OrderCanceled::new(
                    emitter.trader_id(),
                    context.identity.strategy_id,
                    context.identity.instrument_id,
                    client_order_id,
                    UUID4::new(),
                    ts_event,
                    ts_init,
                    false,
                    Some(parent_venue_order_id),
                    Some(account_id),
                    None,
                    None,
                );

                state.insert_terminal(client_order_id);
                state.remove_accepted(&client_order_id);
                state.remove_order_tracking(client_order_id);
                is_terminal = true;
                emitter.send_order_event(OrderEventAny::Canceled(canceled));
            }
        }
        OKXAlgoOrderStatus::OrderFailed => {
            if binding.has_spawned_order() {
                log::debug!(
                    "Suppressing stale failed algo parent for triggered order {client_order_id}"
                );
            } else {
                let reason = if msg.fail_code.is_empty() {
                    "OKX algo order failed".to_string()
                } else {
                    format_order_response_reason(&msg.fail_code, "", "")
                };

                let rejected = OrderRejected::new(
                    emitter.trader_id(),
                    context.identity.strategy_id,
                    context.identity.instrument_id,
                    client_order_id,
                    account_id,
                    Ustr::from(reason.as_str()),
                    UUID4::new(),
                    ts_event,
                    ts_init,
                    false,
                    false,
                    None,
                );

                state.insert_terminal(client_order_id);
                state.remove_accepted(&client_order_id);
                state.remove_order_tracking(client_order_id);
                is_terminal = true;
                emitter.send_order_event(OrderEventAny::Rejected(rejected));
            }
        }
        OKXAlgoOrderStatus::Unknown => {}
    }

    if is_terminal {
        bindings.finish(client_order_id, binding);
    } else {
        bindings.venue_by_client.insert(client_order_id, binding);
    }

    drop(bindings);
    state.linked_child_notify.notify_one();
}

#[expect(clippy::too_many_arguments)]
fn dispatch_effective_algo_order(
    msg: &OKXAlgoOrderMsg,
    context: OrderContext,
    binding: &mut OrderVenueBinding,
    bindings: &mut OrderLifecycleBindings,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) {
    let client_order_id = context.identity.client_order_id;
    let parent_venue_order_id = binding.parent;

    if state.is_chase_trigger(client_order_id) {
        ensure_accepted_emitted(
            client_order_id,
            account_id,
            parent_venue_order_id,
            &context.identity,
            emitter,
            state,
            ts_event,
            ts_init,
        );

        if let Some(chase_id) = bind_spawned_chase(msg, client_order_id, binding, bindings)
            && binding.child.is_none()
        {
            emit_algo_child_transition(
                client_order_id,
                parent_venue_order_id,
                chase_id,
                context,
                account_id,
                ts_event,
                ts_init,
                emitter,
                state,
            );
        }

        return;
    }

    let child_venue_order_id = algo_child_venue_order_id(msg);
    if let Some(child_venue_order_id) = child_venue_order_id {
        bind_algo_child_and_emit_transition(
            client_order_id,
            parent_venue_order_id,
            child_venue_order_id,
            binding,
            context,
            account_id,
            ts_event,
            ts_init,
            emitter,
            state,
        );
    } else {
        ensure_accepted_emitted(
            client_order_id,
            account_id,
            parent_venue_order_id,
            &context.identity,
            emitter,
            state,
            ts_event,
            ts_init,
        );
    }

    if matches!(
        msg.state,
        OKXAlgoOrderStatus::Filled | OKXAlgoOrderStatus::PartiallyFailed
    ) {
        log::debug!(
            "Deferring tracked algo {:?} update for {client_order_id} to regular child execution updates",
            msg.state,
        );
    }
}

fn bind_spawned_chase(
    msg: &OKXAlgoOrderMsg,
    client_order_id: ClientOrderId,
    binding: &mut OrderVenueBinding,
    bindings: &mut OrderLifecycleBindings,
) -> Option<VenueOrderId> {
    let [id] = msg.sub_algo_id_list.as_slice() else {
        return None;
    };

    if id.is_empty() {
        return None;
    }

    let chase_id = VenueOrderId::new(id);

    if binding.chase.is_some_and(|id| id != chase_id)
        || bindings
            .client_order_id(&chase_id)
            .is_some_and(|cid| cid != client_order_id)
    {
        log::warn!("Ignoring conflicting OKX chase child {chase_id} for {client_order_id}");
        return None;
    }

    binding.chase = Some(chase_id);
    bindings.client_by_parent.insert(chase_id, client_order_id);
    Some(chase_id)
}

#[expect(clippy::too_many_arguments)]
fn dispatch_spawned_chase_order(
    msg: &OKXAlgoOrderMsg,
    context: OrderContext,
    binding: &mut OrderVenueBinding,
    bindings: &mut OrderLifecycleBindings,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) {
    let client_order_id = context.identity.client_order_id;

    if let Some(child_id) = algo_child_venue_order_id(msg) {
        bind_algo_child_and_emit_transition(
            client_order_id,
            binding.parent,
            child_id,
            binding,
            context,
            account_id,
            ts_event,
            ts_init,
            emitter,
            state,
        );

        if binding.child == Some(child_id) {
            bindings.client_by_parent.insert(child_id, client_order_id);
            bindings.venue_by_client.insert(client_order_id, *binding);
        }
    } else if binding.child.is_none()
        && matches!(
            msg.state,
            OKXAlgoOrderStatus::Canceled | OKXAlgoOrderStatus::OrderFailed
        )
    {
        let canceled = OrderCanceled::new(
            emitter.trader_id(),
            context.identity.strategy_id,
            context.identity.instrument_id,
            client_order_id,
            UUID4::new(),
            ts_event,
            ts_init,
            false,
            binding.chase,
            Some(account_id),
            None,
            None,
        );

        state.insert_terminal(client_order_id);
        state.remove_accepted(&client_order_id);
        state.remove_order_tracking(client_order_id);
        bindings.finish(client_order_id, *binding);
        emitter.send_order_event(OrderEventAny::Canceled(canceled));
    }
}

fn algo_child_venue_order_id(msg: &OKXAlgoOrderMsg) -> Option<VenueOrderId> {
    if !msg.ord_id.is_empty() {
        return Some(VenueOrderId::new(msg.ord_id.as_str()));
    }

    match msg.ord_id_list.as_slice() {
        [order_id] if !order_id.is_empty() => Some(VenueOrderId::new(order_id.as_str())),
        [] => None,
        order_ids => {
            log::warn!(
                "Cannot bind algo order {} to {} triggered child IDs",
                msg.algo_id,
                order_ids.len(),
            );
            None
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn dispatch_pending_algo_order(
    msg: &OKXAlgoOrderMsg,
    mut context: OrderContext,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) -> Option<OrderContext> {
    if state
        .algo_order_states
        .get(&context.identity.client_order_id)
        .is_some_and(|previous| ts_event < previous.ts_last)
    {
        return None;
    }

    let client_order_id = context.identity.client_order_id;
    let pending = matches!(
        msg.state,
        OKXAlgoOrderStatus::Live | OKXAlgoOrderStatus::Pause
    );
    let parent_venue_order_id = VenueOrderId::new(msg.algo_id.as_str());

    if pending {
        ensure_accepted_emitted(
            client_order_id,
            account_id,
            parent_venue_order_id,
            &context.identity,
            emitter,
            state,
            ts_event,
            ts_init,
        );
    }

    let previous = context;

    match parse_algo_order_status_report(msg, instrument, account_id, ts_init) {
        Ok(report) => {
            if !msg.sz.is_empty() {
                context.quantity = report.quantity;
            }

            context.price = report.price;
            context.trigger_price = report.trigger_price;
            context.trigger_type = report.trigger_type;
        }
        Err(e) => {
            log::error!(
                "Failed to refresh tracked algo order context for {}: {e}",
                context.identity.client_order_id,
            );
            return Some(context);
        }
    }

    if !msg.actual_sz.is_empty() && msg.actual_sz != "0" {
        match parse_quantity(msg.actual_sz.as_str(), instrument.size_precision()) {
            Ok(quantity) => context.quantity = quantity,
            Err(e) => log::error!(
                "Failed to refresh tracked algo actual quantity for {}: {e}",
                context.identity.client_order_id,
            ),
        }
    }

    let advance_ord_type = msg.advance_ord_type.clone().or_else(|| {
        state
            .algo_order_states
            .get(&client_order_id)
            .and_then(|previous| previous.advance_ord_type.clone())
    });

    state.track_order_context(context);
    state.algo_order_states.insert(
        client_order_id,
        AlgoOrderState {
            order_type: msg.ord_type,
            ts_last: ts_event,
            advance_ord_type,
            submit_ack_ambiguous: false,
        },
    );

    if pending
        && msg.ord_type != OKXAlgoOrderType::MoveOrderStop
        && (previous.quantity != context.quantity
            || previous.price != context.price
            || previous.trigger_price != context.trigger_price)
    {
        emit_order_update(
            parent_venue_order_id,
            context,
            account_id,
            ts_event,
            ts_init,
            false,
            emitter,
        );
    }

    Some(context)
}

fn refresh_regular_child_context(
    msg: &OKXOrderMsg,
    mut context: OrderContext,
    instrument: &InstrumentAny,
) -> OrderContext {
    match parse_quantity(&msg.sz, instrument.size_precision()) {
        Ok(quantity) => context.quantity = quantity,
        Err(e) => log::error!(
            "Failed to refresh tracked child quantity for {}: {e}",
            context.identity.client_order_id,
        ),
    }

    context.price = if is_market_price(&msg.px) {
        None
    } else {
        match parse_price(&msg.px, instrument.price_precision()) {
            Ok(price) => Some(price),
            Err(e) => {
                log::error!(
                    "Failed to refresh tracked child price for {}: {e}",
                    context.identity.client_order_id,
                );
                context.price
            }
        }
    };

    context
}

#[expect(clippy::too_many_arguments)]
fn bind_algo_child_and_emit_transition(
    client_order_id: ClientOrderId,
    parent_venue_order_id: VenueOrderId,
    child_venue_order_id: VenueOrderId,
    binding: &mut OrderVenueBinding,
    context: OrderContext,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) {
    if let Some(bound_child) = binding.child {
        if bound_child != child_venue_order_id {
            log::error!(
                "Suppressing conflicting algo child binding for {client_order_id}: expected={bound_child} received={child_venue_order_id}"
            );
        }

        return;
    }

    binding.child = Some(child_venue_order_id);
    emit_algo_child_transition(
        client_order_id,
        parent_venue_order_id,
        child_venue_order_id,
        context,
        account_id,
        ts_event,
        ts_init,
        emitter,
        state,
    );
}

#[expect(clippy::too_many_arguments)]
fn emit_algo_child_transition(
    client_order_id: ClientOrderId,
    parent_venue_order_id: VenueOrderId,
    child_venue_order_id: VenueOrderId,
    context: OrderContext,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) {
    state.track_order_context(context);
    ensure_accepted_emitted(
        client_order_id,
        account_id,
        parent_venue_order_id,
        &context.identity,
        emitter,
        state,
        ts_event,
        ts_init,
    );

    if state.accepted_venue_order_id(&client_order_id) != Some(child_venue_order_id) {
        state.insert_accepted(client_order_id, child_venue_order_id);
        emit_order_update(
            child_venue_order_id,
            context,
            account_id,
            ts_event,
            ts_init,
            false,
            emitter,
        );
    }

    if !state.contains_triggered(&client_order_id) {
        state.insert_triggered(client_order_id);

        if TRIGGERABLE_ORDER_TYPES.contains(&context.identity.order_type) {
            let triggered = OrderTriggered::new(
                emitter.trader_id(),
                context.identity.strategy_id,
                context.identity.instrument_id,
                client_order_id,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
                Some(child_venue_order_id),
                Some(account_id),
                None,
            );

            emitter.send_order_event(OrderEventAny::Triggered(triggered));
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn refresh_bound_child_and_emit_update(
    client_order_id: ClientOrderId,
    child_venue_order_id: VenueOrderId,
    context: OrderContext,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    emit_update: bool,
) {
    let terms_changed = state
        .order_contexts
        .get(&client_order_id)
        .is_some_and(|previous| {
            previous.quantity != context.quantity
                || previous.price != context.price
                || previous.trigger_price != context.trigger_price
        });

    state.track_order_context(context);

    if !terms_changed || !emit_update {
        return;
    }

    state.insert_accepted(client_order_id, child_venue_order_id);
    emit_order_update(
        child_venue_order_id,
        context,
        account_id,
        ts_event,
        ts_init,
        false,
        emitter,
    );
}

fn emit_order_update(
    child_venue_order_id: VenueOrderId,
    context: OrderContext,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    reconciliation: bool,
    emitter: &ExecutionEventEmitter,
) {
    let updated = OrderUpdated::new(
        emitter.trader_id(),
        context.identity.strategy_id,
        context.identity.instrument_id,
        context.identity.client_order_id,
        context.quantity,
        UUID4::new(),
        ts_event,
        ts_init,
        reconciliation,
        Some(child_venue_order_id),
        Some(account_id),
        context.price,
        context.trigger_price,
        None,
        context.is_quote_quantity,
        None,
    );

    emitter.send_order_event(OrderEventAny::Updated(updated));
}

/// Dispatches order messages, producing proper order events for tracked orders
/// and falling back to execution reports for untracked orders.
#[expect(clippy::too_many_arguments)]
fn dispatch_order_messages(
    order_msgs: &[OKXOrderMsg],
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    fee_cache: &mut FeeCache,
    filled_qty_cache: &mut FilledQtyCache,
    order_state_cache: &mut AHashMap<ClientOrderId, OrderStateSnapshot>,
    ts_init: UnixNanos,
    allow_chase_hold: bool,
) {
    for msg in order_msgs {
        let Some(instrument) = instruments.get(&msg.inst_id) else {
            log::warn!("No instrument for {}, skipping order message", msg.inst_id);
            continue;
        };

        let linked_parent_venue_order_id = linked_algo_parent(msg);

        let Ok(resolved) = resolve_regular_order_identity(
            msg,
            state,
            instrument.id(),
            linked_parent_venue_order_id,
            allow_chase_hold,
        ) else {
            continue;
        };

        let Some((client_order_id, identity)) = resolved else {
            log::debug!(
                "Order without client or algo client order ID (ord_id={}), sending as report",
                msg.ord_id
            );
            dispatch_order_msg_as_report(
                msg,
                account_id,
                instruments,
                fee_cache,
                filled_qty_cache,
                emitter,
                state,
                ts_init,
            );
            continue;
        };

        if let Some(ident) = identity {
            let context = state
                .order_contexts
                .get(&client_order_id)
                .filter(|entry| OKX_CONDITIONAL_ORDER_TYPES.contains(&entry.identity.order_type))
                .map(|entry| refresh_regular_child_context(msg, *entry, instrument));
            let mut lifecycle_bindings = context.map(|_| state.lifecycle_bindings.lock());
            let chase_context =
                if let (Some(context), Some(bindings)) = (context, lifecycle_bindings.as_mut()) {
                    let Ok(chase_context) = bind_regular_algo_child(
                        msg,
                        linked_parent_venue_order_id,
                        context,
                        bindings,
                        account_id,
                        ts_init,
                        !order_state_cache.contains_key(&client_order_id),
                        emitter,
                        state,
                    ) else {
                        continue;
                    };

                    chase_context
                } else {
                    None
                };

            let is_post_only_cancel = chase_context.is_none() && is_post_only_auto_cancel(msg);
            if is_post_only_cancel
                || (!state.contains_accepted(&client_order_id) && is_unfilled_rpi_cancel(msg))
            {
                if is_post_only_cancel {
                    state.insert_post_only_rejection(msg.ord_id);
                }

                let ts_event = parse_millisecond_timestamp(msg.u_time);
                let reason = if msg.ord_type == OKXOrderType::Rpi {
                    msg.cancel_source_reason
                        .as_deref()
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or("RPI order canceled before acceptance")
                } else {
                    "Post-only order would have taken liquidity"
                };

                let rejected = OrderRejected::new(
                    emitter.trader_id(),
                    ident.strategy_id,
                    instrument.id(),
                    client_order_id,
                    account_id,
                    Ustr::from(reason),
                    UUID4::new(),
                    ts_event,
                    ts_init,
                    false,
                    true, // due_post_only
                    None,
                );

                state.remove_order_tracking(client_order_id);
                if let Some(bindings) = lifecycle_bindings.as_mut() {
                    state.insert_terminal(client_order_id);
                    if let Some(binding) = bindings.venue_by_client.get(&client_order_id).copied() {
                        bindings.finish(client_order_id, binding);
                    }
                }

                order_state_cache.remove(&client_order_id);
                fee_cache.remove(&msg.ord_id);
                filled_qty_cache.remove(&msg.ord_id);
                emitter.send_order_event(OrderEventAny::Rejected(rejected));
                continue;
            }

            dispatch_tracked_order_update(
                msg,
                client_order_id,
                &ident,
                instrument,
                emitter,
                state,
                account_id,
                chase_context,
                lifecycle_bindings.as_deref_mut(),
                fee_cache,
                filled_qty_cache,
                order_state_cache,
                ts_init,
            );
        } else if state.contains_terminal(&client_order_id) {
            dispatch_terminal_order_fill_as_report(
                msg,
                client_order_id,
                account_id,
                instruments,
                fee_cache,
                filled_qty_cache,
                emitter,
                state,
                ts_init,
            );
        } else if is_post_only_auto_cancel(msg) && state.contains_post_only_rejection(&msg.ord_id) {
            log::debug!(
                "Skipping replayed post-only rejection for {client_order_id}: ord_id={}",
                msg.ord_id
            );
        } else {
            log::debug!(
                "Untracked order {client_order_id} (ord_id={}), sending as report for reconciliation",
                msg.ord_id
            );
            dispatch_order_msg_as_report(
                msg,
                account_id,
                instruments,
                fee_cache,
                filled_qty_cache,
                emitter,
                state,
                ts_init,
            );
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn dispatch_tracked_order_update(
    msg: &OKXOrderMsg,
    client_order_id: ClientOrderId,
    ident: &OrderIdentity,
    instrument: &InstrumentAny,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    chase_context: Option<OrderContext>,
    lifecycle_bindings: Option<&mut OrderLifecycleBindings>,
    fee_cache: &mut FeeCache,
    filled_qty_cache: &mut FilledQtyCache,
    order_state_cache: &mut AHashMap<ClientOrderId, OrderStateSnapshot>,
    ts_init: UnixNanos,
) {
    let previous_filled_qty = filled_qty_cache.get(&msg.ord_id).copied();
    let previous_state = order_state_cache
        .get(&client_order_id)
        .filter(|_| chase_context.is_none());
    let filled_qty = parse_cumulative_fill_quantity(msg, instrument.size_precision());
    let is_regular_order =
        chase_context.is_none() && !OKX_CONDITIONAL_ORDER_TYPES.contains(&ident.order_type);

    let late_qty_without_fee = filled_qty.filter(|current| {
        is_regular_order
            && previous_filled_qty.is_some_and(|previous| *current < previous)
            && per_fill_fee(msg).is_none()
    });

    // The first trade's cumulative fee already describes that trade alone
    let previous_fee = if late_qty_without_fee.is_some_and(|qty| qty.is_positive())
        && let Some(cumulative) = msg.acc_fill_sz.as_deref()
        && let Ok(cumulative) = cumulative.parse::<Decimal>()
        && let Ok(last_qty) = msg.fill_sz.parse::<Decimal>()
        && last_qty == cumulative
    {
        None
    } else {
        fee_cache.get(&msg.ord_id).copied()
    };

    let event = parse_order_event(
        msg,
        client_order_id,
        account_id,
        emitter.trader_id(),
        ident.strategy_id,
        instrument,
        previous_fee,
        previous_filled_qty,
        previous_state,
        ts_init,
    );

    let mut event = match event {
        Ok(event) => event,
        Err(e) => {
            log::error!("Failed to parse order event for {client_order_id}: {e}");
            return;
        }
    };

    // A cumulative fee spanning several trades needs the preceding snapshot
    if let ParsedOrderEvent::Fill(report) = &event
        && let Some(current) = late_qty_without_fee
        && report.last_qty < current
        && !state.contains_trade(report.instrument_id, report.trade_id)
    {
        log::error!(
            "Missing per-fill fee for late OKX fill: order_id={}, trade_id={}",
            msg.ord_id,
            report.trade_id,
        );
        return;
    }

    let update = RegularOrderUpdate {
        ord_id: msg.ord_id,
        ts_last: parse_millisecond_timestamp(msg.u_time),
        wire_size: msg.sz.parse::<Decimal>().ok(),
    };

    if is_regular_order
        && !is_terminal_order_state(msg.state)
        && let ControlFlow::Break(quote_quantity) = record_regular_order_update(
            state,
            client_order_id,
            update,
            previous_state,
            filled_qty,
            previous_filled_qty,
        )
    {
        if let ParsedOrderEvent::Fill(report) = &event {
            emit_quote_order_update(
                msg,
                &event,
                previous_filled_qty,
                quote_quantity
                    .or_else(|| previous_state.map(|snapshot| snapshot.quantity.as_decimal())),
                ident,
                instrument,
                emitter,
                state,
                ts_init,
            );
            dispatch_tracked_order_fill(
                report,
                ident,
                instrument.quote_currency(),
                emitter,
                state,
                None,
                ts_init,
            );
        }

        update_fee_fill_caches_if_increased(
            msg,
            filled_qty,
            previous_filled_qty,
            fee_cache,
            filled_qty_cache,
        );
        return;
    }

    if let Some(context) = chase_context
        && let ParsedOrderEvent::StatusOnly(report) = &mut event
    {
        project_chase_order_report(report, context);
    }

    let needs_status = matches!(event, ParsedOrderEvent::Fill(_) | ParsedOrderEvent::Skipped);
    update_order_state_cache(
        msg,
        instrument,
        client_order_id,
        update.wire_size,
        order_state_cache,
    );
    dispatch_imported_order_update(
        client_order_id,
        msg.state,
        update.ts_last,
        ts_init,
        emitter,
        state,
        order_state_cache,
        &event,
    );
    emit_quote_order_update(
        msg,
        &event,
        previous_filled_qty,
        None,
        ident,
        instrument,
        emitter,
        state,
        ts_init,
    );
    dispatch_parsed_order_event(
        event,
        client_order_id,
        account_id,
        VenueOrderId::new(msg.ord_id),
        ident,
        instrument,
        msg.state,
        emitter,
        state,
        order_state_cache,
        ts_init,
    );

    dispatch_filled_order_status(
        msg,
        Some(client_order_id),
        instrument,
        emitter,
        state,
        ts_init,
        needs_status,
        chase_context,
    );

    if state.contains_terminal(&client_order_id)
        && let Some(bindings) = lifecycle_bindings
        && let Some(binding) = bindings.venue_by_client.get(&client_order_id).copied()
    {
        bindings.finish(client_order_id, binding);
    }

    update_fee_fill_caches_with_quantity(msg, filled_qty, fee_cache, filled_qty_cache);
}

fn record_regular_order_update(
    state: &WsDispatchState,
    client_order_id: ClientOrderId,
    update: RegularOrderUpdate,
    snapshot: Option<&OrderStateSnapshot>,
    filled_qty: Option<Quantity>,
    previous_filled_qty: Option<Quantity>,
) -> ControlFlow<Option<Decimal>> {
    let entry = state.regular_order_updates.entry(client_order_id);
    let previous = match &entry {
        Entry::Occupied(previous) if previous.get().ord_id == update.ord_id => Some(previous.get()),
        _ => None,
    };

    if snapshot.is_some_and(|snapshot| snapshot.venue_order_id.inner() == update.ord_id)
        && (previous.is_some_and(|previous| update.ts_last < previous.ts_last)
            || filled_qty
                .zip(previous_filled_qty)
                .is_some_and(|(current, previous)| current < previous))
    {
        return ControlFlow::Break(previous.and_then(|previous| previous.wire_size));
    }

    if matches!(&entry, Entry::Occupied(_)) || state.order_identity(client_order_id).is_some() {
        entry.insert(update);
    }

    ControlFlow::Continue(())
}

fn linked_algo_parent(msg: &OKXOrderMsg) -> Option<VenueOrderId> {
    msg.algo_id
        .as_deref()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            msg.linked_algo_ord
                .as_ref()
                .map(|linked| linked.algo_id.as_str())
                .filter(|value| !value.is_empty())
        })
        .map(VenueOrderId::new)
}

#[expect(clippy::too_many_arguments)]
fn bind_regular_algo_child(
    msg: &OKXOrderMsg,
    linked_parent_venue_order_id: Option<VenueOrderId>,
    mut context: OrderContext,
    bindings: &mut OrderLifecycleBindings,
    account_id: AccountId,
    ts_init: UnixNanos,
    emit_update: bool,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) -> Result<Option<OrderContext>, ()> {
    let client_order_id = context.identity.client_order_id;
    let binding = bindings.venue_by_client.get(&client_order_id).copied();
    let parent_venue_order_id = linked_parent_venue_order_id
        .map(|id| {
            binding
                .filter(|binding| binding.chase == Some(id))
                .map_or(id, |binding| binding.parent)
        })
        .or_else(|| {
            bindings
                .venue_by_client
                .get(&client_order_id)
                .map(|binding| binding.parent)
        });

    let child_venue_order_id = VenueOrderId::new(msg.ord_id);
    let parent_venue_order_id = parent_venue_order_id.unwrap_or(child_venue_order_id);

    if !state.matches_algo_submit(&context.identity, msg.inst_id, msg.side)
        || (linked_parent_venue_order_id.is_none()
            && !bindings.allows_algo_child(&parent_venue_order_id, msg))
    {
        log::warn!(
            "Ignoring linked child {child_venue_order_id} with conflicting algo parent evidence"
        );
        return Err(());
    }

    if bindings.has_other_owner(parent_venue_order_id, client_order_id) {
        log::warn!(
            "Suppressing linked child for {client_order_id}: algo order ID {parent_venue_order_id} belongs to another order"
        );
        return Err(());
    }

    let mut binding = bindings
        .venue_by_client
        .get(&client_order_id)
        .copied()
        .unwrap_or(OrderVenueBinding {
            parent: parent_venue_order_id,
            chase: None,
            child: None,
        });

    if binding.parent != parent_venue_order_id {
        log::error!(
            "Suppressing conflicting child parent binding for {client_order_id}: expected={} received={parent_venue_order_id}",
            binding.parent,
        );
        return Err(());
    }

    let is_chase = binding.chase.is_some();
    if is_chase && binding.child.is_some_and(|id| id != child_venue_order_id) {
        log::warn!(
            "Ignoring conflicting OKX chase regular order {child_venue_order_id} for {client_order_id}"
        );
        return Err(());
    }

    if is_chase {
        context.price = None;
    }

    bindings
        .client_by_parent
        .insert(parent_venue_order_id, client_order_id);
    let ts_event = parse_millisecond_timestamp(msg.u_time);

    if binding.child == Some(child_venue_order_id) {
        refresh_bound_child_and_emit_update(
            client_order_id,
            child_venue_order_id,
            context,
            account_id,
            ts_event,
            ts_init,
            emitter,
            state,
            is_chase || emit_update,
        );
    } else {
        bind_algo_child_and_emit_transition(
            client_order_id,
            parent_venue_order_id,
            child_venue_order_id,
            &mut binding,
            context,
            account_id,
            ts_event,
            ts_init,
            emitter,
            state,
        );
    }

    if bindings
        .venue_by_client
        .insert(client_order_id, binding)
        .is_none()
    {
        state.linked_child_notify.notify_one();
    }

    if binding.chase.is_some() && binding.child == Some(child_venue_order_id) {
        bindings
            .client_by_parent
            .insert(child_venue_order_id, client_order_id);
    }

    Ok(is_chase.then_some(context))
}

fn resolve_regular_order_identity(
    msg: &OKXOrderMsg,
    state: &WsDispatchState,
    instrument_id: InstrumentId,
    linked_parent_venue_order_id: Option<VenueOrderId>,
    allow_chase_hold: bool,
) -> Result<Option<(ClientOrderId, Option<OrderIdentity>)>, ()> {
    let is_chase_order = msg.source.as_deref() == Some(CHASE_ORDER_SOURCE);
    let bindings = state.lifecycle_bindings.lock();

    if linked_parent_venue_order_id.is_some_and(|parent| !bindings.allows_algo_child(&parent, msg))
    {
        log::warn!(
            "Ignoring linked child {} with conflicting algo parent evidence",
            msg.ord_id,
        );
        return Err(());
    }

    let direct_client_order_id = bindings
        .client_order_id(&VenueOrderId::new(msg.ord_id))
        .or_else(|| parse_client_order_id(&msg.cl_ord_id));
    drop(bindings);
    let parent_client_order_id = msg
        .algo_cl_ord_id
        .as_deref()
        .and_then(parse_client_order_id);

    // Triggered child orders may have a generated or empty cl_ord_id.
    // Resolve the tracked parent before falling back to a report.
    let direct_resolution = [direct_client_order_id, parent_client_order_id]
        .into_iter()
        .flatten()
        .find_map(|client_order_id| {
            state
                .order_identity(client_order_id)
                .map(|identity| (client_order_id, Some(identity)))
        });

    let bound_client_order_id = if (direct_resolution.is_none() || is_chase_order)
        && let Some(parent_venue_order_id) = linked_parent_venue_order_id
    {
        match state.resolve_or_hold_linked_child(
            parent_venue_order_id,
            instrument_id,
            msg,
            allow_chase_hold,
        ) {
            LinkedChildResolution::Bound(client_order_id) => Some(client_order_id),
            LinkedChildResolution::Held => {
                log::debug!(
                    "Holding linked child update during algo parent binding: ord_id={} parent_id={parent_venue_order_id}",
                    msg.ord_id,
                );
                return Err(());
            }
            LinkedChildResolution::External => None,
            LinkedChildResolution::Unresolved => return Err(()),
        }
    } else {
        None
    };

    let resolved = bound_client_order_id
        .and_then(|client_order_id| {
            state
                .order_identity(client_order_id)
                .map(|identity| (client_order_id, Some(identity)))
        })
        .or(direct_resolution)
        .or_else(|| {
            bound_client_order_id
                .or(parent_client_order_id)
                .or(direct_client_order_id)
                .map(|client_order_id| (client_order_id, None))
        });

    Ok(resolved)
}

#[expect(clippy::too_many_arguments)]
fn dispatch_imported_order_update(
    client_order_id: ClientOrderId,
    venue_status: OKXOrderStatus,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    order_state_cache: &AHashMap<ClientOrderId, OrderStateSnapshot>,
    event: &ParsedOrderEvent,
) {
    let Some(mut context) = state
        .order_contexts
        .get_mut(&client_order_id)
        .filter(|entry| entry.identity.order_type == OrderType::Limit)
    else {
        return;
    };

    let Some(snapshot) = order_state_cache.get(&client_order_id) else {
        return;
    };

    let terms_changed = snapshot.quantity != context.quantity || snapshot.price != context.price;
    context.quantity = snapshot.quantity;
    context.price = snapshot.price;

    if terms_changed
        && !matches!(event, ParsedOrderEvent::Updated(_))
        && matches!(
            venue_status,
            OKXOrderStatus::Live | OKXOrderStatus::PartiallyFilled | OKXOrderStatus::Filled
        )
    {
        emit_order_update(
            snapshot.venue_order_id,
            *context,
            emitter.account_id(),
            ts_event,
            ts_init,
            venue_status == OKXOrderStatus::Filled,
            emitter,
        );
    }
}

#[expect(clippy::too_many_arguments)]
fn dispatch_spread_order_messages(
    order_msgs: &[OKXSpreadOrder],
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    filled_qty_cache: &mut FilledQtyCache,
    order_state_cache: &mut AHashMap<ClientOrderId, OrderStateSnapshot>,
    ts_init: UnixNanos,
) {
    for msg in order_msgs {
        let Some(instrument) = instruments.get(&msg.sprd_id) else {
            log::warn!(
                "No instrument for {}, skipping spread order message",
                msg.sprd_id
            );
            continue;
        };

        let client_order_id = state
            .lifecycle_bindings
            .lock()
            .client_by_parent
            .get(&VenueOrderId::new(msg.ord_id.as_str()))
            .copied()
            .or_else(|| parse_client_order_id(msg.cl_ord_id.as_str()));

        let Some(client_order_id) = client_order_id else {
            log::debug!(
                "Spread order without client_order_id (ord_id={}), sending as report",
                msg.ord_id
            );
            dispatch_spread_order_msg_as_report(
                msg,
                account_id,
                instruments,
                filled_qty_cache,
                emitter,
                state,
                ts_init,
            );
            continue;
        };

        let identity = state.order_identity(client_order_id);
        if let Some(ident) = identity {
            if is_spread_post_only_auto_cancel(msg) {
                let ts_event = msg
                    .u_time
                    .or(msg.c_time)
                    .map_or(ts_init, parse_millisecond_timestamp);

                let rejected = OrderRejected::new(
                    emitter.trader_id(),
                    ident.strategy_id,
                    instrument.id(),
                    client_order_id,
                    account_id,
                    Ustr::from(OKX_POST_ONLY_CANCEL_REASON),
                    UUID4::new(),
                    ts_event,
                    ts_init,
                    false,
                    true,
                    None,
                );

                state.remove_order_tracking(client_order_id);
                order_state_cache.remove(&client_order_id);
                filled_qty_cache.remove(&msg.ord_id);
                emitter.send_order_event(OrderEventAny::Rejected(rejected));
                continue;
            }

            let previous_filled_qty = filled_qty_cache.get(&msg.ord_id).copied();
            let previous_state = order_state_cache.get(&client_order_id);

            match parse_spread_order_event(
                msg,
                client_order_id,
                account_id,
                emitter.trader_id(),
                ident.strategy_id,
                instrument,
                previous_filled_qty,
                previous_state,
                ts_init,
            ) {
                Ok(event) => {
                    update_spread_order_state_cache(
                        msg,
                        instrument,
                        client_order_id,
                        order_state_cache,
                    );
                    let ts_event = msg
                        .u_time
                        .or(msg.c_time)
                        .map_or(ts_init, parse_millisecond_timestamp);
                    dispatch_imported_order_update(
                        client_order_id,
                        msg.state,
                        ts_event,
                        ts_init,
                        emitter,
                        state,
                        order_state_cache,
                        &event,
                    );
                    dispatch_parsed_order_event(
                        event,
                        client_order_id,
                        account_id,
                        VenueOrderId::new(msg.ord_id.as_str()),
                        &ident,
                        instrument,
                        msg.state,
                        emitter,
                        state,
                        order_state_cache,
                        ts_init,
                    );
                    update_spread_fill_cache(msg, instrument, filled_qty_cache);
                }
                Err(e) => {
                    log::error!("Failed to parse spread order event for {client_order_id}: {e}");
                }
            }
        } else {
            log::debug!(
                "Untracked spread order {client_order_id} (ord_id={}), sending as report for reconciliation",
                msg.ord_id
            );
            dispatch_spread_order_msg_as_report(
                msg,
                account_id,
                instruments,
                filled_qty_cache,
                emitter,
                state,
                ts_init,
            );
        }
    }
}

/// Dispatches a parsed order event as a proper `OrderEventAny`.
///
/// Guarantees the `Submitted -> Accepted -> ...` lifecycle by synthesizing
/// `OrderAccepted` before any other event when one has not yet been emitted.
/// Duplicate `Accepted` events (e.g. from reconnect replays) are suppressed.
#[expect(clippy::too_many_arguments)]
fn dispatch_parsed_order_event(
    event: ParsedOrderEvent,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    instrument: &InstrumentAny,
    venue_status: OKXOrderStatus,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    order_state_cache: &mut AHashMap<ClientOrderId, OrderStateSnapshot>,
    ts_init: UnixNanos,
) {
    let is_terminal;

    match event {
        ParsedOrderEvent::Accepted(e) => {
            if state.contains_filled(&client_order_id) || state.contains_terminal(&client_order_id)
            {
                log::debug!("Skipping duplicate Accepted for {client_order_id}");
                return;
            }

            if state.contains_accepted(&client_order_id) {
                emit_venue_order_id_update_if_changed(
                    client_order_id,
                    account_id,
                    venue_order_id,
                    identity,
                    e.ts_event,
                    emitter,
                    state,
                    order_state_cache,
                    ts_init,
                );
                return;
            }

            if state.contains_triggered(&client_order_id) {
                log::debug!("Skipping duplicate Accepted for {client_order_id}");
                return;
            }

            state.insert_accepted(client_order_id, venue_order_id);
            is_terminal = false;
            emitter.send_order_event(OrderEventAny::Accepted(e));
        }
        ParsedOrderEvent::Triggered(e) => {
            if state.contains_filled(&client_order_id) {
                log::debug!("Skipping stale Triggered for {client_order_id} (already filled)");
                return;
            }

            if !TRIGGERABLE_ORDER_TYPES.contains(&identity.order_type) {
                log::debug!(
                    "Skipping OrderTriggered for {} order {client_order_id}: market-style stops have no TRIGGERED state",
                    identity.order_type,
                );
                state.insert_triggered(client_order_id);
                return;
            }

            ensure_accepted_emitted(
                client_order_id,
                account_id,
                venue_order_id,
                identity,
                emitter,
                state,
                ts_init,
                ts_init,
            );
            state.insert_triggered(client_order_id);
            is_terminal = false;
            emitter.send_order_event(OrderEventAny::Triggered(e));
        }
        ParsedOrderEvent::Canceled(e) => {
            ensure_accepted_emitted(
                client_order_id,
                account_id,
                venue_order_id,
                identity,
                emitter,
                state,
                ts_init,
                ts_init,
            );
            state.remove_triggered(&client_order_id);
            state.remove_filled(&client_order_id);
            is_terminal = true;
            emitter.send_order_event(OrderEventAny::Canceled(e));
        }
        ParsedOrderEvent::Expired(e) => {
            ensure_accepted_emitted(
                client_order_id,
                account_id,
                venue_order_id,
                identity,
                emitter,
                state,
                ts_init,
                ts_init,
            );
            state.remove_triggered(&client_order_id);
            state.remove_filled(&client_order_id);
            is_terminal = true;
            emitter.send_order_event(OrderEventAny::Expired(e));
        }
        ParsedOrderEvent::Updated(e) => {
            ensure_accepted_emitted(
                client_order_id,
                account_id,
                venue_order_id,
                identity,
                emitter,
                state,
                ts_init,
                ts_init,
            );
            is_terminal = false;
            emitter.send_order_event(OrderEventAny::Updated(e));
        }
        ParsedOrderEvent::Fill(fill_report) => {
            is_terminal = venue_status == OKXOrderStatus::Filled;
            dispatch_tracked_order_fill(
                &fill_report,
                identity,
                instrument.quote_currency(),
                emitter,
                state,
                Some(order_state_cache),
                ts_init,
            );
        }
        ParsedOrderEvent::StatusOnly(report) => {
            is_terminal = matches!(
                report.order_status,
                OrderStatus::Filled | OrderStatus::Canceled | OrderStatus::Expired
            );
            emitter.send_order_status_report(*report);
        }
        ParsedOrderEvent::Skipped => {
            is_terminal = venue_status == OKXOrderStatus::Filled;
        }
    }

    if is_terminal {
        state.insert_terminal(client_order_id);
        state.remove_order_tracking(client_order_id);
        state.remove_accepted(&client_order_id);
        order_state_cache.remove(&client_order_id);
        // Keep fee_cache and filled_qty_cache entries: replayed terminal
        // messages go through the untracked report path and need prior
        // cumulative state to avoid re-emitting the full fill quantity
    }
}

fn dispatch_tracked_order_fill(
    report: &FillReport,
    identity: &OrderIdentity,
    quote_currency: Currency,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    order_state_cache: Option<&AHashMap<ClientOrderId, OrderStateSnapshot>>,
    ts_init: UnixNanos,
) {
    let client_order_id = identity.client_order_id;

    if state.check_and_insert_trade(report.instrument_id, report.trade_id) {
        log::debug!(
            "Skipping duplicate fill for {client_order_id}: instrument_id={}, trade_id={}",
            report.instrument_id,
            report.trade_id
        );
        return;
    }

    if let Some(order_state_cache) = order_state_cache {
        emit_venue_order_id_update_if_changed(
            client_order_id,
            report.account_id,
            report.venue_order_id,
            identity,
            report.ts_event,
            emitter,
            state,
            order_state_cache,
            ts_init,
        );
    }

    ensure_accepted_emitted(
        client_order_id,
        report.account_id,
        report.venue_order_id,
        identity,
        emitter,
        state,
        ts_init,
        ts_init,
    );
    state.insert_filled(client_order_id);
    state.remove_triggered(&client_order_id);
    let filled = fill_report_to_order_filled(report, emitter.trader_id(), identity, quote_currency);
    emitter.send_order_event(OrderEventAny::Filled(filled));
}

/// Synthesizes and emits `OrderAccepted` if one has not yet been emitted for
/// this order. Handles fast-filling orders that skip the `Live` state on OKX.
#[expect(
    clippy::too_many_arguments,
    reason = "acceptance reconstruction requires identity, venue state, and event timestamps"
)]
fn ensure_accepted_emitted(
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) {
    if state.contains_accepted(&client_order_id)
        || state.contains_terminal(&client_order_id)
        || state.contains_filled(&client_order_id)
    {
        return;
    }

    state.insert_accepted(client_order_id, venue_order_id);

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

#[expect(clippy::too_many_arguments)]
fn emit_venue_order_id_update_if_changed(
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    ts_event: UnixNanos,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    order_state_cache: &AHashMap<ClientOrderId, OrderStateSnapshot>,
    ts_init: UnixNanos,
) {
    let Some(accepted_venue_order_id) = state.accepted_venue_order_id(&client_order_id) else {
        return;
    };

    if accepted_venue_order_id == venue_order_id {
        return;
    }

    let Some(snapshot) = order_state_cache.get(&client_order_id) else {
        return;
    };

    state.insert_accepted(client_order_id, venue_order_id);

    let updated = OrderUpdated::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        snapshot.quantity,
        UUID4::new(),
        ts_event,
        ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        snapshot.price,
        None,
        None,
        false,
        None,
    );

    emitter.send_order_event(OrderEventAny::Updated(updated));
}

/// Restates a quote-sized order in base units before each new fill, and at its exact size once
/// the venue reports it filled.
#[expect(clippy::too_many_arguments)]
fn emit_quote_order_update(
    msg: &OKXOrderMsg,
    event: &ParsedOrderEvent,
    previous_filled_qty: Option<Quantity>,
    previous_quote_qty: Option<Decimal>,
    identity: &OrderIdentity,
    instrument: &InstrumentAny,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    if !is_quote_sized_order(msg) {
        return;
    }

    let is_new_trade = matches!(
        event,
        ParsedOrderEvent::Fill(fill) if !state.contains_trade(fill.instrument_id, fill.trade_id)
    );

    // The filled state sets the exact size even when the message carries no new trade
    if !is_new_trade && msg.state != OKXOrderStatus::Filled {
        return;
    }

    let client_order_id = identity.client_order_id;
    let context = state.order_context(client_order_id);

    // The sizing recorded at submission outranks the default for a missing tgt_ccy
    if msg.tgt_ccy.is_none() && context.is_some_and(|context| !context.is_quote_quantity) {
        return;
    }

    let quantity = match parse_quote_order_quantity(
        msg,
        instrument,
        previous_filled_qty,
        previous_quote_qty,
    ) {
        Ok(quantity) => quantity,
        Err(e) => {
            log::error!("Failed to convert quote quantity for {client_order_id}: {e}");
            return;
        }
    };

    let account_id = emitter.account_id();
    let venue_order_id = VenueOrderId::new(msg.ord_id);

    ensure_accepted_emitted(
        client_order_id,
        account_id,
        venue_order_id,
        identity,
        emitter,
        state,
        ts_init,
        ts_init,
    );

    let updated = OrderUpdated::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        quantity,
        UUID4::new(),
        parse_millisecond_timestamp(msg.u_time),
        ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        None,
        context.and_then(|context| context.trigger_price),
        None,
        false,
        None,
    );

    emitter.send_order_event(OrderEventAny::Updated(updated));
}

/// Converts a [`FillReport`] into an [`OrderFilled`] event using tracked identity.
fn fill_report_to_order_filled(
    report: &FillReport,
    trader_id: TraderId,
    identity: &OrderIdentity,
    quote_currency: Currency,
) -> OrderFilled {
    OrderFilled::new(
        trader_id,
        identity.strategy_id,
        report.instrument_id,
        report
            .client_order_id
            .expect("tracked order has client_order_id"),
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

/// Falls back to the report path for a single order message.
#[expect(clippy::too_many_arguments)]
fn dispatch_order_msg_as_report(
    msg: &OKXOrderMsg,
    account_id: AccountId,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    fee_cache: &mut FeeCache,
    filled_qty_cache: &mut FilledQtyCache,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    let recovered = linked_algo_parent(msg)
        .and_then(|parent| {
            state
                .lifecycle_bindings
                .lock()
                .recovered_external_algo_child(parent, msg)
        })
        .map(|external_owner| {
            let mut child = msg.clone();
            child.algo_cl_ord_id = Some(external_owner.to_string());
            child
        });

    let msg = recovered.as_ref().unwrap_or(msg);

    match parse_order_msg(
        msg,
        account_id,
        instruments,
        fee_cache,
        filled_qty_cache,
        ts_init,
    ) {
        Ok(report) => {
            let needs_status = matches!(report, ExecutionReport::Fill(_));

            match report {
                ExecutionReport::Fill(fill_report) => {
                    let order_report = instruments.get(&msg.inst_id).and_then(|instrument| {
                        parse_order_status_report(msg, instrument, account_id, ts_init)
                            .inspect_err(|e| {
                                log::error!("Failed to parse status for untracked order fill: {e}");
                            })
                            .ok()
                    });

                    match order_report {
                        Some(order_report) => dispatch_order_with_fills_report(
                            order_report,
                            fill_report,
                            emitter,
                            state,
                        ),
                        None => dispatch_execution_reports(
                            vec![ExecutionReport::Fill(fill_report)],
                            emitter,
                            state,
                        ),
                    }
                }
                report @ ExecutionReport::Order(_) => {
                    dispatch_execution_reports(vec![report], emitter, state);
                }
            }

            if let Some(instrument) = instruments.get(&msg.inst_id) {
                dispatch_filled_order_status(
                    msg,
                    None,
                    instrument,
                    emitter,
                    state,
                    ts_init,
                    needs_status,
                    None,
                );
                update_fee_fill_caches(msg, instrument, fee_cache, filled_qty_cache);
            }
        }
        Err(e) => log::error!("Failed to parse order message as report: {e}"),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "A tracked chase needs its strategy terms on fallback reports"
)]
fn dispatch_filled_order_status(
    msg: &OKXOrderMsg,
    client_order_id: Option<ClientOrderId>,
    instrument: &InstrumentAny,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
    needs_status: bool,
    chase_context: Option<OrderContext>,
) {
    if !needs_status || msg.state != OKXOrderStatus::Filled {
        return;
    }

    let report = parse_order_status_report(msg, instrument, emitter.account_id(), ts_init)
        .and_then(|report| {
            let requested = parse_quantity(&msg.sz, instrument.size_precision())?;
            Ok((report, requested))
        });

    match report {
        Ok((mut report, requested)) => {
            if report.filled_qty.is_positive() && report.quantity != requested {
                report.client_order_id = client_order_id.or(report.client_order_id);
                if let Some(context) = chase_context {
                    project_chase_order_report(&mut report, context);
                }

                // The caller dispatches any real fill first; reconcile base shortfalls and quote sizing
                dispatch_execution_reports(vec![ExecutionReport::Order(report)], emitter, state);
            }
        }
        Err(e) => log::error!(
            "Failed to parse filled order status for {}: {e}",
            msg.ord_id
        ),
    }
}

fn project_chase_order_report(report: &mut OrderStatusReport, context: OrderContext) {
    report.client_order_id = Some(context.identity.client_order_id);
    report.order_type = context.identity.order_type;
    report.price = None;
    report.trigger_price = context.trigger_price;
    report.trigger_type = context.trigger_type;
}

#[expect(clippy::too_many_arguments)]
fn dispatch_terminal_order_fill_as_report(
    msg: &OKXOrderMsg,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    fee_cache: &mut FeeCache,
    filled_qty_cache: &mut FilledQtyCache,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    if msg.algo_cl_ord_id.is_some()
        && linked_algo_parent(msg).is_none()
        && !state
            .lifecycle_bindings
            .lock()
            .allows_terminal_algo_child(client_order_id, msg)
    {
        log::warn!(
            "Ignoring terminal linked child {} with conflicting algo parent evidence",
            msg.ord_id,
        );
        return;
    }

    match parse_order_msg(
        msg,
        account_id,
        instruments,
        fee_cache,
        filled_qty_cache,
        ts_init,
    ) {
        Ok(ExecutionReport::Fill(mut report)) => {
            report.client_order_id = Some(client_order_id);
            dispatch_execution_reports(vec![ExecutionReport::Fill(report)], emitter, state);

            if let Some(instrument) = instruments.get(&msg.inst_id) {
                update_fee_fill_caches(msg, instrument, fee_cache, filled_qty_cache);
            }
        }
        Ok(ExecutionReport::Order(_)) => {
            log::debug!(
                "Suppressing stale regular order status for terminal tracked order {client_order_id}: ord_id={}",
                msg.ord_id,
            );
        }
        Err(e) => log::error!("Failed to parse terminal order update: {e}"),
    }
}

fn dispatch_spread_order_msg_as_report(
    msg: &OKXSpreadOrder,
    account_id: AccountId,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    filled_qty_cache: &mut FilledQtyCache,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    match parse_spread_order_msg(msg, account_id, instruments, filled_qty_cache, ts_init) {
        Ok(report) => {
            dispatch_execution_reports(vec![report], emitter, state);

            if let Some(instrument) = instruments.get(&msg.sprd_id) {
                update_spread_fill_cache(msg, instrument, filled_qty_cache);
            }
        }
        Err(e) => log::error!("Failed to parse spread order message as report: {e}"),
    }
}

fn update_order_state_cache(
    msg: &OKXOrderMsg,
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
    wire_size: Option<Decimal>,
    order_state_cache: &mut AHashMap<ClientOrderId, OrderStateSnapshot>,
) {
    let venue_order_id = VenueOrderId::new(msg.ord_id);
    let quantity = wire_size
        .and_then(|size| Quantity::from_decimal_dp(size, instrument.size_precision()).ok())
        .unwrap_or_default();

    let price = if is_market_price(&msg.px) {
        None
    } else {
        parse_price(&msg.px, instrument.price_precision()).ok()
    };

    order_state_cache.insert(
        client_order_id,
        OrderStateSnapshot {
            venue_order_id,
            quantity,
            price,
        },
    );
}

fn update_spread_order_state_cache(
    msg: &OKXSpreadOrder,
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
    order_state_cache: &mut AHashMap<ClientOrderId, OrderStateSnapshot>,
) {
    let venue_order_id = VenueOrderId::new(msg.ord_id.as_str());
    let quantity = parse_quantity(&msg.sz, instrument.size_precision()).unwrap_or_default();

    let price = if is_market_price(&msg.px) {
        None
    } else {
        parse_price(&msg.px, instrument.price_precision()).ok()
    };

    order_state_cache.insert(
        client_order_id,
        OrderStateSnapshot {
            venue_order_id,
            quantity,
            price,
        },
    );
}

fn update_spread_fill_cache(
    msg: &OKXSpreadOrder,
    instrument: &InstrumentAny,
    filled_qty_cache: &mut FilledQtyCache,
) {
    if !msg.acc_fill_sz.is_empty()
        && msg.acc_fill_sz != "0"
        && let Ok(qty) = parse_quantity(&msg.acc_fill_sz, instrument.size_precision())
    {
        filled_qty_cache.record(msg.ord_id, qty, is_terminal_order_state(msg.state));
    }
}

fn is_spread_post_only_auto_cancel(msg: &OKXSpreadOrder) -> bool {
    msg.state == OKXOrderStatus::Canceled && msg.cancel_source == OKX_POST_ONLY_CANCEL_SOURCE
}

/// Dispatches execution reports with cross-stream deduplication.
pub fn dispatch_execution_reports(
    reports: Vec<ExecutionReport>,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) {
    log::debug!("Processing {} execution report(s)", reports.len());

    for report in reports {
        match report {
            ExecutionReport::Order(order_report) => {
                if update_order_report_state(&order_report, state) {
                    emitter.send_order_status_report(order_report);
                }
            }
            ExecutionReport::Fill(fill_report) => {
                if update_fill_report_state(&fill_report, state) {
                    emitter.send_fill_report(fill_report);
                }
            }
        }
    }
}

fn dispatch_order_with_fills_report(
    order_report: OrderStatusReport,
    fill_report: FillReport,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) {
    if !update_fill_report_state(&fill_report, state) {
        return;
    }

    if update_order_report_state(&order_report, state) {
        let fills = vec![fill_report];
        emitter.send_order_with_fills(order_report, fills);
    } else {
        emitter.send_fill_report(fill_report);
    }
}

fn update_order_report_state(order_report: &OrderStatusReport, state: &WsDispatchState) -> bool {
    if let Some(cid) = order_report.client_order_id {
        match order_report.order_status {
            // Guard form reformats awkwardly across multiple lines
            #[allow(clippy::collapsible_match)]
            OrderStatus::Accepted => {
                if state.contains_terminal(&cid)
                    || state.contains_filled(&cid)
                    || state.contains_triggered(&cid)
                {
                    log::debug!(
                        "Skipping stale OrderStatusReport(Accepted) \
                         for {cid} (order already terminal)"
                    );
                    return false;
                }

                if !state.contains_accepted(&cid) {
                    state.insert_accepted(cid, order_report.venue_order_id);
                }
            }
            OrderStatus::Triggered => {
                if state.contains_filled(&cid) {
                    log::debug!(
                        "Skipping stale OrderStatusReport(Triggered) for {cid} (already filled)"
                    );
                    return false;
                }

                state.insert_triggered(cid);
            }
            OrderStatus::Filled => {
                state.insert_filled(cid);
                state.insert_terminal(cid);
                state.remove_triggered(&cid);
            }
            OrderStatus::Canceled | OrderStatus::Expired | OrderStatus::Rejected => {
                state.insert_terminal(cid);
                state.remove_triggered(&cid);
                state.remove_filled(&cid);
            }
            _ => {}
        }
    }

    true
}

fn update_fill_report_state(fill_report: &FillReport, state: &WsDispatchState) -> bool {
    if state.check_and_insert_trade(fill_report.instrument_id, fill_report.trade_id) {
        log::debug!(
            "Skipping duplicate fill report: instrument_id={}, trade_id={}",
            fill_report.instrument_id,
            fill_report.trade_id
        );
        return false;
    }

    if let Some(cid) = fill_report.client_order_id {
        state.insert_filled(cid);
        state.remove_triggered(&cid);
    }

    true
}

fn emit_send_failed_submit(
    failure: &CommandFailure,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
    client_order_id: ClientOrderId,
    causation_id: Option<UUID4>,
) {
    let (CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason)) = failure else {
        return;
    };

    let Some(ident) = state.order_identity(client_order_id) else {
        return;
    };

    state.remove_order_tracking(client_order_id);
    emitter.emit_order_rejected_event(
        ident.strategy_id,
        ident.instrument_id,
        client_order_id,
        reason,
        clock.get_time_ns(),
        false,
        causation_id,
    );
}

fn emit_send_failed_modify(
    failure: &CommandFailure,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
    client_order_id: ClientOrderId,
    causation_id: Option<UUID4>,
) {
    let (CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason)) = failure else {
        return;
    };

    let Some(ident) = state.order_identity(client_order_id) else {
        return;
    };

    if matches!(failure, CommandFailure::NotSent(_)) {
        emitter.emit_order_modify_denied_event(
            ident.strategy_id,
            ident.instrument_id,
            client_order_id,
            None,
            reason,
            clock.get_time_ns(),
            causation_id,
        );
    } else {
        emitter.emit_order_modify_rejected_event(
            ident.strategy_id,
            ident.instrument_id,
            client_order_id,
            None,
            reason,
            clock.get_time_ns(),
            causation_id,
        );
    }
}

pub(crate) fn emit_send_failed_cancel(
    failure: &CommandFailure,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    causation_id: Option<UUID4>,
) {
    let (CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason)) = failure else {
        return;
    };

    let Some(ident) = state.order_identity(client_order_id) else {
        return;
    };

    let venue_order_id = state
        .order_venue_binding(client_order_id)
        .map(|(venue_order_id, _)| venue_order_id)
        .or(venue_order_id);

    if matches!(failure, CommandFailure::NotSent(_)) {
        emitter.emit_order_cancel_denied_event(
            ident.strategy_id,
            ident.instrument_id,
            client_order_id,
            venue_order_id,
            reason,
            clock.get_time_ns(),
            causation_id,
        );
    } else {
        emitter.emit_order_cancel_rejected_event(
            ident.strategy_id,
            ident.instrument_id,
            client_order_id,
            venue_order_id,
            reason,
            clock.get_time_ns(),
            causation_id,
        );
    }
}

#[derive(Clone, Debug)]
pub struct AlgoCancelContext {
    pub causation_id: Option<UUID4>,
    pub client_order_id: ClientOrderId,
    pub instrument_id: InstrumentId,
    pub strategy_id: StrategyId,
    pub venue_order_id: Option<VenueOrderId>,
}

// Contexts must correspond 1:1 with the requests that produced
// the responses (OKX preserves request order in batch responses).
pub fn emit_algo_cancel_rejections(
    responses: &[OKXCancelAlgoOrderResponse],
    contexts: &[AlgoCancelContext],
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
) {
    for (i, item) in responses.iter().enumerate() {
        let code = item.s_code.as_deref().unwrap_or(OKX_SUCCESS_CODE);
        if code == OKX_SUCCESS_CODE {
            continue;
        }

        let msg = item.s_msg.as_deref().unwrap_or("");

        if matches!(
            classify_okx_venue_code(code, msg),
            CommandFailure::Ambiguous(_) | CommandFailure::NotSent(_)
        ) {
            if let Some(ctx) = contexts.get(i) {
                log::warn!(
                    "Ambiguous algo cancel response for {}, awaiting reconciliation: \
                     algo_id={} sCode={code} sMsg={msg}",
                    ctx.client_order_id,
                    item.algo_id
                );
            } else {
                log::warn!(
                    "Ambiguous algo cancel response without context at index {i}: \
                     algo_id={} sCode={code} sMsg={msg}",
                    item.algo_id
                );
            }

            continue;
        }

        if let Some(ctx) = contexts.get(i) {
            let reason = format_order_response_reason(code, msg, "");
            let ts = clock.get_time_ns();
            emitter.emit_order_cancel_rejected_event(
                ctx.strategy_id,
                ctx.instrument_id,
                ctx.client_order_id,
                ctx.venue_order_id,
                &reason,
                ts,
                ctx.causation_id,
            );
        } else {
            log::warn!(
                "Algo cancel rejected but no context at index {i}: \
                 algo_id={} sCode={code} sMsg={msg}",
                item.algo_id
            );
        }
    }
}

pub fn emit_batch_cancel_failure(
    contexts: &[AlgoCancelContext],
    error: &str,
    _emitter: &ExecutionEventEmitter,
    _clock: &'static AtomicTime,
) {
    for ctx in contexts {
        log::warn!(
            "Ambiguous algo batch cancel failure for {}, awaiting reconciliation: {error}",
            ctx.client_order_id
        );
    }
}

pub(crate) fn format_order_response_reason(s_code: &str, s_msg: &str, sub_code: &str) -> String {
    match (s_code.is_empty(), s_msg.is_empty(), sub_code.is_empty()) {
        (false, false, true) => format!("OKX error {s_code}: {s_msg}"),
        (false, false, false) => format!("OKX error {s_code}: {s_msg} (subCode={sub_code})"),
        (false, true, true) => format!("OKX error {s_code}"),
        (false, true, false) => format!("OKX error {s_code} (subCode={sub_code})"),
        (true, false, true) => s_msg.to_string(),
        (true, false, false) => format!("{s_msg} (subCode={sub_code})"),
        (true, true, false) => format!("subCode={sub_code}"),
        (true, true, true) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nautilus_common::messages::{ExecutionEvent, ExecutionReport as CommonExecutionReport};
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_model::{
        enums::{AccountType, OrderSide, OrderType, TimeInForce, TriggerType},
        events::order::spec::OrderUpdatedSpec,
        identifiers::Symbol,
        instruments::CurrencyPair,
        orders::{Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Price, Quantity},
    };
    use nautilus_network::error::SendError;
    use rstest::rstest;

    use super::*;
    use crate::{
        common::{
            enums::{OKXInstrumentType, OKXSide, OKXTargetCurrency},
            parse::parse_spread_instrument,
            testing::create_stub_instrument,
        },
        websocket::{error::OKXWsError, messages::OKXWsFrame},
    };

    fn load_algo_order_messages(fixture: &str) -> Vec<OKXAlgoOrderMsg> {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test_data")
            .join(fixture);
        let content = std::fs::read_to_string(path).unwrap();
        let frame: OKXWsFrame = serde_json::from_str(&content).unwrap();

        let OKXWsFrame::Data { data, .. } = frame else {
            panic!("Expected algo order data frame");
        };

        serde_json::from_value(data).unwrap()
    }

    fn load_regular_order_messages(fixture: &str) -> Vec<OKXOrderMsg> {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test_data")
            .join(fixture);
        let content = std::fs::read_to_string(path).unwrap();
        let frame: OKXWsFrame = serde_json::from_str(&content).unwrap();

        let OKXWsFrame::Data { data, .. } = frame else {
            panic!("Expected regular order data frame");
        };

        serde_json::from_value(data).unwrap()
    }

    fn test_algo_context(client_order_id: ClientOrderId) -> OrderContext {
        OrderContext {
            identity: OrderIdentity {
                client_order_id,
                strategy_id: StrategyId::from("STRATEGY-001"),
                instrument_id: InstrumentId::from("BTC-USDT-SWAP.OKX"),
                order_side: OrderSide::Sell,
                order_type: OrderType::StopLimit,
            },
            quantity: Quantity::from("0.01"),
            price: Some(Price::from("102900")),
            trigger_price: Some(Price::from("95000")),
            trigger_type: Some(TriggerType::LastPrice),
            time_in_force: TimeInForce::Gtc,
            is_post_only: false,
            is_reduce_only: true,
            is_quote_quantity: false,
        }
    }

    fn test_algo_instruments() -> AtomicMap<Ustr, InstrumentAny> {
        let instrument = create_stub_instrument();
        let instruments = AtomicMap::new();
        instruments.insert(
            Ustr::from("BTC-USDT-SWAP"),
            InstrumentAny::CryptoPerpetual(instrument),
        );
        instruments
    }

    fn test_execution_emitter() -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let clock = get_atomic_clock_realtime();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            AccountId::from("OKX-001"),
            AccountType::Margin,
            None,
        );

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(sender);
        (emitter, receiver)
    }

    fn dispatch_test_message(
        message: OKXWsMessage,
        emitter: &ExecutionEventEmitter,
        state: &WsDispatchState,
        instruments: &AtomicMap<Ustr, InstrumentAny>,
    ) {
        dispatch_ws_message(
            message,
            emitter,
            state,
            AccountId::from("OKX-001"),
            AccountType::Margin,
            instruments,
            &mut FeeCache::new(),
            &mut FilledQtyCache::new(),
            &mut AHashMap::new(),
            get_atomic_clock_realtime(),
        );
    }

    fn drain_execution_events(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) -> Vec<ExecutionEvent> {
        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }

        events
    }

    #[rstest]
    #[case::non_terminal(false, false)]
    #[case::terminal(true, false)]
    #[case::without_snapshot(false, true)]
    fn older_tracked_status_respects_snapshot(
        #[case] terminal: bool,
        #[case] reset_snapshot: bool,
    ) {
        let (instrument, mut payload) = imported_order_fixture(false);
        let instrument_id = instrument.id();
        let cid = ClientOrderId::from("O-IMPORTED");
        let vid = VenueOrderId::from("7001");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.02"))
            .price(Price::from("1.10"))
            .build();
        let state = WsDispatchState::default();
        state.register_external_order(OrderContext::from(&order), vid);
        let instruments = AtomicMap::new();
        instruments.insert(instrument_id.symbol.inner(), instrument);
        let (emitter, mut rx) = test_execution_emitter();
        let mut fee_cache = FeeCache::new();
        let mut fills = FilledQtyCache::new();
        let mut snapshots = AHashMap::new();

        let msg = &mut payload["data"][0];
        msg["instId"] = serde_json::json!(instrument_id.symbol.as_str());
        msg["ordId"] = serde_json::json!(vid.as_str());
        msg["clOrdId"] = serde_json::json!("");
        msg["ordType"] = serde_json::json!("limit");
        msg["sz"] = serde_json::json!("0.02");
        msg["px"] = serde_json::json!("1.10");
        msg["accFillSz"] = serde_json::json!("0");
        msg["fillSz"] = serde_json::json!("0");
        msg["tradeId"] = serde_json::json!("");

        let mut earlier = payload.clone();
        earlier["data"][0]["state"] = serde_json::json!("partially_filled");

        if terminal {
            let row = &mut earlier["data"][0];
            for (field, value) in [
                ("state", "filled"),
                ("accFillSz", "0.02"),
                ("tradeId", "932"),
                ("fillSz", "0.02"),
                ("fillPx", "1.10"),
                ("fee", "-0.01"),
                ("feeCcy", "USDT"),
                ("fillFee", "-0.01"),
                ("fillFeeCcy", "USDT"),
            ] {
                row[field] = serde_json::json!(value);
            }
        }

        payload["data"][0]["state"] = serde_json::json!("live");

        for (mut payload, ts) in [(payload, "1798611859020"), (earlier, "1798611859010")] {
            if reset_snapshot {
                snapshots.clear();
            }

            payload["data"][0]["uTime"] = serde_json::json!(ts);
            let orders = serde_json::from_value(payload["data"].clone()).unwrap();
            dispatch_ws_message(
                OKXWsMessage::Orders(orders),
                &emitter,
                &state,
                emitter.account_id(),
                AccountType::Margin,
                &instruments,
                &mut fee_cache,
                &mut fills,
                &mut snapshots,
                get_atomic_clock_realtime(),
            );
        }

        let events = drain_execution_events(&mut rx);
        if terminal {
            let [ExecutionEvent::Order(OrderEventAny::Filled(fill))] = events.as_slice() else {
                panic!("expected exactly one terminal fill, was {events:?}");
            };

            assert_eq!(fill.trade_id, TradeId::from("932"));
            assert!(state.contains_terminal(&cid));
            assert!(!snapshots.contains_key(&cid));
            assert!(!state.regular_order_updates.contains_key(&cid));
        } else if reset_snapshot {
            let [ExecutionEvent::Report(CommonExecutionReport::Order(report))] = events.as_slice()
            else {
                panic!("expected exactly one order report, was {events:?}");
            };

            let update = *state.regular_order_updates.get(&cid).unwrap();
            assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
            assert_eq!(report.venue_order_id, vid);
            assert_eq!(update.ord_id, vid.inner());
            assert_eq!(
                update.ts_last,
                parse_millisecond_timestamp(1_798_611_859_010)
            );
            assert_eq!(update.wire_size, Some("0.02".parse().unwrap()));
        } else {
            assert!(events.is_empty());
            assert_eq!(
                state.regular_order_updates.get(&cid).unwrap().ts_last,
                parse_millisecond_timestamp(1_798_611_859_020)
            );
        }
    }

    #[rstest]
    #[case::regular(false)]
    #[case::spread(true)]
    fn test_imported_order_unchanged_then_amended(#[case] spread: bool) {
        let cid = ClientOrderId::from("O-IMPORTED");
        let vid = VenueOrderId::from("7001");

        let (instrument, mut payload) = imported_order_fixture(spread);

        let instrument_id = instrument.id();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.01"))
            .price(Price::from("1.00"))
            .build();
        let state = WsDispatchState::default();
        state.register_external_order(OrderContext::from(&order), vid);
        let instruments = AtomicMap::new();
        instruments.insert(instrument_id.symbol.inner(), instrument);
        let (emitter, mut rx) = test_execution_emitter();
        let mut fee_cache = FeeCache::new();
        let mut fills = FilledQtyCache::new();
        let mut snapshots = AHashMap::new();
        let msg = &mut payload["data"][0];
        msg[if spread { "sprdId" } else { "instId" }] =
            serde_json::json!(instrument_id.symbol.as_str());
        msg["ordId"] = serde_json::json!("7001");
        msg["clOrdId"] = serde_json::json!("");
        msg["ordType"] = serde_json::json!("limit");
        msg["state"] = serde_json::json!("live");
        msg["sz"] = serde_json::json!("0.01");
        msg["px"] = serde_json::json!("1.00");
        msg["accFillSz"] = serde_json::json!("0");
        msg["fillSz"] = serde_json::json!("0");
        msg["tradeId"] = serde_json::json!("");

        for amended in [false, true, true] {
            if amended {
                payload["data"][0]["sz"] = serde_json::json!("0.02");
                payload["data"][0]["px"] = serde_json::json!("1.10");
            }

            let message = if spread {
                OKXWsMessage::SpreadOrders(serde_json::from_value(payload["data"].clone()).unwrap())
            } else {
                OKXWsMessage::Orders(serde_json::from_value(payload["data"].clone()).unwrap())
            };

            dispatch_ws_message(
                message,
                &emitter,
                &state,
                emitter.account_id(),
                AccountType::Margin,
                &instruments,
                &mut fee_cache,
                &mut fills,
                &mut snapshots,
                get_atomic_clock_realtime(),
            );

            if !amended {
                assert!(drain_execution_events(&mut rx).is_empty());
            }
        }

        let events = drain_execution_events(&mut rx);

        let [ExecutionEvent::Order(OrderEventAny::Updated(updated))] = events.as_slice() else {
            panic!("expected exactly one imported update, was {events:?}");
        };

        assert_eq!(updated.client_order_id, cid);
        assert_eq!(updated.venue_order_id, Some(vid));
        assert_eq!(updated.quantity, Quantity::from("0.02"));
        assert_eq!(updated.price, Some(Price::from("1.10")));
        assert!(!state.contains_triggered(&cid));
        state.remove_order_tracking(cid);
        assert_eq!(state.order_context(cid), None);
        assert_eq!(state.order_venue_binding(cid), None);
        assert!(
            !state
                .lifecycle_bindings
                .lock()
                .client_by_parent
                .contains_key(&vid)
        );
    }

    #[rstest]
    #[case::regular(false)]
    #[case::spread(true)]
    fn test_imported_order_reduced_to_filled_quantity_closes(#[case] spread: bool) {
        let (instrument, mut payload) = imported_order_fixture(spread);
        let instrument_id = instrument.id();
        let cid = ClientOrderId::from("O-IMPORTED-CLOSE");
        let vid = VenueOrderId::from("7001");
        let (emitter, mut rx) = test_execution_emitter();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.03"))
            .price(Price::from("1.00"))
            .build();
        let state = WsDispatchState::default();
        state.register_external_order(OrderContext::from(&order), vid);
        order
            .apply(TestOrderEventStubs::submitted(&order, emitter.account_id()))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                emitter.account_id(),
                vid,
            ))
            .unwrap();
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("7002")),
            None,
            Some(Price::from("1.00")),
            Some(Quantity::from("0.01")),
            None,
            None,
            None,
            Some(emitter.account_id()),
        );
        order.apply(fill).unwrap();
        let instruments = AtomicMap::new();
        instruments.insert(instrument_id.symbol.inner(), instrument);
        let mut fees = FeeCache::new();
        let mut fills = FilledQtyCache::new();
        fills.record(Ustr::from("7001"), Quantity::from("0.01"), false);
        let mut snapshots = AHashMap::new();
        let msg = &mut payload["data"][0];
        msg[if spread { "sprdId" } else { "instId" }] =
            serde_json::json!(instrument_id.symbol.as_str());
        msg["ordId"] = serde_json::json!("7001");
        msg["clOrdId"] = serde_json::json!("");
        msg["ordType"] = serde_json::json!("limit");
        msg["state"] = serde_json::json!("partially_filled");
        msg["sz"] = serde_json::json!("0.03");
        msg["px"] = serde_json::json!("1.00");
        msg["accFillSz"] = serde_json::json!("0.01");
        msg["fillSz"] = serde_json::json!("0");
        msg["fillPx"] = serde_json::json!("1.00");
        msg["tradeId"] = serde_json::json!("");
        msg["fee"] = serde_json::json!("0");
        msg["uTime"] = serde_json::json!("1781827200123");

        for terminal in [false, true] {
            if terminal {
                let msg = &mut payload["data"][0];
                msg["state"] = serde_json::json!("filled");
                msg["sz"] = serde_json::json!("0.01");
                msg["fillSz"] = serde_json::json!("0");
                msg["tradeId"] = serde_json::json!("");
            }

            let message = if spread {
                OKXWsMessage::SpreadOrders(serde_json::from_value(payload["data"].clone()).unwrap())
            } else {
                OKXWsMessage::Orders(serde_json::from_value(payload["data"].clone()).unwrap())
            };

            dispatch_ws_message(
                message,
                &emitter,
                &state,
                emitter.account_id(),
                AccountType::Margin,
                &instruments,
                &mut fees,
                &mut fills,
                &mut snapshots,
                get_atomic_clock_realtime(),
            );
            let events = drain_execution_events(&mut rx);

            if terminal {
                let [
                    ExecutionEvent::Order(OrderEventAny::Updated(updated)),
                    ExecutionEvent::Report(CommonExecutionReport::Order(report)),
                ] = events.as_slice()
                else {
                    panic!("expected terminal amendment and status report, was {events:?}");
                };

                let expected = OrderUpdatedSpec::builder()
                    .trader_id(emitter.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(instrument_id)
                    .client_order_id(cid)
                    .quantity(Quantity::from("0.01"))
                    .event_id(updated.event_id)
                    .ts_event(UnixNanos::from(1_781_827_200_123_000_000))
                    .ts_init(updated.ts_init)
                    .reconciliation(true)
                    .venue_order_id(vid)
                    .account_id(emitter.account_id())
                    .price(Price::from("1.00"))
                    .build();
                assert_eq!(*updated, expected);
                assert_eq!(report.order_status, OrderStatus::Filled);
                assert_eq!(report.quantity, Quantity::from("0.01"));
                assert_eq!(report.filled_qty, Quantity::from("0.01"));
                order.apply(OrderEventAny::Updated(*updated)).unwrap();
            } else {
                let [ExecutionEvent::Report(CommonExecutionReport::Order(report))] =
                    events.as_slice()
                else {
                    panic!("expected unchanged partial status, was {events:?}");
                };

                assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
                assert_eq!(report.quantity, Quantity::from("0.03"));
                assert_eq!(report.filled_qty, Quantity::from("0.01"));
                assert_eq!(order.status(), OrderStatus::PartiallyFilled);
            }
        }

        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), Quantity::from("0.01"));
        assert_eq!(order.filled_qty(), Quantity::from("0.01"));
        assert_eq!(order.leaves_qty(), Quantity::from("0.00"));
        assert_eq!(order.price(), Some(Price::from("1.00")));
        assert_eq!(state.order_identity(cid), None);
        assert_eq!(state.order_venue_binding(cid), None);
        assert!(
            !state
                .lifecycle_bindings
                .lock()
                .client_by_parent
                .contains_key(&vid)
        );
    }

    fn imported_order_fixture(spread: bool) -> (InstrumentAny, serde_json::Value) {
        if spread {
            let definitions: serde_json::Value =
                serde_json::from_str(include_str!("../../test_data/http_get_spreads.json"))
                    .unwrap();
            let definition = serde_json::from_value(definitions["data"][1].clone()).unwrap();
            let instrument =
                parse_spread_instrument(&definition, None, None, UnixNanos::default()).unwrap();
            let payload = serde_json::from_str::<serde_json::Value>(include_str!(
                "../../test_data/ws_sprd_orders.json"
            ))
            .unwrap();
            (instrument, payload)
        } else {
            let instruments = test_algo_instruments();
            let instrument = instruments
                .load()
                .get(&Ustr::from("BTC-USDT-SWAP"))
                .unwrap()
                .clone();
            let payload = serde_json::from_str::<serde_json::Value>(include_str!(
                "../../test_data/ws_orders.json"
            ))
            .unwrap();
            (instrument, payload)
        }
    }

    #[rstest]
    #[case::single_fill(false, false, "last-trade")]
    #[case::partial_fill(true, false, "last-trade")]
    #[case::status_repeats_trade(true, true, "last-trade")]
    #[case::status_without_trade(true, true, "")]
    fn short_final_fill_dispatches_terminal_status(
        #[values(false, true)] tracked: bool,
        #[values(OKXTargetCurrency::BaseCcy, OKXTargetCurrency::QuoteCcy)]
        target: OKXTargetCurrency,
        #[case] partial_first: bool,
        #[case] status_only: bool,
        #[case] final_trade_id: &str,
    ) {
        let mut msg = load_regular_order_messages("ws_orders.json").remove(0);
        msg.inst_id = Ustr::from("BTC-USDC");
        msg.inst_type = OKXInstrumentType::Spot;
        msg.ord_type = OKXOrderType::Market;
        msg.side = OKXSide::Buy;
        msg.tgt_ccy = Some(target);
        msg.sz = match target {
            OKXTargetCurrency::BaseCcy => "0.00296487",
            OKXTargetCurrency::QuoteCcy => "296.487",
        }
        .to_string();

        msg.acc_fill_sz = Some("0.00296475".to_string());

        let last_qty = if partial_first {
            "0.00196475"
        } else {
            "0.00296475"
        };

        msg.trade_id = final_trade_id.to_string();
        msg.fill_sz = last_qty.to_string();
        msg.fill_px = "100000".to_string();
        msg.avg_px = "100000".to_string();
        msg.px.clear();
        msg.state = OKXOrderStatus::Filled;
        let client_order_id = ClientOrderId::new(msg.cl_ord_id.as_str());
        let instrument_id = InstrumentId::from("BTC-USDC.OKX");
        let instrument = CurrencyPair::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::from("BTC-USDC"))
            .base_currency(Currency::BTC())
            .quote_currency(Currency::USDC())
            .price_precision(2)
            .size_precision(8)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00000001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let instruments = AtomicMap::new();
        instruments.insert(msg.inst_id, InstrumentAny::CurrencyPair(instrument));
        let state = WsDispatchState::default();
        if tracked {
            state.order_identities.insert(
                client_order_id,
                OrderIdentity {
                    client_order_id,
                    strategy_id: StrategyId::from("STRATEGY-001"),
                    instrument_id,
                    order_side: OrderSide::Buy,
                    order_type: OrderType::Market,
                },
            );
        }

        let (emitter, mut receiver) = test_execution_emitter();
        let mut fee_cache = FeeCache::new();
        let mut filled_qty_cache = FilledQtyCache::new();
        let mut order_state_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();
        let conversions = usize::from(tracked) * usize::from(target == OKXTargetCurrency::QuoteCcy);
        let mut replay = Vec::new();

        if partial_first {
            let mut partial = msg.clone();
            partial.state = OKXOrderStatus::PartiallyFilled;
            if status_only {
                partial.fill_sz = "0.00296475".to_string();
                partial.trade_id = "last-trade".to_string();
                msg.fill_sz = "0".to_string();
            } else {
                partial.acc_fill_sz = Some("0.001".to_string());
                partial.fill_sz = "0.001".to_string();
                partial.trade_id = "prior-trade".to_string();
            }

            replay.push(partial.clone());

            dispatch_ws_message(
                OKXWsMessage::Orders(vec![partial]),
                &emitter,
                &state,
                emitter.account_id(),
                AccountType::Cash,
                &instruments,
                &mut fee_cache,
                &mut filled_qty_cache,
                &mut order_state_cache,
                clock,
            );
            let events = drain_execution_events(&mut receiver);
            assert_eq!(events.len(), 1 + usize::from(tracked) + conversions);
            assert!(!state.contains_terminal(&client_order_id));
        }

        dispatch_ws_message(
            OKXWsMessage::Orders(vec![msg.clone()]),
            &emitter,
            &state,
            emitter.account_id(),
            AccountType::Cash,
            &instruments,
            &mut fee_cache,
            &mut filled_qty_cache,
            &mut order_state_cache,
            clock,
        );

        let events = drain_execution_events(&mut receiver);
        let fill_index = usize::from(tracked && !partial_first) + conversions;
        assert_eq!(events.len(), fill_index + 1 + usize::from(!status_only));

        let updates: Vec<_> = events.iter().filter_map(updated_quantity).collect();
        assert_eq!(
            updates,
            vec![(Quantity::from("0.00296475"), false); conversions]
        );

        if !status_only {
            match &events[fill_index] {
                ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
                    assert!(tracked);
                    assert_eq!(fill.last_qty, Quantity::from(last_qty));
                }
                ExecutionEvent::Report(CommonExecutionReport::Fill(fill)) => {
                    assert!(!tracked);
                    assert_eq!(fill.last_qty, Quantity::from(last_qty));
                }
                ExecutionEvent::Report(CommonExecutionReport::OrderWithFills(_, fills)) => {
                    assert!(!tracked);
                    assert_eq!(fills.len(), 1);
                    assert_eq!(fills[0].last_qty, Quantity::from(last_qty));
                }
                other => panic!("Expected fill before terminal status, was {other:?}"),
            }
        }

        let Some(ExecutionEvent::Report(CommonExecutionReport::Order(report))) = events.last()
        else {
            panic!("Expected terminal order status report");
        };

        assert_eq!(report.client_order_id, Some(client_order_id));
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.quantity, Quantity::from("0.00296475"));
        assert_eq!(report.filled_qty, Quantity::from("0.00296475"));
        assert!(state.contains_terminal(&client_order_id));
        assert!(!state.order_identities.contains_key(&client_order_id));
        assert!(!state.contains_accepted(&client_order_id));
        assert!(!order_state_cache.contains_key(&client_order_id));

        replay.extend([msg.clone(), msg]);

        for message in [OKXWsMessage::Reconnected, OKXWsMessage::Orders(replay)] {
            dispatch_ws_message(
                message,
                &emitter,
                &state,
                emitter.account_id(),
                AccountType::Cash,
                &instruments,
                &mut fee_cache,
                &mut filled_qty_cache,
                &mut order_state_cache,
                clock,
            );
        }

        assert!(drain_execution_events(&mut receiver).is_empty());
    }

    fn updated_quantity(event: &ExecutionEvent) -> Option<(Quantity, bool)> {
        match event {
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
                Some((updated.quantity, updated.is_quote_quantity))
            }
            _ => None,
        }
    }

    #[rstest]
    #[case::margin(AccountType::Margin)]
    #[case::cash(AccountType::Cash)]
    fn account_updates_report_the_configured_account_type(#[case] account_type: AccountType) {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test_data")
            .join("http_get_account_balance.json");
        let content = std::fs::read_to_string(path).unwrap();
        let payload: serde_json::Value = serde_json::from_str(&content).unwrap();
        let instruments = AtomicMap::new();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_ws_message(
            OKXWsMessage::Account(payload["data"].clone()),
            &emitter,
            &WsDispatchState::default(),
            AccountId::from("OKX-001"),
            account_type,
            &instruments,
            &mut FeeCache::new(),
            &mut FilledQtyCache::new(),
            &mut AHashMap::new(),
            get_atomic_clock_realtime(),
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 1);

        let ExecutionEvent::Account(state) = &events[0] else {
            panic!("expected an account state event");
        };

        assert_eq!(state.account_type, account_type);
        assert_eq!(state.account_id, AccountId::from("OKX-001"));
    }

    #[rstest]
    fn tracked_algo_live_and_pause_emit_one_parent_acceptance() {
        let mut messages = load_algo_order_messages("ws_orders_algo.json");
        let live = messages.remove(0);
        let mut pause = live.clone();
        pause.state = OKXAlgoOrderStatus::Pause;
        pause.u_time += 1;
        let client_order_id = ClientOrderId::new(live.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        let mut context = test_algo_context(client_order_id);
        context.identity.order_type = OrderType::StopMarket;
        context.price = None;
        state.track_order_context(context);
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![live, pause]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 1);

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) => {
                assert_eq!(accepted.client_order_id, client_order_id);
                assert_eq!(
                    accepted.venue_order_id,
                    VenueOrderId::new("706620792746729472")
                );
            }
            other => panic!("Expected tracked algo acceptance, was {other:?}"),
        }
    }

    #[rstest]
    #[case::after_acceptance(false)]
    #[case::first_acceptance(true)]
    fn tracked_algo_amend_emits_updated_terms_once(#[case] first_acceptance: bool) {
        let live = load_algo_order_messages("ws_orders_algo.json").remove(1);
        let client_order_id = ClientOrderId::new(live.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        let mut context = test_algo_context(client_order_id);
        context.identity.order_side = OrderSide::Buy;
        context.quantity = Quantity::from("0.02");
        context.price = Some(Price::from("106000.00"));
        context.trigger_price = Some(Price::from("105000.00"));
        context.trigger_type = Some(TriggerType::MarkPrice);
        state.track_order_context(context);
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        if !first_acceptance {
            dispatch_test_message(
                OKXWsMessage::AlgoOrders(vec![live.clone()]),
                &emitter,
                &state,
                &instruments,
            );
            let events = drain_execution_events(&mut receiver);
            assert_eq!(events.len(), 1);
            assert!(matches!(
                &events[0],
                ExecutionEvent::Order(OrderEventAny::Accepted(_))
            ));
        }

        let mut amended = live.clone();
        amended.sz = "0.03".into();
        amended.trigger_px = "104000".into();
        amended.ord_px = "103000".into();
        amended.u_time += 2;
        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![amended.clone(), amended, live]),
            &emitter,
            &state,
            &instruments,
        );
        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), if first_acceptance { 2 } else { 1 });

        if first_acceptance {
            assert!(matches!(
                &events[0],
                ExecutionEvent::Order(OrderEventAny::Accepted(_))
            ));
        }

        let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = events.last().unwrap() else {
            panic!("expected OrderUpdated");
        };

        assert_eq!(updated.client_order_id, client_order_id);
        assert_eq!(
            updated.venue_order_id,
            Some(VenueOrderId::from("706620792746729473"))
        );
        assert_eq!(updated.instrument_id, context.identity.instrument_id);
        assert_eq!(updated.strategy_id, context.identity.strategy_id);
        assert_eq!(updated.account_id, Some(AccountId::from("OKX-001")));
        assert_eq!(updated.quantity, Quantity::from("0.03"));
        assert_eq!(updated.price, Some(Price::from("103000.00")));
        assert_eq!(updated.trigger_price, Some(Price::from("104000.00")));
        let final_context = state.order_context(client_order_id).unwrap();
        assert_eq!(final_context.quantity, updated.quantity);
        assert_eq!(final_context.price, updated.price);
        assert_eq!(final_context.trigger_price, updated.trigger_price);
        assert_eq!(final_context.trigger_type, Some(TriggerType::MarkPrice));
    }

    #[rstest]
    fn tracked_algo_trailing_acceptance_does_not_emit_update() {
        let message = load_algo_order_messages("ws_orders_algo_states.json").remove(2);
        let client_order_id = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        let mut context = test_algo_context(client_order_id);
        context.identity.order_type = OrderType::TrailingStopMarket;
        context.price = None;
        state.track_order_context(context);
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 1);

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = &events[0] else {
            panic!("expected OrderAccepted");
        };

        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(
            accepted.venue_order_id,
            VenueOrderId::from("706620792746729482")
        );
        assert_eq!(
            state.order_context(client_order_id).unwrap().trigger_price,
            None
        );
    }

    #[rstest]
    #[case::live(OKXAlgoOrderStatus::Live)]
    #[case::canceled(OKXAlgoOrderStatus::Canceled)]
    #[case::failed(OKXAlgoOrderStatus::OrderFailed)]
    fn tracked_algo_malformed_terms_preserve_lifecycle(#[case] status: OKXAlgoOrderStatus) {
        let mut message = load_algo_order_messages("ws_orders_algo.json").remove(1);
        let client_order_id = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        let context = test_algo_context(client_order_id);
        state.track_order_context(context);
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();
        message.state = status;
        message.trigger_px = "invalid".into();
        message.fail_code = "51008".into();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(
            events.len(),
            if status == OKXAlgoOrderStatus::Canceled {
                2
            } else {
                1
            }
        );

        match status {
            OKXAlgoOrderStatus::Live => {
                assert!(
                    matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Accepted(event))
                    if event.client_order_id == client_order_id
                        && event.venue_order_id == VenueOrderId::from("706620792746729473"))
                );
                let retained = state.order_context(client_order_id).unwrap();
                assert_eq!(retained.quantity, context.quantity);
                assert_eq!(retained.price, context.price);
                assert_eq!(retained.trigger_price, context.trigger_price);
                assert_eq!(retained.trigger_type, context.trigger_type);
                assert!(!state.contains_terminal(&client_order_id));
            }
            OKXAlgoOrderStatus::Canceled => {
                assert!(matches!(
                    &events[0],
                    ExecutionEvent::Order(OrderEventAny::Accepted(_))
                ));
                assert!(
                    matches!(&events[1], ExecutionEvent::Order(OrderEventAny::Canceled(event))
                    if event.client_order_id == client_order_id
                        && event.venue_order_id == Some(VenueOrderId::from("706620792746729473")))
                );
                assert!(state.contains_terminal(&client_order_id));
                assert!(state.order_context(client_order_id).is_none());
            }
            OKXAlgoOrderStatus::OrderFailed => {
                assert!(
                    matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Rejected(event))
                    if event.client_order_id == client_order_id
                        && event.reason == Ustr::from("OKX error 51008"))
                );
                assert!(state.contains_terminal(&client_order_id));
                assert!(state.order_context(client_order_id).is_none());
            }
            _ => unreachable!(),
        }
    }

    #[rstest]
    fn algo_update_routes_are_explicit_for_external_tracked_and_suppressed() {
        let mut message = load_algo_order_messages("ws_orders_algo.json").remove(0);
        let client_order_id = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();

        assert_eq!(
            route_algo_order_message(&message, &state),
            ExecutionUpdateRoute::External
        );

        let context = test_algo_context(client_order_id);
        state.track_order_context(context);
        assert_eq!(
            route_algo_order_message(&message, &state),
            ExecutionUpdateRoute::Tracked(client_order_id, context)
        );

        message.state = OKXAlgoOrderStatus::Unknown;
        assert_eq!(
            route_algo_order_message(&message, &state),
            ExecutionUpdateRoute::Suppressed
        );
    }

    #[rstest]
    #[case::client_id(true)]
    #[case::venue_id(false)]
    fn imported_limit_context_does_not_route_as_algo(#[case] with_client_id: bool) {
        let mut message = load_algo_order_messages("ws_orders_algo.json").remove(0);
        let cid = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let vid = VenueOrderId::new(message.algo_id.as_str());
        let mut context = test_algo_context(cid);
        context.identity.order_type = OrderType::Limit;
        context.trigger_price = None;
        context.trigger_type = None;
        let state = WsDispatchState::default();
        state.register_external_order(context, vid);

        if !with_client_id {
            message.algo_cl_ord_id.clear();
            message.cl_ord_id.clear();
        }

        let route = route_algo_order_message(&message, &state);

        assert_eq!(route, ExecutionUpdateRoute::Suppressed);
        assert_eq!(state.order_context(cid), Some(context));
        assert_eq!(state.order_venue_binding(cid), Some((vid, false)));
        assert!(!state.contains_triggered(&cid));
    }

    #[rstest]
    #[case::limit(OrderType::Limit, false)]
    #[case::conditional(OrderType::StopLimit, true)]
    fn linked_child_waits_only_for_conditional_context(
        #[case] order_type: OrderType,
        #[case] held: bool,
    ) {
        let child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
        let parent = VenueOrderId::from("7002");
        let cid = ClientOrderId::from("O-PENDING-BINDING");
        let mut context = test_algo_context(cid);
        context.identity.order_type = order_type;
        if order_type == OrderType::Limit {
            context.trigger_price = None;
            context.trigger_type = None;
        }

        let state = WsDispatchState::default();
        state.track_order_context(context);

        let resolution = state.resolve_or_hold_linked_child(
            parent,
            context.identity.instrument_id,
            &child,
            true,
        );

        assert_eq!(
            resolution,
            if held {
                LinkedChildResolution::Held
            } else {
                LinkedChildResolution::External
            },
        );
        assert_eq!(
            state.pending_linked_children.lock().len(),
            usize::from(held)
        );
        assert_eq!(state.order_context(cid), Some(context));
        assert_eq!(state.order_venue_binding(cid), None);
    }

    #[rstest]
    fn rest_parent_binding_routes_linked_child_before_parent_stream_update() {
        let mut child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
        let client_order_id = ClientOrderId::new("STOP003BTCUSDT20250120");
        let parent_venue_order_id = VenueOrderId::new("706620792746729474");
        let child_venue_order_id = VenueOrderId::new(child.ord_id);
        child.algo_cl_ord_id = None;
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        state.bind_order(client_order_id, parent_venue_order_id);
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::Orders(vec![child.clone()]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 4);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted))
                if accepted.client_order_id == client_order_id
                    && accepted.venue_order_id == parent_venue_order_id
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Updated(updated))
                if updated.client_order_id == client_order_id
                    && updated.venue_order_id == Some(child_venue_order_id)
        ));
        assert!(matches!(
            &events[2],
            ExecutionEvent::Order(OrderEventAny::Triggered(triggered))
                if triggered.client_order_id == client_order_id
                    && triggered.venue_order_id == Some(child_venue_order_id)
        ));
        assert!(matches!(
            &events[3],
            ExecutionEvent::Order(OrderEventAny::Filled(filled))
                if filled.client_order_id == client_order_id
                    && filled.venue_order_id == child_venue_order_id
        ));

        dispatch_test_message(
            OKXWsMessage::Orders(vec![child]),
            &emitter,
            &state,
            &instruments,
        );
        assert!(drain_execution_events(&mut receiver).is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn pre_binding_child_is_held_until_parent_binding() {
        let child = load_regular_order_messages("ws_orders_trigger.json").remove(0);

        let parent_venue_order_id = VenueOrderId::new(
            child
                .linked_algo_ord
                .as_ref()
                .expect("Expected linked algo order")
                .algo_id
                .as_str(),
        );

        let client_order_id = ClientOrderId::new("STOP003BTCUSDT20250120");
        let child_venue_order_id = VenueOrderId::new(child.ord_id);
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::Orders(vec![child.clone()]),
            &emitter,
            &state,
            &instruments,
        );
        assert!(drain_execution_events(&mut receiver).is_empty());

        state.bind_order(client_order_id, parent_venue_order_id);
        tokio::time::timeout(
            Duration::from_millis(100),
            state.wait_for_linked_child_route(),
        )
        .await
        .expect("Expected parent binding to wake the private dispatch loop");
        dispatch_test_message(
            OKXWsMessage::Orders(Vec::new()),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 4);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted))
                if accepted.client_order_id == client_order_id
                    && accepted.venue_order_id == parent_venue_order_id
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Updated(updated))
                if updated.client_order_id == client_order_id
                    && updated.venue_order_id == Some(child_venue_order_id)
        ));
        assert!(matches!(
            &events[2],
            ExecutionEvent::Order(OrderEventAny::Triggered(triggered))
                if triggered.client_order_id == client_order_id
                    && triggered.venue_order_id == Some(child_venue_order_id)
        ));
        assert!(matches!(
            &events[3],
            ExecutionEvent::Order(OrderEventAny::Filled(filled))
                if filled.client_order_id == client_order_id
                    && filled.venue_order_id == child_venue_order_id
        ));

        dispatch_test_message(OKXWsMessage::Reconnected, &emitter, &state, &instruments);
        dispatch_test_message(
            OKXWsMessage::Orders(vec![child]),
            &emitter,
            &state,
            &instruments,
        );
        assert!(drain_execution_events(&mut receiver).is_empty());
    }

    #[rstest]
    fn held_child_becomes_external_when_candidate_binds_another_parent() {
        let child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
        let client_order_id = ClientOrderId::new("STOP003BTCUSDT20250120");
        let child_venue_order_id = VenueOrderId::new(child.ord_id);
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::Orders(vec![child]),
            &emitter,
            &state,
            &instruments,
        );
        assert!(drain_execution_events(&mut receiver).is_empty());

        let authoritative_parent = VenueOrderId::new("706620792746729475");
        state.bind_order(client_order_id, authoritative_parent);
        dispatch_test_message(
            OKXWsMessage::Orders(Vec::new()),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Report(CommonExecutionReport::OrderWithFills(order, fills))
                if order.client_order_id
                    == Some(ClientOrderId::new("706620792746729474_0"))
                    && order.venue_order_id == child_venue_order_id
                    && order.order_status == OrderStatus::Filled
                    && fills.len() == 1
                    && fills[0].client_order_id
                        == Some(ClientOrderId::new("706620792746729474_0"))
                    && fills[0].venue_order_id == child_venue_order_id
        ));
        assert_eq!(
            state.order_venue_binding(client_order_id),
            Some((authoritative_parent, false))
        );
    }

    #[rstest]
    fn ambiguous_algo_submit_ack_holds_child_until_private_evidence() {
        let mut child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
        let client_order_id = ClientOrderId::from("STOP003BTCUSDT20250120");
        let context = test_algo_context(client_order_id);
        let state = WsDispatchState::default();
        state.track_order_context(context);
        state.algo_order_states.insert(
            client_order_id,
            AlgoOrderState {
                order_type: OKXAlgoOrderType::Trigger,
                ts_last: UnixNanos::default(),
                advance_ord_type: None,
                submit_ack_ambiguous: false,
            },
        );

        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::Orders(vec![child.clone()]),
            &emitter,
            &state,
            &instruments,
        );
        assert!(drain_execution_events(&mut receiver).is_empty());
        assert_eq!(state.pending_linked_children.lock().len(), 1);

        state.mark_algo_submit_ack_ambiguous(client_order_id);
        dispatch_test_message(
            OKXWsMessage::Orders(Vec::new()),
            &emitter,
            &state,
            &instruments,
        );

        let parent_venue_order_id = VenueOrderId::from("706620792746729474");
        assert_eq!(
            state.reserve_algo_parent_lookups(1),
            AHashSet::from_iter([parent_venue_order_id]),
        );
        assert_eq!(state.pending_linked_children.lock().len(), 1);
        assert_eq!(state.order_context(client_order_id), Some(context));
        assert_eq!(state.order_venue_binding(client_order_id), None);
        assert!(drain_execution_events(&mut receiver).is_empty());

        let child_venue_order_id = VenueOrderId::from(child.ord_id.as_str());
        child.algo_cl_ord_id = Some(client_order_id.to_string());
        dispatch_test_message(
            OKXWsMessage::Orders(vec![child]),
            &emitter,
            &state,
            &instruments,
        );

        dispatch_test_message(
            OKXWsMessage::Orders(Vec::new()),
            &emitter,
            &state,
            &instruments,
        );
        assert!(state.pending_linked_children.lock().is_empty());

        let events = drain_execution_events(&mut receiver);
        assert!(
            matches!(
                events.as_slice(),
                [ExecutionEvent::Order(OrderEventAny::Accepted(accepted)),
                    ExecutionEvent::Order(OrderEventAny::Updated(updated)),
                    ExecutionEvent::Order(OrderEventAny::Triggered(triggered)),
                    ExecutionEvent::Order(OrderEventAny::Filled(filled))]
                    if accepted.client_order_id == client_order_id
                        && accepted.venue_order_id == parent_venue_order_id
                        && updated.client_order_id == client_order_id
                        && updated.venue_order_id == Some(child_venue_order_id)
                        && triggered.client_order_id == client_order_id
                        && triggered.venue_order_id == Some(child_venue_order_id)
                        && filled.client_order_id == client_order_id
                        && filled.venue_order_id == child_venue_order_id
            ),
            "{events:?}"
        );
    }

    #[rstest]
    #[case::active(false)]
    #[case::terminal(true)]
    fn algo_submit_ack_does_not_replace_another_orders_binding(#[case] terminal: bool) {
        let state = WsDispatchState::default();
        let owner = ClientOrderId::from("OSTOP1");
        let client_order_id = ClientOrderId::from("OSTOP2");
        let venue_order_id = VenueOrderId::from("1234");
        state.bind_order(owner, venue_order_id);
        if terminal {
            state.lifecycle_bindings.lock().finish(
                owner,
                OrderVenueBinding {
                    parent: venue_order_id,
                    chase: None,
                    child: None,
                },
            );

            state.insert_terminal(owner);
        }

        state.bind_algo_submit(owner, venue_order_id);
        state.bind_algo_submit(client_order_id, venue_order_id);

        assert_eq!(state.order_venue_binding(client_order_id), None);
        assert_eq!(
            state.order_venue_binding(owner),
            (!terminal).then_some((venue_order_id, false)),
        );
        assert_eq!(
            state
                .lifecycle_bindings
                .lock()
                .client_order_id(&venue_order_id),
            Some(owner)
        );
    }

    #[rstest]
    #[case::algo_stream(false)]
    #[case::orders_stream(true)]
    fn algo_submit_ack_cannot_be_recovered_with_another_orders_parent(#[case] linked_child: bool) {
        let mut parent = load_algo_order_messages("ws_orders_algo.json").remove(2);
        let owner = ClientOrderId::from("OSTOP1");
        let client_order_id = ClientOrderId::from("OSTOP2");
        let parent_id = VenueOrderId::from(parent.algo_id.as_str());
        let context = test_algo_context(client_order_id);
        let state = WsDispatchState::default();
        state.track_order_context(context);
        state.bind_order(owner, parent_id);
        state.algo_order_states.insert(
            client_order_id,
            AlgoOrderState {
                order_type: OKXAlgoOrderType::Trigger,
                ts_last: UnixNanos::default(),
                advance_ord_type: None,
                submit_ack_ambiguous: false,
            },
        );

        state.mark_algo_submit_ack_ambiguous(client_order_id);
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        let update = if linked_child {
            let mut child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
            child.algo_cl_ord_id = Some(client_order_id.to_string());
            OKXWsMessage::Orders(vec![child])
        } else {
            parent.algo_cl_ord_id = client_order_id.to_string();
            OKXWsMessage::AlgoOrders(vec![parent])
        };

        dispatch_test_message(update, &emitter, &state, &instruments);

        assert!(drain_execution_events(&mut receiver).is_empty());
        assert_eq!(state.order_context(client_order_id), Some(context));
        assert_eq!(state.order_venue_binding(client_order_id), None);
        assert_eq!(
            state.lifecycle_bindings.lock().client_order_id(&parent_id),
            Some(owner)
        );
    }

    #[rstest]
    #[case::instrument("ETH-USDT-SWAP.OKX", OrderSide::Sell)]
    #[case::side("BTC-USDT-SWAP.OKX", OrderSide::Buy)]
    fn algo_submit_ack_cannot_be_recovered_with_inconsistent_private_terms(
        #[case] instrument_id: &str,
        #[case] side: OrderSide,
        #[values(false, true)] linked_child: bool,
    ) {
        let parent = load_algo_order_messages("ws_orders_algo.json").remove(2);
        let client_order_id = ClientOrderId::from(parent.algo_cl_ord_id.as_str());
        let mut context = test_algo_context(client_order_id);
        context.identity.instrument_id = InstrumentId::from(instrument_id);
        context.identity.order_side = side;
        let state = WsDispatchState::default();
        state.track_order_context(context);
        state.algo_order_states.insert(
            client_order_id,
            AlgoOrderState {
                order_type: OKXAlgoOrderType::Trigger,
                ts_last: UnixNanos::default(),
                advance_ord_type: None,
                submit_ack_ambiguous: true,
            },
        );

        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        let update = if linked_child {
            let mut child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
            child.algo_cl_ord_id = Some(client_order_id.to_string());
            OKXWsMessage::Orders(vec![child])
        } else {
            OKXWsMessage::AlgoOrders(vec![parent])
        };

        dispatch_test_message(update, &emitter, &state, &instruments);

        assert!(drain_execution_events(&mut receiver).is_empty());
        assert_eq!(state.order_context(client_order_id), Some(context));
        assert_eq!(state.order_venue_binding(client_order_id), None);
    }

    #[rstest]
    fn recovered_algo_submit_ack_does_not_hold_an_expired_chase_child() {
        let mut child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
        child.source = Some(CHASE_ORDER_SOURCE.into());
        let parent_id = linked_algo_parent(&child).unwrap();
        let client_order_id = ClientOrderId::from("OSTOP1");
        let state = WsDispatchState::default();
        let mut context = test_algo_context(client_order_id);
        context.identity.order_type = OrderType::StopMarket;
        context.price = None;
        state.track_order_context(context);
        state.algo_order_states.insert(
            client_order_id,
            AlgoOrderState {
                order_type: OKXAlgoOrderType::Trigger,
                ts_last: UnixNanos::default(),
                advance_ord_type: Some(OKXAdvanceOrderType::Chase),
                submit_ack_ambiguous: false,
            },
        );

        state.lifecycle_bindings.lock().algo_parent_lookups.insert(
            parent_id,
            Some(RecoveredAlgoParent {
                client_order_id,
                ownership: AlgoChildOwnership::Tracked,
                inst_id: child.inst_id,
                side: child.side,
                children: vec!["7001".into()],
            }),
        );

        state
            .pending_linked_children
            .lock()
            .push_back(PendingLinkedChild {
                parent_venue_order_id: parent_id,
                candidate_client_order_ids: vec![client_order_id],
                message: child.clone(),
                chase_deadline: Some(Instant::now()),
            });

        let drained = state.take_routable_linked_children();

        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].ord_id, child.ord_id);
        assert!(state.pending_linked_children.lock().is_empty());
    }

    #[rstest]
    fn recovered_algo_submit_ack_discards_a_contradictory_held_sibling() {
        let child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
        let parent_id = linked_algo_parent(&child).unwrap();
        let owner = ClientOrderId::from("OSTOP1");
        let state = WsDispatchState::default();
        state.bind_algo_submit(owner, parent_id);
        state.lifecycle_bindings.lock().algo_parent_lookups.insert(
            parent_id,
            Some(RecoveredAlgoParent {
                client_order_id: owner,
                ownership: AlgoChildOwnership::Tracked,
                inst_id: child.inst_id,
                side: child.side,
                children: vec!["7001".into()],
            }),
        );

        state
            .pending_linked_children
            .lock()
            .push_back(PendingLinkedChild {
                parent_venue_order_id: parent_id,
                candidate_client_order_ids: vec![owner],
                message: child,
                chase_deadline: None,
            });

        assert!(state.take_routable_linked_children().is_empty());
        assert!(state.pending_linked_children.lock().is_empty());
    }

    #[rstest]
    #[case::algo(false)]
    #[case::imported(true)]
    fn active_order_bindings_are_not_evicted_with_replay_state(#[case] imported: bool) {
        let state = WsDispatchState::default();
        let first_client_order_id = ClientOrderId::new("STOP-ACTIVE-00000");
        let first_venue_order_id = VenueOrderId::new("700000000000000000");

        for index in 0..=DEDUP_CAPACITY {
            let client_order_id = ClientOrderId::new(format!("STOP-ACTIVE-{index:05}").as_str());

            let venue_order_id = VenueOrderId::new(
                format!("{}", 700_000_000_000_000_000_u64 + index as u64).as_str(),
            );

            if imported {
                let mut context = test_algo_context(client_order_id);
                context.identity.order_type = OrderType::Limit;
                context.trigger_price = None;
                context.trigger_type = None;
                state.register_external_order(context, venue_order_id);
            } else {
                state.bind_order(client_order_id, venue_order_id);
            }
        }

        assert_eq!(
            state.order_venue_binding(first_client_order_id),
            Some((first_venue_order_id, false))
        );
        assert_eq!(
            state
                .lifecycle_bindings
                .lock()
                .client_by_parent
                .get(&first_venue_order_id)
                .copied(),
            Some(first_client_order_id),
        );
    }

    #[rstest]
    fn ambiguous_submit_failure_preserves_only_bound_context() {
        let client_order_id = ClientOrderId::new("STOP-AMBIGUOUS-001");
        let error = OKXHttpError::OperationTimeout { timeout_ms: 1 };
        let unbound_state = WsDispatchState::default();
        unbound_state.track_order_context(test_algo_context(client_order_id));

        unbound_state.resolve_algo_submit_failure(client_order_id, &error);
        assert_eq!(unbound_state.order_identity(client_order_id), None);

        let bound_state = WsDispatchState::default();
        let context = test_algo_context(client_order_id);
        let parent_venue_order_id = VenueOrderId::new("706620792746729476");
        bound_state.track_order_context(context);
        bound_state.bind_order(client_order_id, parent_venue_order_id);

        bound_state.resolve_algo_submit_failure(client_order_id, &error);
        assert_eq!(
            bound_state.order_identity(client_order_id),
            Some(context.identity)
        );
        assert_eq!(
            bound_state.order_venue_binding(client_order_id),
            Some((parent_venue_order_id, false))
        );
    }

    #[rstest]
    #[case::effective(0, false)]
    #[case::effective_order_id_list(0, true)]
    #[case::partially_effective(1, false)]
    #[case::order_placed(2, false)]
    fn tracked_algo_trigger_states_bind_child_before_trigger(
        #[case] index: usize,
        #[case] use_order_id_list: bool,
    ) {
        let mut messages = if index == 2 {
            load_algo_order_messages("ws_orders_algo.json")
        } else {
            load_algo_order_messages("ws_orders_algo_states.json")
        };

        let mut message = if index == 2 {
            messages.remove(2)
        } else {
            messages.remove(index)
        };

        let client_order_id = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let child_venue_order_id = VenueOrderId::new(message.ord_id.as_str());
        if use_order_id_list {
            message.ord_id_list = vec![message.ord_id.clone()];
            message.ord_id.clear();
        }

        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Updated(updated))
                if updated.venue_order_id == Some(child_venue_order_id)
        ));
        assert!(matches!(
            &events[2],
            ExecutionEvent::Order(OrderEventAny::Triggered(triggered))
                if triggered.venue_order_id == Some(child_venue_order_id)
        ));
        assert_eq!(
            state.order_venue_binding(client_order_id),
            Some((child_venue_order_id, true))
        );
    }

    #[rstest]
    fn tracked_algo_transition_uses_venue_actual_quantity() {
        let mut message = load_algo_order_messages("ws_orders_algo_states.json").remove(0);
        message.sz.clear();
        message.close_fraction = "1".to_string();
        message.actual_sz = "0.025".to_string();
        let client_order_id = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Updated(updated))
                if updated.quantity == Quantity::from("0.025")
                    && updated.price.is_none()
        ));
        assert_eq!(
            state
                .order_contexts
                .get(&client_order_id)
                .map(|context| context.quantity),
            Some(Quantity::from("0.025"))
        );
    }

    #[rstest]
    fn regular_child_refreshes_parent_transition_terms() {
        let mut parent = load_algo_order_messages("ws_orders_algo_states.json").remove(0);
        parent.ord_px = "94950".to_string();
        let parent_replay = parent.clone();
        let client_order_id = ClientOrderId::new(parent.algo_cl_ord_id.as_str());
        let parent_venue_order_id = parent.algo_id.clone();
        let child_venue_order_id = parent.ord_id.clone();
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![parent]),
            &emitter,
            &state,
            &instruments,
        );
        assert_eq!(drain_execution_events(&mut receiver).len(), 3);

        let mut child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
        child.algo_id = Some(parent_venue_order_id.clone());
        child.algo_cl_ord_id = None;
        child.linked_algo_ord = Some(crate::websocket::messages::OKXLinkedAlgoOrd {
            algo_id: parent_venue_order_id,
        });

        child.ord_id = Ustr::from(child_venue_order_id.as_str());
        child.ord_type = OKXOrderType::Limit;
        child.state = OKXOrderStatus::Live;
        child.sz = "0.025".to_string();
        child.px = "94950".to_string();
        child.acc_fill_sz = Some("0".to_string());
        child.fill_sz.clear();
        child.fill_px.clear();
        child.trade_id.clear();

        dispatch_test_message(
            OKXWsMessage::Orders(vec![child]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Updated(updated))
                if updated.quantity == Quantity::from("0.025")
                    && updated.price == Some(Price::from("94950"))
        ));
        assert_eq!(
            state
                .order_contexts
                .get(&client_order_id)
                .map(|context| (context.quantity, context.price)),
            Some((Quantity::from("0.025"), Some(Price::from("94950"))))
        );

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![parent_replay]),
            &emitter,
            &state,
            &instruments,
        );
        assert!(drain_execution_events(&mut receiver).is_empty());
        assert_eq!(
            state
                .order_contexts
                .get(&client_order_id)
                .map(|context| context.quantity),
            Some(Quantity::from("0.025"))
        );
    }

    #[rstest]
    fn tracked_algo_holds_trigger_until_linked_child_arrives() {
        let mut parent = load_algo_order_messages("ws_orders_algo_states.json").remove(0);
        parent.algo_id = "706620792746729474".to_string();
        parent.algo_cl_ord_id = "STOP003BTCUSDT20250120".to_string();
        parent.ord_id.clear();
        parent.ord_id_list.clear();
        let client_order_id = ClientOrderId::new(parent.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![parent]),
            &emitter,
            &state,
            &instruments,
        );

        let parent_events = drain_execution_events(&mut receiver);
        assert_eq!(parent_events.len(), 1);
        assert!(matches!(
            &parent_events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert!(!state.contains_triggered(&client_order_id));

        let child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
        assert!(child.algo_cl_ord_id.is_none());
        assert_eq!(child.cl_ord_id, "706620792746729474_0");
        assert_eq!(
            child
                .linked_algo_ord
                .as_ref()
                .map(|linked| linked.algo_id.as_str()),
            Some("706620792746729474")
        );
        dispatch_test_message(
            OKXWsMessage::Orders(vec![child]),
            &emitter,
            &state,
            &instruments,
        );

        let child_events = drain_execution_events(&mut receiver);
        assert_eq!(child_events.len(), 3);
        assert!(matches!(
            &child_events[0],
            ExecutionEvent::Order(OrderEventAny::Updated(_))
        ));
        assert!(matches!(
            &child_events[1],
            ExecutionEvent::Order(OrderEventAny::Triggered(_))
        ));

        match &child_events[2] {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
                assert_eq!(filled.client_order_id, client_order_id);
                assert_eq!(
                    filled.venue_order_id,
                    VenueOrderId::new("706620792746729999")
                );
                assert_eq!(filled.trade_id, TradeId::new("1518905530"));
            }
            other => panic!("Expected tracked child fill, was {other:?}"),
        }

        assert!(state.contains_terminal(&client_order_id));
    }

    #[rstest]
    fn tracked_algo_child_cancellation_routes_late_fill_report() {
        let parent = load_algo_order_messages("ws_orders_algo_states.json").remove(0);
        let client_order_id = ClientOrderId::new(parent.algo_cl_ord_id.as_str());
        let parent_venue_order_id = parent.algo_id.clone();
        let child_venue_order_id = parent.ord_id.clone();
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![parent]),
            &emitter,
            &state,
            &instruments,
        );
        assert_eq!(drain_execution_events(&mut receiver).len(), 3);

        let mut child = load_regular_order_messages("ws_orders_trigger.json").remove(0);
        child.algo_id = Some(parent_venue_order_id.clone());
        child.linked_algo_ord = Some(crate::websocket::messages::OKXLinkedAlgoOrd {
            algo_id: parent_venue_order_id,
        });

        child.ord_id = Ustr::from(child_venue_order_id.as_str());
        let mut canceled = child.clone();
        canceled.state = OKXOrderStatus::Canceled;
        canceled.acc_fill_sz = Some("0".to_string());
        canceled.fill_sz.clear();
        canceled.fill_px.clear();
        canceled.trade_id.clear();
        dispatch_test_message(
            OKXWsMessage::Orders(vec![canceled]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled))
                if canceled.client_order_id == client_order_id
                    && canceled.venue_order_id
                        == Some(VenueOrderId::new(child_venue_order_id.as_str()))
        ));
        assert!(state.contains_terminal(&client_order_id));

        dispatch_test_message(
            OKXWsMessage::Orders(vec![child.clone()]),
            &emitter,
            &state,
            &instruments,
        );
        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Report(CommonExecutionReport::Fill(report))
                if report.client_order_id == Some(client_order_id)
                    && report.venue_order_id
                        == VenueOrderId::new(child_venue_order_id.as_str())
                    && report.trade_id == TradeId::new("1518905530")
        ));

        dispatch_test_message(
            OKXWsMessage::Orders(vec![child]),
            &emitter,
            &state,
            &instruments,
        );
        assert!(drain_execution_events(&mut receiver).is_empty());
    }

    #[rstest]
    fn reconnect_replay_and_stale_parent_acceptance_are_suppressed() {
        let message = load_algo_order_messages("ws_orders_algo_states.json").remove(0);
        let client_order_id = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message.clone()]),
            &emitter,
            &state,
            &instruments,
        );
        assert_eq!(drain_execution_events(&mut receiver).len(), 3);

        let mut stale_live = message.clone();
        stale_live.state = OKXAlgoOrderStatus::Live;
        stale_live.ord_id.clear();
        dispatch_test_message(OKXWsMessage::Reconnected, &emitter, &state, &instruments);
        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message, stale_live]),
            &emitter,
            &state,
            &instruments,
        );

        assert!(drain_execution_events(&mut receiver).is_empty());
        assert_eq!(
            state
                .order_venue_binding(client_order_id)
                .map(|(venue_order_id, _)| venue_order_id),
            Some(VenueOrderId::new("706620792746730010"))
        );
    }

    #[rstest]
    #[case::filled("ws_orders_algo.json", 4, 3)]
    #[case::partially_failed("ws_orders_algo_states.json", 4, 1)]
    fn tracked_algo_aggregate_state_never_enters_reconciliation(
        #[case] fixture: &str,
        #[case] index: usize,
        #[case] expected_order_events: usize,
    ) {
        let message = load_algo_order_messages(fixture).remove(index);
        let client_order_id = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), expected_order_events);
        assert!(
            events
                .iter()
                .all(|event| matches!(event, ExecutionEvent::Order(_)))
        );
        assert!(state.order_contexts.contains_key(&client_order_id));
        assert!(!state.contains_terminal(&client_order_id));
    }

    #[rstest]
    fn tracked_algo_cancel_is_terminal_and_stale_live_is_suppressed() {
        let mut message = load_algo_order_messages("ws_orders_algo.json").remove(3);
        let client_order_id = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message.clone()]),
            &emitter,
            &state,
            &instruments,
        );
        message.state = OKXAlgoOrderStatus::Live;
        message.algo_cl_ord_id.clear();
        message.cl_ord_id.clear();
        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled))
                if canceled.client_order_id == client_order_id
        ));
        assert!(state.contains_terminal(&client_order_id));
        assert!(!state.order_contexts.contains_key(&client_order_id));
        assert_eq!(state.order_venue_binding(client_order_id), None);
    }

    #[rstest]
    fn tracked_algo_failure_uses_typed_rejection() {
        let mut message = load_algo_order_messages("ws_orders_algo_states.json").remove(3);
        message.fail_code = "51008".to_string();
        let client_order_id = ClientOrderId::new(message.algo_cl_ord_id.as_str());
        let state = WsDispatchState::default();
        state.track_order_context(test_algo_context(client_order_id));
        let instruments = test_algo_instruments();
        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::AlgoOrders(vec![message]),
            &emitter,
            &state,
            &instruments,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Rejected(rejected))
                if rejected.client_order_id == client_order_id
                    && rejected.reason == Ustr::from("OKX error 51008")
        ));
        assert!(state.contains_terminal(&client_order_id));
    }

    #[rstest]
    #[case("51000", "Rejected", "", "OKX error 51000: Rejected")]
    #[case(
        "51000",
        "Rejected",
        "51004",
        "OKX error 51000: Rejected (subCode=51004)"
    )]
    #[case("51000", "", "", "OKX error 51000")]
    #[case("51000", "", "51004", "OKX error 51000 (subCode=51004)")]
    #[case("", "Rejected", "", "Rejected")]
    #[case("", "Rejected", "51004", "Rejected (subCode=51004)")]
    #[case("", "", "51004", "subCode=51004")]
    #[case("", "", "", "")]
    fn test_format_order_response_reason(
        #[case] s_code: &str,
        #[case] s_msg: &str,
        #[case] sub_code: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            format_order_response_reason(s_code, s_msg, sub_code),
            expected
        );
    }

    #[rstest]
    #[case("order", false, false)]
    #[case("batch-orders", false, false)]
    #[case("batch-orders", false, true)]
    #[case("amend-order", true, false)]
    #[case("batch-amend-orders", true, false)]
    #[case("batch-amend-orders", true, true)]
    fn rpi_minimum_notional_rejection_preserves_order_lifecycle(
        #[case] case: &str,
        #[case] amend: bool,
        #[case] reverse: bool,
    ) {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rpi_minimum_notional.json"))
                .unwrap();
        let mut response = fixtures[case]["response"].clone();
        if reverse {
            response["data"].as_array_mut().unwrap().reverse();
        }

        let frame: OKXWsFrame = serde_json::from_value(response.clone()).unwrap();

        let OKXWsFrame::OrderResponse {
            id,
            op,
            code,
            msg,
            data,
        } = frame
        else {
            panic!("Expected order response");
        };

        let state = WsDispatchState::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let strategy_id = StrategyId::from("RPI-003");

        let pending = if amend {
            &state.pending_amends
        } else {
            &state.pending_orders
        };

        let unrelated = "ORPI003";
        pending.insert(
            unrelated.to_string(),
            PendingOrderInfo {
                trader_id: TraderId::from("TRADER-001"),
                strategy_id,
                instrument_id,
            },
        );

        let mut originals = Vec::new();

        for item in &data {
            let client_order_id = ClientOrderId::new(item["clOrdId"].as_str().unwrap());

            let context = OrderContext {
                identity: OrderIdentity {
                    client_order_id,
                    strategy_id,
                    instrument_id,
                    order_side: OrderSide::Sell,
                    order_type: OrderType::Limit,
                },
                quantity: Quantity::from("0.2"),
                price: Some(Price::from("65123")),
                trigger_price: None,
                trigger_type: None,
                time_in_force: TimeInForce::Gtc,
                is_post_only: true,
                is_reduce_only: false,
                is_quote_quantity: false,
            };

            state.track_order_context(context);
            state
                .order_identities
                .insert(client_order_id, context.identity);
            pending.insert(
                client_order_id.to_string(),
                PendingOrderInfo {
                    trader_id: TraderId::from("TRADER-001"),
                    strategy_id,
                    instrument_id,
                },
            );

            originals.push(context);
        }

        let (emitter, mut receiver) = test_execution_emitter();

        dispatch_test_message(
            OKXWsMessage::OrderResponse {
                id,
                op,
                code,
                msg,
                data,
                client_order_ids: Vec::new(),
            },
            &emitter,
            &state,
            &AtomicMap::new(),
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(events.len(), 1);
        let rejected_id = ClientOrderId::from("ORPI002");
        let s_msg = response["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["sCode"] == "54051")
            .unwrap()["sMsg"]
            .as_str()
            .unwrap();
        let reason = format!("OKX error 54051: {s_msg}");

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) if !amend => {
                assert_eq!(event.trader_id, TraderId::from("TRADER-001"));
                assert_eq!(event.strategy_id, strategy_id);
                assert_eq!(event.instrument_id, instrument_id);
                assert_eq!(event.client_order_id, rejected_id);
                assert_eq!(event.account_id, AccountId::from("OKX-001"));
                assert_eq!(event.reason.as_str(), reason);
                assert!(!event.reconciliation);
                assert!(!event.due_post_only);
            }
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) if amend => {
                assert_eq!(event.trader_id, TraderId::from("TRADER-001"));
                assert_eq!(event.strategy_id, strategy_id);
                assert_eq!(event.instrument_id, instrument_id);
                assert_eq!(event.client_order_id, rejected_id);
                assert_eq!(event.account_id, Some(AccountId::from("OKX-001")));
                assert_eq!(
                    event.venue_order_id,
                    Some(VenueOrderId::from("2500000000000000002"))
                );
                assert_eq!(event.reason.as_str(), reason);
                assert!(!event.reconciliation);
            }
            event => panic!("Unexpected event: {event:?}"),
        }

        assert_eq!(pending.len(), 1);
        assert!(pending.contains_key(unrelated));

        for original in originals {
            let client_order_id = original.identity.client_order_id;
            if amend || client_order_id != rejected_id {
                assert_eq!(
                    *state.order_identities.get(&client_order_id).unwrap(),
                    original.identity
                );
                assert_eq!(
                    *state.order_contexts.get(&client_order_id).unwrap(),
                    original
                );
                assert!(!state.terminal_orders.contains(&client_order_id));
            } else {
                assert!(!state.order_identities.contains_key(&client_order_id));
                assert!(!state.order_contexts.contains_key(&client_order_id));
            }
        }
    }

    #[rstest]
    fn cancel_send_failure_prefers_current_venue_binding() {
        let cause = UUID4::new();
        let state = WsDispatchState::default();
        let client_order_id = ClientOrderId::from("O-rebound-cancel");
        let identity = test_algo_context(client_order_id).identity;
        state.order_identities.insert(client_order_id, identity);
        state.bind_order(client_order_id, VenueOrderId::from("current-venue"));
        let (emitter, mut receiver) = test_execution_emitter();

        emit_send_failed_cancel(
            &CommandFailure::NotSent("handler closed".to_string()),
            &state,
            &emitter,
            get_atomic_clock_realtime(),
            client_order_id,
            Some(VenueOrderId::from("stale-venue")),
            Some(cause),
        );
        let events = drain_execution_events(&mut receiver);

        assert_eq!(events.len(), 1);

        let ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) = &events[0] else {
            panic!("Expected cancel rejection, received {:?}", events[0]);
        };

        assert_eq!(event.causation_id, Some(cause));
        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(
            event.venue_order_id,
            Some(VenueOrderId::from("current-venue"))
        );
        assert_eq!(event.instrument_id, identity.instrument_id);
        assert_eq!(event.strategy_id, identity.strategy_id);
        assert_eq!(event.reason.as_str(), "handler closed");
    }

    #[rstest]
    #[case::no_client(OKXWsError::NoActiveClient, false)]
    #[case::connection_changed(OKXWsError::TransportSend(SendError::ConnectionChanged), false)]
    #[case::timeout(OKXWsError::TransportSend(SendError::Timeout), false)]
    #[case::write_timeout(OKXWsError::TransportSend(SendError::WriteTimeout), true)]
    #[case::broken_pipe(OKXWsError::TransportSend(SendError::BrokenPipe("reset".to_string())), true)]
    fn cancel_send_failure_resolves_only_definitely_unsent_orders(
        #[values(
            OKXWsOperation::CancelOrder,
            OKXWsOperation::BatchCancelOrders,
            OKXWsOperation::MassCancel,
            OKXWsOperation::CancelAlgos
        )]
        op: OKXWsOperation,
        #[case] error: OKXWsError,
        #[case] ambiguous: bool,
    ) {
        let state = WsDispatchState::default();

        let client_order_ids = [
            ClientOrderId::from("O-cancel-first"),
            ClientOrderId::from("O-cancel-second"),
        ];

        let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
        let strategy_id = StrategyId::from("S-CANCEL-FAILURE");
        let reason = error.to_string();
        let causes = [UUID4::new(), UUID4::new()];
        state.pending_command_ids.insert(
            "cancel-failure".to_string(),
            client_order_ids.into_iter().zip(causes).collect(),
        );

        for (index, client_order_id) in client_order_ids.into_iter().enumerate() {
            state.order_identities.insert(
                client_order_id,
                OrderIdentity {
                    client_order_id,
                    instrument_id,
                    strategy_id,
                    order_side: OrderSide::Sell,
                    order_type: OrderType::Limit,
                },
            );

            state.bind_order(
                client_order_id,
                VenueOrderId::from(format!("cancel-venue-{index}")),
            );
            state.pending_cancels.insert(
                client_order_id.to_string(),
                PendingOrderInfo {
                    trader_id: TraderId::from("TRADER-001"),
                    strategy_id,
                    instrument_id,
                },
            );
        }

        let clock = Box::leak(Box::new(AtomicTime::new(false, UnixNanos::from(123_456))));

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            AccountId::from("OKX-001"),
            AccountType::Margin,
            None,
        );

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(sender);
        dispatch_ws_message(
            OKXWsMessage::SendFailed {
                request_id: "cancel-failure".to_string(),
                client_order_ids: client_order_ids.to_vec(),
                op: Some(op),
                error,
            },
            &emitter,
            &state,
            AccountId::from("OKX-001"),
            AccountType::Margin,
            &AtomicMap::new(),
            &mut FeeCache::new(),
            &mut FilledQtyCache::new(),
            &mut AHashMap::new(),
            clock,
        );

        let events = drain_execution_events(&mut receiver);
        assert_eq!(
            state.pending_command_ids.contains_key("cancel-failure"),
            ambiguous
        );

        assert_eq!(events.len(), if ambiguous { 0 } else { 2 });

        for (index, client_order_id) in client_order_ids.into_iter().enumerate() {
            assert_eq!(
                state.pending_cancels.contains_key(client_order_id.as_str()),
                ambiguous
            );
            assert_eq!(
                state.order_identity(client_order_id),
                Some(OrderIdentity {
                    client_order_id,
                    instrument_id,
                    strategy_id,
                    order_side: OrderSide::Sell,
                    order_type: OrderType::Limit,
                })
            );
            assert_eq!(
                state.order_venue_binding(client_order_id),
                Some((VenueOrderId::from(format!("cancel-venue-{index}")), false))
            );

            if ambiguous {
                continue;
            }

            let ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) = &events[index] else {
                panic!("Expected cancel rejection, received {:?}", events[index]);
            };

            assert_eq!(event.trader_id, TraderId::from("TRADER-001"));
            assert_eq!(event.strategy_id, strategy_id);
            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(
                event.venue_order_id,
                Some(VenueOrderId::from(format!("cancel-venue-{index}")))
            );
            assert_eq!(event.account_id, Some(AccountId::from("OKX-001")));
            assert_eq!(event.reason.as_str(), reason);
            assert_eq!(event.ts_event, UnixNanos::from(123_456));
            assert_eq!(event.ts_init, UnixNanos::from(123_456));
            assert_eq!(event.causation_id, Some(causes[index]));
        }
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn modify_send_failures_preserve_request_causation(#[case] reverse: bool) {
        let state = WsDispatchState::default();
        let client_order_id = ClientOrderId::from("O-OVERLAPPING-MODIFY");
        let identity = test_algo_context(client_order_id).identity;
        state.order_identities.insert(client_order_id, identity);
        let first = UUID4::new();
        let second = UUID4::new();
        state
            .pending_command_ids
            .insert("modify-first".to_string(), vec![(client_order_id, first)]);
        state
            .pending_command_ids
            .insert("modify-second".to_string(), vec![(client_order_id, second)]);
        let (emitter, mut receiver) = test_execution_emitter();
        let mut requests = [("modify-first", first), ("modify-second", second)];
        if reverse {
            requests.reverse();
        }

        for (index, (request_id, cause)) in requests.into_iter().enumerate() {
            dispatch_test_message(
                OKXWsMessage::SendFailed {
                    request_id: request_id.to_string(),
                    client_order_ids: vec![client_order_id],
                    op: Some(OKXWsOperation::AmendOrder),
                    error: OKXWsError::NoActiveClient,
                },
                &emitter,
                &state,
                &AtomicMap::new(),
            );

            let events = drain_execution_events(&mut receiver);

            let [ExecutionEvent::Order(OrderEventAny::ModifyDenied(event))] = events.as_slice()
            else {
                panic!("expected one modify denial: {events:?}")
            };

            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.strategy_id, identity.strategy_id);
            assert_eq!(event.instrument_id, identity.instrument_id);
            assert_eq!(event.trader_id, TraderId::from("TRADER-001"));
            assert_eq!(event.account_id, Some(AccountId::from("OKX-001")));
            assert_eq!(event.venue_order_id, None);
            assert_eq!(
                event.reason.as_str(),
                OKXWsError::NoActiveClient.to_string()
            );
            assert_eq!(event.causation_id, Some(cause));
            assert_eq!(state.pending_command_ids.len(), 1 - index);
        }
    }

    #[rstest]
    #[case::ambiguous(OKXWsError::SendFailed("connection reset".to_string()), true)]
    #[case::not_sent(OKXWsError::NoActiveClient, false)]
    fn send_failure_preserves_only_ambiguous_pending_orders(
        #[case] error: OKXWsError,
        #[case] expected_pending: bool,
    ) {
        let client_order_ids = [
            ClientOrderId::from("O-batch-pending-1"),
            ClientOrderId::from("O-batch-pending-2"),
        ];

        let state = WsDispatchState::default();
        let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
        let strategy_id = StrategyId::from("STRATEGY-001");

        for client_order_id in client_order_ids {
            state.pending_orders.insert(
                client_order_id.to_string(),
                PendingOrderInfo {
                    trader_id: TraderId::from("TRADER-001"),
                    strategy_id,
                    instrument_id,
                },
            );

            state.order_identities.insert(
                client_order_id,
                OrderIdentity {
                    client_order_id,
                    instrument_id,
                    strategy_id,
                    order_side: OrderSide::Buy,
                    order_type: OrderType::Limit,
                },
            );
        }

        let clock = get_atomic_clock_realtime();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            AccountId::from("OKX-001"),
            AccountType::Margin,
            None,
        );

        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(sender);
        let instruments = AtomicMap::new();
        let mut fee_cache = FeeCache::new();
        let mut filled_qty_cache = FilledQtyCache::new();
        let mut order_state_cache = AHashMap::new();

        dispatch_ws_message(
            OKXWsMessage::SendFailed {
                request_id: "req-batch-send-failure".to_string(),
                client_order_ids: client_order_ids.to_vec(),
                op: Some(OKXWsOperation::BatchOrders),
                error,
            },
            &emitter,
            &state,
            AccountId::from("OKX-001"),
            AccountType::Margin,
            &instruments,
            &mut fee_cache,
            &mut filled_qty_cache,
            &mut order_state_cache,
            clock,
        );

        for client_order_id in client_order_ids {
            assert_eq!(
                state.pending_orders.contains_key(client_order_id.as_str()),
                expected_pending,
                "pending state mismatch for {client_order_id}"
            );
        }
    }
}
