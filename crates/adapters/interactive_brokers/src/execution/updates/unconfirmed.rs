// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Order list reads and the unconfirmed orders they drive.

use super::*;

/// Consecutive reads of one of IB's order lists that time out while TWS's link to IB is trusted
/// before the unconfirmed orders task logs an error.
///
/// Policy. ibapi counts an open-orders or completed-orders reply TWS never ended, and a later read
/// of the same list waits past that reply's end marker, which only the marker or a reconnect
/// retires, so after one abandoned reply every later read times out. TWS answered held reads
/// within 0.6 s of its 1102, so one timeout with the link up can be a slow TWS, while three in a
/// row, with the reads backing off between them, point to such a reply.
const ORDER_LIST_TIMEOUTS_ERROR: u32 = 3;

// Reads this client's open and completed orders, each reply within `timeout`
pub(in crate::execution) async fn read_client_orders(
    client: &Client,
    timeout: Duration,
) -> anyhow::Result<Vec<ListedOrder>> {
    let mut records = read_order_list(client, OrderList::Open, timeout).await?;
    records.extend(read_order_list(client, OrderList::Completed, timeout).await?);
    Ok(records)
}

// Reads one of this client's order lists within `timeout`, which fails as `OrderListTimedOut`
async fn read_order_list(
    client: &Client,
    list: OrderList,
    timeout: Duration,
) -> anyhow::Result<Vec<ListedOrder>> {
    let timed_out = || anyhow::Error::new(OrderListTimedOut { list, timeout });
    let read_error = |e| match e {
        ibapi::Error::Timeout => timed_out(),
        e => anyhow::Error::new(e),
    };

    match list {
        OrderList::Open => {
            let subscription = tokio::time::timeout(timeout, request_open_orders(client, false))
                .await
                .map_err(|_| timed_out())??;
            collect_listed_orders(subscription, timeout)
                .await
                .map_err(read_error)
        }
        OrderList::Completed => {
            let subscription =
                tokio::time::timeout(timeout, client.completed_orders(ibapi::orders::ApiOnly::No))
                    .await
                    .map_err(|_| timed_out())??;
            collect_listed_completed_orders(subscription, timeout)
                .await
                .map_err(read_error)
        }
    }
}

// One of the order lists the unconfirmed orders task reads
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrderList {
    Open,
    Completed,
}

impl Display for OrderList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open => f.write_str("open orders"),
            Self::Completed => f.write_str("completed orders"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("IB did not end the {list} request within {timeout:?}")]
struct OrderListTimedOut {
    list: OrderList,
    timeout: Duration,
}

// The run of timed-out reads of each order list in the unconfirmed orders task, within one
// transport session
#[derive(Debug, Default)]
struct OrderListTimeouts {
    session: u64,
    open: u32,
    completed: u32,
}

impl OrderListTimeouts {
    // Counts a read's result under `link` at `now`, and returns the list whose timeouts just
    // reached `ORDER_LIST_TIMEOUTS_ERROR`. Only a timeout while the link is up, or unknown past
    // `SESSION_LINK_WAIT`, counts; any other result, or a new transport session, ends the run
    fn count<T>(
        &mut self,
        result: &anyhow::Result<T>,
        link: UnconfirmedLink,
        now: tokio::time::Instant,
    ) -> Option<OrderList> {
        if link.session != self.session {
            *self = Self {
                session: link.session,
                ..Self::default()
            };
        }
        let trusted = match link.tws {
            UnconfirmedTws::Up => true,
            UnconfirmedTws::Unknown { since } => {
                now >= tokio::time::Instant::from_std(since) + SESSION_LINK_WAIT
            }
            UnconfirmedTws::Lost { .. } | UnconfirmedTws::Unmodeled => false,
        };
        let timed_out = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<OrderListTimedOut>())
            .filter(|_| trusted)
            .map(|e| e.list);
        let run = match timed_out {
            Some(OrderList::Open) => &mut self.open,
            Some(OrderList::Completed) => {
                self.open = 0;
                &mut self.completed
            }
            None => {
                self.open = 0;
                self.completed = 0;
                return None;
            }
        };
        *run += 1;
        timed_out.filter(|_| *run == ORDER_LIST_TIMEOUTS_ERROR)
    }
}

