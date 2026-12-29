// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Order notices, the refusals they carry, and orders reported inactive.

use super::*;

/// How long an order IB reports Inactive before accepting it waits for the rejection notice
/// that names the reason. On paper TWS the 201 notice followed the Inactive status by 4-19 ms
/// for orders refused at entry, by 28 ms for a FOK order on IDEALPRO, and by 697 ms for a
/// BTC/USD order on PAXOS, which the crypto venue refuses after the Inactive status.
const INACTIVE_NOTICE_TIMEOUT: Duration = Duration::from_secs(3);

/// Returns the level the adapter logs an informational notice at. ibapi already logs each
/// notice without a request ID, such as 2100 after an account updates snapshot ends, when it
/// broadcasts it on the notice stream.
fn informational_notice_log_level(notice: &Notice) -> log::Level {
    if notice.request_id.is_none() {
        log::Level::Debug
    } else {
        log::Level::Warn
    }
}

/// Whether a notice for an untracked order ID is a rejection of an order this client does not
/// know. IB follows a what-if analysis it refuses, or answers with a suggested size, with a 201
/// on the analysis's order ID, which the analysis already reads. A 201 can also arrive after
/// the order was rejected as inactive without a notice.
fn is_unknown_order_rejection(notice: &Notice, what_if: bool, terminal: bool) -> bool {
    notice.category() == NoticeCategory::OrderRejection && !what_if && !terminal
}

impl ExecutionSession {
    // Rejects with a generic reason each unaccepted order IB reported Inactive whose rejection
    // notice has not arrived within `INACTIVE_NOTICE_TIMEOUT`.
    pub(in crate::execution) fn flush_inactive_orders_without_notice(
        &self,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let expired: Vec<(i32, ClientOrderId)> = self
            .orders
            .lock()?
            .active_orders
            .iter()
            .filter(|(_, order)| {
                order.terminal_pending.is_none()
                    && !order.acknowledged
                    && order
                        .inactive_since
                        .is_some_and(|since| since.elapsed() >= INACTIVE_NOTICE_TIMEOUT)
            })
            .map(|(order_id, order)| (*order_id, order.client_order_id))
            .collect();

        for (order_id, client_order_id) in expired {
            if self.reject_tracked_order(order_id, client_order_id, INACTIVE_REASON, ts_init)? {
                log::warn!(
                    "Order {client_order_id} rejected: {INACTIVE_REASON} (no rejection notice within {INACTIVE_NOTICE_TIMEOUT:?})"
                );
            }
        }

        Ok(())
    }

    // The events of ibapi's global notice stream: a TWS notice, or an event the client observed
    pub(in crate::execution) fn handle_notice_event(
        &self,
        event: &NoticeEvent,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        match event {
            NoticeEvent::Notice(notice) => {
                self.handle_order_notice(notice, ts_init)?;

                if matches!(
                    notice.code,
                    CONNECTIVITY_RESTORED_DATA_LOST_CODE | CONNECTIVITY_RESTORED_DATA_KEPT_CODE
                ) {
                    self.recover_after_link_restore(false);
                }
                Ok(())
            }
            // The order update stream recovers orders after a transport reconnect
            NoticeEvent::Gap(gap @ Gap::Reconnected) => {
                self.step_unconfirmed_link()?;
                log::info!("IB transport reconnected: {gap}");
                Ok(())
            }
            // A lost notice can be the 1104 that names an order
            NoticeEvent::Gap(gap @ Gap::Lagged { .. }) => {
                log::error!("Received IB client event: {gap}");
                self.recover_after_link_restore(true);
                self.hand_over_pending_creation_orders(ts_init, "IB notices were lost")
            }
            NoticeEvent::Gap(gap) => {
                log::info!("IB client event: {gap}");
                Ok(())
            }
            // ibapi dropped a frame it could not decode, a sign the stream lost its framing
            NoticeEvent::DroppedFrame(frame) => {
                log::error!("IB client dropped a frame it could not handle: {frame}");
                Ok(())
            }
        }
    }

