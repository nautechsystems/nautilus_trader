// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Interactive Brokers order tracking and cached instrument state.

use nautilus_common::live::sender::EventSender;

use super::{
    core::*,
    incarnations::duplicate_client_order_id,
    order_meaning::is_working,
    unconfirmed_orders::{OrderFacts, Report, TrackerEvent as UnconfirmedTrackerEvent},
};
use crate::{
    common::spreads::{is_spread_instrument_id, parse_spread_instrument_id_to_legs},
    providers::instruments::contract_id_identifies,
};

/// The reason of the `OrderCancelRejected` that answers a cancel TWS did not confirm.
pub(super) const UNCONFIRMED_CANCEL_REASON: &str = "TWS has not confirmed the cancel and can still send the order; the adapter cancels it when TWS works it";

/// Whether the cached history of an open order never accepted shows a cancel that TWS has not
/// confirmed: one still pending, or one rejected for that reason.
pub(super) fn shows_unconfirmed_cancel(order: &OrderAny) -> bool {
    !order.is_closed()
        && order.ts_accepted().is_none()
        && order.filled_qty().is_zero()
        && (order.status() == OrderStatus::PendingCancel
            || order.events().iter().any(|event| {
                matches!(
                    event,
                    OrderEventAny::CancelRejected(rejected)
                        if rejected.reason.as_str() == UNCONFIRMED_CANCEL_REASON
                )
            }))
}

/// A cancel a restart forgot, on its way to TWS. Unless [`Self::sent`] is called, dropping it marks
/// the cancel unsent, so a send that fails or is aborted leaves it to the next working row. TWS may
/// then receive it twice.
pub(super) struct CancelWhenWorked {
    orders: OrderTracker,
    client_order_id: ClientOrderId,
    sent: bool,
}

impl CancelWhenWorked {
    pub(super) fn new(orders: OrderTracker, client_order_id: ClientOrderId) -> Self {
        Self {
            orders,
            client_order_id,
            sent: false,
        }
    }

    pub(super) fn sent(mut self) {
        self.sent = true;
    }
}

impl Drop for CancelWhenWorked {
    fn drop(&mut self) {
        if self.sent {
            return;
        }

        match self.orders.lock() {
            Ok(mut state) => state.restore_cancel_when_worked(self.client_order_id),
            Err(e) => log::error!(
                "Cannot keep the cancel of order {}: {e}",
                self.client_order_id
            ),
        }
    }
}

impl TrackedOrder {
    pub(super) fn new(
        client_order_id: ClientOrderId,
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        order_type: OrderType,
    ) -> Self {
        Self {
            client_order_id,
            trader_id,
            strategy_id,
            instrument_id,
            order_side,
            order_type,
            acknowledged: false,
            acceptance_sent: false,
            avg_px: None,
            pending_cancel: false,
            pending_cancel_command_id: None,
            pending_cancel_ambiguous: false,
            pending_cleanup_cancel: false,
            pending_modify: None,
            api_pending_seen: false,
            cancel_unconfirmed: false,
            unconfirmed_cancel_rejected: false,
            perm_id: 0,
            spread_fill_ids: ahash::AHashSet::new(),
            last_update: None,
            inactive_since: None,
            last_status: None,
            pending: Some(OrderRequest::Place),
            modify_echoed_at: None,
            modify_echoed_command_id: None,
            presence_check_at: None,
            status_check_failed: false,
            deferred_open_order: None,
            fill_seen: false,
            filled: Decimal::ZERO,
            filled_trade_ids: ahash::AHashSet::new(),
            live_fills: Vec::new(),
            terminal_pending: None,
        }
    }

    /// Whether the order, tracked under IB order ID `id`, shares any of the identities given: the
    /// IB order ID, the client order ID, or a positive permanent ID.
    pub(super) fn shares_identity(
        &self,
        id: i32,
        order_id: Option<i32>,
        client_order_id: Option<ClientOrderId>,
        perm_id: i64,
    ) -> bool {
        order_id == Some(id)
            || client_order_id == Some(self.client_order_id)
            || (perm_id > 0 && self.perm_id == perm_id)
    }

    /// Whether the client order ID is the order's `PERM-` venue order ID, which an external order
    /// takes when its order reference identifies no order. IB keeps sending the reference.
    pub(super) fn named_by_venue_order_id(&self) -> bool {
        self.perm_id > 0
            && self.client_order_id.as_str() == ib_venue_order_id(0, self.perm_id).as_str()
    }

    /// Whether the order is the one a report with these identities names: it shares one of them,
    /// and neither the IB order ID nor the permanent ID, where both sides know it, differs.
    pub(super) fn named_by(
        &self,
        id: i32,
        order_id: Option<i32>,
        client_order_id: Option<ClientOrderId>,
        perm_id: i64,
    ) -> bool {
        self.shares_identity(id, order_id, client_order_id, perm_id)
            && order_id.is_none_or(|order_id| order_id == id)
            && (perm_id <= 0 || self.perm_id == 0 || self.perm_id == perm_id)
    }

    /// Whether IB's last status held the order Inactive for a short-sale locate, which leaves it
    /// working at IB. A list row carries no such reason, so only a status shows it.
    pub(super) fn locate_held(&self) -> bool {
        self.last_status.as_ref().is_some_and(|status| {
            status.status == OrderStatusKind::Inactive && status.why_held == "locate"
        })
    }

    /// Whether TWS has shown the order working, which it never does for one it holds
    /// untransmitted.
    pub(super) fn transmitted(&self) -> bool {
        self.acknowledged
            || !self.filled.is_zero()
            || self.locate_held()
            || is_working(self.last_status.as_ref().map(|status| &status.status))
    }

    /// Whether TWS holds the order with its cancel unconfirmed, so no absence shows it ended.
    pub(super) fn keeps_unconfirmed_cancel(&self) -> bool {
        self.cancel_unconfirmed && self.api_pending_seen && self.perm_id == 0
    }

    /// The request open for the order at `now`, as `order_meaning` reads it. A modify stays open
    /// for [`MODIFY_REFUSAL_WAIT`] after its echo. A strategy cancel or a cleanup cancel the
    /// order's flags record is open too when the slot holds no modify or cancel and no status has
    /// come, as a status ends the cancel's request while its flag waits for the confirmation.
    pub(super) fn open_request_at(&self, now: tokio::time::Instant) -> Option<OrderRequest> {
        let slot = match self.pending {
            Some(OrderRequest::Modify)
                if self.modify_echoed_at.is_some_and(|echoed| {
                    now.saturating_duration_since(echoed) > MODIFY_REFUSAL_WAIT
                }) =>
            {
                None
            }
            slot => slot,
        };

        match slot {
            Some(OrderRequest::Modify | OrderRequest::Cancel) => slot,
            _ if self.last_status.is_none()
                && (self.pending_cancel || self.pending_cleanup_cancel) =>
            {
                Some(OrderRequest::Cancel)
            }
            _ => slot,
        }
    }