impl ExecutionSession {
    // Hands every order that can be one TWS never created over to the unconfirmed orders as if a
    // 1104 named it, because a notice that could have named it was lost or cannot be read, and
    // IB's order lists settle each
    pub(super) fn hand_over_pending_creation_orders(
        &self,
        ts_init: UnixNanos,
        cause: &str,
    ) -> anyhow::Result<()> {
        let mut order_ids = self.step_unconfirmed_named(ts_init, |state| {
            state
                .active_orders
                .iter()
                .filter(|&(&order_id, _)| state.pending_creation_possible(order_id))
                .map(|(&order_id, order)| (order_id, order.client_order_id))
                .collect()
        })?;
        order_ids.sort_unstable();

        if order_ids.is_empty() {
            log::warn!("{cause}, and no tracked order can be one TWS never created");
        } else {
            log::warn!(
                "{cause}, so {} orders TWS may never have created are handed over to the unconfirmed orders: {order_ids:?}",
                order_ids.len(),
            );
        }
        Ok(())
    }

    // Steps the unconfirmed orders with the orders `select` takes from order tracking as named
    // pending creation, wakes their task, and returns the IDs it named
    pub(super) fn step_unconfirmed_named(
        &self,
        ts_init: UnixNanos,
        select: impl FnOnce(&OrderTrackerState) -> Vec<(i32, ClientOrderId)>,
    ) -> anyhow::Result<Vec<i32>> {
        let mut state = self.orders.lock()?;
        let tracked = select(&state);
        let order_ids = tracked.iter().map(|(order_id, _)| *order_id).collect();
        let actions = state.unconfirmed.step(
            UnconfirmedEvent::NamedPending(tracked),
            tokio::time::Instant::now(),
        );
        self.perform_unconfirmed_actions(&mut state, actions, ts_init);
        drop(state);
        self.orders.unconfirmed_wake.notify_one();
        Ok(order_ids)
    }

    pub(super) fn step_unconfirmed_link(&self) -> anyhow::Result<()> {
        if let Some(venue) = &self.venue {
            let mut state = self.orders.lock()?;
            let link = UnconfirmedLink::of(&venue.client.link_state());
            state.step_unconfirmed(UnconfirmedTrackerEvent::Link(link));
            drop(state);
            self.orders.unconfirmed_wake.notify_one();
        }

        Ok(())
    }

    /// Drives the unconfirmed orders. It applies ibapi's link state from `link` before each
    /// step and uses `read` and `cancel` for the machine's requests.
    pub(in crate::execution) async fn run_unconfirmed_orders<F, Fut, C, CancelFut, L>(
        &self,
        mut read: F,
        mut cancel: C,
        link: L,
    ) where
        F: FnMut() -> Fut,
        Fut: Future<Output = anyhow::Result<Vec<ListedOrder>>>,
        C: FnMut(i32) -> CancelFut,
        CancelFut: Future<Output = anyhow::Result<()>>,
        L: Fn() -> UnconfirmedLink,
    {
        let mut timeouts = OrderListTimeouts::default();

        loop {
            let wake = self.orders.unconfirmed_wake.notified();
            let Some(requests) = self.step_unconfirmed_now(&link, |_| UnconfirmedTaskEvent::Tick)
            else {
                return;
            };
            let mut pending = std::collections::VecDeque::from(requests);

            while let Some(request) = pending.pop_front() {
                // Each result steps the machine as an event, with the facts it carries read under
                // the guard of that step
                let requests = match request {
                    UnconfirmedRequest::ReadOrderLists(order_ids) => {
                        let result = read().await;

                        if let Some(list) =
                            timeouts.count(&result, link(), tokio::time::Instant::now())
                        {
                            log::error!(
                                "{ORDER_LIST_TIMEOUTS_ERROR} reads of IB's {list} in a row timed out while TWS reported its link to IB up: ibapi may be waiting for the end of a reply TWS never sent, which delays every later {list} read until a reconnect resets it"
                            );
                        }

                        match result {
                            Ok(records) => {
                                self.note_listed_orders(&records);
                                self.recover_listed_fills_of(&order_ids, &records);
                                self.step_unconfirmed_now(&link, |state| {
                                    UnconfirmedTaskEvent::ListsRead(
                                        self.order_reads(state, &order_ids, &records),
                                    )
                                })
                            }
                            Err(e) => {
                                log::debug!("Could not read IB orders pending creation: {e:#}");
                                self.step_unconfirmed_now(&link, |_| {
                                    UnconfirmedTaskEvent::ReadFailed(format!("{e:#}"))
                                })
                            }
                        }
                    }
                    // A strategy cancel can go pending after the step that asked for the cleanup
                    // cancel, so the machine checks the order again just before it goes out
                    UnconfirmedRequest::SendCancel(order_id) => {
                        self.step_unconfirmed_now(&link, |state| UnconfirmedTaskEvent::CancelDue {
                            order_id,
                            facts: state
                                .active_orders
                                .get(&order_id)
                                .map_or_else(OrderFacts::default, OrderFacts::from),
                        })
                    }
                    UnconfirmedRequest::CancelNow(order_id) => match cancel(order_id).await {
                        Ok(()) => Some(Vec::new()),
                        Err(e) => {
                            log::warn!("Could not cancel IB order ID {order_id}: {e:#}");
                            self.step_unconfirmed_now(&link, |_| {
                                UnconfirmedTaskEvent::CancelFailed(order_id)
                            })
                        }
                    },
                };
                let Some(requests) = requests else {
                    return;
                };
                // A result's requests go first, so a cancel goes out right after its check
                for request in requests.into_iter().rev() {
                    pending.push_front(request);
                }
            }

            let Ok(next_wake) = self
                .orders
                .lock()
                .map(|state| state.unconfirmed.next_wake())
            else {
                log::error!("IB unconfirmed orders cannot lock order tracking; their task ends");
                return;
            };

            match next_wake {
                Some(at) => {
                    tokio::select! {
                        () = tokio::time::sleep_until(at) => {}
                        () = wake => {}
                    }
                }
                None => wake.await,
            }
        }
    }

