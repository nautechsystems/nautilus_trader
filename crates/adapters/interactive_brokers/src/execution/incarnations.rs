// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Tracks distinct venue orders sharing a Nautilus order reference.

use super::{core::*, parse::parse_order_data_to_report};
use crate::common::enums::IbAction;

/// Returns the client order ID reporting a venue order that shares another order's reference.
///
/// The engine models one physical order per client order ID, so each additional permanent ID
/// reaches it as an external order under this ID.
pub(super) fn duplicate_client_order_id(
    account_id: AccountId,
    perm_id: i64,
) -> anyhow::Result<ClientOrderId> {
    Ok(ClientOrderId::new_checked(format!(
        "DUP-{}:{}:{}",
        account_id.as_str().len(),
        account_id,
        parse::ib_venue_order_id(0, perm_id)
    ))?)
}

#[derive(Clone, Debug)]
pub(super) struct BrokerIncarnation {
    pub(super) data: Option<ibapi::orders::OrderData>,
    pub(super) route: Option<(i32, i32)>,
    pub(super) terminal: bool,
    pub(super) seen: bool,
    pub(super) route_conflict: bool,
    /// Filled quantity already delivered to the engine together with its executions.
    pub(super) filled_resolved: f64,
}

#[derive(Clone, Debug)]
pub(super) struct OrderIncarnationGroup {
    pub(super) parent: TrackedOrder,
    pub(super) account_id: AccountId,
    pub(super) primary_order_id: i32,
    pub(super) members: AHashMap<i64, BrokerIncarnation>,
}

impl OrderTrackerState {
    pub(super) fn observe_order_binding(&mut self, binding: &ibapi::orders::OrderBound) {
        if let Some(parent) = self.incarnation_parents.get(&binding.perm_id).copied()
            && let Some(member) = self
                .groups
                .get_mut(&parent)
                .and_then(|group| group.members.get_mut(&binding.perm_id))
        {
            member.route = Some((binding.client_id, binding.order_id));
            member.route_conflict = false;
            member.seen = !member.terminal;
        }
    }

    pub(super) fn group_for_client(&self, client_order_id: ClientOrderId) -> Option<ClientOrderId> {
        if self.groups.contains_key(&client_order_id) {
            return Some(client_order_id);
        }

        self.groups.iter().find_map(|(parent, group)| {
            group
                .members
                .keys()
                .any(|perm_id| {
                    duplicate_client_order_id(group.account_id, *perm_id).ok()
                        == Some(client_order_id)
                })
                .then_some(*parent)
        })
    }

    pub(super) fn incarnation_data(&self, perm_id: i64) -> Option<&ibapi::orders::OrderData> {
        self.incarnation_member(perm_id)?.data.as_ref()
    }

    // A status showing more filled than the engine received executions for must resolve them
    // first; otherwise the engine infers a fill that the real execution later repeats
    pub(super) fn duplicate_fills_unresolved(&self, perm_id: i64, filled: f64) -> bool {
        self.incarnation_member(perm_id)
            .is_some_and(|member| filled > member.filled_resolved)
    }

    pub(super) fn observe_duplicate_fills_resolved(&mut self, perm_id: i64, filled: f64) {
        let Some(parent) = self.incarnation_parents.get(&perm_id).copied() else {
            return;
        };

        let group = if self.groups.contains_key(&parent) {
            self.groups.get_mut(&parent)
        } else {
            self.group_history.get_mut(&parent)
        };

        if let Some(member) = group.and_then(|group| group.members.get_mut(&perm_id)) {
            member.filled_resolved = member.filled_resolved.max(filled);
        }
    }

    pub(super) fn incarnation_member(&self, perm_id: i64) -> Option<&BrokerIncarnation> {
        let parent = self.incarnation_parents.get(&perm_id)?;
        self.groups
            .get(parent)
            .or_else(|| self.group_history.get(parent))?
            .members
            .get(&perm_id)
    }