    /// What `order_meaning` reads of the order at `now`.
    pub(super) fn order_context(&self, now: tokio::time::Instant) -> OrderContext<'_> {
        OrderContext {
            last_status: self.last_status.as_ref(),
            pending: self.open_request_at(now),
        }
    }

    /// Records an `orderStatus` frame and ends the requests it settles: a first status ends
    /// `Place`, `Cancelled`, `ApiCancelled`, and `Inactive` end `Modify`, and `Filled`,
    /// `Cancelled`, and `ApiCancelled` end `Cancel`. A working status ends the wait for the
    /// rejection notice of an `Inactive` order.
    pub(super) fn note_status(&mut self, status: &IBOrderStatus) {
        let settled = match self.pending {
            Some(OrderRequest::Place) => true,
            Some(OrderRequest::Modify) => matches!(
                status.status,
                OrderStatusKind::Cancelled
                    | OrderStatusKind::ApiCancelled
                    | OrderStatusKind::Inactive
            ),
            Some(OrderRequest::Cancel) => matches!(
                status.status,
                OrderStatusKind::Filled
                    | OrderStatusKind::Cancelled
                    | OrderStatusKind::ApiCancelled
            ),
            None => false,
        };

        if settled {
            self.pending = None;
        }

        // A working status after `Inactive` shows the order was not rejected, so the wait for the
        // rejection notice ends
        if matches!(
            status.status,
            OrderStatusKind::PendingSubmit
                | OrderStatusKind::PreSubmitted
                | OrderStatusKind::Submitted
        ) {
            self.inactive_since = None;
        }
        self.api_pending_seen |= status.status == OrderStatusKind::ApiPending;
        self.last_status = Some(status.clone());
    }

    /// Ends the request a routed notice settles: any notice ends `Place`, and a notice that
    /// refuses a request ends it.
    pub(super) fn note_notice(&mut self, meaning: Option<&OrderMeaning>) {
        let settled = matches!(
            (self.pending, meaning),
            (Some(OrderRequest::Place), _)
                | (
                    Some(OrderRequest::Modify),
                    Some(OrderMeaning::ModifyRefused { .. })
                )
                | (
                    Some(OrderRequest::Cancel),
                    Some(OrderMeaning::CancelRefused(_))
                )
        );

        if settled {
            self.pending = None;
        }
    }

    /// Ends a modify whose wait after its echo has passed at `now`.
    pub(super) fn end_expired_modify(&mut self, now: tokio::time::Instant) {
        if self.pending == Some(OrderRequest::Modify)
            && self.open_request_at(now) != Some(OrderRequest::Modify)
            && self.pending_modify.is_none()
        {
            self.pending = None;
        }
    }

    /// Opens `request`, which replaces an earlier one.
    /// A modify sent while a cancel is pending leaves the cancel in the slot, as the cancel's
    /// flag stays set until IB answers it and a notice then answers the cancel first.
    pub(super) fn open_request(&mut self, request: OrderRequest) {
        if request == OrderRequest::Modify
            && self.pending == Some(OrderRequest::Cancel)
            && self.cancel_flagged()
        {
            return;
        }
        self.pending = Some(request);
        self.modify_echoed_at = None;
        self.modify_echoed_command_id = None;
    }

    // Whether the strategy's cancel or a cleanup cancel waits for an answer
    pub(super) fn cancel_flagged(&self) -> bool {
        self.pending_cancel || self.pending_cleanup_cancel
    }

    /// Clears `request` when it is still open, as its send did not go out or IB answered it. A
    /// cancel stays open while the other cancel, strategy's or cleanup, still waits for an answer.
    pub(super) fn close_unsent_request(&mut self, request: OrderRequest) {
        if self.pending == Some(request)
            && !(request == OrderRequest::Cancel && self.cancel_flagged())
        {
            self.pending = None;
        }
    }

    /// Whether the order can be one TWS never created: Nautilus neither accepted it nor applied
    /// fills to it, and IB does not hold it for a short-sale locate, which leaves it working.
    pub(super) fn pending_creation_possible(&self) -> bool {
        self.terminal_pending.is_none()
            && !self.acknowledged
            && !self.locate_held()
            && self.filled.is_zero()
            && !self.keeps_unconfirmed_cancel()
    }

    /// Returns the `OrderCanceled` IB's report of the order's end infers.
    pub(super) fn canceled(
        &self,
        venue_order_id: Option<VenueOrderId>,
        account_id: AccountId,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
        causation_id: Option<UUID4>,
    ) -> OrderCanceled {
        OrderCanceled::new(
            self.trader_id,
            self.strategy_id,
            self.instrument_id,
            self.client_order_id,
            UUID4::new(),
            ts_event,
            ts_init,
            false,
            venue_order_id,
            Some(account_id),
            None,
            causation_id,
        )
    }

    /// Returns the `OrderRejected` for `reason`.
    pub(super) fn rejected(
        &self,
        account_id: AccountId,
        reason: Ustr,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
        causation_id: Option<UUID4>,
    ) -> OrderRejected {
        OrderRejected::new(
            self.trader_id,
            self.strategy_id,
            self.instrument_id,
            self.client_order_id,
            account_id,
            reason,
            UUID4::new(),
            ts_event,
            ts_init,
            false,
            false,
            causation_id,
        )
    }

    /// Returns the `OrderFilled` of the order for `fill`, priced in `quote_currency`.
    pub(super) fn filled(&self, fill: &FillReport, quote_currency: Currency) -> OrderFilled {
        OrderFilled::new(
            self.trader_id,
            self.strategy_id,
            self.instrument_id,
            self.client_order_id,
            fill.venue_order_id,
            fill.account_id,
            fill.trade_id,
            self.order_side,
            self.order_type,
            fill.last_qty,
            fill.last_px,
            quote_currency,
            fill.liquidity_side,
            UUID4::new(),
            fill.ts_event,
            fill.ts_init,
            false,
            fill.venue_position_id,
            Some(fill.commission),
            None,
            None,
        )
    }
}

impl From<&TrackedOrder> for OrderFacts {
    fn from(order: &TrackedOrder) -> Self {
        Self {
            accepted: order.acknowledged,
            has_fills: !order.filled.is_zero(),
            strategy_cancel_pending: order.pending_cancel,
            cleanup_cancel_pending: order.pending_cleanup_cancel,
            locate_held: order.locate_held(),
        }
    }
}