    // Steps the unconfirmed orders now with the event `event` builds from order tracking, and
    // performs, under the same guard, every action but the requests, the reads and cancels, which
    // it returns; `None`, logged, when order tracking cannot be locked
    fn step_unconfirmed_now(
        &self,
        link: impl FnOnce() -> UnconfirmedLink,
        event: impl FnOnce(&OrderTrackerState) -> UnconfirmedTaskEvent,
    ) -> Option<Vec<UnconfirmedRequest>> {
        let mut state = match self.orders.lock() {
            Ok(state) => state,
            Err(e) => {
                log::error!(
                    "IB unconfirmed orders cannot lock order tracking, so their task ends: {e}"
                );
                return None;
            }
        };
        state.step_unconfirmed(UnconfirmedTrackerEvent::Link(link()));
        let event = event(&state);
        let mut requests = Vec::new();
        let mut actions = Vec::new();

        for action in state
            .unconfirmed
            .step(event.into(), tokio::time::Instant::now())
        {
            match action {
                UnconfirmedAction::Request(request) => requests.push(request),
                action => actions.push(action),
            }
        }
        self.perform_unconfirmed_actions(&mut state, actions, self.clock.get_time_ns());
        Some(requests)
    }

    // Records what a read of IB's order lists shows of each order: a fill, or TWS holding it
    fn note_listed_orders(&self, records: &[ListedOrder]) {
        let Ok(mut state) = self.orders.lock() else {
            log::error!("IB unconfirmed orders cannot lock order tracking to note a listing");
            return;
        };

        let client_id = state.client_id;
        for record in records {
            if record.data.order.client_id == client_id
                && let Some(order) = state.active_orders.get_mut(&record.data.order.order_id)
            {
                order.fill_seen |= record.data.order.filled_quantity > 0.0
                    || record
                        .status
                        .as_ref()
                        .is_some_and(|status| status.filled > 0.0);
                order.api_pending_seen |=
                    record.data.order_state.status == OrderStatusKind::ApiPending;
            }
        }
    }

    // What a read of IB's order lists shows of each order of `order_ids`
    pub(in crate::execution) fn order_reads(
        &self,
        state: &OrderTrackerState,
        order_ids: &[i32],
        records: &[ListedOrder],
    ) -> Vec<OrderRead> {
        order_ids
            .iter()
            .filter_map(|&order_id| {
                let order = state.active_orders.get(&order_id)?;
                Some(OrderRead {
                    order_id,
                    listing: self.pending_creation_evidence(state, order_id, order, records),
                    facts: OrderFacts::from(order),
                })
            })
            .collect()
    }