    pub(in crate::execution) fn handle_order_notice(
        &self,
        notice: &Notice,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let notice_is = UnconfirmedNoticeIs::of(notice);

        if notice_is == UnconfirmedNoticeIs::NamedPending {
            let Some(order_ids) = notice.pending_order_ids() else {
                return self.hand_over_pending_creation_orders(
                    ts_init,
                    &format!("Cannot read the order IDs of IB notice {notice}"),
                );
            };
            let tracked = self.step_unconfirmed_named(ts_init, |state| {
                order_ids
                    .into_iter()
                    .filter_map(|order_id| {
                        state
                            .active_orders
                            .get(&order_id)
                            .filter(|order| !order.keeps_unconfirmed_cancel())
                            .map(|order| (order_id, order.client_order_id))
                    })
                    .collect()
            })?;
            let mut state = self.orders.lock()?;

            for order_id in &tracked {
                if let Some(order) = state.active_orders.get_mut(order_id) {
                    order.note_notice(None);
                }
            }
            drop(state);
            log::warn!("IB has yet to create orders {tracked:?}: {notice}");
            return Ok(());
        }

        // ibapi applied the notice to its link state before delivering it
        if notice_is == UnconfirmedNoticeIs::Link {
            self.step_unconfirmed_link()?;
        }

        let Some(order_id) = notice.request_id else {
            Self::log_requestless_notice(notice);
            return Ok(());
        };

        let (meaning, order, what_if, terminal_client_order_id) = {
            let mut state = self.orders.lock()?;
            // The notice ends the request it settles, and the meaning it has for the order is
            // read before it does
            let meaning = Self::note_routed_notice(&mut state, notice, order_id);
            (
                meaning,
                state
                    .active_orders
                    .get(&order_id)
                    .filter(|order| order.terminal_pending.is_none())
                    .cloned(),
                state.what_if_order_ids.contains(&order_id),
                state
                    .active_orders
                    .get(&order_id)
                    .filter(|order| order.terminal_pending.is_some())
                    .or_else(|| state.terminal_orders.get(&order_id))
                    .map(|order| order.client_order_id),
            )
        };

        // A what-if analysis goes out under its tracked order's ID and reads its own notices
        let Some(order) = order.filter(|_| !what_if) else {
            return self.handle_untracked_order_notice(
                notice,
                order_id,
                what_if,
                terminal_client_order_id,
                ts_init,
            );
        };

        // Request errors need a presence check even when IB last held the order for a locate
        if meaning == Some(OrderMeaning::Unsettled)
            && order.locate_held()
            && notice.category() != NoticeCategory::RequestError
        {
            return self.handle_locate_order_notice(notice, notice_is, &order, order_id, ts_init);
        }

        let Some(meaning) = meaning else {
            Self::log_unrelated_notice(notice);
            return Ok(());
        };
        let client_order_id = order.client_order_id;

        match meaning {
            OrderMeaning::ModifyRefused { .. } => {
                self.emit_modify_rejected(&order, order_id, notice.message.as_str(), ts_init)?;
            }
            OrderMeaning::CancelRefused(_) => {
                return self.handle_cancel_refusal_notice(
                    notice,
                    order_id,
                    client_order_id,
                    ts_init,
                );
            }
            // The 202 of an order still tracked after a `Cancelled` status the library could not
            // read, a held order's discard or a cancel the status's check may have missed, cancels
            // it. It names no permanent ID, and a cleanup cancel's raw ID can be shared
            OrderMeaning::Cancelled { .. } => {
                let perm_id = order
                    .last_status
                    .as_ref()
                    .map(|status| status.perm_id)
                    .filter(|&perm_id| perm_id > 0);
                return self.confirm_order_canceled(order_id, perm_id, ts_init);
            }
            OrderMeaning::Rejected { .. } if order.acknowledged => {
                self.check_accepted_order_after_notice(notice, &order, order_id, false, ts_init);
            }
            OrderMeaning::Rejected { .. } => {
                if self.reject_tracked_order(
                    order_id,
                    client_order_id,
                    notice.message.as_str(),
                    ts_init,
                )? {
                    log::warn!("Order {} rejected: {}", client_order_id, notice.message);
                }
            }
            OrderMeaning::Unsettled if Self::refuses_hidden_modify(notice, &order) => {
                self.emit_modify_rejected_if_pending(
                    &order,
                    order_id,
                    notice.message.as_str(),
                    ts_init,
                )?;
            }
            OrderMeaning::Unsettled => {
                self.handle_unsettled_order_notice(notice, &order, order_id, ts_init)?;
            }
            OrderMeaning::Working {
                hold: Some(Hold::Locate),
            } => log::warn!("IB holds order {client_order_id} for a short-sale locate: {notice}"),
            OrderMeaning::Advisory => log::log!(
                informational_notice_log_level(notice),
                "Received IB order notice: {notice}"
            ),
            OrderMeaning::CancelInFlight => log::info!(
                "IB is cancelling order {client_order_id}; the cancel stays pending: {notice}"
            ),
            meaning => log::warn!(
                "IB notice for order {client_order_id} reads as {meaning:?} and changes nothing: {notice}"
            ),
        }

        Ok(())
    }