/// The tracked orders by the IDs IB rows name them by, indexed once so that no row scans them.
pub(super) struct TrackedIndex<'a> {
    pub(super) state: &'a OrderTrackerState,
    // Each with its API order ID when it has its own
    by_client_order_id: AHashMap<ClientOrderId, Vec<(Option<i32>, &'a TrackedOrder)>>,
    by_perm_id: AHashMap<i64, ClientOrderId>,
}

impl<'a> TrackedIndex<'a> {
    /// The tracked orders with `client_order_id`, each with its API order ID when it has its own.
    pub(super) fn orders_with_client_order_id(
        &self,
        client_order_id: ClientOrderId,
    ) -> &[(Option<i32>, &'a TrackedOrder)] {
        self.by_client_order_id
            .get(&client_order_id)
            .map_or(&[], Vec::as_slice)
    }

    /// The client order ID of the tracked order IB knows under `perm_id`, a duplicate's own.
    pub(super) fn client_order_id_by_perm_id(&self, perm_id: i64) -> Option<ClientOrderId> {
        if let Some((_, context, account_id)) = self.state.group_context(perm_id) {
            return if perm_id == context.perm_id {
                Some(context.client_order_id)
            } else {
                duplicate_client_order_id(account_id, perm_id).ok()
            };
        }
        self.by_perm_id.get(&perm_id).copied()
    }
}

impl OrderTrackerState {
    // Returns the order when this row shows TWS working one whose cancel a restart forgot, and
    // marks it so no later row or connect sends the cancel again
    pub(super) fn take_cancel_when_worked(
        &mut self,
        data: &ibapi::orders::OrderData,
    ) -> Option<ClientOrderId> {
        if data.order.client_id != self.client_id
            || data.order.perm_id <= 0
            || !is_working(Some(&data.order_state.status))
        {
            return None;
        }

        // An external order can be named by its venue order ID, while the row has its reference
        let venue_name = ClientOrderId::from(ib_venue_order_id(0, data.order.perm_id).as_str());
        let id = if self.cancel_when_worked.contains_key(&venue_name) {
            venue_name
        } else {
            let reference = parse::order_reference(&data.order.order_ref)?;
            *self
                .cancel_when_worked
                .keys()
                .find(|id| reference.names(**id))?
        };
        let sent = self.cancel_when_worked.get_mut(&id)?;

        (!std::mem::replace(sent, true)).then_some(id)
    }

    // The cancel may not have gone out, so the next working row sends it
    pub(super) fn restore_cancel_when_worked(&mut self, client_order_id: ClientOrderId) {
        if let Some(sent) = self.cancel_when_worked.get_mut(&client_order_id) {
            *sent = false;
        }
    }

    // Takes the pending modify of the order, returning it when one was pending
    pub(super) fn take_pending_modify(&mut self, ib_order_id: i32) -> Option<PendingModifyValues> {
        self.active_orders.get_mut(&ib_order_id).and_then(|order| {
            order.close_unsent_request(OrderRequest::Modify);
            order.pending_modify.take()
        })
    }

    pub(super) fn open_request(&mut self, ib_order_id: i32, request: OrderRequest) {
        if let Some(order) = self.active_orders.get_mut(&ib_order_id) {
            order.open_request(request);
        }
    }

    pub(super) fn close_unsent_request(&mut self, ib_order_id: i32, request: OrderRequest) {
        if let Some(order) = self.active_orders.get_mut(&ib_order_id) {
            order.close_unsent_request(request);
        }
    }

    pub(super) fn track_order(&mut self, ib_order_id: i32, order: TrackedOrder) {
        self.order_id_map.insert(order.client_order_id, ib_order_id);
        self.venue_order_id_map
            .insert(ib_order_id, order.client_order_id);
        self.terminal_orders.remove(&ib_order_id);
        self.step_unconfirmed(UnconfirmedTrackerEvent::OrderClosed(ib_order_id));
        self.active_orders.insert(ib_order_id, order);
    }

    /// Takes an order awaiting submission, which stops its submission before IB.
    pub(super) fn take_awaiting_submission(
        &mut self,
        client_order_id: ClientOrderId,
    ) -> Option<AwaitingSubmission> {
        self.awaiting_submission.remove(&client_order_id)
    }

    /// Takes the orders awaiting submission for an instrument, on one side when given.
    pub(super) fn take_awaiting_submissions(
        &mut self,
        instrument_id: InstrumentId,
        order_side: Option<OrderSide>,
    ) -> Vec<(ClientOrderId, AwaitingSubmission)> {
        let mut taken: Vec<_> = self
            .awaiting_submission
            .iter()
            .filter(|(_, submission)| {
                submission.instrument_id == instrument_id
                    && order_side.is_none_or(|side| side == submission.order_side)
            })
            .map(|(client_order_id, submission)| (*client_order_id, *submission))
            .collect();
        taken.sort_by_key(|(client_order_id, _)| client_order_id.to_string());

        for (client_order_id, _) in &taken {
            self.awaiting_submission.remove(client_order_id);
        }

        taken
    }

    // Holds `fill` for `target` and returns whether the caller starts the resolution: none runs
    // for `target`, or every fill held for it has had its order queried already. A key with no fill
    // marks a resolution that holds nothing yet
    pub(super) fn hold_fill(&mut self, target: IbOrderSelector, fill: Option<HeldFill>) -> bool {
        let starts = self
            .fills_held
            .get(&target)
            .is_none_or(|held| !held.is_empty() && held.iter().all(|fill| fill.queried));
        self.fills_held.entry(target).or_default().extend(fill);
        starts
    }

    // Sets the fee of the held fill of `execution_id`, returning whether one was held
    pub(super) fn amend_held_fill_commission(
        &mut self,
        execution_id: &str,
        commission: f64,
        commission_currency: &str,
    ) -> bool {
        self.fills_held
            .values_mut()
            .flatten()
            .find(|fill| fill.execution.execution.execution_id == execution_id)
            .map(|fill| {
                fill.commission = commission;
                fill.commission_currency = commission_currency.to_string();
            })
            .is_some()
    }

    /// Indexes the tracked orders by the IDs IB rows name them by.
    pub(super) fn index(&self) -> TrackedIndex<'_> {
        let mut index = TrackedIndex {
            state: self,
            by_client_order_id: AHashMap::new(),
            by_perm_id: AHashMap::new(),
        };
        let orders = self
            .active_orders
            .iter()
            .chain(self.terminal_orders.iter())
            .map(|(id, order)| (Some(*id), order))
            .chain(self.auxiliary_orders.values().map(|order| (None, order)));