    /// Performs the actions of the unconfirmed orders under the guard the step ran under: logs
    /// their logs and performs their effects. Requests, the reads and cancels, run only in the
    /// unconfirmed orders task, which takes them out first; the rows of the events stepped
    /// elsewhere ask for none, as a test of the machine checks.
    pub(in crate::execution) fn perform_unconfirmed_actions(
        &self,
        state: &mut OrderTrackerState,
        actions: Vec<UnconfirmedAction>,
        ts_init: UnixNanos,
    ) {
        for action in actions {
            match action {
                UnconfirmedAction::Log(log) => log_unconfirmed(log),
                UnconfirmedAction::Effect(effect) => {
                    self.perform_unconfirmed_effect(state, effect, ts_init);
                }
                UnconfirmedAction::Request(request) => log::error!(
                    "IB order list reads and cancels run only in the unconfirmed orders task: {request:?}"
                ),
            }
        }
    }

    // Performs an effect of the unconfirmed orders: emits events, clears a cancel mark, or spawns
    // a presence check
    pub(super) fn perform_unconfirmed_effect(
        &self,
        state: &mut OrderTrackerState,
        effect: UnconfirmedEffect,
        ts_init: UnixNanos,
    ) {
        match effect {
            UnconfirmedEffect::EmitRejected { order_id, reason } => {
                if state.pending_terminal(order_id).is_some() {
                    return;
                }
                let Some(order) = state.active_orders.get(&order_id) else {
                    log::error!("Cannot reject untracked IB order ID {order_id}: {reason}");
                    return;
                };
                let client_order_id = order.client_order_id;

                // TWS can still send an order whose cancel it did not confirm, and `REJECTED`
                // takes no fill
                if order.cancel_unconfirmed {
                    let venue_order_id = ib_venue_order_id(order_id, order.perm_id);

                    if let Err(e) = self.emit_order_canceled(order, venue_order_id, ts_init) {
                        log::error!("Cannot cancel IB order {client_order_id}: {e}");
                        return;
                    }
                    state.evict_terminal(client_order_id, order_id);
                    log::warn!("Order {client_order_id} canceled: {reason}");
                    return;
                }

                if state.shows_fill(order_id) {
                    log::warn!(
                        "IB shows a fill of order {client_order_id}, so it is not rejected: {reason}"
                    );
                    self.spawn_unlisted_fills_recovery(order_id, client_order_id);
                    return;
                }

                // An order cancelled with its list is rejected for the refused leg
                let reason = state
                    .list_cancel_reasons
                    .get(&order_id)
                    .map_or(reason, |held| held.to_string());

                if let Err(e) = self.reject_and_evict(state, order_id, &reason, ts_init) {
                    log::error!("Cannot reject IB order {client_order_id}: {e}");
                    return;
                }
                log::warn!("Order {client_order_id} rejected: {reason}");
            }
            UnconfirmedEffect::EmitCanceled { order_id, perm_id } => {
                if let Err(e) = self.emit_tracked_order_canceled(state, order_id, perm_id, ts_init)
                {
                    log::error!("Cannot cancel IB order ID {order_id}: {e}");
                }
            }
            UnconfirmedEffect::EmitAcceptedThenCanceled(order_id) => {
                if state.pending_terminal(order_id).is_some() {
                    return;
                }
                let Some(order) = state.active_orders.get_mut(&order_id) else {
                    log::error!("Cannot cancel untracked IB order ID {order_id}");
                    return;
                };
                let client_order_id = order.client_order_id;
                let venue_order_id = ib_venue_order_id(order_id, order.perm_id);
                let emitted = self
                    .emit_order_accepted(order, venue_order_id, ts_init)
                    .and_then(|_| self.emit_order_canceled(order, venue_order_id, ts_init));

                if let Err(e) = emitted {
                    log::error!("Cannot cancel IB order {client_order_id}: {e}");
                    return;
                }
                state.evict_terminal(client_order_id, order_id);
                log::debug!("Order {client_order_id} canceled");
            }
            UnconfirmedEffect::EmitCancelRejected { order_id, reason } => {
                let Some(order) = state.active_orders.get_mut(&order_id) else {
                    log::error!(
                        "Cannot reject the cancel of untracked IB order ID {order_id}: {reason}"
                    );
                    return;
                };
                self.emit_tracked_cancel_rejected(order, order_id, &reason, ts_init);
            }
            UnconfirmedEffect::MarkCleanupCancel(order_id) => {
                if let Some(order) = state.active_orders.get_mut(&order_id) {
                    order.pending_cleanup_cancel = true;
                    order.open_request(OrderRequest::Cancel);
                }
            }
            UnconfirmedEffect::ClearCleanupMark(order_id) => {
                if let Some(order) = state.active_orders.get_mut(&order_id) {
                    order.pending_cleanup_cancel = false;
                    order.close_unsent_request(OrderRequest::Cancel);
                }
            }
            UnconfirmedEffect::RunPresenceCheck(order_id) => {
                if let Some(venue_ctx) = &self.venue
                    && let Some(order) = state.active_orders.get(&order_id)
                {
                    self.spawn_order_presence_check(
                        venue_ctx,
                        order_id,
                        order.client_order_id,
                        None,
                        None,
                        Duration::ZERO,
                        None,
                        CheckKind::default(),
                    );
                }
            }
        }
    }