    // Whether a notice refuses the modify that a cancel hides in the order's slot, which
    // `order_meaning` cannot see. The cancel's own answer settles it.
    fn refuses_hidden_modify(notice: &Notice, order: &TrackedOrder) -> bool {
        let now = tokio::time::Instant::now();

        order.acknowledged
            && order.pending_modify.is_some()
            && order.open_request_at(now) == Some(OrderRequest::Cancel)
            && refuses_modify_under_cancel(notice, &order.order_context(now))
    }

    // Logs a notice with no request ID, which names no order
    fn log_requestless_notice(notice: &Notice) {
        match notice.category() {
            NoticeCategory::Cancellation => {
                log::debug!("Received IB order cancellation notice: {notice}");
            }
            NoticeCategory::Warning
            | NoticeCategory::SystemMessage
            | NoticeCategory::DataAdvisory => log::log!(
                informational_notice_log_level(notice),
                "Received IB order notice: {notice}"
            ),
            NoticeCategory::OrderRejection => {
                log::error!("Received request-less IB order rejection: {notice}");
            }
            NoticeCategory::OrderChangeRejection | NoticeCategory::Error => {
                log::error!("Received IB error notice: {notice}");
            }
            _ => log::warn!("Received unclassified IB order notice: {notice}"),
        }
    }

    // Logs a notice of a tracked order that concerns no order: a warning, or a connectivity or
    // data notice
    fn log_unrelated_notice(notice: &Notice) {
        match notice.category() {
            NoticeCategory::Warning
            | NoticeCategory::SystemMessage
            | NoticeCategory::DataAdvisory => log::log!(
                informational_notice_log_level(notice),
                "Received IB order notice: {notice}"
            ),
            _ => log::warn!("Received unclassified IB order notice: {notice}"),
        }
    }

    // Handles a notice whose request ID is no tracked order's: a held order's discard, a modify
    // refusal under request ID 0, or a notice of another request
    fn handle_untracked_order_notice(
        &self,
        notice: &Notice,
        order_id: i32,
        what_if: bool,
        terminal_client_order_id: Option<ClientOrderId>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        match notice.category() {
            NoticeCategory::Cancellation => {
                // Some TWS versions discard held orders without sending an OrderStatus
                if matches!(
                    notice.cancel_reply(),
                    Some(CancelReply::Cancelled { discarded: true })
                ) && order_id > 0
                {
                    return self.confirm_order_canceled(order_id, None, ts_init);
                }
                log::debug!("Received IB order cancellation notice: {notice}");
                return Ok(());
            }
            NoticeCategory::Warning
            | NoticeCategory::SystemMessage
            | NoticeCategory::DataAdvisory => {
                log::log!(
                    informational_notice_log_level(notice),
                    "Received IB order notice: {notice}"
                );
                return Ok(());
            }
            NoticeCategory::OrderRejection
            | NoticeCategory::OrderChangeRejection
            | NoticeCategory::Error => {}
            _ => {
                log::warn!("Received unclassified IB order notice: {notice}");
                return Ok(());
            }
        }

        // IB refuses a modify below the filled quantity with 355, and some modifies with 10242 or
        // 10318, under order ID 0, which names no order; with one request pending across the
        // orders and it a modify, the refusal is its
        if order_id == 0
            && REQUEST_ID_ZERO_CODES.contains(&notice.code)
            && self.refuse_sole_modify(notice, ts_init)?
        {
            return Ok(());
        }

        // The transport forwards every request-scoped error to the order update
        // stream; ids that do not resolve to a tracked order belong to data or
        // historical requests, or to what-if analyses, which read their own notices.
        if is_unknown_order_rejection(notice, what_if, terminal_client_order_id.is_some()) {
            log::warn!("Received IB rejection for unknown order ID {order_id}: {notice}");
        } else if let Some(client_order_id) = terminal_client_order_id {
            log::info!("Received IB notice for closed order {client_order_id}: {notice}");
        } else if what_if {
            log::debug!("Ignoring IB notice for what-if order ID {order_id}: {notice}");
        } else {
            log::debug!("Ignoring IB error notice for untracked request ID {order_id}: {notice}");
        }

        Ok(())
    }