        for (order_id, order) in orders {
            index
                .by_client_order_id
                .entry(order.client_order_id)
                .or_default()
                .push((order_id, order));

            if order.perm_id > 0 {
                index
                    .by_perm_id
                    .entry(order.perm_id)
                    .or_insert(order.client_order_id);
            }
        }
        index
    }

    pub(super) fn correlate(
        &self,
        client_id: i32,
        order_id: i32,
        perm_id: i64,
        order_ref: &str,
    ) -> anyhow::Result<OrderCorrelation> {
        let reference = parse::order_reference(order_ref);

        if let Some((primary_order_id, context, account_id)) = self.group_context(perm_id) {
            let child_id = duplicate_client_order_id(account_id, perm_id)?;
            anyhow::ensure!(
                reference.is_none_or(|reference| {
                    reference.names(context.client_order_id) || reference.names(child_id)
                }),
                "IB permanent ID {perm_id} has a conflicting order reference {order_ref}"
            );

            return if perm_id == context.perm_id {
                Ok(OrderCorrelation::Tracked {
                    order_id: primary_order_id,
                    context,
                })
            } else {
                Ok(OrderCorrelation::Duplicate {
                    order_id: primary_order_id,
                    context,
                })
            };
        }

        let raw = (client_id == self.client_id)
            .then(|| self.order(order_id).map(|order| (order_id, order.clone())))
            .flatten();

        let by_perm = if perm_id > 0 {
            self.active_orders
                .iter()
                .chain(self.terminal_orders.iter())
                .find(|(_, order)| order.perm_id == perm_id)
                .map(|(id, order)| (*id, order.clone()))
        } else {
            None
        };

        let reference = reference.filter(|_| {
            !by_perm
                .as_ref()
                .is_some_and(|(_, order)| order.named_by_venue_order_id())
        });

        let by_ref = reference.and_then(|reference| {
            reference
                .find_in(&self.order_id_map)
                .and_then(|id| self.order(*id).map(|order| (*id, order.clone())))
                .or_else(|| {
                    self.active_orders
                        .iter()
                        .chain(self.terminal_orders.iter())
                        .find(|(_, order)| reference.names(order.client_order_id))
                        .map(|(id, order)| (*id, order.clone()))
                })
        });

        let identities: Vec<_> = [raw.as_ref(), by_perm.as_ref(), by_ref.as_ref()]
            .into_iter()
            .flatten()
            .collect();

        if let Some((_, first)) = identities.first() {
            anyhow::ensure!(
                identities
                    .iter()
                    .all(|(_, order)| order.client_order_id == first.client_order_id),
                "Conflicting IB order identities for client {client_id}, order {order_id}, permanent ID {perm_id}"
            );
            // Callers scope broker references to the account. With the same API client and
            // permanent ID, keep the identity cached by versions that stripped text suffixes.
            let matches_legacy_ref = by_perm.is_some()
                && client_id == self.client_id
                && order_ref
                    .rsplit_once(':')
                    .is_some_and(|(base, _)| base == first.client_order_id.as_str());
            anyhow::ensure!(
                reference.is_none_or(|reference| reference.names(first.client_order_id))
                    || matches_legacy_ref,
                "IB order reference {order_ref} conflicts with tracked order {}",
                first.client_order_id
            );
        }

        if client_id != self.client_id && by_ref.is_some() && by_perm.is_none() {
            return Ok(OrderCorrelation::Untracked { reference: None });
        }

        let Some((tracking_id, mut context)) = by_ref.or(by_perm).or(raw) else {
            return Ok(OrderCorrelation::Untracked { reference });
        };

        if context.perm_id > 0 && perm_id > 0 && context.perm_id != perm_id {
            return Ok(OrderCorrelation::Duplicate {
                order_id: tracking_id,
                context,
            });
        }

        if context.perm_id == 0 && perm_id > 0 {
            context.perm_id = perm_id;
        }

        Ok(OrderCorrelation::Tracked {
            order_id: tracking_id,
            context,
        })
    }

    pub(super) fn accept_pending_creation_evidence(
        &mut self,
        order_id: i32,
        context: &TrackedOrder,
        client_id: i32,
        reported_order_id: i32,
        reported_perm_id: i64,
        report: Report,
    ) -> bool {
        if !self.unconfirmed.contains(order_id) {
            return true;
        }
        let same_route = client_id == self.client_id
            && reported_order_id == order_id
            && !self.pending_creation_raw_id_ambiguous(
                client_id,
                reported_order_id,
                reported_perm_id,
            );
        let matches = self.active_orders.get(&order_id).is_some_and(|active| {
            active.client_order_id == context.client_order_id
                && (active.perm_id == 0 || active.perm_id == context.perm_id)
                && ((reported_perm_id > 0 && active.perm_id == reported_perm_id) || same_route)
        });

        // A status that confirms a cancel reaches the unconfirmed orders once, as the confirmation
        // the status handler feeds
        if matches && !report.confirms_cancel() {
            self.step_unconfirmed(UnconfirmedTrackerEvent::OrderReported { order_id, report });
        }
        matches
    }

    /// Whether the order can be one TWS never created: it is no what-if analysis, which is never
    /// sent as an order, and [`TrackedOrder::pending_creation_possible`].
    pub(super) fn pending_creation_possible(&self, order_id: i32) -> bool {
        self.active_orders
            .get(&order_id)
            .is_some_and(TrackedOrder::pending_creation_possible)
            && !self.what_if_order_ids.contains(&order_id)
    }

    /// Why a recovery pass leaves an order that no list showed to the state it is in, or `None`
    /// when it hands the order over: tracking changed during the pass, IB acknowledged the order,
    /// the order cannot be one TWS never created, it is a what-if analysis, or the unconfirmed
    /// orders hold it already.
    pub(super) fn unlisted_order_kept(
        &self,
        order_id: i32,
        client_order_id: ClientOrderId,
    ) -> Option<&'static str> {
        let Some(order) = self
            .active_orders
            .get(&order_id)
            .filter(|order| order.client_order_id == client_order_id)
        else {
            return Some("its tracking changed during the pass");
        };

        if order.perm_id != 0 {
            Some("IB acknowledged it during the pass")
        } else if order.keeps_unconfirmed_cancel() {
            Some("TWS has not confirmed its cancel")
        } else if !order.pending_creation_possible() {
            Some("it was accepted, filled, or held for a locate during the pass")
        } else if self.what_if_order_ids.contains(&order_id) {
            Some("it is a what-if analysis")
        } else if self.unconfirmed.contains(order_id) {
            Some("the unconfirmed orders hold it already")
        } else {
            None
        }
    }

    pub(super) fn pending_creation_raw_id_ambiguous(
        &self,
        client_id: i32,
        order_id: i32,
        perm_id: i64,
    ) -> bool {
        client_id == self.client_id
            && perm_id <= 0
            && self.unconfirmed.contains(order_id)
            && (self.what_if_order_ids.contains(&order_id)
                || self.order_notice_route_ambiguous(order_id))
    }
}

