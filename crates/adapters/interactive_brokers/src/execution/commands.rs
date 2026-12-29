// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Interactive Brokers execution command handling.

use std::ops::Range;

use ibapi::orders::OrderType as IbApiOrderType;
use nautilus_model::events::OrderDeniedReason;

use super::{
    core::*,
    transform::{clear_full_display_size, convert_f64, convert_price, quote_quantity_denial},
    unconfirmed_orders::{CleanupMiss, CleanupMissCause, Event as UnconfirmedEvent, OrderFacts},
};

/// An order prepared for IB and tracked, with the submit lock held until it is sent.
pub(super) struct PreparedOrder<'a> {
    pub(super) ib_order_id: i32,
    pub(super) contract: ibapi::contracts::Contract,
    pub(super) ib_order: ibapi::orders::Order,
    pub(super) _submit_guard: tokio::sync::MutexGuard<'a, ()>,
}

/// An order list prepared for IB and tracked, in list order, with the submit lock held until
/// it is sent.
pub(super) struct PreparedOrderList<'a> {
    pub(super) ib_order_ids: AHashMap<ClientOrderId, i32>,
    pub(super) orders: Vec<(ibapi::contracts::Contract, ibapi::orders::Order)>,
    pub(super) _submit_guard: tokio::sync::MutexGuard<'a, ()>,
}

impl ExecutionSession {
    pub(super) async fn handle_submit_order_async(
        &self,
        cmd: &SubmitOrder,
        client: &Arc<Client>,
        next_order_id: &Arc<Mutex<i32>>,
        order_submit_lock: &Arc<tokio::sync::Mutex<()>>,
        request_timeout_secs: u64,
    ) -> anyhow::Result<()> {
        let price_magnifier = self.instrument_provider.ensure_price_magnifier_async(
            client,
            cmd.instrument_id,
            Duration::from_secs(request_timeout_secs),
        );
        let reserve_order_id = || {
            InteractiveBrokersExecutionClient::reserve_order_ids(next_order_id, client, 1)
                .map(|ids| ids.start)
        };
        let Some(prepared) = self
            .prepare_submit_order(cmd, price_magnifier, reserve_order_id, order_submit_lock)
            .await?
        else {
            return Ok(());
        };
        let ib_order_id = prepared.ib_order_id;

        let ts_event = self.clock.get_time_ns();

        let event = OrderSubmitted::new(
            cmd.order_init.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.order_init.client_order_id,
            self.account_id,
            UUID4::new(),
            ts_event,
            ts_event,
            Some(cmd.command_id),
        );

        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Submitted(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order submitted event: {e}"))?;

        if prepared.ib_order.what_if {
            return self
                .analyze_whatif_order(
                    prepared,
                    client,
                    ts_event,
                    request_timeout_secs,
                    cmd.command_id,
                )
                .await;
        }

        if let Err(e) = client
            .submit_order(ib_order_id, &prepared.contract, &prepared.ib_order)
            .await
        {
            return self.handle_order_submit_failure(
                &e,
                "Failed to submit order",
                ib_order_id,
                ts_event,
                cmd.command_id,
            );
        }

        log::debug!(
            "Submitted order {} as IB order ID {}",
            cmd.order_init.client_order_id,
            ib_order_id
        );

        Ok(())
    }

    /// Rejects a what-if order with IB's analysis: the order state with the margins, commission,
    /// and warning text as JSON, or IB's reason when it refuses the order.
    ///
    /// The analysis is sent under the reserved order ID, so the submit lock is held until IB
    /// answers.
    async fn analyze_whatif_order(
        &self,
        prepared: PreparedOrder<'_>,
        client: &Arc<Client>,
        ts_event: UnixNanos,
        request_timeout_secs: u64,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        let ib_order_id = prepared.ib_order_id;
        self.orders.lock()?.what_if_order_ids.add(ib_order_id);

        let analysis = tokio::time::timeout(
            Duration::from_secs(request_timeout_secs),
            client.analyze_order(ib_order_id, &prepared.contract, &prepared.ib_order),
        )
        .await;
        drop(prepared);

        let reason = match analysis {
            Ok(Ok(state)) => {
                log::debug!(
                    "What-if analysis completed for IB order {ib_order_id}: margin change={:?}, commission={:?}",
                    state
                        .initial_margin_after
                        .zip(state.initial_margin_before)
                        .map(|(after, before)| after - before),
                    state.commission_and_fees
                );
                serde_json::to_string(&state)
                    .unwrap_or_else(|_| format!("whatIf analysis for order {ib_order_id}"))
            }
            Ok(Err(ibapi::Error::Notice(notice))) => notice.message,
            Ok(Err(e)) => format!("What-if analysis failed: {e}"),
            Err(_) => {
                format!("What-if analysis got no answer within {request_timeout_secs}s")
            }
        };

        let context = InteractiveBrokersExecutionClient::get_tracked_order_context(
            ib_order_id,
            &self.orders,
        )?
        .with_context(|| format!("Tracked order context not found for {ib_order_id}"))?;
        InteractiveBrokersExecutionClient::remove_order_tracking(
            ib_order_id,
            context.client_order_id,
            &self.orders,
        )?;

        let event = context.rejected(
            self.account_id,
            Ustr::from(&reason),
            ts_event,
            self.clock.get_time_ns(),
            Some(command_id),
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Rejected(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order rejected event: {e}"))
    }

    /// Prepares an order for IB once `price_magnifier` resolves and tracks it, holding the
    /// submit lock for the caller to send it.
    ///
    /// Returns `None` when a cancel took the order while it awaited submission, so nothing
    /// reaches IB, and denies an order it cannot prepare unless a cancel took it.
    pub(super) async fn prepare_submit_order<'a>(
        &self,
        cmd: &SubmitOrder,
        price_magnifier: impl Future<Output = anyhow::Result<i32>>,
        reserve_order_id: impl FnOnce() -> anyhow::Result<i32>,
        order_submit_lock: &'a Arc<tokio::sync::Mutex<()>>,
    ) -> anyhow::Result<Option<PreparedOrder<'a>>> {
        if cmd.order_init.post_only {
            let reason = OrderDeniedReason::unsupported_post_only_with_detail(
                "`post_only` not supported by Interactive Brokers",
            )
            .to_string();

            return self.deny_awaiting_order(cmd, &reason);
        }

        if cmd.order_init.quote_quantity
            && let Some(reason) = quote_quantity_denial(
                cmd.instrument_id,
                cmd.order_init.order_side,
                cmd.order_init.order_type,
                &self.instrument_provider,
            )
        {
            return self.deny_awaiting_order(cmd, &reason.to_string());
        }

        if let Some(reason) = InteractiveBrokersExecutionClient::unsupported_trailing_offset_reason(
            cmd.order_init.order_type,
            cmd.order_init.trailing_offset_type,
        ) {
            return self.deny_awaiting_order(cmd, &reason);
        }

        // Every price sent and reported for the order is converted by the price magnifier, so an
        // order whose magnifier is unknown is denied rather than priced at the wrong scale
        if let Err(e) = price_magnifier.await {
            return self.deny_unpreparable_order(cmd, &e);
        }

        // An order that cannot be prepared for IB never leaves the client, so it is denied
        // like an unpreparable order list rather than left INITIALIZED with only a log line
        let contract = match InteractiveBrokersExecutionClient::resolve_contract_for_instrument(
            cmd.instrument_id,
            &self.instrument_provider,
        )
        .and_then(|contract| {
            InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
                contract,
                cmd.params.as_ref(),
            )
        }) {
            Ok(contract) => contract,
            Err(e) => {
                return self.deny_unpreparable_order(cmd, &e);
            }
        };

        let order_any = OrderAny::try_from(cmd.order_init.clone())
            .context("Failed to construct order from `OrderInitialized`")?;
        let order_ref = cmd.order_init.client_order_id.to_string();
        let submit_guard = order_submit_lock.lock().await;
        let ib_order_id = match reserve_order_id() {
            Ok(order_id) => order_id,
            Err(e) => return self.deny_unpreparable_order(cmd, &e),
        };
        let mut ib_order = match nautilus_order_to_ib_order(
            &order_any,
            &self.instrument_provider,
            ib_order_id,
            &order_ref,
        )
        .context("Failed to transform order")
        {
            Ok(ib_order) => ib_order,
            Err(e) => return self.deny_unpreparable_order(cmd, &e),
        };
        InteractiveBrokersExecutionClient::assign_ib_account(&mut ib_order, self.ib_account);

        let mut tracked = TrackedOrder::new(
            cmd.order_init.client_order_id,
            cmd.order_init.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.order_init.order_side,
            cmd.order_init.order_type,
        );
        // The first openOrder repeats these values, so it must not read as an update
        tracked.last_update = Some((
            order_any.quantity(),
            order_any.price(),
            order_any.trigger_price(),
        ));

        if !InteractiveBrokersExecutionClient::track_awaiting_submission(
            ib_order_id,
            tracked,
            &self.orders,
        )? {
            log::debug!(
                "Order {} was canceled before submission; not sending it to IB",
                cmd.order_init.client_order_id
            );
            return Ok(None);
        }

        Ok(Some(PreparedOrder {
            ib_order_id,
            contract,
            ib_order,
            _submit_guard: submit_guard,
        }))
    }