    // Gives a notice under request ID 0 to the one order with a request open, when that request
    // is a modify the notice refuses. Returns whether it did.
    fn refuse_sole_modify(&self, notice: &Notice, ts_init: UnixNanos) -> anyhow::Result<bool> {
        let now = tokio::time::Instant::now();
        let mut state = self.orders.lock()?;
        let open: Vec<_> = state
            .active_orders
            .iter()
            .filter(|(order_id, _)| !state.what_if_order_ids.contains(order_id))
            .filter_map(|(order_id, order)| {
                order
                    .open_request_at(now)
                    .map(|request| (*order_id, request))
            })
            .collect();
        let [(order_id, OrderRequest::Modify)] = open.as_slice() else {
            return Ok(false);
        };
        let order_id = *order_id;
        let Some(order) = state.active_orders.get_mut(&order_id) else {
            return Ok(false);
        };
        let meaning = order_meaning(OrderFrame::Notice(notice), &order.order_context(now));

        if !matches!(meaning, Some(OrderMeaning::ModifyRefused { .. })) {
            return Ok(false);
        }
        order.note_notice(meaning.as_ref());
        let order = order.clone();
        drop(state);
        self.emit_modify_rejected(&order, order_id, notice.message.as_str(), ts_init)?;
        Ok(true)
    }

    // Handles a notice that proves nothing about an order: IB's order lists settle it
    fn handle_unsettled_order_notice(
        &self,
        notice: &Notice,
        order: &TrackedOrder,
        order_id: i32,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        // A held order's discard names no status, so it confirms the cancel itself
        if matches!(
            notice.cancel_reply(),
            Some(CancelReply::Cancelled { discarded: true })
        ) {
            return self.confirm_order_canceled(order_id, None, ts_init);
        }
        let client_order_id = order.client_order_id;

        // TWS answers a cancel so for seconds after an order finished, also when no status
        // showed the end
        if matches!(notice.cancel_reply(), Some(CancelReply::InState { .. })) {
            self.orders.lock()?.cancel_refused_order_ids.add(order_id);
        }

        if order.acknowledged {
            self.check_accepted_order_after_notice(
                notice,
                order,
                order_id,
                order.pending_cancel,
                ts_init,
            );
            return Ok(());
        }

        // An order IB lists nowhere is rejected with the notice as its reason when the notice
        // can be a rejection, and left as it is otherwise
        let reason = (notice.category() == NoticeCategory::OrderRejection
            || (matches!(
                notice.category(),
                NoticeCategory::Error | NoticeCategory::RequestError
            ) && notice.cancel_reply().is_none()))
        .then(|| Ustr::from(notice.message.as_str()));
        let Some(venue_ctx) = &self.venue else {
            if reason.is_some()
                && self.reject_tracked_order(
                    order_id,
                    client_order_id,
                    notice.message.as_str(),
                    ts_init,
                )?
            {
                log::warn!("Order {} rejected: {}", client_order_id, notice.message);
            }
            return Ok(());
        };

        // TWS holds a new order for a precaution until someone transmits or discards it
        let precaution = matches!(notice.code, 354 | 383)
            && !order.transmitted()
            && order.pending_modify.is_none()
            && order.pending != Some(OrderRequest::Modify);
        let level = if precaution {
            // The listing warns once it shows the order held
            log::Level::Info
        } else {
            log::Level::Warn
        };
        log::log!(
            level,
            "IB notice for submitted order {client_order_id}; checking whether IB lists it: {notice}"
        );
        // Without IB's lists the notice rejects only an order TWS has not started to work, and
        // only when it can mean no change in flight: a 321 can refuse a cancel
        let refused = refuses_new_order(notice)
            && !order.transmitted()
            && order.pending_modify.is_none()
            && order.pending != Some(OrderRequest::Modify)
            && !(notice.code == 321 && (order.pending_cancel || order.pending_cleanup_cancel));
        self.request_presence_check(
            venue_ctx,
            order_id,
            client_order_id,
            reason,
            None,
            Duration::ZERO,
            None,
            CheckKind {
                precaution,
                refused,
                ..CheckKind::default()
            },
        );
        Ok(())
    }

