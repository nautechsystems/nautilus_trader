// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Executions, commission reports, and the fills they emit.

use super::*;

// The order a fill of an untracked order waits for: IB's permanent ID when it has one
fn held_fill_target(execution: &ibapi::orders::Execution) -> IbOrderSelector {
    if execution.perm_id > 0 {
        IbOrderSelector::PermId(execution.perm_id)
    } else {
        IbOrderSelector::OrderId(execution.order_id)
    }
}

impl ExecutionSession {
    pub(super) fn execution_in_account(&self, exec_data: &ExecutionData) -> anyhow::Result<bool> {
        anyhow::ensure!(
            !exec_data.execution.account.is_empty(),
            "IB execution {} has no account identity",
            exec_data.execution.execution_id
        );
        Ok(exec_data.execution.account == self.ib_account)
    }

    pub(super) fn execution_context(
        &self,
        exec_data: &ExecutionData,
    ) -> anyhow::Result<(i32, Option<TrackedOrder>, Option<OrderReference>)> {
        anyhow::ensure!(
            exec_data.execution.shares.is_finite()
                && exec_data.execution.shares > 0.0
                && exec_data.execution.price.is_finite(),
            "IB execution {} has invalid price or quantity",
            exec_data.execution.execution_id
        );
        let execution = &exec_data.execution;
        let correlation = {
            let state = self.orders.lock()?;
            let correlation = state.correlate(
                execution.client_id,
                execution.order_id,
                execution.perm_id,
                &execution.order_ref,
            )?;

            if let OrderCorrelation::Tracked { order_id, context } = &correlation
                && execution.client_id == state.client_id
                && execution.order_id > 0
                && execution.order_id != *order_id
                && !state.order(*order_id).is_some_and(|tracked| {
                    execution.perm_id > 0 && tracked.perm_id == execution.perm_id
                })
                && !(context.acknowledged
                    && execution.perm_id == 0
                    && exec_data.contract.contract_id > 0
                    && exec_data.contract.security_type
                        != Some(ibapi::contracts::SecurityType::Spread)
                    && self
                        .resolve_spread_leg_id(exec_data, context.instrument_id)
                        .is_ok())
            {
                // Only a leg execution of an acknowledged combo may use its reference on a different route.
                return Ok((execution.order_id, None, None));
            }
            correlation
        };

        let context = match &correlation {
            OrderCorrelation::Tracked { context, .. }
            | OrderCorrelation::Duplicate { context, .. } => Some(context),
            OrderCorrelation::Untracked { .. } => None,
        };

        if let Some(context) = context {
            let instrument = self
                .instrument_provider
                .find(&context.instrument_id)
                .with_context(|| {
                    format!(
                        "IB execution instrument {} is unavailable",
                        context.instrument_id
                    )
                })?;

            if !instrument.is_spread() {
                let contract = self
                    .instrument_provider
                    .resolve_contract_for_instrument(context.instrument_id)?;
                anyhow::ensure!(
                    contract.contract_id == 0
                        || exec_data.contract.contract_id == 0
                        || contract.contract_id == exec_data.contract.contract_id,
                    "IB execution {} conflicts with its tracked contract",
                    exec_data.execution.execution_id
                );

                let expected_side = if context.order_side == OrderSide::Buy {
                    "BOT"
                } else {
                    "SLD"
                };

                anyhow::ensure!(
                    matches!(&correlation, OrderCorrelation::Duplicate { .. })
                        || exec_data.execution.side.as_str() == expected_side,
                    "IB execution {} conflicts with its tracked side",
                    exec_data.execution.execution_id
                );
            }
        }

        match correlation {
            OrderCorrelation::Tracked { order_id, context } => {
                let mut state = self.orders.lock()?;
                if !state.accept_pending_creation_evidence(
                    order_id,
                    &context,
                    execution.client_id,
                    execution.order_id,
                    execution.perm_id,
                    Report::Execution,
                ) {
                    return Ok((execution.order_id, None, None));
                }

                if exec_data.execution.perm_id > 0
                    && let Some(order) = state.order_mut(order_id)
                    && order.client_order_id == context.client_order_id
                    && order.perm_id == 0
                {
                    order.perm_id = exec_data.execution.perm_id;
                }

                Ok((order_id, Some(context), None))
            }
            OrderCorrelation::Untracked { reference } => {
                Ok((exec_data.execution.order_id, None, reference))
            }
            OrderCorrelation::Duplicate { order_id, context } => {
                self.orders.lock()?.record_incarnation(
                    order_id,
                    &context,
                    self.account_id,
                    exec_data.execution.perm_id,
                    None,
                    false,
                );
                let client_order_id =
                    duplicate_client_order_id(self.account_id, exec_data.execution.perm_id)?;
                Ok((order_id, None, Some(client_order_id.into())))
            }
        }
    }