    // Modifies from IB's current copy of the open order so attributes Nautilus orders cannot
    // carry (goodAfterTime, OCA group, outsideRth, conditions) survive, including for orders
    // restored from a previous session.
    pub(super) async fn handle_modify_order_async(
        &self,
        cmd: &ModifyOrder,
        display_size: Option<i32>,
        client: &Arc<Client>,
        request_timeout_secs: u64,
        fetch_all_open_orders: bool,
    ) -> anyhow::Result<()> {
        ensure_order_listing_link(client)?;

        self.instrument_provider
            .ensure_price_magnifier_async(
                client,
                cmd.instrument_id,
                Duration::from_secs(request_timeout_secs),
            )
            .await?;

        let target_ib_order_id = self
            .target_ib_order_id_for_modify(cmd, client, request_timeout_secs, fetch_all_open_orders)
            .await?;

        self.handle_modify_open_order_async(
            cmd,
            display_size,
            client,
            target_ib_order_id,
            request_timeout_secs,
            fetch_all_open_orders,
        )
        .await
    }

    async fn target_ib_order_id_for_modify(
        &self,
        cmd: &ModifyOrder,
        client: &Arc<Client>,
        request_timeout_secs: u64,
        fetch_all_open_orders: bool,
    ) -> anyhow::Result<Option<i32>> {
        if let Some(venue_order_id) = &cmd.venue_order_id {
            let order_selector = IbOrderSelector::from_venue_order_id(venue_order_id)?;
            let order_id = InteractiveBrokersExecutionClient::resolve_ib_order_id(
                client,
                order_selector,
                self.ib_account,
                request_timeout_secs,
                fetch_all_open_orders,
            )
            .await?;
            return Ok(Some(order_id));
        }

        Ok(self
            .orders
            .lock()?
            .order_id_map
            .get(&cmd.client_order_id)
            .copied())
    }

    async fn handle_modify_open_order_async(
        &self,
        cmd: &ModifyOrder,
        display_size: Option<i32>,
        client: &Arc<Client>,
        target_ib_order_id: Option<i32>,
        request_timeout_secs: u64,
        fetch_all_open_orders: bool,
    ) -> anyhow::Result<()> {
        let timeout_dur = Duration::from_secs(request_timeout_secs);
        let subscription = tokio::time::timeout(
            timeout_dur,
            request_open_orders(client, fetch_all_open_orders),
        )
        .await
        .context("Timeout requesting open orders for modify")??;
        let open_orders = collect_order_data(subscription, timeout_dur)
            .await
            .context("Failed to read open orders for modify")?;

        for data in open_orders {
            // Raw order IDs and references repeat across API clients and accounts, and
            // IB lets only the placing client modify an order
            if !InteractiveBrokersExecutionClient::is_active_open_order(&data.order)
                || !InteractiveBrokersExecutionClient::is_own_open_order(
                    &data.order,
                    client.client_id(),
                    self.ib_account,
                )
            {
                continue;
            }

            let matches_order_id =
                target_ib_order_id.is_some_and(|order_id| data.order.order_id == order_id);
            let matches_order_ref = parse::order_reference(&data.order.order_ref)
                .is_some_and(|reference| reference.names(cmd.client_order_id));

            if !matches_order_id && !matches_order_ref {
                continue;
            }

            // TWS refuses any change to a cash-quantity order (10241)
            anyhow::ensure!(
                data.order.cash_qty.is_none_or(|qty| qty == 0.0),
                "IB does not support modifying a cash-quantity order; cancel it and submit a new one"
            );
            InteractiveBrokersExecutionClient::ensure_modify_quantity_above_filled(
                cmd,
                data.order.filled_quantity,
            )?;

            let ib_order_id = data.order.order_id;
            let contract = data.contract;
            let contract = InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
                contract,
                cmd.params.as_ref(),
            )?;
            let mut ib_order = data.order;

            InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
                cmd,
                display_size,
                &mut ib_order,
                &self.instrument_provider,
            )?;

            InteractiveBrokersExecutionClient::mark_pending_modify(
                cmd,
                ib_order_id,
                &self.orders,
                &ib_order,
            )?;

            if let Err(e) = client.submit_order(ib_order_id, &contract, &ib_order).await {
                if e.is_unsent() {
                    InteractiveBrokersExecutionClient::clear_pending_modify(
                        ib_order_id,
                        &self.orders,
                    );
                    return Err(e).context("IB rejected the modified open order before sending it");
                }

                log::warn!(
                    "Modify outcome is unknown after attempting to send open order {} to IB: {e}",
                    cmd.client_order_id
                );
                return Ok(());
            }