    fn pending_creation_evidence(
        &self,
        state: &OrderTrackerState,
        id: i32,
        tracked: &TrackedOrder,
        records: &[ListedOrder],
    ) -> Listing {
        let mut evidence = Listing::Absent;
        // An open row that leaves the order unsettled gives way to a completed row of the same
        // order, which is final and follows the open rows
        let mut unsettled: Option<Listing> = None;
        let now = tokio::time::Instant::now();

        for row in records {
            let data = &row.data;
            let order = &data.order;
            let present = || Listing::Listed {
                status: data.order_state.status.clone(),
                perm_id: order.perm_id,
                filled: order.filled_quantity,
                completed_status: data.order_state.completed_status.clone(),
                meaning: Self::listed_meaning(row, &tracked.order_context(now)),
            };
            // The reference of an order named by its venue order ID names no other order
            let reference = parse::order_reference(&order.order_ref).filter(|_| {
                !(tracked.named_by_venue_order_id() && tracked.perm_id == order.perm_id)
            });

            if order.what_if
                || reference.is_some_and(|reference| !reference.names(tracked.client_order_id))
            {
                continue;
            }

            if tracked.perm_id > 0 && tracked.perm_id == order.perm_id {
                if let Some(listing) = Self::settling_listing(present(), row, &mut unsettled) {
                    return listing;
                }
                continue;
            }

            // This client's order ID identifies the order; another account or permanent ID on
            // its row does not make the order absent
            if IbOrderSelector::OrderId(id).matches_order(order, state.client_id) {
                // A status-only row names no account
                if (!order.account.is_empty() && order.account != self.ib_account)
                    || (tracked.perm_id > 0 && order.perm_id > 0)
                {
                    log::warn!(
                        "IB lists order {} (IB order ID {id}) with account {} and permanent ID {}, tracked with account {} and permanent ID {}",
                        tracked.client_order_id,
                        order.account,
                        order.perm_id,
                        self.ib_account,
                        tracked.perm_id,
                    );
                }

                if !state.order_notice_route_ambiguous(id) {
                    if let Some(listing) = Self::settling_listing(present(), row, &mut unsettled) {
                        return listing;
                    }
                    continue;
                }
                evidence = Listing::Ambiguous;
            } else if order.account == self.ib_account
                && (tracked.perm_id == 0 || order.perm_id == 0)
                && reference.is_some()
                && (order.client_id == state.client_id
                    || (order.client_id == 0 && order.order_id == 0 && order.perm_id > 0))
            {
                // The reference can survive a changed or reset API route. The row alone
                // cannot establish the incarnation or prove the pending order absent.
                evidence = Listing::Ambiguous;
            }
        }
        unsettled.unwrap_or(evidence)
    }

    // The listing of an identified row when it settles the read, else None to go on reading. An
    // open row that leaves the order unsettled is kept, and a completed row of the same order
    // settles over it, but one with another permanent ID is an older incarnation's, which matched
    // only by the raw order ID
    fn settling_listing(
        listing: Listing,
        row: &ListedOrder,
        unsettled: &mut Option<Listing>,
    ) -> Option<Listing> {
        match (&listing, &*unsettled) {
            (
                Listing::Listed {
                    meaning: OrderMeaning::Unsettled,
                    ..
                },
                _,
            ) if !row.completed => {
                unsettled.get_or_insert(listing);
                None
            }
            (
                Listing::Listed { perm_id, .. },
                Some(Listing::Listed {
                    perm_id: open_perm_id,
                    ..
                }),
            ) if row.completed && *perm_id > 0 && *open_perm_id > 0 && perm_id != open_perm_id => {
                None
            }
            _ => Some(listing),
        }
    }