    pub(in crate::execution) async fn flush_executions_without_commission(
        &self,
        fill_matcher: &Arc<Mutex<FillMatcher>>,
        executions_without_currency: &mut AHashSet<String>,
        now: std::time::Instant,
    ) -> anyhow::Result<()> {
        let expired = fill_matcher
            .lock()
            .take_expired_at(COMMISSION_REPORT_TIMEOUT, now);

        for fill in expired.fills {
            log::warn!(
                "IB combo fill {} did not complete within 5 seconds; emitting the parts that arrived",
                fill.execution.execution.execution_id,
            );
            self.handle_paired_execution(fill, self.clock.get_time_ns())
                .await?;
        }

        for report in expired.reports {
            log::debug!(
                "Dropping IB commissionReport for execution {} that no live execution claimed",
                report.execution_id
            );
        }

        for exec_data in expired.executions {
            let execution_id = exec_data.execution.execution_id.clone();
            let commission_currency = self
                .instrument_provider
                .get_instrument_id_by_contract_id(exec_data.contract.contract_id)
                .and_then(|instrument_id| self.instrument_provider.find(&instrument_id))
                .map_or_else(
                    || exec_data.contract.currency.to_string(),
                    |instrument| instrument.quote_currency().code.to_string(),
                );

            if commission_currency.is_empty() {
                // Keep the execution pending so a late commissionReport or instrument load can
                // still resolve it; aborting here would drop the other expired entries. It
                // expires again on every flush, so the error is logged once
                if executions_without_currency.insert(execution_id.clone()) {
                    log::error!(
                        "Commission currency unavailable for IB execution {execution_id}; keeping the fill pending",
                    );
                }

                if fill_matcher.lock().put_back(exec_data).is_some() {
                    log::error!(
                        "IB execution {execution_id} could not be kept pending; its fill is dropped",
                    );
                }
                continue;
            }

            executions_without_currency.remove(&execution_id);
            let pending_received = {
                let mut state = self.orders.lock()?;
                let received = state.pending_commission_reports.contains(&execution_id);
                state.pending_commission_reports.remove(&execution_id);
                received
            };

            if pending_received {
                log::warn!(
                    "IB sent only a pending commissionReport (fee -1.0) for execution {execution_id} within 5 seconds; emitting with zero commission",
                );
            } else {
                log::warn!(
                    "IB commissionReport for execution {execution_id} did not arrive within 5 seconds, and no pending report came; emitting with zero commission",
                );
            }

            if let Err(e) = self
                .handle_execution_data(
                    &exec_data,
                    self.clock.get_time_ns(),
                    0.0,
                    &commission_currency,
                )
                .await
            {
                log::error!(
                    "Failed to emit IB execution {execution_id} after commission timeout: {e}",
                );
            }
        }

        Ok(())
    }

    // Drops the executions and commission reports the matcher still holds, with a log naming
    // each, as the stream that would pair them has stopped
    pub(in crate::execution) fn drop_unpaired_fills(&self, fill_matcher: &Arc<Mutex<FillMatcher>>) {
        let unpaired = fill_matcher.lock().take_expired(Duration::ZERO);

        for fill in unpaired.fills {
            log::warn!(
                "Dropping IB combo fill {}: the order update stream stopped before it completed",
                fill.execution.execution.execution_id,
            );
        }

        for exec_data in unpaired.executions {
            log::warn!(
                "Dropping IB execution {}: the order update stream stopped before its commission report arrived",
                exec_data.execution.execution_id,
            );
        }

        for report in unpaired.reports {
            log::warn!(
                "Dropping IB commissionReport for execution {}: the order update stream stopped before its execution arrived",
                report.execution_id,
            );
        }
    }

