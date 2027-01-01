// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Presence checks of an order in IB's lists and the terminal events inferred from them.

use super::*;

/// What a presence check does besides inferring a terminal event from what IB lists.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CheckKind {
    /// Accept an unaccepted order IB lists working.
    pub(super) accept_listed: bool,
    /// A notice says TWS holds the new order for a precaution, which a listing of it as
    /// `ApiPending` confirms.
    pub(super) precaution: bool,
    /// A terminal status started it, so it reads the completed orders for a while and runs
    /// whatever started a check of the order lately.
    pub(super) terminal: bool,
    /// It repeats a check of the same status that failed.
    pub(super) retry: bool,
    /// A cancelled status started it, so a completed record that says the order was rejected still
    /// gives `OrderCanceled`.
    pub(super) canceled: bool,
    /// An explicit cancel refusal settles the cancel if both order lists omit it.
    pub(super) cancel_refused: bool,
    /// A refusal that can mean nothing but the order, which TWS has not worked, started it, so
    /// the order is rejected while TWS's lost link leaves IB's lists unreadable.
    pub(super) refused: bool,
}

/// A refusal of the strategy's cancel that a presence check settles.
#[derive(Clone, Copy)]
pub(super) struct CancelRejection {
    pub(super) reason: Ustr,
    pub(super) ts_init: UnixNanos,
    /// [`TrackedOrder::cancels_sent`] when the refusal was read.
    pub(super) cancels_sent: u32,
}

/// How long after a presence check without a rejection reason started for an order another one
/// is held back, as the repeated notices of one order, and the checks' own reads, can each
/// start one. A policy.
const PRESENCE_CHECK_COOLDOWN: Duration = Duration::from_secs(5);

impl ExecutionSession {
    // Starts a presence check for the order, unless it carries no rejection reason, rejection
    // notice, cancel to settle, or acceptance, follows no terminal status, retries no failed
    // check, and another started within `PRESENCE_CHECK_COOLDOWN`
    #[allow(clippy::too_many_arguments)] // The check's arguments are the notice's context.
    pub(super) fn request_presence_check(
        &self,
        venue_ctx: &NoticeVenueContext,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection_reason: Option<Ustr>,
        rejection_notice: Option<Ustr>,
        completed_within: Duration,
        cancel_rejection: Option<CancelRejection>,
        kind: CheckKind,
    ) {
        // Only a check an advisory notice or a status that proves nothing started is held back:
        // one that can reject the order, follow a rejection notice, settle a cancel, accept the
        // order, follow a terminal status, or retry a failed check must run
        if rejection_reason.is_none()
            && rejection_notice.is_none()
            && cancel_rejection.is_none()
            && !kind.accept_listed
            && !kind.terminal
            && !kind.retry
        {
            let now = tokio::time::Instant::now();
            let Ok(mut state) = self.orders.lock() else {
                log::error!("Order {client_order_id} presence check could not lock tracking");
                return;
            };

            if let Some(order) = state.active_orders.get_mut(&ib_order_id) {
                if order.presence_check_at.is_some_and(|started| {
                    now.saturating_duration_since(started) < PRESENCE_CHECK_COOLDOWN
                }) {
                    log::debug!(
                        "Order {client_order_id} was checked within {} s; not checking again",
                        PRESENCE_CHECK_COOLDOWN.as_secs()
                    );
                    return;
                }
                order.presence_check_at = Some(now);
            }
        }

        self.spawn_order_presence_check(
            venue_ctx,
            ib_order_id,
            client_order_id,
            rejection_reason,
            rejection_notice,
            completed_within,
            cancel_rejection,
            kind,
        );
    }