    pub(super) fn group_cancel_candidates(
        &self,
        instrument_id: InstrumentId,
        account_id: AccountId,
        order_side: Option<OrderSide>,
    ) -> impl Iterator<Item = ClientOrderId> + '_ {
        self.groups
            .iter()
            .filter(move |(_, group)| {
                group.parent.instrument_id == instrument_id
                    && group.account_id == account_id
                    && order_side.is_none_or(|side| side == group.parent.order_side)
                    && group.members.values().any(|member| !member.terminal)
            })
            .map(|(parent, _)| *parent)
    }

    pub(super) fn group_context(&self, perm_id: i64) -> Option<(i32, TrackedOrder, AccountId)> {
        let parent = self.incarnation_parents.get(&perm_id)?;
        let group = self
            .groups
            .get(parent)
            .or_else(|| self.group_history.get(parent))?;
        Some((
            group.primary_order_id,
            group.parent.clone(),
            group.account_id,
        ))
    }

    pub(super) fn record_incarnation(
        &mut self,
        primary_order_id: i32,
        parent: &TrackedOrder,
        account_id: AccountId,
        perm_id: i64,
        data: Option<&ibapi::orders::OrderData>,
        completed: bool,
    ) {
        let parent_id = parent.client_order_id;
        if !self.groups.contains_key(&parent_id) {
            let group = self.group_history.remove(&parent_id).unwrap_or_else(|| {
                let mut members = AHashMap::new();
                let snapshot = self.order_snapshots.get(&parent.perm_id).cloned();
                members.insert(
                    parent.perm_id,
                    BrokerIncarnation {
                        route: Some((self.client_id, primary_order_id)),
                        terminal: self.is_terminal_order(primary_order_id),
                        seen: false,
                        route_conflict: false,
                        filled_resolved: 0.0,
                        data: snapshot,
                    },
                );

                OrderIncarnationGroup {
                    parent: parent.clone(),
                    account_id,
                    primary_order_id,
                    members,
                }
            });

            self.groups.insert(parent_id, group);
        }

        let group = self.groups.get_mut(&parent_id).expect("group was inserted");
        self.incarnation_parents.insert(parent.perm_id, parent_id);
        self.incarnation_parents.insert(perm_id, parent_id);
        let new_member = !group.members.contains_key(&perm_id);

        let member = group.members.entry(perm_id).or_insert(BrokerIncarnation {
            data: None,
            route: None,
            terminal: false,
            seen: false,
            route_conflict: false,
            filled_resolved: 0.0,
        });

        if let Some(data) = data {
            let terminal = completed
                || matches!(
                    data.order_state.status,
                    OrderStatusKind::Filled
                        | OrderStatusKind::Cancelled
                        | OrderStatusKind::ApiCancelled
                );
            let route = (data.order.client_id, data.order.order_id);
            member.route_conflict |= member.seen && member.route != Some(route);
            member.route = Some(route);
            member.terminal |= terminal;
            member.seen = !member.terminal;
            let mut snapshot = data.clone();

            if let Some(previous) = &member.data {
                if previous.order_state.status == OrderStatusKind::Filled
                    || (member.terminal && !terminal)
                {
                    snapshot.order_state.status = previous.order_state.status.clone();
                }

                snapshot.order.filled_quantity = snapshot
                    .order
                    .filled_quantity
                    .max(previous.order.filled_quantity);
            }

            member.data = Some(snapshot);
        }

        if new_member {
            log::warn!(
                "IB order {parent_id} has multiple permanent IDs: {} and {perm_id}; retaining separate broker orders",
                parent.perm_id
            );
        }
    }

    pub(super) fn observe_order_data(
        &mut self,
        data: &ibapi::orders::OrderData,
        account_id: AccountId,
        completed: bool,
    ) -> anyhow::Result<Option<TrackedOrder>> {
        let correlation = self.correlate(
            data.order.client_id,
            data.order.order_id,
            data.order.perm_id,
            &data.order.order_ref,
        )?;

        match correlation {
            OrderCorrelation::Tracked { order_id, context } => {
                if data.order.perm_id > 0 {
                    self.order_snapshots
                        .insert(data.order.perm_id, data.clone());
                    if let Some(order) = self.order_mut(order_id)
                        && order.perm_id == 0
                    {
                        order.perm_id = data.order.perm_id;
                    }
                }

                if self.groups.contains_key(&context.client_order_id) {
                    self.record_incarnation(
                        order_id,
                        &context,
                        account_id,
                        data.order.perm_id,
                        Some(data),
                        completed,
                    );
                }

                Ok(None)
            }
            OrderCorrelation::Duplicate { order_id, context } => {
                self.record_incarnation(
                    order_id,
                    &context,
                    account_id,
                    data.order.perm_id,
                    Some(data),
                    completed,
                );
                Ok(Some(context))
            }
            OrderCorrelation::Untracked { .. } => Ok(None),
        }
    }

    pub(super) fn observe_incarnation_status(
        &mut self,
        status: &IBOrderStatus,
    ) -> Option<(TrackedOrder, ibapi::orders::OrderData)> {
        let parent_id = *self.incarnation_parents.get(&status.perm_id)?;
        let group = self.groups.get_mut(&parent_id)?;
        let member = group.members.get_mut(&status.perm_id)?;
        let was_terminal = member.terminal;
        let terminal = matches!(
            status.status,
            OrderStatusKind::Filled | OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled
        );
        member.terminal |= terminal;
        if let Some(data) = member.data.as_mut() {
            if !was_terminal
                || status.status == OrderStatusKind::Filled
                || (terminal && data.order_state.status != OrderStatusKind::Filled)
            {
                data.order_state.status = status.status.clone();
            }

            if status.filled.is_finite() && status.filled >= 0.0 {
                data.order.filled_quantity = data.order.filled_quantity.max(status.filled);
            }
        }

        if status.perm_id == group.parent.perm_id {
            return None;
        }

        member.data.clone().map(|data| (group.parent.clone(), data))
    }

    pub(super) fn group_cancel_routes(
        &self,
        parent_id: ClientOrderId,
        order_side: Option<OrderSide>,
    ) -> (Vec<(i64, i32)>, Vec<i64>) {
        let Some(group) = self.groups.get(&parent_id) else {
            return (Vec::new(), Vec::new());
        };

        let mut route_counts = AHashMap::new();

        for member in group
            .members
            .values()
            .filter(|member| !member.terminal && member.seen)
        {
            if let Some(route) = member.route {
                *route_counts.entry(route).or_insert(0_usize) += 1;
            }
        }

        let mut routes = Vec::new();
        let mut unresolved = Vec::new();

        for (perm_id, member) in &group.members {
            if member.terminal {
                continue;
            }

            // A sided request skips members whose broker side is unknown
            let member_side = member
                .data
                .as_ref()
                .map(|data| IbAction::from(data.order.action).order_side());

            if order_side.is_some_and(|side| member_side != Some(side)) {
                continue;
            }

            match member.route {
                Some((client_id, order_id))
                    if member.seen
                        && !member.route_conflict
                        && client_id == self.client_id
                        && order_id != 0
                        && route_counts.get(&(client_id, order_id)) == Some(&1) =>
                {
                    routes.push((*perm_id, order_id));
                }
                _ => unresolved.push(*perm_id),
            }
        }

        routes.sort_unstable();
        unresolved.sort_unstable();
        (routes, unresolved)
    }

    pub(super) fn order_notice_route_ambiguous(&self, order_id: i32) -> bool {
        let route = Some((self.client_id, order_id));
        let tracked_perm_id = self.active_orders.get(&order_id).map(|order| order.perm_id);

        // A raw notice can follow the terminal status of another member on the same route
        self.groups.values().any(|group| {
            group.members.iter().any(|(perm_id, member)| {
                member.route == route
                    && (member.route_conflict || tracked_perm_id != Some(*perm_id))
            })
        })
    }

    /// Returns whether another working order at this raw route already shows the requested terms,
    /// so an echo without a permanent ID cannot name the order it reports.
    pub(super) fn sibling_shows_modify(
        &self,
        order_id: i32,
        pending: &PendingModifyValues,
        size_increment: Quantity,
    ) -> bool {
        let route = Some((self.client_id, order_id));
        let tracked_perm_id = self.active_orders.get(&order_id).map(|order| order.perm_id);

        self.groups.values().any(|group| {
            group.members.iter().any(|(perm_id, member)| {
                member.route == route
                    && tracked_perm_id != Some(*perm_id)
                    && !member.terminal
                    && member
                        .data
                        .as_ref()
                        .is_some_and(|data| pending.matches(&data.order, size_increment))
            })
        })
    }

    pub(super) fn archive_finished_groups(&mut self) {
        let closed: Vec<_> = self
            .groups
            .iter()
            .filter_map(|(id, group)| {
                group
                    .members
                    .values()
                    .all(|member| member.terminal)
                    .then_some(*id)
            })
            .collect();

        for id in closed {
            if let Some(group) = self.groups.remove(&id) {
                for perm_id in group.members.keys() {
                    if let Ok(child) = duplicate_client_order_id(group.account_id, *perm_id) {
                        self.auxiliary_orders.remove(&child);
                        // A child pending terminal recovery keeps its route until publication
                        // evicts it
                        if self
                            .order_id_map
                            .get(&child)
                            .and_then(|order_id| self.active_orders.get(order_id))
                            .is_some_and(|order| {
                                order.client_order_id == child && order.terminal_pending.is_some()
                            })
                        {
                            continue;
                        }

                        if let Some(order_id) = self.order_id_map.remove(&child) {
                            if self
                                .active_orders
                                .get(&order_id)
                                .is_some_and(|order| order.client_order_id == child)
                            {
                                let order = self
                                    .active_orders
                                    .remove(&order_id)
                                    .expect("owned child was checked");
                                self.terminal_orders.insert(order_id, order);
                            }

                            if self.venue_order_id_map.get(&order_id) == Some(&child) {
                                self.venue_order_id_map.remove(&order_id);
                            }
                        }
                    }
                }

                self.group_history.insert(id, group);
            }
        }

        self.incarnation_parents
            .retain(|_, id| self.groups.contains_key(id) || self.group_history.contains_key(id));
    }
}