    // Emits a paired execution with its commission report, or with zero commission when IB
    // sends no report for its kind. A combo fill's legs go out first, as the leg fills carry the
    // account changes and the combo fill completes the spread order.
    pub(super) async fn handle_paired_execution(
        &self,
        fill: Fill,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let Fill {
            execution,
            commission,
            legs,
        } = fill;
        let parts = legs
            .into_iter()
            .map(|leg| (leg.execution, leg.commission))
            .chain(std::iter::once((execution, commission)));

        for (execution, commission) in parts {
            if commission.is_some() {
                self.orders
                    .lock()?
                    .pending_commission_reports
                    .remove(&execution.execution.execution_id);
            }

            let (commission, commission_currency) = commission.map_or_else(
                || (0.0, execution.contract.currency.to_string()),
                |report| (report.commission_and_fees, report.currency),
            );

            self.handle_execution_data(&execution, ts_init, commission, &commission_currency)
                .await?;
        }

        Ok(())
    }

    pub(in crate::execution) async fn handle_execution_data(
        &self,
        exec_data: &ExecutionData,
        ts_init: UnixNanos,
        commission: f64,
        commission_currency: &str,
    ) -> anyhow::Result<()> {
        if !self.execution_in_account(exec_data)? {
            return Ok(());
        }

        let (tracking_order_id, tracked_context, reference) = self.execution_context(exec_data)?;

        let instrument_id = if let Some(context) = tracked_context.as_ref() {
            context.instrument_id
        } else if let Some(venue_ctx) = self
            .venue
            .as_ref()
            .filter(|_| !parse::is_option_exercise_execution(&exec_data.execution))
        {
            // The fill is held before its contract loads, so a commission report that arrives
            // meanwhile reaches it
            let held = HeldFill {
                execution: exec_data.clone(),
                commission,
                commission_currency: commission_currency.to_string(),
                ts_init,
                reference,
                queried: false,
            };
            return self.hold_fill(
                venue_ctx,
                Some(held),
                held_fill_target(&exec_data.execution),
                reference,
            );
        } else {
            match (self.loaded_instrument_id(&exec_data.contract), &self.venue) {
                (Some(instrument_id), _) => instrument_id,
                (None, Some(venue_ctx)) => {
                    self.spawn_exercise_fill(
                        exec_data,
                        reference,
                        ts_init,
                        commission,
                        commission_currency,
                        venue_ctx,
                    );
                    return Ok(());
                }
                (None, None) => self.resolve_contract_instrument_id(
                    &exec_data.contract,
                    ContractSource::Execution,
                )?,
            }
        };

        let is_bag = matches!(
            exec_data.contract.security_type,
            Some(ibapi::contracts::SecurityType::Spread)
        );

        let spread_instrument_id = tracked_context
            .as_ref()
            .map(|context| context.instrument_id);

        let is_spread = if let Some(spread_id) = spread_instrument_id {
            if let Some(instrument) = self.instrument_provider.find(&spread_id) {
                instrument.is_spread()
            } else {
                false
            }
        } else {
            false
        };

        let avg_px = tracked_context.as_ref().and_then(|context| context.avg_px);
        let venue_order_id = parse::ib_venue_order_id(
            tracking_order_id,
            if exec_data.execution.perm_id == 0 {
                tracked_context
                    .as_ref()
                    .map_or(0, |context| context.perm_id)
            } else {
                exec_data.execution.perm_id
            },
        );

        if tracked_context.is_some() {
            self.emit_order_accepted_for_fill_if_needed(
                tracking_order_id,
                venue_order_id,
                parse_execution_ts(&exec_data.execution, ts_init)?,
                ts_init,
            )?;
        }

        if is_bag
            && is_spread
            && let Some(context) = tracked_context.as_ref()
        {
            let client_order_id = context.client_order_id;
            let fill_id = exec_data.execution.execution_id.clone();
            let mut state = self.orders.lock()?;
            if let Some(order) = state.order_mut(tracking_order_id) {
                if order.spread_fill_ids.contains(&fill_id) {
                    log::debug!(
                        "Combo fill {fill_id} already processed for order {client_order_id}, skipping",
                    );
                    return Ok(());
                }

                order.spread_fill_ids.insert(fill_id);
            }
        }

        if !is_bag
            && is_spread
            && let Some(spread_id) = spread_instrument_id
            && let Some(context) = tracked_context.as_ref()
        {
            let client_order_id = context.client_order_id;
            let fill = SpreadFillContext {
                order_id: tracking_order_id,
                venue_order_id,
                client_order_id,
                spread_instrument_id: spread_id,
                commission,
                commission_currency,
                ts_init,
            };

            // The execution carries a leg's quantity and price, so filling the spread order with
            // it would misstate the spread fill
            if let Err(e) = self
                .handle_spread_execution(exec_data, &fill, context)
                .await
            {
                log::error!(
                    "IB leg execution {} of spread order {client_order_id} was not applied, leaving it to position reconciliation: {e:#}",
                    exec_data.execution.execution_id,
                );
            }

            return Ok(());
        }

        let mut fill_report = parse_execution_to_unidentified_fill_report(
            &exec_data.execution,
            &exec_data.contract,
            commission,
            commission_currency,
            instrument_id,
            self.account_id,
            &self.instrument_provider,
            ts_init,
            avg_px,
        )?;

        if let Some(context) = tracked_context {
            let mut fill_report = fill_report.named(context.client_order_id);

            if exec_data.execution.perm_id == 0 && context.perm_id > 0 {
                fill_report.venue_order_id =
                    parse::ib_venue_order_id(tracking_order_id, context.perm_id);
            }

            let quote_currency = self
                .instrument_provider
                .find(&context.instrument_id)
                .with_context(|| {
                    format!(
                        "Instrument {} not found for tracked fill",
                        context.instrument_id
                    )
                })?
                .quote_currency();

            let event = context.filled(&fill_report, quote_currency);
            let mut state = self.orders.lock()?;
            if let Some(order) = state.order_mut(tracking_order_id) {
                if order.filled_trade_ids.contains(&fill_report.trade_id) {
                    return Ok(());
                }
                self.exec_sender
                    .send(ExecutionEvent::Order(OrderEventAny::Filled(event)))?;
                order.filled_trade_ids.insert(fill_report.trade_id);
                order.filled += fill_report.last_qty.as_decimal();
                if let Some(pending) = &mut order.terminal_pending {
                    pending.merge_fills(std::iter::once(fill_report.clone()));
                }
                order.live_fills.push(fill_report);
                self.publish_terminal_locked(&mut state, tracking_order_id, false)?;
            } else {
                self.exec_sender
                    .send(ExecutionEvent::Order(OrderEventAny::Filled(event)))?;
            }
        } else {
            fill_report.set_reference(reference);
            self.emit_untracked_fill(exec_data, fill_report, instrument_id)?;
        }

        Ok(())
    }