impl InteractiveBrokersExecutionClient {
    pub(super) fn cached_instrument_ids_for_preload(
        cache: &Cache,
        instrument_provider: &InteractiveBrokersInstrumentProvider,
        client_id: ClientId,
        account_id: AccountId,
    ) -> Vec<InstrumentId> {
        let mut instrument_ids = ahash::AHashSet::new();

        for client_order_id in cache.iter_client_order_ids(None, None, None, None) {
            if cache
                .client_id(&client_order_id)
                .is_some_and(|id| *id != client_id)
            {
                continue;
            }

            if let Some(order) = cache.order(&client_order_id) {
                if order.account_id().is_some_and(|id| id != account_id) {
                    continue;
                }

                let instrument_id = order.instrument_id();
                if instrument_provider.find(&instrument_id).is_none() {
                    instrument_ids.insert(instrument_id);
                }
            }
        }

        let mut instrument_ids: Vec<_> = instrument_ids.into_iter().collect();
        instrument_ids.sort_unstable();
        instrument_ids
    }

    // Instruments the data client loads at runtime reach the cache but not this provider,
    // so seed them before an order on one resolves its contract or its updates
    pub(super) fn seed_instruments_from_cache(
        &self,
        instrument_ids: impl IntoIterator<Item = InstrumentId>,
    ) {
        let cache = self.core.cache();
        let instruments: Vec<_> = instrument_ids
            .into_iter()
            // Building a spread's BAG resolves each leg's contract
            .flat_map(|instrument_id| {
                let legs = parse_spread_instrument_id_to_legs(&instrument_id)
                    .into_iter()
                    .flatten()
                    .map(|(leg, _)| leg);
                std::iter::once(instrument_id).chain(legs)
            })
            .filter(|instrument_id| {
                self.instrument_provider
                    .seed_occ_listing_from_cache(&cache, *instrument_id);
                self.instrument_provider.find(instrument_id).is_none()
            })
            .filter_map(|instrument_id| cache.instrument(&instrument_id).cloned())
            .collect();
        self.instrument_provider.add_cached_instruments(instruments);
    }

    pub(super) async fn preload_cached_instruments(&self, client: &Client) {
        let instrument_ids = {
            let cache = self.core.cache();
            self.instrument_provider.seed_from_cache(&cache);
            Self::cached_instrument_ids_for_preload(
                &cache,
                &self.instrument_provider,
                self.core.client_id,
                self.core.account_id,
            )
        };

        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.request_timeout);