    #[allow(clippy::too_many_arguments)] // The check's arguments are the notice's context.
    pub(super) fn spawn_order_presence_check(
        &self,
        venue_ctx: &NoticeVenueContext,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection_reason: Option<Ustr>,
        rejection_notice: Option<Ustr>,
        completed_within: Duration,
        cancel_rejection: Option<CancelRejection>,
        kind: CheckKind,
    ) {
        let client = Arc::clone(&venue_ctx.client);
        let timeout_dur = Duration::from_secs(venue_ctx.request_timeout_secs);
        let cancellation = venue_ctx.cancellation.child_token();
        let session = self.clone();

        let future = async move {
            tokio::select! {
                () = session.check_order_presence(&client, ib_order_id, client_order_id, rejection_reason, rejection_notice, completed_within, cancel_rejection, kind, timeout_dur) => {}
                () = cancellation.cancelled() => {}
            }
        };

        if let Err(e) = venue_ctx.tasks.spawn(future) {
            log::warn!("Skipping IB order presence check after shutdown began: {e}");
        }
    }

    // Looks the order up at IB after a venue notice and emits the terminal event inferred from
    // its completed status, or from its absence, so the engine does not hold a dead order as
    // working. The completed orders are read again until `completed_within` has passed.
    #[allow(clippy::too_many_arguments)] // Venue resolution shares the notice context.
    async fn check_order_presence(
        &self,
        client: &Arc<Client>,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection_reason: Option<Ustr>,
        mut rejection_notice: Option<Ustr>,
        completed_within: Duration,
        cancel_rejection: Option<CancelRejection>,
        kind: CheckKind,
        timeout_dur: Duration,
    ) {
        let Ok(tracked_perm_id) = self.orders.lock().map(|state| {
            state
                .active_orders
                .get(&ib_order_id)
                .map_or(0, |order| order.perm_id)
        }) else {
            log::error!("Order {client_order_id} presence check could not lock tracking");
            return;
        };

        // A completed record can carry client and order ID 0, so a known permanent ID finds it
        let selector = if tracked_perm_id > 0 {
            IbOrderSelector::PermId(tracked_perm_id)
        } else {
            IbOrderSelector::OrderId(ib_order_id)
        };

        // Only a complete answer proves absence: a reply cut short must leave the order working
        // rather than reject it
        let lookup = tokio::time::timeout(
            timeout_dur.saturating_add(completed_within),
            selector.find(client, completed_within),
        )
        .await;

        self.note_check_read(ib_order_id, client_order_id, matches!(lookup, Ok(Ok(_))));

        let completed = match lookup {
            Ok(Ok(OrderLookup::Working { order, status })) => {
                let perm_id = status
                    .as_ref()
                    .map(|status| status.perm_id)
                    .or_else(|| order.as_ref().map(|order| order.order.perm_id))
                    .filter(|&perm_id| perm_id > 0)
                    .unwrap_or(0);

                if (status.as_ref().is_some_and(|status| status.filled > 0.0)
                    || order
                        .as_ref()
                        .is_some_and(|order| order.order.filled_quantity > 0.0))
                    && let Ok(mut state) = self.orders.lock()
                {
                    state.record_fill_seen(ib_order_id);
                }
                let listed = status
                    .map(|status| status.status)
                    .or_else(|| order.map(|order| order.order_state.status));

                // A cancel the notice left unsettled is refused once IB lists the order working
                // and not cancelling
                if let Some(rejection) = cancel_rejection
                    && listed != Some(OrderStatusKind::PendingCancel)
                {
                    self.reject_strategy_cancel(ib_order_id, client_order_id, rejection);
                } else {
                    log::debug!("Order {client_order_id} remains open at the venue after notice");
                }

                // IB lists the order working, so it was created, though its status did not say
                // so: a status the library cannot read is settled by the listing
                if kind.accept_listed {
                    self.accept_listed_order(ib_order_id, client_order_id, perm_id);
                }

                if kind.precaution
                    && listed == Some(OrderStatusKind::ApiPending)
                    && let Some(reason) = rejection_reason
                {
                    // Boxed, or the cancel's writes grow every future that checks an order
                    Box::pin(self.handle_precaution_held_order(
                        client,
                        ib_order_id,
                        client_order_id,
                        reason,
                        timeout_dur,
                    ))
                    .await;
                }
                return;
            }
            Ok(Ok(OrderLookup::Finished { order, status })) => {
                let order = completed_order_data(order);
                // The completed record names a rejection when no live rejection notice did, unless
                // a cancelled status started the check: the order was cancelled
                if !kind.canceled {
                    rejection_notice = rejection_notice
                        .or_else(|| parse::completed_rejection_reason(&order).map(Ustr::from));
                }
                self.recover_listed_fills(ib_order_id, &order, true, &status.status, status.filled);
                Some((status.status, order.order.perm_id, status.filled))
            }
            Ok(Ok(OrderLookup::NotFound)) => {
                if kind.cancel_refused
                    && let Some(rejection) = cancel_rejection
                {
                    self.reject_strategy_cancel(ib_order_id, client_order_id, rejection);
                }
                None
            }
            // IB's lists stay unreadable until the link is back, so the refusal stands alone
            Ok(Err(e)) if kind.refused && e.is::<OrderListingLinkLost>() => {
                log::warn!("Cannot check IB's lists for {client_order_id}, rejecting it: {e}");
                None
            }
            Ok(Err(e)) if e.is::<OrderListingLinkLost>() => {
                log::debug!("Deferring IB presence check for {client_order_id}: {e}");
                return;
            }
            Ok(Err(e)) => {
                log::warn!(
                    "Presence check for {client_order_id} could not read IB orders, leaving it working: {e}"
                );
                self.reject_cancel_when_check_fails(ib_order_id, client_order_id, cancel_rejection);
                return;
            }
            Err(_) => {
                log::warn!(
                    "Presence check for {client_order_id} timed out reading IB orders, leaving it working"
                );
                self.reject_cancel_when_check_fails(ib_order_id, client_order_id, cancel_rejection);
                return;
            }
        };

        self.emit_inferred_terminal_event(
            completed,
            rejection_reason,
            rejection_notice,
            ib_order_id,
            client_order_id,
        );
    }

