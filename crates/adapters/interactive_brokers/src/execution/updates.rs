// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Interactive Brokers order and execution update handling.

mod cancels;
mod fills;
mod held_fills;
mod notices;
mod open_orders;
mod presence;
mod recovery;
mod rejections;
mod status;
mod terminal_recovery;
mod unconfirmed;

use std::{fmt::Display, future::Future};

use futures_util::FutureExt;
use ibapi::{
    notices::{CancelReply, NoticeEvent, RestoredOutages, TwsLink},
    orders::CommissionAndFeesReport,
    subscriptions::Gap,
};
use parking_lot::MutexGuard;

use self::{
    presence::CheckKind,
    recovery::{OrderSnapshot, RecoveryState, recovery_socket_changed},
};
pub(super) use self::{
    recovery::link_held_since, terminal_recovery::terminal_resolver_deadline,
    unconfirmed::read_client_orders,
};
use super::{
    core::*,
    fill_matcher::{Fill, ReportMatch, is_pending},
    incarnations::duplicate_client_order_id,
    order_state::{CancelWhenWorked, UNCONFIRMED_CANCEL_REASON},
    unconfirmed_orders::{
        Action as UnconfirmedAction, CleanupMissCause, Effect as UnconfirmedEffect,
        Event as UnconfirmedEvent, Link as UnconfirmedLink, Listing,
        NoticeIs as UnconfirmedNoticeIs, OrderFacts, OrderRead, ReplyIs as UnconfirmedReplyIs,
        Report, Request as UnconfirmedRequest, SESSION_LINK_WAIT,
        TaskEvent as UnconfirmedTaskEvent, TrackerEvent as UnconfirmedTrackerEvent,
        Tws as UnconfirmedTws,
    },
};
use crate::{
    common::{
        consts::{
            CONNECTIVITY_RESTORED_DATA_KEPT_CODE, CONNECTIVITY_RESTORED_DATA_LOST_CODE,
            ORDER_UPDATE_BIND_RETRY_DELAY_SECS, ORDER_UPDATE_REBIND_DELAY_SECS,
        },
        enums::{IbOrderStatus, IbOrderType},
    },
    execution::{
        parse::{self, ListedOutcome},
        transform::from_ib_price,
    },
};

const COMMISSION_REPORT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often executions waiting for their commission report are checked against
/// [`COMMISSION_REPORT_TIMEOUT`].
const COMMISSION_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// How long the completed orders are read again for an accepted order IB lists nowhere after a
/// venue notice. On paper TWS, an order rejected after acceptance left the open orders within
/// 50 ms of its Inactive status and appeared in the completed orders about 200 ms after it.
const COMPLETED_LOOKUP_WITHIN_ACCEPTED: Duration = Duration::from_secs(3);

const INACTIVE_NOTICE_CHECK_INTERVAL: Duration = Duration::from_millis(50);

const INACTIVE_REASON: &str = "IB reported order as inactive";

/// Why [`ExecutionSession::process_order_update_stream`] returned.
#[derive(Debug)]
pub(super) enum OrderUpdateStreamOutcome {
    /// The stream yielded `None`.
    Ended,
    /// The stream yielded an error, which in ibapi ends it.
    Error(ibapi::Error),
}

/// Why [`ExecutionSession::run_order_update_stream`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
#[derive(Clone)]
pub(super) struct NoticeVenueContext {
    pub(super) client: Arc<Client>,
    pub(super) request_timeout_secs: u64,
    pub(super) fetch_all_open_orders: bool,
    pub(super) cancellation: CancellationToken,
    pub(super) tasks: TaskSpawner,
    pub(super) recovery: Arc<Mutex<RecoveryState>>,
}

