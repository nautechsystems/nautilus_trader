// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Cancel confirmations, unconfirmed cancels, and cancels sent again.

use super::*;

impl ExecutionSession {
    pub(in crate::execution) fn emit_order_canceled(
        &self,
        order: &TrackedOrder,
        venue_order_id: VenueOrderId,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let event = order.canceled(
            Some(venue_order_id),
            self.account_id,
            ts_init,
            ts_init,
            order.pending_cancel_command_id,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Canceled(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order canceled event: {e}"))
    }

    pub(super) fn confirm_order_canceled(
        &self,
        order_id: i32,
        perm_id: Option<i64>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;
        if state.pending_terminal(order_id).is_some()
            || (perm_id.is_none() && state.what_if_order_ids.contains(&order_id))
        {
            return Ok(());
        }

        if perm_id.is_none() && state.order_notice_route_ambiguous(order_id) {
            log::warn!("IB discard notice has no permanent ID for shared order ID {order_id}");
            return Ok(());
        }

        let Some(order) = state.active_orders.get_mut(&order_id) else {
            return Ok(());
        };

        if order.perm_id == 0
            && let Some(perm_id) = perm_id.filter(|&perm_id| perm_id > 0)
        {
            order.perm_id = perm_id;
        }
        let mut facts = OrderFacts::from(&*order);
        // An order cancelled with its list is rejected unless it worked, whoever cancels it first
        facts.cleanup_cancel_pending |= state.list_cancel_reasons.contains_key(&order_id);
        let actions = state.unconfirmed.step(
            UnconfirmedEvent::CancelConfirmed { order_id, facts },
            tokio::time::Instant::now(),
        );
        self.perform_unconfirmed_actions(&mut state, actions, ts_init);
        Ok(())
    }

    // TWS answers a cancel with `ApiCancelled` and no permanent ID both for an order it never
    // sends and for one it holds and can still send. Records that answer, and returns whether TWS
    // had reported the order `ApiPending`, which keeps it open
    pub(super) fn keep_unconfirmed_cancel(
        &self,
        state: &mut OrderTrackerState,
        order_id: i32,
        status: &IBOrderStatus,
        ts_init: UnixNanos,
    ) -> bool {
        if status.status != OrderStatusKind::ApiCancelled
            || status.perm_id != 0
            || status.filled > 0.0
        {
            return false;
        }

        // A kept order stays kept once its cancel is handed back, with no cancel flagged
        let Some(order) = state.active_orders.get_mut(&order_id).filter(|order| {
            order.perm_id == 0
                && order.filled.is_zero()
                && (order.cancel_flagged() || order.cancel_unconfirmed)
        }) else {
            return false;
        };
        let repeated = std::mem::replace(&mut order.cancel_unconfirmed, true);
        if !order.api_pending_seen {
            return false;
        }

        if !repeated {
            log::warn!(
                "TWS has not confirmed the cancel of order {} (IB order ID {order_id}) and can still send it, so the order stays open",
                order.client_order_id
            );
        }
        self.reject_first_unconfirmed_cancel(order, order_id, ts_init);
        state.step_unconfirmed(UnconfirmedTrackerEvent::OrderClosed(order_id));
        true
    }

    pub(super) fn reject_first_unconfirmed_cancel(
        &self,
        order: &mut TrackedOrder,
        order_id: i32,
        ts_init: UnixNanos,
    ) {
        if !order.pending_cancel || order.unconfirmed_cancel_rejected {
            return;
        }
        order.unconfirmed_cancel_rejected = true;
        self.emit_tracked_cancel_rejected(order, order_id, UNCONFIRMED_CANCEL_REASON, ts_init);
    }

    // Takes an order whose cancel TWS had not confirmed and that it now works with a permanent ID,
    // and returns whether the cancel must go out again
    pub(super) fn reopen_unconfirmed_cancel(
        &self,
        order_id: i32,
        client_order_id: ClientOrderId,
        perm_id: i64,
        ts_init: UnixNanos,
    ) -> anyhow::Result<bool> {
        if perm_id <= 0 {
            return Ok(false);
        }
        let venue_order_id = ib_venue_order_id(order_id, perm_id);
        let (strategy_cancel, command_id) = {
            let mut state = self.orders.lock()?;
            let active = state.active_orders.contains_key(&order_id);
            let Some(order) = state.order_mut(order_id).filter(|order| {
                order.client_order_id == client_order_id && order.cancel_unconfirmed
            }) else {
                return Ok(false);
            };
            order.cancel_unconfirmed = false;
            order.perm_id = perm_id;
            let command_id = order.pending_cancel_command_id;
            log::warn!(
                "TWS works order {client_order_id} (IB order ID {order_id}) after it answered the cancel without confirming it, so the cancel goes out again"
            );

            if active {
                self.emit_order_accepted_and_replay(order, venue_order_id, ts_init, ts_init)?;
                order.open_request(OrderRequest::Cancel);
                (
                    std::mem::replace(&mut order.pending_cancel, false),
                    command_id,
                )
            } else {
                (false, command_id)
            }
        };

        // The acceptance moves the order out of PENDING_CANCEL, so the pending cancel goes out again
        if strategy_cancel {
            self.emit_order_pending_cancel(client_order_id, venue_order_id, ts_init, command_id)?;
        }
        Ok(true)
    }

    // Ends the pending cancel of a tracked order, which stays working
    pub(super) fn emit_tracked_cancel_rejected(
        &self,
        order: &mut TrackedOrder,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
    ) {
        order.pending_cancel = false;
        order.close_unsent_request(OrderRequest::Cancel);
        let client_order_id = order.client_order_id;
        let event = OrderCancelRejected::new(
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
            client_order_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(ib_venue_order_id(order_id, order.perm_id)),
            Some(self.account_id),
            order.pending_cancel_command_id,
        );

        // An unconfirmed cancel is still to be carried out, so its command stays recorded
        if !order.cancel_unconfirmed {
            order.pending_cancel_command_id = None;
            order.pending_cancel_ambiguous = false;
        }

        if let Err(e) = self
            .exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::CancelRejected(event)))
        {
            log::error!("Failed to send order cancel rejected event: {e}");
            return;
        }
        log::warn!("Cancel of order {client_order_id} rejected: {reason}");
    }