    // TWS does not send an order it holds for a precaution until someone transmits it there. The
    // adapter cancels it and rejects it with TWS's `reason` once TWS confirms the cancel. A fill,
    // a working status, or the strategy's own cancel that comes first stands
    async fn handle_precaution_held_order(
        &self,
        client: &Client,
        order_id: i32,
        client_order_id: ClientOrderId,
        reason: Ustr,
        timeout: Duration,
    ) {
        let held = |state: &OrderTrackerState| {
            !state.shows_fill(order_id)
                && state.active_orders.get(&order_id).is_some_and(|order| {
                    order.client_order_id == client_order_id && !order.transmitted()
                })
        };
        {
            let Ok(mut state) = self.orders.lock() else {
                log::error!("Order {client_order_id} precaution could not lock tracking");
                return;
            };
            let cancel_pending = state
                .active_orders
                .get(&order_id)
                .is_some_and(|order| order.pending_cancel || order.pending_cleanup_cancel);

            if !held(&state) || cancel_pending {
                return;
            }

            // The confirmed cancel of an order with a reason here rejects it with that reason, the
            // first notice's
            state.list_cancel_reasons.entry(order_id).or_insert(reason);
        }
        log::warn!(
            "TWS holds order {client_order_id} for a precaution and has not sent it, so it is canceled (turn on \"Bypass Order Precautions for API Orders\" in TWS, Global Configuration > API > Precautions): {reason}"
        );
        let ib_order_ids = self.tracked_ib_order_ids(&[order_id]);
        let failed = self
            .send_cleanup_cancels(client, &[order_id], &ib_order_ids, timeout, held)
            .await;

        if !failed.is_empty() {
            log::error!(
                "Order {client_order_id} is still held in TWS: transmit or discard it there"
            );
        }
        // Without a cancel sent, the order is not rejected for this notice later
        if let Ok(mut state) = self.orders.lock()
            && state
                .active_orders
                .get(&order_id)
                .is_some_and(|order| !order.pending_cleanup_cancel)
        {
            state.list_cancel_reasons.remove(&order_id);
        }
    }

