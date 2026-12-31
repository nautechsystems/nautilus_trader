// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Interactive Brokers execution command handling.

use nautilus_common::live::sender::EventSender;
use nautilus_model::events::OrderDeniedReason;

use super::{
    core::*,
    transform::{clear_full_display_size, convert_f64, convert_price},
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

impl InteractiveBrokersExecutionClient {
    #[allow(clippy::too_many_arguments)] // Command execution uses explicit client state.
    pub(super) async fn handle_submit_order_async(
        cmd: &SubmitOrder,
        client: &Arc<Client>,
        orders: &OrderTracker,
        next_order_id: &Arc<Mutex<i32>>,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        account_id: AccountId,
        ib_account: Ustr,
        order_submit_lock: &Arc<tokio::sync::Mutex<()>>,
        request_timeout_secs: u64,
    ) -> anyhow::Result<()> {
        let price_magnifier = instrument_provider.ensure_price_magnifier_async(
            client,
            cmd.instrument_id,
            Duration::from_secs(request_timeout_secs),
        );
        let Some(prepared) = Self::prepare_submit_order(
            cmd,
            price_magnifier,
            orders,
            next_order_id,
            instrument_provider,
            exec_sender,
            clock,
            ib_account,
            order_submit_lock,
        )
        .await?
        else {
            return Ok(());
        };
        let ib_order_id = prepared.ib_order_id;

        let ts_event = clock.get_time_ns();

        let event = OrderSubmitted::new(
            cmd.order_init.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.order_init.client_order_id,
            account_id,
            UUID4::new(),
            ts_event,
            ts_event,
            Some(cmd.command_id),
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Submitted(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order submitted event: {e}"))?;

        if let Err(e) = client
            .submit_order(ib_order_id, &prepared.contract, &prepared.ib_order)
            .await
        {
            return Self::handle_order_submit_failure(
                &e,
                "Failed to submit order",
                ib_order_id,
                account_id,
                ts_event,
                orders,
                exec_sender,
                clock,
                Some(cmd.command_id),
            );
        }

        tracing::debug!(
            "Submitted order {} as IB order ID {}",
            cmd.order_init.client_order_id,
            ib_order_id
        );

        Ok(())
    }

    /// Prepares an order for IB once `price_magnifier` resolves and tracks it, holding the
    /// submit lock for the caller to send it.
    ///
    /// Returns `None` when a cancel took the order while it awaited submission, so nothing
    /// reaches IB, and denies an order it cannot prepare unless a cancel took it.
    #[allow(clippy::too_many_arguments)] // Preparation uses explicit client state.
    pub(super) async fn prepare_submit_order<'a>(
        cmd: &SubmitOrder,
        price_magnifier: impl Future<Output = anyhow::Result<i32>>,
        orders: &OrderTracker,
        next_order_id: &Arc<Mutex<i32>>,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        ib_account: Ustr,
        order_submit_lock: &'a Arc<tokio::sync::Mutex<()>>,
    ) -> anyhow::Result<Option<PreparedOrder<'a>>> {
        if cmd.order_init.post_only {
            let reason = OrderDeniedReason::unsupported_post_only_with_detail(
                "`post_only` not supported by Interactive Brokers",
            )
            .to_string();

            return Self::deny_awaiting_order(cmd, &reason, orders, exec_sender, clock);
        }

        let is_inverse = instrument_provider
            .find(&cmd.instrument_id)
            .is_some_and(|instrument| instrument.is_inverse());

        if cmd.order_init.quote_quantity && !is_inverse {
            let reason = OrderDeniedReason::unsupported_quote_quantity_with_detail(
                "Quote quantity requires an inverse instrument",
            )
            .to_string();

            return Self::deny_awaiting_order(cmd, &reason, orders, exec_sender, clock);
        }

        if let Some(reason) = Self::unsupported_trailing_offset_reason(
            cmd.order_init.order_type,
            cmd.order_init.trailing_offset_type,
        ) {
            return Self::deny_awaiting_order(cmd, &reason, orders, exec_sender, clock);
        }

        // Every price sent and reported for the order is converted by the price magnifier, so an
        // order whose magnifier is unknown is denied rather than priced at the wrong scale
        if let Err(e) = price_magnifier.await {
            return Self::deny_unpreparable_order(cmd, &e, orders, exec_sender, clock);
        }

        // An order that cannot be prepared for IB never leaves the client, so it is denied
        // like an unpreparable order list rather than left INITIALIZED with only a log line
        let contract =
            match Self::resolve_contract_for_instrument(cmd.instrument_id, instrument_provider)
                .and_then(|contract| {
                    Self::contract_with_order_exchange_param(contract, cmd.params.as_ref())
                }) {
                Ok(contract) => contract,
                Err(e) => {
                    return Self::deny_unpreparable_order(cmd, &e, orders, exec_sender, clock);
                }
            };

        let order_any = OrderAny::try_from(cmd.order_init.clone())
            .context("Failed to construct order from `OrderInitialized`")?;
        let order_ref = cmd.order_init.client_order_id.to_string();
        let submit_guard = order_submit_lock.lock().await;
        let ib_order_id = Self::reserve_next_local_order_id(next_order_id)?;
        let mut ib_order = match nautilus_order_to_ib_order(
            &order_any,
            instrument_provider,
            ib_order_id,
            &order_ref,
        )
        .context("Failed to transform order")
        {
            Ok(ib_order) => ib_order,
            Err(e) => return Self::deny_unpreparable_order(cmd, &e, orders, exec_sender, clock),
        };
        Self::assign_ib_account(&mut ib_order, ib_account);

        let tracked = TrackedOrder::new(
            cmd.order_init.client_order_id,
            cmd.order_init.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.order_init.order_side,
            cmd.order_init.order_type,
        );

        if !Self::track_awaiting_submission(ib_order_id, tracked, orders)? {
            tracing::debug!(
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

    // Modifies from IB's current copy of the open order so attributes Nautilus orders cannot
    // carry (goodAfterTime, OCA group, outsideRth, conditions) survive, including for orders
    // restored from a previous session.
    pub(super) async fn handle_modify_order_async(
        cmd: &ModifyOrder,
        display_size: Option<i32>,
        client: &Arc<Client>,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        ib_account: Ustr,
        request_timeout_secs: u64,
    ) -> anyhow::Result<()> {
        instrument_provider
            .ensure_price_magnifier_async(
                client,
                cmd.instrument_id,
                Duration::from_secs(request_timeout_secs),
            )
            .await?;

        let target_ib_order_id = Self::target_ib_order_id_for_modify(
            cmd,
            client,
            orders,
            ib_account,
            request_timeout_secs,
        )
        .await?;

        Self::handle_modify_open_order_async(
            cmd,
            display_size,
            client,
            target_ib_order_id,
            orders,
            instrument_provider,
            ib_account,
            request_timeout_secs,
        )
        .await
    }

    async fn target_ib_order_id_for_modify(
        cmd: &ModifyOrder,
        client: &Arc<Client>,
        orders: &OrderTracker,
        ib_account: Ustr,
        request_timeout_secs: u64,
    ) -> anyhow::Result<Option<i32>> {
        if let Some(venue_order_id) = &cmd.venue_order_id {
            let order_selector = IbOrderSelector::from_venue_order_id(venue_order_id)?;
            let order_id =
                Self::resolve_ib_order_id(client, order_selector, ib_account, request_timeout_secs)
                    .await?;
            return Ok(Some(order_id));
        }

        Ok(orders
            .lock()?
            .order_id_map
            .get(&cmd.client_order_id)
            .copied())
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

        if let Some(trigger_price) = cmd.trigger_price {
            let converted_trigger_price = convert_price(trigger_price, price_magnifier);

            if matches!(ib_order.order_type.as_str(), "TRAIL" | "TRAIL LIMIT") {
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

    async fn handle_modify_open_order_async(
        cmd: &ModifyOrder,
        display_size: Option<i32>,
        client: &Arc<Client>,
        target_ib_order_id: Option<i32>,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        ib_account: Ustr,
        request_timeout_secs: u64,
    ) -> anyhow::Result<()> {
        let timeout_dur = Duration::from_secs(request_timeout_secs);
        let subscription = tokio::time::timeout(timeout_dur, client.all_open_orders())
            .await
            .context("Timeout requesting open orders for modify")??;
        let mut subscription = subscription.filter_data();

        let client_order_id = cmd.client_order_id.to_string();

        while let Some(order_result) = subscription.next().await {
            match order_result {
                Ok(Orders::OrderData(data)) => {
                    // Raw order IDs and references repeat across API clients and accounts, and
                    // IB lets only the placing client modify an order
                    if !Self::is_active_open_order(&data.order)
                        || !Self::is_own_open_order(&data.order, client.client_id(), ib_account)
                    {
                        continue;
                    }

                    let matches_order_id =
                        target_ib_order_id.is_some_and(|order_id| data.order_id == order_id);
                    let matches_order_ref = parse::normalized_order_ref(&data.order.order_ref)
                        == Some(client_order_id.as_str());

                    if !matches_order_id && !matches_order_ref {
                        continue;
                    }

                    let ib_order_id = data.order_id;
                    let contract = data.contract;
                    let contract =
                        Self::contract_with_order_exchange_param(contract, cmd.params.as_ref())?;
                    let mut ib_order = data.order;

                    Self::apply_modify_fields_to_ib_order(
                        cmd,
                        display_size,
                        &mut ib_order,
                        instrument_provider,
                    )?;

                    {
                        let mut state = orders.lock()?;
                        state.order_id_map.insert(cmd.client_order_id, ib_order_id);
                        state
                            .venue_order_id_map
                            .insert(ib_order_id, cmd.client_order_id);
                        if let Some(order) = state.active_orders.get_mut(&ib_order_id) {
                            order.instrument_id = cmd.instrument_id;
                        }
                    }

                    Self::mark_pending_modify(cmd, ib_order_id, orders, &ib_order)?;

                    if let Err(e) = client.submit_order(ib_order_id, &contract, &ib_order).await {
                        if Self::is_definitive_order_submit_error(&e) {
                            Self::clear_pending_modify(ib_order_id, orders);
                            return Err(e)
                                .context("IB rejected the modified open order before sending it");
                        }

                        tracing::warn!(
                            "Modify outcome is unknown after attempting to send open order {} to IB: {e}",
                            cmd.client_order_id
                        );
                        return Ok(());
                    }

                    tracing::debug!(
                        "Modified open order {} (IB order ID: {}) after cache miss",
                        cmd.client_order_id,
                        ib_order_id
                    );

                    return Ok(());
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("Error receiving open order data for modify: {e}");
                }
            }
        }

        anyhow::bail!(
            "Order not found for modify in IB open orders: client_order_id={}, venue_order_id={:?}",
            cmd.client_order_id,
            cmd.venue_order_id,
        )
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
            order.instrument_id == cmd.instrument_id,
            "IB order {ib_order_id} is tracked for {}, not {}",
            order.instrument_id,
            cmd.instrument_id,
        );
        anyhow::ensure!(
            order.pending_modify.is_none(),
            "IB order {ib_order_id} already has a pending modify",
        );
        // Records only the fields `apply_modify_fields_to_ib_order` writes for this modify. A
        // trailing stop takes its trigger in `trail_stop_price` and its new offset in `aux_price`,
        // unless the offset is a percent; other orders take the trigger in `aux_price`.
        let is_trailing = matches!(ib_order.order_type.as_str(), "TRAIL" | "TRAIL LIMIT");
        let trigger_in_aux = !is_trailing || ib_order.trailing_percent.is_none();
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

        Ok(())
    }

    fn clear_pending_modify(ib_order_id: i32, orders: &OrderTracker) {
        if let Ok(mut state) = orders.lock()
            && let Some(order) = state.active_orders.get_mut(&ib_order_id)
        {
            order.pending_modify = None;
        }
    }

    #[allow(clippy::too_many_arguments)] // Order-list submission shares explicit client state.
    pub(super) async fn handle_submit_order_list_async(
        cmd: &SubmitOrderList,
        orders: &[OrderAny],
        client: &Arc<Client>,
        order_tracker: &OrderTracker,
        next_order_id: &Arc<Mutex<i32>>,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        account_id: AccountId,
        ib_account: Ustr,
        strategy_id: StrategyId,
        order_submit_lock: &Arc<tokio::sync::Mutex<()>>,
        request_timeout_secs: u64,
    ) -> anyhow::Result<()> {
        let mut instrument_ids: Vec<_> = orders.iter().map(OrderAny::instrument_id).collect();
        instrument_ids.sort_unstable();
        instrument_ids.dedup();

        let price_magnifiers = async {
            for instrument_id in instrument_ids {
                instrument_provider
                    .ensure_price_magnifier_async(
                        client,
                        instrument_id,
                        Duration::from_secs(request_timeout_secs),
                    )
                    .await?;
            }

            Ok(())
        };
        let Some(prepared) = Self::prepare_submit_order_list(
            cmd,
            orders,
            price_magnifiers,
            order_tracker,
            next_order_id,
            instrument_provider,
            exec_sender,
            clock,
            ib_account,
            strategy_id,
            order_submit_lock,
        )
        .await?
        else {
            return Ok(());
        };
        let ib_order_ids = &prepared.ib_order_ids;

        for (index, (order, (order_contract, ib_order))) in
            orders.iter().zip(&prepared.orders).enumerate()
        {
            let ib_order_id = ib_order_ids[&order.client_order_id()];

            let ts_event = clock.get_time_ns();

            let event = OrderSubmitted::new(
                order.trader_id(),
                strategy_id,
                order.instrument_id(),
                order.client_order_id(),
                account_id,
                UUID4::new(),
                ts_event,
                ts_event,
                Some(cmd.command_id),
            );

            exec_sender
                .send(ExecutionEvent::Order(OrderEventAny::Submitted(event)))
                .map_err(|e| anyhow::anyhow!("Failed to send order submitted event: {e}"))?;

            if let Err(e) = client
                .submit_order(ib_order_id, order_contract, ib_order)
                .await
            {
                // Every order was tracked before the first was sent, so the unsent siblings
                // leave tracking as they are denied
                let unsent = &orders[index + 1..];
                for sibling in unsent {
                    let sibling_id = sibling.client_order_id();

                    if let Err(tracking_error) = Self::remove_order_tracking(
                        ib_order_ids[&sibling_id],
                        sibling_id,
                        order_tracker,
                    ) {
                        tracing::error!(
                            "Failed to remove tracking for unsent order-list sibling {sibling_id}: {tracking_error}"
                        );
                    }
                }

                if let Err(denial_error) = Self::deny_unsubmitted_order_list(
                    unsent,
                    DENIAL_ORDER_LIST_SIBLING_SUBMIT_FAILED,
                    strategy_id,
                    exec_sender,
                    clock,
                    Some(cmd.command_id),
                ) {
                    tracing::error!(
                        "Failed to deny unsubmitted order-list siblings after order {} failed: {denial_error}",
                        order.client_order_id()
                    );
                }

                Self::cancel_untransmitted_order_list_predecessors(
                    &orders[..index],
                    ib_order_ids,
                    client,
                    order_tracker,
                    strategy_id,
                    account_id,
                    exec_sender,
                    clock,
                    Some(cmd.command_id),
                )
                .await;
                return Self::handle_order_submit_failure(
                    &e,
                    "Failed to submit order from list",
                    ib_order_id,
                    account_id,
                    ts_event,
                    order_tracker,
                    exec_sender,
                    clock,
                    Some(cmd.command_id),
                );
            }

            tracing::debug!(
                "Submitted order {} from list as IB order ID {}",
                order.client_order_id(),
                ib_order_id,
            );
        }

        Ok(())
    }

    /// Prepares every order of a list for IB once `price_magnifiers` resolves and tracks them
    /// all, holding the submit lock for the caller to send them.
    ///
    /// Returns `None` when a cancel took any order of the list while it awaited submission, so
    /// nothing reaches IB and the other orders are denied, and denies a list it cannot prepare.
    #[allow(clippy::too_many_arguments)] // Preparation shares the order-list submit context.
    pub(super) async fn prepare_submit_order_list<'a>(
        cmd: &SubmitOrderList,
        orders: &[OrderAny],
        price_magnifiers: impl Future<Output = anyhow::Result<()>>,
        order_tracker: &OrderTracker,
        next_order_id: &Arc<Mutex<i32>>,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        ib_account: Ustr,
        strategy_id: StrategyId,
        order_submit_lock: &'a Arc<tokio::sync::Mutex<()>>,
    ) -> anyhow::Result<Option<PreparedOrderList<'a>>> {
        let num_orders = orders.len();
        anyhow::ensure!(!orders.is_empty(), "Cannot submit an empty order list");

        if let Err(e) = price_magnifiers.await {
            let reason = coded_denial_reason(DENIAL_ORDER_LIST_INVALID, &format!("{e:#}"));
            Self::deny_awaiting_order_list(
                orders,
                &reason,
                order_tracker,
                strategy_id,
                exec_sender,
                clock,
                Some(cmd.command_id),
            )?;
            return Err(e);
        }

        let submit_guard = order_submit_lock.lock().await;
        let mut ib_order_ids = AHashMap::with_capacity(num_orders);

        for order in orders {
            let ib_order_id = Self::reserve_next_local_order_id(next_order_id)?;
            ib_order_ids.insert(order.client_order_id(), ib_order_id);
        }

        // Every order is prepared before the first reaches IB, so a list that cannot be
        // prepared leaves nothing parked at the venue and is denied as a whole
        let prepared = match Self::prepare_order_list(
            cmd,
            orders,
            &ib_order_ids,
            order_tracker,
            instrument_provider,
            ib_account,
        ) {
            Ok(prepared) => prepared,
            Err(e) => {
                let reason = preparation_denial_reason(DENIAL_ORDER_LIST_INVALID, &e);
                Self::deny_awaiting_order_list(
                    orders,
                    &reason,
                    order_tracker,
                    strategy_id,
                    exec_sender,
                    clock,
                    Some(cmd.command_id),
                )?;
                return Err(e);
            }
        };

        // A list is sent whole or not at all, so a cancel of any of its orders before the list
        // is tracked stops all of it
        let tracked = orders
            .iter()
            .map(|order| {
                (
                    ib_order_ids[&order.client_order_id()],
                    TrackedOrder::new(
                        order.client_order_id(),
                        order.trader_id(),
                        strategy_id,
                        order.instrument_id(),
                        order.order_side(),
                        order.order_type(),
                    ),
                )
            })
            .collect();
        let canceled = Self::track_awaiting_order_list(tracked, order_tracker)?;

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
            Self::deny_unsubmitted_order_list(
                &remaining,
                &reason,
                strategy_id,
                exec_sender,
                clock,
                Some(cmd.command_id),
            )?;
            tracing::debug!("{reason}; not sending it to IB");
            return Ok(None);
        }

        Ok(Some(PreparedOrderList {
            ib_order_ids,
            orders: prepared,
            _submit_guard: submit_guard,
        }))
    }

    pub(super) fn prepare_order_list(
        cmd: &SubmitOrderList,
        orders: &[OrderAny],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
        order_tracker: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        ib_account: Ustr,
    ) -> anyhow::Result<Vec<(ibapi::contracts::Contract, ibapi::orders::Order)>> {
        let num_orders = orders.len();
        let mut prepared = Vec::with_capacity(num_orders);

        for (index, order) in orders.iter().enumerate() {
            let ib_order_id = ib_order_ids[&order.client_order_id()];

            let order_contract =
                Self::resolve_contract_for_instrument(order.instrument_id(), instrument_provider)?;
            let order_contract =
                Self::contract_with_order_exchange_param(order_contract, cmd.params.as_ref())?;

            let order_ref = order.client_order_id().to_string();
            let mut ib_order =
                nautilus_order_to_ib_order(order, instrument_provider, ib_order_id, &order_ref)
                    .context("Failed to transform order")?;
            Self::assign_ib_account(&mut ib_order, ib_account);
            ib_order.transmit = index == num_orders - 1;

            if let Some(parent_order_id) = order.parent_order_id() {
                let parent_ib_order_id = match ib_order_ids.get(&parent_order_id) {
                    Some(parent_ib_order_id) => *parent_ib_order_id,
                    None => *order_tracker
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

        Ok(prepared)
    }

    #[allow(clippy::too_many_arguments)] // Failure resolution shares the submit context.
    async fn cancel_untransmitted_order_list_predecessors(
        predecessors: &[OrderAny],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
        client: &Arc<Client>,
        order_tracker: &OrderTracker,
        strategy_id: StrategyId,
        account_id: AccountId,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        causation_id: Option<UUID4>,
    ) {
        // Predecessors were parked at IB with `transmit=false` and can no longer be
        // activated once a later sibling failed, so cancel them at the venue and give
        // each a definite terminal state.
        let mut failed_cancels: AHashSet<ClientOrderId> = AHashSet::new();

        for order in predecessors {
            let client_order_id = order.client_order_id();

            let Some(ib_order_id) = ib_order_ids.get(&client_order_id).copied() else {
                continue;
            };

            if let Err(e) = client.cancel_order(ib_order_id, "").await {
                tracing::error!(
                    "Failed to cancel untransmitted order-list predecessor {} (IB order ID {}): {e}",
                    client_order_id,
                    ib_order_id
                );
                failed_cancels.insert(client_order_id);
            }
        }

        if let Err(e) = Self::resolve_failed_order_list_predecessors(
            predecessors,
            ib_order_ids,
            &failed_cancels,
            order_tracker,
            strategy_id,
            account_id,
            exec_sender,
            clock,
            causation_id,
        ) {
            tracing::error!(
                "Failed to resolve untransmitted order-list predecessors after sibling failure: {e}"
            );
        }
    }

    fn assign_ib_account(ib_order: &mut ibapi::orders::Order, ib_account: Ustr) {
        ib_order.account = ib_account.to_string();
        ib_order.clearing_account = ib_account.to_string();
    }

    #[allow(clippy::too_many_arguments)] // Failure resolution shares the submit context.
    pub(super) fn resolve_failed_order_list_predecessors(
        predecessors: &[OrderAny],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
        failed_cancels: &AHashSet<ClientOrderId>,
        order_tracker: &OrderTracker,
        strategy_id: StrategyId,
        account_id: AccountId,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        for order in predecessors {
            let client_order_id = order.client_order_id();

            let Some(ib_order_id) = ib_order_ids.get(&client_order_id).copied() else {
                continue;
            };

            if failed_cancels.contains(&client_order_id) {
                // The venue cancel failed, so the order may remain parked at TWS and
                // manually transmittable; keep tracking instead of claiming terminal.
                tracing::error!(
                    "Order-list predecessor {} (IB order ID {}) remains parked at IB after a failed cancel; keeping tracking until venue state resolves",
                    client_order_id,
                    ib_order_id
                );
                continue;
            }

            let perm_id = order_tracker.lock().ok().and_then(|state| {
                state
                    .active_orders
                    .get(&ib_order_id)
                    .map(|tracked| tracked.perm_id)
            });

            let ts_event = clock.get_time_ns();

            let event = OrderCanceled::new(
                order.trader_id(),
                strategy_id,
                order.instrument_id(),
                client_order_id,
                UUID4::new(),
                ts_event,
                ts_event,
                false,
                Some(ib_venue_order_id(ib_order_id, perm_id.unwrap_or(0))),
                Some(account_id),
                None,
                causation_id,
            );
            exec_sender
                .send(ExecutionEvent::Order(OrderEventAny::Canceled(event)))
                .map_err(|e| {
                    anyhow::anyhow!("Failed to send order-list predecessor canceled event: {e}")
                })?;

            Self::remove_order_tracking(ib_order_id, client_order_id, order_tracker)?;
        }

        Ok(())
    }

    /// Denies an order awaiting submission, unless a cancel already took it.
    ///
    /// Returns the denial as an error so the submit path stops, or `None` when a cancel took
    /// the order.
    pub(super) fn deny_awaiting_order<T>(
        cmd: &SubmitOrder,
        reason: &str,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
    ) -> anyhow::Result<Option<T>> {
        let client_order_id = cmd.order_init.client_order_id;

        if orders
            .lock()?
            .take_awaiting_submission(client_order_id)
            .is_none()
        {
            tracing::debug!(
                "Order {client_order_id} was canceled before submission; not denying it: {reason}"
            );
            return Ok(None);
        }

        Self::send_order_denied_to(
            cmd.order_init.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            client_order_id,
            reason,
            exec_sender,
            clock.get_time_ns(),
            Some(cmd.command_id),
        )?;
        anyhow::bail!("{reason}")
    }

    /// Denies a single order the client cannot resolve or transform for IB, unless a cancel
    /// already took it.
    pub(super) fn deny_unpreparable_order<T>(
        cmd: &SubmitOrder,
        error: &anyhow::Error,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
    ) -> anyhow::Result<Option<T>> {
        let reason = preparation_denial_reason(DENIAL_ORDER_INVALID, error);
        Self::deny_awaiting_order(cmd, &reason, orders, exec_sender, clock)
    }

    /// Denies the orders of a list still awaiting submission, skipping any a cancel took.
    pub(super) fn deny_awaiting_order_list(
        orders: &[OrderAny],
        reason: &str,
        order_tracker: &OrderTracker,
        strategy_id: StrategyId,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let awaiting: Vec<_> = {
            let mut state = order_tracker.lock()?;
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

        Self::deny_unsubmitted_order_list(
            &awaiting,
            reason,
            strategy_id,
            exec_sender,
            clock,
            causation_id,
        )
    }

    pub(super) fn deny_unsubmitted_order_list(
        orders: &[OrderAny],
        reason: &str,
        strategy_id: StrategyId,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        for order in orders {
            let ts_event = clock.get_time_ns();
            Self::send_order_denied_to(
                order.trader_id(),
                strategy_id,
                order.instrument_id(),
                order.client_order_id(),
                reason,
                exec_sender,
                ts_event,
                causation_id,
            )?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // Failure emission preserves the submit context.
    pub(super) fn handle_order_submit_failure(
        error: &ibapi::Error,
        failure_prefix: &str,
        ib_order_id: i32,
        account_id: AccountId,
        ts_event: UnixNanos,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        match Self::classify_order_submit_error(error) {
            CommandFailure::Ambiguous(reason) => {
                anyhow::bail!(
                    "{failure_prefix}; outcome is unknown after possible transmission: {reason}"
                );
            }
            CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                let context =
                    Self::get_tracked_order_context(ib_order_id, orders)?.with_context(|| {
                        format!("Tracked order context not found for {ib_order_id}")
                    })?;

                Self::remove_order_tracking(ib_order_id, context.client_order_id, orders)?;

                let reason = format!("{failure_prefix}: {reason}");

                let event = OrderRejected::new(
                    context.trader_id,
                    context.strategy_id,
                    context.instrument_id,
                    context.client_order_id,
                    account_id,
                    Ustr::from(&reason),
                    UUID4::new(),
                    ts_event,
                    clock.get_time_ns(),
                    false,
                    false,
                    causation_id,
                );
                exec_sender
                    .send(ExecutionEvent::Order(OrderEventAny::Rejected(event)))
                    .map_err(|e| anyhow::anyhow!("Failed to send order rejected event: {e}"))?;
                anyhow::bail!(reason);
            }
        }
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
    use crate::config::InteractiveBrokersInstrumentProviderConfig;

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
            order_type: "TRAIL".to_string(),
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
            order_type: "LMT".to_string(),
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
            order_type: "MKT".to_string(),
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
            requested_display_size(&order).unwrap(),
            &mut ib_order,
            &provider,
        )
        .unwrap();

        assert_eq!(ib_order.display_size, Some(expected));
    }

    #[rstest::rstest]
    fn modify_trailing_stop_without_offset_fails_before_sending() {
        let original = ibapi::orders::Order {
            order_type: "TRAIL".to_string(),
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
            order_type: "STP".to_string(),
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
            order_type: "TRAIL".to_string(),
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
    fn modify_magnified_limit_and_stop_send_ib_unit_prices() {
        let mut ib_order = ibapi::orders::Order {
            order_type: "STP LMT".to_string(),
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
