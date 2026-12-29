// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Rejection of a tracked order and cancellation of its refused list.

use super::*;

/// Why a cancel of a refused list is not written.
#[derive(Clone, Copy)]
enum Withholding {
    EntryFilled,
    EntryUnknown,
    SocketChanged,
}

/// A linked list with a refused leg, whose entry and other legs are to be cancelled.
struct RefusedList {
    entry_id: i32,
    entry: ClientOrderId,
    instrument_id: InstrumentId,
    legs: Vec<i32>,
    /// Which leg IB refused and why, which opens each log line about the list.
    refusal: String,
    /// The socket session on which the refusal was acted on.
    socket_session: u64,
}

impl ExecutionSession {
    // Rejects an order its caller read as unaccepted, unless it was accepted or ended since, and
    // returns whether it did
    pub(in crate::execution) fn reject_tracked_order(
        &self,
        order_id: i32,
        client_order_id: ClientOrderId,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<bool> {
        let mut state = self.orders.lock()?;
        if state.active_orders.get(&order_id).is_none_or(|order| {
            order.client_order_id != client_order_id
                || order.terminal_pending.is_some()
                || order.acknowledged
        }) {
            return Ok(false);
        }
        self.reject_and_evict(&mut state, order_id, reason, ts_init)?;
        Ok(true)
    }

    // Emits `OrderRejected` for a tracked order, stops tracking it, and cancels the rest of its
    // linked list
    pub(super) fn reject_and_evict(
        &self,
        state: &mut OrderTrackerState,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let Some(order) = state.active_orders.get(&order_id) else {
            return Ok(());
        };
        let client_order_id = order.client_order_id;
        self.emit_order_rejected(order, reason, ts_init)?;
        self.cancel_refused_list(state, order_id, client_order_id, reason);
        state.evict_terminal(client_order_id, order_id);
        Ok(())
    }

    // Cancels the rest of the linked list whose leg `order_id` IB refused, while its entry has no
    // fill, and otherwise logs that a position can be unprotected
    pub(super) fn cancel_refused_list(
        &self,
        state: &mut OrderTrackerState,
        order_id: i32,
        client_order_id: ClientOrderId,
        reason: &str,
    ) {
        let Some(entry_id) = state.list_entries.remove(&order_id) else {
            if let Some(parent) = state.restored_parents.get(&order_id)
                && let Some(order) = state.order(order_id)
            {
                log::error!(
                    "IB refused {client_order_id}, a child of {parent}: {reason}; the adapter did not submit their list, so it cancels nothing and the {} position may be unprotected",
                    order.instrument_id
                );
            }
            // IB refuses the children of a refused entry itself
            state.list_entries.retain(|_, &mut entry| entry != order_id);
            return;
        };
        let mut legs: Vec<i32> = state
            .list_entries
            .iter()
            .filter_map(|(&leg, &entry)| (entry == entry_id).then_some(leg))
            .collect();
        legs.sort_unstable();
        let refusal = format!("IB refused {client_order_id} of a linked order list: {reason}");
        let Some((entry, instrument_id)) = state
            .order(entry_id)
            .map(|order| (order.client_order_id, order.instrument_id))
        else {
            log::error!(
                "{refusal}; the state of its entry (IB order ID {entry_id}) is not known, so nothing is cancelled and a position may be unprotected"
            );
            return;
        };

        if [entry_id, order_id]
            .iter()
            .chain(&legs)
            .any(|&id| state.shows_fill(id))
        {
            log::error!(
                "{refusal}; its entry {entry} has filled, so nothing is cancelled and the {instrument_id} position may be unprotected"
            );
            return;
        }
        // A refusal that terminal recovery finds cancels nothing
        let Some(venue) = self.venue.as_ref().filter(|venue| {
            state.pending_terminal(order_id).is_none()
                && !Self::is_entry_state_unknown(state, venue, entry_id)
        }) else {
            log::error!(
                "{refusal}; the state of its entry {entry} is not known, so nothing is cancelled and the {instrument_id} position may be unprotected"
            );
            return;
        };
        log::warn!("{refusal}; cancelling its entry {entry} and the other legs");
        let cancel_reason = Ustr::from(&format!(
            "Cancelled with its linked order list: IB refused {client_order_id}: {reason}"
        ));

        for &id in std::iter::once(&entry_id).chain(&legs) {
            state.list_entries.remove(&id);

            if state.active_orders.contains_key(&id) {
                state.list_cancel_reasons.insert(id, cancel_reason);
            }
        }
        let entry_end = state.active_orders.contains_key(&entry_id).then(|| {
            let (ended, entry_end) = tokio::sync::oneshot::channel();
            state.list_entry_ends.insert(entry_id, ended);
            entry_end
        });
        let list = RefusedList {
            entry_id,
            entry,
            instrument_id,
            legs,
            refusal,
            socket_session: venue.client.restored_outages().socket,
        };
        let client = Arc::clone(&venue.client);
        let timeout = Duration::from_secs(venue.request_timeout_secs);
        let cancellation = venue.cancellation.child_token();
        let session = self.clone();
        let future = async move {
            tokio::select! {
                () = session.cancel_list(&client, list, entry_end, timeout) => {}
                () = cancellation.cancelled() => {}
            }
        };

        if let Err(e) = venue.tasks.spawn(future) {
            log::warn!("Cannot cancel the linked order list of order {client_order_id}: {e}");
        }
    }

    // A fill of the entry can be unknown while missed updates are read back, while IB has yet
    // to show that it created the entry, or while TWS has lost its link with the entry open
    fn is_entry_state_unknown(
        state: &OrderTrackerState,
        venue: &NoticeVenueContext,
        entry_id: i32,
    ) -> bool {
        venue.recovery.lock().running
            || state.pending_terminal(entry_id).is_some()
            || state.unconfirmed.contains(entry_id)
            || (state.active_orders.contains_key(&entry_id)
                && matches!(venue.client.link_state().tws, TwsLink::Lost { .. }))
    }

    // Why a cancel of a refused list, decided on the socket session `socket_session`, must not be
    // written now
    fn refused_list_withholding(
        &self,
        state: &OrderTrackerState,
        list: &RefusedList,
        socket_session: u64,
    ) -> Option<Withholding> {
        if std::iter::once(&list.entry_id)
            .chain(&list.legs)
            .any(|&id| state.shows_fill(id))
        {
            return Some(Withholding::EntryFilled);
        }
        let Some(venue) = self
            .venue
            .as_ref()
            .filter(|venue| !Self::is_entry_state_unknown(state, venue, list.entry_id))
        else {
            return Some(Withholding::EntryUnknown);
        };
        (venue.client.restored_outages().socket != socket_session)
            .then_some(Withholding::SocketChanged)
    }

    // Sends the cancels of orders of a refused list, checking the entry again as each is written.
    // The first one withheld ends them and is logged. Returns those whose cancel did not go out,
    // and whether one was withheld
    async fn cancel_refused_orders(
        &self,
        client: &Client,
        list: &RefusedList,
        order_ids: &[i32],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
        socket_session: u64,
        timeout: Duration,
    ) -> (Vec<(i32, CleanupMissCause)>, bool) {
        let mut withheld = None;
        let failed = self
            .send_cleanup_cancels(client, order_ids, ib_order_ids, timeout, |state| {
                let Some(withholding) = self.refused_list_withholding(state, list, socket_session)
                else {
                    return true;
                };
                let open: Vec<String> = std::iter::once(&list.entry_id)
                    .chain(&list.legs)
                    .filter_map(|id| state.active_orders.get(id))
                    .filter(|order| !order.pending_cleanup_cancel)
                    .map(|order| order.client_order_id.to_string())
                    .collect();
                withheld = Some((withholding, open.join(", ")));
                false
            })
            .await;
        let Some((withholding, open)) = withheld else {
            return (failed, false);
        };
        let RefusedList {
            entry,
            instrument_id,
            refusal,
            ..
        } = list;
        // The legs are cancelled only once the entry has ended
        let entry_ended = !order_ids.contains(&list.entry_id);
        let why = match withholding {
            Withholding::EntryFilled => format!("its entry {entry} has filled"),
            Withholding::EntryUnknown if entry_ended => {
                "missed order updates are still being read back".to_string()
            }
            Withholding::EntryUnknown => format!("the state of its entry {entry} is not known"),
            Withholding::SocketChanged => {
                "the socket to TWS changed since the cancel was decided".to_string()
            }
        };

        if entry_ended && !matches!(withholding, Withholding::EntryFilled) {
            log::error!(
                "{refusal}; its entry {entry} ended without a fill, but {why}, so no cancel is sent for {open}, which can still be open at IB, where a fill opens a position in {instrument_id}"
            );
        } else {
            log::error!(
                "{refusal}; {why}, so no further cancel is sent and the {instrument_id} position may be unprotected; {open} can still be open or held at TWS, where a held order stays across a client disconnect"
            );
        }

        if let Ok(mut state) = self.orders.lock() {
            state.list_entry_ends.remove(&list.entry_id);

            for id in std::iter::once(&list.entry_id).chain(&list.legs) {
                if state
                    .active_orders
                    .get(id)
                    .is_some_and(|order| !order.pending_cleanup_cancel)
                {
                    state.list_cancel_reasons.remove(id);
                }
            }
        }
        (failed, true)
    }

    // Cancels the entry of a refused list and, once it ends without a fill, the legs still open:
    // IB cancels the children of a working entry with it, but leaves those of a held one. No leg
    // is cancelled before, so a fill that overtakes the cancel keeps its exits
    async fn cancel_list(
        &self,
        client: &Client,
        list: RefusedList,
        entry_end: Option<tokio::sync::oneshot::Receiver<bool>>,
        timeout: Duration,
    ) {
        let RefusedList {
            entry_id,
            ref entry,
            instrument_id,
            ref legs,
            ref refusal,
            mut socket_session,
        } = list;

        if let Some(entry_end) = entry_end {
            let ib_order_ids = self.tracked_ib_order_ids(&[entry_id]);
            let (failed, withheld) = self
                .cancel_refused_orders(
                    client,
                    &list,
                    &[entry_id],
                    &ib_order_ids,
                    socket_session,
                    timeout,
                )
                .await;

            if withheld {
                return;
            }

            if !failed.is_empty() {
                // A cancel left for later could reach a transmitted entry after it filled
                let transmitted = self.orders.lock().is_ok_and(|state| {
                    std::iter::once(&entry_id)
                        .chain(legs)
                        .any(|&id| state.shows_transmission(id))
                });

                if transmitted {
                    log::error!(
                        "{refusal}; the cancel of its entry {entry} did not go out, so nothing more is cancelled and the {instrument_id} position may be unprotected"
                    );
                    return;
                }
                self.check_uncancelled_linked_orders(&failed, &ib_order_ids);
            }

            match entry_end.await {
                // The cancels of the legs are decided now, on this socket session
                Ok(false) => socket_session = client.restored_outages().socket,
                Ok(true) => {
                    log::error!(
                        "{refusal}; its entry {entry} filled before its cancel, so no other leg is cancelled and the {instrument_id} position may be unprotected"
                    );
                    return;
                }
                // The entry's tracking was dropped, as for an order that never went out
                Err(_) => return,
            }
        }
        let ib_order_ids = self.tracked_ib_order_ids(legs);
        let (failed, _) = self
            .cancel_refused_orders(client, &list, legs, &ib_order_ids, socket_session, timeout)
            .await;

        if !failed.is_empty() {
            self.check_uncancelled_linked_orders(&failed, &ib_order_ids);
        }
    }

    pub(super) fn tracked_ib_order_ids(&self, order_ids: &[i32]) -> AHashMap<ClientOrderId, i32> {
        let Ok(state) = self.orders.lock() else {
            return AHashMap::new();
        };
        order_ids
            .iter()
            .filter_map(|&id| Some((state.active_orders.get(&id)?.client_order_id, id)))
            .collect()
    }

    fn emit_order_rejected(
        &self,
        order: &TrackedOrder,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        // Without a strategy cancel pending, a recorded command is the one whose cleanup cancels
        // the order
        let causation_id = order
            .pending_cancel_command_id
            .filter(|_| !order.pending_cancel);
        let event = order.rejected(
            self.account_id,
            Ustr::from(reason),
            ts_init,
            ts_init,
            causation_id,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Rejected(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order rejected event: {e}"))
    }
}
