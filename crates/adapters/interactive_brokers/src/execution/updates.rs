// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Interactive Brokers order and execution update handling.

use std::{fmt::Display, future::Future};

use futures_util::FutureExt;
use ibapi::{
    notices::{CancelReply, NoticeEvent, RestoredOutages, TwsLink},
    orders::CommissionAndFeesReport,
    subscriptions::Gap,
};
use parking_lot::MutexGuard;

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

/// What a presence check does besides inferring a terminal event from what IB lists.
#[derive(Clone, Copy, Debug, Default)]
struct CheckKind {
    /// Accept an unaccepted order IB lists working.
    accept_listed: bool,
    /// A notice says TWS holds the new order for a precaution, which a listing of it as
    /// `ApiPending` confirms.
    precaution: bool,
    /// A terminal status started it, so it reads the completed orders for a while and runs
    /// whatever started a check of the order lately.
    terminal: bool,
    /// It repeats a check of the same status that failed.
    retry: bool,
    /// A cancelled status started it, so a completed record that says the order was rejected still
    /// gives `OrderCanceled`.
    canceled: bool,
    /// An explicit cancel refusal settles the cancel if both order lists omit it.
    cancel_refused: bool,
    /// A refusal that can mean nothing but the order, which TWS has not worked, started it, so
    /// the order is rejected while TWS's lost link leaves IB's lists unreadable.
    refused: bool,
}

/// What a status frame means for its order, read with the context before the frame.
struct StatusRead {
    meaning: Option<OrderMeaning>,
    /// The status equals the last one in kind, `why_held`, and filled quantity, and the check
    /// that read it did not fail, so it is only logged.
    repeated: bool,
    /// The status equals the last one, but the check that read it failed, so it is read again.
    retry: bool,
    /// The last status held the order `Inactive` for a short-sale locate.
    locate_before: bool,
    /// The request open for the order before the frame.
    request: Option<OrderRequest>,
}

/// How long after a presence check without a rejection reason started for an order another one
/// is held back, as the repeated notices of one order, and the checks' own reads, can each
/// start one. A policy.
const PRESENCE_CHECK_COOLDOWN: Duration = Duration::from_secs(5);

/// How often executions waiting for their commission report are checked against
/// [`COMMISSION_REPORT_TIMEOUT`].
const COMMISSION_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// How long after a Filled status the order's fills may still be missing before it is recovered
/// from its executions: an execution that arrived up to 2 s after the status has gone out by then,
/// with its commission report or after the commission wait and the flush tick.
const FILLED_EXECUTIONS_WAIT: Duration = Duration::from_secs(
    COMMISSION_REPORT_TIMEOUT.as_secs() + COMMISSION_FLUSH_INTERVAL.as_secs() + 2,
);

/// Longest a fill for an untracked order waits for the order details. It stays below the live
/// node's default `position_check_threshold_ms` of 5 seconds, so the continuous position check
/// cannot dispatch the held fill as an orderless fill first.
const FILL_HOLD_TIMEOUT: Duration = Duration::from_secs(3);

/// How long the completed orders are read again for an accepted order IB lists nowhere after a
/// venue notice. On paper TWS, an order rejected after acceptance left the open orders within
/// 50 ms of its Inactive status and appeared in the completed orders about 200 ms after it.
const COMPLETED_LOOKUP_WITHIN_ACCEPTED: Duration = Duration::from_secs(3);

/// How long a Filled-status resolver takes when one other holder of the recovery lock is ahead of
/// it: [`FILLED_EXECUTIONS_WAIT`], that holder's hold of the lock, then its own. Each hold counts
/// a snapshot read, the retry's [`COMPLETED_LOOKUP_WITHIN_ACCEPTED`] wait, and the retry read,
/// each read within `request_timeout`. Further holders ahead (resolvers, order query retries,
/// scheduled terminal retries, a queued pass) and a retry scheduled after a failed read are not
/// counted.
pub(super) const fn terminal_resolver_deadline(request_timeout: Duration) -> Duration {
    let lock_hold = request_timeout
        .saturating_mul(2)
        .saturating_add(COMPLETED_LOOKUP_WITHIN_ACCEPTED);
    FILLED_EXECUTIONS_WAIT.saturating_add(lock_hold.saturating_mul(2))
}

/// How long an order IB reports Inactive before accepting it waits for the rejection notice
/// that names the reason. On paper TWS the 201 notice followed the Inactive status by 4-19 ms
/// for orders refused at entry, by 28 ms for a FOK order on IDEALPRO, and by 697 ms for a
/// BTC/USD order on PAXOS, which the crypto venue refuses after the Inactive status.
const INACTIVE_NOTICE_TIMEOUT: Duration = Duration::from_secs(3);

const INACTIVE_NOTICE_CHECK_INTERVAL: Duration = Duration::from_millis(50);