    // Checks whether IB lists an accepted order after a notice that does not settle it. An order
    // IB rejected after accepting it is listed as Cancelled, and the notice names the cause. With
    // a strategy cancel pending, the cancel is rejected when the check lists the order working
    // and not cancelling, and at once when the check cannot be made or fails. An explicit
    // refusal also settles the cancel if both lists omit the order.
    fn check_accepted_order_after_notice(
        &self,
        notice: &Notice,
        order: &TrackedOrder,
        order_id: i32,
        cancel_pending: bool,
        ts_init: UnixNanos,
    ) {
        let client_order_id = order.client_order_id;
        let rejection_notice = (notice.category() == NoticeCategory::OrderRejection)
            .then(|| Ustr::from(notice.message.as_str()));
        let cancel_rejection = cancel_pending.then(|| CancelRejection {
            reason: Ustr::from(notice.message.as_str()),
            ts_init,
            cancels_sent: order.cancels_sent,
        });
        log::warn!(
            "IB notice for accepted order {client_order_id} left non-terminal (venue state uncertain): {notice}"
        );

        if let Some(venue_ctx) = &self.venue {
            self.request_presence_check(
                venue_ctx,
                order_id,
                client_order_id,
                None,
                rejection_notice,
                COMPLETED_LOOKUP_WITHIN_ACCEPTED,
                cancel_rejection,
                CheckKind {
                    cancel_refused: matches!(
                        notice.cancel_reply(),
                        Some(CancelReply::InState { .. })
                    ),
                    ..CheckKind::default()
                },
            );
        } else if let Some(rejection) = cancel_rejection {
            self.reject_strategy_cancel(order_id, client_order_id, rejection);
        }
    }

    // Handles a notice that proves nothing while the last status held the order Inactive for a
    // locate. Notices that are no order's, such as a 202, a warning, or a data notice, only log.
    fn handle_locate_order_notice(
        &self,
        notice: &Notice,
        notice_is: UnconfirmedNoticeIs,
        order: &TrackedOrder,
        order_id: i32,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id;

        match notice.category() {
            // A cancel reply a later ibapi adds goes to the unconfirmed orders, whatever its
            // category
            _ if notice_is == UnconfirmedNoticeIs::CancelReplyUnmodeled => {}
            NoticeCategory::Cancellation => {
                // Some TWS versions discard held orders without sending an OrderStatus
                if notice_is == UnconfirmedNoticeIs::Discarded && order_id > 0 {
                    return self.confirm_order_canceled(order_id, None, ts_init);
                }
                log::debug!("Received IB order cancellation notice: {notice}");
                return Ok(());
            }
            NoticeCategory::Warning
            | NoticeCategory::SystemMessage
            | NoticeCategory::DataAdvisory => {
                log::log!(
                    informational_notice_log_level(notice),
                    "Received IB order notice: {notice}"
                );
                return Ok(());
            }
            NoticeCategory::OrderRejection
            | NoticeCategory::OrderChangeRejection
            | NoticeCategory::Error => {}
            _ => {
                log::warn!("Received unclassified IB order notice: {notice}");
                return Ok(());
            }
        }

        // These replies answer only cancels, never a modify, so the unconfirmed orders take them
        // first, whatever is pending
        if matches!(
            notice_is,
            UnconfirmedNoticeIs::CancelRefusal | UnconfirmedNoticeIs::CancelReplyUnmodeled
        ) {
            return self.handle_cancel_refusal_notice(notice, order_id, client_order_id, ts_init);
        }

        // A refused cancel or modify leaves the order as it was, accepted or not
        if order.acknowledged || notice.is_order_change_rejection() {
            return self.handle_accepted_order_notice(notice, order, order_id, ts_init);
        }

        // ibapi classifies a code it has not verified as informational or as an order
        // rejection as `Error`, and such a code does not prove IB refused the order, so only an
        // order IB lists nowhere is rejected
        if notice.category() == NoticeCategory::Error
            && let Some(venue_ctx) = &self.venue
        {
            log::warn!(
                "IB notice for submitted order {client_order_id}; checking whether IB lists it: {notice}"
            );
            self.spawn_order_presence_check(
                venue_ctx,
                order_id,
                client_order_id,
                Some(Ustr::from(notice.message.as_str())),
                None,
                Duration::ZERO,
                None,
                CheckKind::default(),
            );
            return Ok(());
        }

        if self.reject_tracked_order(order_id, client_order_id, notice.message.as_str(), ts_init)? {
            log::warn!("Order {} rejected: {}", client_order_id, notice.message);
        }
        Ok(())
    }