        for instrument_id in instrument_ids {
            self.instrument_provider
                .forget_instrument_lookup(&instrument_id);
            let loaded = if is_spread_instrument_id(&instrument_id) {
                self.instrument_provider
                    .fetch_spread_instrument_before(client, instrument_id, false, None, deadline)
                    .await
                    .map(|loaded| loaded.then_some(instrument_id))
            } else {
                self.instrument_provider
                    .load_with_return_async(client, instrument_id, None)
                    .await
            };

            match loaded {
                Ok(Some(loaded)) if loaded == instrument_id => {
                    log::debug!("Preloaded cached IB instrument {instrument_id}");
                }
                Ok(_) => log::warn!(
                    "Cached IB instrument {instrument_id} is unavailable, its cached orders cannot be reconciled"
                ),
                Err(e) => log::warn!(
                    "Failed to preload cached IB instrument {instrument_id}, its cached orders cannot be reconciled: {e:#}"
                ),
            }
        }
    }

    // An order's or fill's report resolves only once its instrument is cached, a combo's only
    // once its spread and legs are, and startup reconciliation needs them in the cache, which the
    // data client fills from its own load set alone. Published here at connect, they reach the
    // cache before reconciliation runs.
    pub(super) async fn publish_order_and_fill_instruments(&self, client: &Client) {
        let mut contracts = Vec::new();
        let timeout_dur = Duration::from_secs(self.config.request_timeout);

        let queries = tokio::time::timeout(timeout_dur, async {
            let mut open = request_open_orders(client, self.config.fetch_all_open_orders).await?;
            while let Some(item) = open.next().await {
                if let SubscriptionItem::Data(Orders::OpenOrder(data)) = item? {
                    contracts.push(data.contract);
                }
            }

            let mut completed = client.completed_orders(ibapi::orders::ApiOnly::No).await?;
            while let Some(item) = completed.next().await {
                if let SubscriptionItem::Data(data) = item? {
                    contracts.push(data.contract);
                }
            }

            // Completed orders cover the current session only, while reconciliation reads
            // fills as far back as IB serves executions
            let now = get_atomic_clock_realtime().get_time_ns();
            let start = now.saturating_sub(DurationNanos::from_days(MAX_EXECUTION_DAYS as u64));
            let filter = Self::execution_filter(self.ib_account, Some(start), now);
            let rows = client
                .executions(filter)
                .await?
                .filter_data()
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;
            let (fills, unpaired) = parse::fill_matcher().pair_executions(rows);
            contracts.extend(fills.iter().chain(&unpaired.fills).map(|fill| {
                if parse::is_combo_execution(&fill.execution) {
                    parse::combo_contract(fill)
                } else {
                    fill.execution.contract.clone()
                }
            }));
            contracts.extend(unpaired.executions.into_iter().map(|data| data.contract));

            Ok::<_, anyhow::Error>(())
        })
        .await;

        match queries {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                log::warn!("Failed to read IB orders and fills for combo instruments: {e:#}");
            }
            Err(_) => log::warn!("Timed out reading IB orders and fills for combo instruments"),
        }

        // Reconciliation skips an order or fill whose instrument the cache does not hold, such
        // as another client's order on a contract the node never loaded; loading publishes it,
        // and an instrument the provider held already is published here
        let held: Vec<_> = contracts
            .iter()
            .filter(|contract| {
                !contract_id_identifies(contract)
                    || self
                        .instrument_provider
                        .get_instrument_id_by_contract_id(contract.contract_id)
                        .is_some()
            })
            .collect();
        self.instrument_provider
            .load_reported_contracts(client, contracts.iter(), timeout_dur)
            .await;
        let data_sender = get_data_event_sender();
        let mut published = AHashSet::new();

        for contract in held {
            let Some(instrument) = self
                .instrument_provider
                .resolve_instrument_id_for_contract(contract, ContractSource::OrderEcho)
                .ok()
                .filter(|_| contract.security_type != Some(SecurityType::Spread))
                .and_then(|instrument_id| self.instrument_provider.find(&instrument_id))
            else {
                continue;
            };

            if published.insert(instrument.id())
                && self.core.cache().instrument(&instrument.id()).is_none()
                && let Err(e) = data_sender.send(DataEvent::Data(instrument.into()))
            {
                log::warn!("Failed to publish IB order or fill instrument: {e}");
            }
        }

        // IB reports one BAG contract ID for every combo on an exchange, so the legs identify
        // the spread
        let mut loaded = AHashSet::new();
        let deadline = tokio::time::Instant::now() + timeout_dur;

        for contract in contracts
            .iter()
            .filter(|contract| contract.security_type == Some(SecurityType::Spread))
        {
            let legs: Vec<_> = contract
                .combo_legs
                .iter()
                .map(|leg| (leg.contract_id, leg.ratio, leg.action))
                .collect();

            if !loaded.insert(legs) {
                continue;
            }

            if let Err(e) = self
                .publish_combo_instruments(client, contract, deadline)
                .await
            {
                log::warn!(
                    "Failed to load IB combo contract ID {}, its orders and fills cannot be reconciled: {e:#}",
                    contract.contract_id
                );
            }
        }
    }

    async fn publish_combo_instruments(
        &self,
        client: &Client,
        contract: &Contract,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        // IB serves contract details for the legs but not for a BAG itself
        for combo_leg in &contract.combo_legs {
            if self
                .instrument_provider
                .get_instrument_id_by_contract_id(combo_leg.contract_id)
                .is_none()
            {
                let leg_contract = Contract {
                    contract_id: combo_leg.contract_id,
                    exchange: Exchange::from(combo_leg.exchange.as_str()),
                    currency: ibapi::contracts::Currency::from(""),
                    ..Default::default()
                };

                self.instrument_provider
                    .get_instrument(client, &leg_contract)
                    .await?
                    .with_context(|| {
                        format!(
                            "IB returned no instrument for BAG leg {}",
                            combo_leg.contract_id
                        )
                    })?;
            }
        }

        let spread_id = self
            .instrument_provider
            .spread_instrument_id_with_cached_definitions(contract, Some(&self.core.cache()))?;
        self.instrument_provider
            .fetch_spread_instrument_before(client, spread_id, false, None, deadline)
            .await?;
        let spread = self
            .instrument_provider
            .find(&spread_id)
            .with_context(|| format!("Spread instrument {spread_id} was not loaded"))?;
        let legs = parse_spread_instrument_id_to_legs(&spread_id)?;
        let data_sender = get_data_event_sender();

        for instrument in legs
            .iter()
            .filter_map(|(leg_id, _)| self.instrument_provider.find(leg_id))
            .chain(std::iter::once(spread))
        {
            if self.core.cache().instrument(&instrument.id()).is_none()
                && let Err(e) = data_sender.send(DataEvent::Data(instrument.into()))
            {
                log::warn!("Failed to publish IB spread instrument: {e}");
            }
        }

        Ok(())
    }

    // Startup reconciliation recovers a venue position only when its instrument is in the
    // cache, which the data client fills from its own load set alone.
    pub(super) async fn publish_position_instruments(
        &self,
        client: &Client,
        contracts: Vec<Contract>,
    ) {
        let data_sender = get_data_event_sender();

        // TWS can leave a contract details request unanswered for ever, also during an outage,
        // so connect waits for all positions within one request timeout. The mass status after
        // it fails on an unresolved position anyway
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.request_timeout);
        let count = contracts.len();

        for (index, contract) in contracts.into_iter().enumerate() {
            let Ok(resolved) = tokio::time::timeout_at(
                deadline,
                self.instrument_provider
                    .get_position_instrument(client, &contract),
            )
            .await
            else {
                log::warn!(
                    "Timeout requesting contract details for IB position contract ID {}; {} positions cannot be reconciled",
                    contract.contract_id,
                    count - index,
                );
                break;
            };
            let instrument = match resolved {
                Ok(Some(instrument)) => instrument,
                Ok(None) => {
                    log::warn!(
                        "Cannot resolve instrument for IB position contract ID {}, its position cannot be reconciled",
                        contract.contract_id
                    );
                    continue;
                }
                Err(e) => {
                    log::warn!(
                        "Failed to resolve instrument for IB position contract ID {}, its position cannot be reconciled: {e:#}",
                        contract.contract_id
                    );
                    continue;
                }
            };

            if self.core.cache().instrument(&instrument.id()).is_some() {
                continue;
            }

            if let Err(e) = data_sender.send(DataEvent::Data(instrument.into())) {
                log::warn!("Failed to publish IB position instrument: {e}");
            }
        }
    }

    pub(super) fn resolve_contract_for_instrument(
        instrument_id: InstrumentId,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
    ) -> anyhow::Result<ibapi::contracts::Contract> {
        if let Some((_, contract_id, owner)) =
            instrument_provider.conflicting_occ_execution_owner(instrument_id)
        {
            anyhow::bail!(
                "Cannot submit {instrument_id}: IB contract ID {contract_id} is reported under {owner}",
            );
        }
        let contract = instrument_provider
            .resolve_contract_for_instrument(instrument_id)
            .context("Failed to convert instrument ID to IB contract")?;
        anyhow::ensure!(
            contract.security_type.is_some(),
            "IB order contract for {instrument_id} has no security type",
        );
        Ok(contract)
    }

    pub(super) fn validate_cached_occ_listings(&self) {
        let cache = self.core.cache();
        let positions = cache.positions_open(None, None, None, Some(&self.core.account_id), None);
        let position_ids = positions.iter().map(|position| position.instrument_id);
        let orders = cache.orders_refs(None, None, None, None, None);
        let order_ids = orders
            .iter()
            .filter(|order| {
                (order.is_open() || order.is_inflight())
                    && order
                        .account_id()
                        .is_none_or(|id| id == self.core.account_id)
                    && cache
                        .client_id(&order.client_order_id())
                        .is_none_or(|id| *id == self.core.client_id)
            })
            .map(|order| order.instrument_id());
        let mut validated = AHashSet::new();

        for instrument_id in position_ids.chain(order_ids) {
            if validated.insert(instrument_id)
                && let Some((id, contract_id, owner)) = self
                    .instrument_provider
                    .conflicting_occ_execution_owner(instrument_id)
            {
                log::warn!(
                    "Cannot reconcile cached IB exposure for {id}: contract ID {contract_id} is reported under {owner}"
                );
            }
        }
    }

    pub(super) fn contract_with_order_exchange_param(
        mut contract: ibapi::contracts::Contract,
        params: Option<&nautilus_core::Params>,
    ) -> anyhow::Result<ibapi::contracts::Contract> {
        let Some(params) = params else {
            return Ok(contract);
        };

        let Some(exchange_value) = params.get("exchange") else {
            return Ok(contract);
        };

        let Some(exchange) = exchange_value.as_str() else {
            anyhow::bail!("`exchange` order param must be a string");
        };

        if exchange.is_empty() {
            return Ok(contract);
        }

        contract.exchange = ibapi::contracts::Exchange::from(exchange);
        Ok(contract)
    }

    /// Records an order whose submission is under way, so a cancel that arrives before the
    /// order is tracked stops its submission.
    pub(super) fn register_awaiting_submission(
        client_order_id: ClientOrderId,
        submission: AwaitingSubmission,
        orders: &OrderTracker,
    ) -> anyhow::Result<()> {
        orders
            .lock()?
            .awaiting_submission
            .insert(client_order_id, submission);

        Ok(())
    }

    /// Moves an order from awaiting submission into tracking, in one step so a cancel finds it
    /// in one or the other. Returns `false`, tracking nothing, when a cancel already took it.
    pub(super) fn track_awaiting_submission(
        ib_order_id: i32,
        order: TrackedOrder,
        orders: &OrderTracker,
    ) -> anyhow::Result<bool> {
        let mut state = orders.lock()?;
        if state
            .take_awaiting_submission(order.client_order_id)
            .is_none()
        {
            return Ok(false);
        }

        anyhow::ensure!(
            state
                .pending_terminal_sharing(
                    Some(ib_order_id),
                    Some(order.client_order_id),
                    order.perm_id
                )
                .is_none(),
            "IB order ID {ib_order_id} is pending terminal recovery"
        );
        state.track_order(ib_order_id, order);
        Ok(true)
    }

    /// Moves every order of a list from awaiting submission into tracking, in one step, or none
    /// of them when a cancel already took any. Returns the orders a cancel took; when there are
    /// any, the others leave awaiting submission too, for the caller to deny.
    pub(super) fn track_awaiting_order_list(
        tracked: Vec<(i32, TrackedOrder)>,
        orders: &OrderTracker,
    ) -> anyhow::Result<Vec<ClientOrderId>> {
        let mut state = orders.lock()?;
        let canceled: Vec<_> = tracked
            .iter()
            .map(|(_, order)| order.client_order_id)
            .filter(|client_order_id| !state.awaiting_submission.contains_key(client_order_id))
            .collect();

        for (_, order) in &tracked {
            state.take_awaiting_submission(order.client_order_id);
        }

        if canceled.is_empty() {
            for (ib_order_id, order) in &tracked {
                anyhow::ensure!(
                    state
                        .pending_terminal_sharing(
                            Some(*ib_order_id),
                            Some(order.client_order_id),
                            order.perm_id
                        )
                        .is_none(),
                    "IB order ID {ib_order_id} is pending terminal recovery"
                );
            }

            for (ib_order_id, order) in tracked {
                state.track_order(ib_order_id, order);
            }
        }

        Ok(canceled)
    }

    /// Sends `OrderCanceled` for an order a cancel took while it awaited submission, so it
    /// never reached IB.
    pub(super) fn send_awaiting_order_canceled(
        client_order_id: ClientOrderId,
        submission: AwaitingSubmission,
        account_id: AccountId,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_event: UnixNanos,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let event = OrderCanceled::new(
            submission.trader_id,
            submission.strategy_id,
            submission.instrument_id,
            client_order_id,
            UUID4::new(),
            ts_event,
            ts_event,
            false,
            None,
            Some(account_id),
            None,
            causation_id,
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Canceled(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order canceled event: {e}"))
    }

    pub(super) fn cache_recovered_order_tracking(
        ib_order_id: i32,
        target_order: &OrderAny,
        orders: &OrderTracker,
    ) -> anyhow::Result<()> {
        let client_order_id = target_order.client_order_id();
        // Publish the raw IB route only after the recovered identity is complete.
        let mut state = orders.lock()?;

        let perm_id = target_order
            .venue_order_id()
            .and_then(|id| IbOrderSelector::from_venue_order_id(&id).ok())
            .and_then(|selector| match selector {
                IbOrderSelector::PermId(id) => Some(id),
                _ => None,
            })
            .unwrap_or(0);

        // A delayed open-order snapshot can come back after live tracking has closed the order
        if let Some((_, pending)) =
            state.pending_terminal_sharing(Some(ib_order_id), Some(client_order_id), perm_id)
        {
            anyhow::ensure!(
                pending.client_order_id == client_order_id
                    && (perm_id == 0 || pending.perm_id == 0 || pending.perm_id == perm_id),
                "IB order ID {ib_order_id} is pending terminal recovery"
            );
            return Ok(());
        }

        if state
            .terminal_orders
            .get(&ib_order_id)
            .is_some_and(|order| {
                order.client_order_id == client_order_id
                    && (order.perm_id == 0 || perm_id == 0 || order.perm_id == perm_id)
            })
        {
            return Ok(());
        }

        if let Some(existing) = state.venue_order_id_map.get(&ib_order_id).copied()
            && existing != client_order_id
        {
            let parent = state.group_for_client(client_order_id);
            anyhow::ensure!(
                parent.is_some() && parent == state.group_for_client(existing),
                "IB order ID {ib_order_id} is already mapped to client order {existing}"
            );
            state
                .auxiliary_orders
                .entry(client_order_id)
                .or_insert_with(|| TrackedOrder {
                    client_order_id: target_order.client_order_id(),
                    trader_id: target_order.trader_id(),
                    strategy_id: target_order.strategy_id(),
                    instrument_id: target_order.instrument_id(),
                    order_side: target_order.order_side(),
                    order_type: target_order.order_type(),
                    acknowledged: true,
                    acceptance_sent: target_order.ts_accepted().is_some(),
                    avg_px: None,
                    pending_cancel: false,
                    pending_cancel_command_id: None,
                    pending_cancel_ambiguous: false,
                    pending_cleanup_cancel: false,
                    pending_modify: None,
                    api_pending_seen: false,
                    cancel_unconfirmed: false,
                    unconfirmed_cancel_rejected: false,
                    perm_id,
                    spread_fill_ids: ahash::AHashSet::new(),
                    last_update: None,
                    inactive_since: None,
                    last_status: None,
                    pending: None,
                    modify_echoed_at: None,
                    modify_echoed_command_id: None,
                    presence_check_at: None,
                    status_check_failed: false,
                    deferred_open_order: None,
                    fill_seen: false,
                    filled: target_order.filled_qty().as_decimal(),
                    filled_trade_ids: target_order.trade_ids().into_iter().copied().collect(),
                    live_fills: Vec::new(),
                    terminal_pending: None,
                });

            return Ok(());
        }

        state.order_id_map.insert(client_order_id, ib_order_id);
        state.terminal_orders.remove(&ib_order_id);

        if let Some(parent) = target_order.parent_order_id()
            && !state.active_orders.contains_key(&ib_order_id)
        {
            state.restored_parents.insert(ib_order_id, parent);
        }
        state
            .active_orders
            .entry(ib_order_id)
            .or_insert_with(|| TrackedOrder {
                client_order_id: target_order.client_order_id(),
                trader_id: target_order.trader_id(),
                strategy_id: target_order.strategy_id(),
                instrument_id: target_order.instrument_id(),
                order_side: target_order.order_side(),
                order_type: target_order.order_type(),
                acknowledged: true,
                acceptance_sent: target_order.ts_accepted().is_some(),
                avg_px: None,
                pending_cancel: false,
                pending_cancel_command_id: None,
                pending_cancel_ambiguous: false,
                pending_cleanup_cancel: false,
                pending_modify: None,
                api_pending_seen: false,
                cancel_unconfirmed: false,
                unconfirmed_cancel_rejected: false,
                perm_id,
                spread_fill_ids: ahash::AHashSet::new(),
                last_update: Some((
                    target_order.quantity(),
                    target_order.price(),
                    target_order.trigger_price(),
                )),
                inactive_since: None,
                last_status: None,
                pending: None,
                modify_echoed_at: None,
                modify_echoed_command_id: None,
                presence_check_at: None,
                status_check_failed: false,
                deferred_open_order: None,
                fill_seen: false,
                filled: target_order.filled_qty().as_decimal(),
                filled_trade_ids: target_order.trade_ids().into_iter().copied().collect(),
                live_fills: Vec::new(),
                terminal_pending: None,
            });

        state
            .venue_order_id_map
            .insert(ib_order_id, client_order_id);

        Ok(())
    }

    pub(super) fn get_tracked_order_context(
        ib_order_id: i32,
        orders: &OrderTracker,
    ) -> anyhow::Result<Option<TrackedOrder>> {
        let state = orders.lock()?;
        Ok(state.order(ib_order_id).cloned())
    }

    pub(super) fn remove_order_tracking(
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        orders: &OrderTracker,
    ) -> anyhow::Result<()> {
        let mut state = orders.lock()?;
        anyhow::ensure!(
            state.pending_terminal(ib_order_id).is_none(),
            "IB order ID {ib_order_id} is pending terminal recovery"
        );
        state.order_id_map.remove(&client_order_id);
        state.venue_order_id_map.remove(&ib_order_id);
        state.active_orders.remove(&ib_order_id);
        state.terminal_orders.remove(&ib_order_id);
        state.list_entries.remove(&ib_order_id);
        state.list_entry_ends.remove(&ib_order_id);
        state.restored_parents.remove(&ib_order_id);
        state.step_unconfirmed(UnconfirmedTrackerEvent::OrderClosed(ib_order_id));

        Ok(())
    }
}

impl ExecutionSession {
    pub(super) fn emit_order_accepted_if_needed(
        &self,
        ib_order_id: i32,
        venue_order_id: VenueOrderId,
        ts_event: UnixNanos,
    ) -> anyhow::Result<bool> {
        let mut state = self.orders.lock()?;

        let Some(context) = state.active_orders.get_mut(&ib_order_id) else {
            return Ok(false);
        };

        self.emit_order_accepted_and_replay(context, venue_order_id, ts_event, ts_event)
    }

    pub(super) fn emit_order_accepted_for_fill_if_needed(
        &self,
        ib_order_id: i32,
        venue_order_id: VenueOrderId,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;

        if let Some(context) = state
            .active_orders
            .get_mut(&ib_order_id)
            .filter(|order| order.terminal_pending.is_none())
        {
            self.emit_order_accepted_and_replay(context, venue_order_id, ts_event, ts_init)?;
        } else if let Some(context) = state.order_mut(ib_order_id) {
            self.emit_order_accepted(context, venue_order_id, ts_event)?;
        }
        Ok(())
    }

    pub(super) fn emit_order_accepted(
        &self,
        context: &mut TrackedOrder,
        venue_order_id: VenueOrderId,
        ts_event: UnixNanos,
    ) -> anyhow::Result<bool> {
        if context.acceptance_sent {
            return Ok(false);
        }

        let event = OrderAccepted::new(
            context.trader_id,
            context.strategy_id,
            context.instrument_id,
            context.client_order_id,
            venue_order_id,
            self.account_id,
            UUID4::new(),
            ts_event,
            ts_event,
            false,
            None,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Accepted(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order accepted event: {e}"))?;
        context.acknowledged = true;
        context.acceptance_sent = true;

        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use ibapi::contracts::{Contract, Exchange};
    use nautilus_core::Params;
    use rstest::rstest;
    use serde_json::Value;

    use super::*;

    fn contract_with_exchange(exchange: &str) -> Contract {
        Contract {
            exchange: Exchange::from(exchange),
            ..Default::default()
        }
    }

    #[rstest]
    fn test_contract_with_order_exchange_param_overrides_exchange() {
        let contract = contract_with_exchange("SMART");
        let params =
            Params::new([("exchange".to_string(), Value::String("IEX".to_string()))].into());

        let updated = InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
            contract.clone(),
            Some(&params),
        )
        .unwrap();

        assert_eq!(updated.exchange.as_str(), "IEX");
        assert_eq!(contract.exchange.as_str(), "SMART");
    }

    #[rstest]
    fn test_contract_with_order_exchange_param_keeps_contract_without_exchange() {
        let contract = contract_with_exchange("SMART");
        let params = Params::empty();

        let updated = InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
            contract,
            Some(&params),
        )
        .unwrap();

        assert_eq!(updated.exchange.as_str(), "SMART");
    }

    #[rstest]
    fn test_contract_with_order_exchange_param_keeps_contract_with_empty_exchange() {
        let contract = contract_with_exchange("SMART");
        let params = Params::new([("exchange".to_string(), Value::String(String::new()))].into());

        let updated = InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
            contract,
            Some(&params),
        )
        .unwrap();

        assert_eq!(updated.exchange.as_str(), "SMART");
    }

    #[rstest]
    fn test_contract_with_order_exchange_param_rejects_non_string_exchange() {
        let contract = contract_with_exchange("SMART");
        let params = Params::new([("exchange".to_string(), Value::Bool(true))].into());

        let err = InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
            contract,
            Some(&params),
        )
        .unwrap_err();

        assert!(err.to_string().contains("must be a string"));
    }
}