const INACTIVE_REASON: &str = "IB reported order as inactive";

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
pub(super) async fn read_client_orders(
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

/// Returns the level the adapter logs an informational notice at. ibapi already logs each
/// notice without a request ID, such as 2100 after an account updates snapshot ends, when it
/// broadcasts it on the notice stream.
fn informational_notice_log_level(notice: &Notice) -> log::Level {
    if notice.request_id.is_none() {
        log::Level::Debug
    } else {
        log::Level::Warn
    }
}

// The order a fill of an untracked order waits for: IB's permanent ID when it has one
fn held_fill_target(execution: &ibapi::orders::Execution) -> IbOrderSelector {
    if execution.perm_id > 0 {
        IbOrderSelector::PermId(execution.perm_id)
    } else {
        IbOrderSelector::OrderId(execution.order_id)
    }
}

/// Whether a notice for an untracked order ID is a rejection of an order this client does not
/// know. IB follows a what-if analysis it refuses, or answers with a suggested size, with a 201
/// on the analysis's order ID, which the analysis already reads. A 201 can also arrive after
/// the order was rejected as inactive without a notice.
fn is_unknown_order_rejection(notice: &Notice, what_if: bool, terminal: bool) -> bool {
    notice.category() == NoticeCategory::OrderRejection && !what_if && !terminal
}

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

/// One recovery task with separate pending requests for stream gaps and link restores.
#[derive(Debug, Default)]
pub(super) struct RecoveryState {
    running: bool,
    stream_pending: Option<u64>,
    link_restore_pending: Option<u64>,
    /// Starts at the outage count sampled before the startup open-order read.
    /// Advances when a pass covering the new count is scheduled or guaranteed to follow.
    /// A later link loss can still prevent the pass from sending its requests.
    restored_outages: Option<RestoredOutages>,
    startup_reconnect: Option<(u64, StartupReconnect)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupReconnect {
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
    fn execution_in_account(&self, exec_data: &ExecutionData) -> anyhow::Result<bool> {
        anyhow::ensure!(
            !exec_data.execution.account.is_empty(),
            "IB execution {} has no account identity",
            exec_data.execution.execution_id
        );
        Ok(exec_data.execution.account == self.ib_account)
    }

    fn execution_context(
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

    pub(super) async fn flush_executions_without_commission(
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
    pub(super) fn drop_unpaired_fills(&self, fill_matcher: &Arc<Mutex<FillMatcher>>) {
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

    // TWS does not replay the order updates it sent while ibapi reconnected the transport or
    // while no order update stream was bound, so one task queries IB for every active order, one
    // order at a time
    // Rejects with a generic reason each unaccepted order IB reported Inactive whose rejection
    // notice has not arrived within `INACTIVE_NOTICE_TIMEOUT`.
    pub(super) fn flush_inactive_orders_without_notice(
        &self,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let expired: Vec<(i32, TrackedOrder)> = self
            .orders
            .lock()?
            .active_orders
            .iter()
            .filter(|(_, order)| {
                order.terminal_pending.is_none()
                    && !order.acknowledged
                    && order
                        .inactive_since
                        .is_some_and(|since| since.elapsed() >= INACTIVE_NOTICE_TIMEOUT)
            })
            .map(|(order_id, order)| (*order_id, order.clone()))
            .collect();

        for (order_id, order) in expired {
            let mut state = self.orders.lock()?;
            if state.is_terminal_order(order_id) {
                continue;
            }
            self.reject_and_evict(&mut state, order_id, INACTIVE_REASON, ts_init)?;
            log::warn!(
                "Order {} rejected: {INACTIVE_REASON} (no rejection notice within {INACTIVE_NOTICE_TIMEOUT:?})",
                order.client_order_id
            );
        }

        Ok(())
    }

    fn recover_after_startup(&self) {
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

    fn recover_after_order_stream_gap(&self, reconnected: bool) {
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

    fn apply_recovered_order(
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

        if acknowledged || report.filled_qty.is_positive() {
            self.emit_order_accepted_if_needed(ib_order_id, report.venue_order_id, report.ts_init)?;
        }

        let mut state = self.orders.lock()?;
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

    fn publish_terminal_recovery(&self, order_id: i32, exhausted: bool) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;
        self.publish_terminal_locked(&mut state, order_id, exhausted)
    }

    pub(super) fn publish_terminal_locked(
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
    pub(super) fn merge_terminal_report(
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

    fn refresh_terminal_recovery(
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

    pub(super) async fn retry_terminal_recovery(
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

    // The events of ibapi's global notice stream: a TWS notice, or an event the client observed
    pub(super) fn handle_notice_event(
        &self,
        event: &NoticeEvent,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        match event {
            NoticeEvent::Notice(notice) => {
                self.handle_order_notice(notice, ts_init)?;

                if matches!(
                    notice.code,
                    CONNECTIVITY_RESTORED_DATA_LOST_CODE | CONNECTIVITY_RESTORED_DATA_KEPT_CODE
                ) {
                    self.recover_after_link_restore(false);
                }
                Ok(())
            }
            // The order update stream recovers orders after a transport reconnect
            NoticeEvent::Gap(gap @ Gap::Reconnected) => {
                self.step_unconfirmed_link()?;
                log::info!("IB transport reconnected: {gap}");
                Ok(())
            }
            // A lost notice can be the 1104 that names an order
            NoticeEvent::Gap(gap @ Gap::Lagged { .. }) => {
                log::error!("Received IB client event: {gap}");
                self.recover_after_link_restore(true);
                self.hand_over_pending_creation_orders(ts_init, "IB notices were lost")
            }
            NoticeEvent::Gap(gap) => {
                log::info!("IB client event: {gap}");
                Ok(())
            }
            // ibapi dropped a frame it could not decode, a sign the stream lost its framing
            NoticeEvent::DroppedFrame(frame) => {
                log::error!("IB client dropped a frame it could not handle: {frame}");
                Ok(())
            }
        }
    }

    fn recover_after_link_restore(&self, lagged: bool) {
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

    pub(super) fn handle_order_notice(
        &self,
        notice: &Notice,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let notice_is = UnconfirmedNoticeIs::of(notice);

        if notice_is == UnconfirmedNoticeIs::NamedPending {
            let Some(order_ids) = notice.pending_order_ids() else {
                return self.hand_over_pending_creation_orders(
                    ts_init,
                    &format!("Cannot read the order IDs of IB notice {notice}"),
                );
            };
            let tracked = self.step_unconfirmed_named(ts_init, |state| {
                order_ids
                    .into_iter()
                    .filter_map(|order_id| {
                        state
                            .active_orders
                            .get(&order_id)
                            .filter(|order| !order.keeps_unconfirmed_cancel())
                            .map(|order| (order_id, order.client_order_id))
                    })
                    .collect()
            })?;
            let mut state = self.orders.lock()?;

            for order_id in &tracked {
                if let Some(order) = state.active_orders.get_mut(order_id) {
                    order.note_notice(None);
                }
            }
            drop(state);
            log::warn!("IB has yet to create orders {tracked:?}: {notice}");
            return Ok(());
        }

        // ibapi applied the notice to its link state before delivering it
        if notice_is == UnconfirmedNoticeIs::Link {
            self.step_unconfirmed_link()?;
        }

        let Some(order_id) = notice.request_id else {
            Self::log_requestless_notice(notice);
            return Ok(());
        };

        // The notice ends the request it settles, and the meaning it has for the order is read
        // before it does
        let meaning = self.note_routed_notice(notice, order_id)?;

        let (order, what_if, terminal_client_order_id) = {
            let state = self.orders.lock()?;
            (
                state
                    .active_orders
                    .get(&order_id)
                    .filter(|order| order.terminal_pending.is_none())
                    .cloned(),
                state.what_if_order_ids.contains(&order_id),
                state
                    .active_orders
                    .get(&order_id)
                    .filter(|order| order.terminal_pending.is_some())
                    .or_else(|| state.terminal_orders.get(&order_id))
                    .map(|order| order.client_order_id),
            )
        };

        // A what-if analysis goes out under its tracked order's ID and reads its own notices
        let Some(order) = order.filter(|_| !what_if) else {
            return self.handle_untracked_order_notice(
                notice,
                order_id,
                what_if,
                terminal_client_order_id,
                ts_init,
            );
        };

        // Request errors need a presence check even when IB last held the order for a locate
        if meaning == Some(OrderMeaning::Unsettled)
            && order.locate_held()
            && notice.category() != NoticeCategory::RequestError
        {
            return self.handle_locate_order_notice(notice, notice_is, &order, order_id, ts_init);
        }

        let Some(meaning) = meaning else {
            Self::log_unrelated_notice(notice);
            return Ok(());
        };
        let client_order_id = order.client_order_id;

        match meaning {
            OrderMeaning::ModifyRefused { .. } => {
                self.emit_modify_rejected(&order, order_id, notice.message.as_str(), ts_init)?;
            }
            OrderMeaning::CancelRefused(_) => {
                return self.handle_cancel_refusal_notice(
                    notice,
                    order_id,
                    client_order_id,
                    ts_init,
                );
            }
            // The 202 of an order still tracked after a `Cancelled` status the library could not
            // read, a held order's discard or a cancel the status's check may have missed, cancels
            // it. It names no permanent ID, and a cleanup cancel's raw ID can be shared
            OrderMeaning::Cancelled { .. } => {
                let perm_id = order
                    .last_status
                    .as_ref()
                    .map(|status| status.perm_id)
                    .filter(|&perm_id| perm_id > 0);
                return self.confirm_order_canceled(order_id, perm_id, ts_init);
            }
            OrderMeaning::Rejected { .. } if order.acknowledged => {
                self.check_accepted_order_after_notice(notice, &order, order_id, false, ts_init);
            }
            OrderMeaning::Rejected { .. } => {
                self.reject_tracked_order(
                    order_id,
                    client_order_id,
                    notice.message.as_str(),
                    ts_init,
                )?;

                log::warn!("Order {} rejected: {}", client_order_id, notice.message);
            }
            OrderMeaning::Unsettled if Self::refuses_hidden_modify(notice, &order) => {
                self.emit_modify_rejected_if_pending(
                    &order,
                    order_id,
                    notice.message.as_str(),
                    ts_init,
                )?;
            }
            OrderMeaning::Unsettled => {
                self.handle_unsettled_order_notice(notice, &order, order_id, ts_init)?;
            }
            OrderMeaning::Working {
                hold: Some(Hold::Locate),
            } => log::warn!("IB holds order {client_order_id} for a short-sale locate: {notice}"),
            OrderMeaning::Advisory => log::log!(
                informational_notice_log_level(notice),
                "Received IB order notice: {notice}"
            ),
            OrderMeaning::CancelInFlight => log::info!(
                "IB is cancelling order {client_order_id}; the cancel stays pending: {notice}"
            ),
            meaning => log::warn!(
                "IB notice for order {client_order_id} reads as {meaning:?} and changes nothing: {notice}"
            ),
        }

        Ok(())
    }

    // Whether a notice refuses the modify that a cancel hides in the order's slot, which
    // `order_meaning` cannot see. The cancel's own answer settles it.
    fn refuses_hidden_modify(notice: &Notice, order: &TrackedOrder) -> bool {
        let now = tokio::time::Instant::now();

        order.acknowledged
            && order.pending_modify.is_some()
            && order.open_request_at(now) == Some(OrderRequest::Cancel)
            && refuses_modify_under_cancel(notice, &order.order_context(now))
    }

    // Logs a notice with no request ID, which names no order
    fn log_requestless_notice(notice: &Notice) {
        match notice.category() {
            NoticeCategory::Cancellation => {
                log::debug!("Received IB order cancellation notice: {notice}");
            }
            NoticeCategory::Warning
            | NoticeCategory::SystemMessage
            | NoticeCategory::DataAdvisory => log::log!(
                informational_notice_log_level(notice),
                "Received IB order notice: {notice}"
            ),
            NoticeCategory::OrderRejection => {
                log::error!("Received request-less IB order rejection: {notice}");
            }
            NoticeCategory::OrderChangeRejection | NoticeCategory::Error => {
                log::error!("Received IB error notice: {notice}");
            }
            _ => log::warn!("Received unclassified IB order notice: {notice}"),
        }
    }

    // Logs a notice of a tracked order that concerns no order: a warning, or a connectivity or
    // data notice
    fn log_unrelated_notice(notice: &Notice) {
        match notice.category() {
            NoticeCategory::Warning
            | NoticeCategory::SystemMessage
            | NoticeCategory::DataAdvisory => log::log!(
                informational_notice_log_level(notice),
                "Received IB order notice: {notice}"
            ),
            _ => log::warn!("Received unclassified IB order notice: {notice}"),
        }
    }

    // Handles a notice whose request ID is no tracked order's: a held order's discard, a modify
    // refusal under request ID 0, or a notice of another request
    fn handle_untracked_order_notice(
        &self,
        notice: &Notice,
        order_id: i32,
        what_if: bool,
        terminal_client_order_id: Option<ClientOrderId>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        match notice.category() {
            NoticeCategory::Cancellation => {
                // Some TWS versions discard held orders without sending an OrderStatus
                if matches!(
                    notice.cancel_reply(),
                    Some(CancelReply::Cancelled { discarded: true })
                ) && order_id > 0
                {
                    return self.confirm_order_canceled(order_id, None, ts_init);
                }
                log::debug!("Received IB order cancellation notice: {notice}");
                return Ok(());
            }
            NoticeCategory::Warning
            | NoticeCategory::SystemMessage
            | NoticeCategory::DataAdvisory => {
                log::log!(
                    informational_notice_log_level(notice),
                    "Received IB order notice: {notice}"
                );
                return Ok(());
            }
            NoticeCategory::OrderRejection
            | NoticeCategory::OrderChangeRejection
            | NoticeCategory::Error => {}
            _ => {
                log::warn!("Received unclassified IB order notice: {notice}");
                return Ok(());
            }
        }

        // IB refuses a modify below the filled quantity with 355, and some modifies with 10242 or
        // 10318, under order ID 0, which names no order; with one request pending across the
        // orders and it a modify, the refusal is its
        if order_id == 0
            && REQUEST_ID_ZERO_CODES.contains(&notice.code)
            && self.refuse_sole_modify(notice, ts_init)?
        {
            return Ok(());
        }

        // The transport forwards every request-scoped error to the order update
        // stream; ids that do not resolve to a tracked order belong to data or
        // historical requests, or to what-if analyses, which read their own notices.
        if is_unknown_order_rejection(notice, what_if, terminal_client_order_id.is_some()) {
            log::warn!("Received IB rejection for unknown order ID {order_id}: {notice}");
        } else if let Some(client_order_id) = terminal_client_order_id {
            log::info!("Received IB notice for closed order {client_order_id}: {notice}");
        } else if what_if {
            log::debug!("Ignoring IB notice for what-if order ID {order_id}: {notice}");
        } else {
            log::debug!("Ignoring IB error notice for untracked request ID {order_id}: {notice}");
        }

        Ok(())
    }

    // Gives a notice under request ID 0 to the one order with a request open, when that request
    // is a modify the notice refuses. Returns whether it did.
    fn refuse_sole_modify(&self, notice: &Notice, ts_init: UnixNanos) -> anyhow::Result<bool> {
        let now = tokio::time::Instant::now();
        let mut state = self.orders.lock()?;
        let open: Vec<_> = state
            .active_orders
            .iter()
            .filter(|(order_id, _)| !state.what_if_order_ids.contains(order_id))
            .filter_map(|(order_id, order)| {
                order
                    .open_request_at(now)
                    .map(|request| (*order_id, request))
            })
            .collect();
        let [(order_id, OrderRequest::Modify)] = open.as_slice() else {
            return Ok(false);
        };
        let order_id = *order_id;
        let Some(order) = state.active_orders.get_mut(&order_id) else {
            return Ok(false);
        };
        let meaning = order_meaning(OrderFrame::Notice(notice), &order.order_context(now));

        if !matches!(meaning, Some(OrderMeaning::ModifyRefused { .. })) {
            return Ok(false);
        }
        order.note_notice(meaning.as_ref());
        let order = order.clone();
        drop(state);
        self.emit_modify_rejected(&order, order_id, notice.message.as_str(), ts_init)?;
        Ok(true)
    }

    // Handles a notice that proves nothing about an order: IB's order lists settle it
    fn handle_unsettled_order_notice(
        &self,
        notice: &Notice,
        order: &TrackedOrder,
        order_id: i32,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        // A held order's discard names no status, so it confirms the cancel itself
        if matches!(
            notice.cancel_reply(),
            Some(CancelReply::Cancelled { discarded: true })
        ) {
            return self.confirm_order_canceled(order_id, None, ts_init);
        }
        let client_order_id = order.client_order_id;

        // TWS answers a cancel so for seconds after an order finished, also when no status
        // showed the end
        if matches!(notice.cancel_reply(), Some(CancelReply::InState { .. })) {
            self.orders.lock()?.cancel_refused_order_ids.add(order_id);
        }

        if order.acknowledged {
            self.check_accepted_order_after_notice(
                notice,
                order,
                order_id,
                order.pending_cancel,
                ts_init,
            );
            return Ok(());
        }

        // An order IB lists nowhere is rejected with the notice as its reason when the notice
        // can be a rejection, and left as it is otherwise
        let reason = (notice.category() == NoticeCategory::OrderRejection
            || (matches!(
                notice.category(),
                NoticeCategory::Error | NoticeCategory::RequestError
            ) && notice.cancel_reply().is_none()))
        .then(|| Ustr::from(notice.message.as_str()));
        let Some(venue_ctx) = &self.venue else {
            if reason.is_some() {
                self.reject_tracked_order(
                    order_id,
                    client_order_id,
                    notice.message.as_str(),
                    ts_init,
                )?;
                log::warn!("Order {} rejected: {}", client_order_id, notice.message);
            }
            return Ok(());
        };

        // TWS holds a new order for a precaution until someone transmits or discards it
        let precaution = matches!(notice.code, 354 | 383)
            && !order.transmitted()
            && order.pending_modify.is_none()
            && order.pending != Some(OrderRequest::Modify);
        let level = if precaution {
            // The listing warns once it shows the order held
            log::Level::Info
        } else {
            log::Level::Warn
        };
        log::log!(
            level,
            "IB notice for submitted order {client_order_id}; checking whether IB lists it: {notice}"
        );
        // Without IB's lists the notice rejects only an order TWS has not started to work, and
        // only when it can mean no change in flight: a 321 can refuse a cancel
        let refused = refuses_new_order(notice)
            && !order.transmitted()
            && order.pending_modify.is_none()
            && order.pending != Some(OrderRequest::Modify)
            && !(notice.code == 321 && (order.pending_cancel || order.pending_cleanup_cancel));
        self.request_presence_check(
            venue_ctx,
            order_id,
            client_order_id,
            reason,
            None,
            Duration::ZERO,
            None,
            CheckKind {
                precaution,
                refused,
                ..CheckKind::default()
            },
        );
        Ok(())
    }

    // Checks whether IB lists an accepted order after a notice that does not settle it. An order
    // IB rejected after accepting it is listed as Cancelled, and the notice names the cause. With
    // a strategy cancel pending, the cancel is rejected when the check lists the order working
    // and not cancelling, and at once when the check cannot be made or fails. An explicit
    // refusal also settles the cancel if both lists omit the order.
    fn check_accepted_order_after_notice(
        &self,
        notice: &Notice,
        order: &TrackedOrder,
        order_id: i32,
        cancel_pending: bool,
        ts_init: UnixNanos,
    ) {
        let client_order_id = order.client_order_id;
        let rejection_notice = (notice.category() == NoticeCategory::OrderRejection)
            .then(|| Ustr::from(notice.message.as_str()));
        let cancel_rejection =
            cancel_pending.then(|| (Ustr::from(notice.message.as_str()), ts_init));
        log::warn!(
            "IB notice for accepted order {client_order_id} left non-terminal (venue state uncertain): {notice}"
        );

        if let Some(venue_ctx) = &self.venue {
            self.request_presence_check(
                venue_ctx,
                order_id,
                client_order_id,
                None,
                rejection_notice,
                COMPLETED_LOOKUP_WITHIN_ACCEPTED,
                cancel_rejection,
                CheckKind {
                    cancel_refused: matches!(
                        notice.cancel_reply(),
                        Some(CancelReply::InState { .. })
                    ),
                    ..CheckKind::default()
                },
            );
        } else if let Some((reason, ts_init)) = cancel_rejection {
            self.reject_strategy_cancel(order_id, client_order_id, reason, ts_init);
        }
    }

    // Handles a notice that proves nothing while the last status held the order Inactive for a
    // locate. Notices that are no order's, such as a 202, a warning, or a data notice, only log.
    fn handle_locate_order_notice(
        &self,
        notice: &Notice,
        notice_is: UnconfirmedNoticeIs,
        order: &TrackedOrder,
        order_id: i32,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id;

        match notice.category() {
            // A cancel reply a later ibapi adds goes to the unconfirmed orders, whatever its
            // category
            _ if notice_is == UnconfirmedNoticeIs::CancelReplyUnmodeled => {}
            NoticeCategory::Cancellation => {
                // Some TWS versions discard held orders without sending an OrderStatus
                if notice_is == UnconfirmedNoticeIs::Discarded && order_id > 0 {
                    return self.confirm_order_canceled(order_id, None, ts_init);
                }
                log::debug!("Received IB order cancellation notice: {notice}");
                return Ok(());
            }
            NoticeCategory::Warning
            | NoticeCategory::SystemMessage
            | NoticeCategory::DataAdvisory => {
                log::log!(
                    informational_notice_log_level(notice),
                    "Received IB order notice: {notice}"
                );
                return Ok(());
            }
            NoticeCategory::OrderRejection
            | NoticeCategory::OrderChangeRejection
            | NoticeCategory::Error => {}
            _ => {
                log::warn!("Received unclassified IB order notice: {notice}");
                return Ok(());
            }
        }

        // These replies answer only cancels, never a modify, so the unconfirmed orders take them
        // first, whatever is pending
        if matches!(
            notice_is,
            UnconfirmedNoticeIs::CancelRefusal | UnconfirmedNoticeIs::CancelReplyUnmodeled
        ) {
            return self.handle_cancel_refusal_notice(notice, order_id, client_order_id, ts_init);
        }

        // A refused cancel or modify leaves the order as it was, accepted or not
        if order.acknowledged || notice.is_order_change_rejection() {
            return self.handle_accepted_order_notice(notice, order, order_id, ts_init);
        }

        // ibapi classifies a code it has not verified as informational or as an order
        // rejection as `Error`, and such a code does not prove IB refused the order, so only an
        // order IB lists nowhere is rejected
        if notice.category() == NoticeCategory::Error
            && let Some(venue_ctx) = &self.venue
        {
            log::warn!(
                "IB notice for submitted order {client_order_id}; checking whether IB lists it: {notice}"
            );
            self.spawn_order_presence_check(
                venue_ctx,
                order_id,
                client_order_id,
                Some(Ustr::from(notice.message.as_str())),
                None,
                Duration::ZERO,
                None,
                CheckKind::default(),
            );
            return Ok(());
        }

        self.reject_tracked_order(order_id, client_order_id, notice.message.as_str(), ts_init)?;

        log::warn!("Order {} rejected: {}", client_order_id, notice.message);
        Ok(())
    }

    // Ends the request a notice settles for the tracked order it names, and returns what the
    // notice means for the order, or `None` for an order that is untracked or a what-if analysis
    fn note_routed_notice(
        &self,
        notice: &Notice,
        order_id: i32,
    ) -> anyhow::Result<Option<OrderMeaning>> {
        let mut state = self.orders.lock()?;

        if state.what_if_order_ids.contains(&order_id) {
            return Ok(None);
        }
        let Some(order) = state.active_orders.get_mut(&order_id) else {
            return Ok(None);
        };
        let now = tokio::time::Instant::now();
        order.end_expired_modify(now);
        let meaning = order_meaning(OrderFrame::Notice(notice), &order.order_context(now));
        order.note_notice(meaning.as_ref());
        Ok(meaning)
    }

    // Hands every order that can be one TWS never created over to the unconfirmed orders as if a
    // 1104 named it, because a notice that could have named it was lost or cannot be read, and
    // IB's order lists settle each
    fn hand_over_pending_creation_orders(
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
    fn step_unconfirmed_named(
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

    fn step_unconfirmed_link(&self) -> anyhow::Result<()> {
        if let Some(venue) = &self.venue {
            let mut state = self.orders.lock()?;
            let link = UnconfirmedLink::of(&venue.client.link_state());
            state.step_unconfirmed(UnconfirmedTrackerEvent::Link(link));
            drop(state);
            self.orders.unconfirmed_wake.notify_one();
        }

        Ok(())
    }

    // Hands TWS's refusal of a cancel to the unconfirmed orders, which decide whose cancel it
    // answers and what it does
    fn handle_cancel_refusal_notice(
        &self,
        notice: &Notice,
        order_id: i32,
        client_order_id: ClientOrderId,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;
        if state
            .active_orders
            .get(&order_id)
            .is_none_or(|order| order.client_order_id != client_order_id)
        {
            return Ok(());
        }
        state.cancel_refused_order_ids.add(order_id);
        let order = &state.active_orders[&order_id];

        // TWS does not find an order it holds unsent, which it can still send
        if order.keeps_unconfirmed_cancel() {
            log::debug!(
                "IB refused the cancel of order {client_order_id}, which TWS can still send: {notice}"
            );

            if let Some(order) = state.active_orders.get_mut(&order_id) {
                self.reject_first_unconfirmed_cancel(order, order_id, ts_init);
            }
            return Ok(());
        }
        let facts = OrderFacts::from(order);

        // A cleanup cancel goes out under a raw ID another route can share. The strategy's own
        // cancel takes its refusals whatever the route, as without a cleanup mark, and an order
        // whose last cleanup cancel went unanswered keeps its mark
        if facts.cleanup_cancel_pending
            && !facts.strategy_cancel_pending
            && state.order_notice_route_ambiguous(order_id)
        {
            return Ok(());
        }
        let actions = state.unconfirmed.step(
            UnconfirmedEvent::CancelRefused {
                order_id,
                client_order_id,
                reply: UnconfirmedReplyIs::of(notice.cancel_reply().as_ref()),
                message: notice.message.clone(),
                facts,
            },
            tokio::time::Instant::now(),
        );
        self.perform_unconfirmed_actions(&mut state, actions, ts_init);
        drop(state);
        self.orders.unconfirmed_wake.notify_one();
        Ok(())
    }

    /// Drives the unconfirmed orders. It applies ibapi's link state from `link` before each
    /// step and uses `read` and `cancel` for the machine's requests.
    pub(super) async fn run_unconfirmed_orders<F, Fut, C, CancelFut, L>(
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

    // Recovers the fills of each order of `order_ids` that a read lists as finished
    fn recover_listed_fills_of(&self, order_ids: &[i32], records: &[ListedOrder]) {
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
    fn recover_listed_fills(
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

    // What a read of IB's order lists shows of each order of `order_ids`
    pub(super) fn order_reads(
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
    pub(super) fn perform_unconfirmed_actions(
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
    fn perform_unconfirmed_effect(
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

    fn handle_accepted_order_notice(
        &self,
        notice: &Notice,
        order: &TrackedOrder,
        order_id: i32,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id;

        // A venue-working order stays working: IB delivers 201-class codes for
        // rejected modifications and error codes that do not prove the order died.
        if self.emit_modify_rejected_if_pending(
            order,
            order_id,
            notice.message.as_str(),
            ts_init,
        )? {
            return Ok(());
        }

        // With no modify pending, a notice for an order whose cancel is pending answers that
        // cancel; the unconfirmed orders decide what it does
        let mut state = self.orders.lock()?;
        let facts = state.active_orders.get(&order_id).map(OrderFacts::from);

        if let Some(facts) = facts.filter(|facts| facts.strategy_cancel_pending) {
            let actions = state.unconfirmed.step(
                UnconfirmedEvent::CancelRefused {
                    order_id,
                    client_order_id,
                    reply: UnconfirmedReplyIs::of(notice.cancel_reply().as_ref()),
                    message: notice.message.clone(),
                    facts,
                },
                tokio::time::Instant::now(),
            );
            self.perform_unconfirmed_actions(&mut state, actions, ts_init);
            drop(state);
            self.orders.unconfirmed_wake.notify_one();
            return Ok(());
        }
        drop(state);

        if notice.is_order_change_rejection() {
            log::warn!(
                "IB refused a change to order {client_order_id} with none pending: {notice}"
            );
            return Ok(());
        }

        // IB rejects an order after accepting it with an order rejection notice (201) and lists
        // it as Cancelled; the notice gives the cause
        let rejection_notice = (notice.category() == NoticeCategory::OrderRejection)
            .then(|| Ustr::from(notice.message.as_str()));
        log::warn!(
            "IB notice for accepted order {client_order_id} left non-terminal (venue state uncertain): {notice}"
        );

        if let Some(venue_ctx) = &self.venue {
            self.spawn_order_presence_check(
                venue_ctx,
                order_id,
                client_order_id,
                None,
                rejection_notice,
                COMPLETED_LOOKUP_WITHIN_ACCEPTED,
                None,
                CheckKind::default(),
            );
        }

        Ok(())
    }

    // Rejects the pending modify of an accepted order, returning whether one was pending.
    fn emit_modify_rejected_if_pending(
        &self,
        order: &TrackedOrder,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<bool> {
        let Some(pending) = self.orders.lock()?.take_pending_modify(order_id) else {
            return Ok(false);
        };
        self.send_modify_rejected(order, order_id, reason, ts_init, pending.command_id)?;
        Ok(true)
    }

    // Rejects the modify a notice refused, whether or not an open-order frame already reflected
    // it
    fn emit_modify_rejected(
        &self,
        order: &TrackedOrder,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let causation_id = {
            let mut state = self.orders.lock()?;
            match state.take_pending_modify(order_id) {
                Some(pending) => pending.command_id,
                None => state
                    .active_orders
                    .get(&order_id)
                    .and_then(|order| order.modify_echoed_command_id),
            }
        };
        self.send_modify_rejected(order, order_id, reason, ts_init, causation_id)
    }

    fn send_modify_rejected(
        &self,
        order: &TrackedOrder,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let perm_id = self
            .orders
            .lock()?
            .active_orders
            .get(&order_id)
            .map_or(0, |order| order.perm_id);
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
            Some(self.account_id),
            causation_id,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order modify rejected event: {e}"))?;
        log::warn!(
            "Modify of order {} rejected: {}",
            order.client_order_id,
            reason
        );
        Ok(())
    }

    // Starts a presence check for the order, unless it carries no rejection reason, rejection
    // notice, cancel to settle, or acceptance, follows no terminal status, retries no failed
    // check, and another started within `PRESENCE_CHECK_COOLDOWN`
    #[allow(clippy::too_many_arguments)] // The check's arguments are the notice's context.
    fn request_presence_check(
        &self,
        venue_ctx: &NoticeVenueContext,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection_reason: Option<Ustr>,
        rejection_notice: Option<Ustr>,
        completed_within: Duration,
        cancel_rejection: Option<(Ustr, UnixNanos)>,
        kind: CheckKind,
    ) {
        // Only a check an advisory notice or a status that proves nothing started is held back:
        // one that can reject the order, follow a rejection notice, settle a cancel, accept the
        // order, follow a terminal status, or retry a failed check must run
        if rejection_reason.is_none()
            && rejection_notice.is_none()
            && cancel_rejection.is_none()
            && !kind.accept_listed
            && !kind.terminal
            && !kind.retry
        {
            let now = tokio::time::Instant::now();
            let Ok(mut state) = self.orders.lock() else {
                log::error!("Order {client_order_id} presence check could not lock tracking");
                return;
            };

            if let Some(order) = state.active_orders.get_mut(&ib_order_id) {
                if order.presence_check_at.is_some_and(|started| {
                    now.saturating_duration_since(started) < PRESENCE_CHECK_COOLDOWN
                }) {
                    log::debug!(
                        "Order {client_order_id} was checked within {} s; not checking again",
                        PRESENCE_CHECK_COOLDOWN.as_secs()
                    );
                    return;
                }
                order.presence_check_at = Some(now);
            }
        }

        self.spawn_order_presence_check(
            venue_ctx,
            ib_order_id,
            client_order_id,
            rejection_reason,
            rejection_notice,
            completed_within,
            cancel_rejection,
            kind,
        );
    }

    #[allow(clippy::too_many_arguments)] // The check's arguments are the notice's context.
    fn spawn_order_presence_check(
        &self,
        venue_ctx: &NoticeVenueContext,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection_reason: Option<Ustr>,
        rejection_notice: Option<Ustr>,
        completed_within: Duration,
        cancel_rejection: Option<(Ustr, UnixNanos)>,
        kind: CheckKind,
    ) {
        let client = Arc::clone(&venue_ctx.client);
        let timeout_dur = Duration::from_secs(venue_ctx.request_timeout_secs);
        let cancellation = venue_ctx.cancellation.child_token();
        let session = self.clone();

        let future = async move {
            tokio::select! {
                () = session.check_order_presence(&client, ib_order_id, client_order_id, rejection_reason, rejection_notice, completed_within, cancel_rejection, kind, timeout_dur) => {}
                () = cancellation.cancelled() => {}
            }
        };

        if let Err(e) = venue_ctx.tasks.spawn(future) {
            log::warn!("Skipping IB order presence check after shutdown began: {e}");
        }
    }

    // Looks the order up at IB after a venue notice and emits the terminal event inferred from
    // its completed status, or from its absence, so the engine does not hold a dead order as
    // working. The completed orders are read again until `completed_within` has passed.
    #[allow(clippy::too_many_arguments)] // Venue resolution shares the notice context.
    async fn check_order_presence(
        &self,
        client: &Arc<Client>,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        rejection_reason: Option<Ustr>,
        mut rejection_notice: Option<Ustr>,
        completed_within: Duration,
        cancel_rejection: Option<(Ustr, UnixNanos)>,
        kind: CheckKind,
        timeout_dur: Duration,
    ) {
        let Ok(tracked_perm_id) = self.orders.lock().map(|state| {
            state
                .active_orders
                .get(&ib_order_id)
                .map_or(0, |order| order.perm_id)
        }) else {
            log::error!("Order {client_order_id} presence check could not lock tracking");
            return;
        };

        // A completed record can carry client and order ID 0, so a known permanent ID finds it
        let selector = if tracked_perm_id > 0 {
            IbOrderSelector::PermId(tracked_perm_id)
        } else {
            IbOrderSelector::OrderId(ib_order_id)
        };

        // Only a complete answer proves absence: a reply cut short must leave the order working
        // rather than reject it
        let lookup = tokio::time::timeout(
            timeout_dur.saturating_add(completed_within),
            selector.find(client, completed_within),
        )
        .await;

        self.note_check_read(ib_order_id, client_order_id, matches!(lookup, Ok(Ok(_))));

        let completed = match lookup {
            Ok(Ok(OrderLookup::Working { order, status })) => {
                let perm_id = status
                    .as_ref()
                    .map(|status| status.perm_id)
                    .or_else(|| order.as_ref().map(|order| order.order.perm_id))
                    .filter(|&perm_id| perm_id > 0)
                    .unwrap_or(0);

                if (status.as_ref().is_some_and(|status| status.filled > 0.0)
                    || order
                        .as_ref()
                        .is_some_and(|order| order.order.filled_quantity > 0.0))
                    && let Ok(mut state) = self.orders.lock()
                {
                    state.record_fill_seen(ib_order_id);
                }
                let listed = status
                    .map(|status| status.status)
                    .or_else(|| order.map(|order| order.order_state.status));

                // A cancel the notice left unsettled is refused once IB lists the order working
                // and not cancelling
                if let Some((reason, ts_init)) = cancel_rejection
                    && listed != Some(OrderStatusKind::PendingCancel)
                {
                    self.reject_strategy_cancel(ib_order_id, client_order_id, reason, ts_init);
                } else {
                    log::debug!("Order {client_order_id} remains open at the venue after notice");
                }

                // IB lists the order working, so it was created, though its status did not say
                // so: a status the library cannot read is settled by the listing
                if kind.accept_listed {
                    self.accept_listed_order(ib_order_id, client_order_id, perm_id);
                }

                if kind.precaution
                    && listed == Some(OrderStatusKind::ApiPending)
                    && let Some(reason) = rejection_reason
                {
                    // Boxed, or the cancel's writes grow every future that checks an order
                    Box::pin(self.handle_precaution_held_order(
                        client,
                        ib_order_id,
                        client_order_id,
                        reason,
                        timeout_dur,
                    ))
                    .await;
                }
                return;
            }
            Ok(Ok(OrderLookup::Finished { order, status })) => {
                let order = completed_order_data(order);
                // The completed record names a rejection when no live rejection notice did, unless
                // a cancelled status started the check: the order was cancelled
                if !kind.canceled {
                    rejection_notice = rejection_notice
                        .or_else(|| parse::completed_rejection_reason(&order).map(Ustr::from));
                }
                self.recover_listed_fills(ib_order_id, &order, true, &status.status, status.filled);
                Some((status.status, order.order.perm_id, status.filled))
            }
            Ok(Ok(OrderLookup::NotFound)) => {
                if kind.cancel_refused
                    && let Some((reason, ts_init)) = cancel_rejection
                {
                    self.reject_strategy_cancel(ib_order_id, client_order_id, reason, ts_init);
                }
                None
            }
            // IB's lists stay unreadable until the link is back, so the refusal stands alone
            Ok(Err(e)) if kind.refused && e.is::<OrderListingLinkLost>() => {
                log::warn!("Cannot check IB's lists for {client_order_id}, rejecting it: {e}");
                None
            }
            Ok(Err(e)) if e.is::<OrderListingLinkLost>() => {
                log::debug!("Deferring IB presence check for {client_order_id}: {e}");
                return;
            }
            Ok(Err(e)) => {
                log::warn!(
                    "Presence check for {client_order_id} could not read IB orders, leaving it working: {e}"
                );
                self.reject_cancel_when_check_fails(ib_order_id, client_order_id, cancel_rejection);
                return;
            }
            Err(_) => {
                log::warn!(
                    "Presence check for {client_order_id} timed out reading IB orders, leaving it working"
                );
                self.reject_cancel_when_check_fails(ib_order_id, client_order_id, cancel_rejection);
                return;
            }
        };

        self.emit_inferred_terminal_event(
            completed,
            rejection_reason,
            rejection_notice,
            ib_order_id,
            client_order_id,
        );
    }

    // TWS does not send an order it holds for a precaution until someone transmits it there. The
    // adapter cancels it and rejects it with TWS's `reason` once TWS confirms the cancel. A fill,
    // a working status, or the strategy's own cancel that comes first stands
    async fn handle_precaution_held_order(
        &self,
        client: &Client,
        order_id: i32,
        client_order_id: ClientOrderId,
        reason: Ustr,
        timeout: Duration,
    ) {
        let held = |state: &OrderTrackerState| {
            !state.shows_fill(order_id)
                && state.active_orders.get(&order_id).is_some_and(|order| {
                    order.client_order_id == client_order_id && !order.transmitted()
                })
        };
        {
            let Ok(mut state) = self.orders.lock() else {
                log::error!("Order {client_order_id} precaution could not lock tracking");
                return;
            };
            let cancel_pending = state
                .active_orders
                .get(&order_id)
                .is_some_and(|order| order.pending_cancel || order.pending_cleanup_cancel);

            if !held(&state) || cancel_pending {
                return;
            }

            // The confirmed cancel of an order with a reason here rejects it with that reason
            state.list_cancel_reasons.insert(order_id, reason);
        }
        log::warn!(
            "TWS holds order {client_order_id} for a precaution and has not sent it, so it is canceled (turn on \"Bypass Order Precautions for API Orders\" in TWS, Global Configuration > API > Precautions): {reason}"
        );
        let ib_order_ids = self.tracked_ib_order_ids(&[order_id]);
        let failed = self
            .send_cleanup_cancels(client, &[order_id], &ib_order_ids, timeout, held)
            .await;

        if !failed.is_empty() {
            log::error!(
                "Order {client_order_id} is still held in TWS: transmit or discard it there"
            );
        }
        // Without a cancel sent, the order is not rejected for this notice later
        if let Ok(mut state) = self.orders.lock()
            && state
                .active_orders
                .get(&order_id)
                .is_some_and(|order| !order.pending_cleanup_cancel)
        {
            state.list_cancel_reasons.remove(&order_id);
        }
    }

    // Records whether the last presence check of the order could read IB's lists, so a status
    // whose check failed is read again when it repeats
    fn note_check_read(&self, ib_order_id: i32, client_order_id: ClientOrderId, read: bool) {
        if let Ok(mut state) = self.orders.lock()
            && let Some(order) = state
                .active_orders
                .get_mut(&ib_order_id)
                .filter(|order| order.client_order_id == client_order_id)
        {
            order.status_check_failed = !read;
        }
    }

    // Replay under the same tracker guard so a live echo cannot publish ahead of the deferred one
    pub(super) fn emit_order_accepted_and_replay(
        &self,
        order: &mut TrackedOrder,
        venue_order_id: VenueOrderId,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> anyhow::Result<bool> {
        let emitted = self.emit_order_accepted(order, venue_order_id, ts_event)?;
        if let Some(data) = order.deferred_open_order.take()
            && let Err(e) = self.emit_order_updated_from_open_order(&data, order, ts_init)
        {
            let order_id = data.order.order_id;
            log::error!("Cannot update IB order {order_id} from its open-order frame: {e}");
        }
        Ok(emitted)
    }

    // Accepts an order the check found working, when Nautilus has not accepted it
    fn accept_listed_order(&self, ib_order_id: i32, client_order_id: ClientOrderId, perm_id: i64) {
        let Ok(mut state) = self.orders.lock() else {
            log::error!("Order {client_order_id} acceptance could not lock tracking");
            return;
        };

        let Some(order) = state
            .active_orders
            .get_mut(&ib_order_id)
            .filter(|order| order.client_order_id == client_order_id && !order.acknowledged)
        else {
            return;
        };

        if order.perm_id == 0 && perm_id > 0 {
            order.perm_id = perm_id;
        }
        let ts_init = self.clock.get_time_ns();
        let venue_order_id = ib_venue_order_id(ib_order_id, perm_id);
        if let Err(e) = self.emit_order_accepted_and_replay(order, venue_order_id, ts_init, ts_init)
        {
            log::error!("Cannot accept IB order {client_order_id} that IB lists working: {e}");
        }
    }

    // Rejects the strategy's cancel of an order, when it is still pending, and ends the request
    fn reject_strategy_cancel(
        &self,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        reason: Ustr,
        ts_init: UnixNanos,
    ) {
        let Ok(mut state) = self.orders.lock() else {
            log::error!("Order {client_order_id} cancel rejection could not lock tracking");
            return;
        };

        if !state.active_orders.get(&ib_order_id).is_some_and(|order| {
            order.client_order_id == client_order_id
                && order.pending_cancel
                && !order.keeps_unconfirmed_cancel()
        }) {
            return;
        }
        self.perform_unconfirmed_effect(
            &mut state,
            UnconfirmedEffect::EmitCancelRejected {
                order_id: ib_order_id,
                reason: reason.to_string(),
            },
            ts_init,
        );

        if let Some(order) = state.active_orders.get_mut(&ib_order_id) {
            order.close_unsent_request(OrderRequest::Cancel);
        }
    }

    // Rejects the strategy's cancel when the check that was to settle it could not read IB's
    // lists, as nothing then says the cancel is in flight
    fn reject_cancel_when_check_fails(
        &self,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        cancel_rejection: Option<(Ustr, UnixNanos)>,
    ) {
        if let Some((reason, ts_init)) = cancel_rejection {
            self.reject_strategy_cancel(ib_order_id, client_order_id, reason, ts_init);
        }
    }

    // Emits the terminal event inferred from an order's listed status, and evicts its tracking.
    pub(super) fn emit_inferred_terminal_event(
        &self,
        listed: Option<(OrderStatusKind, i64, f64)>,
        rejection_reason: Option<Ustr>,
        rejection_notice: Option<Ustr>,
        ib_order_id: i32,
        client_order_id: ClientOrderId,
    ) {
        let Ok(mut state) = self.orders.lock() else {
            log::error!("Order {client_order_id} absent-order resolution could not lock tracking");
            return;
        };

        if listed.as_ref().is_some_and(|(_, _, filled)| *filled > 0.0)
            && let Some(order) = state
                .active_orders
                .get_mut(&ib_order_id)
                .filter(|order| order.client_order_id == client_order_id)
        {
            order.fill_seen = true;
        }

        // A terminal order may already have closed while the query was in flight
        let Some(tracked) = state.active_orders.get(&ib_order_id).filter(|order| {
            order.client_order_id == client_order_id && order.terminal_pending.is_none()
        }) else {
            log::debug!(
                "Order {client_order_id} is no longer active; absent-order resolution done"
            );
            return;
        };

        if tracked.keeps_unconfirmed_cancel()
            && listed.as_ref().is_none_or(|(status, perm_id, _)| {
                *status == OrderStatusKind::ApiCancelled && *perm_id == 0
            })
        {
            log::debug!(
                "IB lists no end of order {client_order_id}, which TWS can still send; it is left open"
            );
            return;
        }

        let event = Self::absent_order_terminal_event(
            listed,
            rejection_reason,
            rejection_notice,
            tracked,
            ib_order_id,
            self.account_id,
            get_atomic_clock_realtime().get_time_ns(),
        );

        // IB's lists show an order cancelled with its list as canceled even if it never worked
        let event = match (event, state.list_cancel_reasons.get(&ib_order_id)) {
            (Some(OrderEventAny::Canceled(_)), Some(&reason))
                if !tracked.acknowledged && !state.shows_fill(ib_order_id) =>
            {
                let ts_init = self.clock.get_time_ns();
                Some(OrderEventAny::Rejected(tracked.rejected(
                    self.account_id,
                    reason,
                    ts_init,
                    ts_init,
                    None,
                )))
            }
            (event, _) => event,
        };

        match event {
            Some(event) => {
                let rejection = match &event {
                    OrderEventAny::Rejected(event) => Some(event.reason),
                    _ => None,
                };

                if self.exec_sender.send(ExecutionEvent::Order(event)).is_err() {
                    log::error!(
                        "Failed to send inferred terminal event for absent order {client_order_id}"
                    );
                    return;
                }

                if let Some(reason) = rejection {
                    self.cancel_refused_list(&mut state, ib_order_id, client_order_id, &reason);
                }
                state.evict_terminal(client_order_id, ib_order_id);
            }
            None => {
                log::error!(
                    "Order {client_order_id} (IB order ID {ib_order_id}) is absent from open orders after a venue notice and completed orders gave no terminal status; venue state needs reconciliation"
                );
            }
        }
    }

    // Maps a completed-orders status for an absent order to the inferred terminal
    // event, or None when no event can be honestly inferred. An order absent from
    // completed orders too is rejected only when a notice before acceptance gives
    // the rejection reason. An order IB rejected after acceptance, which
    // `rejection_notice` names, is listed as canceled or inactive with nothing filled.
    pub(super) fn absent_order_terminal_event(
        completed: Option<(OrderStatusKind, i64, f64)>,
        rejection_reason: Option<Ustr>,
        rejection_notice: Option<Ustr>,
        tracked: &TrackedOrder,
        ib_order_id: i32,
        account_id: AccountId,
        ts_init: UnixNanos,
    ) -> Option<OrderEventAny> {
        let rejected = |reason: Ustr| {
            OrderEventAny::Rejected(tracked.rejected(account_id, reason, ts_init, ts_init, None))
        };

        let Some((status, perm_id, filled)) = completed else {
            return rejection_reason.map(rejected);
        };

        let venue_order_id = ib_venue_order_id(ib_order_id, perm_id);

        match parse::listed_outcome(&status, filled, rejection_notice.as_deref()) {
            ListedOutcome::Rejected(reason) => Some(rejected(Ustr::from(reason))),
            ListedOutcome::Canceled => Some(OrderEventAny::Canceled(tracked.canceled(
                Some(venue_order_id),
                account_id,
                ts_init,
                ts_init,
                None,
            ))),
            ListedOutcome::Filled => {
                log::info!(
                    "Order {} completed as Filled after a venue notice; fills arrive through the update stream",
                    tracked.client_order_id
                );
                None
            }
            ListedOutcome::Open => {
                log::warn!(
                    "Order {} completed with status {} after a venue notice; no terminal event inferred",
                    tracked.client_order_id,
                    status.as_str()
                );
                None
            }
        }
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
                let correlation = self.orders.lock()?.correlate(
                    order_data.order.client_id,
                    order_data.order.order_id,
                    order_data.order.perm_id,
                    &order_data.order.order_ref,
                )?;

                if let OrderCorrelation::Tracked { context, .. }
                | OrderCorrelation::Duplicate { context, .. } = &correlation
                {
                    anyhow::ensure!(
                        self.instrument_provider.contract_identifies_instrument(
                            &order_data.contract,
                            context.instrument_id,
                            ContractSource::OrderEcho,
                        )?,
                        "IB order reference has conflicting instrument identity"
                    );
                }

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

    fn confirm_shared_route_modify(
        &self,
        state: &mut OrderTrackerState,
        data: &ibapi::orders::OrderData,
        correlation: &OrderCorrelation,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let OrderCorrelation::Tracked { order_id, context } = correlation else {
            return Ok(());
        };

        if data.order.perm_id != 0
            || data.order.order_id != *order_id
            || !IbOrderStatus::try_from(&data.order_state.status)
                .is_ok_and(IbOrderStatus::is_accepted)
        {
            return Ok(());
        }
        // Only the active order at a raw route can have a pending modify.
        if let Some(order) = state.active_orders.get(order_id)
            && order.client_order_id == context.client_order_id
            && order.acknowledged
            && let Some(pending) = order.pending_modify
            && [
                pending.total_quantity,
                pending.limit_price,
                pending.aux_price,
                pending.trail_stop_price,
            ]
            .into_iter()
            .any(|value| value.is_some())
            && let Some(instrument) = self.instrument_provider.find(&order.instrument_id)
            && pending.matches(&data.order, instrument.size_increment())
            && !state.sibling_shows_modify(*order_id, &pending, instrument.size_increment())
            && let Some(order) = state.active_orders.get_mut(order_id)
        {
            self.emit_order_updated_from_open_order(data, order, ts_init)?;
        }
        Ok(())
    }

    fn emit_order_updated_from_open_order(
        &self,
        order_data: &ibapi::orders::OrderData,
        order: &mut TrackedOrder,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        if order_data.order.total_quantity <= 0.0 {
            return Ok(());
        }

        let client_order_id = order.client_order_id;
        let instrument_id = order.instrument_id;
        let Some(instrument) = self.instrument_provider.find(&instrument_id) else {
            anyhow::bail!(
                "Cannot update IB order {client_order_id}: instrument {instrument_id} is unavailable"
            );
        };

        // Only an echo of the requested terms clears the pending modify
        let mut matched_modify_command_id = None;

        if order
            .pending_modify
            .as_ref()
            .is_some_and(|pending| pending.matches(&order_data.order, instrument.size_increment()))
        {
            matched_modify_command_id = order
                .pending_modify
                .take()
                .and_then(|pending| pending.command_id);
            order.modify_echoed_at = Some(tokio::time::Instant::now());
            order.modify_echoed_command_id = matched_modify_command_id;
        }

        let price_magnifier = self.instrument_provider.get_price_magnifier(&instrument_id);
        let (price, trigger_price) = Self::open_order_price_fields(
            order_data,
            price_magnifier,
            instrument.price_precision(),
        );
        let quantity = Quantity::new(order_data.order.total_quantity, instrument.size_precision());

        // IB repeats openOrder for every open-orders query, including periodic reconciliation
        let update = Some((quantity, price, trigger_price));
        if order.last_update == update {
            return Ok(());
        }
        order.last_update = update;

        let perm_id = if order_data.order.perm_id == 0 && order.perm_id > 0 {
            order.perm_id
        } else {
            order_data.order.perm_id
        };
        let venue_order_id = ib_venue_order_id(order_data.order.order_id, perm_id);

        let event = OrderUpdated::new(
            order.trader_id,
            order.strategy_id,
            instrument_id,
            client_order_id,
            quantity,
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(venue_order_id),
            Some(self.account_id),
            price,
            trigger_price,
            None,
            false,
            matched_modify_command_id,
        );

        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Updated(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order updated event: {e}"))
    }

    fn open_order_price_fields(
        order_data: &ibapi::orders::OrderData,
        price_magnifier: i32,
        price_precision: u8,
    ) -> (Option<Price>, Option<Price>) {
        let order_type = IbOrderType::from_str(parse::ib_order_type_code(&order_data.order))
            .map_or(OrderType::Market, IbOrderType::nautilus_order_type);
        let price = order_data
            .order
            .limit_price
            .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));
        let trigger_price = order_data
            .order
            .aux_price
            .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));
        let trail_stop_price = order_data
            .order
            .trailing()
            .and_then(|trailing| trailing.stop_price)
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

    pub(super) async fn handle_order_status(
        &self,
        status: &IBOrderStatus,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let sibling = {
            let mut state = self.orders.lock()?;
            if state.pending_creation_raw_id_ambiguous(
                status.client_id,
                status.order_id,
                status.perm_id,
            ) {
                return Ok(());
            }
            let sibling = state.observe_incarnation_status(status);
            state.archive_finished_groups();
            sibling
        };

        if let Some((parent, data)) = sibling {
            let mut normalized = status.clone();
            normalized.status = data.order_state.status.clone();
            normalized.filled = data.order.filled_quantity;
            let status = &normalized;
            let report = parse_order_status_to_unidentified_report(
                status,
                Some(&data.order),
                parent.instrument_id,
                self.account_id,
                &self.instrument_provider,
                ts_init,
            )?;
            self.report_duplicate_order(report, status.perm_id)?;
            self.orders.lock()?.archive_finished_groups();
            return Ok(());
        }

        let correlation =
            self.orders
                .lock()?
                .correlate(status.client_id, status.order_id, status.perm_id, "")?;
        let mut normalized = status.clone();

        let order = match correlation {
            OrderCorrelation::Tracked { order_id, context } => {
                if is_working(Some(&status.status))
                    && self.reopen_unconfirmed_cancel(
                        order_id,
                        context.client_order_id,
                        status.perm_id,
                        ts_init,
                    )?
                {
                    self.spawn_cancel_again(order_id, None);
                }
                let mut state = self.orders.lock()?;

                let Some(active) = state.active_orders.get(&order_id) else {
                    return Ok(());
                };

                anyhow::ensure!(
                    active.client_order_id == context.client_order_id,
                    "IB status refers to an order ID reused by another order"
                );

                if !state.accept_pending_creation_evidence(
                    order_id,
                    &context,
                    status.client_id,
                    status.order_id,
                    status.perm_id,
                    Report::Status(status.status.clone()),
                ) {
                    return Ok(());
                }
                normalized.order_id = order_id;
                context
            }
            OrderCorrelation::Duplicate { context, .. } => {
                log::warn!(
                    "IB sibling permanent ID {} for {} awaits authoritative order details",
                    status.perm_id,
                    context.client_order_id
                );
                return Ok(());
            }
            OrderCorrelation::Untracked { .. } => return Ok(()),
        };

        let status = &normalized;
        {
            let mut state = self.orders.lock()?;
            if let Some(active) = state.active_orders.get_mut(&status.order_id)
                && let Some(pending) = &mut active.terminal_pending
            {
                if active.perm_id == 0 && status.perm_id > 0 {
                    active.perm_id = status.perm_id;
                }
                active.fill_seen |= status.filled > 0.0;

                if status.status == OrderStatusKind::Filled
                    && let Some(filled) = Decimal::from_f64_retain(status.filled)
                    && let Some(instrument) = self.instrument_provider.find(&active.instrument_id)
                {
                    let filled = filled.round_dp(u32::from(instrument.size_precision()));
                    if filled >= pending.reported_filled {
                        pending.reported_filled = filled;
                        active.last_status = Some(status.clone());
                    }
                }
                self.publish_terminal_locked(&mut state, status.order_id, false)?;
                return Ok(());
            }
        }
        let client_order_id = order.client_order_id;
        let instrument_id = order.instrument_id;

        if self.keep_unconfirmed_cancel(&mut *self.orders.lock()?, status.order_id, status, ts_init)
        {
            return Ok(());
        }

        self.update_order_avg_price(
            status.order_id,
            &instrument_id,
            status.average_fill_price.unwrap_or(0.0),
            status.filled,
        )?;

        let ib_order_status = IbOrderStatus::try_from(&status.status).ok();

        let locate_held =
            ib_order_status == Some(IbOrderStatus::Inactive) && status.why_held == "locate";
        // The status is read with the context before it, then recorded
        let read = {
            let now = tokio::time::Instant::now();
            let mut state = self.orders.lock()?;
            state.active_orders.get_mut(&status.order_id).map(|order| {
                let same = order.last_status.as_ref().is_some_and(|last| {
                    last.status == status.status
                        && last.why_held == status.why_held
                        && last.filled.to_bits() == status.filled.to_bits()
                });
                let read = StatusRead {
                    meaning: order_meaning(OrderFrame::Status(status), &order.order_context(now)),
                    repeated: same && !order.status_check_failed,
                    retry: same && order.status_check_failed,
                    locate_before: order.locate_held(),
                    request: order.open_request_at(now),
                };
                order.note_status(status);
                read
            })
        };

        if locate_held {
            log::warn!("Order {client_order_id} held for short-sell locate, order remains active");
            return Ok(());
        }

        let venue_order_id = parse::ib_venue_order_id(status.order_id, status.perm_id);
        let is_terminal = ib_order_status.is_some_and(IbOrderStatus::is_terminal);
        let acknowledgement = ib_order_status.and_then(IbOrderStatus::acknowledgement_status);

        if acknowledgement == Some(OrderStatus::Filled) {
            self.emit_order_accepted_if_needed(status.order_id, venue_order_id, ts_init)?;
        }

        if status.perm_id != 0 {
            let mut state = self.orders.lock()?;
            if let Some(order) = state.active_orders.get_mut(&status.order_id)
                && order.perm_id == 0
            {
                order.perm_id = status.perm_id;
            }
        }

        // TWS shows no order working while it holds it untransmitted, so a working status of a held
        // order the adapter is cancelling in order to reject it shows someone transmitted it first
        if acknowledgement == Some(OrderStatus::Accepted) {
            let transmitted_first = {
                let state = self.orders.lock()?;
                state.list_cancel_reasons.contains_key(&status.order_id)
                    && state
                        .active_orders
                        .get(&status.order_id)
                        .is_some_and(|order| order.api_pending_seen)
            };

            if transmitted_first {
                self.emit_order_accepted_if_needed(status.order_id, venue_order_id, ts_init)?;
            }
        }

        if let Some(read) = &read
            && self.handle_unsettled_status(&order, status, read)
        {
            return Ok(());
        }

        let status_str = status.status.as_str();

        match ib_order_status {
            _ if acknowledgement == Some(OrderStatus::Accepted) => {
                if self.emit_order_accepted_if_needed(status.order_id, venue_order_id, ts_init)? {
                    log::debug!("Order {client_order_id} accepted (IB status: {status_str})");
                } else {
                    log::debug!(
                        "Order {client_order_id} already accepted (IB status: {status_str})"
                    );
                }
            }
            Some(IbOrderStatus::Inactive) => {
                let reason = if status.why_held.is_empty() {
                    INACTIVE_REASON
                } else {
                    status.why_held.as_str()
                };

                // IB can report a working order as Inactive after it refuses a modify, even
                // after a partial fill, so a pending modify is rejected and the order kept
                if order.acknowledged
                    && self.emit_modify_rejected_if_pending(
                        &order,
                        status.order_id,
                        reason,
                        ts_init,
                    )?
                {
                    return Ok(());
                }

                if status.filled > 0.0 {
                    let mut state = self.orders.lock()?;
                    if !state
                        .active_orders
                        .get(&status.order_id)
                        .is_some_and(|active| {
                            active.client_order_id == client_order_id
                                && (active.perm_id == 0
                                    || order.perm_id == 0
                                    || active.perm_id == order.perm_id)
                        })
                    {
                        return Ok(());
                    }
                    self.emit_tracked_order_canceled(
                        &mut state,
                        status.order_id,
                        status.perm_id,
                        ts_init,
                    )?;
                    drop(state);
                    log::warn!(
                        "Order {client_order_id} canceled after partial fill when IB reported Inactive: {reason}",
                    );
                    return Ok(());
                } else if order.acknowledged {
                    log::warn!(
                        "IB reported accepted order {client_order_id} as Inactive, left working (venue state uncertain): {reason}",
                    );
                    return Ok(());
                } else if status.why_held.is_empty() {
                    if let Some(order) = self.orders.lock()?.active_orders.get_mut(&status.order_id)
                    {
                        order
                            .inactive_since
                            .get_or_insert_with(tokio::time::Instant::now);
                    }
                    log::debug!(
                        "Order {client_order_id} reported Inactive; awaiting IB's rejection notice"
                    );
                    return Ok(());
                } else {
                    self.reject_tracked_order(status.order_id, client_order_id, reason, ts_init)?;
                    log::warn!("Order {client_order_id} rejected: {reason}");
                }
            }
            Some(IbOrderStatus::Filled) => {
                self.spawn_missing_fills_recovery(status.order_id, status.filled);
                if parse::is_filled_below_estimate(status) {
                    self.emit_order_complete_at_filled(
                        &order,
                        status.filled,
                        venue_order_id,
                        ts_init,
                    )?;
                }
                log::debug!("Order {client_order_id} filled (IB status: {status_str})");
            }
            Some(IbOrderStatus::Cancelled | IbOrderStatus::ApiCancelled) => {
                return self.confirm_order_canceled(status.order_id, Some(status.perm_id), ts_init);
            }
            // The cancel request publishes PENDING_CANCEL; IB also reports PendingCancel for
            // orders nobody asked to cancel, such as a filled forex cash quantity order
            Some(IbOrderStatus::PendingCancel) => {
                log::debug!("Order {client_order_id} pending cancel (IB status: {status_str})");
            }
            _ => {
                log::debug!("Order status update for order {client_order_id}: {status_str}");
            }
        }

        if is_terminal {
            self.orders
                .lock()?
                .evict_terminal(client_order_id, status.order_id);
        }

        Ok(())
    }

    // Reads IB's order lists for an order whose status the library cannot read, instead of acting
    // on the status. Returns whether it handled the status. A status in the locate context, a
    // status of a kind whose handling is kept, and a status that is read keep their handling.
    fn handle_unsettled_status(
        &self,
        order: &TrackedOrder,
        status: &IBOrderStatus,
        read: &StatusRead,
    ) -> bool {
        if read.meaning != Some(OrderMeaning::Unsettled) || read.locate_before {
            return false;
        }
        let client_order_id = order.client_order_id;
        let status_str = status.status.as_str();

        let kind = match status.status {
            OrderStatusKind::Submitted | OrderStatusKind::PreSubmitted => CheckKind {
                accept_listed: !order.acknowledged,
                ..CheckKind::default()
            },
            OrderStatusKind::ApiPending
            | OrderStatusKind::PendingSubmit
            | OrderStatusKind::PendingCancel => CheckKind::default(),
            OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled => CheckKind {
                terminal: true,
                canceled: true,
                ..CheckKind::default()
            },
            // An unaccepted order with a cancel or modify pending is no longer rejected after 3 s
            // of waiting for a notice: IB's lists settle it. The other contexts keep the wait, and
            // an accepted order with a modify pending keeps its refused modify
            OrderStatusKind::Inactive => {
                if order.acknowledged
                    || !status.why_held.is_empty()
                    || status.filled > 0.0
                    || !matches!(
                        read.request,
                        Some(OrderRequest::Modify | OrderRequest::Cancel)
                    )
                {
                    return read.repeated
                        && !(order.acknowledged && order.pending_modify.is_some());
                }
                CheckKind {
                    terminal: true,
                    ..CheckKind::default()
                }
            }
            _ => return false,
        };

        if read.repeated {
            log::debug!("Order {client_order_id} repeated IB status {status_str}; not read again");
            return true;
        }

        let Ok(state) = self.orders.lock() else {
            return false;
        };

        // The unconfirmed orders read the lists for an order they hold
        if state.unconfirmed.contains(status.order_id) {
            log::debug!(
                "IB status {status_str} of order {client_order_id}, which the unconfirmed orders hold, is left to their reads"
            );
            return true;
        }
        drop(state);

        if let Some(venue_ctx) = &self.venue {
            log::debug!(
                "IB status {status_str} of order {client_order_id} proves nothing; checking whether IB lists it"
            );
            self.request_presence_check(
                venue_ctx,
                status.order_id,
                client_order_id,
                None,
                None,
                if order.acknowledged || kind.terminal {
                    COMPLETED_LOOKUP_WITHIN_ACCEPTED
                } else {
                    Duration::ZERO
                },
                None,
                CheckKind {
                    retry: read.retry,
                    ..kind
                },
            );
        }
        true
    }

    // Recovers a filled order from its executions when the fills sent for it fall short of
    // `filled` once every execution IB sent has had time to go out. Paper TWS once sent a combo
    // order's Filled status and no execution frames, which left the order without its fills
    // until the next mass status.
    fn spawn_missing_fills_recovery(&self, order_id: i32, filled: f64) {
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
    fn spawn_unlisted_fills_recovery(&self, order_id: i32, client_order_id: ClientOrderId) {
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

    fn spawn_terminal_retry(&self, order_id: i32) {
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

    // A reconciliation update to the filled quantity closes the order, before or after its fills
    // arrive, instead of leaving IB's estimate of the base quantity open
    fn emit_order_complete_at_filled(
        &self,
        order: &TrackedOrder,
        filled: f64,
        venue_order_id: VenueOrderId,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let instrument = self
            .instrument_provider
            .find(&order.instrument_id)
            .with_context(|| format!("Instrument {} not found", order.instrument_id))?;
        let event = OrderUpdated::new(
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
            order.client_order_id,
            Quantity::new(filled, instrument.size_precision()),
            UUID4::new(),
            ts_init,
            ts_init,
            true,
            Some(venue_order_id),
            Some(self.account_id),
            None,
            None,
            None,
            false,
            None,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Updated(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order updated event: {e}"))
    }

    fn emit_order_canceled(
        &self,
        order: &TrackedOrder,
        venue_order_id: VenueOrderId,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let event = order.canceled(
            Some(venue_order_id),
            self.account_id,
            ts_init,
            ts_init,
            order.pending_cancel_command_id,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Canceled(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order canceled event: {e}"))
    }

    fn confirm_order_canceled(
        &self,
        order_id: i32,
        perm_id: Option<i64>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;
        if state.pending_terminal(order_id).is_some()
            || (perm_id.is_none() && state.what_if_order_ids.contains(&order_id))
        {
            return Ok(());
        }

        if perm_id.is_none() && state.order_notice_route_ambiguous(order_id) {
            log::warn!("IB discard notice has no permanent ID for shared order ID {order_id}");
            return Ok(());
        }

        let Some(order) = state.active_orders.get_mut(&order_id) else {
            return Ok(());
        };

        if order.perm_id == 0
            && let Some(perm_id) = perm_id.filter(|&perm_id| perm_id > 0)
        {
            order.perm_id = perm_id;
        }
        let mut facts = OrderFacts::from(&*order);
        // An order cancelled with its list is rejected unless it worked, whoever cancels it first
        facts.cleanup_cancel_pending |= state.list_cancel_reasons.contains_key(&order_id);
        let actions = state.unconfirmed.step(
            UnconfirmedEvent::CancelConfirmed { order_id, facts },
            tokio::time::Instant::now(),
        );
        self.perform_unconfirmed_actions(&mut state, actions, ts_init);
        Ok(())
    }

    // TWS answers a cancel with `ApiCancelled` and no permanent ID both for an order it never
    // sends and for one it holds and can still send. Records that answer, and returns whether TWS
    // had reported the order `ApiPending`, which keeps it open
    fn keep_unconfirmed_cancel(
        &self,
        state: &mut OrderTrackerState,
        order_id: i32,
        status: &IBOrderStatus,
        ts_init: UnixNanos,
    ) -> bool {
        if status.status != OrderStatusKind::ApiCancelled
            || status.perm_id != 0
            || status.filled > 0.0
        {
            return false;
        }

        // A kept order stays kept once its cancel is handed back, with no cancel flagged
        let Some(order) = state.active_orders.get_mut(&order_id).filter(|order| {
            order.perm_id == 0
                && order.filled.is_zero()
                && (order.cancel_flagged() || order.cancel_unconfirmed)
        }) else {
            return false;
        };
        let repeated = std::mem::replace(&mut order.cancel_unconfirmed, true);
        if !order.api_pending_seen {
            return false;
        }

        if !repeated {
            log::warn!(
                "TWS has not confirmed the cancel of order {} (IB order ID {order_id}) and can still send it, so the order stays open",
                order.client_order_id
            );
        }
        self.reject_first_unconfirmed_cancel(order, order_id, ts_init);
        state.step_unconfirmed(UnconfirmedTrackerEvent::OrderClosed(order_id));
        true
    }

    fn reject_first_unconfirmed_cancel(
        &self,
        order: &mut TrackedOrder,
        order_id: i32,
        ts_init: UnixNanos,
    ) {
        if !order.pending_cancel || order.unconfirmed_cancel_rejected {
            return;
        }
        order.unconfirmed_cancel_rejected = true;
        self.emit_tracked_cancel_rejected(order, order_id, UNCONFIRMED_CANCEL_REASON, ts_init);
    }

    // Takes an order whose cancel TWS had not confirmed and that it now works with a permanent ID,
    // and returns whether the cancel must go out again
    fn reopen_unconfirmed_cancel(
        &self,
        order_id: i32,
        client_order_id: ClientOrderId,
        perm_id: i64,
        ts_init: UnixNanos,
    ) -> anyhow::Result<bool> {
        if perm_id <= 0 {
            return Ok(false);
        }
        let venue_order_id = ib_venue_order_id(order_id, perm_id);
        let (strategy_cancel, command_id) = {
            let mut state = self.orders.lock()?;
            let active = state.active_orders.contains_key(&order_id);
            let Some(order) = state.order_mut(order_id).filter(|order| {
                order.client_order_id == client_order_id && order.cancel_unconfirmed
            }) else {
                return Ok(false);
            };
            order.cancel_unconfirmed = false;
            order.perm_id = perm_id;
            let command_id = order.pending_cancel_command_id;
            log::warn!(
                "TWS works order {client_order_id} (IB order ID {order_id}) after it answered the cancel without confirming it, so the cancel goes out again"
            );

            if active {
                self.emit_order_accepted_and_replay(order, venue_order_id, ts_init, ts_init)?;
                order.open_request(OrderRequest::Cancel);
                (
                    std::mem::replace(&mut order.pending_cancel, false),
                    command_id,
                )
            } else {
                (false, command_id)
            }
        };

        // The acceptance moves the order out of PENDING_CANCEL, so the pending cancel goes out again
        if strategy_cancel {
            self.emit_order_pending_cancel(client_order_id, venue_order_id, ts_init, command_id)?;
        }
        Ok(true)
    }

    // Ends the pending cancel of a tracked order, which stays working
    fn emit_tracked_cancel_rejected(
        &self,
        order: &mut TrackedOrder,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
    ) {
        order.pending_cancel = false;
        order.close_unsent_request(OrderRequest::Cancel);
        let client_order_id = order.client_order_id;
        let event = OrderCancelRejected::new(
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
            client_order_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(ib_venue_order_id(order_id, order.perm_id)),
            Some(self.account_id),
            order.pending_cancel_command_id,
        );

        // An unconfirmed cancel is still to be carried out, so its command stays recorded
        if !order.cancel_unconfirmed {
            order.pending_cancel_command_id = None;
            order.pending_cancel_ambiguous = false;
        }

        if let Err(e) = self
            .exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::CancelRejected(event)))
        {
            log::error!("Failed to send order cancel rejected event: {e}");
            return;
        }
        log::warn!("Cancel of order {client_order_id} rejected: {reason}");
    }

    // Gives a strategy back its pending cancel of an order whose second cancel was not sent
    fn reject_unsent_cancel(&self, order_id: i32, error: &str) {
        let Ok(mut state) = self.orders.lock() else {
            log::error!("Cannot reject the cancel of IB order ID {order_id}: order state lost");
            return;
        };
        let Some(order) = state
            .active_orders
            .get_mut(&order_id)
            .filter(|order| order.pending_cancel)
        else {
            return;
        };
        let reason = format!("TWS works the order and its cancel could not be sent again: {error}");
        self.emit_tracked_cancel_rejected(order, order_id, &reason, self.clock.get_time_ns());
    }

    // Sends the cancel of an order again, without holding up the order updates. `restored` is a
    // cancel a restart forgot, which the next working row sends if this send does not complete
    fn spawn_cancel_again(&self, order_id: i32, restored: Option<CancelWhenWorked>) {
        let Some(venue) = &self.venue else {
            log::warn!("Cannot cancel IB order ID {order_id} again without access to TWS");
            return;
        };
        let client = Arc::clone(&venue.client);
        let timeout_dur = Duration::from_secs(venue.request_timeout_secs);
        let session = self.clone();
        let future = async move {
            let send = async {
                client.wait_connected().await?;
                client.cancel_order(order_id).await.map(drop)
            };
            let error = match tokio::time::timeout(timeout_dur, send).await {
                Ok(Ok(())) => {
                    if let Some(cancel) = restored {
                        cancel.sent();
                    }
                    return;
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => "the send timed out".to_string(),
            };
            log::warn!("Cannot cancel IB order ID {order_id} again: {error}");
            drop(restored);
            session.reject_unsent_cancel(order_id, &error);
        };

        if let Err(e) = venue.tasks.spawn(future) {
            log::warn!("Skipping the cancel of IB order ID {order_id}, shutdown began: {e}");
        }
    }

    pub(super) fn confirm_queried_order_canceled(
        &self,
        client_order_id: ClientOrderId,
        status: &IBOrderStatus,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;

        if let Some(order_id) = state.order_id_map.get(&client_order_id).copied()
            && self.keep_unconfirmed_cancel(&mut state, order_id, status, ts_init)
        {
            return Ok(());
        }

        // A cancel inferred from a lookup is not attributed to a command
        if let Some(order) = state.order_by_client_mut(client_order_id) {
            order.pending_cancel_command_id = None;
        }
        let Some((order, order_id)) = state
            .auxiliary_orders
            .get(&client_order_id)
            .map(|order| (order, None))
            .or_else(|| {
                let id = *state.order_id_map.get(&client_order_id)?;
                Some((state.active_orders.get(&id)?, Some(id)))
            })
        else {
            return Ok(());
        };
        let reported_perm_id = status.perm_id;

        if order.client_order_id != client_order_id
            || (order_id.is_none() && (reported_perm_id <= 0 || order.perm_id == 0))
            || (order.perm_id != 0 && reported_perm_id != 0 && order.perm_id != reported_perm_id)
        {
            return Ok(());
        }

        let perm_id = reported_perm_id.max(order.perm_id);
        let duplicate = state
            .incarnation_parents
            .get(&perm_id)
            .is_some_and(|parent| *parent != client_order_id);

        if duplicate {
            let Some(member) = state
                .incarnation_member(perm_id)
                .filter(|member| !member.terminal)
            else {
                return Ok(());
            };

            if status.filled > member.filled_resolved {
                log::warn!(
                    "IB confirmed cancellation of duplicate order {client_order_id}; waiting for its unreported fills"
                );
                return Ok(());
            }
        } else if order_id.is_none() {
            return Ok(());
        }

        if let Some(order_id) = order_id {
            self.emit_tracked_order_canceled(&mut state, order_id, perm_id, ts_init)?;
        } else {
            self.emit_order_canceled(order, ib_venue_order_id(0, perm_id), ts_init)?;
            state.auxiliary_orders.remove(&client_order_id);
        }

        if duplicate {
            state.observe_incarnation_status(&IBOrderStatus {
                perm_id,
                ..status.clone()
            });
            state.archive_finished_groups();
        }
        Ok(())
    }

    fn emit_tracked_order_canceled(
        &self,
        state: &mut OrderTrackerState,
        order_id: i32,
        perm_id: i64,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        if state.pending_terminal(order_id).is_some() {
            return Ok(());
        }
        let order = state
            .active_orders
            .get(&order_id)
            .with_context(|| format!("IB order ID {order_id} is no longer tracked"))?;
        let client_order_id = order.client_order_id;
        let venue_order_id = ib_venue_order_id(order_id, perm_id);
        self.emit_order_canceled(order, venue_order_id, ts_init)?;
        state.evict_terminal(client_order_id, order_id);
        Ok(())
    }

    fn reject_tracked_order(
        &self,
        order_id: i32,
        client_order_id: ClientOrderId,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut state = self.orders.lock()?;
        if state.active_orders.get(&order_id).is_none_or(|order| {
            order.client_order_id != client_order_id || order.terminal_pending.is_some()
        }) {
            return Ok(());
        }
        self.reject_and_evict(&mut state, order_id, reason, ts_init)
    }

    // Emits `OrderRejected` for a tracked order, stops tracking it, and cancels the rest of its
    // linked list
    fn reject_and_evict(
        &self,
        state: &mut OrderTrackerState,
        order_id: i32,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let Some(order) = state.active_orders.get(&order_id) else {
            return Ok(());
        };
        let client_order_id = order.client_order_id;
        self.emit_order_rejected(order, reason, ts_init)?;
        self.cancel_refused_list(state, order_id, client_order_id, reason);
        state.evict_terminal(client_order_id, order_id);
        Ok(())
    }

    // Cancels the rest of the linked list whose leg `order_id` IB refused, while its entry has no
    // fill, and otherwise logs that a position can be unprotected
    fn cancel_refused_list(
        &self,
        state: &mut OrderTrackerState,
        order_id: i32,
        client_order_id: ClientOrderId,
        reason: &str,
    ) {
        let Some(entry_id) = state.list_entries.remove(&order_id) else {
            if let Some(parent) = state.restored_parents.get(&order_id)
                && let Some(order) = state.order(order_id)
            {
                log::error!(
                    "IB refused {client_order_id}, a child of {parent}: {reason}; the adapter did not submit their list, so it cancels nothing and the {} position may be unprotected",
                    order.instrument_id
                );
            }
            // IB refuses the children of a refused entry itself
            state.list_entries.retain(|_, &mut entry| entry != order_id);
            return;
        };
        let mut legs: Vec<i32> = state
            .list_entries
            .iter()
            .filter_map(|(&leg, &entry)| (entry == entry_id).then_some(leg))
            .collect();
        legs.sort_unstable();
        let refusal = format!("IB refused {client_order_id} of a linked order list: {reason}");
        let Some((entry, instrument_id)) = state
            .order(entry_id)
            .map(|order| (order.client_order_id, order.instrument_id))
        else {
            log::error!(
                "{refusal}; the state of its entry (IB order ID {entry_id}) is not known, so nothing is cancelled and a position may be unprotected"
            );
            return;
        };

        if [entry_id, order_id]
            .iter()
            .chain(&legs)
            .any(|&id| state.shows_fill(id))
        {
            log::error!(
                "{refusal}; its entry {entry} has filled, so nothing is cancelled and the {instrument_id} position may be unprotected"
            );
            return;
        }
        // A refusal that terminal recovery finds cancels nothing
        let Some(venue) = self.venue.as_ref().filter(|venue| {
            state.pending_terminal(order_id).is_none()
                && !Self::is_entry_state_unknown(state, venue, entry_id)
        }) else {
            log::error!(
                "{refusal}; the state of its entry {entry} is not known, so nothing is cancelled and the {instrument_id} position may be unprotected"
            );
            return;
        };
        log::warn!("{refusal}; cancelling its entry {entry} and the other legs");
        let cancel_reason = Ustr::from(&format!(
            "Cancelled with its linked order list: IB refused {client_order_id}: {reason}"
        ));

        for &id in std::iter::once(&entry_id).chain(&legs) {
            state.list_entries.remove(&id);

            if state.active_orders.contains_key(&id) {
                state.list_cancel_reasons.insert(id, cancel_reason);
            }
        }
        let entry_end = state.active_orders.contains_key(&entry_id).then(|| {
            let (ended, entry_end) = tokio::sync::oneshot::channel();
            state.list_entry_ends.insert(entry_id, ended);
            entry_end
        });
        let list = RefusedList {
            entry_id,
            entry,
            instrument_id,
            legs,
            refusal,
            socket_session: venue.client.restored_outages().socket,
        };
        let client = Arc::clone(&venue.client);
        let timeout = Duration::from_secs(venue.request_timeout_secs);
        let cancellation = venue.cancellation.child_token();
        let session = self.clone();
        let future = async move {
            tokio::select! {
                () = session.cancel_list(&client, list, entry_end, timeout) => {}
                () = cancellation.cancelled() => {}
            }
        };

        if let Err(e) = venue.tasks.spawn(future) {
            log::warn!("Cannot cancel the linked order list of order {client_order_id}: {e}");
        }
    }

    // A fill of the entry can be unknown while missed updates are read back, while IB has yet
    // to show that it created the entry, or while TWS has lost its link with the entry open
    fn is_entry_state_unknown(
        state: &OrderTrackerState,
        venue: &NoticeVenueContext,
        entry_id: i32,
    ) -> bool {
        venue.recovery.lock().running
            || state.pending_terminal(entry_id).is_some()
            || state.unconfirmed.contains(entry_id)
            || (state.active_orders.contains_key(&entry_id)
                && matches!(venue.client.link_state().tws, TwsLink::Lost { .. }))
    }

    // Why a cancel of a refused list, decided on the socket session `socket_session`, must not be
    // written now
    fn refused_list_withholding(
        &self,
        state: &OrderTrackerState,
        list: &RefusedList,
        socket_session: u64,
    ) -> Option<Withholding> {
        if std::iter::once(&list.entry_id)
            .chain(&list.legs)
            .any(|&id| state.shows_fill(id))
        {
            return Some(Withholding::EntryFilled);
        }
        let Some(venue) = self
            .venue
            .as_ref()
            .filter(|venue| !Self::is_entry_state_unknown(state, venue, list.entry_id))
        else {
            return Some(Withholding::EntryUnknown);
        };
        (venue.client.restored_outages().socket != socket_session)
            .then_some(Withholding::SocketChanged)
    }

    // Sends the cancels of orders of a refused list, checking the entry again as each is written.
    // The first one withheld ends them and is logged. Returns those whose cancel did not go out,
    // and whether one was withheld
    async fn cancel_refused_orders(
        &self,
        client: &Client,
        list: &RefusedList,
        order_ids: &[i32],
        ib_order_ids: &AHashMap<ClientOrderId, i32>,
        socket_session: u64,
        timeout: Duration,
    ) -> (Vec<(i32, CleanupMissCause)>, bool) {
        let mut withheld = None;
        let failed = self
            .send_cleanup_cancels(client, order_ids, ib_order_ids, timeout, |state| {
                let Some(withholding) = self.refused_list_withholding(state, list, socket_session)
                else {
                    return true;
                };
                let open: Vec<String> = std::iter::once(&list.entry_id)
                    .chain(&list.legs)
                    .filter_map(|id| state.active_orders.get(id))
                    .filter(|order| !order.pending_cleanup_cancel)
                    .map(|order| order.client_order_id.to_string())
                    .collect();
                withheld = Some((withholding, open.join(", ")));
                false
            })
            .await;
        let Some((withholding, open)) = withheld else {
            return (failed, false);
        };
        let RefusedList {
            entry,
            instrument_id,
            refusal,
            ..
        } = list;
        // The legs are cancelled only once the entry has ended
        let entry_ended = !order_ids.contains(&list.entry_id);
        let why = match withholding {
            Withholding::EntryFilled => format!("its entry {entry} has filled"),
            Withholding::EntryUnknown if entry_ended => {
                "missed order updates are still being read back".to_string()
            }
            Withholding::EntryUnknown => format!("the state of its entry {entry} is not known"),
            Withholding::SocketChanged => {
                "the socket to TWS changed since the cancel was decided".to_string()
            }
        };

        if entry_ended && !matches!(withholding, Withholding::EntryFilled) {
            log::error!(
                "{refusal}; its entry {entry} ended without a fill, but {why}, so no cancel is sent for {open}, which can still be open at IB, where a fill opens a position in {instrument_id}"
            );
        } else {
            log::error!(
                "{refusal}; {why}, so no further cancel is sent and the {instrument_id} position may be unprotected; {open} can still be open or held at TWS, where a held order stays across a client disconnect"
            );
        }

        if let Ok(mut state) = self.orders.lock() {
            state.list_entry_ends.remove(&list.entry_id);

            for id in std::iter::once(&list.entry_id).chain(&list.legs) {
                if state
                    .active_orders
                    .get(id)
                    .is_some_and(|order| !order.pending_cleanup_cancel)
                {
                    state.list_cancel_reasons.remove(id);
                }
            }
        }
        (failed, true)
    }

    // Cancels the entry of a refused list and, once it ends without a fill, the legs still open:
    // IB cancels the children of a working entry with it, but leaves those of a held one. No leg
    // is cancelled before, so a fill that overtakes the cancel keeps its exits
    async fn cancel_list(
        &self,
        client: &Client,
        list: RefusedList,
        entry_end: Option<tokio::sync::oneshot::Receiver<bool>>,
        timeout: Duration,
    ) {
        let RefusedList {
            entry_id,
            ref entry,
            instrument_id,
            ref legs,
            ref refusal,
            mut socket_session,
        } = list;

        if let Some(entry_end) = entry_end {
            let ib_order_ids = self.tracked_ib_order_ids(&[entry_id]);
            let (failed, withheld) = self
                .cancel_refused_orders(
                    client,
                    &list,
                    &[entry_id],
                    &ib_order_ids,
                    socket_session,
                    timeout,
                )
                .await;

            if withheld {
                return;
            }

            if !failed.is_empty() {
                // A cancel left for later could reach a transmitted entry after it filled
                let transmitted = self.orders.lock().is_ok_and(|state| {
                    std::iter::once(&entry_id)
                        .chain(legs)
                        .any(|&id| state.shows_transmission(id))
                });

                if transmitted {
                    log::error!(
                        "{refusal}; the cancel of its entry {entry} did not go out, so nothing more is cancelled and the {instrument_id} position may be unprotected"
                    );
                    return;
                }
                self.check_uncancelled_linked_orders(&failed, &ib_order_ids);
            }

            match entry_end.await {
                // The cancels of the legs are decided now, on this socket session
                Ok(false) => socket_session = client.restored_outages().socket,
                Ok(true) => {
                    log::error!(
                        "{refusal}; its entry {entry} filled before its cancel, so no other leg is cancelled and the {instrument_id} position may be unprotected"
                    );
                    return;
                }
                // The entry's tracking was dropped, as for an order that never went out
                Err(_) => return,
            }
        }
        let ib_order_ids = self.tracked_ib_order_ids(legs);
        let (failed, _) = self
            .cancel_refused_orders(client, &list, legs, &ib_order_ids, socket_session, timeout)
            .await;

        if !failed.is_empty() {
            self.check_uncancelled_linked_orders(&failed, &ib_order_ids);
        }
    }

    fn tracked_ib_order_ids(&self, order_ids: &[i32]) -> AHashMap<ClientOrderId, i32> {
        let Ok(state) = self.orders.lock() else {
            return AHashMap::new();
        };
        order_ids
            .iter()
            .filter_map(|&id| Some((state.active_orders.get(&id)?.client_order_id, id)))
            .collect()
    }

    fn emit_order_rejected(
        &self,
        order: &TrackedOrder,
        reason: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        // Without a strategy cancel pending, a recorded command is the one whose cleanup cancels
        // the order
        let causation_id = order
            .pending_cancel_command_id
            .filter(|_| !order.pending_cancel);
        let event = order.rejected(
            self.account_id,
            Ustr::from(reason),
            ts_init,
            ts_init,
            causation_id,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Rejected(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order rejected event: {e}"))
    }

    // Emits a paired execution with its commission report, or with zero commission when IB
    // sends no report for its kind. A combo fill's legs go out first, as the leg fills carry the
    // account changes and the combo fill completes the spread order.
    async fn handle_paired_execution(&self, fill: Fill, ts_init: UnixNanos) -> anyhow::Result<()> {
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

    pub(super) async fn handle_execution_data(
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
    fn loaded_instrument_id(&self, contract: &Contract) -> Option<InstrumentId> {
        self.resolve_contract_instrument_id(contract, ContractSource::Execution)
            .ok()
            .filter(|instrument_id| self.instrument_provider.find(instrument_id).is_some())
    }

    // Applies a late commission report to the held fill of its execution, returning whether one
    // was held. The currency is checked even when the fill is out, as the fee is then lost
    fn apply_late_commission(&self, report: &CommissionAndFeesReport) -> anyhow::Result<bool> {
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

    // Reports a duplicate broker order under its own client order ID. A status showing fills
    // the engine has not received resolves them first, so no fill is inferred from the status.
    fn report_duplicate_order(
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
    fn hold_fill(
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
    pub(super) fn forward_held_fills(&self, target: IbOrderSelector) -> anyhow::Result<()> {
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
    pub(super) async fn resolve_held_fills(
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

    pub(super) fn update_order_avg_price(
        &self,
        order_id: i32,
        instrument_id: &InstrumentId,
        avg_fill_price: f64,
        filled: f64,
    ) -> anyhow::Result<()> {
        if filled <= 0.0 || !parse::should_use_avg_fill_price(avg_fill_price, instrument_id) {
            return Ok(());
        }

        let Some(instrument) = self.instrument_provider.find(instrument_id) else {
            anyhow::bail!(
                "Cannot update IB order {order_id} average price: instrument {instrument_id} is unavailable"
            );
        };

        let price_magnifier = self.instrument_provider.get_price_magnifier(instrument_id);
        let converted_avg_price = from_ib_price(avg_fill_price, price_magnifier);
        let avg_px = Price::new(converted_avg_price, instrument.price_precision());

        let mut state = self.orders.lock()?;

        let order = state.active_orders.get_mut(&order_id).with_context(|| {
            format!("Tracked state not found for Interactive Brokers order {order_id}")
        })?;

        order.avg_px = Some(avg_px);

        Ok(())
    }

    pub(super) fn resolve_contract_instrument_id(
        &self,
        contract: &Contract,
        source: ContractSource,
    ) -> anyhow::Result<InstrumentId> {
        self.instrument_provider
            .resolve_instrument_id_for_contract(contract, source)
            .context("Failed to resolve IBKR contract to instrument ID")
    }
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

/// Why a cancel of a refused list is not written.
#[derive(Clone, Copy)]
enum Withholding {
    EntryFilled,
    EntryUnknown,
    SocketChanged,
}

/// A linked list with a refused leg, whose entry and other legs are to be cancelled.
struct RefusedList {
    entry_id: i32,
    entry: ClientOrderId,
    instrument_id: InstrumentId,
    legs: Vec<i32>,
    /// Which leg IB refused and why, which opens each log line about the list.
    refusal: String,
    /// The socket session on which the refusal was acted on.
    socket_session: u64,
}

/// The open orders, completed orders, and current day's executions IB lists, read once for a
/// recovery so every order it resolves is resolved from the same three replies.
struct OrderSnapshot {
    /// The [`OrderTrackerState::terminal_evidence_seq`] the read took when it began.
    evidence_seq: u64,
    open: Vec<ibapi::orders::OrderData>,
    // Needed only for an order the open orders do not list
    completed: anyhow::Result<Vec<ibapi::orders::OrderData>>,
    executions: Vec<Executions>,
}

fn recovery_socket_changed(error: &ibapi::Error) -> bool {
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
    async fn read(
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
            instrument_provider
                .load_reported_contracts(
                    client,
                    executions.iter().filter_map(|row| match row {
                        Executions::ExecutionData(data) => Some(&data.contract),
                        Executions::CommissionAndFeesReport(_) => None,
                    }),
                    half_time_left(),
                )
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
    fn recover_order(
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
            session.order_details(
                data,
                completed,
                &self.executions,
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
pub(super) fn link_held_since(client: &Client, started: RestoredOutages) -> bool {
    client.is_connected()
        && !matches!(client.link_state().tws, TwsLink::Lost { .. })
        && client.restored_outages() == started
}

#[cfg(test)]
mod tests {
    use ibapi::{
        contracts::Contract,
        orders::{Order, OrderData, OrderState},
    };
    use nautilus_model::types::Price;
    use rstest::rstest;

    use super::*;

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

    fn open_order_data(order: Order) -> OrderData {
        OrderData {
            contract: Contract::default(),
            order,
            order_state: OrderState::default(),
        }
    }

    #[rstest]
    #[case::request_less(None, log::Level::Debug)]
    #[case::order_scoped(Some(7), log::Level::Warn)]
    fn test_informational_notice_log_level(
        #[case] request_id: Option<i32>,
        #[case] expected: log::Level,
    ) {
        let notice = Notice {
            request_id,
            code: 2100,
            message: "API client has been unsubscribed from account data.".to_string(),
            error_time: None,
            advanced_order_reject_json: None,
        };

        assert_eq!(informational_notice_log_level(&notice), expected);
    }

    // The 201 paper TWS sent after a what-if AAPL BUY 200,000 LMT 100 on 2026-11-24
    #[rstest]
    #[case::order_rejection(201, false, false, true)]
    #[case::what_if_rejection(201, true, false, false)]
    #[case::terminal_rejection(201, false, true, false)]
    #[case::other_error(10_148, false, false, false)]
    fn test_is_unknown_order_rejection(
        #[case] code: i32,
        #[case] what_if: bool,
        #[case] terminal: bool,
        #[case] expected: bool,
    ) {
        let notice = Notice {
            request_id: Some(6),
            code,
            message: "Order rejected - reason:YOUR ORDER IS NOT ACCEPTED. IN ORDER TO OBTAIN THE DESIRED POSITION YOUR EQUITY WITH LOAN VALUE [524712.90 USD] MUST EXCEED THE INITIAL MARGIN [23123372.31 USD]".to_string(),
            error_time: None,
            advanced_order_reject_json: None,
        };

        assert_eq!(
            is_unknown_order_rejection(&notice, what_if, terminal),
            expected
        );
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
            order_type: order_type.parse().ok(),
            limit_price,
            aux_price,
            ..Default::default()
        });

        let (price, trigger_price) = ExecutionSession::open_order_price_fields(&order_data, 100, 4);

        assert_eq!(price, expected_price.map(Price::from));
        assert_eq!(trigger_price, expected_trigger.map(Price::from));
    }

    #[rstest]
    fn test_open_order_price_fields_divide_magnified_trailing_trigger() {
        let order_data = open_order_data(Order {
            order_type: "TRAIL".parse().ok(),
            aux_price: Some(5.25),
            trail_stop_price: Some(481.25),
            ..Default::default()
        });

        let (price, trigger_price) = ExecutionSession::open_order_price_fields(&order_data, 100, 4);

        assert_eq!(price, None);
        assert_eq!(trigger_price, Some(Price::from("4.8125")));
    }
}