impl ExecutionSession {
    #[allow(clippy::too_many_arguments)] // Group cancel preserves command correlation and routing context.
    pub(super) async fn cancel_incarnation_group(
        &self,
        parent_id: ClientOrderId,
        client: &Arc<Client>,
        ts_init: UnixNanos,
        request_timeout_secs: u64,
        fetch_all_open_orders: bool,
        order_side: Option<OrderSide>,
        parent_pending_cancel: bool,
        causation_id: Option<UUID4>,
    ) -> Result<(), CommandFailure> {
        let prepared = self
            .prepare_incarnation_cancels(
                parent_id,
                client,
                ts_init,
                request_timeout_secs,
                fetch_all_open_orders,
                order_side,
            )
            .await
            .map_err(|e| {
                CommandFailure::not_sent(format!("Failed to resolve cancel routes: {e:#}"))
            })?;

        let Some((routes, parent)) = prepared else {
            return Ok(());
        };

        let mut failures = Vec::new();
        let mut sent = false;

        for (client_order_id, perm_id, order_id) in routes {
            if let Ok(mut state) = self.orders.lock() {
                state.open_request(order_id, OrderRequest::Cancel);
            }
            let send = tokio::time::timeout(
                Duration::from_secs(request_timeout_secs),
                client.cancel_order(order_id),
            )
            .await;

            match send {
                // A strategy cancel already published the parent's PENDING_CANCEL
                Ok(Ok(_)) if client_order_id == parent_id && parent_pending_cancel => {
                    sent = true;
                }
                Ok(Ok(_)) => {
                    sent = true;

                    let event = OrderPendingCancel::new(
                        parent.trader_id,
                        parent.strategy_id,
                        parent.instrument_id,
                        client_order_id,
                        Some(self.account_id),
                        UUID4::new(),
                        ts_init,
                        ts_init,
                        false,
                        Some(parse::ib_venue_order_id(order_id, perm_id)),
                        causation_id,
                    );

                    if let Err(e) = self
                        .exec_sender
                        .send(ExecutionEvent::Order(OrderEventAny::PendingCancel(event)))
                    {
                        log::error!(
                            "IB cancel was sent but pending state could not be delivered: {e}"
                        );
                    }
                }
                Ok(Err(e)) => {
                    let failure =
                        InteractiveBrokersExecutionClient::classify_order_submit_error(&e);
                    log::warn!("IB cancel failed for permanent ID {perm_id}: {failure:?}");

                    if matches!(
                        failure,
                        CommandFailure::NotSent(_) | CommandFailure::VenueRejected(_)
                    ) && let Ok(mut state) = self.orders.lock()
                    {
                        state.close_unsent_request(order_id, OrderRequest::Cancel);
                    }
                    failures.push(failure);
                }
                Err(e) => {
                    failures.push(CommandFailure::ambiguous(format!(
                        "Cancel for permanent ID {perm_id} timed out: {e}"
                    )));
                }
            }
        }

        self.orders
            .lock()
            .map_err(|e| {
                CommandFailure::ambiguous(format!(
                    "Failed to archive cancel routes after dispatch: {e}"
                ))
            })?
            .archive_finished_groups();

        if !sent && !failures.is_empty() {
            if failures
                .iter()
                .all(|failure| matches!(failure, CommandFailure::NotSent(_)))
            {
                return Err(CommandFailure::not_sent(format!(
                    "No broker cancellation was sent: {failures:?}"
                )));
            }

            if failures
                .iter()
                .all(|failure| !matches!(failure, CommandFailure::Ambiguous(_)))
            {
                return Err(CommandFailure::venue_rejected(format!(
                    "Broker cancellation was refused: {failures:?}"
                )));
            }
        }

        Ok(())
    }