    // Records whether the last presence check of the order could read IB's lists, so a status
    // whose check failed is read again when it repeats
    fn note_check_read(&self, ib_order_id: i32, client_order_id: ClientOrderId, read: bool) {
        if let Ok(mut state) = self.orders.lock()
            && let Some(order) = state
                .active_orders
                .get_mut(&ib_order_id)
                .filter(|order| order.client_order_id == client_order_id)
        {
            order.status_check_failed = !read;
        }
    }

    // Accepts an order the check found working, when Nautilus has not accepted it
    fn accept_listed_order(&self, ib_order_id: i32, client_order_id: ClientOrderId, perm_id: i64) {
        let Ok(mut state) = self.orders.lock() else {
            log::error!("Order {client_order_id} acceptance could not lock tracking");
            return;
        };

        let Some(order) = state
            .active_orders
            .get_mut(&ib_order_id)
            .filter(|order| order.client_order_id == client_order_id && !order.acknowledged)
        else {
            return;
        };

        if order.perm_id == 0 && perm_id > 0 {
            order.perm_id = perm_id;
        }
        let ts_init = self.clock.get_time_ns();
        let venue_order_id = ib_venue_order_id(ib_order_id, perm_id);
        if let Err(e) = self.emit_order_accepted_and_replay(order, venue_order_id, ts_init, ts_init)
        {
            log::error!("Cannot accept IB order {client_order_id} that IB lists working: {e}");
        }
    }

    // Rejects the strategy's cancel of an order, when the one the refusal answers is still
    // pending, and ends the request
    pub(super) fn reject_strategy_cancel(
        &self,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection: CancelRejection,
    ) {
        let Ok(mut state) = self.orders.lock() else {
            log::error!("Order {client_order_id} cancel rejection could not lock tracking");
            return;
        };

        if !state.active_orders.get(&ib_order_id).is_some_and(|order| {
            order.client_order_id == client_order_id
                && order.pending_cancel
                && order.cancels_sent == rejection.cancels_sent
                && !order.keeps_unconfirmed_cancel()
        }) {
            return;
        }
        self.perform_unconfirmed_effect(
            &mut state,
            UnconfirmedEffect::EmitCancelRejected {
                order_id: ib_order_id,
                reason: rejection.reason.to_string(),
            },
            rejection.ts_init,
        );

        if let Some(order) = state.active_orders.get_mut(&ib_order_id) {
            order.close_unsent_request(OrderRequest::Cancel);
        }
    }

    // Rejects the strategy's cancel when the check that was to settle it could not read IB's
    // lists, as nothing then says the cancel is in flight
    fn reject_cancel_when_check_fails(
        &self,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        cancel_rejection: Option<CancelRejection>,
    ) {
        if let Some(rejection) = cancel_rejection {
            self.reject_strategy_cancel(ib_order_id, client_order_id, rejection);
        }
    }

