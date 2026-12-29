// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Terminal records awaiting their fills, and fills recovered from IB's executions.

use super::*;

/// How long after a Filled status the order's fills may still be missing before it is recovered
/// from its executions: an execution that arrived up to 2 s after the status has gone out by then,
/// with its commission report or after the commission wait and the flush tick.
const FILLED_EXECUTIONS_WAIT: Duration = Duration::from_secs(
    COMMISSION_REPORT_TIMEOUT.as_secs() + COMMISSION_FLUSH_INTERVAL.as_secs() + 2,
);

/// How long a Filled-status resolver takes when one other holder of the recovery lock is ahead of
/// it: [`FILLED_EXECUTIONS_WAIT`], that holder's hold of the lock, then its own. Each hold counts
/// a snapshot read, the retry's [`COMPLETED_LOOKUP_WITHIN_ACCEPTED`] wait, and the retry read,
/// each read within `request_timeout`. Further holders ahead (resolvers, order query retries,
/// scheduled terminal retries, a queued pass) and a retry scheduled after a failed read are not
/// counted.
pub(in crate::execution) const fn terminal_resolver_deadline(
    request_timeout: Duration,
) -> Duration {
    let lock_hold = request_timeout
        .saturating_mul(2)
        .saturating_add(COMPLETED_LOOKUP_WITHIN_ACCEPTED);
    FILLED_EXECUTIONS_WAIT.saturating_add(lock_hold.saturating_mul(2))
}

impl ExecutionSession {
    pub(super) fn publish_terminal_recovery(
        &self,
        order_id: i32,
        exhausted: bool,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;
        self.publish_terminal_locked(&mut state, order_id, exhausted)
    }

