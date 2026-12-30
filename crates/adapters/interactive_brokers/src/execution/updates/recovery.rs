// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Recovery of the active orders after startup, a stream gap, or a link restore.

use super::*;

/// One recovery task with separate pending requests for stream gaps and link restores.
#[derive(Debug, Default)]
pub(in crate::execution) struct RecoveryState {
    pub(super) running: bool,
    pub(super) stream_pending: Option<u64>,
    pub(super) link_restore_pending: Option<u64>,
    /// Starts at the outage count sampled before the startup open-order read.
    /// Advances when a pass covering the new count is scheduled or guaranteed to follow.
    /// A later link loss can still prevent the pass from sending its requests.
    pub(super) restored_outages: Option<RestoredOutages>,
    pub(super) startup_reconnect: Option<(u64, StartupReconnect)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StartupReconnect {
    Pending,
    GapQueued,
    AwaitingGap,
    GapHandled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OrderRecovery {
    StreamGap,
    LinkRestore,
    ReconnectAndRestore,
}

impl RecoveryState {
    fn finish_startup_reconnect(&mut self, socket_session: u64, complete: bool) {
        let Some((session, status)) = self.startup_reconnect else {
            return;
        };

        if session != socket_session
            || !matches!(
                status,
                StartupReconnect::Pending | StartupReconnect::GapQueued
            )
        {
            return;
        }

        let status = if complete {
            StartupReconnect::GapHandled
        } else if status == StartupReconnect::GapQueued {
            self.stream_pending.get_or_insert(session);
            StartupReconnect::GapHandled
        } else {
            StartupReconnect::AwaitingGap
        };
        self.startup_reconnect = Some((session, status));
    }
}

/// The open orders, completed orders, and current day's executions IB lists, read once for a
/// recovery so every order it resolves is resolved from the same three replies.
pub(super) struct OrderSnapshot {
    /// The [`OrderTrackerState::terminal_evidence_seq`] the read took when it began.
    evidence_seq: u64,
    open: Vec<ibapi::orders::OrderData>,
    // Needed only for an order the open orders do not list
    pub(super) completed: anyhow::Result<Vec<ibapi::orders::OrderData>>,
    pub(super) executions: Vec<Executions>,
}

pub(super) fn recovery_socket_changed(error: &ibapi::Error) -> bool {
    matches!(
        error,
        ibapi::Error::Reconnecting | ibapi::Error::SocketReplaced { .. }
    )
}

impl OrderSnapshot {
    // Reads the three replies within one `timeout_dur`, and loads the contracts the executions
    // name that the provider does not hold, so their fills can be built. The completed orders
    // and the contracts are each needed only for some orders, so each may take half the time left
    // before the deadline: a reply that never ends then leaves only those orders unresolved.
    // Returns `None` when the socket changed, or TWS's link to IB was lost during the read, as the
    // replies can then omit orders and executions
    pub(super) async fn read(
        client: &Client,
        socket_session: u64,
        timeout_dur: Duration,
        fetch_all_open_orders: bool,
        ib_account: Ustr,
        instrument_provider: &InteractiveBrokersInstrumentProvider,
        evidence_seq: u64,
        stage_terminal: impl FnOnce(&Self),
    ) -> anyhow::Result<Option<Self>> {
        let started = client.restored_outages();
        let requests = client.on_socket(socket_session);
        let deadline = tokio::time::Instant::now() + timeout_dur;
        let half_time_left = || deadline.saturating_duration_since(tokio::time::Instant::now()) / 2;
        let read = async {
            let listing = if fetch_all_open_orders {
                requests.all_open_orders().await
            } else {
                requests.open_orders().await
            }
            .map_err(order_listing_error)?;
            let open = collect_order_data(listing, timeout_dur)
                .await
                .context("reading IB open orders")?;
            let completed = async {
                collect_completed_order_data(
                    requests
                        .completed_orders(ibapi::orders::ApiOnly::No)
                        .await?,
                    timeout_dur,
                )
                .await
            };
            let completed = tokio::time::timeout(half_time_left(), completed)
                .await
                .unwrap_or(Err(ibapi::Error::Timeout));
            let completed = match completed {
                Err(e) if recovery_socket_changed(&e) => return Err(e.into()),
                other => other,
            };
            let completed = completed.context("reading IB completed orders");
            let mut snapshot = Self {
                evidence_seq,
                open,
                completed,
                executions: Vec::new(),
            };
            stage_terminal(&snapshot);

            let filter = InteractiveBrokersExecutionClient::execution_filter(
                ib_account,
                None,
                get_atomic_clock_realtime().get_time_ns(),
            );
            let executions = requests
                .executions(filter)
                .await?
                .collect_to_end_within(timeout_dur)
                .await
                .context("reading IB executions")?;
            load_execution_contracts(instrument_provider, client, &executions, half_time_left())
                .await;

            snapshot.executions = executions;
            Ok::<_, anyhow::Error>(snapshot)
        };

        let result = tokio::time::timeout_at(deadline, read)
            .await
            .context("timed out querying IB")
            .flatten();

        if started.socket != socket_session || !link_held_since(client, started) {
            return Ok(None);
        }
        Self::finish_read(result)
    }

    fn finish_read(result: anyhow::Result<Self>) -> anyhow::Result<Option<Self>> {
        match result {
            Err(e) if e.downcast_ref().is_some_and(recovery_socket_changed) => Ok(None),
            other => other.map(Some),
        }
    }

    // Reports the order IB lists as terminal with all its executions, then stops tracking it.
    // An order IB still works only gets its accepted event if the outage hid it, and the fills
    // IB lists, which the engine skips when it already holds their trade IDs. Returns whether
    // IB lists the order as terminal, or `None` for an order TWS never acknowledged that neither
    // list shows.
    pub(super) fn recover_order(
        &self,
        session: &ExecutionSession,
        ib_order_id: i32,
        order: &TrackedOrder,
        stage_only: bool,
    ) -> anyhow::Result<Option<bool>> {
        if !stage_only
            && session
                .orders
                .lock()?
                .pending_terminal(ib_order_id)
                .is_some_and(|pending| pending.report.is_some())
        {
            session.refresh_terminal_recovery(ib_order_id, &self.executions, false)?;
            session.publish_terminal_recovery(ib_order_id, false)?;
            return Ok(Some(true));
        }
        let ib_account = session.ib_account;
        let client_id = session.orders.lock()?.client_id;
        let (data, completed) = if order.perm_id > 0 {
            let target = IbOrderSelector::PermId(order.perm_id);
            self.find_listed_order(target, ib_account, client_id)?
        } else {
            let Some((data, completed)) = self.find_unacknowledged_order(
                ib_order_id,
                order.client_order_id,
                ib_account,
                client_id,
            )?
            else {
                return Ok(None);
            };
            let mut state = session.orders.lock()?;
            let perm_id = data.order.perm_id;
            let order_ref = &data.order.order_ref;
            anyhow::ensure!(
                state.active_orders.get(&ib_order_id).is_some_and(|active| {
                    active.client_order_id == order.client_order_id
                        && (active.perm_id == 0 || active.perm_id == perm_id)
                }),
                "IB order tracking changed during recovery"
            );
            let correlation = state.correlate(client_id, ib_order_id, perm_id, order_ref)?;
            anyhow::ensure!(
                matches!(correlation, OrderCorrelation::Tracked { order_id, context }
                    if order_id == ib_order_id && context.client_order_id == order.client_order_id),
                "IB order snapshot conflicts with tracked order identity"
            );
            // The completed row can omit routing IDs, so bind the verified identity first
            state
                .active_orders
                .get_mut(&ib_order_id)
                .context("IB order tracking changed during recovery")?
                .perm_id = perm_id;
            (data, completed)
        };
        let target = IbOrderSelector::PermId(data.order.perm_id);
        let ts_init = get_atomic_clock_realtime().get_time_ns();
        let (snapshot, _) = session.order_details(
            data,
            completed,
            &[],
            target,
            Some(order.instrument_id),
            ts_init,
        )?;
        let (report, fills) = if snapshot.report().order_status.is_closed() {
            (snapshot, Vec::new())
        } else {
            // As a terminal record does, this leaves out an execution still without its
            // commission report, so it blocks no other fill. The retry of a pending record, the
            // stream, or a later read books it
            let unreported = unreported_executions(&self.executions);

            for data in unreported.iter().filter(|data| {
                data.execution.account == ib_account
                    && target.matches_execution(&data.execution, client_id)
            }) {
                log::warn!(
                    "IB sent no commission report for execution {} of order {}, so this recovery does not book it",
                    data.execution.execution_id,
                    order.client_order_id
                );
            }
            let mut executions = self.executions.clone();
            remove_executions(&mut executions, &unreported);
            session.order_details(
                data,
                completed,
                &executions,
                target,
                Some(order.instrument_id),
                ts_init,
            )?
        };
        let report = report.named(order.client_order_id);
        let fills: Vec<_> = fills
            .into_iter()
            .map(|fill| fill.named(order.client_order_id))
            .collect();

        if report.order_status.is_closed() {
            {
                let mut state = session.orders.lock()?;
                if state
                    .terminal_recovery_resolved
                    .get(&data.order.perm_id)
                    .is_some_and(|resolved| {
                        resolved
                            .report
                            .as_ref()
                            .is_some_and(|published| published.filled_qty >= report.filled_qty)
                    })
                {
                    return Ok(Some(true));
                }
                let Some(tracked) = state.order(ib_order_id).cloned() else {
                    anyhow::bail!("IB terminal tracking changed during recovery");
                };
                anyhow::ensure!(
                    tracked.perm_id == data.order.perm_id
                        && tracked.client_order_id == order.client_order_id,
                    "IB terminal recovery identity changed"
                );
                let pending = state.stage_terminal(
                    ib_order_id,
                    report.filled_qty.as_decimal(),
                    self.evidence_seq,
                )?;
                pending.merge_report(&report);
                pending.merge_fills(fills);
            }

            if !stage_only {
                session.refresh_terminal_recovery(ib_order_id, &self.executions, false)?;
                session.publish_terminal_recovery(ib_order_id, false)?;
            }
            return Ok(Some(true));
        }

        if stage_only {
            return Ok(None);
        }

        let acknowledged = IbOrderStatus::try_from(&data.order_state.status)
            .ok()
            .and_then(IbOrderStatus::acknowledgement_status)
            .is_some()
            || data.order.filled_quantity > 0.0;
        session
            .apply_recovered_order(
                ib_order_id,
                order.client_order_id,
                acknowledged,
                &report,
                fills,
            )
            .map(Some)
    }

    fn find_listed_order(
        &self,
        target: IbOrderSelector,
        ib_account: Ustr,
        client_id: i32,
    ) -> anyhow::Result<(&ibapi::orders::OrderData, bool)> {
        let found = match InteractiveBrokersExecutionClient::find_order_data(
            &self.open, target, ib_account, client_id,
        )? {
            Some(data) => Some((data, false)),
            None => {
                let completed = self
                    .completed
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{e:#}"))?;
                InteractiveBrokersExecutionClient::find_order_data(
                    completed, target, ib_account, client_id,
                )?
                .map(|data| (data, true))
            }
        };
        found.context("IB lists it neither as open nor as completed")
    }

    fn find_unacknowledged_order(
        &self,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        ib_account: Ustr,
        client_id: i32,
    ) -> anyhow::Result<Option<(&ibapi::orders::OrderData, bool)>> {
        anyhow::ensure!(ib_order_id > 0, "No positive IB order ID to recover");
        let completed = self
            .completed
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let target = IbOrderSelector::OrderId(ib_order_id);
        let mut found = None;
        // A completed record may omit the API ID. An execution alone does not establish order state
        let rows = self
            .open
            .iter()
            .map(|data| (data, false))
            .chain(completed.iter().map(|data| (data, true)));
        for (data, completed) in rows.filter(|(data, _)| {
            data.order.account == ib_account && target.matches_order(&data.order, client_id)
        }) {
            anyhow::ensure!(
                data.order.perm_id > 0
                    && parse::order_reference(&data.order.order_ref)
                        .is_some_and(|reference| reference.names(client_order_id))
                    && found.is_none_or(|(perm_id, _, _)| perm_id == data.order.perm_id),
                "IB snapshots do not establish a unique permanent ID for {client_order_id}"
            );
            found = Some((data.order.perm_id, data, completed));
        }
        let Some((perm_id, data, is_completed)) = found else {
            return Ok(None);
        };
        let target = IbOrderSelector::PermId(perm_id);
        let later = InteractiveBrokersExecutionClient::find_order_data(
            completed, target, ib_account, client_id,
        )?;
        Ok(Some(
            later.map_or((data, is_completed), |data| (data, true)),
        ))
    }
}

// Whether TWS's link to IB stayed up on the socket since `started`: no outage in progress and none
// ended. The link state is read first, so an outage that ends between the two reads still counts.
pub(in crate::execution) fn link_held_since(client: &Client, started: RestoredOutages) -> bool {
    client.is_connected()
        && !matches!(client.link_state().tws, TwsLink::Lost { .. })
        && client.restored_outages() == started
}

impl ExecutionSession {
    pub(super) fn recover_after_startup(&self) {
        let Some(venue) = &self.venue else {
            return;
        };
        let mut recovery = venue.recovery.lock();
        let Some(startup) = recovery.restored_outages else {
            return;
        };
        let current = venue.client.restored_outages();
        let reconnected = current.socket != startup.socket;
        // An open socket can still be handshaking. Let the registered order tap take its gap.
        if reconnected
            && (!venue.client.is_connected()
                || venue.client.restored_outages().socket != current.socket)
        {
            return;
        }
        let request = if reconnected && current.count > 0 {
            OrderRecovery::ReconnectAndRestore
        } else if reconnected {
            OrderRecovery::StreamGap
        } else if current.count > startup.count {
            OrderRecovery::LinkRestore
        } else if self
            .orders
            .state
            .lock()
            .pending_terminals()
            .next()
            .is_some()
        {
            OrderRecovery::StreamGap
        } else {
            return;
        };
        recovery.restored_outages = Some(current);
        recovery.startup_reconnect =
            reconnected.then_some((current.socket, StartupReconnect::Pending));
        self.spawn_order_recovery(venue, recovery, current.socket, request);
    }

    pub(super) fn recover_after_order_stream_gap(&self, reconnected: bool) {
        let Some(venue_ctx) = &self.venue else {
            log::warn!("IB order updates were missed and cannot be recovered without venue access");
            return;
        };
        let mut recovery = venue_ctx.recovery.lock();
        let current = venue_ctx.client.restored_outages();

        if reconnected
            && let Some((socket_session, status)) = &mut recovery.startup_reconnect
            && *socket_session == current.socket
        {
            match status {
                StartupReconnect::Pending => {
                    *status = StartupReconnect::GapQueued;
                    return;
                }
                StartupReconnect::GapQueued | StartupReconnect::GapHandled => return,
                StartupReconnect::AwaitingGap => *status = StartupReconnect::GapHandled,
            }
        }
        let new_socket = recovery
            .restored_outages
            .is_none_or(|previous| previous.socket != current.socket);
        if new_socket {
            recovery.restored_outages = Some(current);
        }
        let request = if new_socket && current.count > 0 {
            OrderRecovery::ReconnectAndRestore
        } else {
            OrderRecovery::StreamGap
        };
        self.spawn_order_recovery(venue_ctx, recovery, current.socket, request);
    }

    // TWS does not replay the order updates it sent while ibapi reconnected the transport or
    // while no order update stream was bound, so one task queries IB for every active order, one
    // order at a time
    fn spawn_order_recovery(
        &self,
        venue_ctx: &NoticeVenueContext,
        mut state: MutexGuard<'_, RecoveryState>,
        socket_session: u64,
        request: OrderRecovery,
    ) {
        if state.running {
            if request != OrderRecovery::LinkRestore {
                state.stream_pending = Some(socket_session);
            }

            if request != OrderRecovery::StreamGap {
                state.link_restore_pending = Some(socket_session);
            }
            log::debug!("IB order recovery is running; another pass follows it");
            return;
        }

        if request == OrderRecovery::ReconnectAndRestore {
            state.link_restore_pending = Some(socket_session);
        }
        state.running = true;
        drop(state);

        let client = Arc::clone(&venue_ctx.client);
        let timeout_dur = Duration::from_secs(venue_ctx.request_timeout_secs);
        let fetch_all_open_orders = venue_ctx.fetch_all_open_orders;
        let cancellation = venue_ctx.cancellation.child_token();
        let session = self.clone();
        let recovery = Arc::clone(&venue_ctx.recovery);

        let future = async move {
            let passes = async {
                // An all-client listing can raise TWS's order-ID floor on the intact socket
                let mut next_pass = Some((
                    socket_session,
                    fetch_all_open_orders && request != OrderRecovery::LinkRestore,
                ));

                while let Some((socket_session, list_all)) = next_pass {
                    let complete = !cancellation.is_cancelled()
                        && client.restored_outages().socket == socket_session
                        && session
                            .recover_active_orders(&client, socket_session, timeout_dur, list_all)
                            .await;

                    let mut recovery = recovery.lock();
                    recovery.finish_startup_reconnect(socket_session, complete);
                    next_pass = if let Some(session) = recovery.stream_pending.take() {
                        Some((session, fetch_all_open_orders))
                    } else {
                        recovery
                            .link_restore_pending
                            .take()
                            .map(|session| (session, false))
                    };
                    recovery.running = next_pass.is_some();
                }
            };

            tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    log::info!("IB order recovery canceled");
                    *recovery.lock() = RecoveryState::default();
                }
                () = passes => {}
            }
        };

        if let Err(e) = venue_ctx.tasks.spawn(future) {
            log::warn!("Skipping IB order recovery, shutdown began: {e}");
            *venue_ctx.recovery.lock() = RecoveryState::default();
        }
    }

    async fn recover_active_orders(
        &self,
        client: &Client,
        socket_session: u64,
        timeout_dur: Duration,
        fetch_all_open_orders: bool,
    ) -> bool {
        let _recovery = self.orders.recovery_lock.lock().await;

        if client.restored_outages().socket != socket_session {
            return false;
        }
        let (read_seq, pending_before) = {
            let mut state = self.orders.state.lock();
            let pending_before: Vec<_> = state
                .pending_terminals()
                .filter_map(|(id, _, pending)| pending.report.is_some().then_some(id))
                .collect();
            (state.next_terminal_evidence_seq(), pending_before)
        };
        let mut active: Vec<_> = match self.orders.lock() {
            Ok(state) => state
                .active_orders
                .iter()
                .filter(|(_, order)| {
                    order
                        .terminal_pending
                        .as_ref()
                        .is_none_or(|pending| pending.report.is_none())
                })
                .map(|(ib_order_id, order)| {
                    let grouped = state.group_for_client(order.client_order_id).is_some()
                        && order.terminal_pending.is_none();
                    (*ib_order_id, order.clone(), grouped)
                })
                .collect(),
            Err(e) => {
                log::error!("IB order recovery could not lock tracking: {e}");
                return false;
            }
        };
        active.sort_unstable_by_key(|(ib_order_id, ..)| *ib_order_id);
        let mut recovery_ids = pending_before;
        recovery_ids.extend(active.iter().map(|(id, ..)| *id));

        log::info!(
            "IB order updates were missed; recovering {} active orders from IB open orders, completed orders, and executions",
            active.len()
        );

        if active.is_empty() {
            return self
                .retry_terminal_recovery(
                    client,
                    socket_session,
                    timeout_dur,
                    &recovery_ids,
                    read_seq,
                )
                .await;
        }

        let (mut terminal, mut working, mut unresolved) = (0_usize, 0_usize, 0_usize);
        let mut unlisted = Vec::new();
        let snapshot = match OrderSnapshot::read(
            client,
            socket_session,
            timeout_dur,
            fetch_all_open_orders,
            self.ib_account,
            &self.instrument_provider,
            read_seq,
            |snapshot| {
                for (order_id, order, grouped) in &active {
                    if !grouped {
                        let _ = snapshot.recover_order(self, *order_id, order, true);
                    }
                }
            },
        )
        .await
        {
            Ok(Some(snapshot)) => Ok(snapshot),
            Ok(None) => return false,
            Err(e) => Err(e),
        };

        if let Ok(snapshot) = &snapshot
            && let Ok(mut state) = self.orders.lock()
        {
            state.record_executions_seen(&snapshot.executions);
        }

        for (ib_order_id, order, grouped) in active {
            let result = if grouped {
                Err(anyhow::anyhow!("it has duplicate broker identities"))
            } else {
                match &snapshot {
                    Ok(snapshot) => snapshot.recover_order(self, ib_order_id, &order, false),
                    Err(e) => Err(anyhow::anyhow!("reading IB orders failed: {e:#}")),
                }
            };

            match result {
                Ok(Some(true)) => terminal += 1,
                Ok(Some(false)) => working += 1,
                Ok(None) if order.pending_creation_possible() => {
                    unlisted.push((ib_order_id, order.client_order_id));
                }
                Ok(None) => {
                    unresolved += 1;
                    log::warn!(
                        "Cannot recover order {} after missed IB order updates, its venue state needs reconciliation: IB lists no order with its API order ID and reference",
                        order.client_order_id
                    );
                }
                Err(e) => {
                    unresolved += 1;
                    log::warn!(
                        "Cannot recover order {} after missed IB order updates, its venue state needs reconciliation: {e:#}",
                        order.client_order_id
                    );
                }
            }
        }

        if let Ok(snapshot) = &snapshot {
            for order_id in recovery_ids.iter().copied() {
                if let Err(e) = self
                    .refresh_terminal_recovery(order_id, &snapshot.executions, false)
                    .and_then(|()| self.publish_terminal_recovery(order_id, false))
                {
                    log::warn!("Cannot apply IB terminal recovery for order {order_id}: {e:#}");
                }
            }
        }
        let (handed_over, skipped) = self.hand_over_unlisted_orders(unlisted);

        log::info!(
            "IB order recovery done: {terminal} terminal, {working} working, {unresolved} unresolved, {handed_over} handed over, {skipped} skipped"
        );
        self.retry_terminal_recovery(client, socket_session, timeout_dur, &recovery_ids, read_seq)
            .await
            && snapshot.is_ok_and(|snapshot| snapshot.completed.is_ok())
    }

    // Hands the orders both of IB's order lists show nowhere, and that TWS never acknowledged, over
    // to the unconfirmed orders as if a 1104 named them, and returns how many it took and how many
    // it left, each with its reason logged.
    //
    // Three other paths read "IB lists the order nowhere", each with its own evidence. The
    // unconfirmed orders reject an order two reads list nowhere. The presence check after an
    // error notice rejects it at once, as the notice says IB refused it. The query of an order
    // with the strategy's cancel pending takes the cancel as done. A recovery pass has neither a
    // notice nor a cancel, and one list read can precede TWS creating an order, so it leaves the
    // judgment to the unconfirmed orders. An order with a permanent ID, which TWS acknowledged,
    // is still reported unresolved when no list shows it, as nothing then says it was never
    // created.
    fn hand_over_unlisted_orders(&self, unlisted: Vec<(i32, ClientOrderId)>) -> (usize, usize) {
        if unlisted.is_empty() {
            return (0, 0);
        }
        let total = unlisted.len();
        let mut kept = Vec::new();
        let handed_over = self.step_unconfirmed_named(self.clock.get_time_ns(), |state| {
            unlisted
                .into_iter()
                .filter(|&(order_id, client_order_id)| {
                    let kept_for = state.unlisted_order_kept(order_id, client_order_id);
                    if let Some(reason) = kept_for {
                        kept.push((order_id, client_order_id, reason));
                    }
                    kept_for.is_none()
                })
                .collect()
        });

        for (order_id, client_order_id, reason) in &kept {
            log::debug!(
                "IB order recovery does not hand over order {client_order_id} (IB order ID {order_id}): {reason}"
            );
        }

        match handed_over {
            Ok(order_ids) => {
                if !order_ids.is_empty() {
                    log::warn!(
                        "IB order recovery found no listed order for {} orders TWS never acknowledged, so they are handed over to the unconfirmed orders: {order_ids:?}",
                        order_ids.len(),
                    );
                }
                (order_ids.len(), kept.len())
            }
            Err(e) => {
                log::error!("IB order recovery could not hand over unlisted orders: {e}");
                (0, total)
            }
        }
    }

    pub(in crate::execution) fn apply_recovered_order(
        &self,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        acknowledged: bool,
        report: &OrderStatusReport,
        fills: Vec<FillReport>,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(!report.order_status.is_closed(), "Expected working order");
        if report.order_status != OrderStatus::PendingCancel
            && let Ok(IbOrderSelector::PermId(perm_id)) =
                IbOrderSelector::from_venue_order_id(&report.venue_order_id)
            && self.reopen_unconfirmed_cancel(
                ib_order_id,
                client_order_id,
                perm_id,
                report.ts_init,
            )?
        {
            self.spawn_cancel_again(ib_order_id, None);
        }

        let mut state = self.orders.lock()?;
        // The order ID can name another order by the time IB's lists are read
        anyhow::ensure!(
            state
                .order(ib_order_id)
                .is_some_and(|order| order.client_order_id == client_order_id),
            "IB order tracking changed during recovery"
        );

        if (acknowledged || report.filled_qty.is_positive())
            && let Some(order) = state.active_orders.get_mut(&ib_order_id)
        {
            self.emit_order_accepted_and_replay(
                order,
                report.venue_order_id,
                report.ts_init,
                report.ts_init,
            )?;
        }

        if report.filled_qty.is_positive() {
            state.record_fill_seen(ib_order_id);
        }

        if let Some(pending) = state.pending_terminal_mut(ib_order_id) {
            pending.merge_fills(fills);
            self.publish_terminal_locked(&mut state, ib_order_id, false)?;
            return Ok(true);
        }
        let order = state
            .order_mut(ib_order_id)
            .context("IB order tracking changed during recovery")?;

        for fill in fills {
            if order.filled_trade_ids.contains(&fill.trade_id) {
                continue;
            }
            let (trade_id, qty) = (fill.trade_id, fill.last_qty.as_decimal());
            self.exec_sender
                .send(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
                    fill,
                ))))?;
            order.filled_trade_ids.insert(trade_id);
            order.filled += qty;
        }

        Ok(false)
    }

    pub(super) fn recover_after_link_restore(&self, lagged: bool) {
        let Some(venue) = &self.venue else {
            return;
        };
        let mut recovery = venue.recovery.lock();
        let current = venue.client.restored_outages();
        let observed = match recovery.restored_outages {
            Some(previous) if previous.socket == current.socket => previous.count,
            // The order tap handles a new socket first, even if notices arrive here sooner
            Some(_) => return,
            None => 0,
        };

        if current.count <= observed || venue.client.link_state().tws != TwsLink::Up {
            return;
        }
        // The dispatcher can count several restores before the notice consumer polls the first
        let count = if lagged { current.count } else { observed + 1 };
        recovery.restored_outages = Some(RestoredOutages { count, ..current });
        self.spawn_order_recovery(venue, recovery, current.socket, OrderRecovery::LinkRestore);
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    impl ExecutionSession {
        pub(in crate::execution) fn outage_watermark(&self) -> Option<RestoredOutages> {
            self.venue
                .as_ref()
                .unwrap()
                .recovery
                .lock()
                .restored_outages
        }

        pub(in crate::execution) fn recover_since_startup(&self, startup: RestoredOutages) {
            self.venue
                .as_ref()
                .unwrap()
                .recovery
                .lock()
                .restored_outages = Some(startup);
            self.recover_after_startup();
        }
    }

    #[rstest]
    #[case::reconnecting(ibapi::Error::Reconnecting, true)]
    #[case::replaced(ibapi::Error::SocketReplaced { expected: 1, current: 2 }, true)]
    #[case::timeout(ibapi::Error::Timeout, false)]
    fn test_recovery_abandons_displaced_socket_reads(
        #[case] error: ibapi::Error,
        #[case] abandon: bool,
    ) {
        assert_eq!(recovery_socket_changed(&error), abandon);
        let result = OrderSnapshot::finish_read(Err(
            anyhow::Error::new(error).context("reading IB executions")
        ));

        if abandon {
            assert!(matches!(result, Ok(None)));
        } else {
            assert!(matches!(result, Err(e) if e.to_string() == "reading IB executions"));
        }
    }
}