    // Emits the terminal event inferred from an order's listed status, and evicts its tracking.
    pub(in crate::execution) fn emit_inferred_terminal_event(
        &self,
        listed: Option<(OrderStatusKind, i64, f64)>,
        rejection_reason: Option<Ustr>,
        rejection_notice: Option<Ustr>,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
    ) {
        let Ok(mut state) = self.orders.lock() else {
            log::error!("Order {client_order_id} absent-order resolution could not lock tracking");
            return;
        };

        if listed.as_ref().is_some_and(|(_, _, filled)| *filled > 0.0)
            && let Some(order) = state
                .active_orders
                .get_mut(&ib_order_id)
                .filter(|order| order.client_order_id == client_order_id)
        {
            order.fill_seen = true;
        }

        // A terminal order may already have closed while the query was in flight
        let Some(tracked) = state.active_orders.get(&ib_order_id).filter(|order| {
            order.client_order_id == client_order_id && order.terminal_pending.is_none()
        }) else {
            log::debug!(
                "Order {client_order_id} is no longer active; absent-order resolution done"
            );
            return;
        };

        if tracked.keeps_unconfirmed_cancel()
            && listed.as_ref().is_none_or(|(status, perm_id, _)| {
                *status == OrderStatusKind::ApiCancelled && *perm_id == 0
            })
        {
            log::debug!(
                "IB lists no end of order {client_order_id}, which TWS can still send; it is left open"
            );
            return;
        }

        // The check took its reason while the order was unaccepted
        let rejection_reason = rejection_reason.filter(|_| !tracked.acknowledged);
        let event = Self::absent_order_terminal_event(
            listed,
            rejection_reason,
            rejection_notice,
            tracked,
            ib_order_id,
            self.account_id,
            get_atomic_clock_realtime().get_time_ns(),
        );

        // IB's lists show an order cancelled with its list as canceled even if it never worked
        let event = match (event, state.list_cancel_reasons.get(&ib_order_id)) {
            (Some(OrderEventAny::Canceled(_)), Some(&reason))
                if !tracked.acknowledged && !state.shows_fill(ib_order_id) =>
            {
                let ts_init = self.clock.get_time_ns();
                Some(OrderEventAny::Rejected(tracked.rejected(
                    self.account_id,
                    reason,
                    ts_init,
                    ts_init,
                    None,
                )))
            }
            (event, _) => event,
        };

        match event {
            Some(event) => {
                let rejection = match &event {
                    OrderEventAny::Rejected(event) => Some(event.reason),
                    _ => None,
                };

                if self.exec_sender.send(ExecutionEvent::Order(event)).is_err() {
                    log::error!(
                        "Failed to send inferred terminal event for absent order {client_order_id}"
                    );
                    return;
                }

                if let Some(reason) = rejection {
                    self.cancel_refused_list(&mut state, ib_order_id, client_order_id, &reason);
                }
                state.evict_terminal(client_order_id, ib_order_id);
            }
            None => {
                log::error!(
                    "Order {client_order_id} (IB order ID {ib_order_id}) is absent from open orders after a venue notice and completed orders gave no terminal status; venue state needs reconciliation"
                );
            }
        }
    }

    // Maps a completed-orders status for an absent order to the inferred terminal
    // event, or None when no event can be honestly inferred. An order absent from
    // completed orders too is rejected only when a notice before acceptance gives
    // the rejection reason. An order IB rejected after acceptance, which
    // `rejection_notice` names, is listed as canceled or inactive with nothing filled.
    pub(in crate::execution) fn absent_order_terminal_event(
        completed: Option<(OrderStatusKind, i64, f64)>,
        rejection_reason: Option<Ustr>,
        rejection_notice: Option<Ustr>,
        tracked: &TrackedOrder,
        ib_order_id: i32,
        account_id: AccountId,
        ts_init: UnixNanos,
    ) -> Option<OrderEventAny> {
        let rejected = |reason: Ustr| {
            OrderEventAny::Rejected(tracked.rejected(account_id, reason, ts_init, ts_init, None))
        };

        let Some((status, perm_id, filled)) = completed else {
            return rejection_reason.map(rejected);
        };

        let venue_order_id = ib_venue_order_id(ib_order_id, perm_id);

        match parse::listed_outcome(&status, filled, rejection_notice.as_deref()) {
            ListedOutcome::Rejected(reason) => Some(rejected(Ustr::from(reason))),
            ListedOutcome::Canceled => Some(OrderEventAny::Canceled(tracked.canceled(
                Some(venue_order_id),
                account_id,
                ts_init,
                ts_init,
                None,
            ))),
            ListedOutcome::Filled => {
                log::info!(
                    "Order {} completed as Filled after a venue notice; fills arrive through the update stream",
                    tracked.client_order_id
                );
                None
            }
            ListedOutcome::Open => {
                log::warn!(
                    "Order {} completed with status {} after a venue notice; no terminal event inferred",
                    tracked.client_order_id,
                    status.as_str()
                );
                None
            }
        }
    }
}