    // Ends the request a notice settles for the tracked order it names, and returns what the
    // notice means for the order, or `None` for an order that is untracked or a what-if analysis
    fn note_routed_notice(
        state: &mut OrderTrackerState,
        notice: &Notice,
        order_id: i32,
    ) -> Option<OrderMeaning> {
        if state.what_if_order_ids.contains(&order_id) {
            return None;
        }
        let order = state.active_orders.get_mut(&order_id)?;
        let now = tokio::time::Instant::now();
        order.end_expired_modify(now);
        let meaning = order_meaning(OrderFrame::Notice(notice), &order.order_context(now));
        order.note_notice(meaning.as_ref());
        meaning
    }

    // Hands TWS's refusal of a cancel to the unconfirmed orders, which decide whose cancel it
    // answers and what it does
    fn handle_cancel_refusal_notice(
        &self,
        notice: &Notice,
        order_id: i32,
        client_order_id: ClientOrderId,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;
        if state
            .active_orders
            .get(&order_id)
            .is_none_or(|order| order.client_order_id != client_order_id)
        {
            return Ok(());
        }
        state.cancel_refused_order_ids.add(order_id);
        let order = &state.active_orders[&order_id];

        // TWS does not find an order it holds unsent, which it can still send
        if order.keeps_unconfirmed_cancel() {
            log::debug!(
                "IB refused the cancel of order {client_order_id}, which TWS can still send: {notice}"
            );

            if let Some(order) = state.active_orders.get_mut(&order_id) {
                self.reject_first_unconfirmed_cancel(order, order_id, ts_init);
            }
            return Ok(());
        }
        let facts = OrderFacts::from(order);

        // A cleanup cancel goes out under a raw ID another route can share. The strategy's own
        // cancel takes its refusals whatever the route, as without a cleanup mark, and an order
        // whose last cleanup cancel went unanswered keeps its mark
        if facts.cleanup_cancel_pending
            && !facts.strategy_cancel_pending
            && state.order_notice_route_ambiguous(order_id)
        {
            return Ok(());
        }
        let actions = state.unconfirmed.step(
            UnconfirmedEvent::CancelRefused {
                order_id,
                client_order_id,
                reply: UnconfirmedReplyIs::of(notice.cancel_reply().as_ref()),
                message: notice.message.clone(),
                facts,
            },
            tokio::time::Instant::now(),
        );
        self.perform_unconfirmed_actions(&mut state, actions, ts_init);
        drop(state);
        self.orders.unconfirmed_wake.notify_one();
        Ok(())
    }

    fn handle_accepted_order_notice(
        &self,
        notice: &Notice,
        order: &TrackedOrder,
        order_id: i32,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id;

        // A venue-working order stays working: IB delivers 201-class codes for
        // rejected modifications and error codes that do not prove the order died.
        if self.emit_modify_rejected_if_pending(
            order,
            order_id,
            notice.message.as_str(),
            ts_init,
        )? {
            return Ok(());
        }

        // With no modify pending, a notice for an order whose cancel is pending answers that
        // cancel; the unconfirmed orders decide what it does
        let mut state = self.orders.lock()?;
        let facts = state.active_orders.get(&order_id).map(OrderFacts::from);

        if let Some(facts) = facts.filter(|facts| facts.strategy_cancel_pending) {
            let actions = state.unconfirmed.step(
                UnconfirmedEvent::CancelRefused {
                    order_id,
                    client_order_id,
                    reply: UnconfirmedReplyIs::of(notice.cancel_reply().as_ref()),
                    message: notice.message.clone(),
                    facts,
                },
                tokio::time::Instant::now(),
            );
            self.perform_unconfirmed_actions(&mut state, actions, ts_init);
            drop(state);
            self.orders.unconfirmed_wake.notify_one();
            return Ok(());
        }
        drop(state);

        if notice.is_order_change_rejection() {
            log::warn!(
                "IB refused a change to order {client_order_id} with none pending: {notice}"
            );
            return Ok(());
        }

        // IB rejects an order after accepting it with an order rejection notice (201) and lists
        // it as Cancelled; the notice gives the cause
        let rejection_notice = (notice.category() == NoticeCategory::OrderRejection)
            .then(|| Ustr::from(notice.message.as_str()));
        log::warn!(
            "IB notice for accepted order {client_order_id} left non-terminal (venue state uncertain): {notice}"
        );

        if let Some(venue_ctx) = &self.venue {
            self.spawn_order_presence_check(
                venue_ctx,
                order_id,
                client_order_id,
                None,
                rejection_notice,
                COMPLETED_LOOKUP_WITHIN_ACCEPTED,
                None,
                CheckKind::default(),
            );
        }

        Ok(())
    }

