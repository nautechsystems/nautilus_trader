// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Interactive Brokers order and execution update handling.

use std::future::Future;

use nautilus_common::live::sender::EventSender;

use super::{core::*, incarnations::duplicate_client_order_id};
use crate::{
    common::{
        consts::{ORDER_UPDATE_BIND_RETRY_DELAY_SECS, ORDER_UPDATE_REBIND_DELAY_SECS},
        enums::{IbOrderStatus, IbOrderType},
    },
    execution::{parse, transform::from_ib_price},
};

const COMMISSION_REPORT_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest a fill for an untracked order waits for the order details. It stays below the live
/// node's default `position_check_threshold_ms` of 5 seconds, so the continuous position check
/// cannot dispatch the held fill as an orderless fill first.
const FILL_HOLD_TIMEOUT: Duration = Duration::from_secs(3);

/// Why [`InteractiveBrokersExecutionClient::process_order_update_stream`] returned.
#[derive(Debug)]
pub(super) enum OrderUpdateStreamOutcome {
    /// The stream yielded `None`.
    Ended,
    /// The stream yielded an error, which in ibapi ends it.
    Error(ibapi::Error),
}

/// Why [`InteractiveBrokersExecutionClient::run_order_update_stream`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OrderUpdateLoopOutcome {
    /// The execution client stopped the task.
    Canceled,
    /// ibapi's message bus shut down: the stream yielded `Error::Shutdown`, ended while
    /// the IB client reported not connected, or a bind failed with `Error::Shutdown`. A
    /// re-bind would be refused.
    TransportShutdown,
}

/// Backoff of the order-update and account summary re-bind loops.
#[derive(Clone, Copy, Debug)]
pub(super) struct RebindDelays {
    /// After the stream ended or errored, before re-binding.
    pub after_stream: Duration,
    /// After a failed bind, before retrying.
    pub after_bind_failure: Duration,
}

impl RebindDelays {
    pub(super) const fn from_consts() -> Self {
        Self {
            after_stream: Duration::from_secs(ORDER_UPDATE_REBIND_DELAY_SECS),
            after_bind_failure: Duration::from_secs(ORDER_UPDATE_BIND_RETRY_DELAY_SECS),
        }
    }
}

/// Sleeps for `delay` unless `cancel` fires first; returns whether the sleep completed.
pub(super) async fn sleep_or_cancel(delay: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        () = cancel.cancelled() => false,
        () = tokio::time::sleep(delay) => true,
    }
}

/// Venue access for notice handling spawned from the update and notice streams.
pub(super) struct NoticeVenueContext {
    pub(super) client: Arc<Client>,
    pub(super) request_timeout_secs: u64,
    pub(super) cancellation: CancellationToken,
    pub(super) tasks: TaskSpawner,
}

impl InteractiveBrokersExecutionClient {
    fn execution_in_account(exec_data: &ExecutionData, ib_account: Ustr) -> anyhow::Result<bool> {
        anyhow::ensure!(
            !exec_data.execution.account_number.is_empty(),
            "IB execution {} has no account identity",
            exec_data.execution.execution_id
        );
        Ok(exec_data.execution.account_number == ib_account)
    }

    fn execution_context(
        exec_data: &ExecutionData,
        orders: &OrderTracker,
        provider: &Arc<InteractiveBrokersInstrumentProvider>,
        account_id: AccountId,
    ) -> anyhow::Result<(i32, Option<TrackedOrder>, Option<ClientOrderId>)> {
        anyhow::ensure!(
            exec_data.execution.shares.is_finite()
                && exec_data.execution.shares > 0.0
                && exec_data.execution.price.is_finite(),
            "IB execution {} has invalid price or quantity",
            exec_data.execution.execution_id
        );
        let correlation = orders.lock()?.correlate(
            exec_data.execution.client_id,
            exec_data.execution.order_id,
            exec_data.execution.perm_id,
            &exec_data.execution.order_reference,
        )?;

        let context = match &correlation {
            OrderCorrelation::Tracked { context, .. }
            | OrderCorrelation::Duplicate { context, .. } => Some(context),
            OrderCorrelation::Untracked { .. } => None,
        };

        if let Some(context) = context {
            let instrument = provider.find(&context.instrument_id).with_context(|| {
                format!(
                    "IB execution instrument {} is unavailable",
                    context.instrument_id
                )
            })?;

            if !instrument.is_spread() {
                let contract = provider.resolve_contract_for_instrument(context.instrument_id)?;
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
                if exec_data.execution.perm_id > 0
                    && let Some(order) = orders.lock()?.order_mut(order_id)
                    && order.perm_id == 0
                {
                    order.perm_id = exec_data.execution.perm_id;
                }

                let client_order_id = context.client_order_id;
                Ok((order_id, Some(context), Some(client_order_id)))
            }
            OrderCorrelation::Untracked { client_order_id } => {
                Ok((exec_data.execution.order_id, None, client_order_id))
            }
            OrderCorrelation::Duplicate { order_id, context } => {
                orders.lock()?.record_incarnation(
                    order_id,
                    &context,
                    account_id,
                    exec_data.execution.perm_id,
                    None,
                    false,
                );
                let client_order_id =
                    duplicate_client_order_id(account_id, exec_data.execution.perm_id)?;
                Ok((order_id, None, Some(client_order_id)))
            }
        }
    }

    /// Starts the order update subscription stream.
    ///
    /// # Errors
    ///
    /// Returns an error if starting the subscription fails.
    pub(super) async fn start_order_updates(&self) -> anyhow::Result<()> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;

        let timeout_dur = Duration::from_secs(self.config.request_timeout);
        log::debug!(
            "Starting IB order update stream subscription (timeout={:?}, client_id={}, account_id={})",
            timeout_dur,
            self.client_id(),
            self.account_id()
        );
        let subscription = tokio::time::timeout(timeout_dur, client.order_update_stream())
            .await
            .context("Timeout starting order update stream")??;

        let orders = self.orders.clone();
        let instrument_provider = Arc::clone(&self.instrument_provider);
        let exec_sender = get_exec_event_sender();
        let clock = get_atomic_clock_realtime();
        let account_id = self.core.account_id;
        let ib_account = self.ib_account;
        let commission_cache = Arc::clone(&self.commission_cache);
        let pending_execution_cache = Arc::clone(&self.pending_execution_cache);
        let position_tracker = Arc::clone(&self.position_tracker);
        let session_established = Arc::clone(&self.session_established);
        let tasks = self
            .session_tasks
            .spawner()
            .context("failed to acquire IB execution session task spawner")?;
        let cancellation_token = tasks.cancellation_token();

        let venue_ctx = NoticeVenueContext {
            client: client.as_arc().clone(),
            request_timeout_secs: self.config.request_timeout,
            cancellation: tasks.cancellation_token(),
            tasks: tasks.clone(),
        };
        let liveness_client = Arc::clone(client.as_arc());
        let is_client_alive = move || liveness_client.is_connected();
        let bind_client = Arc::clone(client.as_arc());
        let bind = move || {
            let client = Arc::clone(&bind_client);
            async move {
                tokio::time::timeout(timeout_dur, client.order_update_stream())
                    .await
                    .context("Timeout starting order update stream")?
                    .context("Failed to start order update stream")
            }
        };

        // The loop re-binds the stream after an error or an end, so a bad frame does not end
        // the task and order entry stays enabled. It returns only when the execution client
        // stops it or when ibapi's transport has shut down; only the latter is a disconnect.
        let future = async move {
            let outcome = Self::run_order_update_stream(
                subscription,
                bind,
                is_client_alive,
                cancellation_token,
                RebindDelays::from_consts(),
                &orders,
                &instrument_provider,
                &exec_sender,
                clock,
                account_id,
                ib_account,
                &commission_cache,
                &pending_execution_cache,
                &position_tracker,
                Some(&venue_ctx),
            )
            .await;

            if outcome == OrderUpdateLoopOutcome::TransportShutdown {
                tracing::error!("IB transport shut down; execution client is disconnected");
                session_established.store(false, Ordering::Relaxed);
            }
        };

        tasks
            .spawn(future)
            .context("failed to register IB order update task")?;

        self.start_global_notices()?;

        log::debug!("IB order update stream subscription started");