    // What `order_meaning` reads of a listed row in the order's context: the row, then the status
    // TWS sent after it when the row alone leaves the order unsettled, as a row carries no
    // `why_held`. A cancel the order waits on is the only reason the library leaves a working row
    // unsettled when the row reads working without it, and the cancel has not ended the order
    fn listed_meaning(row: &ListedOrder, context: &OrderContext<'_>) -> OrderMeaning {
        let meaning = Self::row_meaning(row, context);

        if meaning == OrderMeaning::Unsettled && context.pending == Some(OrderRequest::Cancel) {
            let without_cancel = OrderContext {
                pending: None,
                ..*context
            };

            if let working @ OrderMeaning::Working { .. } = Self::row_meaning(row, &without_cancel)
            {
                return working;
            }
        }
        meaning
    }

    fn row_meaning(row: &ListedOrder, context: &OrderContext<'_>) -> OrderMeaning {
        let frame = if row.completed {
            OrderFrame::Completed(&row.data)
        } else {
            OrderFrame::Open(&row.data)
        };

        match order_meaning(frame, context) {
            Some(OrderMeaning::Unsettled) | None => row
                .status
                .as_ref()
                .and_then(|status| order_meaning(OrderFrame::Status(status), context))
                .unwrap_or(OrderMeaning::Unsettled),
            Some(meaning) => meaning,
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    // A read's result in a run of order list reads: done, timed out on one list, or failed
    // otherwise
    #[derive(Clone, Copy, Debug)]
    enum ListRead {
        Done,
        TimedOut(OrderList),
        Failed,
    }

    // Counts each read under its link, `secs` after the start, and returns what each count logs
    // for
    fn count_reads(reads: &[(ListRead, UnconfirmedLink, u64)]) -> Vec<Option<OrderList>> {
        let start = tokio::time::Instant::now();
        let mut timeouts = OrderListTimeouts::default();
        reads
            .iter()
            .map(|&(read, link, secs)| {
                let result: anyhow::Result<()> = match read {
                    ListRead::Done => Ok(()),
                    ListRead::TimedOut(list) => Err(anyhow::Error::new(OrderListTimedOut {
                        list,
                        timeout: Duration::from_secs(2),
                    })),
                    ListRead::Failed => Err(anyhow::anyhow!("not connected")),
                };
                timeouts.count(&result, link, start + Duration::from_secs(secs))
            })
            .collect()
    }

    fn link(tws: UnconfirmedTws, session: u64) -> UnconfirmedLink {
        UnconfirmedLink {
            tws,
            session,
            epoch: 0,
        }
    }

    // Three timed-out reads of one list in a row, with the link trusted, log once; a done or
    // failed read, a timeout of the other list for the open orders, an untrusted link, or a new
    // transport session ends the run
    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_order_list_timeouts_log_once_per_run() {
        use ListRead::{Done, Failed, TimedOut};
        use OrderList::{Completed, Open};

        let start = tokio::time::Instant::now().into_std();
        let up = link(UnconfirmedTws::Up, 0);
        let lost = link(UnconfirmedTws::Lost { since: start }, 0);
        let unknown = link(UnconfirmedTws::Unknown { since: start }, 0);
        let reads = [
            (TimedOut(Open), up, 0),
            (TimedOut(Open), up, 1),
            (TimedOut(Open), up, 2),
            (TimedOut(Open), up, 3),
            (Done, up, 4),
            (TimedOut(Open), up, 5),
            (Failed, up, 6),
            (TimedOut(Open), lost, 7),
            (TimedOut(Open), lost, 8),
            (TimedOut(Open), lost, 9),
            (TimedOut(Open), unknown, 10),
            (TimedOut(Open), unknown, 29),
            (TimedOut(Open), unknown, 30),
            (TimedOut(Open), up, 31),
            (TimedOut(Completed), up, 32),
            (TimedOut(Open), up, 33),
            (TimedOut(Completed), link(UnconfirmedTws::Up, 1), 34),
            (TimedOut(Completed), link(UnconfirmedTws::Up, 1), 35),
            (TimedOut(Completed), link(UnconfirmedTws::Up, 1), 36),
        ];

        assert_eq!(
            count_reads(&reads),
            vec![
                None,
                None,
                Some(Open),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(Completed),
            ]
        );
    }
}
