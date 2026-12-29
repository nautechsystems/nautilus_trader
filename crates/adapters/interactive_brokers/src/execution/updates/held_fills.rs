// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Fills held for an untracked order and the resolution of that order.

use super::*;

/// Longest a fill for an untracked order waits for the order details. It stays below the live
/// node's default `position_check_threshold_ms` of 5 seconds, so the continuous position check
/// cannot dispatch the held fill as an orderless fill first.
const FILL_HOLD_TIMEOUT: Duration = Duration::from_secs(3);

impl ExecutionSession {
    // Reports a duplicate broker order under its own client order ID. A status showing fills
    // the engine has not received resolves them first, so no fill is inferred from the status.
    pub(super) fn report_duplicate_order(
        &self,
        report: Unidentified<OrderStatusReport>,
        perm_id: i64,
    ) -> anyhow::Result<()> {
        let client_order_id = duplicate_client_order_id(self.account_id, perm_id)?;
        let report = report.named(client_order_id);

        if let Some(venue_ctx) = &self.venue
            && self
                .orders
                .lock()?
                .duplicate_fills_unresolved(perm_id, report.filled_qty.as_f64())
        {
            return self.hold_fill(
                venue_ctx,
                None,
                IbOrderSelector::PermId(perm_id),
                Some(client_order_id.into()),
            );
        }

        self.exec_sender
            .send(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
                report,
            ))))?;
        Ok(())
    }

    // Holds a fill for an order this client does not track while a task loads its contract and
    // resolves the order's details and executions, so the engine creates the order at its full
    // quantity and applies the real fills
    pub(super) fn hold_fill(
        &self,
        venue_ctx: &NoticeVenueContext,
        fill: Option<HeldFill>,
        target: IbOrderSelector,
        reference: Option<OrderReference>,
    ) -> anyhow::Result<()> {
        if !self.orders.lock()?.hold_fill(target, fill) {
            return Ok(());
        }

        let client = Arc::clone(&venue_ctx.client);
        let load_timeout = Duration::from_secs(venue_ctx.request_timeout_secs);
        let timeout = FILL_HOLD_TIMEOUT.min(load_timeout);
        let fetch_all_open_orders = venue_ctx.fetch_all_open_orders;
        let cancellation = venue_ctx.cancellation.child_token();
        let session = self.clone();

        let future = async move {
            tokio::select! {
                result = session.resolve_held_fills(&client, target, None, reference, timeout, load_timeout, fetch_all_open_orders) => {
                    if let Err(e) = result {
                        log::error!("Failed to deliver resolved IB order {}: {e}", target.label());
                    }
                }
                () = cancellation.cancelled() => {
                    if let Err(e) = session.forward_held_fills(target) {
                        log::error!("Failed to forward held IB fills of order {}: {e}", target.label());
                    }
                }
            }
        };

        if let Err(e) = venue_ctx.tasks.spawn(future) {
            log::warn!("Forwarding held IB fills after shutdown began: {e}");
            self.forward_held_fills(target)?;
        }

        Ok(())
    }

    // Emits the held fills of `target` as plain fill reports, leaving any discrepancy to position
    // reconciliation
    pub(in crate::execution) fn forward_held_fills(
        &self,
        target: IbOrderSelector,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;
        let held = state.fills_held.remove(&target).unwrap_or_default();
        let fills = self.held_fill_reports(&state, held);
        self.send_held_fills(&mut state, fills)
    }

    // Builds the fill report of each held fill whose contract is loaded, and drops the others
    fn held_fill_reports(&self, state: &OrderTrackerState, held: Vec<HeldFill>) -> Vec<FillReport> {
        let fills = held
            .into_iter()
            .filter_map(|fill| {
                self.held_fill_report(&fill)
                    .map_err(|e| {
                        log::error!(
                            "Dropping IB fill of execution {} on contract {}, which Nautilus never receives: {e:#}",
                            fill.execution.execution.execution_id,
                            fill.execution.contract.contract_id,
                        );
                    })
                    .ok()
            })
            .collect();
        self.order_references
            .identify(Some(state), Vec::new(), fills)
            .1
    }

    fn held_fill_report(&self, held: &HeldFill) -> anyhow::Result<Unidentified<FillReport>> {
        let execution = &held.execution;
        let instrument_id = self
            .loaded_instrument_id(&execution.contract)
            .with_context(|| {
                format!(
                    "IB contract ID {} of execution {} could not be loaded",
                    execution.contract.contract_id, execution.execution.execution_id
                )
            })?;
        let mut fill_report = parse_execution_to_unidentified_fill_report(
            &execution.execution,
            &execution.contract,
            held.commission,
            &held.commission_currency,
            instrument_id,
            self.account_id,
            &self.instrument_provider,
            held.ts_init,
            None,
        )?;
        fill_report.set_reference(held.reference);
        Ok(fill_report)
    }

    // Loads the contracts of the fills `scope` selects among those held for `target`, once each
    // for the whole resolution (`attempted`) and until `deadline`, including the contracts of
    // fills that are held while an earlier load runs. The fills stay held throughout, so a late
    // commission report reaches them
    async fn load_held_contracts(
        &self,
        client: &Client,
        target: IbOrderSelector,
        attempted: &Mutex<AHashSet<i32>>,
        deadline: tokio::time::Instant,
        scope: impl Fn(&HeldFill) -> bool,
    ) -> anyhow::Result<()> {
        loop {
            let contracts: Vec<Contract> = {
                let state = self.orders.lock()?;
                let mut attempted = attempted.lock();
                let mut unloaded: Vec<Contract> = Vec::new();

                for fill in state
                    .fills_held
                    .get(&target)
                    .into_iter()
                    .flatten()
                    .filter(|fill| scope(fill))
                {
                    let contract = &fill.execution.contract;

                    if self.loaded_instrument_id(contract).is_none()
                        && attempted.insert(contract.contract_id)
                    {
                        unloaded.push(contract.clone());
                    }
                }
                unloaded
            };

            if contracts.is_empty() {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let _ = tokio::time::timeout_at(
                deadline,
                self.instrument_provider
                    .load_reported_contracts(client, &contracts, left),
            )
            .await;
        }
    }

    // Takes from the fills held for `target` those that no order query has covered and whose
    // contract is loaded, in one step with the check. The others stay held, marked as waiting
    // only for their contract, and their execution IDs are returned
    fn take_loaded_fills_after_query(
        &self,
        state: &mut OrderTrackerState,
        target: IbOrderSelector,
    ) -> (Vec<HeldFill>, AHashSet<String>) {
        let mut ready = Vec::new();
        let mut waiting = AHashSet::new();
        let mut kept = Vec::new();

        for mut fill in state.fills_held.remove(&target).unwrap_or_default() {
            if fill.queried {
                kept.push(fill);
            } else if self
                .loaded_instrument_id(&fill.execution.contract)
                .is_some()
            {
                ready.push(fill);
            } else {
                fill.queried = true;
                waiting.insert(fill.execution.execution.execution_id.clone());
                kept.push(fill);
            }
        }

        if !kept.is_empty() {
            state.fills_held.insert(target, kept);
        }

        (ready, waiting)
    }

    // Keeps in `waiting` the execution IDs still held for `target`: another task can forward a
    // held fill while this one waits for a contract
    fn retain_held_waiting(
        &self,
        target: IbOrderSelector,
        waiting: &mut AHashSet<String>,
    ) -> anyhow::Result<()> {
        let state = self.orders.lock()?;
        let held: AHashSet<&str> = state
            .fills_held
            .get(&target)
            .into_iter()
            .flatten()
            .map(|fill| fill.execution.execution.execution_id.as_str())
            .collect();
        waiting.retain(|id| held.contains(id.as_str()));
        Ok(())
    }

    // Takes from the fills held for `target` those of `waiting` that need no more waiting, in one
    // step with the check: their contract is loaded, or its load was tried or `deadline` passed,
    // so they go out or are dropped
    fn take_fills_after_load(
        &self,
        state: &mut OrderTrackerState,
        target: IbOrderSelector,
        waiting: &AHashSet<String>,
        attempted: &Mutex<AHashSet<i32>>,
        deadline: tokio::time::Instant,
    ) -> Vec<HeldFill> {
        let attempted = attempted.lock();
        let past = tokio::time::Instant::now() >= deadline;
        let mut done = Vec::new();
        let mut kept = Vec::new();

        for fill in state.fills_held.remove(&target).unwrap_or_default() {
            if fill.queried
                && waiting.contains(&fill.execution.execution.execution_id)
                && (past
                    || attempted.contains(&fill.execution.contract.contract_id)
                    || self
                        .loaded_instrument_id(&fill.execution.contract)
                        .is_some())
            {
                done.push(fill);
            } else {
                kept.push(fill);
            }
        }

        if !kept.is_empty() {
            state.fills_held.insert(target, kept);
        }

        done
    }

    // Sends the order IB lists with its fills, after naming the client order and noting that the
    // fills of a duplicate are resolved, and takes from `held` the fills the order carries. Returns
    // the report and the trade IDs of its fills
    fn send_resolved_order(
        &self,
        state: &mut OrderTrackerState,
        target: IbOrderSelector,
        reference: Option<OrderReference>,
        mut report: Unidentified<OrderStatusReport>,
        mut fills: Vec<Unidentified<FillReport>>,
        held: &mut Vec<FillReport>,
    ) -> anyhow::Result<(OrderStatusReport, Vec<TradeId>)> {
        if reference.is_some() {
            report.set_reference(reference);
            for fill in &mut fills {
                fill.set_reference(reference);
            }
        }
        let (mut reports, fills) = self
            .order_references
            .identify(Some(state), vec![report], fills);
        let report = reports.pop().expect("one report per order");

        if let IbOrderSelector::PermId(perm_id) = target {
            state.observe_duplicate_fills_resolved(perm_id, report.filled_qty.as_f64());
        }

        held.retain(|fill| !fills.iter().any(|f| f.trade_id == fill.trade_id));
        parse::align_fill_instruments_to_orders(
            std::slice::from_ref(&report),
            held.iter_mut(),
            &self.instrument_provider,
        );
        let mut evidence = fills.clone();
        evidence.extend(
            held.iter()
                .filter(|fill| {
                    fill.instrument_id == report.instrument_id
                        && fill.venue_order_id == report.venue_order_id
                })
                .cloned(),
        );

        match self.merge_terminal_report(state, &report, &evidence) {
            Ok(Some((id, schedule))) => {
                held.retain(|fill| !evidence.iter().any(|row| row.trade_id == fill.trade_id));

                if schedule {
                    self.spawn_terminal_retry(id);
                }
                return Ok((report, evidence.iter().map(|fill| fill.trade_id).collect()));
            }
            Ok(None) => {}
            Err(e) => log::warn!(
                "Cannot merge IB order {} into its terminal recovery, sending it with its fills: {e:#}",
                report.venue_order_id
            ),
        }
        let trade_ids: Vec<TradeId> = fills.iter().map(|fill| fill.trade_id).collect();
        self.exec_sender
            .send(ExecutionEvent::Report(ExecutionReport::OrderWithFills(
                Box::new(report.clone()),
                fills,
            )))?;
        Ok((report, trade_ids))
    }

    // Runs the query of the order's details and executions with the load of the held fills'
    // contracts, so the query keeps its `timeout` however long a load takes. When the query ends,
    // the fills whose contracts are loaded go out, with the order when it resolved and as plain
    // reports otherwise, leaving any discrepancy to position reconciliation. The others stay held
    // until their own load ends, within `load_timeout` of the start. A query that failed is run
    // once more then, for up to `timeout` and within that time, as the contract it lacked can be
    // loaded by now, so the engine gets the order at its full quantity. The fills then go out as
    // plain reports, or for a contract that did not load are dropped.
    pub(in crate::execution) async fn resolve_held_fills(
        &self,
        client: &Client,
        target: IbOrderSelector,
        instrument_id: Option<InstrumentId>,
        reference: Option<OrderReference>,
        timeout: Duration,
        load_timeout: Duration,
        fetch_all_open_orders: bool,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + load_timeout;
        let attempted = Mutex::new(AHashSet::new());
        let query_ended = std::sync::atomic::AtomicBool::new(false);
        let mut query = Box::pin(tokio::time::timeout(
            timeout,
            self.order_details_with_fills(
                client,
                target,
                instrument_id,
                get_atomic_clock_realtime().get_time_ns(),
                fetch_all_open_orders,
                timeout,
                None,
            ),
        ));
        // The scope ends with the query: the fills held after it belong to a resolution of their own
        let mut load =
            Box::pin(
                self.load_held_contracts(client, target, &attempted, deadline, |fill| {
                    !fill.queried && !query_ended.load(std::sync::atomic::Ordering::Relaxed)
                }),
            );
        let mut load_done = false;
        let result = loop {
            tokio::select! {
                result = &mut query => {
                    query_ended.store(true, std::sync::atomic::Ordering::Relaxed);
                    break result;
                }
                loaded = &mut load, if !load_done => {
                    loaded?;
                    load_done = true;
                }
            }
        };

        // Keep held fills visible to late commissions until they are sent or transferred to
        // the tracked order. No async operation occurs inside this handoff.
        let (mut order, mut waiting, retry) = {
            let mut state = self.orders.lock()?;
            let (ready, waiting) = self.take_loaded_fills_after_query(&mut state, target);
            let ready_count = ready.len();
            let mut ready = self.held_fill_reports(&state, ready);
            let mut order = None;
            let mut retry = false;

            match result {
                Ok(Ok(Some((report, fills)))) => {
                    order = Some(self.send_resolved_order(
                        &mut state, target, reference, report, fills, &mut ready,
                    )?);
                }
                Ok(Ok(None)) => log::warn!(
                    "IB returned no details for order {}; forwarding {ready_count} held fills",
                    target.label(),
                ),
                Ok(Err(e)) => {
                    log::warn!(
                        "Failed to resolve IB order {}; forwarding {ready_count} held fills: {e:#}",
                        target.label()
                    );
                    retry = true;
                }
                Err(_) => {
                    log::warn!(
                        "Timed out resolving IB order {}; forwarding {ready_count} held fills",
                        target.label()
                    );
                    retry = true;
                }
            }
            self.send_held_fills(&mut state, ready)?;
            (order, waiting, retry)
        };

        if waiting.is_empty() {
            return Ok(());
        }

        if !load_done {
            let _ = tokio::time::timeout_at(deadline, &mut load).await;
        }
        // Every contract of a waiting fill is loaded or tried once this returns, which the fills
        // that arrived during a load have been too
        self.load_held_contracts(client, target, &attempted, deadline, |fill| {
            waiting.contains(&fill.execution.execution.execution_id)
        })
        .await?;
        self.retain_held_waiting(target, &mut waiting)?;

        let retry_time = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(timeout);

        if retry && !waiting.is_empty() && !retry_time.is_zero() {
            let retried = tokio::time::timeout(
                retry_time,
                Box::pin(self.order_details_with_fills(
                    client,
                    target,
                    instrument_id,
                    get_atomic_clock_realtime().get_time_ns(),
                    fetch_all_open_orders,
                    retry_time,
                    None,
                )),
            )
            .await;

            match retried {
                Ok(Ok(Some((report, fills)))) => {
                    let mut state = self.orders.lock()?;
                    order = Some(self.send_resolved_order(
                        &mut state,
                        target,
                        reference,
                        report,
                        fills,
                        &mut Vec::new(),
                    )?);
                }
                Ok(Ok(None)) => log::warn!(
                    "IB returned no details for order {} after its contracts loaded",
                    target.label(),
                ),
                Ok(Err(e)) => log::warn!(
                    "Failed again to resolve IB order {} after its contracts loaded: {e:#}",
                    target.label(),
                ),
                Err(_) => log::warn!(
                    "Timed out again resolving IB order {} after its contracts loaded",
                    target.label(),
                ),
            }
        }

        let mut state = self.orders.lock()?;
        let done = self.take_fills_after_load(&mut state, target, &waiting, &attempted, deadline);
        let mut done = self.held_fill_reports(&state, done);

        if let Some((report, trade_ids)) = &order {
            done.retain(|fill| !trade_ids.contains(&fill.trade_id));
            parse::align_fill_instruments_to_orders(
                std::slice::from_ref(report),
                &mut done,
                &self.instrument_provider,
            );
        }
        self.send_held_fills(&mut state, done)
    }

    fn send_held_fills(
        &self,
        state: &mut OrderTrackerState,
        fills: Vec<FillReport>,
    ) -> anyhow::Result<()> {
        let mut pending_ids = AHashSet::new();

        for fill in fills {
            if let Ok(IbOrderSelector::PermId(perm_id)) =
                IbOrderSelector::from_venue_order_id(&fill.venue_order_id)
                && let Some((&id, order)) = state.active_orders.iter_mut().find(|(_, order)| {
                    order.perm_id == perm_id
                        && order.instrument_id == fill.instrument_id
                        && order.terminal_pending.is_some()
                })
                && let Some(pending) = order.terminal_pending.as_mut()
            {
                pending.merge_fills(std::iter::once(fill));
                pending_ids.insert(id);
                continue;
            }
            self.exec_sender
                .send(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
                    fill,
                ))))?;
        }

        for id in pending_ids {
            self.publish_terminal_locked(state, id, false)?;
        }
        Ok(())
    }
}