            log::debug!(
                "Modified open order {} (IB order ID: {}) after cache miss",
                cmd.client_order_id,
                ib_order_id
            );

            return Ok(());
        }

        anyhow::bail!(
            "Order not found for modify in IB open orders: client_order_id={}, venue_order_id={:?}",
            cmd.client_order_id,
            cmd.venue_order_id,
        )
    }

    pub(super) async fn handle_submit_order_list_async(
        &self,
        cmd: &SubmitOrderList,
        orders: &[OrderAny],
        client: &Arc<Client>,
        next_order_id: &Arc<Mutex<i32>>,
        order_submit_lock: &Arc<tokio::sync::Mutex<()>>,
        request_timeout_secs: u64,
    ) -> anyhow::Result<()> {
        let strategy_id = cmd.strategy_id;
        let mut instrument_ids: Vec<_> = orders.iter().map(OrderAny::instrument_id).collect();
        instrument_ids.sort_unstable();
        instrument_ids.dedup();

        let price_magnifiers = async {
            for instrument_id in instrument_ids {
                self.instrument_provider
                    .ensure_price_magnifier_async(
                        client,
                        instrument_id,
                        Duration::from_secs(request_timeout_secs),
                    )
                    .await?;
            }

            Ok(())
        };
        let reserve_order_ids = || {
            InteractiveBrokersExecutionClient::reserve_order_ids(
                next_order_id,
                client,
                orders.len(),
            )
        };
        let Some(prepared) = self
            .prepare_submit_order_list(
                cmd,
                orders,
                price_magnifiers,
                reserve_order_ids,
                order_submit_lock,
            )
            .await?
        else {
            return Ok(());
        };
        // Every order is submitted before the first send, as an order that reaches IB can be
        // acknowledged on the update stream before `submit_orders` returns
        for order in orders {
            let ts_event = self.clock.get_time_ns();

            let event = OrderSubmitted::new(
                order.trader_id(),
                strategy_id,
                order.instrument_id(),
                order.client_order_id(),
                self.account_id,
                UUID4::new(),
                ts_event,
                ts_event,
                Some(cmd.command_id),
            );

            self.exec_sender
                .send(ExecutionEvent::Order(OrderEventAny::Submitted(event)))
                .map_err(|e| anyhow::anyhow!("Failed to send order submitted event: {e}"))?;
        }

        if !is_linked_order_list(orders) {
            return self
                .send_unlinked_order_list(orders, &prepared, client, strategy_id, cmd.command_id)
                .await;
        }

        let PreparedOrderList {
            ib_order_ids,
            orders: prepared_orders,
            _submit_guard: submit_guard,
        } = prepared;
        let Err(failure) = client
            .submit_orders(
                prepared_orders
                    .iter()
                    .map(|(contract, order)| (order.order_id, contract, order)),
            )
            .await
        else {
            log::debug!("Submitted order list {} to IB", cmd.order_list.id);
            return Ok(());
        };

        let result = self.handle_linked_order_list_failure(
            &failure,
            orders,
            &ib_order_ids,
            strategy_id,
            cmd.command_id,
        );
        drop(submit_guard);

        if let ibapi::Error::OrdersPartiallySent { sent, .. } = &failure {
            self.cancel_failed_linked_orders(
                client,
                sent,
                &ib_order_ids,
                Duration::from_secs(request_timeout_secs),
                cmd.command_id,
            )
            .await;
        }
        result
    }

    pub(super) fn handle_linked_order_list_failure(
        &self,
        failure: &ibapi::Error,
        orders: &[OrderAny],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
        strategy_id: StrategyId,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        if let ibapi::Error::OrdersPartiallySent {
            not_sent, source, ..
        } = failure
        {
            let unsent: Vec<_> = orders
                .iter()
                .filter(|order| not_sent.contains(&ib_order_ids[&order.client_order_id()]))
                .cloned()
                .collect();
            let reason = coded_denial_reason(
                REJECTION_ORDER_LIST_SIBLING_SUBMIT_FAILED,
                &format!("Linked order submission stopped: {source}"),
            );
            self.reject_unsent_order_list(&unsent, ib_order_ids, &reason, strategy_id, command_id)?;
            anyhow::bail!(
                "Failed to submit order from list; outcome is unknown after possible transmission: {source}"
            );
        }

        if !failure.is_unsent() {
            anyhow::bail!(
                "Failed to submit order from list; outcome is unknown after possible transmission: {failure}"
            );
        }

        if let ibapi::Error::OrderIdInRequestRange { order_id } = *failure
            && let Some(failed) = orders
                .iter()
                .find(|order| ib_order_ids.get(&order.client_order_id()) == Some(&order_id))
        {
            let siblings: Vec<_> = orders
                .iter()
                .filter(|order| order.client_order_id() != failed.client_order_id())
                .cloned()
                .collect();
            let reason = coded_denial_reason(
                REJECTION_ORDER_LIST_SIBLING_SUBMIT_FAILED,
                &format!(
                    "Submission stopped at {}: {failure}",
                    failed.client_order_id()
                ),
            );
            self.reject_unsent_order_list(
                &siblings,
                ib_order_ids,
                &reason,
                strategy_id,
                command_id,
            )?;
            return self.handle_order_submit_failure(
                failure,
                "Failed to submit order from list",
                order_id,
                self.clock.get_time_ns(),
                command_id,
            );
        }

        let reason = coded_denial_reason(
            REJECTION_ORDER_LIST_SIBLING_SUBMIT_FAILED,
            &format!("Linked order list was not sent: {failure}"),
        );
        self.reject_unsent_order_list(orders, ib_order_ids, &reason, strategy_id, command_id)?;
        anyhow::bail!(reason);
    }

    pub(super) async fn cancel_failed_linked_orders(
        &self,
        client: &Client,
        sent: &[i32],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
        timeout: Duration,
        command_id: UUID4,
    ) {
        // The cancels answer the list's submit, so the events that confirm them name it
        match self.orders.lock() {
            Ok(mut state) => {
                for order_id in sent {
                    if let Some(order) = state.active_orders.get_mut(order_id).filter(|order| {
                        ib_order_ids.get(&order.client_order_id) == Some(order_id)
                            && !order.pending_cancel
                    }) {
                        order.pending_cancel_command_id = Some(command_id);
                    }
                }
            }
            Err(e) => log::error!("Cannot record the command of the cleanup cancels: {e}"),
        }

        let failed = self
            .send_cleanup_cancels(client, sent, ib_order_ids, timeout, |_| true)
            .await;

        if !failed.is_empty() {
            self.check_uncancelled_linked_orders(&failed, ib_order_ids);
        }
    }

    /// Cancels each order of `sent`, last first, and returns those whose cancel did not go out.
    /// `permit` is asked as each cancel is about to be written. Once it refuses one, no later cancel
    /// goes out.
    pub(super) async fn send_cleanup_cancels(
        &self,
        client: &Client,
        sent: &[i32],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
        timeout: Duration,
        mut permit: impl FnMut(&OrderTrackerState) -> bool,
    ) -> Vec<(i32, CleanupMissCause)> {
        let deadline = tokio::time::Instant::now() + timeout;
        let reversed: Vec<i32> = sent.iter().rev().copied().collect();
        let mut failed = Vec::new();

        for (index, &order_id) in reversed.iter().enumerate() {
            let result = tokio::time::timeout_at(deadline, async {
                loop {
                    client.wait_connected().await?;
                    let client_order_id = {
                        let mut state = self.orders.lock()?;
                        if state.order_notice_route_ambiguous(order_id) {
                            return Ok(true);
                        }

                        let cancellable = state.active_orders.get(&order_id).is_some_and(|order| {
                            ib_order_ids.get(&order.client_order_id) == Some(&order_id)
                                && !order.pending_cancel
                                && !order.pending_cleanup_cancel
                        });

                        if !cancellable {
                            return Ok(true);
                        }

                        if !permit(&state) {
                            return Ok(false);
                        }
                        let order = state
                            .active_orders
                            .get_mut(&order_id)
                            .expect("tracked order");
                        order.pending_cleanup_cancel = true;
                        order.open_request(OrderRequest::Cancel);
                        order.client_order_id
                    };

                    let result = client.cancel_order(order_id).await;
                    if result.as_ref().is_err_and(|e| e.is_unsent())
                        && let Some(order) = self.orders.lock()?.active_orders.get_mut(&order_id)
                        && order.client_order_id == client_order_id
                    {
                        order.pending_cleanup_cancel = false;
                        order.close_unsent_request(OrderRequest::Cancel);
                    }

                    if matches!(result, Err(ibapi::Error::Reconnecting)) {
                        continue;
                    }
                    return result.map(|_| true).map_err(anyhow::Error::from);
                }
            })
            .await;

            match result {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => break,
                // The order can still be held at IB, so the unconfirmed orders cancel it later
                Ok(Err(e)) => {
                    log::warn!("Failed to send cleanup cancel for IB order ID {order_id}: {e}");
                    failed.push((order_id, CleanupMissCause::SendFailed));
                }
                Err(_) => {
                    failed.extend(
                        reversed[index..]
                            .iter()
                            .map(|&order_id| (order_id, CleanupMissCause::TimedOut)),
                    );
                    break;
                }
            }
        }
        failed
    }

    // Hands each order of `missed` still tracked under its ID, whose cleanup cancel missed its
    // deadline or failed to send, to the unconfirmed orders with the cause: it can be working or
    // held at IB while its linked orders were rejected unsent, and their task cancels it once IB's
    // order lists can be read
    pub(super) fn check_uncancelled_linked_orders(
        &self,
        missed: &[(i32, CleanupMissCause)],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
    ) {
        let mut state = match self.orders.lock() {
            Ok(state) => state,
            Err(e) => {
                log::error!("Cannot track the linked IB orders {missed:?} left uncancelled: {e}");
                return;
            }
        };
        let uncancelled: Vec<_> = missed
            .iter()
            .filter_map(|&(order_id, cause)| {
                state
                    .active_orders
                    .get(&order_id)
                    .filter(|order| ib_order_ids.get(&order.client_order_id) == Some(&order_id))
                    .map(|order| CleanupMiss {
                        order_id,
                        client_order_id: order.client_order_id,
                        facts: OrderFacts::from(order),
                        cause,
                    })
            })
            .collect();
        let actions = state.unconfirmed.step(
            UnconfirmedEvent::LinkedCleanupMissed(uncancelled),
            tokio::time::Instant::now(),
        );
        self.perform_unconfirmed_actions(&mut state, actions, self.clock.get_time_ns());
        drop(state);
        self.orders.unconfirmed_wake.notify_one();
    }

    /// Sends the orders of a prepared list that is not a parent with its children one by one, in
    /// list order, each transmitted on its own.
    ///
    /// When a send fails, the orders before it stay working and the orders after it are rejected
    /// unsent.
    async fn send_unlinked_order_list(
        &self,
        orders: &[OrderAny],
        prepared: &PreparedOrderList<'_>,
        client: &Arc<Client>,
        strategy_id: StrategyId,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        for (index, (order, (contract, ib_order))) in
            orders.iter().zip(&prepared.orders).enumerate()
        {
            let ib_order_id = prepared.ib_order_ids[&order.client_order_id()];
            let ts_event = self.clock.get_time_ns();
            let Err(e) = client.submit_order(ib_order_id, contract, ib_order).await else {
                continue;
            };

            let reason = coded_denial_reason(
                REJECTION_ORDER_LIST_SIBLING_SUBMIT_FAILED,
                &format!("Submission stopped at {}: {e}", order.client_order_id()),
            );

            if let Err(reject_error) = self.reject_unsent_order_list(
                &orders[index + 1..],
                &prepared.ib_order_ids,
                &reason,
                strategy_id,
                command_id,
            ) {
                log::error!(
                    "Failed to reject unsent order-list orders after order {} failed: {reject_error}",
                    order.client_order_id()
                );
            }

            return self.handle_order_submit_failure(
                &e,
                "Failed to submit order from list",
                ib_order_id,
                ts_event,
                command_id,
            );
        }

        Ok(())
    }

    /// Prepares every order of a list for IB once `price_magnifiers` resolves and tracks them
    /// all, holding the submit lock for the caller to send them.
    ///
    /// Returns `None` when a cancel took any order of the list while it awaited submission, so
    /// nothing reaches IB and the other orders are denied, and denies a list it cannot prepare.
    pub(super) async fn prepare_submit_order_list<'a>(
        &self,
        cmd: &SubmitOrderList,
        orders: &[OrderAny],
        price_magnifiers: impl Future<Output = anyhow::Result<()>>,
        reserve_order_ids: impl FnOnce() -> anyhow::Result<Range<i32>>,
        order_submit_lock: &'a Arc<tokio::sync::Mutex<()>>,
    ) -> anyhow::Result<Option<PreparedOrderList<'a>>> {
        let strategy_id = cmd.strategy_id;
        anyhow::ensure!(!orders.is_empty(), "Cannot submit an empty order list");

        if let Err(e) = price_magnifiers.await {
            let reason = coded_denial_reason(DENIAL_ORDER_LIST_INVALID, &format!("{e:#}"));
            self.deny_awaiting_order_list(orders, &reason, strategy_id, cmd.command_id)?;
            return Err(e);
        }

        let submit_guard = order_submit_lock.lock().await;
        // Every order is prepared before the first reaches IB, so a list that cannot be
        // prepared leaves nothing parked at the venue and is denied as a whole
        let prepared = reserve_order_ids().and_then(|ids| {
            let ib_order_ids = orders
                .iter()
                .map(OrderAny::client_order_id)
                .zip(ids)
                .collect();
            let prepared = self.prepare_order_list(cmd, orders, &ib_order_ids)?;
            Ok((ib_order_ids, prepared))
        });
        let (ib_order_ids, prepared) = match prepared {
            Ok(prepared) => prepared,
            Err(e) => {
                let reason = preparation_denial_reason(DENIAL_ORDER_LIST_INVALID, &e);
                self.deny_awaiting_order_list(orders, &reason, strategy_id, cmd.command_id)?;
                return Err(e);
            }
        };

        // A list is sent whole or not at all, so a cancel of any of its orders before the list
        // is tracked stops all of it
        let tracked = orders
            .iter()
            .map(|order| {
                let mut tracked = TrackedOrder::new(
                    order.client_order_id(),
                    order.trader_id(),
                    strategy_id,
                    order.instrument_id(),
                    order.order_side(),
                    order.order_type(),
                );
                tracked.last_update =
                    Some((order.quantity(), order.price(), order.trigger_price()));
                (ib_order_ids[&order.client_order_id()], tracked)
            })
            .collect();
        let canceled =
            InteractiveBrokersExecutionClient::track_awaiting_order_list(tracked, &self.orders)?;

        if !canceled.is_empty() {
            let canceled_ids = canceled
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let reason = coded_denial_reason(
                DENIAL_ORDER_LIST_INVALID,
                &format!("order list not submitted: {canceled_ids} canceled before submission"),
            );
            let remaining: Vec<_> = orders
                .iter()
                .filter(|order| !canceled.contains(&order.client_order_id()))
                .cloned()
                .collect();
            self.deny_unsubmitted_order_list(&remaining, &reason, strategy_id, cmd.command_id)?;
            log::debug!("{reason}; not sending it to IB");
            return Ok(None);
        }

        if is_linked_order_list(orders)
            && let [entry, children @ ..] = orders
        {
            let entry_id = ib_order_ids[&entry.client_order_id()];
            self.orders.lock()?.list_entries.extend(
                children
                    .iter()
                    .map(|child| (ib_order_ids[&child.client_order_id()], entry_id)),
            );
        }

        Ok(Some(PreparedOrderList {
            ib_order_ids,
            orders: prepared,
            _submit_guard: submit_guard,
        }))
    }

    pub(super) fn prepare_order_list(
        &self,
        cmd: &SubmitOrderList,
        orders: &[OrderAny],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
    ) -> anyhow::Result<Vec<(ibapi::contracts::Contract, ibapi::orders::Order)>> {
        let mut prepared = Vec::with_capacity(orders.len());

        for order in orders {
            let ib_order_id = ib_order_ids[&order.client_order_id()];

            let order_contract =
                InteractiveBrokersExecutionClient::resolve_contract_for_instrument(
                    order.instrument_id(),
                    &self.instrument_provider,
                )?;
            let order_contract =
                InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
                    order_contract,
                    cmd.params.as_ref(),
                )?;

            let order_ref = order.client_order_id().to_string();
            let mut ib_order = nautilus_order_to_ib_order(
                order,
                &self.instrument_provider,
                ib_order_id,
                &order_ref,
            )
            .context("Failed to transform order")?;
            InteractiveBrokersExecutionClient::assign_ib_account(&mut ib_order, self.ib_account);
            anyhow::ensure!(
                !ib_order.what_if,
                "What-if analysis is not supported for order lists; submit order {} alone",
                order.client_order_id()
            );

            if let Some(parent_order_id) = order.parent_order_id() {
                let parent_ib_order_id = match ib_order_ids.get(&parent_order_id) {
                    Some(parent_ib_order_id) => *parent_ib_order_id,
                    None => *self
                        .orders
                        .lock()?
                        .order_id_map
                        .get(&parent_order_id)
                        .with_context(|| {
                            format!(
                                "Parent order ID {parent_order_id} not found for order {}",
                                order.client_order_id()
                            )
                        })?,
                };

                ib_order.parent_id = parent_ib_order_id;
            }

            prepared.push((order_contract, ib_order));
        }

        // IB holds an order sent with `transmit` false until a later order of its chain
        // transmits, so only the last order of a linked list goes out transmitting
        if is_linked_order_list(orders) {
            let last = prepared.len() - 1;
            for (index, (_, ib_order)) in prepared.iter_mut().enumerate() {
                ib_order.transmit = index == last;
            }
        }

        Ok(prepared)
    }

    /// Denies an order awaiting submission, unless a cancel already took it.
    ///
    /// Returns the denial as an error so the submit path stops, or `None` when a cancel took
    /// the order.
    pub(super) fn deny_awaiting_order<T>(
        &self,
        cmd: &SubmitOrder,
        reason: &str,
    ) -> anyhow::Result<Option<T>> {
        let client_order_id = cmd.order_init.client_order_id;

        if self
            .orders
            .lock()?
            .take_awaiting_submission(client_order_id)
            .is_none()
        {
            log::debug!(
                "Order {client_order_id} was canceled before submission; not denying it: {reason}"
            );
            return Ok(None);
        }

        InteractiveBrokersExecutionClient::send_order_denied_to(
            cmd.order_init.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            client_order_id,
            reason,
            &self.exec_sender,
            self.clock.get_time_ns(),
            Some(cmd.command_id),
        )?;
        anyhow::bail!("{reason}")
    }

    /// Denies a single order the client cannot resolve or transform for IB, unless a cancel
    /// already took it.
    pub(super) fn deny_unpreparable_order<T>(
        &self,
        cmd: &SubmitOrder,
        error: &anyhow::Error,
    ) -> anyhow::Result<Option<T>> {
        let reason = preparation_denial_reason(DENIAL_ORDER_INVALID, error);
        self.deny_awaiting_order(cmd, &reason)
    }

    /// Denies the orders of a list still awaiting submission, skipping any a cancel took.
    pub(super) fn deny_awaiting_order_list(
        &self,
        orders: &[OrderAny],
        reason: &str,
        strategy_id: StrategyId,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        let awaiting: Vec<_> = {
            let mut state = self.orders.lock()?;
            orders
                .iter()
                .filter(|order| {
                    state
                        .take_awaiting_submission(order.client_order_id())
                        .is_some()
                })
                .cloned()
                .collect()
        };

        self.deny_unsubmitted_order_list(&awaiting, reason, strategy_id, command_id)
    }

    pub(super) fn deny_unsubmitted_order_list(
        &self,
        orders: &[OrderAny],
        reason: &str,
        strategy_id: StrategyId,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        for order in orders {
            let ts_event = self.clock.get_time_ns();
            InteractiveBrokersExecutionClient::send_order_denied_to(
                order.trader_id(),
                strategy_id,
                order.instrument_id(),
                order.client_order_id(),
                reason,
                &self.exec_sender,
                ts_event,
                Some(command_id),
            )?;
        }

        Ok(())
    }

    /// Rejects the submitted orders of a list that never reached IB and stops tracking them.
    pub(super) fn reject_unsent_order_list(
        &self,
        orders: &[OrderAny],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
        reason: &str,
        strategy_id: StrategyId,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        for order in orders {
            let client_order_id = order.client_order_id();
            InteractiveBrokersExecutionClient::remove_order_tracking(
                ib_order_ids[&client_order_id],
                client_order_id,
                &self.orders,
            )?;

            let ts_event = self.clock.get_time_ns();
            let event = OrderRejected::new(
                order.trader_id(),
                strategy_id,
                order.instrument_id(),
                client_order_id,
                self.account_id,
                Ustr::from(reason),
                UUID4::new(),
                ts_event,
                ts_event,
                false,
                false,
                Some(command_id),
            );
            self.exec_sender
                .send(ExecutionEvent::Order(OrderEventAny::Rejected(event)))
                .map_err(|e| anyhow::anyhow!("Failed to send order rejected event: {e}"))?;
        }

        Ok(())
    }

    pub(super) fn handle_order_submit_failure(
        &self,
        error: &ibapi::Error,
        failure_prefix: &str,
        ib_order_id: i32,
        ts_event: UnixNanos,
        command_id: UUID4,
    ) -> anyhow::Result<()> {
        match InteractiveBrokersExecutionClient::classify_order_submit_error(error) {
            CommandFailure::Ambiguous(reason) => {
                anyhow::bail!(
                    "{failure_prefix}; outcome is unknown after possible transmission: {reason}"
                );
            }
            CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                let context = InteractiveBrokersExecutionClient::get_tracked_order_context(
                    ib_order_id,
                    &self.orders,
                )?
                .with_context(|| format!("Tracked order context not found for {ib_order_id}"))?;

                InteractiveBrokersExecutionClient::remove_order_tracking(
                    ib_order_id,
                    context.client_order_id,
                    &self.orders,
                )?;

                let reason = format!("{failure_prefix}: {reason}");

                let event = context.rejected(
                    self.account_id,
                    Ustr::from(&reason),
                    ts_event,
                    self.clock.get_time_ns(),
                    Some(command_id),
                );
                self.exec_sender
                    .send(ExecutionEvent::Order(OrderEventAny::Rejected(event)))
                    .map_err(|e| anyhow::anyhow!("Failed to send order rejected event: {e}"))?;
                anyhow::bail!(reason);
            }
        }
    }
}