    async fn prepare_incarnation_cancels(
        &self,
        parent_id: ClientOrderId,
        client: &Arc<Client>,
        ts_init: UnixNanos,
        request_timeout_secs: u64,
        fetch_all_open_orders: bool,
        order_side: Option<OrderSide>,
    ) -> anyhow::Result<Option<(Vec<(ClientOrderId, i64, i32)>, TrackedOrder)>> {
        ensure_order_listing_link(client)?;

        let parent = {
            let mut state = self.orders.lock()?;
            if let Some(group) = state.groups.get_mut(&parent_id) {
                for member in group.members.values_mut() {
                    member.seen = false;
                    member.route_conflict = false;
                }
                group.parent.clone()
            } else {
                return Ok(None);
            }
        };

        let timeout_dur = Duration::from_secs(request_timeout_secs);
        let refresh = self.refresh_incarnation_cancel_routes(
            parent_id,
            client,
            ts_init,
            fetch_all_open_orders,
            timeout_dur,
        );
        let unresolved_fills = tokio::time::timeout(timeout_dur, refresh)
            .await
            .context("timed out refreshing IB order incarnations")??;

        // Terminal statuses during the refresh can archive the group, which leaves no routes
        let (routes, unresolved) = self
            .orders
            .lock()?
            .group_cancel_routes(parent_id, order_side);

        for perm_id in unresolved_fills {
            let target = IbOrderSelector::PermId(perm_id);

            if self.orders.lock()?.hold_fill(target, None) {
                self.resolve_held_fills(
                    client,
                    target,
                    Some(parent.instrument_id),
                    Some(duplicate_client_order_id(self.account_id, perm_id)?.into()),
                    timeout_dur,
                    timeout_dur,
                    fetch_all_open_orders,
                )
                .await?;
            }
        }

        if !unresolved.is_empty() {
            log::warn!(
                "IB cancellation for {parent_id} has unresolved or unbound permanent IDs {unresolved:?}; no group completion is inferred"
            );
        }

        let routes = routes
            .into_iter()
            .map(|(perm_id, order_id)| {
                let client_order_id = if perm_id == parent.perm_id {
                    parent_id
                } else {
                    duplicate_client_order_id(self.account_id, perm_id)?
                };

                Ok((client_order_id, perm_id, order_id))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        Ok::<_, anyhow::Error>(Some((routes, parent)))
    }

    async fn refresh_incarnation_cancel_routes(
        &self,
        parent_id: ClientOrderId,
        client: &Arc<Client>,
        ts_init: UnixNanos,
        fetch_all_open_orders: bool,
        timeout: Duration,
    ) -> anyhow::Result<Vec<i64>> {
        let mut unresolved_fills = Vec::new();

        for completed in [false, true] {
            let rows = if completed {
                collect_completed_order_data(
                    client.completed_orders(ibapi::orders::ApiOnly::No).await?,
                    timeout,
                )
                .await?
            } else {
                collect_order_data(
                    request_open_orders(client, fetch_all_open_orders).await?,
                    timeout,
                )
                .await?
            };

            for data in rows {
                if data.order.account != self.ib_account {
                    continue;
                }

                if let Some(perm_id) =
                    self.observe_cancel_incarnation(parent_id, &data, completed, ts_init)?
                {
                    unresolved_fills.push(perm_id);
                }
            }
        }

        Ok(unresolved_fills)
    }

    fn observe_cancel_incarnation(
        &self,
        parent_id: ClientOrderId,
        data: &ibapi::orders::OrderData,
        completed: bool,
        ts_init: UnixNanos,
    ) -> anyhow::Result<Option<i64>> {
        let (parent, primary_id) = {
            let state = self.orders.lock()?;

            let Some(group) = state.groups.get(&parent_id) else {
                return Ok(None);
            };

            if !group.members.contains_key(&data.order.perm_id)
                && !parse::order_reference(&data.order.order_ref)
                    .is_some_and(|reference| reference.names(parent_id))
            {
                return Ok(None);
            }

            (group.parent.clone(), group.primary_order_id)
        };

        anyhow::ensure!(
            self.instrument_provider.contract_identifies_instrument(
                &data.contract,
                parent.instrument_id,
                ContractSource::OrderEcho,
            )?,
            "IB shared order reference {parent_id} has conflicting instruments"
        );
        {
            let mut state = self.orders.lock()?;

            // Recording into a group archived since the check above would restore it
            if !state.groups.contains_key(&parent_id) {
                return Ok(None);
            }

            state.record_incarnation(
                primary_id,
                &parent,
                self.account_id,
                data.order.perm_id,
                Some(data),
                completed,
            );
        }

        if data.order.perm_id == parent.perm_id {
            return Ok(None);
        }

        let perm_id = data.order.perm_id;
        let report = parse_order_data_to_report(
            data,
            completed,
            parent.instrument_id,
            self.account_id,
            &self.instrument_provider,
            ts_init,
        )?
        .named(duplicate_client_order_id(self.account_id, perm_id)?);

        // Resolved after this open-orders stream ends
        if self
            .orders
            .lock()?
            .duplicate_fills_unresolved(perm_id, report.filled_qty.as_f64())
        {
            return Ok(Some(perm_id));
        } else {
            self.exec_sender
                .send(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
                    report,
                ))))?;
        }

        Ok(None)
    }
}