    pub(in crate::execution) fn publish_terminal_locked(
        &self,
        state: &mut OrderTrackerState,
        order_id: i32,
        exhausted: bool,
    ) -> anyhow::Result<()> {
        let Some(order) = state.active_orders.get(&order_id) else {
            return Ok(());
        };
        let Some(pending) = &order.terminal_pending else {
            return Ok(());
        };
        let mut seen = order.filled_trade_ids.clone();
        let fills: Vec<_> = pending
            .fills
            .iter()
            .filter_map(|fill| {
                if !seen.insert(fill.trade_id) {
                    return None;
                }
                let mut fill = fill.clone();
                fill.client_order_id = Some(order.client_order_id);
                Some(fill)
            })
            .collect();
        let explained = order.filled
            + fills
                .iter()
                .map(|fill| fill.last_qty.as_decimal())
                .sum::<Decimal>();
        let missing = pending.reported_filled - explained;
        if missing > Decimal::ZERO && !exhausted {
            return Ok(());
        }
        let perm_id = order.perm_id;
        let mut resolved = ResolvedTerminalRecovery {
            report: None,
            reported_filled: pending.reported_filled,
            fills: pending
                .fills
                .iter()
                .map(|fill| {
                    let mut fill = fill.clone();
                    fill.client_order_id = Some(order.client_order_id);
                    fill
                })
                .collect(),
            exhausted: missing > Decimal::ZERO,
        };

        if let Some(mut report) = pending.report.clone() {
            report.client_order_id = Some(order.client_order_id);
            let precision = u32::from(report.quantity.precision);
            let status_filled = |status: &IBOrderStatus| {
                Decimal::from_f64_retain(status.filled).map(|qty| qty.round_dp(precision))
            };
            let status_avg_px = |status: &IBOrderStatus| {
                status
                    .average_fill_price
                    .filter(|&price| parse::should_use_avg_fill_price(price, &order.instrument_id))
                    .and_then(|price| {
                        Decimal::from_f64_retain(from_ib_price(
                            price,
                            self.instrument_provider
                                .get_price_magnifier(&order.instrument_id),
                        ))
                    })
            };

            if let Some(status) = order
                .last_status
                .as_ref()
                .filter(|status| status.status == OrderStatusKind::Filled)
                && let Some(filled) = status_filled(status)
                && filled > report.filled_qty.as_decimal()
            {
                report.filled_qty = Quantity::from_decimal_dp(filled, report.quantity.precision)?;
                report.quantity = report.filled_qty;
                report.order_status = OrderStatus::Filled;
                report.avg_px = status_avg_px(status);
            }

            if explained > report.filled_qty.as_decimal() {
                // Executions, unlike a higher status-only quantity, prove these additional fills.
                // The older average cannot describe the larger cumulative quantity.
                report.filled_qty =
                    Quantity::from_decimal_dp(explained, report.quantity.precision)?;
                report.avg_px = None;
                if report.quantity.is_positive() && report.filled_qty >= report.quantity {
                    report.order_status = OrderStatus::Filled;
                }
            }

            if missing > Decimal::ZERO {
                // A list row has no average fill price, and a status gives one for the quantity
                // it showed
                if report.avg_px.is_none()
                    && let Some(status) = order.last_status.as_ref()
                    && status_filled(status) == Some(report.filled_qty.as_decimal())
                {
                    report.avg_px = status_avg_px(status);
                }

                // The engine infers a fill only at a price the report or its order has
                if report.avg_px.is_none() && report.price.is_none() {
                    log::error!(
                        "IB lists order {} with {missing} filled that no execution shows and gives no price for, so no fill is booked: its venue state needs reconciliation",
                        order.client_order_id
                    );
                } else {
                    log::warn!(
                        "IB terminal recovery for {} still lacks executions for {missing} after retry; reporting terminal status",
                        order.client_order_id
                    );
                }
            }
            let trade_ids: Vec<_> = fills.iter().map(|fill| fill.trade_id).collect();
            resolved.reported_filled = resolved.reported_filled.max(report.filled_qty.as_decimal());
            resolved.report = Some(report.clone());
            self.exec_sender
                .send(ExecutionEvent::Report(ExecutionReport::OrderWithFills(
                    Box::new(report),
                    fills,
                )))?;
            state.record_filled(order_id, explained, trade_ids);
        } else {
            if missing > Decimal::ZERO && order.perm_id > 0 {
                log::warn!(
                    "Cannot recover the fills of filled order {}, its venue state needs reconciliation: IB supplied no terminal order details",
                    order.client_order_id
                );
            }

            for fill in fills {
                let trade_id = fill.trade_id;
                let qty = fill.last_qty.as_decimal();
                self.exec_sender
                    .send(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
                        fill,
                    ))))?;
                let order = state
                    .active_orders
                    .get_mut(&order_id)
                    .expect("tracked order");
                order.filled_trade_ids.insert(trade_id);
                order.filled += qty;
            }
        }

        // A terminal report can be all that shows IB refused a child of a list
        if let Some(report) = &resolved.report
            && report.order_status == OrderStatus::Rejected
            && (state.list_entries.contains_key(&order_id)
                || state.restored_parents.contains_key(&order_id))
            && let Some(client_order_id) = report.client_order_id
        {
            let reason = report
                .cancel_reason
                .as_deref()
                .unwrap_or("IB gave no reason");
            self.cancel_refused_list(state, order_id, client_order_id, reason);
        }

        if perm_id > 0 {
            state.terminal_recovery_resolved.insert(perm_id, resolved);
        }
        state.finish_terminal_recovery(order_id);
        self.orders.terminal_resolved.notify_waiters();
        Ok(())
    }

    // All report sources join the same pending record while holding the tracker lock.
    pub(in crate::execution) fn merge_terminal_report(
        &self,
        state: &mut OrderTrackerState,
        report: &OrderStatusReport,
        fills: &[FillReport],
    ) -> anyhow::Result<Option<(i32, bool)>> {
        let target = IbOrderSelector::from_venue_order_id(&report.venue_order_id)?;
        state.record_report_fill_seen(report)?;
        let Some(order_id) = state.order_id_for_report(report)? else {
            return Ok(None);
        };
        let order = state.order(order_id).expect("tracked order");
        let new = order.terminal_pending.is_none();
        if new {
            let resolved = state.terminal_recovery_resolved.get(&order.perm_id);
            if resolved.is_some_and(|resolved| {
                !report.order_status.is_closed()
                    || resolved
                        .report
                        .as_ref()
                        .is_some_and(|published| report.filled_qty <= published.filled_qty)
            }) {
                // An in-flight query can return after the pending gate already retired this order.
                // Only executions that were never published can add evidence at this point.
                let order = state.order_mut(order_id).expect("tracked order");
                for fill in fills {
                    if order.filled_trade_ids.contains(&fill.trade_id) {
                        continue;
                    }
                    let mut fill = fill.clone();
                    fill.client_order_id = Some(order.client_order_id);
                    let trade_id = fill.trade_id;
                    let qty = fill.last_qty.as_decimal();
                    self.exec_sender
                        .send(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
                            fill,
                        ))))?;
                    order.filled_trade_ids.insert(trade_id);
                    order.filled += qty;
                }
                return Ok(Some((order_id, false)));
            }

            if !report.order_status.is_closed() {
                return Ok(None);
            }
        }

        if let IbOrderSelector::PermId(perm_id) = target
            && let Some(order) = state.order_mut(order_id)
            && order.perm_id == 0
        {
            order.perm_id = perm_id;
        }
        let evidence_seq = state.next_terminal_evidence_seq();
        let pending = state.stage_terminal(
            order_id,
            if report.order_status.is_closed() {
                report.filled_qty.as_decimal()
            } else {
                Decimal::ZERO
            },
            evidence_seq,
        )?;
        pending.merge_report(report);
        pending.merge_fills(fills.iter().cloned());
        self.publish_terminal_locked(state, order_id, false)?;
        Ok(Some((
            order_id,
            new && state.pending_terminal(order_id).is_some(),
        )))
    }

    pub(super) fn refresh_terminal_recovery(
        &self,
        order_id: i32,
        executions: &[Executions],
        exhausted: bool,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;
        let client_id = state.client_id;
        let Some(order) = state.active_orders.get_mut(&order_id) else {
            return Ok(());
        };
        let Some(pending) = order.terminal_pending.as_mut() else {
            return Ok(());
        };
        let instrument_id = order.instrument_id;
        let client_order_id = order.client_order_id;
        let target = IbOrderSelector::PermId(order.perm_id);
        let ids: AHashSet<_> = pending
            .executions
            .iter()
            .chain(executions)
            .filter_map(|row| match row {
                Executions::ExecutionData(data)
                    if data.execution.account == self.ib_account
                        && target.matches_execution(&data.execution, client_id) =>
                {
                    Some(data.execution.execution_id.clone())
                }
                _ => None,
            })
            .collect();

        for row in executions {
            match row {
                Executions::ExecutionData(data)
                    if ids.contains(&data.execution.execution_id)
                        && !pending.executions.iter().any(|old| matches!(old, Executions::ExecutionData(old) if old.execution.execution_id == data.execution.execution_id)) =>
                {
                    pending.executions.push(row.clone());
                }
                Executions::CommissionAndFeesReport(fee)
                    if ids.contains(&fee.execution_id) && !is_pending(fee) =>
                {
                    pending.executions.retain(|old| !matches!(old, Executions::CommissionAndFeesReport(old) if old.execution_id == fee.execution_id));
                    pending.executions.push(row.clone());
                }
                _ => {}
            }
        }

        // Keep complete executions when another execution in the reply still awaits its fee. The
        // last retry reports an execution still without a fee at zero commission, as the live
        // stream does after `COMMISSION_REPORT_TIMEOUT`, so its fill is not lost.
        let (_, unpaired) =
            parse::fill_matcher().pair_executions(pending.executions.iter().cloned());
        let fee_missing: Vec<_> = unpaired
            .executions
            .iter()
            .filter(|data| parse::expects_commission_report(data))
            .collect();
        let mut rows: Vec<_> = pending.executions.clone();

        if exhausted {
            for data in fee_missing {
                log::warn!(
                    "IB sent no commission report for execution {} of order {} before terminal recovery ended; reporting it with zero commission",
                    data.execution.execution_id,
                    order.client_order_id
                );
                rows.push(Executions::CommissionAndFeesReport(
                    ibapi::orders::CommissionAndFeesReport {
                        execution_id: data.execution.execution_id.clone(),
                        commission_and_fees: 0.0,
                        currency: data.contract.currency.to_string(),
                        ..Default::default()
                    },
                ));
            }
        } else {
            let missing: AHashSet<_> = fee_missing
                .iter()
                .map(|data| &data.execution.execution_id)
                .collect();
            rows.retain(|row| match row {
                Executions::ExecutionData(data) => !missing.contains(&data.execution.execution_id),
                Executions::CommissionAndFeesReport(fee) => !missing.contains(&fee.execution_id),
            });
        }
        let fills = if let Some(mut report) = pending.report.clone() {
            self.order_report_fills(&mut report, rows, get_atomic_clock_realtime().get_time_ns())
        } else {
            self.order_fills(
                rows,
                instrument_id,
                true,
                get_atomic_clock_realtime().get_time_ns(),
            )
        };

        match fills {
            Ok(fills) => {
                pending.merge_fills(fills.into_iter().map(|fill| fill.named(client_order_id)));
            }
            Err(e) => {
                log::warn!(
                    "IB terminal recovery for order {order_id} could not build fills: {e:#}"
                );
            }
        }

        Ok(())
    }

    pub(in crate::execution) async fn retry_terminal_recovery(
        &self,
        client: &Client,
        socket_session: u64,
        timeout_dur: Duration,
        candidates: &[i32],
        read_seq: u64,
    ) -> bool {
        let order_ids: Vec<_> = self
            .orders
            .state
            .lock()
            .pending_terminals()
            .filter_map(|(id, _, pending)| {
                (candidates.contains(&id) && pending.evidence_seq <= read_seq).then_some(id)
            })
            .collect();

        if order_ids.is_empty() {
            return self.terminal_recovery_done(read_seq);
        }
        // A read while TWS's link to IB is lost can omit executions. The restore notice schedules
        // the pass that retries.
        let started = client.restored_outages();
        if started.socket != socket_session || !link_held_since(client, started) {
            return false;
        }
        // Allow the execution history to catch up, then make one bounded execution read.
        tokio::time::sleep(COMPLETED_LOOKUP_WITHIN_ACCEPTED).await;

        if !link_held_since(client, started) {
            return false;
        }

        if !order_ids
            .iter()
            .any(|id| self.orders.state.lock().pending_terminal(*id).is_some())
        {
            return true;
        }
        let filter = InteractiveBrokersExecutionClient::execution_filter(
            self.ib_account,
            None,
            get_atomic_clock_realtime().get_time_ns(),
        );
        let deadline = tokio::time::Instant::now() + timeout_dur;
        let read = async {
            client
                .on_socket(socket_session)
                .executions(filter)
                .await?
                .collect_to_end_within(timeout_dur)
                .await
        };
        let (executions, read_failed) = match tokio::time::timeout(timeout_dur, read).await {
            Ok(Ok(rows)) => (rows, false),
            Ok(Err(e)) if recovery_socket_changed(&e) => return false,
            Ok(Err(e)) => {
                log::warn!("IB terminal execution retry failed: {e}");
                (Vec::new(), true)
            }
            Err(_) => {
                log::warn!("IB terminal execution retry timed out");
                (Vec::new(), true)
            }
        };
        self.instrument_provider
            .load_reported_contracts(
                client,
                executions.iter().filter_map(|row| match row {
                    Executions::ExecutionData(data) => Some(&data.contract),
                    Executions::CommissionAndFeesReport(_) => None,
                }),
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await;

        self.orders.state.lock().record_executions_seen(&executions);

        if !link_held_since(client, started) {
            return false;
        }
        let mut complete = true;

        for order_id in order_ids {
            // TWS can hold an executions request it receives before it reports a link loss, so
            // only a second failed read with no outage between ends the retries. A session
            // without venue access, as an order query's, cannot schedule a retry
            if read_failed && self.venue.is_some() {
                let failed_before = match self.orders.state.lock().pending_terminal_mut(order_id) {
                    Some(pending) => pending.failed_read.replace(started) == Some(started),
                    None => continue,
                };

                if !failed_before {
                    self.spawn_terminal_retry(order_id);
                    complete = false;
                    continue;
                }
            }

            if let Err(e) = self
                .refresh_terminal_recovery(order_id, &executions, true)
                .and_then(|()| self.publish_terminal_recovery(order_id, true))
            {
                log::warn!("Cannot publish IB terminal recovery for order {order_id}: {e:#}");
                complete = false;
            }
        }
        complete && self.terminal_recovery_done(read_seq)
    }

    // Whether no record staged from evidence as old as the read `read_seq` remains pending
    fn terminal_recovery_done(&self, read_seq: u64) -> bool {
        self.orders
            .state
            .lock()
            .pending_terminals()
            .all(|(_, _, pending)| pending.evidence_seq > read_seq)
    }

    // Recovers the fills of each order of `order_ids` that a read lists as finished
    pub(super) fn recover_listed_fills_of(&self, order_ids: &[i32], records: &[ListedOrder]) {
        let reads = match self.orders.lock() {
            Ok(state) => {
                let refused: Vec<i32> = order_ids
                    .iter()
                    .copied()
                    .filter(|id| state.cancel_refused_order_ids.contains(id))
                    .collect();
                self.order_reads(&state, &refused, records)
            }
            Err(e) => {
                log::error!("IB unconfirmed orders cannot lock order tracking: {e}");
                return;
            }
        };

        // The completed row of an order follows its open rows and is final, so it is found first
        // from the end
        for read in reads {
            if let Listing::Listed {
                status,
                perm_id,
                filled,
                ..
            } = read.listing
                && let Some(record) = records.iter().rev().find(|record| {
                    record.data.order.perm_id == perm_id
                        && (perm_id > 0 || record.data.order.order_id == read.order_id)
                })
            {
                self.recover_listed_fills(
                    read.order_id,
                    &record.data,
                    record.completed,
                    &status,
                    filled,
                );
            }
        }
    }

    // TWS refuses the cancel of an order that finished while the node was disconnected, and sends
    // no executions of it, so a finished listing that shows more than the booked fills ends such an
    // order only with them. The recovery holds the listed end, which it then reports also when its
    // reads fail
    pub(super) fn recover_listed_fills(
        &self,
        order_id: i32,
        data: &ibapi::orders::OrderData,
        completed: bool,
        status: &OrderStatusKind,
        filled: f64,
    ) {
        if filled <= 0.0 {
            return;
        }
        let end = match parse::listed_outcome(status, filled, None) {
            ListedOutcome::Open => return,
            ListedOutcome::Filled => OrderStatus::Filled,
            // Only an unfilled order is listed as rejected
            ListedOutcome::Canceled | ListedOutcome::Rejected(_) => OrderStatus::Canceled,
        };

        let tracked = {
            let mut state = self.orders.state.lock();

            if !state.cancel_refused_order_ids.contains(&order_id) {
                return;
            }

            if let Some(order) = state.active_orders.get_mut(&order_id)
                && order.perm_id == 0
            {
                order.perm_id = data.order.perm_id;
            }
            state
                .order(order_id)
                .map(|order| (order.instrument_id, order.client_order_id))
        };
        let Some((instrument_id, client_order_id)) = tracked else {
            return;
        };
        self.spawn_missing_fills_recovery(order_id, filled);

        match parse::parse_order_data_to_report(
            data,
            completed,
            instrument_id,
            self.account_id,
            &self.instrument_provider,
            self.clock.get_time_ns(),
        ) {
            Ok(report) => {
                let mut report = report.named(client_order_id);
                report.order_status = end;

                if let Some(pending) = self.orders.state.lock().pending_terminal_mut(order_id) {
                    pending.merge_report(&report);
                    pending.listed = true;
                }
            }
            Err(e) => log::warn!("Cannot report the listed end of IB order {order_id}: {e:#}"),
        }
    }

    // Recovers a filled order from its executions when the fills sent for it fall short of
    // `filled` once every execution IB sent has had time to go out. Paper TWS once sent a combo
    // order's Filled status and no execution frames, which left the order without its fills
    // until the next mass status.
    pub(super) fn spawn_missing_fills_recovery(&self, order_id: i32, filled: f64) {
        let Some(venue_ctx) = &self.venue else {
            return;
        };

        {
            let mut state = self.orders.state.lock();
            if state.pending_terminal(order_id).is_some() {
                return;
            }
            let Some(order) = state.order(order_id) else {
                return;
            };
            let Some(precision) = self
                .instrument_provider
                .find(&order.instrument_id)
                .map(|instrument| u32::from(instrument.size_precision()))
            else {
                return;
            };
            let Some(filled) = Decimal::from_f64_retain(filled).map(|qty| qty.round_dp(precision))
            else {
                return;
            };

            if order.filled.round_dp(precision) >= filled
                || state
                    .terminal_recovery_resolved
                    .get(&order.perm_id)
                    .is_some_and(|resolved| resolved.reported_filled >= filled)
            {
                return;
            }
            let evidence_seq = state.next_terminal_evidence_seq();
            if let Err(e) = state.stage_terminal(order_id, filled, evidence_seq) {
                log::warn!("Cannot stage IB terminal recovery: {e:#}");
                return;
            }
        }

        let client = Arc::clone(&venue_ctx.client);
        let socket_session = client.restored_outages().socket;
        let timeout_dur = Duration::from_secs(venue_ctx.request_timeout_secs);
        let fetch_all_open_orders = venue_ctx.fetch_all_open_orders;
        let cancellation = venue_ctx.cancellation.child_token();
        let session = self.clone();

        let future = async move {
            tokio::select! {
                () = tokio::time::sleep(FILLED_EXECUTIONS_WAIT) => {}
                () = cancellation.cancelled() => return,
            }

            let resolve = async {
                let _recovery = session.orders.recovery_lock.lock().await;

                if client.restored_outages().socket != socket_session || cancellation.is_cancelled()
                {
                    return;
                }

                let (order, filled, report_read, read_seq) = {
                    let mut state = session.orders.state.lock();
                    if let Err(e) = session.publish_terminal_locked(&mut state, order_id, false) {
                        log::warn!("Cannot publish IB terminal recovery: {e:#}");
                    }
                    let Some(order) = state.active_orders.get(&order_id) else {
                        return;
                    };
                    let Some(pending) = &order.terminal_pending else {
                        return;
                    };
                    let (order, filled, report_read) = (
                        order.clone(),
                        pending.reported_filled,
                        pending.report.is_some() && !pending.listed,
                    );
                    (
                        order,
                        filled,
                        report_read,
                        state.next_terminal_evidence_seq(),
                    )
                };

                if report_read && order.perm_id > 0 {
                    session
                        .retry_terminal_recovery(
                            &client,
                            socket_session,
                            timeout_dur,
                            &[order_id],
                            read_seq,
                        )
                        .await;
                    return;
                }

                log::warn!(
                    "IB reported order {} filled for {filled} but sent fills for {}; recovering its executions",
                    order.client_order_id,
                    order.filled,
                );

                if order.perm_id <= 0 {
                    log::warn!(
                        "Cannot recover the fills of filled order {}, its venue state needs reconciliation: IB never reported its permanent ID",
                        order.client_order_id
                    );
                    let mut state = session.orders.state.lock();
                    if let Err(e) = session.publish_terminal_locked(&mut state, order_id, true) {
                        log::warn!(
                            "Cannot publish IB terminal recovery for order {order_id}: {e:#}"
                        );
                    }
                    return;
                }
                let recovered = async {
                    let snapshot = OrderSnapshot::read(
                        &client,
                        socket_session,
                        timeout_dur,
                        fetch_all_open_orders,
                        session.ib_account,
                        &session.instrument_provider,
                        read_seq,
                        |snapshot| {
                            let _ = snapshot.recover_order(&session, order_id, &order, true);
                        },
                    )
                    .await?;
                    snapshot.map_or(Ok(None), |snapshot| {
                        session
                            .orders
                            .lock()?
                            .record_executions_seen(&snapshot.executions);
                        let result = snapshot.recover_order(&session, order_id, &order, false);
                        session.refresh_terminal_recovery(order_id, &snapshot.executions, false)?;
                        session.publish_terminal_recovery(order_id, false)?;
                        result
                    })
                }
                .await;

                session
                    .retry_terminal_recovery(
                        &client,
                        socket_session,
                        timeout_dur,
                        &[order_id],
                        read_seq,
                    )
                    .await;

                if let Err(e) = recovered {
                    log::warn!(
                        "Cannot recover the fills of filled order {}, its venue state needs reconciliation: {e:#}",
                        order.client_order_id
                    );
                }
            };
            tokio::select! {
                () = cancellation.cancelled() => {}
                () = resolve => {}
            }
        };

        if let Err(e) = venue_ctx.tasks.spawn(future) {
            log::warn!("Skipping recovery of IB order {order_id}'s fills, shutdown began: {e}");
        }
    }

    // No status and no list ends an order the lists omit, so its fills are booked from IB's
    // executions. They are read twice while the order stays open, and a read counts only when
    // TWS's link to IB held for it, as one while the link is lost can omit executions
    pub(super) fn spawn_unlisted_fills_recovery(
        &self,
        order_id: i32,
        client_order_id: ClientOrderId,
    ) {
        let unbooked = move |filled: Decimal| {
            log::error!(
                "Cannot book all fills of order {client_order_id} from IB's executions, with {filled} booked; its venue state needs reconciliation"
            );
        };
        // The booked quantity of the order while it is not filled in full
        let open_filled = move |session: &Self| {
            let state = session.orders.state.lock();
            let order = state.active_orders.get(&order_id)?;
            order
                .last_update
                .is_none_or(|(quantity, ..)| order.filled < quantity.as_decimal())
                .then_some(order.filled)
        };
        let Some(venue_ctx) = &self.venue else {
            if let Some(filled) = open_filled(self) {
                unbooked(filled);
            }
            return;
        };
        let client = Arc::clone(&venue_ctx.client);
        let timeout = Duration::from_secs(venue_ctx.request_timeout_secs);
        let cancellation = venue_ctx.cancellation.child_token();
        let session = self.clone();

        let future = async move {
            let resolve = async {
                let mut reads = 0;

                while reads < 2 {
                    tokio::time::sleep(COMPLETED_LOOKUP_WITHIN_ACCEPTED).await;
                    let _recovery = session.orders.recovery_lock.lock().await;
                    let started = client.restored_outages();

                    if !link_held_since(&client, started) {
                        continue;
                    }

                    if let Err(e) = session
                        .book_unlisted_fills(&client, order_id, timeout)
                        .await
                    {
                        log::warn!("Cannot read the executions of order {client_order_id}: {e:#}");
                    }

                    if open_filled(&session).is_none() {
                        return;
                    }

                    if link_held_since(&client, started) {
                        reads += 1;
                    }
                }

                if let Some(filled) = open_filled(&session) {
                    unbooked(filled);
                }
            };
            tokio::select! {
                () = cancellation.cancelled() => {}
                () = resolve => {}
            }
        };

        if let Err(e) = venue_ctx.tasks.spawn(future) {
            log::warn!("Skipping the executions read of IB order {order_id}, shutdown began: {e}");
        }
    }

    // Books each fill of `order_id` that IB's executions show
    async fn book_unlisted_fills(
        &self,
        client: &Client,
        order_id: i32,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let ts_init = self.clock.get_time_ns();
        let filter =
            InteractiveBrokersExecutionClient::execution_filter(self.ib_account, None, ts_init);
        let deadline = tokio::time::Instant::now() + timeout;
        let read = || async {
            client
                .executions(filter.clone())
                .await?
                .collect_to_end_within(timeout)
                .await
        };
        let mut rows = read().await?;
        reread_execution_commissions(&mut rows, deadline, read, |data| {
            data.execution.account == self.ib_account
        })
        .await;
        let (mut fills, unpaired) = parse::fill_matcher().pair_executions(rows);
        fills.extend(unpaired.fills);
        // A fill whose commission report never came goes out with zero commission
        fills.extend(unpaired.executions.into_iter().map(|execution| Fill {
            execution,
            commission: None,
            legs: Vec::new(),
        }));

        {
            let state = self.orders.lock()?;
            fills.retain(|fill| {
                let execution = &fill.execution.execution;
                execution.account == self.ib_account
                    && matches!(
                        state.correlate(
                            execution.client_id,
                            execution.order_id,
                            execution.perm_id,
                            &execution.order_ref,
                        ),
                        Ok(OrderCorrelation::Tracked { order_id: id, .. }
                            | OrderCorrelation::Duplicate { order_id: id, .. })
                            if id == order_id
                    )
            });
        }

        for fill in fills {
            self.handle_paired_execution(fill, ts_init).await?;
        }
        Ok(())
    }

    pub(super) fn spawn_terminal_retry(&self, order_id: i32) {
        let Some(venue) = &self.venue else {
            return;
        };
        let session = self.clone();
        let client = Arc::clone(&venue.client);
        let socket_session = client.restored_outages().socket;
        let timeout = Duration::from_secs(venue.request_timeout_secs);
        let cancellation = venue.cancellation.child_token();
        let future = async move {
            let resolve = async {
                let _recovery = session.orders.recovery_lock.lock().await;
                let read_seq = session.orders.state.lock().next_terminal_evidence_seq();
                session
                    .retry_terminal_recovery(
                        &client,
                        socket_session,
                        timeout,
                        &[order_id],
                        read_seq,
                    )
                    .await;
            };
            tokio::select! {
                () = cancellation.cancelled() => {}
                () = resolve => {}
            }
        };

        if let Err(e) = venue.tasks.spawn(future) {
            log::warn!("Skipping IB terminal recovery for order {order_id}: {e}");
        }
    }
}