impl InteractiveBrokersExecutionClient {
    // IB trails by a price amount (`auxPrice`) or a percentage (`trailingPercent`)
    pub(super) fn unsupported_trailing_offset_reason(
        order_type: OrderType,
        trailing_offset_type: Option<TrailingOffsetType>,
    ) -> Option<String> {
        if !matches!(
            order_type,
            OrderType::TrailingStopMarket | OrderType::TrailingStopLimit
        ) {
            return None;
        }

        let trailing_offset_type = trailing_offset_type?;

        if matches!(
            trailing_offset_type,
            TrailingOffsetType::Price | TrailingOffsetType::BasisPoints
        ) {
            return None;
        }

        let detail = format!(
            "`TrailingOffsetType` {trailing_offset_type:?} is not supported (only PRICE and BASIS_POINTS are supported)"
        );
        Some(coded_denial_reason(
            DENIAL_TRAILING_OFFSET_TYPE_UNSUPPORTED,
            &detail,
        ))
    }

    pub(super) fn is_own_open_order(
        order: &ibapi::orders::Order,
        client_id: i32,
        ib_account: Ustr,
    ) -> bool {
        order.client_id == client_id && order.account == ib_account
    }

    pub(super) fn apply_modify_fields_to_ib_order(
        cmd: &ModifyOrder,
        display_size: Option<i32>,
        ib_order: &mut ibapi::orders::Order,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
    ) -> anyhow::Result<()> {
        if let Some(quantity) = cmd.quantity {
            ib_order.total_quantity = quantity.as_f64();
            clear_full_display_size(ib_order);

            // IB's copy loses the display size while the order shows its full quantity. A cash
            // quantity order never has one.
            if display_size.is_some()
                && ib_order.display_size.is_none_or(|size| size == 0)
                && ib_order.cash_qty.is_none_or(|qty| qty == 0.0)
            {
                ib_order.display_size = display_size;
                clear_full_display_size(ib_order);
            }
        }

        let price_magnifier = instrument_provider.get_price_magnifier(&cmd.instrument_id);
        if let Some(price) = cmd.price {
            ib_order.limit_price = Some(convert_price(price, price_magnifier));
        }

        if ib_order.order_type == Some(IbApiOrderType::TrailingStopLimit) {
            if cmd.price.is_some() {
                ib_order.limit_price_offset = None;
            } else if ib_order.limit_price_offset.is_some() {
                ib_order.limit_price = None;
            }
        }

        if let Some(trigger_price) = cmd.trigger_price {
            let converted_trigger_price = convert_price(trigger_price, price_magnifier);

            if matches!(
                ib_order.order_type,
                Some(IbApiOrderType::TrailingStop | IbApiOrderType::TrailingStopLimit)
            ) {
                // IB rejects a trailing stop price change that keeps the trailing amount (10067)
                let trailing_offset = cmd
                    .params
                    .as_ref()
                    .and_then(|params| {
                        params
                            .get_f64(MODIFY_TRAILING_OFFSET_PARAM)
                            .or_else(|| params.get_str(MODIFY_TRAILING_OFFSET_PARAM)?.parse().ok())
                    })
                    .with_context(|| {
                        format!(
                            "IB requires a new trailing offset with a trailing stop trigger; \
                             set params[\"{MODIFY_TRAILING_OFFSET_PARAM}\"] in the order's offset units"
                        )
                    })?;

                // The order keeps its offset type: basis points convert to IB's percent, a price
                // amount to IB's price unit
                if ib_order.trailing_percent.is_some() {
                    ib_order.trailing_percent = Some(trailing_offset / 100.0);
                } else {
                    ib_order.aux_price = Some(convert_f64(trailing_offset, price_magnifier));
                }

                ib_order.trail_stop_price = Some(converted_trigger_price);
            } else {
                ib_order.aux_price = Some(converted_trigger_price);
            }
        }

        Ok(())
    }