    // Gives a strategy back its pending cancel of an order whose second cancel was not sent,
    // unless it has sent another since
    fn reject_unsent_cancel(&self, order_id: i32, cancels_sent: u32, error: &str) {
        let Ok(mut state) = self.orders.lock() else {
            log::error!("Cannot reject the cancel of IB order ID {order_id}: order state lost");
            return;
        };
        let Some(order) = state
            .active_orders
            .get_mut(&order_id)
            .filter(|order| order.pending_cancel && order.cancels_sent == cancels_sent)
        else {
            return;
        };
        let reason = format!("TWS works the order and its cancel could not be sent again: {error}");
        self.emit_tracked_cancel_rejected(order, order_id, &reason, self.clock.get_time_ns());
    }

    // Sends the cancel of an order again, without holding up the order updates. `restored` is a
    // cancel a restart forgot, which the next working row sends if this send does not complete
    pub(super) fn spawn_cancel_again(&self, order_id: i32, restored: Option<CancelWhenWorked>) {
        let Some(venue) = &self.venue else {
            log::warn!("Cannot cancel IB order ID {order_id} again without access to TWS");
            return;
        };
        let client = Arc::clone(&venue.client);
        let timeout_dur = Duration::from_secs(venue.request_timeout_secs);
        let session = self.clone();
        let cancels_sent = self.orders.lock().ok().and_then(|state| {
            state
                .active_orders
                .get(&order_id)
                .map(|order| order.cancels_sent)
        });
        let future = async move {
            let send = async {
                client.wait_connected().await?;
                client.cancel_order(order_id).await.map(drop)
            };
            let error = match tokio::time::timeout(timeout_dur, send).await {
                Ok(Ok(())) => {
                    if let Some(cancel) = restored {
                        cancel.sent();
                    }
                    return;
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => "the send timed out".to_string(),
            };
            log::warn!("Cannot cancel IB order ID {order_id} again: {error}");
            drop(restored);

            if let Some(cancels_sent) = cancels_sent {
                session.reject_unsent_cancel(order_id, cancels_sent, &error);
            }
        };

        if let Err(e) = venue.tasks.spawn(future) {
            log::warn!("Skipping the cancel of IB order ID {order_id}, shutdown began: {e}");
        }
    }

    pub(in crate::execution) fn confirm_queried_order_canceled(
        &self,
        client_order_id: ClientOrderId,
        status: &IBOrderStatus,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;

        if let Some(order_id) = state.order_id_map.get(&client_order_id).copied()
            && self.keep_unconfirmed_cancel(&mut state, order_id, status, ts_init)
        {
            return Ok(());
        }

        // A cancel inferred from a lookup is not attributed to a command
        if let Some(order) = state.order_by_client_mut(client_order_id) {
            order.pending_cancel_command_id = None;
        }
        let Some((order, order_id)) = state
            .auxiliary_orders
            .get(&client_order_id)
            .map(|order| (order, None))
            .or_else(|| {
                let id = *state.order_id_map.get(&client_order_id)?;
                Some((state.active_orders.get(&id)?, Some(id)))
            })
        else {
            return Ok(());
        };
        let reported_perm_id = status.perm_id;

        if order.client_order_id != client_order_id
            || (order_id.is_none() && (reported_perm_id <= 0 || order.perm_id == 0))
            || (order.perm_id != 0 && reported_perm_id != 0 && order.perm_id != reported_perm_id)
        {
            return Ok(());
        }

        let perm_id = reported_perm_id.max(order.perm_id);
        let duplicate = state
            .incarnation_parents
            .get(&perm_id)
            .is_some_and(|parent| *parent != client_order_id);

        if duplicate {
            let Some(member) = state
                .incarnation_member(perm_id)
                .filter(|member| !member.terminal)
            else {
                return Ok(());
            };

            if status.filled > member.filled_resolved {
                log::warn!(
                    "IB confirmed cancellation of duplicate order {client_order_id}; waiting for its unreported fills"
                );
                return Ok(());
            }
        } else if order_id.is_none() {
            return Ok(());
        }

        if let Some(order_id) = order_id {
            self.emit_tracked_order_canceled(&mut state, order_id, perm_id, ts_init)?;
        } else {
            self.emit_order_canceled(order, ib_venue_order_id(0, perm_id), ts_init)?;
            state.auxiliary_orders.remove(&client_order_id);
        }

        if duplicate {
            state.observe_incarnation_status(&IBOrderStatus {
                perm_id,
                ..status.clone()
            });
            state.archive_finished_groups();
        }
        Ok(())
    }

    pub(super) fn emit_tracked_order_canceled(
        &self,
        state: &mut OrderTrackerState,
        order_id: i32,
        perm_id: i64,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        if state.pending_terminal(order_id).is_some() {
            return Ok(());
        }
        let order = state
            .active_orders
            .get(&order_id)
            .with_context(|| format!("IB order ID {order_id} is no longer tracked"))?;
        let client_order_id = order.client_order_id;
        let venue_order_id = ib_venue_order_id(order_id, perm_id);
        self.emit_order_canceled(order, venue_order_id, ts_init)?;
        state.evict_terminal(client_order_id, order_id);
        Ok(())
    }
}