impl InteractiveBrokersExecutionClient {
    /// Starts the order update subscription stream.
    ///
    /// # Errors
    ///
    /// Returns an error if starting the subscription fails.
    pub(super) async fn start_order_updates_since(
        &self,
        startup_outages: RestoredOutages,
    ) -> anyhow::Result<()> {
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

        let fill_matcher = Arc::clone(&self.fill_matcher);
        let session_established = Arc::clone(&self.session_established);
        let tasks = self
            .session_tasks
            .spawner()
            .context("failed to acquire IB execution session task spawner")?;
        let cancellation_token = tasks.cancellation_token();

        let session = self.session(Some(NoticeVenueContext {
            client: client.as_arc().clone(),
            request_timeout_secs: self.config.request_timeout,
            fetch_all_open_orders: self.config.fetch_all_open_orders,
            cancellation: tasks.cancellation_token(),
            tasks: tasks.clone(),
            recovery: Arc::new(Mutex::new(RecoveryState {
                restored_outages: Some(startup_outages),
                ..RecoveryState::default()
            })),
        }));
        let unconfirmed_orders = {
            let session = session.clone();
            let client = Arc::clone(client.as_arc());
            let cancellation = tasks.cancellation_token();
            async move {
                let read = || {
                    let client = Arc::clone(&client);
                    async move { read_client_orders(&client, timeout_dur).await }
                };
                let cancel = |order_id: i32| {
                    let client = Arc::clone(&client);
                    async move {
                        tokio::time::timeout(timeout_dur, client.cancel_order(order_id))
                            .await
                            .context("timed out cancelling the order")?
                            .map(drop)?;
                        Ok(())
                    }
                };
                let link = || UnconfirmedLink::of(&client.link_state());
                tokio::select! {
                    () = session.run_unconfirmed_orders(read, cancel, link) => {}
                    () = cancellation.cancelled() => {}
                }
            }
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
        let update_session = session.clone();
        let future = async move {
            let outcome = update_session
                .run_order_update_stream(
                    subscription,
                    bind,
                    is_client_alive,
                    cancellation_token,
                    RebindDelays::from_consts(),
                    &fill_matcher,
                )
                .await;

            update_session.drop_unpaired_fills(&fill_matcher);

            if outcome == OrderUpdateLoopOutcome::TransportShutdown {
                log::error!("IB transport shut down; execution client is disconnected");
                session_established.store(false, Ordering::Relaxed);
            }
        };

        self.start_global_notices(session, &tasks)?;

        tasks
            .spawn(future)
            .context("failed to register IB order update task")?;
        tasks
            .spawn(unconfirmed_orders)
            .context("failed to register IB unconfirmed orders task")?;

        log::debug!("IB order update stream subscription started");

        Ok(())
    }

    fn start_global_notices(
        &self,
        session: ExecutionSession,
        tasks: &TaskSpawner,
    ) -> anyhow::Result<()> {
        let client = self.ib_client.as_ref().context("IB client not connected")?;
        let mut notices = client.notice_stream();
        session.recover_after_startup();

        let session_established = Arc::clone(&self.session_established);
        let cancellation_token = tasks.cancellation_token();

        let future = async move {
            loop {
                tokio::select! {
                    () = cancellation_token.cancelled() => return,
                    notice = notices.next() => {
                        let Some(notice) = notice else {
                            log::warn!(
                                "IB global notice stream ended; execution client is disconnected"
                            );
                            session_established.store(false, Ordering::Relaxed);
                            return;
                        };

                        if let Err(e) =
                            session.handle_notice_event(&notice, session.clock.get_time_ns())
                        {
                            log::error!("Error handling global IB notice: {e}");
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
}

impl ExecutionSession {
    /// Drives `process_order_update_stream` over `initial`, then over every stream `bind`
    /// hands out after the previous one ended or errored. A dropped stream is re-bound after
    /// `delays.after_stream`, a failed bind retried after `delays.after_bind_failure`. Each
    /// re-bind starts a recovery of the active orders, whose updates TWS may have sent while no
    /// stream was bound.
    /// Returns when `cancel` fires or the transport shuts down, see
    /// [`OrderUpdateLoopOutcome`]; `is_client_alive` decides whether a plain end means the
    /// transport shut down.
    pub(super) async fn run_order_update_stream<S, B, F, L>(
        &self,
        initial: S,
        mut bind: B,
        is_client_alive: L,
        cancel: CancellationToken,
        delays: RebindDelays,
        fill_matcher: &Arc<Mutex<FillMatcher>>,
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
                outcome = self.process_order_update_stream(&mut subscription, fill_matcher) => outcome,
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
                OrderUpdateStreamOutcome::Ended => log::warn!(
                    "IB order update stream ended; re-binding in {:?}",
                    delays.after_stream
                ),
                OrderUpdateStreamOutcome::Error(e) => log::error!(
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
                            log::warn!("IB order update stream bind failed: {e:#}");
                            return OrderUpdateLoopOutcome::TransportShutdown;
                        }
                        log::warn!(
                            "IB order update stream bind failed: {e:#}; retrying in {:?}",
                            delays.after_bind_failure
                        );

                        if !sleep_or_cancel(delays.after_bind_failure, &cancel).await {
                            return OrderUpdateLoopOutcome::Canceled;
                        }
                    }
                }
            };
            log::info!("IB order update stream re-bound");
            self.recover_after_order_stream_gap(false);
        }
    }

    pub(super) async fn process_order_update_stream<S>(
        &self,
        subscription: &mut S,
        fill_matcher: &Arc<Mutex<FillMatcher>>,
    ) -> OrderUpdateStreamOutcome
    where
        S: futures_util::Stream<Item = Result<SubscriptionItem<OrderUpdate>, ibapi::Error>> + Unpin,
    {
        let mut commission_timeout = tokio::time::interval_at(
            tokio::time::Instant::now() + COMMISSION_FLUSH_INTERVAL,
            COMMISSION_FLUSH_INTERVAL,
        );
        let mut inactive_timeout = tokio::time::interval_at(
            tokio::time::Instant::now() + INACTIVE_NOTICE_CHECK_INTERVAL,
            INACTIVE_NOTICE_CHECK_INTERVAL,
        );
        let mut executions_without_currency = AHashSet::new();
        let mut sync_requests = self.orders.update_sync.requests.try_lock().ok();

        loop {
            tokio::select! {
                item = subscription.next() => {
                    if let Some(outcome) =
                        Box::pin(self.handle_stream_item(item, fill_matcher)).await
                    {
                        return outcome;
                    }
                }
                Some(handled) = async { sync_requests.as_mut()?.recv().await } => {
                    // Every update received before the request is on the subscription by now.
                    // Without the task budget, a queued update never reads as not yet there
                    while let Some(item) = tokio::task::unconstrained(subscription.next()).now_or_never() {
                        if let Some(outcome) =
                            Box::pin(self.handle_stream_item(item, fill_matcher)).await
                        {
                            return outcome;
                        }
                    }
                    // The caller can have given up
                    let _ = handled.send(());
                }
                _ = commission_timeout.tick() => {
                    if let Err(e) = self
                        .flush_executions_without_commission(
                            fill_matcher,
                            &mut executions_without_currency,
                            std::time::Instant::now(),
                        )
                        .await
                    {
                        log::error!("Error flushing IB executions without commission: {e}");
                    }
                }
                _ = inactive_timeout.tick() => {
                    if let Err(e) =
                        self.flush_inactive_orders_without_notice(self.clock.get_time_ns())
                    {
                        log::error!("Error flushing IB inactive orders without notice: {e}");
                    }
                }
            }
        }
    }

    // Handles the next item of the order update stream, returning how the stream ended when it
    // did
    async fn handle_stream_item(
        &self,
        item: Option<Result<SubscriptionItem<OrderUpdate>, ibapi::Error>>,
        fill_matcher: &Arc<Mutex<FillMatcher>>,
    ) -> Option<OrderUpdateStreamOutcome> {
        let Some(item) = item else {
            return Some(OrderUpdateStreamOutcome::Ended);
        };

        match item {
            Ok(SubscriptionItem::Data(update)) => {
                if let Err(e) = Box::pin(self.handle_order_update(&update, fill_matcher)).await {
                    log::error!("Error handling order update: {e}");
                }
            }
            // A lag means order frames were dropped, so the active orders are queried as after a
            // reconnect
            Ok(SubscriptionItem::Gap(gap)) => {
                if matches!(gap, Gap::Lagged { .. }) {
                    log::warn!("IB order updates were dropped, recovering: {gap}");
                }
                self.recover_after_order_stream_gap(matches!(gap, Gap::Reconnected));
            }
            // ibapi broadcasts a 1104 on the global notice stream too, whose handler takes it
            Ok(SubscriptionItem::Notice(notice))
                if notice.code == ibapi::notices::ORDER_CREATION_PENDING_CODE => {}
            Ok(SubscriptionItem::Notice(notice)) => {
                if let Err(e) = self.handle_order_notice(&notice, self.clock.get_time_ns()) {
                    log::error!("Error handling IB order update notice: {e}");
                }
            }
            // A decode error ends the ibapi subscription; the next poll would only yield
            // `None`. Hand the reason to the caller.
            Err(e) => return Some(OrderUpdateStreamOutcome::Error(e)),
        }
        None
    }

    pub(super) async fn handle_order_update(
        &self,
        update: &OrderUpdate,
        fill_matcher: &Arc<Mutex<FillMatcher>>,
    ) -> anyhow::Result<()> {
        let ts_init = self.clock.get_time_ns();

        match update {
            OrderUpdate::OrderBound(binding) => {
                self.orders.lock()?.observe_order_binding(binding);
            }

            OrderUpdate::OrderStatus(status) => {
                Box::pin(self.handle_order_status(status, ts_init)).await?;
            }
            OrderUpdate::ExecutionData(exec_data) => {
                if !self.execution_in_account(exec_data)? {
                    return Ok(());
                }
                let ts_event = parse::parse_execution_time(&exec_data.execution.time)
                    .unwrap_or_else(|_| self.clock.get_time_ns());
                self.orders
                    .lock()?
                    .streamed_executions
                    .insert(exec_data.execution.execution_id.clone(), ts_event);

                if self.orders.lock()?.pending_creation_raw_id_ambiguous(
                    exec_data.execution.client_id,
                    exec_data.execution.order_id,
                    exec_data.execution.perm_id,
                ) {
                    return Ok(());
                }
                self.orders
                    .lock()?
                    .record_execution_seen(&exec_data.execution);
                self.execution_context(exec_data)?;
                let execution_id = exec_data.execution.execution_id.clone();
                log::debug!(
                    "Received IB execDetails execution_id={execution_id} order_id={} \
                     contract_id={} local_symbol={} security_type={:?} side={:?} shares={} \
                     price={} cumulative_quantity={} average_price={}",
                    exec_data.execution.order_id,
                    exec_data.contract.contract_id,
                    exec_data.contract.local_symbol,
                    exec_data.contract.security_type,
                    exec_data.execution.side,
                    exec_data.execution.shares,
                    exec_data.execution.price,
                    exec_data.execution.cumulative_quantity,
                    exec_data.execution.average_price,
                );
                let paired = fill_matcher.lock().push_execution(exec_data.clone());
                let Some(fill) = paired else {
                    log::debug!(
                        "Buffering execution data {execution_id} until commission report arrives"
                    );
                    return Ok(());
                };

                self.handle_paired_execution(fill, ts_init).await?;
            }
            OrderUpdate::CommissionAndFeesReport(commission) => {
                log::debug!(
                    "Received IB commissionReport execution_id={} commission={} currency={}",
                    commission.execution_id,
                    commission.commission_and_fees,
                    commission.currency,
                );

                let report_match = fill_matcher.lock().push_report(commission.clone());
                let fill = match report_match {
                    ReportMatch::Paired(fill) => fill,
                    ReportMatch::Waiting | ReportMatch::ComboPending => return Ok(()),
                    ReportMatch::Pending(report) => {
                        log::warn!(
                            "IB commissionReport for execution {} has the pending fee -1.0 and is not applied; without a real report within 5 seconds the fill goes out with zero commission",
                            report.execution_id
                        );
                        self.orders
                            .lock()?
                            .pending_commission_reports
                            .add(report.execution_id);
                        return Ok(());
                    }
                    // The fill was emitted at zero commission. An emitted fill cannot be amended,
                    // but one still held for its contract or its order can
                    ReportMatch::Late(report) => {
                        if self.apply_late_commission(&report)? {
                            log::warn!(
                                "IB commissionReport for execution {} arrived after its fill was emitted with zero commission; {} {} applied to the fill that is still held",
                                report.execution_id,
                                report.commission_and_fees,
                                report.currency,
                            );
                        } else {
                            log::warn!(
                                "IB commissionReport for execution {} arrived after its fill was emitted with zero commission; {} {} not applied because no fill of the execution is held",
                                report.execution_id,
                                report.commission_and_fees,
                                report.currency,
                            );
                        }
                        return Ok(());
                    }
                    ReportMatch::Duplicate(report) => {
                        log::debug!(
                            "Ignoring repeated IB commissionReport for execution {}",
                            report.execution_id
                        );
                        return Ok(());
                    }
                };

                self.handle_paired_execution(fill, ts_init).await?;
            }
            OrderUpdate::OpenOrder(order_data) => {
                // The frames answering a what-if order reach this stream too; the submit that
                // sent it reads them from its own reply
                if order_data.order.what_if {
                    log::debug!(
                        "Ignoring IB what-if open order frame for order {}",
                        order_data.order.order_id
                    );
                    return Ok(());
                }

                // TWS echoes a combo order before its first execution, so the matcher can
                // assemble each combo fill from the combo-level and leg executions
                if !order_data.contract.combo_legs.is_empty() {
                    fill_matcher
                        .lock()
                        .add_combo(order_data.order.perm_id, &order_data.contract.combo_legs);
                }

                if !InteractiveBrokersExecutionClient::is_active_open_order(&order_data.order) {
                    log::debug!(
                        "Ignoring deactivated open order: order_id={}, order_ref={}",
                        order_data.order.order_id,
                        order_data.order.order_ref
                    );
                    return Ok(());
                }

                anyhow::ensure!(
                    !order_data.order.account.is_empty(),
                    "IB open order {} has no account identity",
                    order_data.order.order_id
                );

                if order_data.order.account != self.ib_account {
                    return Ok(());
                }

                let restored = self.orders.lock()?.take_cancel_when_worked(order_data);

                if let Some(client_order_id) = restored {
                    let order_id = order_data.order.order_id;
                    log::warn!(
                        "TWS works IB order ID {order_id}, whose cancel it had not confirmed, so the cancel goes out again"
                    );
                    let cancel = CancelWhenWorked::new(self.orders.clone(), client_order_id);
                    self.spawn_cancel_again(order_id, Some(cancel));
                }

                let mut normalized_order = order_data.clone();
                let correlation = self.open_order_correlation(order_data)?;

                let sibling = {
                    let mut state = self.orders.lock()?;
                    let client_id = order_data.order.client_id;
                    let order_id = order_data.order.order_id;
                    let perm_id = order_data.order.perm_id;
                    let shared_raw_route = client_id == state.client_id
                        && perm_id <= 0
                        && state.order_notice_route_ambiguous(order_id);
                    if state.pending_creation_raw_id_ambiguous(client_id, order_id, perm_id) {
                        return Ok(());
                    }

                    if shared_raw_route {
                        return self.confirm_shared_route_modify(
                            &mut state,
                            order_data,
                            &correlation,
                            ts_init,
                        );
                    }

                    if let OrderCorrelation::Tracked { order_id, context } = &correlation
                        && !state.accept_pending_creation_evidence(
                            *order_id,
                            context,
                            order_data.order.client_id,
                            order_data.order.order_id,
                            order_data.order.perm_id,
                            Report::OpenOrder(order_data.order_state.status.clone()),
                        )
                    {
                        return Ok(());
                    }
                    state.observe_order_data(order_data, self.account_id, false)?
                };

                if let Some(parent) = sibling {
                    let snapshot = self
                        .orders
                        .lock()?
                        .incarnation_data(order_data.order.perm_id)
                        .cloned()
                        .unwrap_or_else(|| order_data.clone());
                    let order_data = &snapshot;
                    let report = parse::parse_order_data_to_report(
                        order_data,
                        false,
                        parent.instrument_id,
                        self.account_id,
                        &self.instrument_provider,
                        ts_init,
                    )?;
                    self.report_duplicate_order(report, order_data.order.perm_id)?;
                    self.orders.lock()?.archive_finished_groups();
                    return Ok(());
                }

                let OrderCorrelation::Tracked { order_id, context } = correlation else {
                    return Ok(());
                };
                normalized_order.order.order_id = order_id;

                if order_data.order_state.status == OrderStatusKind::ApiPending
                    && let Some(order) = self.orders.lock()?.active_orders.get_mut(&order_id)
                {
                    order.api_pending_seen = true;
                }

                let order_data = &normalized_order;
                let status_str = order_data.order_state.status.as_str();
                let client_order_id = context.client_order_id;
                log::debug!(
                    "Received open order: order_id={}, status={}, order_ref={}",
                    order_data.order.order_id,
                    status_str,
                    order_data.order.order_ref
                );

                if IbOrderStatus::try_from(&order_data.order_state.status)
                    .is_ok_and(IbOrderStatus::is_accepted)
                {
                    let mut state = self.orders.lock()?;
                    let Some(order) = state.active_orders.get_mut(&order_id).filter(|order| {
                        order.client_order_id == client_order_id && order.terminal_pending.is_none()
                    }) else {
                        return Ok(());
                    };

                    // Hold the echo until the order has an acknowledgement
                    if order.acknowledged {
                        self.emit_order_updated_from_open_order(order_data, order, ts_init)?;
                    } else {
                        order.deferred_open_order = Some(order_data.clone());
                    }
                }
            }
        }

        Ok(())
    }
}