    // IB refuses a quantity equal to the filled quantity with 434, and one below it with 355
    // under order ID 0, which reaches the order only when no other modify is pending
    pub(super) fn ensure_modify_quantity_above_filled(
        cmd: &ModifyOrder,
        filled: f64,
    ) -> anyhow::Result<()> {
        if let Some(quantity) = cmd.quantity
            && filled > 0.0
            && quantity <= Quantity::new(filled, quantity.precision)
        {
            anyhow::bail!("IB refuses a quantity of {quantity} at or below the {filled} filled");
        }

        Ok(())
    }

    pub(super) fn mark_pending_modify(
        cmd: &ModifyOrder,
        ib_order_id: i32,
        orders: &OrderTracker,
        ib_order: &ibapi::orders::Order,
    ) -> anyhow::Result<()> {
        let mut state = orders.lock()?;
        let order = state
            .active_orders
            .get_mut(&ib_order_id)
            .ok_or_else(|| anyhow::anyhow!("IB order {ib_order_id} is not tracked for modify"))?;
        anyhow::ensure!(
            order.client_order_id == cmd.client_order_id,
            "IB order {ib_order_id} is tracked as {}, not {}",
            order.client_order_id,
            cmd.client_order_id,
        );
        anyhow::ensure!(
            order.pending_modify.is_none(),
            "IB order {ib_order_id} already has a pending modify",
        );
        // Records only the fields `apply_modify_fields_to_ib_order` writes for this modify. A
        // trailing stop takes its trigger in `trail_stop_price` and its new offset in `aux_price`,
        // unless the offset is a percent; other orders take the trigger in `aux_price`.
        let is_trailing = matches!(
            ib_order.order_type,
            Some(IbApiOrderType::TrailingStop | IbApiOrderType::TrailingStopLimit)
        );
        let trigger_in_aux = !is_trailing || ib_order.trailing_percent.is_none();
        order.instrument_id = cmd.instrument_id;
        order.open_request(OrderRequest::Modify);
        order.modifies_sent += 1;
        order.pending_modify = Some(PendingModifyValues {
            total_quantity: cmd.quantity.map(|_| ib_order.total_quantity),
            limit_price: cmd.price.and(ib_order.limit_price),
            aux_price: cmd
                .trigger_price
                .filter(|_| trigger_in_aux)
                .and(ib_order.aux_price),
            trail_stop_price: cmd
                .trigger_price
                .filter(|_| is_trailing)
                .and(ib_order.trail_stop_price),
            command_id: Some(cmd.command_id),
        });
        state.order_id_map.insert(cmd.client_order_id, ib_order_id);
        state
            .venue_order_id_map
            .insert(ib_order_id, cmd.client_order_id);

        Ok(())
    }