    // Rejects the pending modify of an accepted order, returning whether one was pending.
    pub(in crate::execution) fn emit_modify_rejected_if_pending(
        &self,
        order: &TrackedOrder,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<bool> {
        let pending = {
            let mut state = self.orders.lock()?;
            // The modify the refusal answers is settled, and the strategy sent another since
            if state.is_modified_since(order_id, order) {
                return Ok(order.pending_modify.is_some());
            }
            state.take_pending_modify(order_id)
        };

        let Some(pending) = pending else {
            return Ok(false);
        };
        self.send_modify_rejected(order, order_id, reason, ts_init, pending.command_id)?;
        Ok(true)
    }

    // Rejects the modify a notice refused, whether or not an open-order frame already reflected
    // it
    fn emit_modify_rejected(
        &self,
        order: &TrackedOrder,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let causation_id = {
            let mut state = self.orders.lock()?;
            if state.is_modified_since(order_id, order) {
                return Ok(());
            }

            match state.take_pending_modify(order_id) {
                Some(pending) => pending.command_id,
                None => state
                    .active_orders
                    .get(&order_id)
                    .and_then(|order| order.modify_echoed_command_id),
            }
        };
        self.send_modify_rejected(order, order_id, reason, ts_init, causation_id)
    }

    fn send_modify_rejected(
        &self,
        order: &TrackedOrder,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let perm_id = self
            .orders
            .lock()?
            .active_orders
            .get(&order_id)
            .map_or(0, |order| order.perm_id);
        let event = OrderModifyRejected::new(
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
            order.client_order_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(ib_venue_order_id(order_id, perm_id)),
            Some(self.account_id),
            causation_id,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order modify rejected event: {e}"))?;
        log::warn!(
            "Modify of order {} rejected: {}",
            order.client_order_id,
            reason
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::request_less(None, log::Level::Debug)]
    #[case::order_scoped(Some(7), log::Level::Warn)]
    fn test_informational_notice_log_level(
        #[case] request_id: Option<i32>,
        #[case] expected: log::Level,
    ) {
        let notice = Notice {
            request_id,
            code: 2100,
            message: "API client has been unsubscribed from account data.".to_string(),
            error_time: None,
            advanced_order_reject_json: None,
        };

        assert_eq!(informational_notice_log_level(&notice), expected);
    }

    // The 201 paper TWS sent after a what-if AAPL BUY 200,000 LMT 100 on 2026-11-24
    #[rstest]
    #[case::order_rejection(201, false, false, true)]
    #[case::what_if_rejection(201, true, false, false)]
    #[case::terminal_rejection(201, false, true, false)]
    #[case::other_error(10_148, false, false, false)]
    fn test_is_unknown_order_rejection(
        #[case] code: i32,
        #[case] what_if: bool,
        #[case] terminal: bool,
        #[case] expected: bool,
    ) {
        let notice = Notice {
            request_id: Some(6),
            code,
            message: "Order rejected - reason:YOUR ORDER IS NOT ACCEPTED. IN ORDER TO OBTAIN THE DESIRED POSITION YOUR EQUITY WITH LOAN VALUE [524712.90 USD] MUST EXCEED THE INITIAL MARGIN [23123372.31 USD]".to_string(),
            error_time: None,
            advanced_order_reject_json: None,
        };

        assert_eq!(
            is_unknown_order_rejection(&notice, what_if, terminal),
            expected
        );
    }
}