    // Loads the instrument of an option exercise, assignment, or lapse fill's contract, which the
    // node never loaded, off the update loop, publishes it so the engine holds it before the fill,
    // then reports the fill. IB sends no commission report for such a fill, so none can come late.
    // Fills of one contract share its load, so they go out in the order they arrived.
    fn spawn_exercise_fill(
        &self,
        exec_data: &ExecutionData,
        reference: Option<OrderReference>,
        ts_init: UnixNanos,
        commission: f64,
        commission_currency: &str,
        venue_ctx: &NoticeVenueContext,
    ) {
        let execution_id = exec_data.execution.execution_id.clone();
        let exec_data = exec_data.clone();
        let commission_currency = commission_currency.to_string();
        let client = Arc::clone(&venue_ctx.client);
        let timeout = Duration::from_secs(venue_ctx.request_timeout_secs);
        let cancellation = venue_ctx.cancellation.child_token();
        let session = self.clone();

        let future = async move {
            let load = async {
                session
                    .instrument_provider
                    .load_reported_contracts(&client, [&exec_data.contract], timeout)
                    .await;
                let instrument_id = session
                    .loaded_instrument_id(&exec_data.contract)
                    .with_context(|| {
                        format!(
                            "IB contract ID {} of execution {} could not be loaded",
                            exec_data.contract.contract_id, exec_data.execution.execution_id
                        )
                    })?;
                let mut fill_report = parse_execution_to_unidentified_fill_report(
                    &exec_data.execution,
                    &exec_data.contract,
                    commission,
                    &commission_currency,
                    instrument_id,
                    session.account_id,
                    &session.instrument_provider,
                    ts_init,
                    None,
                )?;
                fill_report.set_reference(reference);
                session.emit_untracked_fill(&exec_data, fill_report, instrument_id)
            };

            tokio::select! {
                result = load => {
                    if let Err(e) = result {
                        log::warn!("Dropping IB fill of an unloaded contract: {e:#}");
                    }
                }
                () = cancellation.cancelled() => {}
            }
        };

        if let Err(e) = venue_ctx.tasks.spawn(future) {
            log::warn!(
                "Dropping IB execution {execution_id} of an unloaded contract, shutdown began: {e}"
            );
        }
    }