        Ok(())
    }

    fn start_global_notices(&self) -> anyhow::Result<()> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;
        let mut notices = client
            .notice_stream()
            .context("Failed to subscribe to IB global notice stream")?;
        let exec_sender = get_exec_event_sender();
        let clock = get_atomic_clock_realtime();
        let account_id = self.core.account_id;
        let orders = self.orders.clone();
        let session_established = Arc::clone(&self.session_established);
        let tasks = self
            .session_tasks
            .spawner()
            .context("failed to acquire IB execution session task spawner")?;
        let cancellation_token = tasks.cancellation_token();

        let venue_ctx = NoticeVenueContext {
            client: client.as_arc().clone(),
            request_timeout_secs: self.config.request_timeout,
            cancellation: tasks.cancellation_token(),
            tasks: tasks.clone(),
        };

        let future = async move {
            loop {
                tokio::select! {
                    () = cancellation_token.cancelled() => return,
                    notice = notices.next() => {
                        let Some(notice) = notice else {
                            tracing::warn!(
                                "IB global notice stream ended; execution client is disconnected"
                            );
                            session_established.store(false, Ordering::Relaxed);
                            return;
                        };

                        if let Err(e) = Self::handle_order_notice(
                            &notice,
                            &orders,
                            &exec_sender,
                            clock.get_time_ns(),
                            account_id,
                            Some(&venue_ctx),
                        ) {
                            tracing::error!("Error handling global IB notice: {e}");
                        }
                    }
                }
            }
        };

        tasks
            .spawn(future)
            .context("failed to register IB global notice task")?;
        Ok(())
    }

    /// Drives `process_order_update_stream` over `initial`, then over every stream `bind`
    /// hands out after the previous one ended or errored. A dropped stream is re-bound after
    /// `delays.after_stream`, a failed bind retried after `delays.after_bind_failure`.
    /// Returns when `cancel` fires or the transport shuts down, see
    /// [`OrderUpdateLoopOutcome`]; `is_client_alive` decides whether a plain end means the
    /// transport shut down.
    #[allow(clippy::too_many_arguments)] // The stream task owns explicit shared client state.
    pub(super) async fn run_order_update_stream<S, B, F, L>(
        initial: S,
        mut bind: B,
        is_client_alive: L,
        cancel: CancellationToken,
        delays: RebindDelays,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        account_id: AccountId,
        ib_account: Ustr,
        commission_cache: &Arc<Mutex<CommissionCache>>,
        pending_execution_cache: &Arc<Mutex<PendingExecutionCache>>,
        position_tracker: &PositionTracker,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> OrderUpdateLoopOutcome
    where
        S: futures_util::Stream<Item = Result<SubscriptionItem<OrderUpdate>, ibapi::Error>> + Unpin,
        B: FnMut() -> F,
        F: Future<Output = anyhow::Result<S>>,
        L: Fn() -> bool,
    {
        let mut subscription = initial;

        loop {
            let outcome = tokio::select! {
                () = cancel.cancelled() => return OrderUpdateLoopOutcome::Canceled,
                outcome = Self::process_order_update_stream(
                    &mut subscription,
                    orders,
                    instrument_provider,
                    exec_sender,
                    clock,
                    account_id,
                    ib_account,
                    commission_cache,
                    pending_execution_cache,
                    position_tracker,
                    venue_ctx,
                ) => outcome,
            };

            // A transparent ibapi reconnect keeps the stream open, so `Error::Shutdown` only
            // arrives once the message bus is gone for good (reconnects exhausted or shutdown
            // requested). A plain end while the client reports disconnected means the same.
            match outcome {
                OrderUpdateStreamOutcome::Error(ibapi::Error::Shutdown) => {
                    return OrderUpdateLoopOutcome::TransportShutdown;
                }
                OrderUpdateStreamOutcome::Ended if !is_client_alive() => {
                    return OrderUpdateLoopOutcome::TransportShutdown;
                }
                OrderUpdateStreamOutcome::Ended => tracing::warn!(
                    "IB order update stream ended; re-binding in {:?}",
                    delays.after_stream
                ),
                OrderUpdateStreamOutcome::Error(e) => tracing::error!(
                    "IB order update stream error: {e}; re-binding in {:?}",
                    delays.after_stream
                ),
            }

            // The ended subscription still holds its receiver on ibapi's order-update
            // channel, and `order_update_stream()` returns `AlreadySubscribed` while any
            // receiver is alive. Drop it before binding again.
            drop(subscription);

            if !sleep_or_cancel(delays.after_stream, &cancel).await {
                return OrderUpdateLoopOutcome::Canceled;
            }

            subscription = loop {
                let bound = tokio::select! {
                    () = cancel.cancelled() => return OrderUpdateLoopOutcome::Canceled,
                    bound = bind() => bound,
                };

                match bound {
                    Ok(subscription) => break subscription,
                    Err(e) => {
                        // A bind on a shut-down bus fails with `Error::Shutdown` (through the
                        // `anyhow` context); a retry would fail the same way.
                        if matches!(
                            e.downcast_ref::<ibapi::Error>(),
                            Some(ibapi::Error::Shutdown)
                        ) {
                            tracing::warn!("IB order update stream bind failed: {e:#}");
                            return OrderUpdateLoopOutcome::TransportShutdown;
                        }
                        tracing::warn!(
                            "IB order update stream bind failed: {e:#}; retrying in {:?}",
                            delays.after_bind_failure
                        );

                        if !sleep_or_cancel(delays.after_bind_failure, &cancel).await {
                            return OrderUpdateLoopOutcome::Canceled;
                        }
                    }
                }
            };
            tracing::info!("IB order update stream re-bound");
        }
    }

    #[allow(clippy::too_many_arguments)] // The stream task owns explicit shared client state.
    pub(super) async fn process_order_update_stream<S>(
        subscription: &mut S,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        account_id: AccountId,
        ib_account: Ustr,
        commission_cache: &Arc<Mutex<CommissionCache>>,
        pending_execution_cache: &Arc<Mutex<PendingExecutionCache>>,
        position_tracker: &PositionTracker,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> OrderUpdateStreamOutcome
    where
        S: futures_util::Stream<Item = Result<SubscriptionItem<OrderUpdate>, ibapi::Error>> + Unpin,
    {
        let mut commission_timeout = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
        );

        loop {
            tokio::select! {
                update_result = subscription.next() => {
                    let Some(update_result) = update_result else {
                        return OrderUpdateStreamOutcome::Ended;
                    };

                    match update_result {
                        Ok(SubscriptionItem::Data(update)) => {
                            if let Err(e) = Self::handle_order_update(
                                &update,
                                orders,
                                instrument_provider,
                                exec_sender,
                                clock,
                                account_id,
                                ib_account,
                                commission_cache,
                                pending_execution_cache,
                                position_tracker,
                                venue_ctx,
                            )
                            .await
                            {
                                tracing::error!("Error handling order update: {e}");
                            }
                        }
                        Ok(SubscriptionItem::Notice(notice)) => {
                            if let Err(e) = Self::handle_order_notice(
                                &notice,
                                orders,
                                exec_sender,
                                clock.get_time_ns(),
                                account_id,
                                venue_ctx,
                            ) {
                                tracing::error!("Error handling IB order update notice: {e}");
                            }
                        }
                        // A decode error ends the ibapi subscription; the next poll would
                        // only yield `None`. Hand the reason to the caller.
                        Err(e) => return OrderUpdateStreamOutcome::Error(e),
                    }
                }
                _ = commission_timeout.tick() => {
                    if let Err(e) = Self::flush_executions_without_commission(
                        orders,
                        instrument_provider,
                        exec_sender,
                        clock,
                        account_id,
                        ib_account,
                        commission_cache,
                        pending_execution_cache,
                        position_tracker,
                        venue_ctx,
                    )
                    .await
                    {
                        tracing::error!("Error flushing IB executions without commission: {e}");
                    }

                    if let Err(e) = Self::flush_spread_fills_without_legs(orders, exec_sender) {
                        tracing::error!("Error flushing IB spread fills without legs: {e}");
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // Timeout processing shares explicit client state.
    pub(super) async fn flush_executions_without_commission(
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        account_id: AccountId,
        ib_account: Ustr,
        commission_cache: &Arc<Mutex<CommissionCache>>,
        pending_execution_cache: &Arc<Mutex<PendingExecutionCache>>,
        position_tracker: &PositionTracker,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> anyhow::Result<()> {
        let pending = pending_execution_cache.lock().drain();

        for (execution_id, (received_at, exec_data)) in pending {
            if received_at.elapsed() < COMMISSION_REPORT_TIMEOUT {
                pending_execution_cache
                    .lock()
                    .insert(execution_id, (received_at, exec_data));
                continue;
            }

            let commission_currency = instrument_provider
                .get_instrument_id_by_contract_id(exec_data.contract.contract_id)
                .and_then(|instrument_id| instrument_provider.find(&instrument_id))
                .map_or_else(
                    || exec_data.contract.currency.to_string(),
                    |instrument| instrument.quote_currency().code.to_string(),
                );

            if commission_currency.is_empty() {
                // Keep the execution pending so a late commissionReport or instrument load can
                // still resolve it; aborting here would drop the other drained entries.
                tracing::error!(
                    execution_id,
                    "Commission currency unavailable for IB execution; keeping the fill pending",
                );
                pending_execution_cache
                    .lock()
                    .insert(execution_id, (received_at, exec_data));
                continue;
            }

            tracing::warn!(
                execution_id,
                "IB commissionReport did not arrive within 5 seconds",
            );

            if let Err(e) = Self::handle_execution_data(
                &exec_data,
                orders,
                instrument_provider,
                exec_sender,
                clock.get_time_ns(),
                account_id,
                ib_account,
                commission_cache,
                Some(commission_currency),
                position_tracker,
                venue_ctx,
            )
            .await
            {
                tracing::error!(
                    execution_id = exec_data.execution.execution_id,
                    "Failed to handle IB execution after commission timeout: {e}",
                );
            }
        }

        Ok(())
    }

    pub(super) fn handle_order_notice(
        notice: &Notice,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> anyhow::Result<()> {
        match notice.category() {
            NoticeCategory::Cancellation => {
                tracing::debug!("Received IB order cancellation notice: {notice}");
                return Ok(());
            }
            NoticeCategory::Warning
            | NoticeCategory::SystemMessage
            | NoticeCategory::DataAdvisory => {
                tracing::warn!("Received IB order notice: {notice}");
                return Ok(());
            }
            // ibapi 5.0 classifies some codes (354 and 366 among them) as `RequestError` rather
            // than `OrderRejection`. For an order id this client tracks they are handled like any
            // other error, so an order IB never accepted is not left waiting.
            NoticeCategory::OrderRejection
            | NoticeCategory::Error
            | NoticeCategory::RequestError => {}
            _ => {
                tracing::warn!("Received unclassified IB order notice: {notice}");
                return Ok(());
            }
        }

        let Some(order_id) = notice.request_id else {
            if notice.category() == NoticeCategory::OrderRejection {
                tracing::error!("Received request-less IB order rejection: {notice}");
            } else {
                tracing::error!("Received IB error notice: {notice}");
            }

            return Ok(());
        };

        let order = {
            let state = orders.lock()?;
            state.active_orders.get(&order_id).cloned()
        };

        let Some(order) = order else {
            // The transport forwards every request-scoped error to the order update
            // stream; ids that do not resolve to a tracked order belong to data or
            // historical requests.
            if notice.category() == NoticeCategory::OrderRejection {
                tracing::warn!(
                    "Received IB rejection for unknown order ID {}: {}",
                    order_id,
                    notice
                );
            } else {
                tracing::debug!(
                    "Ignoring IB error notice for untracked request ID {}: {}",
                    order_id,
                    notice
                );
            }

            return Ok(());
        };

        let client_order_id = order.client_order_id;

        if order.accepted {
            return Self::handle_accepted_order_notice(
                notice,
                &order,
                order_id,
                orders,
                exec_sender,
                ts_init,
                account_id,
                venue_ctx,
            );
        }

        // ibapi classifies every code outside its informational ranges as `Error`, including
        // notices for orders IB keeps working (10349 sets the TIF from an order preset), so
        // only an order IB lists nowhere is rejected
        if matches!(
            notice.category(),
            NoticeCategory::Error | NoticeCategory::RequestError
        ) && let Some(venue_ctx) = venue_ctx
        {
            tracing::warn!(
                "IB notice for submitted order {client_order_id}; checking whether IB lists it: {notice}"
            );
            Self::spawn_order_presence_check(
                venue_ctx,
                order_id,
                client_order_id,
                Some(Ustr::from(notice.message.as_str())),
                orders.clone(),
                exec_sender.clone(),
                account_id,
            );
            return Ok(());
        }

        Self::emit_order_rejected(
            &order,
            account_id,
            notice.message.as_str(),
            ts_init,
            exec_sender,
        )?;
        Self::evict_terminal_order_state(client_order_id, order_id, orders)?;

        tracing::warn!("Order {} rejected: {}", client_order_id, notice.message);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // Notice resolution preserves the stream context.
    fn handle_accepted_order_notice(
        notice: &Notice,
        order: &TrackedOrder,
        order_id: i32,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id;

        // A venue-working order stays working: IB delivers 201-class codes for
        // rejected modifications and error codes that do not prove the order died.
        if Self::emit_modify_rejected_if_pending(
            order,
            order_id,
            notice.message.as_str(),
            orders,
            exec_sender,
            ts_init,
            account_id,
        )? {
            return Ok(());
        }

        // IB refuses a cancel of an order it no longer considers cancellable (161, 10148)
        // with an order notice; the presence check below still resolves an order that is gone
        let cancel_pending = {
            let mut state = orders.lock()?;
            state.active_orders.get_mut(&order_id).and_then(|order| {
                let causation_id = order.pending_cancel_command_id.take();
                order.pending_cancel_ambiguous = false;
                std::mem::replace(&mut order.pending_cancel, false)
                    .then_some((order.perm_id, causation_id))
            })
        };

        if let Some((perm_id, causation_id)) = cancel_pending {
            let event = OrderCancelRejected::new(
                order.trader_id,
                order.strategy_id,
                order.instrument_id,
                client_order_id,
                Ustr::from(notice.message.as_str()),
                UUID4::new(),
                ts_init,
                ts_init,
                false,
                Some(ib_venue_order_id(order_id, perm_id)),
                Some(account_id),
                causation_id,
            );
            exec_sender
                .send(ExecutionEvent::Order(OrderEventAny::CancelRejected(event)))
                .map_err(|e| anyhow::anyhow!("Failed to send order cancel rejected event: {e}"))?;
            tracing::warn!(
                "Cancel of order {client_order_id} rejected: {}",
                notice.message
            );
        } else {
            tracing::warn!(
                "IB notice for accepted order {} left non-terminal (venue state uncertain): {}",
                client_order_id,
                notice
            );
        }

        if let Some(venue_ctx) = venue_ctx {
            Self::spawn_order_presence_check(
                venue_ctx,
                order_id,
                client_order_id,
                None,
                orders.clone(),
                exec_sender.clone(),
                account_id,
            );
        }

        Ok(())
    }

    // Rejects the pending modify of an accepted order, returning whether one was pending.
    fn emit_modify_rejected_if_pending(
        order: &TrackedOrder,
        order_id: i32,
        reason: &str,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
    ) -> anyhow::Result<bool> {
        let (pending_modify, perm_id) = {
            let mut state = orders.lock()?;
            state
                .active_orders
                .get_mut(&order_id)
                .map_or((None, 0), |order| {
                    (order.pending_modify.take(), order.perm_id)
                })
        };

        let Some(pending_modify) = pending_modify else {
            return Ok(false);
        };

        let event = OrderModifyRejected::new(
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
            order.client_order_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(ib_venue_order_id(order_id, perm_id)),
            Some(account_id),
            pending_modify.command_id,
        );
        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order modify rejected event: {e}"))?;
        tracing::warn!(
            "Modify of order {} rejected: {}",
            order.client_order_id,
            reason
        );
        Ok(true)
    }

    fn spawn_order_presence_check(
        venue_ctx: &NoticeVenueContext,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection_reason: Option<Ustr>,
        orders: OrderTracker,
        exec_sender: EventSender<ExecutionEvent>,
        account_id: AccountId,
    ) {
        let client = Arc::clone(&venue_ctx.client);
        let timeout_dur = Duration::from_secs(venue_ctx.request_timeout_secs);
        let cancellation = venue_ctx.cancellation.child_token();

        let future = async move {
            tokio::select! {
                () = Self::check_order_presence(
                    &client,
                    ib_order_id,
                    client_order_id,
                    rejection_reason,
                    timeout_dur,
                    &orders,
                    &exec_sender,
                    account_id,
                ) => {}
                () = cancellation.cancelled() => {}
            }
        };

        if let Err(e) = venue_ctx.tasks.spawn(future) {
            tracing::warn!("Skipping IB order presence check after shutdown began: {e}");
        }
    }

    #[allow(clippy::too_many_arguments)] // Venue resolution shares the notice context.
    async fn check_order_presence(
        client: &Arc<Client>,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection_reason: Option<Ustr>,
        timeout_dur: Duration,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        account_id: AccountId,
    ) {
        // Only a complete answer proves absence: ibapi ends a stream after an error, and a
        // stream cut short must leave the order working rather than reject it
        match Self::find_open_order(client, ib_order_id, timeout_dur).await {
            Ok(true) => {
                tracing::debug!("Order {client_order_id} remains open at the venue after notice");
                return;
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    "Presence check for {client_order_id} could not read open orders, leaving it working: {e:#}"
                );
                return;
            }
        }

        Self::resolve_absent_order(
            client,
            ib_order_id,
            client_order_id,
            rejection_reason,
            timeout_dur,
            orders,
            exec_sender,
            account_id,
        )
        .await;
    }

    // Queries completed orders for the terminal status of an order that is absent
    // from open orders after a venue notice, and emits the inferred terminal event
    // so the engine does not hold a dead order as working.
    #[allow(clippy::too_many_arguments)] // Venue resolution shares the notice context.
    async fn resolve_absent_order(
        client: &Arc<Client>,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection_reason: Option<Ustr>,
        timeout_dur: Duration,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
        account_id: AccountId,
    ) {
        let tracked_perm_id = orders.lock().ok().and_then(|state| {
            state
                .active_orders
                .get(&ib_order_id)
                .map(|order| order.perm_id)
        });

        let completed = match Self::find_completed_order(
            client,
            ib_order_id,
            tracked_perm_id,
            timeout_dur,
        )
        .await
        {
            Ok(completed) => completed,
            Err(e) => {
                tracing::error!(
                    "Order {client_order_id} is absent from open orders and completed orders could not be read: {e:#}; venue state needs reconciliation"
                );
                return;
            }
        };

        let event = {
            let Ok(state) = orders.lock() else {
                tracing::error!(
                    "Order {client_order_id} absent-order resolution could not lock tracking"
                );
                return;
            };

            // A terminal order was already closed by the update stream during the query
            let Some(tracked) = state.active_orders.get(&ib_order_id) else {
                tracing::debug!(
                    "Order {client_order_id} is no longer active; absent-order resolution done"
                );
                return;
            };

            Self::absent_order_terminal_event(
                completed,
                rejection_reason,
                tracked,
                ib_order_id,
                account_id,
                get_atomic_clock_realtime().get_time_ns(),
            )
        };

        match event {
            Some(event) => {
                if exec_sender.send(ExecutionEvent::Order(event)).is_err() {
                    tracing::error!(
                        "Failed to send inferred terminal event for absent order {client_order_id}"
                    );
                    return;
                }

                if let Err(e) =
                    Self::evict_terminal_order_state(client_order_id, ib_order_id, orders)
                {
                    tracing::error!(
                        "Failed to evict tracking for resolved absent order {client_order_id}: {e}"
                    );
                }
            }
            None => {
                tracing::error!(
                    "Order {client_order_id} (IB order ID {ib_order_id}) is absent from open orders after a venue notice and completed orders gave no terminal status; venue state needs reconciliation"
                );
            }
        }
    }

    // Returns whether IB lists the order as open. ibapi ends the stream cleanly only after
    // the end message and yields an error first on a reset, so `?` fails a partial list.
    async fn find_open_order(
        client: &Arc<Client>,
        ib_order_id: i32,
        timeout_dur: Duration,
    ) -> anyhow::Result<bool> {
        tokio::time::timeout(timeout_dur, async {
            let mut subscription = client.all_open_orders().await?;
            while let Some(item) = subscription.next().await {
                match item? {
                    SubscriptionItem::Data(Orders::OrderData(data))
                        if data.order_id == ib_order_id =>
                    {
                        return Ok(true);
                    }
                    _ => {}
                }
            }

            Ok(false)
        })
        .await
        .context("timed out reading open orders")?
    }

    // Returns the completed status and filled quantity of the order, failing on a partial list.
    async fn find_completed_order(
        client: &Arc<Client>,
        ib_order_id: i32,
        tracked_perm_id: Option<i64>,
        timeout_dur: Duration,
    ) -> anyhow::Result<Option<(OrderStatusKind, i64, f64)>> {
        tokio::time::timeout(timeout_dur, async {
            let mut subscription = client.completed_orders(false).await?;
            while let Some(item) = subscription.next().await {
                match item? {
                    SubscriptionItem::Data(Orders::OrderData(data))
                        if data.order_id == ib_order_id
                            || (data.order.perm_id != 0
                                && Some(data.order.perm_id) == tracked_perm_id) =>
                    {
                        return Ok(Some((
                            data.order_state.status,
                            data.order.perm_id,
                            data.order.filled_quantity,
                        )));
                    }
                    _ => {}
                }
            }

            Ok(None)
        })
        .await
        .context("timed out reading completed orders")?
    }

    // Maps a completed-orders status for an absent order to the inferred terminal
    // event, or None when no event can be honestly inferred. An order absent from
    // completed orders too is rejected only when a notice before acceptance gives
    // the rejection reason.
    pub(super) fn absent_order_terminal_event(
        completed: Option<(OrderStatusKind, i64, f64)>,
        rejection_reason: Option<Ustr>,
        tracked: &TrackedOrder,
        ib_order_id: i32,
        account_id: AccountId,
        ts_init: UnixNanos,
    ) -> Option<OrderEventAny> {
        let Some((status, perm_id, filled)) = completed else {
            return rejection_reason.map(|reason| {
                OrderEventAny::Rejected(OrderRejected::new(
                    tracked.trader_id,
                    tracked.strategy_id,
                    tracked.instrument_id,
                    tracked.client_order_id,
                    account_id,
                    reason,
                    UUID4::new(),
                    ts_init,
                    ts_init,
                    false,
                    false,
                    None,
                ))
            });
        };

        let venue_order_id = ib_venue_order_id(ib_order_id, perm_id);

        // A partially filled order cannot be rejected, so an Inactive remainder is canceled
        let partially_filled = filled > 0.0;

        match status {
            OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled => {
                Some(OrderEventAny::Canceled(OrderCanceled::new(
                    tracked.trader_id,
                    tracked.strategy_id,
                    tracked.instrument_id,
                    tracked.client_order_id,
                    UUID4::new(),
                    ts_init,
                    ts_init,
                    false,
                    Some(venue_order_id),
                    Some(account_id),
                    None,
                    None,
                )))
            }
            OrderStatusKind::Inactive if partially_filled => {
                Some(OrderEventAny::Canceled(OrderCanceled::new(
                    tracked.trader_id,
                    tracked.strategy_id,
                    tracked.instrument_id,
                    tracked.client_order_id,
                    UUID4::new(),
                    ts_init,
                    ts_init,
                    false,
                    Some(venue_order_id),
                    Some(account_id),
                    None,
                    None,
                )))
            }
            OrderStatusKind::Inactive => Some(OrderEventAny::Rejected(OrderRejected::new(
                tracked.trader_id,
                tracked.strategy_id,
                tracked.instrument_id,
                tracked.client_order_id,
                account_id,
                Ustr::from("IB reports Inactive after a venue notice"),
                UUID4::new(),
                ts_init,
                ts_init,
                false,
                false,
                None,
            ))),
            OrderStatusKind::Filled => {
                tracing::info!(
                    "Order {} completed as Filled after a venue notice; fills arrive through the update stream",
                    tracked.client_order_id
                );
                None
            }
            _ => {
                tracing::warn!(
                    "Order {} completed with status {} after a venue notice; no terminal event inferred",
                    tracked.client_order_id,
                    status.as_str()
                );
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // Update dispatch preserves the stream context.
    pub(super) async fn handle_order_update(
        update: &OrderUpdate,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        clock: &'static AtomicTime,
        account_id: AccountId,
        ib_account: Ustr,
        commission_cache: &Arc<Mutex<CommissionCache>>,
        pending_live_exec_data: &Arc<Mutex<PendingExecutionCache>>,
        position_tracker: &PositionTracker,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> anyhow::Result<()> {
        let ts_init = clock.get_time_ns();

        match update {
            OrderUpdate::OrderBound(binding) => {
                orders.lock()?.observe_order_binding(binding);
            }

            OrderUpdate::OrderStatus(status) => {
                Self::handle_order_status(
                    status,
                    orders,
                    instrument_provider,
                    exec_sender,
                    ts_init,
                    account_id,
                    ib_account,
                    venue_ctx,
                )
                .await?;
            }
            OrderUpdate::ExecutionData(exec_data) => {
                // ibapi also broadcasts `reqExecutions` replies here. Only unsolicited
                // execDetails are live fills; they decode to request ID -1 or 0, while
                // ibapi assigns positive request IDs
                if exec_data.request_id > 0 {
                    tracing::debug!(
                        "Ignoring IB execution {} replayed for request {}",
                        exec_data.execution.execution_id,
                        exec_data.request_id
                    );
                    return Ok(());
                }

                if !Self::execution_in_account(exec_data, ib_account)? {
                    return Ok(());
                }

                if orders
                    .lock()?
                    .commission_timeouts
                    .contains_key(&exec_data.execution.execution_id)
                {
                    tracing::debug!(
                        "Ignoring IB execution {} replayed after its commission wait timed out",
                        exec_data.execution.execution_id
                    );
                    return Ok(());
                }

                Self::execution_context(exec_data, orders, instrument_provider, account_id)?;
                // Record the own-fill delta immediately so the position stream cannot
                // observe the post-fill quantity before the fill is known; the id
                // cache makes the later commission-gated call a no-op.
                record_own_fill(
                    position_tracker,
                    &exec_data.execution.execution_id,
                    exec_data.contract.contract_id,
                    exec_data.execution.side,
                    exec_data.execution.shares,
                )
                .await?;

                let execution_id = exec_data.execution.execution_id.clone();
                tracing::debug!(
                    execution_id,
                    order_id = exec_data.execution.order_id,
                    contract_id = exec_data.contract.contract_id,
                    local_symbol = exec_data.contract.local_symbol,
                    security_type = ?exec_data.contract.security_type,
                    side = ?exec_data.execution.side,
                    shares = exec_data.execution.shares,
                    price = exec_data.execution.price,
                    cumulative_quantity = exec_data.execution.cumulative_quantity,
                    average_price = exec_data.execution.average_price,
                    "Received IB execDetails",
                );
                // IB sends no commissionReport for the combo execution of a spread, its
                // commission arrives on the leg executions
                let has_commission = parse::is_combo_execution(exec_data)
                    || commission_cache.lock().contains_key(&execution_id);

                if !has_commission {
                    tracing::debug!(
                        "Buffering execution data {} until commission report arrives",
                        execution_id
                    );
                    pending_live_exec_data.lock().insert(
                        execution_id,
                        (tokio::time::Instant::now(), exec_data.clone()),
                    );
                    return Ok(());
                }

                Self::handle_execution_data(
                    exec_data,
                    orders,
                    instrument_provider,
                    exec_sender,
                    ts_init,
                    account_id,
                    ib_account,
                    commission_cache,
                    None,
                    position_tracker,
                    venue_ctx,
                )
                .await?;
            }
            OrderUpdate::CommissionReport(commission) => {
                tracing::debug!(
                    execution_id = commission.execution_id,
                    commission = commission.commission,
                    currency = commission.currency,
                    "Received IB commissionReport",
                );

                if parse::is_pending_commission(commission.commission) {
                    return Ok(());
                }

                let pending_exec_data = pending_live_exec_data
                    .lock()
                    .remove(&commission.execution_id);

                {
                    let mut state = orders.lock()?;
                    if let Some(timeout) = state.commission_timeouts.get(&commission.execution_id) {
                        match timeout {
                            CommissionTimeout::Emitted => tracing::warn!(
                                execution_id = commission.execution_id,
                                commission = commission.commission,
                                currency = commission.currency,
                                "IB commissionReport arrived after its fill was emitted with zero \
                                 commission; the commission is not applied",
                            ),
                            CommissionTimeout::OrderRecovery(_) => state.record_held_commission(
                                &commission.execution_id,
                                commission.commission,
                                &commission.currency,
                            )?,
                            CommissionTimeout::Recovered => {}
                        }

                        return Ok(());
                    }
                }

                commission_cache.lock().insert(
                    commission.execution_id.clone(),
                    (commission.commission, commission.currency.clone()),
                );

                if let Some((_, exec_data)) = pending_exec_data {
                    Self::handle_execution_data(
                        &exec_data,
                        orders,
                        instrument_provider,
                        exec_sender,
                        ts_init,
                        account_id,
                        ib_account,
                        commission_cache,
                        None,
                        position_tracker,
                        venue_ctx,
                    )
                    .await?;
                }
            }
            OrderUpdate::OpenOrder(order_data) => {
                if !Self::is_active_open_order(&order_data.order) {
                    tracing::debug!(
                        "Ignoring deactivated open order: order_id={}, order_ref={}",
                        order_data.order_id,
                        order_data.order.order_ref
                    );
                    return Ok(());
                }

                if order_data.order.what_if
                    && IbOrderStatus::from_str(order_data.order_state.status.as_str())
                        .is_ok_and(|status| status == IbOrderStatus::PreSubmitted)
                {
                    Self::handle_whatif_order(
                        order_data,
                        orders,
                        instrument_provider,
                        exec_sender,
                        clock.get_time_ns(),
                        account_id,
                    )
                    .await?;
                } else {
                    anyhow::ensure!(
                        !order_data.order.account.is_empty(),
                        "IB open order {} has no account identity",
                        order_data.order_id
                    );

                    if order_data.order.account != ib_account {
                        return Ok(());
                    }

                    let mut normalized_order = order_data.clone();
                    let correlation = orders.lock()?.correlate(
                        order_data.order.client_id,
                        order_data.order_id,
                        order_data.order.perm_id,
                        &order_data.order.order_ref,
                    )?;

                    if let OrderCorrelation::Tracked { context, .. }
                    | OrderCorrelation::Duplicate { context, .. } = &correlation
                    {
                        let resolved = instrument_provider
                            .resolve_instrument_id_for_contract(&order_data.contract)?;
                        anyhow::ensure!(
                            resolved == context.instrument_id,
                            "IB order reference has conflicting instrument identity"
                        );
                    }

                    let sibling = orders
                        .lock()?
                        .observe_order_data(order_data, account_id, false)?;

                    if let Some(parent) = sibling {
                        let snapshot = orders
                            .lock()?
                            .incarnation_data(order_data.order.perm_id)
                            .cloned()
                            .unwrap_or_else(|| order_data.clone());
                        let order_data = &snapshot;
                        let report = parse::parse_order_data_to_report(
                            order_data,
                            parent.instrument_id,
                            account_id,
                            instrument_provider,
                            ts_init,
                        )?;
                        Self::report_duplicate_order(
                            report,
                            order_data.order.perm_id,
                            orders,
                            instrument_provider,
                            exec_sender,
                            account_id,
                            ib_account,
                            venue_ctx,
                        )?;
                        orders.lock()?.archive_finished_groups();
                        return Ok(());
                    }

                    if let OrderCorrelation::Tracked { order_id, .. } = correlation {
                        normalized_order.order_id = order_id;
                    }

                    let order_data = &normalized_order;
                    let status_str = order_data.order_state.status.as_str();
                    tracing::debug!(
                        "Received open order: order_id={}, status={}, order_ref={}",
                        order_data.order_id,
                        status_str,
                        order_data.order.order_ref
                    );

                    let client_order_id = if let Some(order_ref) =
                        parse::normalized_order_ref(&order_data.order.order_ref)
                    {
                        Some(ClientOrderId::from(order_ref))
                    } else {
                        orders
                            .lock()?
                            .venue_order_id_map
                            .get(&order_data.order_id)
                            .copied()
                    };

                    if let Some(client_order_id) = client_order_id
                        && IbOrderStatus::from_str(status_str).is_ok_and(IbOrderStatus::is_accepted)
                    {
                        let instrument_id = {
                            Self::get_mapped_instrument_id(order_data.order_id, orders)?
                                .map_or_else(
                                    || {
                                        Self::resolve_contract_instrument_id(
                                            instrument_provider,
                                            &order_data.contract,
                                        )
                                    },
                                    Ok,
                                )?
                        };

                        let venue_order_id =
                            parse::ib_venue_order_id(order_data.order_id, order_data.order.perm_id);

                        if Self::emit_order_accepted_if_needed(
                            order_data.order_id,
                            venue_order_id,
                            account_id,
                            ts_init,
                            orders,
                            exec_sender,
                        )? {
                            tracing::debug!(
                                "Order {} accepted (IB openOrder status: {})",
                                client_order_id,
                                status_str
                            );
                        }

                        Self::emit_order_updated_from_open_order(
                            order_data,
                            client_order_id,
                            instrument_id,
                            orders,
                            instrument_provider,
                            exec_sender,
                            ts_init,
                            account_id,
                        )?;
                    }
                }
            }
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // Event construction requires the full venue update.
    fn emit_order_updated_from_open_order(
        order_data: &ibapi::orders::OrderData,
        client_order_id: ClientOrderId,
        instrument_id: InstrumentId,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
    ) -> anyhow::Result<()> {
        let Some(instrument) = instrument_provider.find(&instrument_id) else {
            anyhow::bail!(
                "Cannot update IB order {client_order_id}: instrument {instrument_id} is unavailable"
            );
        };

        if order_data.order.total_quantity <= 0.0 {
            return Ok(());
        }

        let actor_ids = {
            let state = orders.lock()?;
            state
                .active_orders
                .get(&order_data.order_id)
                .map(|order| (order.trader_id, order.strategy_id))
        };

        let Some((trader_id, strategy_id)) = actor_ids else {
            // External orders whose `order_ref` parses as a client order id refresh
            // through here without tracked state; nothing to update.
            tracing::debug!(
                "Skipping order update for untracked IB order {}",
                order_data.order_id
            );
            return Ok(());
        };

        let size_increment = instrument.size_increment();

        let mut matched_modify_command_id = None;

        {
            let mut state = orders.lock()?;
            if let Some(order) = state.active_orders.get_mut(&order_data.order_id) {
                if order.perm_id == 0 && order_data.order.perm_id != 0 {
                    order.perm_id = order_data.order.perm_id;
                }

                // Clear the pending modify only when this openOrder reflects the
                // requested values; an unrelated refresh (e.g. induced by an
                // all-open-orders query) must not resolve it.
                if order
                    .pending_modify
                    .as_ref()
                    .is_some_and(|pending| pending.matches(&order_data.order, size_increment))
                {
                    matched_modify_command_id = order
                        .pending_modify
                        .take()
                        .and_then(|pending| pending.command_id);
                }
            }
        }

        let price_magnifier = instrument_provider.get_price_magnifier(&instrument_id);
        let (price, trigger_price) = Self::open_order_price_fields(
            order_data,
            price_magnifier,
            instrument.price_precision(),
        );
        let quantity = Quantity::new(order_data.order.total_quantity, instrument.size_precision());

        // IB repeats openOrder for every open-orders query, including periodic reconciliation
        let update = Some((quantity, price, trigger_price));
        if let Some(order) = orders.lock()?.active_orders.get_mut(&order_data.order_id) {
            if order.last_update == update {
                return Ok(());
            }

            order.last_update = update;
        }

        let venue_order_id =
            parse::ib_venue_order_id(order_data.order_id, order_data.order.perm_id);

        let event = OrderUpdated::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            quantity,
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(venue_order_id),
            Some(account_id),
            price,
            trigger_price,
            None,
            false,
            matched_modify_command_id,
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Updated(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order updated event: {e}"))
    }

    fn open_order_price_fields(
        order_data: &ibapi::orders::OrderData,
        price_magnifier: i32,
        price_precision: u8,
    ) -> (Option<Price>, Option<Price>) {
        let order_type = IbOrderType::from_str(order_data.order.order_type.as_str())
            .map_or(OrderType::Market, IbOrderType::nautilus_order_type);
        let price = order_data
            .order
            .limit_price
            .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));
        let trigger_price = order_data
            .order
            .aux_price
            .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));
        // A trailing order's aux price is its offset; IB reports its trigger separately
        let trail_stop_price = order_data
            .order
            .trail_stop_price
            .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));

        match order_type {
            OrderType::Market | OrderType::MarketToLimit => (None, None),
            OrderType::Limit => (price, None),
            OrderType::TrailingStopMarket => (None, trail_stop_price),
            OrderType::TrailingStopLimit => (price, trail_stop_price),
            OrderType::StopMarket | OrderType::MarketIfTouched => (None, trigger_price),
            OrderType::StopLimit | OrderType::LimitIfTouched => (price, trigger_price),
        }
    }

    #[allow(clippy::too_many_arguments)] // Status handling preserves the stream context.
    pub(super) async fn handle_order_status(
        status: &IBOrderStatus,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
        ib_account: Ustr,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> anyhow::Result<()> {
        let sibling = {
            let mut state = orders.lock()?;
            let sibling = state.observe_incarnation_status(status);
            state.archive_finished_groups();
            sibling
        };

        if let Some((parent, data)) = sibling {
            let mut normalized = status.clone();
            normalized.status = data.order_state.status.clone();
            normalized.filled = data.order.filled_quantity;
            let status = &normalized;
            let report = parse_order_status_to_report(
                status,
                Some(&data.order),
                parent.instrument_id,
                account_id,
                instrument_provider,
                ts_init,
            )?;
            Self::report_duplicate_order(
                report,
                status.perm_id,
                orders,
                instrument_provider,
                exec_sender,
                account_id,
                ib_account,
                venue_ctx,
            )?;
            orders.lock()?.archive_finished_groups();
            return Ok(());
        }

        let correlation =
            orders
                .lock()?
                .correlate(status.client_id, status.order_id, status.perm_id, "")?;
        let mut normalized = status.clone();

        let order = match correlation {
            OrderCorrelation::Tracked { order_id, context } => {
                let state = orders.lock()?;

                let Some(active) = state.active_orders.get(&order_id) else {
                    return Ok(());
                };

                anyhow::ensure!(
                    active.client_order_id == context.client_order_id,
                    "IB status refers to an order ID reused by another order"
                );
                normalized.order_id = order_id;
                context
            }
            OrderCorrelation::Duplicate { context, .. } => {
                tracing::warn!(
                    "IB sibling permanent ID {} for {} awaits authoritative order details",
                    status.perm_id,
                    context.client_order_id
                );
                return Ok(());
            }
            OrderCorrelation::Untracked { .. } => return Ok(()),
        };

        let status = &normalized;
        let client_order_id = order.client_order_id;
        let instrument_id = order.instrument_id;

        Self::update_order_avg_price(
            status.order_id,
            &instrument_id,
            status.average_fill_price.unwrap_or(0.0),
            status.filled,
            instrument_provider,
            orders,
        )?;

        let ib_order_status = IbOrderStatus::from_str(status.status.as_str()).ok();

        if ib_order_status == Some(IbOrderStatus::Inactive) && status.why_held == "locate" {
            tracing::warn!(
                "Order {} held for short-sell locate, order remains active",
                client_order_id
            );
            return Ok(());
        }

        let venue_order_id = parse::ib_venue_order_id(status.order_id, status.perm_id);
        let is_terminal = ib_order_status.is_some_and(IbOrderStatus::is_terminal);

        if matches!(
            ib_order_status,
            Some(IbOrderStatus::Filled | IbOrderStatus::Cancelled | IbOrderStatus::ApiCancelled)
        ) {
            Self::emit_order_accepted_if_needed(
                status.order_id,
                venue_order_id,
                account_id,
                ts_init,
                orders,
                exec_sender,
            )?;
        }

        if status.perm_id != 0 {
            let mut state = orders.lock()?;
            if let Some(order) = state.active_orders.get_mut(&status.order_id)
                && order.perm_id == 0
            {
                order.perm_id = status.perm_id;
            }
        }

        let status_str = status.status.as_str();

        match ib_order_status {
            Some(IbOrderStatus::Submitted | IbOrderStatus::PreSubmitted) => {
                if Self::emit_order_accepted_if_needed(
                    status.order_id,
                    venue_order_id,
                    account_id,
                    ts_init,
                    orders,
                    exec_sender,
                )? {
                    tracing::debug!(
                        "Order {} accepted (IB status: {})",
                        client_order_id,
                        status_str
                    );
                } else {
                    tracing::debug!(
                        "Order {} already accepted (IB status: {})",
                        client_order_id,
                        status_str
                    );
                }
            }
            Some(IbOrderStatus::Inactive) => {
                let reason = if status.why_held.is_empty() {
                    "IB reported order as inactive"
                } else {
                    status.why_held.as_str()
                };

                // IB can report a working order as Inactive after it refuses a modify, even
                // after a partial fill, so a pending modify is rejected and the order kept
                if order.accepted
                    && Self::emit_modify_rejected_if_pending(
                        &order,
                        status.order_id,
                        reason,
                        orders,
                        exec_sender,
                        ts_init,
                        account_id,
                    )?
                {
                    return Ok(());
                }

                if status.filled > 0.0 {
                    Self::emit_order_canceled(
                        &order,
                        venue_order_id,
                        account_id,
                        ts_init,
                        exec_sender,
                        None,
                    )?;
                    tracing::warn!(
                        "Order {} canceled after partial fill when IB reported Inactive: {}",
                        client_order_id,
                        reason,
                    );
                } else if order.accepted {
                    tracing::warn!(
                        "IB reported accepted order {} as Inactive, left working (venue state uncertain): {}",
                        client_order_id,
                        reason,
                    );
                    return Ok(());
                } else {
                    Self::emit_order_rejected(&order, account_id, reason, ts_init, exec_sender)?;
                    tracing::warn!("Order {} rejected: {}", client_order_id, reason);
                }
            }
            Some(IbOrderStatus::Filled) => {
                tracing::debug!(
                    "Order {} filled (IB status: {})",
                    client_order_id,
                    status_str
                );
            }
            Some(IbOrderStatus::Cancelled | IbOrderStatus::ApiCancelled) => {
                let cancel_command_id = orders
                    .lock()?
                    .active_orders
                    .get_mut(&status.order_id)
                    .and_then(|order| {
                        order.pending_cancel = false;
                        order.pending_cancel_ambiguous = false;
                        order.pending_cancel_command_id.take()
                    });

                Self::emit_order_canceled(
                    &order,
                    venue_order_id,
                    account_id,
                    ts_init,
                    exec_sender,
                    cancel_command_id,
                )?;
                tracing::debug!("Order {} canceled", client_order_id);
            }
            Some(IbOrderStatus::PendingCancel) => {
                Self::emit_order_pending_cancel(
                    status.order_id,
                    client_order_id,
                    venue_order_id,
                    orders,
                    exec_sender,
                    ts_init,
                    account_id,
                    None,
                )?;
                tracing::debug!("Order {} pending cancel", client_order_id);
            }
            _ => {
                tracing::debug!(
                    "Order status update for order {}: {}",
                    client_order_id,
                    status_str
                );
            }
        }

        if is_terminal {
            Self::evict_terminal_order_state(client_order_id, status.order_id, orders)?;
        }

        Ok(())
    }

    fn emit_order_canceled(
        order: &TrackedOrder,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        ts_init: UnixNanos,
        exec_sender: &EventSender<ExecutionEvent>,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let event = OrderCanceled::new(
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
            order.client_order_id,
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(venue_order_id),
            Some(account_id),
            None,
            causation_id,
        );
        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Canceled(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order canceled event: {e}"))
    }

    fn emit_order_rejected(
        order: &TrackedOrder,
        account_id: AccountId,
        reason: &str,
        ts_init: UnixNanos,
        exec_sender: &EventSender<ExecutionEvent>,
    ) -> anyhow::Result<()> {
        let event = OrderRejected::new(
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
            order.client_order_id,
            account_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            false,
            None,
        );
        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Rejected(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order rejected event: {e}"))
    }

    fn evict_terminal_order_state(
        client_order_id: ClientOrderId,
        order_id: i32,
        orders: &OrderTracker,
    ) -> anyhow::Result<()> {
        let mut state = orders.lock()?;
        if let Some(mut order) = state.active_orders.remove(&order_id) {
            order.pending_cancel = false;
            order.pending_cancel_command_id = None;
            order.pending_cancel_ambiguous = false;
            order.pending_modify = None;
            state.terminal_orders.insert(order_id, order);
        }

        state.order_id_map.remove(&client_order_id);
        state.venue_order_id_map.remove(&order_id);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // Execution handling preserves the stream context.
    pub(super) async fn handle_execution_data(
        exec_data: &ExecutionData,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
        ib_account: Ustr,
        commission_cache: &Arc<Mutex<CommissionCache>>,
        commission_fallback: Option<String>,
        position_tracker: &PositionTracker,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> anyhow::Result<()> {
        if !Self::execution_in_account(exec_data, ib_account)? {
            return Ok(());
        }

        let (tracking_order_id, tracked_context, correlated_id) =
            Self::execution_context(exec_data, orders, instrument_provider, account_id)?;

        let client_order_id = correlated_id.unwrap_or_else(|| {
            ClientOrderId::from(
                parse::ib_venue_order_id(exec_data.execution.order_id, exec_data.execution.perm_id)
                    .as_str(),
            )
        });

        let instrument_id = if let Some(context) = tracked_context.as_ref() {
            context.instrument_id
        } else if let Some(cached_id) =
            instrument_provider.get_instrument_id_by_contract_id(exec_data.contract.contract_id)
        {
            cached_id
        } else {
            Self::resolve_contract_instrument_id(instrument_provider, &exec_data.contract)?
        };

        let commission_timed_out = commission_fallback.is_some();
        let (commission, commission_currency) = if let Some(currency) = commission_fallback {
            (0.0, currency)
        } else if parse::is_combo_execution(exec_data) {
            (0.0, exec_data.contract.currency.to_string())
        } else {
            let mut cache = commission_cache.lock();

            let Some((commission, commission_currency)) =
                cache.remove(&exec_data.execution.execution_id)
            else {
                tracing::debug!(
                    "Execution data {} is waiting for commission report",
                    exec_data.execution.execution_id
                );
                return Ok(());
            };

            (commission, commission_currency)
        };

        record_own_fill(
            position_tracker,
            &exec_data.execution.execution_id,
            exec_data.contract.contract_id,
            exec_data.execution.side,
            exec_data.execution.shares,
        )
        .await?;

        let is_bag = matches!(
            exec_data.contract.security_type,
            ibapi::contracts::SecurityType::Spread
        );

        let spread_instrument_id = tracked_context
            .as_ref()
            .map(|context| context.instrument_id);

        let is_spread = if let Some(spread_id) = spread_instrument_id {
            if let Some(instrument) = instrument_provider.find(&spread_id) {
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
            Self::emit_order_accepted_for_fill_if_needed(
                tracking_order_id,
                venue_order_id,
                account_id,
                parse_execution_time(&exec_data.execution.time)?,
                orders,
                exec_sender,
            )?;
        }

        if is_bag && is_spread {
            let fill_id = exec_data.execution.execution_id.clone();
            let mut state = orders.lock()?;
            if let Some(order) = state.order_mut(tracking_order_id) {
                if order.spread_fill_ids.contains(&fill_id) {
                    tracing::debug!(
                        "Combo fill {} already processed for order {}, skipping",
                        fill_id,
                        client_order_id,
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
            let fill = SpreadFillContext {
                order_id: tracking_order_id,
                venue_order_id,
                client_order_id,
                spread_instrument_id: spread_id,
                commission,
                commission_currency: &commission_currency,
                ts_init,
                account_id,
            };

            match Self::handle_spread_execution(
                exec_data,
                &fill,
                instrument_provider,
                exec_sender,
                orders,
                context,
            )
            .await
            {
                Err(e) => {
                    tracing::warn!(
                        "Error handling spread execution, falling back to regular fill: {e}"
                    );
                }
                Ok(leg_instrument_id) => {
                    if let Some(leg_instrument_id) = leg_instrument_id {
                        if commission_timed_out {
                            let execution_id = exec_data.execution.execution_id.clone();
                            orders
                                .lock()?
                                .commission_timeouts
                                .insert(execution_id, CommissionTimeout::Emitted);
                        }

                        Self::record_spread_leg_fill(
                            orders,
                            tracking_order_id,
                            leg_instrument_id,
                            exec_data.execution.shares,
                            exec_sender,
                        )?;
                    }

                    return Ok(());
                }
            }
        }

        let mut fill_report = parse_execution_to_fill_report(
            &exec_data.execution,
            &exec_data.contract,
            commission,
            &commission_currency,
            instrument_id,
            account_id,
            instrument_provider,
            ts_init,
            avg_px,
        )?;

        fill_report.client_order_id = correlated_id;

        if let Some(context) = tracked_context {
            if exec_data.execution.perm_id == 0 && context.perm_id > 0 {
                fill_report.venue_order_id =
                    parse::ib_venue_order_id(tracking_order_id, context.perm_id);
            }

            let quote_currency = instrument_provider
                .find(&context.instrument_id)
                .with_context(|| {
                    format!(
                        "Instrument {} not found for tracked fill",
                        context.instrument_id
                    )
                })?
                .quote_currency();

            let event = OrderFilled::new(
                context.trader_id,
                context.strategy_id,
                context.instrument_id,
                context.client_order_id,
                fill_report.venue_order_id,
                fill_report.account_id,
                fill_report.trade_id,
                context.order_side,
                context.order_type,
                fill_report.last_qty,
                fill_report.last_px,
                quote_currency,
                fill_report.liquidity_side,
                UUID4::new(),
                fill_report.ts_event,
                fill_report.ts_init,
                false,
                fill_report.venue_position_id,
                Some(fill_report.commission),
                None,
                None,
            );

            if is_bag && is_spread {
                Self::hold_spread_fill(orders, tracking_order_id, event, exec_sender)?;
            } else {
                exec_sender.send(ExecutionEvent::Order(OrderEventAny::Filled(event)))?;

                if commission_timed_out {
                    let execution_id = exec_data.execution.execution_id.clone();
                    orders
                        .lock()?
                        .commission_timeouts
                        .insert(execution_id, CommissionTimeout::Emitted);
                }
            }
        } else {
            let target = if exec_data.execution.perm_id > 0 {
                IbOrderSelector::PermId(exec_data.execution.perm_id)
            } else {
                IbOrderSelector::OrderId(exec_data.execution.order_id)
            };

            Self::hold_fill(
                Some(fill_report),
                commission_timed_out,
                target,
                instrument_id,
                correlated_id,
                orders,
                instrument_provider,
                exec_sender,
                account_id,
                ib_account,
                venue_ctx,
            )?;
        }

        Ok(())
    }

    // Reports a duplicate broker order under its own client order ID. A status showing fills
    // the engine has not received resolves them first, so no fill is inferred from the status.
    #[allow(clippy::too_many_arguments)] // Resolution shares the update stream context.
    fn report_duplicate_order(
        mut report: OrderStatusReport,
        perm_id: i64,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        account_id: AccountId,
        ib_account: Ustr,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> anyhow::Result<()> {
        let client_order_id = duplicate_client_order_id(account_id, perm_id)?;
        report.client_order_id = Some(client_order_id);

        if venue_ctx.is_some()
            && orders
                .lock()?
                .duplicate_fills_unresolved(perm_id, report.filled_qty.as_f64())
        {
            return Self::hold_fill(
                None,
                false,
                IbOrderSelector::PermId(perm_id),
                report.instrument_id,
                Some(client_order_id),
                orders,
                instrument_provider,
                exec_sender,
                account_id,
                ib_account,
                venue_ctx,
            );
        }

        exec_sender.send(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
            report,
        ))))?;
        Ok(())
    }

    // Holds a fill for an order this client does not track while a task resolves the order's
    // details and executions, so the engine creates the order at its full quantity and applies
    // the real fills. Without venue access the fill is forwarded as is.
    #[allow(clippy::too_many_arguments)] // Resolution shares the update stream context.
    fn hold_fill(
        fill: Option<FillReport>,
        commission_timed_out: bool,
        target: IbOrderSelector,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        account_id: AccountId,
        ib_account: Ustr,
        venue_ctx: Option<&NoticeVenueContext>,
    ) -> anyhow::Result<()> {
        let timeout_id = fill
            .as_ref()
            .filter(|_| commission_timed_out)
            .map(|fill| fill.trade_id.to_string());

        let Some(venue_ctx) = venue_ctx else {
            if let Some(fill) = fill {
                exec_sender.send(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
                    fill,
                ))))?;

                if let Some(execution_id) = timeout_id {
                    orders
                        .lock()?
                        .commission_timeouts
                        .insert(execution_id, CommissionTimeout::Emitted);
                }
            }

            return Ok(());
        };

        {
            let mut state = orders.lock()?;
            if let Some(execution_id) = timeout_id {
                state
                    .commission_timeouts
                    .insert(execution_id, CommissionTimeout::OrderRecovery(None));
            }

            if !state.hold_fill(target, fill) {
                return Ok(());
            }
        }

        let client = Arc::clone(&venue_ctx.client);
        let timeout = FILL_HOLD_TIMEOUT.min(Duration::from_secs(venue_ctx.request_timeout_secs));
        let cancellation = venue_ctx.cancellation.child_token();
        let task_orders = orders.clone();
        let instrument_provider = Arc::clone(instrument_provider);
        let task_exec_sender = exec_sender.clone();

        let future = async move {
            tokio::select! {
                result = Self::resolve_held_fills(
                    &client,
                    target,
                    instrument_id,
                    client_order_id,
                    timeout,
                    &task_orders,
                    &instrument_provider,
                    &task_exec_sender,
                    account_id,
                    ib_account,
                ) => {
                    if let Err(e) = result {
                        tracing::error!("Failed to deliver resolved IB order {}: {e}", target.label());
                    }
                }
                () = cancellation.cancelled() => {}
            }
        };

        if let Err(e) = venue_ctx.tasks.spawn(future) {
            tracing::warn!("Forwarding held IB fills after shutdown began: {e}");
            let held = orders
                .lock()?
                .fills_held
                .remove(&target)
                .unwrap_or_default();

            for fill in held {
                Self::forward_held_fill(fill, orders, exec_sender)?;
            }
        }

        Ok(())
    }

    // Emits the order details with all its executions, then any held fill the query missed. A
    // failed or empty query forwards the held fills as plain reports, leaving any discrepancy to
    // position reconciliation.
    #[allow(clippy::too_many_arguments)] // Resolution shares the update stream context.
    pub(super) async fn resolve_held_fills(
        client: &Client,
        target: IbOrderSelector,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        timeout: Duration,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        account_id: AccountId,
        ib_account: Ustr,
    ) -> anyhow::Result<()> {
        let result = tokio::time::timeout(
            timeout,
            Self::order_details_with_fills(
                client,
                target,
                instrument_id,
                account_id,
                ib_account,
                instrument_provider,
                get_atomic_clock_realtime().get_time_ns(),
                orders,
            ),
        )
        .await;
        let held = orders
            .lock()?
            .fills_held
            .remove(&target)
            .unwrap_or_default();

        let resolved = match result {
            Ok(Ok(Some(resolved))) => Some(resolved),
            Ok(Ok(None)) => {
                tracing::warn!(
                    "IB returned no details for order {}; forwarding {} held fills",
                    target.label(),
                    held.len()
                );
                None
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    "Failed to resolve IB order {}; forwarding {} held fills: {e:#}",
                    target.label(),
                    held.len()
                );
                None
            }
            Err(_) => {
                tracing::warn!(
                    "Timed out resolving IB order {}; forwarding {} held fills",
                    target.label(),
                    held.len()
                );
                None
            }
        };

        Self::dispatch_held_fills(resolved, held, target, client_order_id, orders, exec_sender)
    }

    fn dispatch_held_fills(
        resolved: Option<(OrderStatusReport, Vec<FillReport>)>,
        mut held: Vec<FillReport>,
        target: IbOrderSelector,
        client_order_id: Option<ClientOrderId>,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
    ) -> anyhow::Result<()> {
        if let Some((mut report, mut fills)) = resolved {
            if let Some(client_order_id) = client_order_id {
                report.client_order_id = Some(client_order_id);
                for fill in &mut fills {
                    fill.client_order_id = Some(client_order_id);
                }
            }

            let mut state = orders.lock()?;
            if let IbOrderSelector::PermId(perm_id) = target {
                state.observe_duplicate_fills_resolved(perm_id, report.filled_qty.as_f64());
            }

            held.retain(|fill| {
                !fills
                    .iter()
                    .any(|resolved| resolved.trade_id == fill.trade_id)
            });

            let recovered: Vec<_> = fills
                .iter()
                .map(|fill| fill.trade_id.to_string())
                .filter(|id| {
                    matches!(
                        state.commission_timeouts.get(id),
                        Some(CommissionTimeout::OrderRecovery(_))
                    )
                })
                .collect();

            exec_sender.send(ExecutionEvent::Report(ExecutionReport::OrderWithFills(
                Box::new(report),
                fills,
            )))?;

            for execution_id in recovered {
                state
                    .commission_timeouts
                    .insert(execution_id, CommissionTimeout::Recovered);
            }
        }

        for fill in held {
            Self::forward_held_fill(fill, orders, exec_sender)?;
        }

        Ok(())
    }

    fn forward_held_fill(
        mut fill: FillReport,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
    ) -> anyhow::Result<()> {
        let execution_id = fill.trade_id.to_string();
        let mut state = orders.lock()?;
        let timeout = state.commission_timeouts.get_mut(&execution_id);
        let outcome = match timeout.as_deref() {
            Some(CommissionTimeout::OrderRecovery(Some(fee))) => {
                fill.commission = *fee;
                CommissionTimeout::Recovered
            }
            _ => CommissionTimeout::Emitted,
        };

        exec_sender.send(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
            fill,
        ))))?;

        if let Some(timeout @ CommissionTimeout::OrderRecovery(_)) = timeout {
            *timeout = outcome;
        }

        Ok(())
    }

    pub(super) fn update_order_avg_price(
        order_id: i32,
        instrument_id: &InstrumentId,
        avg_fill_price: f64,
        filled: f64,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        orders: &OrderTracker,
    ) -> anyhow::Result<()> {
        if filled <= 0.0 || !parse::should_use_avg_fill_price(avg_fill_price, instrument_id) {
            return Ok(());
        }

        let Some(instrument) = instrument_provider.find(instrument_id) else {
            anyhow::bail!(
                "Cannot update IB order {order_id} average price: instrument {instrument_id} is unavailable"
            );
        };

        let price_magnifier = instrument_provider.get_price_magnifier(instrument_id);
        let converted_avg_price = from_ib_price(avg_fill_price, price_magnifier);
        let avg_px = Price::new(converted_avg_price, instrument.price_precision());

        let mut state = orders.lock()?;

        let order = state.active_orders.get_mut(&order_id).with_context(|| {
            format!("Tracked state not found for Interactive Brokers order {order_id}")
        })?;

        order.avg_px = Some(avg_px);

        Ok(())
    }

    pub(super) async fn handle_whatif_order(
        order_data: &ibapi::orders::OrderData,
        orders: &OrderTracker,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_init: UnixNanos,
        account_id: AccountId,
    ) -> anyhow::Result<()> {
        let Some(client_order_id) = orders
            .lock()?
            .venue_order_id_map
            .get(&order_data.order_id)
            .copied()
        else {
            tracing::debug!(
                "What-if order for unknown order ID: {}",
                order_data.order_id
            );
            return Ok(());
        };

        let instrument_id = Self::get_mapped_instrument_id(order_data.order_id, orders)?
            .map_or_else(
                || Self::resolve_contract_instrument_id(instrument_provider, &order_data.contract),
                Ok,
            )?;

        let (trader_id, strategy_id) =
            Self::get_required_order_actor_ids(order_data.order_id, orders)?;

        let reason_json = serde_json::to_string(&order_data.order_state)
            .unwrap_or_else(|_| format!("whatIf analysis for order {}", order_data.order_id));

        let event = OrderRejected::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            account_id,
            Ustr::from(&reason_json),
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            false,
            None,
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Rejected(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order rejected event: {e}"))?;

        tracing::debug!(
            "What-if analysis completed for order {}: margin change={:?}, commission={:?}",
            client_order_id,
            order_data
                .order_state
                .initial_margin_after
                .and_then(|after| order_data
                    .order_state
                    .initial_margin_before
                    .map(|before| after - before)),
            order_data.order_state.commission
        );

        Ok(())
    }

    pub(super) fn resolve_contract_instrument_id(
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
        contract: &Contract,
    ) -> anyhow::Result<InstrumentId> {
        instrument_provider
            .resolve_instrument_id_for_contract(contract)
            .context("Failed to resolve IBKR contract to instrument ID")
    }
}

#[cfg(test)]
mod tests {
    use ibapi::{
        contracts::Contract,
        orders::{CommissionReport, Order, OrderData, OrderState},
    };
    use nautilus_model::{enums::TimeInForce, types::Price};
    use rstest::rstest;

    use super::*;

    fn open_order_data(order: Order) -> OrderData {
        OrderData {
            order_id: 1,
            contract: Contract::default(),
            order,
            order_state: OrderState::default(),
        }
    }

    #[rstest]
    #[case::limit("LMT", Some(425.25), None, Some("4.2525"), None)]
    #[case::stop_limit("STP LMT", Some(425.25), Some(430.25), Some("4.2525"), Some("4.3025"))]
    #[case::stop("STP", None, Some(430.25), None, Some("4.3025"))]
    fn test_open_order_price_fields_divide_magnified_prices(
        #[case] order_type: &str,
        #[case] limit_price: Option<f64>,
        #[case] aux_price: Option<f64>,
        #[case] expected_price: Option<&str>,
        #[case] expected_trigger: Option<&str>,
    ) {
        let order_data = open_order_data(Order {
            order_type: order_type.to_string(),
            limit_price,
            aux_price,
            ..Default::default()
        });

        let (price, trigger_price) =
            InteractiveBrokersExecutionClient::open_order_price_fields(&order_data, 100, 4);

        assert_eq!(price, expected_price.map(Price::from));
        assert_eq!(trigger_price, expected_trigger.map(Price::from));
    }

    #[rstest]
    fn test_open_order_price_fields_divide_magnified_trailing_trigger() {
        let order_data = open_order_data(Order {
            order_type: "TRAIL".to_string(),
            aux_price: Some(5.25),
            trail_stop_price: Some(481.25),
            ..Default::default()
        });

        let (price, trigger_price) =
            InteractiveBrokersExecutionClient::open_order_price_fields(&order_data, 100, 4);

        assert_eq!(price, None);
        assert_eq!(trigger_price, Some(Price::from("4.8125")));
    }

    #[rstest]
    #[case::fee_recovered(Some("1.25 USD"), None, CommissionTimeout::Recovered)]
    #[case::fee_received_while_held(None, Some(1.75), CommissionTimeout::Recovered)]
    #[case::forwarded_with_zero(None, None, CommissionTimeout::Emitted)]
    #[tokio::test]
    async fn test_held_fill_commission_timeout_tracks_delivery(
        #[case] recovered_fee: Option<&str>,
        #[case] late_fee: Option<f64>,
        #[case] expected_timeout: CommissionTimeout,
    ) {
        let orders = OrderTracker::new(1);
        let account_id = AccountId::from("IB-001");
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let venue_order_id = VenueOrderId::from("17");
        let execution_id = String::from("exec-held");
        let trade_id = TradeId::from(execution_id.as_str());
        let quantity = Quantity::from(3);
        let ts_event = UnixNanos::new(8);
        let ts_init = UnixNanos::new(9);

        let fill = FillReport::new(
            account_id,
            instrument_id,
            venue_order_id,
            trade_id,
            OrderSide::Buy,
            quantity,
            Price::from("75.75"),
            Money::from("0.00 USD"),
            LiquiditySide::Taker,
            None,
            None,
            ts_event,
            ts_init,
            None,
        );

        let resolved = recovered_fee.map(|fee| {
            let report = OrderStatusReport::new(
                account_id,
                instrument_id,
                None,
                venue_order_id,
                OrderSide::Buy.into(),
                OrderType::Market,
                TimeInForce::Day,
                OrderStatus::Filled,
                quantity,
                quantity,
                ts_event,
                ts_event,
                ts_init,
                None,
            );

            let mut recovered = fill.clone();
            recovered.commission = Money::from(fee);
            (report, vec![recovered])
        });

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();

        orders
            .lock()
            .unwrap()
            .commission_timeouts
            .insert(execution_id.clone(), CommissionTimeout::OrderRecovery(None));
        let provider_config = crate::config::InteractiveBrokersInstrumentProviderConfig::default();
        let provider =
            Arc::new(InteractiveBrokersInstrumentProvider::new(provider_config).unwrap());
        let commission_cache = Arc::new(Mutex::new(CommissionCache::new()));
        let pending = Arc::new(Mutex::new(PendingExecutionCache::new()));
        let position_tracker = create_position_tracker();
        let clock = get_atomic_clock_realtime();

        for commission in late_fee.into_iter().chain([parse::PENDING_COMMISSION]) {
            let update = OrderUpdate::CommissionReport(CommissionReport {
                execution_id: execution_id.clone(),
                commission,
                currency: String::from("USD"),
                realized_pnl: None,
                yields: None,
                yield_redemption_date: String::new(),
            });

            InteractiveBrokersExecutionClient::handle_order_update(
                &update,
                &orders,
                &provider,
                &sender,
                clock,
                account_id,
                Ustr::from("001"),
                &commission_cache,
                &pending,
                &position_tracker,
                None,
            )
            .await
            .unwrap();
        }

        InteractiveBrokersExecutionClient::dispatch_held_fills(
            resolved,
            vec![fill],
            IbOrderSelector::OrderId(17),
            None,
            &orders,
            &sender,
        )
        .unwrap();

        let event = receiver.try_recv().unwrap();
        match (recovered_fee, event) {
            (Some(fee), ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills))) => {
                let [fill] = fills.as_slice() else {
                    panic!("expected one recovered fill");
                };

                assert_eq!(report.venue_order_id, venue_order_id);
                assert_eq!(fill.trade_id, trade_id);
                assert_eq!(fill.commission, Money::from(fee));
            }
            (None, ExecutionEvent::Report(ExecutionReport::Fill(fill))) => {
                assert_eq!(fill.trade_id, trade_id);
                assert_eq!(
                    fill.commission,
                    Money::new(late_fee.unwrap_or(0.0), Currency::USD())
                );
            }
            (_, event) => panic!("unexpected execution event {event:?}"),
        }

        assert!(receiver.try_recv().is_err());
        assert!(commission_cache.lock().is_empty());
        assert_eq!(
            orders
                .lock()
                .unwrap()
                .commission_timeouts
                .get(&execution_id),
            Some(&expected_timeout),
        );
    }
}