    fn clear_pending_modify(ib_order_id: i32, orders: &OrderTracker) {
        if let Ok(mut state) = orders.lock()
            && let Some(order) = state.active_orders.get_mut(&ib_order_id)
        {
            order.pending_modify = None;
            order.close_unsent_request(OrderRequest::Modify);
        }
    }

    fn assign_ib_account(ib_order: &mut ibapi::orders::Order, ib_account: Ustr) {
        ib_order.account = ib_account.to_string();
        ib_order.clearing_account = ib_account.to_string();
    }
}

fn preparation_denial_reason(code: &str, error: &anyhow::Error) -> String {
    match error.downcast_ref::<OrderDeniedReason>() {
        Some(reason) => reason.to_string(),
        None => coded_denial_reason(code, &format!("{error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::Params;
    use nautilus_model::{
        identifiers::Symbol, instruments::stubs::equity_aapl, orders::builder::OrderTestBuilder,
    };
    use serde_json::json;

    use super::*;
    use crate::{
        config::InteractiveBrokersInstrumentProviderConfig,
        execution::transform::requested_display_size,
    };

    fn modify_trigger_cmd() -> ModifyOrder {
        ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("CLIENT-001")),
            StrategyId::from("S-001"),
            InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ")),
            ClientOrderId::from("O-001"),
            Some(VenueOrderId::from("1")),
            None,
            None,
            Some(Price::from("149.50")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    }

    #[rstest::rstest]
    #[case::below_filled(Some("150"), 199.0, false)]
    #[case::at_filled(Some("199"), 199.0, false)]
    #[case::above_filled(Some("200"), 199.0, true)]
    #[case::unfilled(Some("150"), 0.0, true)]
    #[case::no_quantity(None, 199.0, true)]
    fn test_ensure_modify_quantity_above_filled(
        #[case] quantity: Option<&str>,
        #[case] filled: f64,
        #[case] expected_ok: bool,
    ) {
        let mut cmd = modify_trigger_cmd();
        cmd.quantity = quantity.map(Quantity::from);

        let result =
            InteractiveBrokersExecutionClient::ensure_modify_quantity_above_filled(&cmd, filled);

        assert_eq!(result.is_ok(), expected_ok, "{result:?}");
    }

    fn instrument_provider() -> Arc<InteractiveBrokersInstrumentProvider> {
        Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        )
    }

    #[rstest::rstest]
    #[case::price_offset(None, Some(json!(2.5)), Some(2.5), None)]
    #[case::basis_point_offset(Some(0.25), Some(json!("30")), Some(0.5), Some(0.3))]
    fn modify_trailing_stop_sends_trigger_with_new_offset(
        #[case] trailing_percent: Option<f64>,
        #[case] trailing_offset: Option<serde_json::Value>,
        #[case] expected_aux: Option<f64>,
        #[case] expected_percent: Option<f64>,
    ) {
        let mut ib_order = ibapi::orders::Order {
            order_type: "TRAIL".parse().ok(),
            aux_price: Some(0.5),
            trailing_percent,
            ..Default::default()
        };

        let mut cmd = modify_trigger_cmd();
        cmd.params = trailing_offset
            .map(|offset| Params::new([(MODIFY_TRAILING_OFFSET_PARAM.to_string(), offset)].into()));

        InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
            &cmd,
            None,
            &mut ib_order,
            &instrument_provider(),
        )
        .unwrap();

        assert_eq!(ib_order.aux_price, expected_aux);
        assert_eq!(ib_order.trailing_percent, expected_percent);
        assert_eq!(ib_order.trail_stop_price, Some(149.5));
    }

    #[rstest::rstest]
    #[case::below_quantity(50, None, Some(40))]
    #[case::equal_to_quantity(40, None, ibapi::orders::Order::default().display_size)]
    #[case::above_quantity(30, None, ibapi::orders::Order::default().display_size)]
    #[case::held_size_kept(50, Some(20), Some(40))]
    #[case::requested_size_used(30, Some(20), Some(20))]
    #[case::requested_size_above_quantity(30, Some(35), ibapi::orders::Order::default().display_size)]
    fn modify_quantity_keeps_display_size_only_below_quantity(
        #[case] quantity: u64,
        #[case] requested: Option<i32>,
        #[case] expected: Option<i32>,
    ) {
        let mut ib_order = ibapi::orders::Order {
            order_type: "LMT".parse().ok(),
            total_quantity: 100.0,
            display_size: Some(40),
            ..Default::default()
        };

        let mut cmd = modify_trigger_cmd();
        cmd.quantity = Some(Quantity::from(quantity));
        cmd.trigger_price = None;

        InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
            &cmd,
            requested,
            &mut ib_order,
            &instrument_provider(),
        )
        .unwrap();

        assert_eq!(ib_order.total_quantity, quantity as f64);
        assert_eq!(ib_order.display_size, expected);
    }

    #[rstest::rstest]
    #[case::cash_quantity(Some(20.0), ibapi::orders::Order::default().display_size)]
    #[case::zero_cash_quantity(Some(0.0), Some(5))]
    #[case::no_cash_quantity(None, Some(5))]
    fn modify_quantity_restores_display_size_unless_cash_quantity(
        #[case] cash_qty: Option<f64>,
        #[case] expected: Option<i32>,
    ) {
        let mut ib_order = ibapi::orders::Order {
            order_type: "MKT".parse().ok(),
            cash_qty,
            ..Default::default()
        };

        let mut cmd = modify_trigger_cmd();
        cmd.quantity = Some(Quantity::from(30));
        cmd.trigger_price = None;

        InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
            &cmd,
            Some(5),
            &mut ib_order,
            &instrument_provider(),
        )
        .unwrap();

        assert_eq!(ib_order.cash_qty, cash_qty);
        assert_eq!(ib_order.display_size, expected);
    }

    #[rstest::rstest]
    #[case::display_qty("{}", 40)]
    #[case::display_size_tag(r#"{"displaySize": 45}"#, 45)]
    fn modify_quantity_hides_order_submitted_at_full_display_size(
        #[case] tags_json: &str,
        #[case] expected: i32,
    ) {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::new(
                Symbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .quantity(Quantity::from(40))
            .price(Price::from("150.00"))
            .display_qty(Quantity::from(40))
            .tags(vec![Ustr::from(&format!("IBOrderTags:{tags_json}"))])
            .build();
        let provider = instrument_provider();
        let mut ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "O-001").unwrap();
        assert_eq!(
            ib_order.display_size,
            ibapi::orders::Order::default().display_size
        );

        let mut cmd = modify_trigger_cmd();
        cmd.quantity = Some(Quantity::from(100));
        cmd.trigger_price = None;

        InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
            &cmd,
            requested_display_size(&order, order.quantity()).unwrap(),
            &mut ib_order,
            &provider,
        )
        .unwrap();

        assert_eq!(ib_order.display_size, Some(expected));
    }

    #[rstest::rstest]
    fn modify_trailing_stop_without_offset_fails_before_sending() {
        let original = ibapi::orders::Order {
            order_type: "TRAIL".parse().ok(),
            aux_price: Some(0.5),
            trail_stop_price: Some(148.0),
            ..Default::default()
        };

        let mut ib_order = original.clone();

        let error = InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
            &modify_trigger_cmd(),
            None,
            &mut ib_order,
            &instrument_provider(),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "IB requires a new trailing offset with a trailing stop trigger; set params[\"trailing_offset\"] in the order's offset units"
        );
        assert_eq!(ib_order, original);
    }

    #[rstest::rstest]
    #[case::own_order(7, "DU001", true)]
    #[case::other_client(8, "DU001", false)]
    #[case::other_account(7, "DU002", false)]
    fn is_own_open_order_requires_client_and_account(
        #[case] client_id: i32,
        #[case] account: &str,
        #[case] expected: bool,
    ) {
        let order = ibapi::orders::Order {
            client_id,
            account: account.to_string(),
            ..Default::default()
        };

        assert_eq!(
            InteractiveBrokersExecutionClient::is_own_open_order(&order, 7, Ustr::from("DU001")),
            expected
        );
    }

    #[rstest::rstest]
    fn modify_stop_order_routes_trigger_to_aux_price() {
        let mut ib_order = ibapi::orders::Order {
            order_type: "STP".parse().ok(),
            ..Default::default()
        };

        InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
            &modify_trigger_cmd(),
            None,
            &mut ib_order,
            &instrument_provider(),
        )
        .unwrap();

        assert_eq!(ib_order.aux_price, Some(149.5));
        assert_eq!(ib_order.trail_stop_price, None);
    }

    fn magnified_provider() -> Arc<InteractiveBrokersInstrumentProvider> {
        let provider = instrument_provider();
        provider.insert_test_instrument(InstrumentAny::Equity(equity_aapl()), 4242, 100);
        provider
    }

    #[rstest::rstest]
    #[case::price_offset(None, json!(0.0525), Some(5.25), None)]
    #[case::basis_point_offset(Some(0.25), json!(50), Some(0.5), Some(0.5))]
    fn modify_magnified_trailing_stop_scales_price_amounts_only(
        #[case] trailing_percent: Option<f64>,
        #[case] trailing_offset: serde_json::Value,
        #[case] expected_aux: Option<f64>,
        #[case] expected_percent: Option<f64>,
    ) {
        let mut ib_order = ibapi::orders::Order {
            order_type: "TRAIL".parse().ok(),
            aux_price: Some(0.5),
            trailing_percent,
            ..Default::default()
        };
        let mut cmd = modify_trigger_cmd();
        cmd.instrument_id = InstrumentId::from("AAPL.XNAS");
        cmd.trigger_price = Some(Price::from("4.8125"));
        let params =
            Params::new([(MODIFY_TRAILING_OFFSET_PARAM.to_string(), trailing_offset)].into());
        cmd.params = Some(params);

        InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
            &cmd,
            None,
            &mut ib_order,
            &magnified_provider(),
        )
        .unwrap();

        assert_eq!(ib_order.trail_stop_price, Some(481.25));
        assert_eq!(ib_order.aux_price, expected_aux);
        assert_eq!(ib_order.trailing_percent, expected_percent);
    }

    #[rstest::rstest]
    #[case::keeps_offset(None, None, Some(12.5))]
    #[case::sends_explicit_price(Some("4.25"), Some(425.0), None)]
    fn modify_trailing_stop_limit_sends_one_limit_field(
        #[case] price: Option<&str>,
        #[case] expected_price: Option<f64>,
        #[case] expected_offset: Option<f64>,
    ) {
        let mut ib_order = ibapi::orders::Order {
            order_type: Some(IbApiOrderType::TrailingStopLimit),
            total_quantity: 1.0,
            limit_price: Some(420.0),
            limit_price_offset: Some(12.5),
            ..Default::default()
        };
        let mut cmd = modify_trigger_cmd();
        cmd.instrument_id = InstrumentId::from("AAPL.XNAS");
        cmd.quantity = Some(Quantity::from(2));
        cmd.trigger_price = None;
        cmd.price = price.map(Price::from);
        InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
            &cmd,
            None,
            &mut ib_order,
            &magnified_provider(),
        )
        .unwrap();
        assert_eq!(ib_order.total_quantity, 2.0);
        assert_eq!(ib_order.limit_price, expected_price);
        assert_eq!(ib_order.limit_price_offset, expected_offset);
    }

    #[rstest::rstest]
    fn modify_magnified_limit_and_stop_send_ib_unit_prices() {
        let mut ib_order = ibapi::orders::Order {
            order_type: "STP LMT".parse().ok(),
            ..Default::default()
        };
        let mut cmd = modify_trigger_cmd();
        cmd.instrument_id = InstrumentId::from("AAPL.XNAS");
        cmd.price = Some(Price::from("4.2525"));
        cmd.trigger_price = Some(Price::from("4.3025"));

        InteractiveBrokersExecutionClient::apply_modify_fields_to_ib_order(
            &cmd,
            None,
            &mut ib_order,
            &magnified_provider(),
        )
        .unwrap();

        assert_eq!(ib_order.limit_price, Some(425.25));
        assert_eq!(ib_order.aux_price, Some(430.25));
    }
}