    // Returns the instrument of `contract` when the provider holds it
    pub(super) fn loaded_instrument_id(&self, contract: &Contract) -> Option<InstrumentId> {
        self.resolve_contract_instrument_id(contract, ContractSource::Execution)
            .ok()
            .filter(|instrument_id| self.instrument_provider.find(instrument_id).is_some())
    }

    // Applies a late commission report to the held fill of its execution, returning whether one
    // was held. The currency is checked even when the fill is out, as the fee is then lost
    pub(super) fn apply_late_commission(
        &self,
        report: &CommissionAndFeesReport,
    ) -> anyhow::Result<bool> {
        let currency = report.currency.parse::<Currency>().with_context(|| {
            format!(
                "IB commissionReport for execution {} names unknown currency '{}'",
                report.execution_id, report.currency
            )
        })?;

        let mut state = self.orders.lock()?;
        if state.amend_held_fill_commission(
            &report.execution_id,
            report.commission_and_fees,
            &report.currency,
        ) {
            return Ok(true);
        }
        let trade_id = TradeId::new(&report.execution_id);
        for order in state.active_orders.values_mut() {
            if order.filled_trade_ids.contains(&trade_id) {
                continue;
            }

            if let Some(fill) = order.terminal_pending.as_mut().and_then(|pending| {
                pending
                    .fills
                    .iter_mut()
                    .find(|fill| fill.trade_id == trade_id)
            }) {
                fill.commission = parse::commission_money(
                    report.commission_and_fees,
                    currency,
                    &report.execution_id,
                );
                return Ok(true);
            }
        }
        Ok(false)
    }

    // Reports the fill of an option exercise, assignment, or lapse, or of an untracked order when
    // there is no venue access to resolve its order, as it is
    fn emit_untracked_fill(
        &self,
        exec_data: &ExecutionData,
        fill_report: Unidentified<FillReport>,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        if parse::is_option_exercise_execution(&exec_data.execution) {
            log::info!(
                "IB option {:?} execution {} for {}: {} {} at {}",
                exec_data.execution.option_exercise_type,
                exec_data.execution.execution_id,
                instrument_id,
                exec_data.execution.side.as_str(),
                exec_data.execution.shares,
                exec_data.execution.price,
            );
        }

        let (_, fills) = self.order_references.identify(
            Some(&*self.orders.lock()?),
            Vec::new(),
            vec![fill_report],
        );

        for fill_report in fills {
            self.exec_sender
                .send(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
                    fill_report,
                ))))?;
        }
        Ok(())
    }

    pub(in crate::execution) fn resolve_contract_instrument_id(
        &self,
        contract: &Contract,
        source: ContractSource,
    ) -> anyhow::Result<InstrumentId> {
        self.instrument_provider
            .resolve_instrument_id_for_contract(contract, source)
            .context("Failed to resolve IBKR contract to instrument ID")
    }
}
