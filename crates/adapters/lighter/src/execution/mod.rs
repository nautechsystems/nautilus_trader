// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Live execution client for the Lighter adapter.
//!
//! This module hosts the [`LighterExecutionClient`] that wires the platform
//! execution engine to the Lighter L2 sequencer. Order submission,
//! cancellation, and modification use signed WebSocket trading transactions.
//! Reconciliation and report generation combine Lighter's account WebSocket
//! streams with the HTTP read endpoints.
//!
//! Auth-token rotation is owned by this execution client and refreshes the
//! private account-stream subscriptions on
//! [`crate::websocket::client::LighterWebSocketClient`].

mod binary_options;
mod orders;
mod probes;
mod recovery;
mod reports;
mod settlement;
mod startup;
mod stream;
mod transactions;

use std::{
    collections::BTreeSet,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::AHashSet;
use anyhow::Context;
use async_trait::async_trait;
use nautilus_common::{
    clients::{ExecutionClient, ExecutionReportTask},
    enums::{LogColor, LogLevel},
    live::{
        runner::{get_exec_event_sender, try_get_data_event_sender, try_get_exec_event_sender},
        timer::LiveTimer,
    },
    log_debug,
    messages::{
        DataEvent,
        execution::{
            BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder,
            GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
            GeneratePositionStatusReports, ModifyOrder, QueryAccount, QueryOrder, SubmitOrder,
            SubmitOrderList,
        },
    },
    msgbus,
    msgbus::{InstrumentSubscription, TypedHandler, switchboard::get_instruments_pattern},
};
use nautilus_core::{
    DurationNanos, UUID4, UnixNanos,
    params::Params,
    string::secret::SecretString,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControlFactory,
    book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS,
    execution::failure::CommandFailure,
    task::{TaskGroup, TaskGroupGuard, TaskJoinOutcome, TaskSlot, finish_task},
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{AccountType, OmsType},
    events::{OrderDeniedReason, OrderEventAny},
    identifiers::{AccountId, ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
    orders::Order,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, MarginBalance},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use self::{
    binary_options::{
        BinaryOptionExecutionState, is_binary_option_in_payout, is_binary_option_instrument,
        recover_binary_option_instrument_if_needed, spawn_binary_option_periodic_refresh,
        sync_binary_option_rest_order_collateral,
    },
    orders::{
        cancel_order_from_cancel_all, grouped_submit_denial_reason, is_grouped_order,
        local_submit_denial_reason,
    },
    probes::release_modify_events,
    recovery::{
        bind_cached_child_order, on_applied_fill, recover_terminal_reports, request_child_recovery,
        request_child_report_recoveries, spawn_child_recoveries,
    },
    reports::{
        AppliedFillSubscription, cached_position_reports, collect_order_for_report,
        ensure_order_absence_ready, ensure_order_report_ready, finish_fill_reports,
        finish_order_reports, is_unowned_child_cancel, order_shape_pending,
        resolve_order_report_lookup, restore_reconciled_order,
    },
    transactions::{
        BatchOrderPlan, NONCE_CONNECTION_EPOCH_UNAVAILABLE, ReservedTxContext, TxDispatchGuard,
        TxSendReservation, TxSendSequencer, classify_lighter_ws_command_failure,
        command_failure_reason, lighter_http_error_is_definite_api_rejection, rollback_tx_dispatch,
        warn_pending_sendtx_unknown,
    },
};
use crate::{
    common::{
        consts::{
            DISCONNECT_TIMEOUT, SCHEDULED_CANCEL_MAX_DELAY_SECS, SCHEDULED_CANCEL_MIN_DELAY_SECS,
        },
        credential::Credential,
        deployment,
        enums::{
            LighterAccountTier, LighterCancelAllTimeInForce, LighterDeployment,
            LighterPositionMarginMode, LighterProductType, LighterTxType,
        },
        rate_limit::{LighterTxRateLimiter, await_tx_quota, build_tx_rate_limiter, resolve_quota},
        settlement::CloseBarrierRegistration,
        symbol::{
            MARKET_ID_INFO_KEY, MarketRegistry, format_binary_option_instrument_id_with_venue,
            format_instrument_id_with_venue, format_venue_symbol, product_type_from_instrument_id,
        },
    },
    config::{
        LighterBinaryOptionsConfig, LighterExecutionClientConfig,
        validate_binary_options_for_deployment, validate_execution_venue,
        validate_execution_ws_url, validate_market_order_slippage_bps, validate_proxy_url,
        validate_scheduled_cancel_timeout,
    },
    http::{
        client::{LighterHttpClient, LighterRawHttpClient},
        error::LighterHttpError,
        models::{LighterAccountDetail, LighterSendTxRequest},
    },
    signing::{
        auth_token::build_auth_token_for,
        tx::{ApproveIntegratorTxInfo, TxInfoJson, UpdateLeverageTxInfo},
    },
    websocket::{
        LighterWsError, USER_STREAMS_ENDPOINT,
        client::{LighterWebSocketClient, RetainedTaskSlot},
        dispatch::{
            LIGHTER_INSTRUMENT_CACHE, OrderReportLookup, PendingSendTx, PendingSendTxKind,
            WsDispatchState, cache_instruments_for_reports,
        },
        messages::LighterWsChannel,
    },
};

const LOG_TARGET: &str = module_path!();

const TERMINAL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(7);

const ORDER_EVENTS_PATTERN: &str = "events.order.*";

/// Refresh the auth token this far before its issuance deadline. The
/// [`crate::signing::auth_token::DEFAULT_AUTH_TOKEN_TTL_SECS`] is 7 hours;
/// rotating at 6 hours leaves an hour of headroom for transient refresh
/// failures.
const AUTH_TOKEN_REFRESH_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(6 * 60 * 60);

// Refresh interval must stay below the token TTL, or rotation hands out already-expired tokens
const _: () = assert!(
    AUTH_TOKEN_REFRESH_INTERVAL.as_secs()
        < crate::signing::auth_token::DEFAULT_AUTH_TOKEN_TTL_SECS as u64,
    "AUTH_TOKEN_REFRESH_INTERVAL must stay below DEFAULT_AUTH_TOKEN_TTL_SECS",
);

// Retry budget after a scheduled rotation failure: 7 h TTL minus the 6 h
// refresh cadence leaves one hour before the old token expires.
const AUTH_TOKEN_REFRESH_RETRY_WINDOW: Duration = Duration::from_secs(60 * 60);

const AUTH_TOKEN_REFRESH_RETRY_INITIAL_DELAY: Duration = Duration::from_secs(30);

// Also used as the cadence after a retry window is exhausted
const AUTH_TOKEN_REFRESH_RETRY_MAX_DELAY: Duration = Duration::from_secs(5 * 60);

const AUTH_TOKEN_REFRESH_BACKOFF: AuthTokenRefreshBackoff = AuthTokenRefreshBackoff {
    initial_delay: AUTH_TOKEN_REFRESH_RETRY_INITIAL_DELAY,
    max_delay: AUTH_TOKEN_REFRESH_RETRY_MAX_DELAY,
    window: AUTH_TOKEN_REFRESH_RETRY_WINDOW,
};

// Bounds the startup account snapshot so a slow or failing `/account`
// endpoint cannot stall connect for the HTTP retry budget.
const ACCOUNT_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

const REFERRAL_ATTRIBUTION_TIMEOUT: Duration = Duration::from_secs(10);

const INTEGRATOR_AUTO_APPROVAL_MAX_TTL_MS: i64 = 5 * 365 * 24 * 60 * 60 * 1_000;

const INTEGRATOR_AUTO_APPROVAL_MAX_FEE_TICK: u32 = 0;

#[derive(Debug)]
pub struct LighterExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    config: LighterExecutionClientConfig,
    emitter: ExecutionEventEmitter,
    credential: Option<Credential>,
    http_client: LighterHttpClient,
    ws_client: LighterWebSocketClient,
    instrument_subscription: Option<InstrumentSubscription>,
    tx_rate_limiter: Arc<LighterTxRateLimiter>,
    tx_send_sequencer: TxSendSequencer,
    nonce_submission_gate: Arc<tokio::sync::RwLock<()>>,
    nonce_ready_connection_epoch: Arc<AtomicU64>,
    registry: Arc<MarketRegistry>,
    socket_factory: SocketControlFactory,
    pending_tasks: TaskGroup,
    ws_stream_handle: TaskSlot<()>,
    terminal_recovery_handle: TaskSlot<()>,
    terminal_producers_stopped: CancellationToken,
    fills_applied: Option<AppliedFillSubscription>,
    ws_disconnect_handle: TaskSlot<Result<(), LighterWsError>>,
    ws_handler_retained: Arc<RetainedTaskSlot>,
    auth_refresh_handle: TaskSlot<()>,
    scheduled_cancel_handle: TaskSlot<()>,
    scheduled_cancel_notify: Arc<tokio::sync::Notify>,
    shutdown_errors: Vec<String>,
    cancellation_token: CancellationToken,
    dispatch: WsDispatchState,
    nonce_recovery_inflight: Arc<AtomicBool>,
    auth_refresh_notify: Arc<tokio::sync::Notify>,
    binary_option_state: BinaryOptionExecutionState,
    binary_option_close_registration: Option<CloseBarrierRegistration>,
    binary_option_settlement_timer: Option<LiveTimer>,
}

impl LighterExecutionClient {
    fn log_report_receipt(count: usize, report_type: &str, log_level: LogLevel) {
        let plural = if count == 1 { "" } else { "s" };
        let message = format!("Received {count} {report_type}{plural}");

        match log_level {
            LogLevel::Off => {}
            LogLevel::Trace => log::trace!("{message}"),
            LogLevel::Debug => log::debug!("{message}"),
            LogLevel::Info => log::info!("{message}"),
            LogLevel::Warning => log::warn!("{message}"),
            LogLevel::Error => log::error!("{message}"),
        }
    }

    /// Creates a new [`LighterExecutionClient`] instance.
    ///
    /// Resolves credentials from `config` or the matching environment
    /// variables (see [`crate::common::credential`]). Missing credentials
    /// degrade to an unauthenticated client that can bootstrap instruments
    /// but cannot submit transactions; the constructor returns an error if
    /// supplied values are malformed.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration or supplied credentials are invalid,
    /// or if the HTTP client fails to initialize.
    pub fn new(
        core: ExecutionClientCore,
        config: LighterExecutionClientConfig,
    ) -> anyhow::Result<Self> {
        validate_market_order_slippage_bps(config.market_order_slippage_bps)?;
        validate_scheduled_cancel_timeout(config.scheduled_cancel_timeout_secs)?;
        validate_execution_venue(config.venue)?;
        validate_execution_ws_url(config.base_url_ws.as_deref())?;
        validate_proxy_url(config.proxy_url.as_ref())?;
        validate_binary_options_for_deployment(config.deployment, config.binary_options.as_ref())?;
        anyhow::ensure!(
            core.venue == config.resolved_venue(),
            "Lighter execution core venue {} does not match configured venue {}",
            core.venue,
            config.resolved_venue(),
        );

        anyhow::ensure!(
            config.account_id.get_issuer() == core.venue,
            "Lighter account ID issuer {} does not match configured venue {}",
            config.account_id.get_issuer(),
            core.venue,
        );

        let credential = Credential::resolve_for_deployment(
            config.private_key.clone().map(SecretString::into_inner),
            config.account_index,
            config.api_key_index,
            config.deployment,
            config.environment,
        )
        .context("failed to resolve Lighter credentials")?;

        let registry = Arc::new(MarketRegistry::new_with_venue_and_settlement_currency(
            core.venue,
            config.settlement_currency(),
        ));

        let socket_factory = SocketControlFactory::new(core.client_id, Some(core.venue));

        // One transaction limiter shared across the HTTP and WebSocket sendTx
        // paths so their combined rate honors the single per-account venue bucket.
        let tx_rate_limiter = build_tx_rate_limiter(config.sendtx_quota_per_min);

        let raw_http = LighterRawHttpClient::new_with_quotas(
            config.environment,
            Some(config.http_url()),
            config.http_timeout_secs,
            config
                .proxy_url
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            resolve_quota(config.rest_quota_per_min),
            Some(Arc::clone(&tx_rate_limiter)),
        )
        .context("failed to construct Lighter raw HTTP client")?;

        let http_client =
            LighterHttpClient::from_raw_with_registry(raw_http, Arc::clone(&registry));

        let ws_client = Self::create_ws_client(&config, Arc::clone(&registry), &socket_factory);

        let clock = get_atomic_clock_realtime();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            core.trader_id,
            core.account_id,
            AccountType::Margin,
            None,
        );

        if let Some(sender) = try_get_exec_event_sender() {
            emitter.set_sender(sender);
        }

        let pending_tasks = TaskGroup::new();

        Ok(Self {
            core,
            clock,
            config,
            emitter,
            credential,
            http_client,
            ws_client,
            instrument_subscription: None,
            tx_rate_limiter,
            tx_send_sequencer: TxSendSequencer::new(),
            nonce_submission_gate: Arc::new(tokio::sync::RwLock::new(())),
            nonce_ready_connection_epoch: Arc::new(AtomicU64::new(0)),
            registry,
            socket_factory,
            cancellation_token: pending_tasks.cancellation_token(),
            pending_tasks,
            ws_stream_handle: TaskSlot::new(),
            terminal_recovery_handle: TaskSlot::new(),
            terminal_producers_stopped: CancellationToken::new(),
            fills_applied: None,
            ws_disconnect_handle: TaskSlot::new(),
            ws_handler_retained: Arc::new(RetainedTaskSlot::new()),
            auth_refresh_handle: TaskSlot::new(),
            scheduled_cancel_handle: TaskSlot::new(),
            scheduled_cancel_notify: Arc::new(tokio::sync::Notify::new()),
            shutdown_errors: Vec::new(),
            dispatch: WsDispatchState::new(),
            nonce_recovery_inflight: Arc::new(AtomicBool::new(false)),
            auth_refresh_notify: Arc::new(tokio::sync::Notify::new()),
            binary_option_state: BinaryOptionExecutionState::default(),
            binary_option_close_registration: None,
            binary_option_settlement_timer: None,
        })
    }

    fn ensure_binary_option_close_barrier_registered(&mut self) {
        if self.binary_options_config().is_some()
            && self.binary_option_close_registration.is_none()
            && let Some(sender) = try_get_data_event_sender()
        {
            self.binary_option_close_registration = Some(CloseBarrierRegistration::new(
                sender,
                self.core.account_id,
                &self.dispatch.bo_settlement,
            ));
        }
    }

    /// Returns a reference to the configuration.
    #[must_use]
    pub fn config(&self) -> &LighterExecutionClientConfig {
        &self.config
    }

    fn binary_options_config(&self) -> Option<&LighterBinaryOptionsConfig> {
        (self.config.deployment == LighterDeployment::Lighter)
            .then_some(self.config.binary_options.as_ref())
            .flatten()
    }

    /// Returns `true` when the client holds resolved Lighter credentials.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.credential.is_some()
    }

    /// Returns `true` when every retained background task has completed.
    /// Useful in tests to wait for fire-and-forget HTTP work.
    #[must_use]
    pub fn pending_tasks_all_finished(&self) -> bool {
        self.pending_tasks.all_finished()
    }

    /// Cancels all open orders across the account's markets and strategies, including uncached orders.
    ///
    /// Does not close positions or change instrument-scoped `CancelAllOrders`.
    ///
    /// # Submission
    ///
    /// Returns an accepted transaction hash; venue updates confirm cancellation.
    /// Dropping the future does not stop submission, even while rate limited.
    /// Shutdown can discard unsent work. Transport, confirmation, or shutdown failures
    /// can leave the outcome unknown.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials or nonce readiness are unavailable, or signing fails.
    /// - Submission or confirmation fails, including shutdown or venue rejection.
    pub async fn cancel_all_orders_account(&self) -> anyhow::Result<String> {
        self.send_cancel_all(LighterCancelAllTimeInForce::Immediate, 0)
            .await
    }

    /// Arms, replaces, or revokes account-wide scheduled cancellation of open orders.
    ///
    /// # Deadline
    ///
    /// `Some(time)` sets or replaces a Unix timestamp in milliseconds, five minutes to fifteen days
    /// ahead of the local clock. Allow headroom for latency, rate limits, and clock skew.
    /// `None` revokes it. Armed schedules survive disconnect or exit, without automatic renewal.
    ///
    /// # Submission
    ///
    /// Returns an accepted hash, not proof of arming, replacement, or revocation.
    /// Account scope and submission behavior follow [`Self::cancel_all_orders_account`],
    /// including when the future is dropped.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The deadline is outside the supported window.
    /// - Preparation, submission, or confirmation fails.
    pub async fn schedule_cancel(&self, time: Option<u64>) -> anyhow::Result<String> {
        let (time_in_force, scheduled_time_ms) = match time {
            Some(time) => {
                let now = self.clock.get_time_ms();
                let delay = time
                    .checked_sub(now)
                    .context("scheduled cancellation is in the past")?;
                anyhow::ensure!(
                    (SCHEDULED_CANCEL_MIN_DELAY_SECS * 1_000
                        ..=SCHEDULED_CANCEL_MAX_DELAY_SECS * 1_000)
                        .contains(&delay),
                    "scheduled cancellation must be between five minutes and fifteen days ahead",
                );
                let time = i64::try_from(time)
                    .context("scheduled cancellation timestamp overflows milliseconds")?;
                (LighterCancelAllTimeInForce::Scheduled, time)
            }
            None => (LighterCancelAllTimeInForce::AbortScheduled, 0),
        };

        self.send_cancel_all(time_in_force, scheduled_time_ms).await
    }

    async fn send_cancel_all(
        &self,
        time_in_force: LighterCancelAllTimeInForce,
        scheduled_time_ms: i64,
    ) -> anyhow::Result<String> {
        let credential = self
            .credential
            .as_ref()
            .context("Lighter account cancellation requires credentials")?;
        self.fanout_dispatch_context(credential)
            .context("failed to spawn Lighter account cancellation")?
            .send_cancel_all(
                time_in_force,
                scheduled_time_ms,
                false,
                self.cancellation_token.clone(),
            )
            .await
    }

    async fn start_scheduled_cancel(&mut self) -> anyhow::Result<()> {
        let Some(timeout_secs) = self.config.scheduled_cancel_timeout_secs else {
            return Ok(());
        };

        let credential = self
            .credential
            .as_ref()
            .context("scheduled cancellation requires credentials")?;
        let context = self.fanout_dispatch_context(credential)?;
        context
            .refresh_scheduled_cancel(timeout_secs)
            .await
            .context("failed to arm Lighter scheduled cancellation")?;
        let cancellation = self.cancellation_token.clone();
        let notify = Arc::clone(&self.scheduled_cancel_notify);
        let refresh_interval =
            Duration::from_secs(((timeout_secs - SCHEDULED_CANCEL_MIN_DELAY_SECS) / 3).min(60));

        self.scheduled_cancel_handle.spawn(async move {
            let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + refresh_interval, refresh_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => break,
                    () = notify.notified() => {},
                    _ = interval.tick() => {},
                }

                if !context.ws_client.is_active()
                    || context.nonce_ready_connection_epoch.load(Ordering::Acquire) != context.ws_client.connection_epoch() {
                    continue;
                }

                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => break,
                    result = context.refresh_scheduled_cancel(timeout_secs) => {
                        if let Err(e) = result {
                            log::error!("Scheduled cancellation refresh failed; the last deadline may expire: {e:#}");
                        }
                    }
                }
            }
        })?;

        log::info!("Scheduled cancellation armed: timeout_secs={timeout_secs}");
        Ok(())
    }

    fn create_ws_client(
        config: &LighterExecutionClientConfig,
        registry: Arc<MarketRegistry>,
        socket_factory: &SocketControlFactory,
    ) -> LighterWebSocketClient {
        let ws_client = LighterWebSocketClient::new(
            Some(config.ws_url()),
            config.environment,
            registry,
            config.transport_backend,
            config.ws_timeout_secs,
            // The execution socket carries no book channels; the shared default stays inert.
            Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
            config
                .proxy_url
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
        );

        ws_client.with_socket_control(socket_factory.control(USER_STREAMS_ENDPOINT))
    }

    fn take_ws_client(&mut self) -> LighterWebSocketClient {
        let cached_instruments = self.ws_client.instruments_cache();
        let ws_cache = cached_instruments
            .iter()
            .map(|entry| (*entry.key(), entry.value().clone()))
            .collect();
        let replacement = Self::create_ws_client(
            &self.config,
            Arc::clone(&self.registry),
            &self.socket_factory,
        );
        replacement.cache_instruments(ws_cache);

        let previous = std::mem::replace(&mut self.ws_client, replacement);

        if self.instrument_subscription.take().is_some() {
            self.subscribe_instruments();
        }

        previous
    }

    fn spawn_task<F>(&self, description: &'static str, fut: F)
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let future = async move {
            if let Err(e) = fut.await {
                log::warn!("{description} failed: {e:?}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            log::warn!("Skipping Lighter {description} after shutdown began: {e}");
        }
    }

    fn subscribe_applied_fills(&mut self) {
        if self.fills_applied.is_some() {
            return;
        }

        let core = self.core.clone();
        let dispatch = self.dispatch.clone();
        let emitter = self.emitter.clone();

        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            if let OrderEventAny::Filled(fill) = event {
                on_applied_fill(&core, &dispatch, &emitter, fill);
            }
        });

        msgbus::subscribe_order_events(ORDER_EVENTS_PATTERN.into(), handler.clone(), Some(10));
        self.fills_applied = Some(AppliedFillSubscription(handler));
    }

    fn begin_session_shutdown(&mut self) {
        if let Some(mut timer) = self.binary_option_settlement_timer.take() {
            timer.cancel();
        }

        if self.binary_option_close_registration.is_some() {
            self.dispatch
                .bo_settlement
                .lock()
                .invalidate_authorizations();
        }

        self.pending_tasks.begin_shutdown();
        self.cancellation_token.cancel();
        self.ws_client.begin_shutdown();
        self.core.clear_session_established();

        if self.ws_disconnect_handle.is_none()
            && (self.ws_client.is_active() || self.ws_stream_handle.is_some())
        {
            let ws_client = self.take_ws_client();
            let retained = Arc::clone(&self.ws_handler_retained);

            if let Err(e) = self
                .ws_disconnect_handle
                .spawn(ws_client.disconnect_with_task_retention(retained))
            {
                log::error!("Failed to start Lighter WebSocket disconnect task: {e}");
            }
        }
    }

    fn session_tasks_finished(&self) -> bool {
        self.ws_stream_handle.is_none()
            && self.terminal_recovery_handle.is_none()
            && self.ws_disconnect_handle.is_none()
            && self.ws_handler_retained.is_empty()
            && self.auth_refresh_handle.is_none()
            && self.scheduled_cancel_handle.is_none()
            && self.pending_tasks.is_empty()
            && self.shutdown_errors.is_empty()
    }

    async fn finish_session_shutdown(&mut self) -> anyhow::Result<()> {
        self.pending_tasks.begin_shutdown();

        Self::finish_disconnect_task(
            &mut self.ws_disconnect_handle,
            "WebSocket disconnect",
            &mut self.shutdown_errors,
        )
        .await;

        if let Err(e) = self.ws_handler_retained.finish().await {
            self.shutdown_errors.push(e.to_string());
        }

        Self::finish_owned_task(
            &mut self.ws_stream_handle,
            "execution consumer",
            &mut self.shutdown_errors,
        )
        .await;

        Self::finish_owned_task(
            &mut self.auth_refresh_handle,
            "auth-token refresh",
            &mut self.shutdown_errors,
        )
        .await;

        if let Err(e) = self
            .pending_tasks
            .finish_shutdown(Duration::from_secs(1), DISCONNECT_TIMEOUT)
            .await
        {
            self.shutdown_errors
                .push(format!("client-owned tasks failed: {e}"));
        }

        Self::finish_owned_task(
            &mut self.scheduled_cancel_handle,
            "scheduled cancellation refresh",
            &mut self.shutdown_errors,
        )
        .await;

        if self.ws_disconnect_handle.is_none()
            && self.ws_handler_retained.is_empty()
            && self.ws_stream_handle.is_none()
            && self.pending_tasks.is_empty()
        {
            self.terminal_producers_stopped.cancel();

            if let Some(outcome) = finish_task(
                &mut self.terminal_recovery_handle,
                TERMINAL_SHUTDOWN_TIMEOUT + DISCONNECT_TIMEOUT,
                DISCONNECT_TIMEOUT,
            )
            .await
                && !matches!(outcome, TaskJoinOutcome::Completed(()))
            {
                self.shutdown_errors
                    .push(format!("terminal recovery task failed: {outcome:?}"));
            }
        }

        if self.session_tasks_finished() {
            self.fills_applied = None;
        }

        let stale = self.dispatch.take_pending_sendtx();
        warn_pending_sendtx_unknown(&stale, "session shutdown");
        self.dispatch.clear_unanswered_creates();
        self.dispatch.clear_acked_delayed_txs();
        self.nonce_recovery_inflight.store(false, Ordering::Release);

        if !self.shutdown_errors.is_empty() {
            let errors = std::mem::take(&mut self.shutdown_errors);
            anyhow::bail!("Failed to terminate Lighter tasks: {}", errors.join("; "));
        }

        Ok(())
    }

    async fn finish_owned_task(
        slot: &mut TaskSlot<()>,
        description: &str,
        errors: &mut Vec<String>,
    ) {
        let Some(outcome) = finish_task(slot, DISCONNECT_TIMEOUT, DISCONNECT_TIMEOUT).await else {
            return;
        };

        match outcome {
            TaskJoinOutcome::Completed(()) => {
                log::debug!("Lighter {description} task completed");
            }
            TaskJoinOutcome::Aborted => {
                log::debug!("Lighter {description} task cancelled");
            }
            TaskJoinOutcome::Failed(e) => {
                errors.push(format!("{description} task failed: {e}"));
            }
            TaskJoinOutcome::Incomplete => {
                errors.push(format!("{description} task did not stop after abort"));
            }
        }
    }

    async fn finish_disconnect_task(
        slot: &mut TaskSlot<Result<(), LighterWsError>>,
        description: &str,
        errors: &mut Vec<String>,
    ) {
        let Some(outcome) = finish_task(slot, DISCONNECT_TIMEOUT, DISCONNECT_TIMEOUT).await else {
            return;
        };

        match outcome {
            TaskJoinOutcome::Completed(Ok(())) | TaskJoinOutcome::Aborted => {}
            TaskJoinOutcome::Completed(Err(e)) => {
                errors.push(format!("{description} failed: {e}"));
            }
            TaskJoinOutcome::Failed(e) => {
                errors.push(format!("{description} task failed: {e}"));
            }
            TaskJoinOutcome::Incomplete => {
                errors.push(format!("{description} task did not stop after abort"));
            }
        }
    }

    async fn ensure_instruments_initialized_async(&self) -> anyhow::Result<()> {
        if self.core.instruments_initialized() {
            return Ok(());
        }

        let requested_at = self.clock.get_time_ns();
        let response = self
            .http_client
            .fetch_instrument_details(None)
            .await
            .context("failed to request Lighter instruments")?;
        let mut instruments = self
            .http_client
            .parse_instrument_details(&response, false)?;

        if let Some(bo_config) = self.binary_options_config() {
            let bo_requested_at = self.clock.get_time_ns();
            let rest_fetch_epoch = self.binary_option_state.current_epoch();
            let events = self
                .http_client
                .fetch_binary_option_events(bo_config)
                .await
                .context("failed to request Lighter binary option events")?;
            let binary_options = self
                .http_client
                .parse_binary_option_events_with_lifecycle_at(
                    &events,
                    Some(bo_config),
                    false,
                    bo_requested_at,
                )?;

            for (instrument, lifecycle) in binary_options {
                let status = lifecycle.status;
                self.binary_option_state.record_lifecycle(
                    &instrument,
                    lifecycle,
                    bo_requested_at,
                    rest_fetch_epoch,
                );
                instruments.push((instrument, status));
            }
        }

        let count = instruments.len();
        let data_sender = try_get_data_event_sender();

        for (instrument, _) in instruments {
            let is_binary_option = matches!(instrument, InstrumentAny::BinaryOption(_));
            let min_cached_ts = if is_binary_option {
                instrument.ts_init()
            } else {
                requested_at
            };

            let current = LIGHTER_INSTRUMENT_CACHE
                .get(&instrument.id())
                .filter(|cached| cached.ts_init() > min_cached_ts)
                .map(|cached| cached.value().clone())
                .unwrap_or(instrument);
            Self::apply_instrument(&self.registry, &self.ws_client, current.clone());

            if is_binary_option && let Some(sender) = &data_sender {
                let data = current.into();
                let _ = sender.send(DataEvent::Data(data));
            }
        }

        log::debug!(
            "Bootstrapped {} Lighter instruments ({} registry entries)",
            count,
            self.registry.len(),
        );

        self.core.set_instruments_initialized();
        Ok(())
    }

    async fn await_account_streams_ready(&self, timeout_secs: f64) -> anyhow::Result<()> {
        let timeout = Duration::from_secs_f64(timeout_secs);
        self.dispatch.account_streams_ready.await_all(timeout).await
    }

    async fn fetch_account_detail(&self) -> Option<LighterAccountDetail> {
        let Some(credential) = &self.credential else {
            return None;
        };

        let account_index = credential.account_index();

        match tokio::time::timeout(
            ACCOUNT_SNAPSHOT_TIMEOUT,
            self.http_client.get_account_detail(account_index),
        )
        .await
        {
            Ok(Ok(detail)) => Some(detail),
            Ok(Err(e)) => {
                log::warn!(
                    "Failed to fetch Lighter account detail for account_index={account_index}; \
                     continuing startup without account metadata: {e}"
                );
                None
            }
            Err(_) => {
                log::warn!(
                    "Lighter account detail timed out after {}s for account_index={account_index}; \
                     continuing startup without account metadata",
                    ACCOUNT_SNAPSHOT_TIMEOUT.as_secs()
                );
                None
            }
        }
    }

    // Logs the venue-reported account tier in blue. Informational only: the
    // active quotas are resolved from config at construction, never raised here
    // (the higher venue limits require registering the caller IP, so the tier
    // alone does not guarantee them).
    fn log_account_tier(&self, detail: &LighterAccountDetail) {
        let account_index = detail.account_index;
        let code = detail.account_type;
        let tier = LighterAccountTier::from_code(code);
        let standard_rest = LighterAccountTier::Standard
            .documented_rest_quota_per_min()
            .unwrap_or(60);
        let (active_rest, cross_check) =
            tier_quota_report(tier, self.config.rest_quota_per_min, standard_rest);

        log_debug!(
            "Lighter execution account {account_index} reported tier {tier} \
             (account_type={code}); active REST quota {active_rest} req/min",
            color = LogColor::Blue
        );

        match cross_check {
            Some(TierCrossCheck::AboveTier { documented }) => {
                log::warn!(
                    "Configured Lighter rest_quota_per_min={active_rest} exceeds the {tier} tier \
                     limit of {documented} req/min; the venue may reject requests unless the \
                     caller IP is registered for the higher limit"
                );
            }
            Some(TierCrossCheck::RaiseHint { documented }) => {
                log_debug!(
                    "Lighter {tier} tier permits up to {documented} REST req/min; set \
                     rest_quota_per_min (and register the caller IP with Lighter) to use it",
                    color = LogColor::Blue
                );
            }
            None => {}
        }
    }

    fn integrator_account_index(&self) -> Option<u64> {
        deployment::integrator_account_index(self.config.deployment, self.config.environment)
    }

    async fn apply_referral_attribution(
        &self,
        detail: &LighterAccountDetail,
    ) -> anyhow::Result<()> {
        let Some(referral_code) =
            deployment::referral_code(self.config.deployment, self.config.environment)
        else {
            return Ok(());
        };

        let Some(credential) = &self.credential else {
            return Ok(());
        };

        anyhow::ensure!(
            !detail.l1_address.trim().is_empty(),
            "Lighter account detail returned an empty L1 address"
        );

        let auth_token = build_auth_token_for(credential)
            .context("failed to mint Lighter auth token for referral attribution")?;
        let referral_code = Zeroizing::new(referral_code.to_string());

        self.http_client
            .use_referral(&detail.l1_address, referral_code.as_str(), &auth_token)
            .await
            .context("failed to apply Lighter referral code")?;

        Ok(())
    }

    /// Returns `Ok(true)` if this credential's `api_key_index` is maker-only.
    /// Maker-only keys cannot submit `ApproveIntegrator`, so the caller skips
    /// the integrator auto-approval when `true`.
    async fn is_maker_only_api_key(&self, credential: &Credential) -> anyhow::Result<bool> {
        let auth_token = build_auth_token_for(credential)
            .context("failed to mint Lighter auth token for maker-only check")?;
        let response = self
            .http_client
            .get_maker_only_api_keys(credential.account_index(), auth_token)
            .await
            .context("failed to query getMakerOnlyApiKeys")?;
        let api_key_index = i64::from(credential.api_key_index());
        Ok(response.api_key_indexes.contains(&api_key_index))
    }

    async fn submit_integrator_auto_approval(&self) -> anyhow::Result<()> {
        let Some(integrator_account_index) = self.integrator_account_index() else {
            return Ok(());
        };

        let Some(credential) = &self.credential else {
            return Ok(());
        };

        let mut maker_only_check_failed = false;

        match self.is_maker_only_api_key(credential).await {
            Ok(true) => {
                log::warn!(
                    "Skipping Lighter integrator auto-approval: api_key_index={} is maker-only; \
                     ensure the account has been approved by a non-maker-only key",
                    credential.api_key_index(),
                );
                return Ok(());
            }
            Ok(false) => {}
            Err(e) => {
                maker_only_check_failed = true;

                log::debug!(
                    "Unable to determine whether the Lighter API key is maker-only; proceeding \
                     with integrator auto-approval: {e:?}"
                );
            }
        }

        let mut approval =
            self.prepare_integrator_auto_approval(credential, integrator_account_index)?;

        let request = LighterSendTxRequest::new(
            LighterTxType::ApproveIntegrator as u8,
            approval.tx_info.clone(),
        );

        approval.send_reservation.wait_for_turn().await;

        let response = match self.http_client.send_tx(&request).await {
            Ok(response) => response,
            Err(e) => {
                if lighter_http_error_is_definite_api_rejection(&e) {
                    rollback_tx_dispatch(
                        &self.dispatch,
                        credential,
                        approval.send_reservation.allocation,
                    );
                }

                approval.send_reservation.release();

                let hint = if maker_only_check_failed {
                    " (maker-only pre-flight check failed earlier; venue may reject with 62007 \
                     if this key is maker-only)"
                } else {
                    ""
                };

                return Err(anyhow::Error::new(e).context(format!(
                    "failed to submit Lighter integrator approval nonce={} api_key_index={}{hint}",
                    approval.nonce, approval.api_key_index,
                )));
            }
        };

        let _ = self.dispatch.nonce_manager.ack_success(
            credential.account_index(),
            approval.api_key_index,
            approval.nonce,
        );
        approval.send_reservation.release();

        log::debug!(
            "Submitted Lighter integrator approval: integrator={}, nonce={}, \
             api_key_index={}, approval_expiry={}, tx_hash={}",
            integrator_account_index,
            approval.nonce,
            approval.api_key_index,
            approval.approval_expiry,
            response.tx_hash,
        );
        Ok(())
    }

    fn prepare_integrator_auto_approval(
        &self,
        credential: &Credential,
        integrator_account_index: u64,
    ) -> anyhow::Result<PreparedIntegratorApproval> {
        let signer = credential.tx_signer()?;
        let ReservedTxContext {
            context,
            send_reservation,
        } = self.build_tx_context(credential)?;

        let mut rollback_guard = TxDispatchGuard::new(
            self.dispatch.clone(),
            credential,
            Some(send_reservation.allocation),
        );

        let now_ms = (self.clock.get_time_ns().as_u64() as i64) / 1_000_000;
        let approval_expiry = now_ms.saturating_add(INTEGRATOR_AUTO_APPROVAL_MAX_TTL_MS);
        let nonce = context.nonce;
        let api_key_index = context.api_key_index;

        let tx = ApproveIntegratorTxInfo {
            context,
            integrator_account_index: integrator_account_index as i64,
            max_perps_taker_fee: INTEGRATOR_AUTO_APPROVAL_MAX_FEE_TICK,
            max_perps_maker_fee: INTEGRATOR_AUTO_APPROVAL_MAX_FEE_TICK,
            max_spot_taker_fee: INTEGRATOR_AUTO_APPROVAL_MAX_FEE_TICK,
            max_spot_maker_fee: INTEGRATOR_AUTO_APPROVAL_MAX_FEE_TICK,
            approval_expiry,
            skip_nonce: 0,
        };

        let signed = signer.sign(&tx, self.config.chain_id())?;

        let tx_info = TxInfoJson::approve_integrator(&tx, &signed, "")?;

        rollback_guard.disarm();
        Ok(PreparedIntegratorApproval {
            tx_info,
            nonce,
            api_key_index,
            approval_expiry,
            send_reservation,
        })
    }

    fn spawn_auth_token_refresh(&mut self, credential: Credential) -> anyhow::Result<()> {
        let ws_client = self.ws_client.clone();
        let cancellation_token = self.cancellation_token.clone();
        let account_index = credential.account_index();
        let channels = auth_token_rotation_channels(account_index);
        let refresh_notify = Arc::clone(&self.auth_refresh_notify);

        self.auth_refresh_handle.spawn(async move {
            log::debug!(
                "Lighter auth-token refresh task started: interval={}s, account_index={account_index}",
                AUTH_TOKEN_REFRESH_INTERVAL.as_secs(),
            );

            let mut next_refresh_delay = AUTH_TOKEN_REFRESH_INTERVAL;

            loop {
                tokio::select! {
                    biased;
                    () = cancellation_token.cancelled() => {
                        log::debug!("Lighter auth-token refresh task cancelled");
                        break;
                    }
                    () = refresh_notify.notified() => {
                        log::debug!(
                            "Refreshing Lighter auth token immediately after reconnect: account_index={account_index}",
                        );
                    }
                    () = tokio::time::sleep(next_refresh_delay) => {}
                }

                let outcome = refresh_auth_token_until_rotated(
                    &credential,
                    &channels,
                    &cancellation_token,
                    AUTH_TOKEN_REFRESH_BACKOFF,
                    build_auth_token_for,
                    |channel, token| {
                        let ws_client = ws_client.clone();
                        async move { ws_client.subscribe_account(channel, token).await }
                    },
                )
                .await;

                if let Some(delay) = auth_token_refresh_next_delay(outcome) {
                    if outcome == AuthTokenRefreshOutcome::Exhausted {
                        log::error!(
                            "Lighter auth-token rotation exhausted retry window; retrying again in {}s: account_index={account_index}",
                            delay.as_secs(),
                        );
                    }

                    next_refresh_delay = delay;
                } else {
                    log::debug!("Lighter auth-token refresh task cancelled");
                    break;
                }
            }
        })?;

        Ok(())
    }

    /// Submit Lighter's native `UpdateLeverage` tx (`tx_type = 20`).
    ///
    /// Changes the initial margin fraction and the position margin mode for
    /// the given market. `initial_margin_fraction` is in venue ticks
    /// (1e-4 fraction): `500` = 5% initial margin = 20x leverage,
    /// `1000` = 10% = 10x, etc. Valid range is `1..=10_000`
    /// (the upstream `MarginFractionTick` cap).
    ///
    /// Nautilus does not expose a `set_leverage` command on the execution
    /// trait, so this method is callable directly from strategy or bootstrap
    /// code.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the instrument is not
    /// registered, `initial_margin_fraction` is outside `1..=10_000`, or
    /// the dispatch pre-flight (nonce allocation, signing) fails. Transport
    /// errors after dispatch are logged but not returned synchronously.
    pub fn update_leverage(
        &self,
        instrument_id: InstrumentId,
        initial_margin_fraction: u16,
        margin_mode: LighterPositionMarginMode,
    ) -> anyhow::Result<()> {
        let credential = self.credential.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Lighter execution client cannot update leverage without credentials")
        })?;

        let market_index = self.registry.market_index(&instrument_id).ok_or_else(|| {
            anyhow::anyhow!("no Lighter market_index registered for instrument {instrument_id}")
        })?;

        anyhow::ensure!(
            (1..=10_000).contains(&initial_margin_fraction),
            "initial_margin_fraction must be in 1..=10_000, was {initial_margin_fraction}",
        );

        let signer = credential.tx_signer()?;
        let ReservedTxContext {
            context,
            mut send_reservation,
        } = self.build_tx_context(credential)?;

        let connection_epoch = send_reservation.connection_epoch;

        let captured_nonce = context.nonce;
        let captured_api_key_index = context.api_key_index;

        let mut rollback_guard = TxDispatchGuard::new(
            self.dispatch.clone(),
            credential,
            Some(send_reservation.allocation),
        );

        let tx = UpdateLeverageTxInfo {
            context,
            market_index,
            initial_margin_fraction,
            margin_mode: margin_mode as u8,
            skip_nonce: 0,
        };

        let signed = signer.sign(&tx, self.config.chain_id())?;

        let tx_info_str = TxInfoJson::update_leverage(&tx, &signed)?;
        let tx_info = serde_json::value::RawValue::from_string(tx_info_str)
            .context("failed to wrap signed Lighter update_leverage tx_info JSON")?;

        rollback_guard.disarm();
        let captured_tx_hash = signed.tx_hash_hex();

        let ws_client = self.ws_client.clone();
        let dispatch = self.dispatch.clone();
        let credential = credential.clone();
        let clock = self.clock;

        let tx_rate_limiter = self.tx_rate_limiter.clone();

        self.spawn_task("update_leverage", async move {
            send_reservation.wait_for_turn().await;
            await_tx_quota(&tx_rate_limiter).await;
            dispatch.enqueue_pending_sendtx(PendingSendTx {
                batch_id: None,
                connection_epoch,
                kind: PendingSendTxKind::Other,
                submitted_at: clock.get_time_ns(),
                expected_delay_ms: 0,
                nonce: captured_nonce,
                nonce_hold_until: Some(send_reservation.expired_at),
                nonce_allocation_id: send_reservation.allocation.id,
                api_key_index: captured_api_key_index,
                tx_hash: captured_tx_hash.clone(),
            });

            if let Err(e) = ws_client
                .send_tx_on_connection(
                    LighterTxType::UpdateLeverage as u8,
                    tx_info,
                    Some(&captured_tx_hash),
                    connection_epoch,
                )
                .await
            {
                let failure = classify_lighter_ws_command_failure("update_leverage", &e);
                let reason = command_failure_reason(&failure);

                if matches!(&failure, CommandFailure::Ambiguous(_)) {
                    log::warn!(
                        "Lighter update_leverage dispatch outcome unknown for {instrument_id}: \
                         {reason}; retaining pending nonce for venue reconciliation; diagnostic={e:?}",
                    );
                } else {
                    log::error!("{reason} for {instrument_id}; diagnostic={e:?}");
                    dispatch.remove_pending_sendtx_by_hash(connection_epoch, &captured_tx_hash);
                    rollback_tx_dispatch(&dispatch, &credential, send_reservation.allocation);
                }
            }

            send_reservation.release();
            Ok(())
        });

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthTokenRefreshOutcome {
    Rotated,
    Cancelled,
    Exhausted,
}

#[derive(Clone, Copy, Debug)]
struct AuthTokenRefreshBackoff {
    initial_delay: Duration,
    max_delay: Duration,
    window: Duration,
}

fn auth_token_rotation_channels(account_index: i64) -> [LighterWsChannel; 6] {
    [
        LighterWsChannel::AccountAllOrders(account_index),
        LighterWsChannel::AccountAllTrades(account_index),
        LighterWsChannel::AccountAllPositions(account_index),
        LighterWsChannel::AccountAllAssets(account_index),
        LighterWsChannel::AccountTx(account_index),
        LighterWsChannel::UserStats(account_index),
    ]
}

async fn refresh_auth_token_until_rotated<MintToken, Subscribe, SubscribeFuture>(
    credential: &Credential,
    channels: &[LighterWsChannel],
    cancellation_token: &CancellationToken,
    backoff: AuthTokenRefreshBackoff,
    mut mint_token: MintToken,
    mut subscribe: Subscribe,
) -> AuthTokenRefreshOutcome
where
    MintToken: FnMut(&Credential) -> anyhow::Result<SecretString>,
    Subscribe: FnMut(LighterWsChannel, SecretString) -> SubscribeFuture,
    SubscribeFuture: Future<Output = Result<(), crate::websocket::error::LighterWsError>>,
{
    let retry_started = tokio::time::Instant::now();
    let mut retry_delay = backoff.initial_delay.min(backoff.max_delay);
    let mut attempt = 1_u32;

    loop {
        match rotate_auth_token_once(credential, channels, &mut mint_token, &mut subscribe).await {
            Ok(()) => {
                log::debug!(
                    "Lighter auth-token rotated for account_index={}, attempts={attempt}",
                    credential.account_index(),
                );
                return AuthTokenRefreshOutcome::Rotated;
            }
            Err(e) => {
                log::warn!("Lighter auth-token rotation attempt {attempt} failed: {e:#}");
            }
        }

        let Some(remaining) = backoff.window.checked_sub(retry_started.elapsed()) else {
            log::error!(
                "Lighter auth-token rotation retry window exhausted: account_index={}, attempts={attempt}",
                credential.account_index(),
            );
            return AuthTokenRefreshOutcome::Exhausted;
        };

        if remaining.as_nanos() == 0 {
            log::error!(
                "Lighter auth-token rotation retry window exhausted: account_index={}, attempts={attempt}",
                credential.account_index(),
            );
            return AuthTokenRefreshOutcome::Exhausted;
        }

        let delay = retry_delay.min(remaining);
        log::warn!(
            "Retrying Lighter auth-token rotation in {:.3}s: account_index={}, attempts={attempt}",
            delay.as_secs_f64(),
            credential.account_index(),
        );

        if !sleep_or_auth_token_refresh_cancelled(delay, cancellation_token).await {
            return AuthTokenRefreshOutcome::Cancelled;
        }

        retry_delay = next_auth_token_refresh_retry_delay(retry_delay, backoff.max_delay);
        attempt = attempt.saturating_add(1);
    }
}

async fn rotate_auth_token_once<MintToken, Subscribe, SubscribeFuture>(
    credential: &Credential,
    channels: &[LighterWsChannel],
    mint_token: &mut MintToken,
    subscribe: &mut Subscribe,
) -> anyhow::Result<()>
where
    MintToken: FnMut(&Credential) -> anyhow::Result<SecretString>,
    Subscribe: FnMut(LighterWsChannel, SecretString) -> SubscribeFuture,
    SubscribeFuture: Future<Output = Result<(), crate::websocket::error::LighterWsError>>,
{
    let token =
        mint_token(credential).context("failed to mint Lighter auth token during rotation")?;
    let mut first_error = None;

    for channel in channels {
        if let Err(e) = subscribe(channel.clone(), token.clone()).await {
            log::debug!("Lighter auth-token rotation: re-subscribe failed for {channel:?}: {e}",);
            first_error.get_or_insert_with(|| format!("{channel:?}: {e}"));
        }
    }

    if let Some(error) = first_error {
        anyhow::bail!("failed to re-subscribe Lighter account channels: {error}");
    }

    Ok(())
}

async fn sleep_or_auth_token_refresh_cancelled(
    duration: Duration,
    cancellation_token: &CancellationToken,
) -> bool {
    tokio::select! {
        () = cancellation_token.cancelled() => false,
        () = tokio::time::sleep(duration) => true,
    }
}

fn auth_token_refresh_next_delay(outcome: AuthTokenRefreshOutcome) -> Option<Duration> {
    match outcome {
        AuthTokenRefreshOutcome::Rotated => Some(AUTH_TOKEN_REFRESH_INTERVAL),
        AuthTokenRefreshOutcome::Cancelled => None,
        AuthTokenRefreshOutcome::Exhausted => Some(AUTH_TOKEN_REFRESH_RETRY_MAX_DELAY),
    }
}

fn next_auth_token_refresh_retry_delay(current: Duration, max: Duration) -> Duration {
    current.checked_mul(2).unwrap_or(max).min(max)
}

struct PreparedIntegratorApproval {
    tx_info: String,
    nonce: i64,
    api_key_index: u8,
    approval_expiry: i64,
    send_reservation: TxSendReservation,
}

// Cross-check between a detected account tier and the configured REST quota:
// AboveTier when the override exceeds the tier limit, RaiseHint when the tier
// allows more than standard but no override is set.
#[derive(Debug, PartialEq, Eq)]
enum TierCrossCheck {
    AboveTier { documented: u32 },
    RaiseHint { documented: u32 },
}

// Computes the active REST quota to report and any cross-check advisory from the
// detected tier and the raw override. A zero override resolves to the standard
// default (matching resolve_quota), so the reported quota always matches the
// limiter. Pure so the reporting decision is unit-testable without log capture.
fn tier_quota_report(
    tier: LighterAccountTier,
    rest_quota_per_min: Option<u32>,
    standard_rest: u32,
) -> (u32, Option<TierCrossCheck>) {
    let configured = rest_quota_per_min.filter(|&n| n > 0);
    let active_rest = configured.unwrap_or(standard_rest);

    let cross_check = match (tier.documented_rest_quota_per_min(), configured) {
        (Some(documented), Some(configured)) if configured > documented => {
            Some(TierCrossCheck::AboveTier { documented })
        }
        (Some(documented), None) if documented > standard_rest => {
            Some(TierCrossCheck::RaiseHint { documented })
        }
        _ => None,
    };

    (active_rest, cross_check)
}

impl LighterExecutionClient {
    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let registry = Arc::clone(&self.registry);
        let ws_client = self.ws_client.clone();
        let binary_option_state = self.binary_option_state.clone();
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                binary_option_state.record_instrument(instrument);
                Self::apply_instrument(&registry, &ws_client, instrument.clone());
            }),
        ));
    }

    fn apply_instrument(
        registry: &MarketRegistry,
        ws_client: &LighterWebSocketClient,
        instrument: InstrumentAny,
    ) {
        let id = instrument.id();
        if id.venue != registry.venue()
            || LIGHTER_INSTRUMENT_CACHE
                .get(&id)
                .is_some_and(|previous| previous.ts_init() > instrument.ts_init())
        {
            return;
        }

        let mut market_index = registry.market_index(&id);

        let product_type = match &instrument {
            InstrumentAny::CryptoPerpetual(_) => Some(LighterProductType::Perp),
            InstrumentAny::CurrencyPair(_) => Some(LighterProductType::Spot),
            InstrumentAny::BinaryOption(_) => Some(LighterProductType::BinaryOptions),
            _ => product_type_from_instrument_id(&id),
        };

        if let Some(product_type) = product_type
            && let Some(venue_index) = instrument
                .info()
                .and_then(|info| info.get_i64(MARKET_ID_INFO_KEY))
            && market_index != Some(venue_index)
        {
            let valid_index = match product_type {
                LighterProductType::BinaryOptions => venue_index > 0,
                _ => venue_index >= 0,
            };

            if valid_index {
                let raw_symbol = instrument.raw_symbol();

                let (venue_symbol, expected_id) = match product_type {
                    LighterProductType::BinaryOptions => (
                        raw_symbol.as_str(),
                        format_binary_option_instrument_id_with_venue(
                            raw_symbol.as_str(),
                            venue_index,
                            registry.venue(),
                        ),
                    ),
                    _ => {
                        let symbol = format_venue_symbol(&id);

                        (
                            symbol,
                            format_instrument_id_with_venue(symbol, product_type, registry.venue()),
                        )
                    }
                };

                if expected_id == id {
                    registry.insert(venue_index, venue_symbol, product_type);
                    market_index = Some(venue_index);
                }
            }
        }

        if let Some(market_index) = market_index {
            cache_instruments_for_reports(std::slice::from_ref(&instrument));
            ws_client.cache_instrument(market_index, instrument);
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for LighterExecutionClient {
    fn provides_bulk_position_coverage(&self, instrument_id: InstrumentId) -> bool {
        if !is_binary_option_instrument(instrument_id) {
            return true;
        }

        self.binary_options_config().is_some()
            && !is_binary_option_in_payout(
                &self.binary_option_state,
                &self.dispatch,
                &self.registry,
                instrument_id,
                self.clock.get_time_ns(),
            )
    }

    fn is_connected(&self) -> bool {
        self.core.session_established()
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        self.core.venue
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        self.binary_option_state.record_instrument(&instrument);
        Self::apply_instrument(&self.registry, &self.ws_client, instrument);
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    fn retain_unresolved_submissions(&self) -> bool {
        true
    }

    fn generate_account_state(
        &self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        reported: bool,
        ts_event: UnixNanos,
        info: Option<Params>,
    ) -> anyhow::Result<()> {
        self.emitter
            .emit_account_state(balances, margins, reported, ts_event, info);
        Ok(())
    }

    fn start(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        let sender = get_exec_event_sender();
        self.emitter.set_sender(sender);
        self.subscribe_applied_fills();

        self.ensure_binary_option_close_barrier_registered();

        if self.core.is_started() {
            return Ok(());
        }

        self.core.set_started();

        log::info!(
            "Started Lighter execution client: client_id={}, account_id={}, environment={:?}, has_credentials={}",
            self.core.client_id,
            self.core.account_id,
            self.config.environment,
            self.has_credentials(),
        );

        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        if self.core.is_stopped()
            && !self.core.session_established()
            && self.session_tasks_finished()
        {
            return Ok(());
        }

        log::info!("Stopping Lighter execution client {}", self.core.client_id);

        self.begin_session_shutdown();

        self.core.set_stopped();

        log::info!("Lighter execution client stopped");
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        log::debug!("Resetting Lighter execution client {}", self.core.client_id);
        self.begin_session_shutdown();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing Lighter execution client {}", self.core.client_id);
        self.stop()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();
        self.ensure_binary_option_close_barrier_registered();

        if self.core.session_established() && self.pending_tasks.is_open() {
            return Ok(());
        }

        // Without credentials the engine would accept the connection and
        // then deny every order per-submission. Fail before any WS/REST
        // work so reconciliation and strategies never start.
        if !self.has_credentials() {
            anyhow::bail!(
                "Lighter execution client requires credentials; \
                 set private_key, account_index, and api_key_index in the config \
                 or use the deployment-specific credential environment variables"
            );
        }

        log::info!(
            "Connecting Lighter execution client {}",
            self.core.client_id
        );

        // Synchronous stop/reset can only initiate teardown. Complete it before
        // publishing a replacement socket or sharing its connection epoch.
        if !self.session_tasks_finished() || !self.pending_tasks.is_open() {
            self.begin_session_shutdown();
            self.finish_session_shutdown().await?;
        }

        if !self.pending_tasks.is_open() {
            self.pending_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Lighter task generation: {e}"))?;
            self.cancellation_token = self.pending_tasks.cancellation_token();
        }

        let ws_client = self.ws_client.clone();
        let setup_guard = TaskGroupGuard::new(&[&self.pending_tasks], move || {
            ws_client.begin_shutdown();
        });

        self.auth_refresh_notify = Arc::new(tokio::sync::Notify::new());
        self.scheduled_cancel_notify = Arc::new(tokio::sync::Notify::new());

        // Reset the readiness gate and clear derived position/account caches
        // so a prior session's state cannot leak past the strict-await gate.
        // The Reconnected path (WS-layer transparent reconnect) is unaffected:
        // it does not re-enter `connect()`. Its next `account_all_positions`
        // frame replaces the position cache through the consumption loop.
        self.dispatch.account_streams_ready.reset();
        self.dispatch.clear_position_cache();
        self.dispatch.clear_account_state_cache();

        self.http_client
            .verify_ecdsa_api_key(self.credential.as_ref())
            .await?;
        self.ensure_instruments_initialized_async().await?;
        self.refresh_nonce().await?;

        // Auto-approval is an HTTP transaction prepared before the replacement WebSocket exists
        self.nonce_ready_connection_epoch
            .store(self.ws_client.connection_epoch(), Ordering::Release);
        let account_detail = self.fetch_account_detail().await;
        if let Some(detail) = &account_detail {
            self.log_account_tier(detail);

            let _ = tokio::time::timeout(
                REFERRAL_ATTRIBUTION_TIMEOUT,
                self.apply_referral_attribution(detail),
            )
            .await;
        }

        self.recover_account_binary_options(account_detail.as_ref())
            .await;

        if let Err(e) = self.submit_integrator_auto_approval().await {
            // Bail on venue 21149 ("integrator is not approved") so the
            // operator catches it at startup rather than at first order.
            // Other failures are tolerated: approval is account-scoped and
            // may already be in place, or a reconnect can retry.
            let is_unapproved = e.chain().any(|cause| {
                matches!(
                    cause.downcast_ref::<LighterHttpError>(),
                    Some(LighterHttpError::Venue { code: 21149, .. }),
                )
            });

            if is_unapproved {
                self.nonce_ready_connection_epoch
                    .store(NONCE_CONNECTION_EPOCH_UNAVAILABLE, Ordering::Release);
                return Err(e.context(
                    "Lighter account is not integrator-approved (venue 21149); \
                     orders cannot be placed",
                ));
            }

            log::warn!("Lighter integrator approval failed; continuing startup: {e:?}");
        }

        self.nonce_ready_connection_epoch
            .store(NONCE_CONNECTION_EPOCH_UNAVAILABLE, Ordering::Release);

        if let Err(e) = self.sync_nonce_from_venue().await {
            log::debug!(
                "Failed to sync Lighter nonce after integrator approval; continuing startup: {e:?}"
            );
        }

        self.subscribe_applied_fills();

        if let Err(e) = self.spawn_ws_consumer().await {
            self.begin_session_shutdown();

            return match self.finish_session_shutdown().await {
                Ok(()) => Err(e),
                Err(shutdown_error) => Err(anyhow::anyhow!(
                    "{e}; failed to roll back partial Lighter connection: {shutdown_error}"
                )),
            };
        }

        self.nonce_ready_connection_epoch
            .store(self.ws_client.connection_epoch(), Ordering::Release);

        let ready = async {
            self.await_account_streams_ready(30.0).await?;
            self.start_scheduled_cancel().await?;
            self.start_binary_option_settlement()
        }
        .await;

        if let Err(e) = ready {
            log::warn!("Connect failed after WS started, tearing down: {e}");
            self.begin_session_shutdown();

            if let Err(shutdown_error) = self.finish_session_shutdown().await {
                log::warn!("Failed to finish partial Lighter connection: {shutdown_error}");
            }

            return Err(e);
        }

        spawn_binary_option_periodic_refresh(self);

        setup_guard.disarm();
        self.core.set_session_established();

        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        if !self.core.session_established() && self.session_tasks_finished() {
            return Ok(());
        }

        log::info!(
            "Disconnecting Lighter execution client {}",
            self.core.client_id
        );

        self.begin_session_shutdown();
        let tasks_result = self.finish_session_shutdown().await;

        self.core.clear_session_established();

        log::info!("Disconnected: client_id={}", self.core.client_id);
        tasks_result
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let credential = self.credential.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Lighter execution client cannot submit without credentials")
        })?;

        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;
        if order.is_closed() {
            log::warn!("Cannot submit closed order {}", order.client_order_id());
            return Ok(());
        }

        let cached_instrument = self
            .core
            .cache()
            .instrument(&order.instrument_id())
            .cloned();

        if let Some(reason) = local_submit_denial_reason(&order, cached_instrument.as_ref()) {
            self.emitter.emit_order_denied(&order, &reason.to_string());
            return Ok(());
        }

        let plan = match self.prepare_create_order_plan(&order, cmd.params.as_ref()) {
            Ok(plan) => plan,
            Err(e) => {
                let reason = OrderDeniedReason::ValidationFailed {
                    detail: format!("Lighter submit_order failed: {e}"),
                };

                self.emitter.emit_order_denied(&order, &reason.to_string());
                return Ok(());
            }
        };

        if let Err(e) = self.dispatch_create_order_plan(&plan, credential) {
            let reason = OrderDeniedReason::SubmitFailed {
                detail: format!("Lighter submit_order failed: {e:#}"),
            };

            self.emitter.emit_order_denied(&order, &reason.to_string());
        }

        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        let credential = self.credential.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Lighter execution client cannot submit without credentials")
        })?;

        if cmd.order_list.client_order_ids.is_empty() {
            log::debug!("submit_order_list called with empty order list");
            return Ok(());
        }

        let orders = self.core.get_orders_for_list(&cmd.order_list)?;
        if orders.iter().any(is_grouped_order) {
            let result = self
                .prepare_create_group_plan(&orders, cmd.params.as_ref())
                .and_then(|plan| {
                    let context = self.fanout_dispatch_context(credential)?;
                    self.spawn_task("submit_grouped_orders", async move {
                        context
                            .dispatch_batch_plans(vec![BatchOrderPlan::CreateGroup(plan)])
                            .await;
                        Ok(())
                    });

                    Ok(())
                });

            if let Err(e) = result {
                let reason = grouped_submit_denial_reason(&e);
                for order in &orders {
                    self.emitter.emit_order_denied(order, &reason);
                }
            }

            return Ok(());
        }

        let mut plans = Vec::with_capacity(orders.len());

        for order in orders {
            if order.is_closed() {
                log::warn!("Cannot submit closed order {}", order.client_order_id());
                continue;
            }

            let cached_instrument = self
                .core
                .cache()
                .instrument(&order.instrument_id())
                .cloned();

            if let Some(reason) = local_submit_denial_reason(&order, cached_instrument.as_ref()) {
                self.emitter.emit_order_denied(&order, &reason.to_string());
                continue;
            }

            match self.prepare_create_order_plan(&order, cmd.params.as_ref()) {
                Ok(plan) => plans.push(plan),
                Err(e) => {
                    let reason = OrderDeniedReason::ValidationFailed {
                        detail: format!("Lighter submit_order_list failed: {e}"),
                    }
                    .to_string();

                    self.emitter.emit_order_denied(&order, &reason);
                }
            }
        }

        if plans.is_empty() {
            log::warn!(
                "Lighter submit_order_list: no supported orders to dispatch for {}",
                cmd.order_list.id,
            );
            return Ok(());
        }

        let context = self.fanout_dispatch_context(credential)?;
        self.spawn_task("submit_order_list", async move {
            context
                .dispatch_batch_plans(
                    plans
                        .into_iter()
                        .map(|plan| BatchOrderPlan::Create(Box::new(plan)))
                        .collect(),
                )
                .await;
            Ok(())
        });

        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        let credential = self
            .credential
            .as_ref()
            .ok_or_else(|| {
                anyhow::anyhow!("Lighter execution client cannot modify without credentials")
            })
            .inspect_err(|e| self.deny_modify_commands(std::slice::from_ref(&cmd), e))?;

        self.dispatch_signed_modify_order(&cmd, credential);
        Ok(())
    }

    fn batch_modify_orders(&self, cmd: BatchModifyOrders) -> anyhow::Result<()> {
        let credential = self
            .credential
            .as_ref()
            .ok_or_else(|| {
                anyhow::anyhow!("Lighter execution client cannot modify without credentials")
            })
            .inspect_err(|e| self.deny_modify_commands(&cmd.modifies, e))?;

        let context = self
            .fanout_dispatch_context(credential)
            .inspect_err(|e| self.deny_modify_commands(&cmd.modifies, e))?;
        let mut plans = Vec::with_capacity(cmd.modifies.len());

        for modify in &cmd.modifies {
            if !self.admit_modify_order(modify) {
                continue;
            }

            match self.prepare_modify_order_plan(modify) {
                Ok(plan) => plans.push(BatchOrderPlan::Modify(plan)),
                Err(e) => {
                    let mut events = self.dispatch.order_events.lock();
                    self.dispatch.clear_pending_modify_if_command(
                        &modify.client_order_id,
                        modify.command_id,
                    );
                    self.emitter.emit_order_modify_denied_event(
                        modify.strategy_id,
                        modify.instrument_id,
                        modify.client_order_id,
                        modify.venue_order_id,
                        &format!("Lighter modify_order failed: {e}"),
                        self.clock.get_time_ns(),
                        Some(modify.command_id),
                    );

                    release_modify_events(
                        modify.client_order_id,
                        &self.dispatch,
                        &self.emitter,
                        &mut events,
                    );
                }
            }
        }

        if !plans.is_empty() {
            self.spawn_task("batch_modify_orders", async move {
                context.dispatch_batch_plans(plans).await;
                Ok(())
            });
        }

        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        let credential = self
            .credential
            .as_ref()
            .ok_or_else(|| {
                anyhow::anyhow!("Lighter execution client cannot cancel without credentials")
            })
            .inspect_err(|e| self.deny_cancel_commands(std::slice::from_ref(&cmd), e))?;

        // Planning first keeps a group sent between these calls from losing one leg
        let plan = self.prepare_cancel_order_plan(&cmd);

        if let Some(plans) = self.prepare_oco_cancel_plans(&cmd) {
            let context = self.fanout_dispatch_context(credential).inspect_err(|e| {
                self.deny_cancel_commands(std::slice::from_ref(&cmd), e);
            })?;

            let plans = plans
                .into_iter()
                .map(|plan| {
                    let emit = self.can_emit_order_cancel_rejected(&plan.client_order_id);

                    if let Some(command_id) = plan.command_id {
                        self.dispatch.register_cancel_command(
                            plan.client_order_id,
                            command_id,
                            emit,
                        );
                    }

                    BatchOrderPlan::Cancel(plan, emit)
                })
                .collect();

            self.spawn_task("cancel_oco_orders", async move {
                context.dispatch_batch_plans(plans).await;
                Ok(())
            });

            return Ok(());
        }

        self.dispatch_signed_cancel_order(&cmd, plan, credential);
        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        let cache = self.core.cache();
        let account_id = Some(&self.core.account_id);
        let instrument_id = Some(&cmd.instrument_id);

        let submitted_local = cache
            .orders_active_local(None, instrument_id, None, None, cmd.order_side)
            .into_iter()
            .filter(|order| {
                self.dispatch
                    .order_identities
                    .contains_key(&order.client_order_id())
            });

        let mut seen = AHashSet::new();

        // Keep cancel-all scoped to the orders selected from the strategy cache.
        // The venue can receive an order before the cache applies `OrderSubmitted` or `OrderAccepted`.
        let cancels: Vec<_> = cache
            .orders_open(None, instrument_id, None, account_id, cmd.order_side)
            .into_iter()
            .chain(cache.orders_inflight(None, instrument_id, None, account_id, cmd.order_side))
            .chain(submitted_local)
            .filter(|order| seen.insert(order.client_order_id()))
            .map(|order| {
                cancel_order_from_cancel_all(&cmd, order.client_order_id(), order.strategy_id())
            })
            .collect();

        drop(cache);

        if cancels.is_empty() {
            return Ok(());
        }

        self.dispatch_cancel_orders(&cancels)
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        self.dispatch_cancel_orders(&cmd.cancels)
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        // Lighter has no public REST endpoint that returns a snapshot of
        // account balances and margins; the only authoritative source is the
        // `account_all_assets` WebSocket stream. Replay the most recent
        // cached state so the engine sees something synchronously. The
        // cache is populated by the consumption loop on every venue push.
        let cached = self.dispatch.snapshot_account_state();
        match cached {
            Some(state) => {
                log::debug!("Lighter query_account replaying cached AccountState");
                self.emitter.send_account_state(state);
            }
            None => {
                log::warn!(
                    "Lighter query_account: no AccountState cached yet \
                     (account_all_assets stream has not pushed since connect)",
                );
            }
        }

        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.credential.is_some(),
            "Lighter query_order requires credentials"
        );
        let client = self.order_report_client();
        let emitter = self.emitter.clone();
        let verify_key = self.verify_report_api_key();

        if let Some(order) = self.core.cache().order_owned(&cmd.client_order_id)
            && order.account_id() == Some(self.core.account_id)
            && order.instrument_id() == cmd.instrument_id
        {
            bind_cached_child_order(&self.dispatch, &order, self.core.account_id);
            self.dispatch.seed_order_restoration(order);
        }

        let _ = order_shape_pending(&self.core, &self.dispatch, &cmd.client_order_id);
        let child_context = self.child_probe_context();
        self.spawn_task("query_order", async move {
            verify_key.await?;
            client
                .query_order(&cmd, &emitter, child_context.as_ref())
                .await
        });

        Ok(())
    }

    fn generate_order_status_report_task(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
        self.bind_order_report_child(cmd);
        let credential = self.credential.clone();
        let http = self.http_client.clone();
        let verify_key = self.verify_report_api_key();
        let registry = Arc::clone(&self.registry);
        let account_id = self.core.account_id;
        let clock = self.clock;
        let core = self.core.clone();
        let dispatch = self.dispatch.clone();
        let cancellation_token = self.cancellation_token.clone();
        let client_order_id = cmd.client_order_id;
        let venue_order_id = cmd.venue_order_id;
        let instrument_id = cmd.instrument_id;
        let bo_ws_client = self
            .binary_options_config()
            .is_some()
            .then(|| self.ws_client.clone());
        let bo_state = self.binary_option_state.clone();
        let data_sender = try_get_data_event_sender();
        let child_context = self.child_probe_context();
        let collection_context = child_context.clone();
        let lookup_registry = Arc::clone(&registry);
        let collection_dispatch = dispatch.clone();

        Some(ExecutionReportTask::new(
            async move {
                let Some(credential) = credential else {
                    log::warn!("Lighter generate_order_status_report: no credentials");
                    return Ok(None);
                };

                if client_order_id.is_none() && venue_order_id.is_none() {
                    log::warn!(
                        "Lighter generate_order_status_report: must supply client_order_id or venue_order_id"
                    );
                    return Ok(None);
                }

                let lookup = resolve_order_report_lookup(
                    &http,
                    &lookup_registry,
                    bo_ws_client.as_ref(),
                    data_sender.as_ref(),
                    Some(&bo_state),
                    &collection_dispatch,
                    instrument_id,
                    client_order_id.as_ref(),
                    venue_order_id.as_ref(),
                )
                .await?;

                verify_key.await?;
                let order = collect_order_for_report(
                    &http,
                    &lookup_registry,
                    &collection_dispatch,
                    &credential,
                    &lookup,
                    collection_context.as_ref(),
                )
                .await?;

                Ok(order.map(|order| (lookup, order)))
            },
            move |collected| {
                anyhow::ensure!(
                    !cancellation_token.is_cancelled(),
                    "Lighter report session stopped"
                );

                if collected.is_none() {
                    ensure_order_absence_ready(&core, &dispatch, client_order_id, venue_order_id)?;
                }

                let report = collected
                    .map(
                        |(lookup, order)| -> anyhow::Result<Option<OrderStatusReport>> {
                            let parsed = lookup.parse(
                                &order,
                                &registry,
                                account_id,
                                clock.get_time_ns(),
                                &dispatch,
                            )?;
                            let report = &parsed.0;
                            let pending = core
                                .cache()
                                .client_order_id(&report.venue_order_id)
                                .copied()
                                .is_some_and(|cloid| dispatch.has_pending_modify(&cloid));

                            if !pending {
                                restore_reconciled_order(
                                    &core,
                                    &dispatch,
                                    report.venue_order_id,
                                    order.client_order_index,
                                    report.order_status.is_closed(),
                                );
                                dispatch.record_order_reduction(
                                    order.client_order_index,
                                    report.venue_order_id,
                                    order.initial_base_amount - report.quantity.as_decimal(),
                                );
                            }

                            dispatch.record_order_version(
                                order.client_order_index,
                                report.venue_order_id,
                                report.instrument_id,
                                order.order_version,
                            );

                            let verified_local_cloid = parsed.1;
                            let report = lookup.translate(&dispatch, parsed);
                            sync_binary_option_rest_order_collateral(
                                &order,
                                verified_local_cloid,
                                &dispatch,
                                &registry,
                            );

                            if is_unowned_child_cancel(&dispatch, order.client_order_index, &report)
                            {
                                return Ok(None);
                            }

                            if let Some(context) = &child_context {
                                request_child_recovery(&core, context, &report);
                            }

                            ensure_order_report_ready(&core, &dispatch, report).map(Some)
                        },
                    )
                    .transpose()?
                    .flatten();

                if let Some(report) = &report {
                    dispatch.seed_accepted_from_report(report);
                }

                Ok(report)
            },
        ))
    }

    fn generate_order_status_reports_task(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
        let client = self.report_client();
        let verify_key = self.verify_report_api_key();
        let core = self.core.clone();
        let dispatch = self.dispatch.clone();
        let cancellation_token = self.cancellation_token.clone();
        let child_context = self.child_probe_context();
        let command = cmd.clone();
        let collection_command = command.clone();
        let collection_context = child_context.clone();
        Some(ExecutionReportTask::new(
            async move {
                verify_key.await?;
                let sweep = client
                    .collect_order_status_reports(&collection_command)
                    .await;

                if let Some(context) = &collection_context {
                    recover_terminal_reports(&sweep, context).await;
                }

                Ok(sweep)
            },
            move |sweep| {
                anyhow::ensure!(
                    !cancellation_token.is_cancelled(),
                    "Lighter report session stopped"
                );

                if let Some(context) = &child_context {
                    request_child_report_recoveries(&core, context, &sweep, None);
                }

                finish_order_reports(&core, &dispatch, sweep, &command, None)
            },
        ))
    }

    fn generate_fill_reports_task(
        &self,
        cmd: &GenerateFillReports,
    ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
        let client = self.report_client();
        let verify_key = self.verify_report_api_key();
        let mut instruments = self.report_instruments(cmd.instrument_id);
        let core = self.core.clone();
        let dispatch = self.dispatch.clone();
        let cancellation_token = self.cancellation_token.clone();
        let child_context = self.child_probe_context();
        let command = cmd.clone();
        let cmd_log_level = cmd.log_receipt_level;
        Some(ExecutionReportTask::new(
            async move {
                verify_key.await?;
                let mut markets = BTreeSet::new();
                let result = client
                    .collect_fill_reports(&command, &mut instruments, &mut markets, None)
                    .await;
                Ok((markets, result))
            },
            move |(markets, result)| {
                anyhow::ensure!(
                    !cancellation_token.is_cancelled(),
                    "Lighter report session stopped"
                );
                let reports = finish_fill_reports(&core, &dispatch, markets, result)?.reports;

                if let Some(context) = &child_context {
                    spawn_child_recoveries(context);
                }

                Self::log_report_receipt(reports.len(), "FillReport", cmd_log_level);
                Ok(reports)
            },
        ))
    }

    fn generate_position_status_reports_task(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> Option<ExecutionReportTask<Vec<PositionStatusReport>>> {
        let core = self.core.clone();
        let dispatch = self.dispatch.clone();
        let cancellation_token = self.cancellation_token.clone();
        let registry = Arc::clone(&self.registry);
        let binary_options_enabled = self.binary_options_config().is_some();

        let bo_recovery = binary_options_enabled.then(|| {
            (
                self.http_client.clone(),
                self.ws_client.clone(),
                try_get_data_event_sender(),
                self.binary_option_state.clone(),
                Arc::clone(&self.registry),
                cmd.instrument_id,
            )
        });

        let command = cmd.clone();
        let binary_option_state = self.binary_option_state.clone();
        let clock = self.clock;
        Some(ExecutionReportTask::new(
            async move {
                if let Some((
                    http_client,
                    ws_client,
                    data_sender,
                    bo_state,
                    recovery_registry,
                    Some(instrument_id),
                )) = bo_recovery
                {
                    recover_binary_option_instrument_if_needed(
                        &http_client,
                        &recovery_registry,
                        &ws_client,
                        data_sender.as_ref(),
                        Some(&bo_state),
                        instrument_id,
                        None,
                    )
                    .await;
                }

                Ok(())
            },
            move |()| {
                anyhow::ensure!(
                    !cancellation_token.is_cancelled(),
                    "Lighter report session stopped"
                );
                let (reports, complete, _) = cached_position_reports(
                    &core,
                    &dispatch,
                    &registry,
                    &command,
                    binary_options_enabled.then_some(&binary_option_state),
                    clock.get_time_ns(),
                )?;
                anyhow::ensure!(
                    complete,
                    "Lighter position snapshot does not cover the requested instrument scope"
                );
                Self::log_report_receipt(
                    reports.len(),
                    "PositionStatusReport",
                    command.log_receipt_level,
                );
                Ok(reports)
            },
        ))
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let Some(credential) = &self.credential else {
            log::warn!("Lighter generate_order_status_report: no credentials");
            return Ok(None);
        };

        if cmd.client_order_id.is_none() && cmd.venue_order_id.is_none() {
            log::warn!(
                "Lighter generate_order_status_report: must supply client_order_id or venue_order_id",
            );
            return Ok(None);
        }

        self.bind_order_report_child(cmd);

        if self.binary_options_config().is_some()
            && let Some(instrument_id) = cmd.instrument_id
        {
            let data_sender = try_get_data_event_sender();
            recover_binary_option_instrument_if_needed(
                &self.http_client,
                &self.registry,
                &self.ws_client,
                data_sender.as_ref(),
                Some(&self.binary_option_state),
                instrument_id,
                None,
            )
            .await;
        }

        let lookup = OrderReportLookup::new(
            &self.registry,
            &self.dispatch,
            cmd.instrument_id,
            cmd.client_order_id.as_ref(),
            cmd.venue_order_id.as_ref(),
        )?;

        let child_context = self.child_probe_context();

        self.verify_report_api_key().await?;

        let report = if let Some(order) = collect_order_for_report(
            &self.http_client,
            &self.registry,
            &self.dispatch,
            credential,
            &lookup,
            child_context.as_ref(),
        )
        .await?
        {
            let parsed = lookup.parse(
                &order,
                &self.registry,
                self.core.account_id,
                self.clock.get_time_ns(),
                &self.dispatch,
            )?;

            if !self
                .core
                .cache()
                .client_order_id(&parsed.0.venue_order_id)
                .is_some_and(|cloid| self.dispatch.has_pending_modify(cloid))
            {
                restore_reconciled_order(
                    &self.core,
                    &self.dispatch,
                    parsed.0.venue_order_id,
                    order.client_order_index,
                    parsed.0.order_status.is_closed(),
                );
                self.dispatch.record_order_reduction(
                    order.client_order_index,
                    parsed.0.venue_order_id,
                    order.initial_base_amount - parsed.0.quantity.as_decimal(),
                );
            }

            self.dispatch.record_order_version(
                order.client_order_index,
                parsed.0.venue_order_id,
                parsed.0.instrument_id,
                order.order_version,
            );

            let verified_local_cloid = parsed.1;
            let report = lookup.translate(&self.dispatch, parsed);
            sync_binary_option_rest_order_collateral(
                &order,
                verified_local_cloid,
                &self.dispatch,
                &self.registry,
            );

            if is_unowned_child_cancel(&self.dispatch, order.client_order_index, &report) {
                return Ok(None);
            }

            if let Some(context) = &child_context {
                request_child_recovery(&self.core, context, &report);
            }

            Some(ensure_order_report_ready(
                &self.core,
                &self.dispatch,
                report,
            )?)
        } else {
            ensure_order_absence_ready(
                &self.core,
                &self.dispatch,
                cmd.client_order_id,
                cmd.venue_order_id,
            )?;
            None
        };

        if let Some(report) = &report {
            self.dispatch.seed_accepted_from_report(report);
        }

        Ok(report)
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.verify_report_api_key().await?;
        self.collect_order_reports(cmd, None).await
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        self.verify_report_api_key().await?;
        let reports = self.paginate_fill_reports(&cmd, None).await?.reports;
        Self::log_report_receipt(reports.len(), "FillReport", cmd.log_receipt_level);
        Ok(reports)
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        if self.binary_options_config().is_some()
            && let Some(instrument_id) = cmd.instrument_id
        {
            let data_sender = try_get_data_event_sender();
            recover_binary_option_instrument_if_needed(
                &self.http_client,
                &self.registry,
                &self.ws_client,
                data_sender.as_ref(),
                Some(&self.binary_option_state),
                instrument_id,
                None,
            )
            .await;
        }

        let (reports, complete, _) = self.cached_position_reports(cmd)?;
        anyhow::ensure!(
            complete,
            "Lighter position snapshot does not cover the requested instrument scope",
        );
        Self::log_report_receipt(reports.len(), "PositionStatusReport", cmd.log_receipt_level);
        Ok(reports)
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        self.generate_startup_mass_status(lookback_mins, &[]).await
    }

    async fn generate_startup_mass_status(
        &self,
        lookback_mins: Option<u64>,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        self.verify_report_api_key().await?;
        let ts_init = self.clock.get_time_ns();

        // Inactive order updates use whole seconds. Start both sweeps at that
        // precision so a boundary fill cannot lose its matching order.
        let lookback_start = lookback_mins
            .map(DurationNanos::try_from_mins)
            .transpose()?
            .map(|lookback| UnixNanos::from_seconds(ts_init.saturating_sub(lookback).as_seconds()));

        // open_only = false so the inactive-orders fan-out runs and surfaces
        // canceled / rejected / expired / filled orders that the engine
        // needs for reconciliation. The active markets set bounds the fan-out
        // to markets with known account activity.
        let mut order_cmd = GenerateOrderStatusReports::new(
            UUID4::new(),
            ts_init,
            false,
            None,
            lookback_start,
            None,
            None,
            None,
        );

        order_cmd.log_receipt_level = LogLevel::Debug;

        let fill_cmd = GenerateFillReports::new(
            UUID4::new(),
            ts_init,
            None,
            None,
            lookback_start,
            None,
            None,
            None,
        );

        let position_cmd =
            GeneratePositionStatusReports::new(UUID4::new(), ts_init, None, None, None, None, None);

        let startup_markets: AHashSet<_> = instrument_ids.iter().copied().collect();

        let pre_existing_bo_ids: AHashSet<InstrumentId> = if self.binary_options_config().is_some()
        {
            self.registry
                .all_market_indices()
                .into_iter()
                .filter_map(|idx| self.registry.instrument_id(idx))
                .filter(|id| is_binary_option_instrument(*id))
                .collect()
        } else {
            AHashSet::new()
        };

        let (initial_reports, _, initial_coverage) = self.cached_position_reports(&position_cmd)?;
        let mut initial_positions = (initial_reports, initial_coverage);
        let (mut order_reports, mut fills, mut reports_complete) = self
            .collect_mass_status_reports(&order_cmd, &fill_cmd, &startup_markets)
            .await?;

        self.invalidate_settled_bo_positions(&mut initial_positions.0, &mut initial_positions.1);

        // Retention can cut through trades with the same timestamp
        let retained_start = fills
            .oldest_served
            .and_then(|oldest| oldest.checked_add(DurationNanos::new(1)));

        let history_start = match (lookback_start, retained_start) {
            (Some(start), _) if fills.covers_window => Some(start),
            (Some(start), Some(oldest)) => Some(start.max(oldest)),
            (_, oldest) => oldest,
        };

        let mut position_result = self
            .startup_positions(
                &position_cmd,
                &initial_positions,
                history_start,
                &startup_markets,
                &mut order_reports,
                &mut fills,
            )
            .await?;

        if self.binary_options_config().is_none() {
            order_reports.retain(|report| !is_binary_option_instrument(report.instrument_id));
            fills
                .reports
                .retain(|report| !is_binary_option_instrument(report.instrument_id));
        }

        let mut fill_reports = fills.reports;

        position_result
            .0
            .retain(|report| !fills.withheld_instruments.contains(&report.instrument_id));

        for id in &fills.withheld_instruments {
            if let Some(market_id) = self.registry.market_index(id) {
                position_result
                    .2
                    .mark_market_skipped(market_id, is_binary_option_instrument(*id));
            }
        }

        let (mut position_reports, positions_complete, mut position_coverage) = position_result;
        self.invalidate_settled_bo_positions(&mut position_reports, &mut position_coverage);
        reports_complete &= positions_complete && fills.withheld_instruments.is_empty();
        let payout_check_ts = self.clock.get_time_ns();

        if self.binary_options_config().is_some() {
            reports_complete &= self.withhold_late_uncached_bo_reports(
                &pre_existing_bo_ids,
                &mut order_reports,
                &mut fill_reports,
                &mut position_reports,
                &mut position_coverage,
            );
            self.withhold_payout_bo_reports(
                &mut order_reports,
                &mut fill_reports,
                &position_reports,
                payout_check_ts,
            );
        }

        Self::log_report_receipt(
            position_reports.len(),
            "PositionStatusReport",
            position_cmd.log_receipt_level,
        );

        if lookback_start.is_some() {
            let touched = order_reports
                .iter()
                .map(|report| report.instrument_id)
                .chain(fill_reports.iter().map(|report| report.instrument_id));
            reports_complete &= self.add_flat_mass_status_positions(
                &mut position_reports,
                &position_coverage,
                touched,
                ts_init,
                payout_check_ts,
            );
        } else if self.binary_options_config().is_some() {
            reports_complete &= self.reconcile_unbounded_bo_mass_status(
                &mut order_reports,
                &mut fill_reports,
                &mut position_reports,
                &position_coverage,
                ts_init,
                payout_check_ts,
            );
        }

        self.publish_terminal_fill_bundles(
            &mut order_reports,
            &fill_reports,
            &position_coverage,
            payout_check_ts,
        )?;

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            self.core.venue,
            ts_init,
            None,
        );

        mass_status.set_report_window(lookback_start, reports_complete);
        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        log::debug!(
            "Generated Lighter mass status: {} orders, {} fills, {} positions",
            mass_status.order_reports().len(),
            mass_status.fill_reports().len(),
            mass_status.position_reports().len(),
        );

        Ok(Some(mass_status))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use nautilus_common::{
        clients::ExecutionClient,
        live::{get_runtime, runner::replace_exec_event_sender},
        messages::ExecutionEvent,
        msgbus::{publish_instrument, switchboard::get_instrument_topic},
        testing::wait_until_async,
    };
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_live::task::TaskSpawner;
    use nautilus_model::{
        events::{OrderEventAny, OrderSubmitted},
        identifiers::{ClientOrderId, InstrumentId, Venue},
        instruments::{Instrument, InstrumentAny},
        types::Price,
    };
    use rstest::rstest;
    use tokio_util::sync::CancellationToken;

    use super::{
        AUTH_TOKEN_REFRESH_INTERVAL, AUTH_TOKEN_REFRESH_RETRY_MAX_DELAY, AuthTokenRefreshBackoff,
        AuthTokenRefreshOutcome, LighterExecutionClient, TierCrossCheck,
        auth_token_refresh_next_delay, auth_token_rotation_channels,
        fixtures::{
            TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, TEST_MARKET_INDEX, TEST_NEXT_NONCE,
            account_id, assert_nonce_reusable, create_execution_client,
            create_execution_client_with_config, register_test_instrument,
            spawn_local_exec_mock_server, strategy_id, test_config, test_credential, trader_id,
            wait_for_spawned_tasks,
        },
        next_auth_token_refresh_retry_delay, refresh_auth_token_until_rotated, tier_quota_report,
    };
    use crate::{
        common::{
            enums::{LighterAccountTier, LighterPositionMarginMode},
            rate_limit::build_tx_rate_limiter,
        },
        websocket::{
            LighterWsError,
            dispatch::{PendingSendTx, PendingSendTxKind, WsDispatchState},
            messages::LighterWsChannel,
        },
    };

    #[rstest]
    #[case(
        "proxy_url",
        "127.0.0.1:8080",
        "Lighter proxy_url must be an absolute http:// or https:// URL with a host"
    )]
    #[case(
        "base_url_ws",
        "wss://example.com/stream?readonly=true",
        "Lighter execution WebSocket URL must not set readonly=true; it does not disable trading"
    )]
    #[case(
        "venue",
        "LIGHTER-ALT",
        "Lighter execution venue must not contain '-'; use '_' so the account ID issuer can match"
    )]
    fn execution_constructor_rejects_config_footguns(
        #[case] field: &str,
        #[case] value: &str,
        #[case] expected: &str,
    ) {
        let (client, _, _) = create_execution_client();
        let mut config = test_config();
        match field {
            "proxy_url" => config.proxy_url = Some(value.into()),
            "base_url_ws" => config.base_url_ws = Some(value.to_string()),
            "venue" => config.venue = Some(Venue::from(value)),
            _ => unreachable!(),
        }

        assert_eq!(
            LighterExecutionClient::new(client.core, config)
                .unwrap_err()
                .to_string(),
            expected
        );
    }

    #[rstest]
    #[case(0, true)]
    #[case(9_999, true)]
    #[case(10_000, false)]
    #[case(u32::MAX, false)]
    fn market_order_slippage_constructor_validates_range(#[case] value: u32, #[case] valid: bool) {
        let (client, _, _) = create_execution_client();
        let mut config = test_config();
        config.market_order_slippage_bps = value;
        let result = LighterExecutionClient::new(client.core, config);

        if valid {
            assert_eq!(result.unwrap().config().market_order_slippage_bps, value);
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "Lighter market_order_slippage_bps must be in [0, 10000)"
            );
        }
    }

    #[rstest]
    #[case(419)]
    #[case(1_295_941)]
    #[case(u64::MAX)]
    fn scheduled_cancel_constructor_rejects_invalid_timeout(#[case] timeout: u64) {
        let (client, _, _) = create_execution_client();
        let mut config = test_config();
        config.scheduled_cancel_timeout_secs = Some(timeout);
        let error = LighterExecutionClient::new(client.core, config).unwrap_err();
        assert_eq!(
            error.to_string(),
            "scheduled_cancel_timeout_secs must be in [420, 1295940]"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn scheduled_cancel_refresh_retries_after_venue_rejection() {
        let mock = spawn_local_exec_mock_server().await;
        let mut config = test_config();
        config.base_url_http = Some(format!("http://{}", mock.addr));
        config.base_url_ws = Some(format!("ws://{}/stream", mock.addr));
        config.scheduled_cancel_timeout_secs = Some(420);
        let (mut client, _cache, _rx) = create_execution_client_with_config(config);

        client.connect().await.unwrap();
        mock.tx_responses.lock().await.insert(
            TEST_NEXT_NONCE + 1,
            serde_json::json!({"status": 2, "event_info": r#"{"ae":"temporary failure"}"#}),
        );

        client.scheduled_cancel_notify.notify_one();
        wait_until_async(
            || async { mock.send_txs.lock().await.len() == 2 },
            Duration::from_secs(5),
        )
        .await;

        client.scheduled_cancel_notify.notify_one();
        wait_until_async(
            || async { mock.send_txs.lock().await.len() == 3 },
            Duration::from_secs(5),
        )
        .await;

        let frames = mock.send_txs.lock().await.clone();

        let parse_info = |frame: &serde_json::Value| -> serde_json::Value {
            if let Some(raw) = frame["data"]["tx_info"].as_str() {
                serde_json::from_str(raw).unwrap()
            } else {
                frame["data"]["tx_info"].clone()
            }
        };

        assert_eq!(parse_info(&frames[0])["Nonce"], TEST_NEXT_NONCE);
        assert_eq!(parse_info(&frames[1])["Nonce"], TEST_NEXT_NONCE + 1);
        assert_eq!(parse_info(&frames[2])["Nonce"], TEST_NEXT_NONCE + 2);
        assert!(
            parse_info(&frames[2])["Time"].as_i64().unwrap()
                > parse_info(&frames[0])["Time"].as_i64().unwrap()
        );

        client.disconnect().await.unwrap();
        assert_eq!(mock.send_txs.lock().await.clone(), frames);
        assert!(client.scheduled_cancel_handle.is_none());
        assert!(client.pending_tasks_all_finished());
        mock.server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn account_cancellation_dropped_during_quota_wait_is_retained_until_shutdown() {
        let (mut client, _, _) = create_execution_client();
        client.tx_rate_limiter = build_tx_rate_limiter(Some(1));
        let key = ustr::Ustr::from(crate::common::rate_limit::LIGHTER_TX_BUCKET);
        assert!(client.tx_rate_limiter.check_key(&key).is_ok());

        {
            let pending = client.cancel_all_orders_account();
            tokio::pin!(pending);
            tokio::select! {
                result = &mut pending => panic!("control must wait for quota: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }

        assert!(!client.pending_tasks.is_empty());
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);

        client.begin_session_shutdown();
        client.finish_session_shutdown().await.unwrap();

        assert!(client.pending_tasks.is_empty());
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            TEST_NEXT_NONCE,
        );
    }

    #[rstest]
    #[tokio::test]
    async fn account_cancellation_spawn_rejection_releases_latest_nonce() {
        let (client, _, _) = create_execution_client();
        client.pending_tasks.begin_shutdown();

        let error = client.cancel_all_orders_account().await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "failed to spawn Lighter account cancellation"
        );
        assert!(client.pending_tasks.is_empty());
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            TEST_NEXT_NONCE,
        );
    }

    #[rstest]
    #[tokio::test]
    async fn account_cancellation_ambiguous_error_identifies_pending_transaction() {
        let (mut client, _, _) = create_execution_client();
        client.ws_client.drop_next_send_tx_result_for_test().await;

        let error = client.cancel_all_orders_account().await.unwrap_err();
        let pending = client.dispatch.take_pending_sendtx();

        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].nonce, TEST_NEXT_NONCE);
        assert_eq!(pending[0].api_key_index, TEST_API_KEY_INDEX);
        assert_eq!(
            error.to_string(),
            format!(
                "failed to submit Lighter account cancellation transaction {}",
                pending[0].tx_hash
            ),
        );
        assert!(matches!(
            error.downcast_ref::<LighterWsError>(),
            Some(LighterWsError::SendTxOutcomeUnknown(_)),
        ));
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            TEST_NEXT_NONCE + 1,
        );
        client.begin_session_shutdown();
        client.finish_session_shutdown().await.unwrap();
    }

    #[rstest]
    #[case::definite_failure(false, 0, TEST_NEXT_NONCE + 1)]
    #[case::ambiguous_failure(true, 1, TEST_NEXT_NONCE + 2)]
    #[tokio::test]
    async fn account_cancellation_dropped_caller_preserves_dispatch_failure_handling(
        #[case] ambiguous: bool,
        #[case] pending_count: usize,
        #[case] next_nonce: i64,
    ) {
        let (mut client, _, _) = create_execution_client();
        if ambiguous {
            client.ws_client.drop_next_send_tx_result_for_test().await;
        }

        let mut blocker = client.build_tx_context(&test_credential()).unwrap();

        {
            let pending = client.cancel_all_orders_account();
            tokio::pin!(pending);
            tokio::select! {
                result = &mut pending => panic!("control must wait for its turn: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }

        assert!(!client.pending_tasks.is_empty());
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        blocker.send_reservation.release();
        wait_until_async(
            || async { client.pending_tasks.is_empty() },
            Duration::from_secs(2),
        )
        .await;

        assert_eq!(client.dispatch.pending_sendtx_len(), pending_count);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            next_nonce,
        );
        client.begin_session_shutdown();
        client.finish_session_shutdown().await.unwrap();
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[rstest]
    #[case::first_start(false)]
    #[case::already_started(true)]
    fn execution_sender_is_available_before_start_and_replaced_on_start(#[case] started: bool) {
        let (client, _cache, _rx) = create_execution_client();
        let (first_sender, mut first_receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_exec_event_sender(first_sender);
        let mut client = LighterExecutionClient::new(client.core, test_config()).unwrap();
        let emitter = client.emitter.clone();

        let submitted = OrderSubmitted::new(
            trader_id(),
            strategy_id(),
            InstrumentId::from("ETH-PERP.LIGHTER"),
            ClientOrderId::from("BEFORE-START"),
            account_id(),
            UUID4::new(),
            UnixNanos::from(17),
            UnixNanos::from(23),
        );

        emitter
            .try_send_order_event(OrderEventAny::Submitted(submitted.clone()))
            .unwrap();

        if started {
            client.start().unwrap();
        }

        let (second_sender, mut second_receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_exec_event_sender(second_sender);
        client.start().unwrap();

        let after_start = OrderSubmitted::new(
            trader_id(),
            strategy_id(),
            InstrumentId::from("BTC-PERP.LIGHTER"),
            ClientOrderId::from("AFTER-START"),
            account_id(),
            UUID4::new(),
            UnixNanos::from(29),
            UnixNanos::from(31),
        );

        emitter
            .try_send_order_event(OrderEventAny::Submitted(after_start.clone()))
            .unwrap();

        for (receiver, expected) in [
            (&mut first_receiver, submitted),
            (&mut second_receiver, after_start),
        ] {
            let ExecutionEvent::Order(OrderEventAny::Submitted(actual)) =
                receiver.try_recv().unwrap()
            else {
                panic!("expected submitted event");
            };

            assert_eq!(actual, expected);
            assert!(receiver.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn auth_token_rotation_retries_failed_mint() {
        let credential = test_credential();
        let channels = auth_token_rotation_channels(TEST_ACCOUNT_INDEX_I64);
        let cancellation_token = CancellationToken::new();
        let mint_attempts = Arc::new(AtomicUsize::new(0));
        let subscribe_attempts = Arc::new(AtomicUsize::new(0));

        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            refresh_auth_token_until_rotated(
                &credential,
                &channels,
                &cancellation_token,
                AuthTokenRefreshBackoff {
                    initial_delay: Duration::from_millis(10),
                    max_delay: Duration::from_millis(20),
                    window: Duration::from_secs(1),
                },
                {
                    let mint_attempts = Arc::clone(&mint_attempts);
                    move |_| {
                        let attempt = mint_attempts.fetch_add(1, Ordering::AcqRel);
                        if attempt == 0 {
                            Err(anyhow::anyhow!("mint unavailable"))
                        } else {
                            Ok(format!("token-{attempt}").into())
                        }
                    }
                },
                {
                    let subscribe_attempts = Arc::clone(&subscribe_attempts);
                    move |_channel, _token| {
                        let subscribe_attempts = Arc::clone(&subscribe_attempts);
                        async move {
                            subscribe_attempts.fetch_add(1, Ordering::AcqRel);
                            Ok::<(), crate::websocket::error::LighterWsError>(())
                        }
                    }
                },
            ),
        )
        .await
        .expect("rotation retry must complete within the test window");

        assert_eq!(outcome, AuthTokenRefreshOutcome::Rotated);
        assert_eq!(
            mint_attempts.load(Ordering::Acquire),
            2,
            "failed mint must retry before the next refresh interval",
        );
        assert_eq!(
            subscribe_attempts.load(Ordering::Acquire),
            channels.len(),
            "subscriptions must wait until token mint succeeds",
        );
    }

    #[tokio::test]
    async fn auth_token_rotation_retries_failed_resubscribe() {
        let credential = test_credential();
        let channels = auth_token_rotation_channels(TEST_ACCOUNT_INDEX_I64);
        let cancellation_token = CancellationToken::new();
        let mint_attempts = Arc::new(AtomicUsize::new(0));
        let subscribe_attempts = Arc::new(AtomicUsize::new(0));

        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            refresh_auth_token_until_rotated(
                &credential,
                &channels,
                &cancellation_token,
                AuthTokenRefreshBackoff {
                    initial_delay: Duration::from_millis(10),
                    max_delay: Duration::from_millis(20),
                    window: Duration::from_secs(1),
                },
                {
                    let mint_attempts = Arc::clone(&mint_attempts);
                    move |_| {
                        let attempt = mint_attempts.fetch_add(1, Ordering::AcqRel);
                        Ok(format!("token-{attempt}").into())
                    }
                },
                {
                    let subscribe_attempts = Arc::clone(&subscribe_attempts);
                    move |_channel, _token| {
                        let subscribe_attempts = Arc::clone(&subscribe_attempts);
                        async move {
                            let attempt = subscribe_attempts.fetch_add(1, Ordering::AcqRel);
                            if attempt == 0 {
                                Err(crate::websocket::error::LighterWsError::Client(
                                    "handler unavailable".to_string(),
                                ))
                            } else {
                                Ok(())
                            }
                        }
                    }
                },
            ),
        )
        .await
        .expect("rotation retry must complete within the test window");

        assert_eq!(outcome, AuthTokenRefreshOutcome::Rotated);
        assert_eq!(
            mint_attempts.load(Ordering::Acquire),
            2,
            "failed resubscribe must trigger a fresh auth-token mint",
        );
        assert_eq!(
            subscribe_attempts.load(Ordering::Acquire),
            channels.len() * 2,
            "failed resubscribe must retry the private account-channel set",
        );
    }

    #[tokio::test]
    async fn auth_token_rotation_exhausts_retry_window() {
        let credential = test_credential();
        let channels = auth_token_rotation_channels(TEST_ACCOUNT_INDEX_I64);
        let cancellation_token = CancellationToken::new();
        let mint_attempts = Arc::new(AtomicUsize::new(0));

        let refresh = refresh_auth_token_until_rotated(
            &credential,
            &channels,
            &cancellation_token,
            AuthTokenRefreshBackoff {
                initial_delay: Duration::from_millis(100),
                max_delay: Duration::from_millis(100),
                window: Duration::from_secs(1),
            },
            {
                let mint_attempts = Arc::clone(&mint_attempts);
                move |_| {
                    mint_attempts.fetch_add(1, Ordering::AcqRel);
                    Err(anyhow::anyhow!("mint unavailable"))
                }
            },
            |_channel, _token| async { Ok::<(), crate::websocket::error::LighterWsError>(()) },
        );

        let observe_retry = wait_until_async(
            || async { mint_attempts.load(Ordering::Acquire) > 1 },
            Duration::from_secs(2),
        );

        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(refresh, observe_retry)
        })
        .await
        .expect("rotation retry exhaustion must complete within the test window");

        assert_eq!(outcome, AuthTokenRefreshOutcome::Exhausted);
        assert!(
            mint_attempts.load(Ordering::Acquire) > 1,
            "persistent mint failure must retry until the window is exhausted",
        );
    }

    #[tokio::test]
    async fn auth_token_rotation_cancels_during_retry_backoff() {
        let credential = test_credential();
        let channels = auth_token_rotation_channels(TEST_ACCOUNT_INDEX_I64);
        let cancellation_token = CancellationToken::new();
        let mint_attempts = Arc::new(AtomicUsize::new(0));

        let cancel = cancellation_token.clone();
        let cancel_after_first_attempt = wait_until_async(
            || async { mint_attempts.load(Ordering::Acquire) > 0 },
            Duration::from_secs(2),
        );

        let refresh = refresh_auth_token_until_rotated(
            &credential,
            &channels,
            &cancellation_token,
            AuthTokenRefreshBackoff {
                initial_delay: Duration::from_secs(2),
                max_delay: Duration::from_secs(2),
                window: Duration::from_secs(5),
            },
            {
                let mint_attempts = Arc::clone(&mint_attempts);
                move |_| {
                    mint_attempts.fetch_add(1, Ordering::AcqRel);
                    Err(anyhow::anyhow!("mint unavailable"))
                }
            },
            |_channel, _token| async { Ok::<(), crate::websocket::error::LighterWsError>(()) },
        );

        let cancel_task = async move {
            cancel_after_first_attempt.await;
            cancel.cancel();
        };

        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(6), async {
            tokio::join!(refresh, cancel_task)
        })
        .await
        .expect("rotation cancellation must complete within the test window");

        assert_eq!(outcome, AuthTokenRefreshOutcome::Cancelled);
        assert_eq!(
            mint_attempts.load(Ordering::Acquire),
            1,
            "cancellation during backoff must stop before the next retry",
        );
    }

    #[rstest]
    #[case::rotated(AuthTokenRefreshOutcome::Rotated, Some(AUTH_TOKEN_REFRESH_INTERVAL))]
    #[case::cancelled(AuthTokenRefreshOutcome::Cancelled, None)]
    #[case::exhausted(
        AuthTokenRefreshOutcome::Exhausted,
        Some(AUTH_TOKEN_REFRESH_RETRY_MAX_DELAY)
    )]
    fn auth_token_refresh_next_delay_matches_outcome(
        #[case] outcome: AuthTokenRefreshOutcome,
        #[case] expected: Option<Duration>,
    ) {
        assert_eq!(auth_token_refresh_next_delay(outcome), expected);
    }

    #[rstest]
    fn auth_token_rotation_channels_match_private_account_streams() {
        assert_eq!(
            auth_token_rotation_channels(TEST_ACCOUNT_INDEX_I64),
            [
                LighterWsChannel::AccountAllOrders(TEST_ACCOUNT_INDEX_I64),
                LighterWsChannel::AccountAllTrades(TEST_ACCOUNT_INDEX_I64),
                LighterWsChannel::AccountAllPositions(TEST_ACCOUNT_INDEX_I64),
                LighterWsChannel::AccountAllAssets(TEST_ACCOUNT_INDEX_I64),
                LighterWsChannel::AccountTx(TEST_ACCOUNT_INDEX_I64),
                LighterWsChannel::UserStats(TEST_ACCOUNT_INDEX_I64),
            ],
        );
    }

    #[rstest]
    #[case::below_max(
        Duration::from_millis(10),
        Duration::from_millis(100),
        Duration::from_millis(20)
    )]
    #[case::at_max(
        Duration::from_millis(100),
        Duration::from_millis(100),
        Duration::from_millis(100)
    )]
    #[case::overflow_clamps(Duration::MAX, Duration::from_secs(300), Duration::from_secs(300))]
    fn next_auth_token_refresh_retry_delay_doubles_and_caps(
        #[case] current: Duration,
        #[case] max: Duration,
        #[case] expected: Duration,
    ) {
        assert_eq!(next_auth_token_refresh_retry_delay(current, max), expected);
    }

    #[rstest]
    #[tokio::test]
    async fn auth_token_refresh_is_retained_until_session_shutdown() {
        let (mut client, _cache, _rx) = create_execution_client();

        client
            .spawn_auth_token_refresh(test_credential())
            .expect("spawn auth token refresh");
        client
            .nonce_recovery_inflight
            .store(true, Ordering::Release);

        assert!(
            client
                .auth_refresh_handle
                .as_ref()
                .is_some_and(|handle| !handle.is_finished()),
        );

        client.begin_session_shutdown();
        client
            .finish_session_shutdown()
            .await
            .expect("session shutdown");

        assert!(client.auth_refresh_handle.is_none());
        assert!(!client.nonce_recovery_inflight.load(Ordering::Acquire));
    }

    #[rstest]
    #[tokio::test]
    async fn session_shutdown_rejects_tasks_registered_during_abort() {
        struct SpawnOnDrop {
            pending_tasks: TaskSpawner,
            rejected: Arc<AtomicBool>,
            polled: Arc<AtomicBool>,
        }

        impl Drop for SpawnOnDrop {
            fn drop(&mut self) {
                let polled = Arc::clone(&self.polled);

                let result = self.pending_tasks.spawn(async move {
                    polled.store(true, Ordering::Release);
                });

                self.rejected.store(result.is_err(), Ordering::Release);
            }
        }

        let (mut client, _cache, _rx) = create_execution_client();
        let rejected = Arc::new(AtomicBool::new(false));
        let polled = Arc::new(AtomicBool::new(false));
        let pending_spawner = client.pending_tasks.spawner().expect("task spawner");

        let guard = SpawnOnDrop {
            pending_tasks: pending_spawner.clone(),
            rejected: Arc::clone(&rejected),
            polled: Arc::clone(&polled),
        };

        pending_spawner
            .spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            })
            .expect("parent task spawn");

        client
            .finish_session_shutdown()
            .await
            .expect("session shutdown");

        assert!(client.pending_tasks.is_empty());
        assert!(rejected.load(Ordering::Acquire));
        assert!(!polled.load(Ordering::Acquire));
    }

    #[rstest]
    #[tokio::test]
    async fn session_shutdown_discards_pending_sendtx_before_epoch_reuse() {
        struct EnqueueOnDrop {
            dispatch: WsDispatchState,
            pending: Option<PendingSendTx>,
        }

        impl Drop for EnqueueOnDrop {
            fn drop(&mut self) {
                self.dispatch
                    .enqueue_pending_sendtx(self.pending.take().expect("pending sendTx"));
            }
        }

        let (mut client, _cache, _rx) = create_execution_client();
        let old_epoch = client.ws_client.connection_epoch();
        client.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: old_epoch,
            kind: PendingSendTxKind::Other,
            submitted_at: UnixNanos::default(),
            expected_delay_ms: 0,
            nonce: TEST_NEXT_NONCE,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "shutdown-pending".to_string(),
        });

        let guard = EnqueueOnDrop {
            dispatch: client.dispatch.clone(),
            pending: Some(PendingSendTx {
                batch_id: None,
                connection_epoch: old_epoch,
                kind: PendingSendTxKind::Other,
                submitted_at: UnixNanos::default(),
                expected_delay_ms: 0,
                nonce: TEST_NEXT_NONCE + 1,
                nonce_hold_until: Some(i64::MAX),
                nonce_allocation_id: 0,
                api_key_index: TEST_API_KEY_INDEX,
                tx_hash: "shutdown-late".to_string(),
            }),
        };

        client
            .pending_tasks
            .spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            })
            .expect("pending sendTx producer spawn");

        client
            .ws_stream_handle
            .insert(get_runtime().spawn(std::future::pending()));

        client.begin_session_shutdown();
        client
            .finish_session_shutdown()
            .await
            .expect("session shutdown");

        assert_eq!(client.ws_client.connection_epoch(), old_epoch);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[rstest]
    fn replacing_ws_client_preserves_cached_instruments_and_subscription() {
        let (mut client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let instrument = cache
            .borrow()
            .instrument(&instrument_id)
            .expect("instrument")
            .clone();
        client
            .ws_client
            .cache_instrument(TEST_MARKET_INDEX, instrument.clone());

        client.subscribe_instruments();
        let old_ws_client = client.take_ws_client();

        let cached_instruments = client.ws_client.instruments_cache();
        assert_eq!(
            cached_instruments
                .get(&TEST_MARKET_INDEX)
                .expect("cached instrument")
                .value(),
            &instrument,
        );

        let InstrumentAny::CryptoPerpetual(mut updated) = instrument else {
            panic!("expected perpetual instrument");
        };

        updated.ts_init = UnixNanos::from(37);
        updated.price_precision = 3;
        updated.price_increment = Price::from("0.001");
        publish_instrument(get_instrument_topic(instrument_id), &updated.into());

        let current = cached_instruments.get(&TEST_MARKET_INDEX).unwrap();
        assert_eq!(current.ts_init(), UnixNanos::from(37));
        assert_eq!(current.price_increment(), Price::from("0.001"));
        assert_eq!(
            old_ws_client
                .instruments_cache()
                .get(&TEST_MARKET_INDEX)
                .unwrap()
                .ts_init(),
            UnixNanos::default(),
        );
    }

    #[tokio::test]
    async fn update_leverage_requires_credentials() {
        let (mut client, _cache, _rx) = create_execution_client();
        client.credential = None;
        let instrument_id = InstrumentId::from("ETH-PERP.LIGHTER");

        let err = client
            .update_leverage(instrument_id, 500, LighterPositionMarginMode::Isolated)
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("cannot update leverage without credentials"),
        );
    }

    #[tokio::test]
    async fn update_leverage_requires_registered_instrument() {
        let (client, _cache, _rx) = create_execution_client();
        let unknown = InstrumentId::from("DOGE-PERP.LIGHTER");

        let err = client
            .update_leverage(unknown, 500, LighterPositionMarginMode::Isolated)
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("no Lighter market_index registered")
        );
        // Pin that nonce was not burned on the rejected path: instrument
        // lookup must happen before `build_tx_context` allocates a nonce.
        assert_nonce_reusable(&client.dispatch);
    }

    #[tokio::test]
    async fn update_leverage_unknown_send_outcome_retains_pending_nonce() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        client.ws_client.drop_next_send_tx_result_for_test().await;

        client
            .update_leverage(instrument_id, 500, LighterPositionMarginMode::Isolated)
            .unwrap();

        wait_for_spawned_tasks(&client).await;
        assert_eq!(client.dispatch.pending_sendtx_len(), 1);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE),
        );
    }

    #[rstest]
    #[case::zero(0, LighterPositionMarginMode::Cross, false)]
    #[case::above_max(10_001, LighterPositionMarginMode::Cross, false)]
    #[case::minimum(1, LighterPositionMarginMode::Cross, true)]
    #[case::maximum(10_000, LighterPositionMarginMode::Isolated, true)]
    #[tokio::test]
    async fn update_leverage_validates_margin_fraction_bounds(
        #[case] margin_fraction: u16,
        #[case] margin_mode: LighterPositionMarginMode,
        #[case] valid: bool,
    ) {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);

        let result = client.update_leverage(instrument_id, margin_fraction, margin_mode);
        if valid {
            result.unwrap();
            wait_for_spawned_tasks(&client).await;
            assert_nonce_reusable(&client.dispatch);
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("must be in 1..=10_000")
            );
        }
    }

    fn mark_all_streams_ready(client: &LighterExecutionClient) {
        let ready = &client.dispatch.account_streams_ready;
        ready.mark_orders();
        ready.mark_trades();
        ready.mark_positions();
        ready.mark_assets();
        ready.mark_user_stats();
    }

    #[tokio::test]
    async fn await_account_streams_ready_enforces_all_marks_and_reset() {
        let (client, _cache, _rx) = create_execution_client();

        let err = client.await_account_streams_ready(0.05).await.unwrap_err();
        assert!(
            err.to_string().contains("Timeout")
                && err.to_string().contains("Lighter account streams"),
            "unexpected error message, was {err}",
        );

        mark_all_streams_ready(&client);
        client.await_account_streams_ready(0.05).await.unwrap();

        client.dispatch.account_streams_ready.reset();

        let err = client.await_account_streams_ready(0.05).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("orders"), "pending list missing orders: {msg}");
        assert!(msg.contains("trades"), "pending list missing trades: {msg}");
        assert!(
            msg.contains("positions"),
            "pending list missing positions: {msg}",
        );
        assert!(msg.contains("assets"), "pending list missing assets: {msg}");
        assert!(
            msg.contains("user_stats"),
            "pending list missing user_stats: {msg}",
        );
    }

    #[tokio::test]
    async fn await_account_streams_ready_returns_when_streams_arrive_mid_wait() {
        let (client, _cache, _rx) = create_execution_client();
        let ready = Arc::clone(&client.dispatch.account_streams_ready);
        let (pending_tx, pending_rx) = tokio::sync::oneshot::channel();
        let mut pending_tx = Some(pending_tx);
        let wait = client.await_account_streams_ready(30.0);
        tokio::pin!(wait);

        let producer = tokio::spawn(async move {
            pending_rx.await.expect("readiness waiter parked");
            ready.mark_orders();
            ready.mark_trades();
            ready.mark_positions();
            ready.mark_assets();
            ready.mark_user_stats();
        });

        // Await the waiter before the producer so its completion cannot supply the wakeup
        tokio::time::timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| {
                let result = wait.as_mut().poll(cx);
                if result.is_pending()
                    && let Some(tx) = pending_tx.take()
                {
                    tx.send(()).expect("readiness producer alive");
                }

                result
            }),
        )
        .await
        .expect("marks must wake the waiter before its deadline")
        .unwrap();

        assert!(pending_tx.is_none(), "waiter must initially be pending");
        producer.await.unwrap();
    }

    #[tokio::test]
    async fn await_account_streams_ready_times_out_with_partial_marks() {
        // Three out of five streams marked must still time out: strict
        // await means every account stream has to deliver before connect
        // unblocks.
        let (client, _cache, _rx) = create_execution_client();
        let ready = &client.dispatch.account_streams_ready;
        ready.mark_orders();
        ready.mark_trades();
        ready.mark_positions();

        let err = client.await_account_streams_ready(0.05).await.unwrap_err();
        assert!(
            err.to_string().contains("assets"),
            "pending list should call out the missing stream, was {err}",
        );
    }

    #[rstest]
    #[case::standard_no_override(LighterAccountTier::Standard, None, 60, None)]
    #[case::standard_zero_is_default(LighterAccountTier::Standard, Some(0), 60, None)]
    #[case::standard_override_above_tier(
        LighterAccountTier::Standard,
        Some(24_000),
        24_000,
        Some(TierCrossCheck::AboveTier { documented: 60 })
    )]
    #[case::premium_raise_hint(
        LighterAccountTier::Premium,
        None,
        60,
        Some(TierCrossCheck::RaiseHint { documented: 24_000 })
    )]
    #[case::premium_configured_no_advisory(LighterAccountTier::Premium, Some(24_000), 24_000, None)]
    #[case::unknown_no_advisory(LighterAccountTier::Unknown(7), None, 60, None)]
    fn test_tier_quota_report(
        #[case] tier: LighterAccountTier,
        #[case] configured: Option<u32>,
        #[case] expected_active: u32,
        #[case] expected_cross_check: Option<TierCrossCheck>,
    ) {
        assert_eq!(
            tier_quota_report(tier, configured, 60),
            (expected_active, expected_cross_check),
        );
    }
}

#[cfg(test)]
mod fixtures {
    use std::{
        cell::RefCell,
        rc::Rc,
        str::FromStr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use ahash::AHashMap;
    use axum::{
        Router,
        extract::{
            Query,
            ws::{Message, WebSocket, WebSocketUpgrade},
        },
        routing::get,
    };
    use nautilus_common::{
        cache::Cache,
        clock::{Clock, VirtualClock},
        factories::OrderFactory,
        messages::{
            ExecutionEvent, ExecutionReport,
            execution::{GenerateOrderStatusReport, ModifyOrder, SubmitOrderList},
        },
        testing::wait_until_async,
    };
    use nautilus_core::{
        UUID4, UnixNanos,
        time::{AtomicTime, get_atomic_clock_realtime},
    };
    use nautilus_execution::engine::ExecutionEngine;
    use nautilus_live::{ExecutionClientCore, ExecutionEventEmitter};
    use nautilus_model::{
        accounts::MarginAccount,
        enums::{
            AccountType, ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus,
            OrderType, TimeInForce,
        },
        events::{AccountState, OrderAccepted, OrderEventAny, OrderPendingCancel, OrderSubmitted},
        identifiers::{
            AccountId, ClientId, ClientOrderId, InstrumentId, OrderListId, StrategyId, Symbol,
            TradeId, TraderId, VenueOrderId,
        },
        instruments::{CryptoPerpetual, Instrument, InstrumentAny},
        orders::{Order, OrderAny, OrderList, OrderTestBuilder},
        reports::FillReport,
        types::{AccountBalance, Currency, Money, Price, Quantity},
    };
    use nautilus_network::websocket::TransportBackend;
    use rust_decimal::Decimal;

    use super::{
        LighterExecutionClient,
        probes::{
            AckedOrderProbeContext, dispatch_deferred_order, handle_send_tx_ack_with_delay,
            promote_cancel_submission, recover_acked_action_report,
        },
        stream::{dispatch_lighter_order, dispatch_lighter_trade},
        transactions::{FanoutDispatchContext, PreparedBatchTx},
    };
    use crate::{
        common::{
            credential::Credential,
            enums::{
                LighterDeployment, LighterEnvironment, LighterGroupingType, LighterMarketStatus,
                LighterOrderKind, LighterOrderSide, LighterOrderStatus, LighterOrderTimeInForce,
                LighterProductType, LighterTradeType, LighterTriggerStatus, LighterTxStatus,
                LighterTxType,
            },
            symbol::MarketRegistry,
        },
        config::{LighterBinaryOptionsConfig, LighterExecutionClientConfig},
        http::{
            client::LighterHttpClient,
            models::{LighterEvents, LighterNextNonce, LighterOrder, LighterTrade, LighterTx},
            parse::{BinaryOptionBookLifecycle, parse_binary_option_events_with_lifecycle},
        },
        signing::{
            nonce::NonceAllocation,
            tx::{CancelAllOrdersTxInfo, TxContext},
        },
        websocket::dispatch::{
            LIGHTER_INSTRUMENT_CACHE, OrderIdentity, OrderShapeSnapshot, PendingOrderAction,
            PendingSendTx, PendingSendTxKind, WsDispatchState, cache_instruments_for_reports,
        },
    };

    const TEST_PRIVATE_KEY: &str =
        "0b8e0f63c24d8baacd9d29ad4e9a4b73c4a8d2bb8b16dc4fa9d7c2e1d3a8b1f0e8d3a4c5b6e7f001";

    const TEST_ACCOUNT_INDEX: u64 = 12345;

    pub(super) const TEST_ACCOUNT_INDEX_I64: i64 = 12345;

    pub(super) const TEST_API_KEY_INDEX: u8 = 5;

    pub(super) const TEST_NEXT_NONCE: i64 = 42;

    pub(super) const TEST_DAY_SUBMISSION_MS: u64 = 1_700_000_000_000;

    pub(super) const TEST_DAY_EXPIRY_MS: u64 = 1_700_006_400_000;

    pub(super) const TEST_MARKET_INDEX: i64 = 0;

    const TEST_ORDER_NONCE: i64 = 281_474_720_725_346;

    pub(super) const TEST_SUBMISSION_NONCE: i64 = 2_042;

    pub(super) fn enqueue_batch_tx(context: &FanoutDispatchContext, prepared: &PreparedBatchTx) {
        let mut pending = prepared.pending.clone();
        let now_ms = (context.clock.get_time_ns().as_u64() / 1_000_000) as i64;
        context.enqueue_pending_batch_tx(&mut pending, now_ms);
    }

    pub(super) fn handle_send_tx_ack_for_connection(
        dispatch: &WsDispatchState,
        account_index: Option<i64>,
        connection_epoch: u64,
        code: i64,
        tx_hash: Option<&str>,
    ) -> Option<PendingSendTx> {
        handle_send_tx_ack_with_delay(
            dispatch,
            account_index,
            connection_epoch,
            code,
            tx_hash,
            None,
            UnixNanos::default(),
        )
    }

    pub(super) fn handle_send_tx_ack(
        dispatch: &WsDispatchState,
        account_index: Option<i64>,
        code: i64,
        tx_hash: Option<&str>,
    ) -> Option<PendingSendTx> {
        handle_send_tx_ack_for_connection(dispatch, account_index, 0, code, tx_hash)
    }

    pub(super) fn trader_id() -> TraderId {
        TraderId::from("TRADER-001")
    }

    pub(super) fn client_id() -> ClientId {
        ClientId::from("LIGHTER")
    }

    pub(super) fn account_id() -> AccountId {
        AccountId::from("LIGHTER-001")
    }

    pub(super) fn strategy_id() -> StrategyId {
        StrategyId::from("S-001")
    }

    pub(super) fn test_credential() -> Credential {
        Credential::new(TEST_API_KEY_INDEX, TEST_PRIVATE_KEY, TEST_ACCOUNT_INDEX).unwrap()
    }

    pub(super) fn test_config() -> LighterExecutionClientConfig {
        test_config_with_use_gtd(true)
    }

    pub(super) fn test_config_with_use_gtd(use_gtd: bool) -> LighterExecutionClientConfig {
        LighterExecutionClientConfig {
            account_id: account_id(),
            account_index: Some(TEST_ACCOUNT_INDEX),
            api_key_index: Some(TEST_API_KEY_INDEX),
            private_key: Some(TEST_PRIVATE_KEY.into()),
            base_url_http: Some("http://127.0.0.1:1".to_string()),
            base_url_ws: Some("ws://127.0.0.1:1/stream".to_string()),
            proxy_url: None,
            environment: LighterEnvironment::Testnet,
            deployment: LighterDeployment::Lighter,
            venue: None,
            http_timeout_secs: 1,
            ws_timeout_secs: 1,
            market_order_slippage_bps: 50,
            rest_quota_per_min: None,
            sendtx_quota_per_min: None,
            transport_backend: TransportBackend::default(),
            use_gtd,
            scheduled_cancel_timeout_secs: None,
            binary_options: None,
        }
    }

    pub(super) fn create_execution_client() -> (
        LighterExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        create_execution_client_with_config(test_config())
    }

    pub(super) struct LocalExecMockServer {
        pub(super) addr: std::net::SocketAddr,
        pub(super) send_txs: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
        pub(super) tx_responses: Arc<tokio::sync::Mutex<AHashMap<i64, serde_json::Value>>>,
        pub(super) bo_positions_snapshot: Arc<tokio::sync::Mutex<serde_json::Value>>,
        pub(super) events_response: Arc<tokio::sync::Mutex<serde_json::Value>>,
        pub(super) ws_push_tx: tokio::sync::broadcast::Sender<serde_json::Value>,
        pub(super) next_nonce: Arc<std::sync::atomic::AtomicI64>,
        pub(super) tx_calls: Arc<AtomicUsize>,
        pub(super) rest_calls: Arc<AtomicUsize>,
        pub(super) first_rest_at: Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
        pub(super) server: tokio::task::JoinHandle<()>,
    }

    pub(super) async fn spawn_local_exec_mock_server() -> LocalExecMockServer {
        async fn handle_ws(
            mut socket: WebSocket,
            send_txs: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
            tx_hashes: Arc<tokio::sync::Mutex<AHashMap<String, (i64, String)>>>,
            bo_positions_snapshot: Arc<tokio::sync::Mutex<serde_json::Value>>,
            mut push_rx: tokio::sync::broadcast::Receiver<serde_json::Value>,
        ) {
            let _ = socket
                .send(Message::Text(
                    serde_json::json!({"type": "connected"}).to_string().into(),
                ))
                .await;

            loop {
                let msg = tokio::select! {
                    pushed = push_rx.recv() => {
                        match pushed {
                            Ok(frame) => {
                                if socket.send(Message::Text(frame.to_string().into())).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    next = socket.recv() => match next {
                        Some(Ok(msg)) => msg,
                        _ => break,
                    }
                };

                let text = match msg {
                    Message::Text(text) => text,
                    Message::Close(_) => break,
                    _ => continue,
                };

                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };

                match value.get("type").and_then(|v| v.as_str()) {
                    Some("ping") => {
                        let _ = socket
                            .send(Message::Text(
                                serde_json::json!({"type": "pong"}).to_string().into(),
                            ))
                            .await;
                    }
                    Some("subscribe") => {
                        let ch = value
                            .get("channel")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        let normalized = ch.replace('/', ":");
                        let prefix = ch.split('/').next().unwrap_or_default();
                        let frame = match prefix {
                            "account_all_orders" => serde_json::json!({
                                "type": "subscribed/account_all_orders",
                                "channel": normalized,
                                "orders": {},
                            }),
                            "account_all_trades" => serde_json::json!({
                                "type": "subscribed/account_all_trades",
                                "channel": normalized,
                                "trades": [],
                                "total_volume": "0",
                                "monthly_volume": "0",
                                "weekly_volume": "0",
                                "daily_volume": "0",
                            }),
                            "account_all_positions" => {
                                let bo_positions = bo_positions_snapshot.lock().await.clone();
                                serde_json::json!({
                                    "type": "subscribed/account_all_positions",
                                    "channel": normalized,
                                    "positions": {},
                                    "bo_positions": bo_positions,
                                    "shares": [],
                                })
                            }
                            "account_all_assets" => serde_json::json!({
                                "type": "subscribed/account_all_assets",
                                "channel": normalized,
                                "assets": {},
                                "timestamp": 1_700_000_000_000_u64,
                            }),
                            "user_stats" => serde_json::json!({
                                "type": "subscribed/user_stats",
                                "channel": normalized,
                                "stats": {
                                    "account_trading_mode": 0,
                                    "collateral": "1000.000000",
                                    "portfolio_value": "1000.000000",
                                    "leverage": "1.0",
                                    "available_balance": "1000.000000",
                                    "margin_usage": "0.0",
                                    "buying_power": "1000.000000",
                                },
                                "timestamp": 1_700_000_000_000_u64,
                            }),
                            _ => serde_json::json!({
                                "type": format!("subscribed/{prefix}"),
                                "channel": normalized,
                            }),
                        };

                        let _ = socket.send(Message::Text(frame.to_string().into())).await;
                    }
                    Some("jsonapi/sendtx") => {
                        let info = if let Some(raw) = value["data"]["tx_info"].as_str() {
                            serde_json::from_str::<serde_json::Value>(raw).unwrap_or_default()
                        } else {
                            value["data"]["tx_info"].clone()
                        };

                        let info_str = info.to_string();
                        let nonce = info["Nonce"].as_i64().unwrap_or(0);
                        let tx_type = value["data"]["tx_type"].as_u64().unwrap_or(0) as u8;
                        let tx_hash = if tx_type == LighterTxType::CancelAllOrders as u8 {
                            crate::signing::tx::compute_tx_hash(
                                &CancelAllOrdersTxInfo {
                                    context: TxContext {
                                        account_index: info["AccountIndex"].as_i64().unwrap(),
                                        api_key_index: info["ApiKeyIndex"].as_u64().unwrap() as u8,
                                        nonce,
                                        expired_at: info["ExpiredAt"].as_i64().unwrap(),
                                    },
                                    time_in_force: info["TimeInForce"].as_u64().unwrap() as u8,
                                    scheduled_time_ms: info["Time"].as_i64().unwrap(),
                                    skip_nonce: 0,
                                    cancel_all_market_index: None,
                                },
                                crate::common::consts::LIGHTER_TESTNET_CHAIN_ID,
                            )
                            .unwrap()
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>()
                        } else {
                            format!("mock-hash-{nonce}")
                        };

                        tx_hashes
                            .lock()
                            .await
                            .insert(tx_hash.clone(), (nonce, info_str));
                        send_txs.lock().await.push(value);
                        let ack = serde_json::json!({
                            "type": "jsonapi/sendtx",
                            "code": 200,
                            "tx_hash": tx_hash,
                        });
                        let _ = socket.send(Message::Text(ack.to_string().into())).await;
                    }
                    _ => {}
                }
            }
        }

        let send_txs: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let tx_responses: Arc<tokio::sync::Mutex<AHashMap<i64, serde_json::Value>>> =
            Arc::new(tokio::sync::Mutex::new(AHashMap::new()));
        let tx_hashes_to_nonce: Arc<tokio::sync::Mutex<AHashMap<String, (i64, String)>>> =
            Arc::new(tokio::sync::Mutex::new(AHashMap::new()));
        let next_nonce = Arc::new(std::sync::atomic::AtomicI64::new(TEST_NEXT_NONCE));
        let tx_calls = Arc::new(AtomicUsize::new(0));
        let rest_calls = Arc::new(AtomicUsize::new(0));
        let first_rest_at = Arc::new(std::sync::Mutex::new(None::<tokio::time::Instant>));
        let bo_positions_snapshot = Arc::new(tokio::sync::Mutex::new(serde_json::json!({})));

        let events_response = Arc::new(tokio::sync::Mutex::new(serde_json::json!({
            "code": 200,
            "next_cursor": 0,
            "events": [],
        })));

        let (ws_push_tx, _) = tokio::sync::broadcast::channel::<serde_json::Value>(64);

        let ws_send_txs = Arc::clone(&send_txs);
        let ws_hashes = Arc::clone(&tx_hashes_to_nonce);
        let ws_bo_positions = Arc::clone(&bo_positions_snapshot);
        let ws_push = ws_push_tx.clone();
        let http_events = Arc::clone(&events_response);
        let events_rest_calls = Arc::clone(&rest_calls);
        let events_first_rest = Arc::clone(&first_rest_at);
        let details_rest_calls = Arc::clone(&rest_calls);
        let details_first_rest = Arc::clone(&first_rest_at);
        let nonce_value = Arc::clone(&next_nonce);
        let nonce_rest_calls = Arc::clone(&rest_calls);
        let nonce_first_rest = Arc::clone(&first_rest_at);
        let http_responses = Arc::clone(&tx_responses);
        let http_hashes = Arc::clone(&tx_hashes_to_nonce);
        let http_tx_calls = Arc::clone(&tx_calls);
        let http_tx_rest_calls = Arc::clone(&rest_calls);
        let http_tx_first_rest = Arc::clone(&first_rest_at);
        let fallback_rest_calls = Arc::clone(&rest_calls);
        let fallback_first_rest = Arc::clone(&first_rest_at);

        let app = Router::new()
            .route(
                "/stream",
                get(move |ws: WebSocketUpgrade| {
                    let send_txs = Arc::clone(&ws_send_txs);
                    let tx_hashes = Arc::clone(&ws_hashes);
                    let bo_positions = Arc::clone(&ws_bo_positions);
                    let push_rx = ws_push.subscribe();

                    async move {
                        ws.on_upgrade(move |socket| {
                            handle_ws(socket, send_txs, tx_hashes, bo_positions, push_rx)
                        })
                    }
                }),
            )
            .route(
                "/api/v1/events",
                get(move || {
                    events_rest_calls.fetch_add(1, Ordering::SeqCst);
                    events_first_rest
                        .lock()
                        .unwrap()
                        .get_or_insert_with(tokio::time::Instant::now);
                    let events = Arc::clone(&http_events);
                    async move { axum::Json(events.lock().await.clone()) }
                }),
            )
            .route(
                "/api/v1/orderBookDetails",
                get(move || {
                    details_rest_calls.fetch_add(1, Ordering::SeqCst);
                    details_first_rest
                        .lock()
                        .unwrap()
                        .get_or_insert_with(tokio::time::Instant::now);
                    async { include_str!("../../test_data/http_order_book_details.json") }
                }),
            )
            .route(
                "/api/v1/nextNonce",
                get(move || {
                    nonce_rest_calls.fetch_add(1, Ordering::SeqCst);
                    nonce_first_rest
                        .lock()
                        .unwrap()
                        .get_or_insert_with(tokio::time::Instant::now);
                    let nonce = nonce_value.load(Ordering::SeqCst);

                    async move {
                        axum::Json(serde_json::json!({
                            "code": 200,
                            "nonce": nonce,
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/tx",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    http_tx_calls.fetch_add(1, Ordering::SeqCst);
                    http_tx_rest_calls.fetch_add(1, Ordering::SeqCst);
                    http_tx_first_rest
                        .lock()
                        .unwrap()
                        .get_or_insert_with(tokio::time::Instant::now);
                    let responses = Arc::clone(&http_responses);
                    let hashes = Arc::clone(&http_hashes);

                    async move {
                        let hash = params.get("value").cloned().unwrap_or_default();
                        let (nonce, info) = hashes
                            .lock()
                            .await
                            .get(&hash)
                            .cloned()
                            .unwrap_or_else(|| (0, "{}".to_string()));
                        let custom = responses.lock().await.get(&nonce).cloned();

                        let mut body = custom.unwrap_or_else(|| {
                            serde_json::json!({
                                "status": 2,
                                "event_info": r#"{"ae":""}"#,
                            })
                        });

                        if let Some(obj) = body.as_object_mut() {
                            obj.entry("code").or_insert(serde_json::json!(200));
                            obj.entry("hash").or_insert(serde_json::json!(hash));
                            obj.entry("type")
                                .or_insert(serde_json::json!(LighterTxType::CancelAllOrders as u8));
                            obj.entry("info").or_insert(serde_json::json!(info));
                            obj.entry("account_index")
                                .or_insert(serde_json::json!(TEST_ACCOUNT_INDEX_I64));
                            obj.entry("api_key_index")
                                .or_insert(serde_json::json!(TEST_API_KEY_INDEX));
                            obj.entry("nonce").or_insert(serde_json::json!(nonce));
                        }

                        axum::Json(body)
                    }
                }),
            )
            .fallback(move || {
                fallback_rest_calls.fetch_add(1, Ordering::SeqCst);
                fallback_first_rest
                    .lock()
                    .unwrap()
                    .get_or_insert_with(tokio::time::Instant::now);
                async { axum::http::StatusCode::NOT_FOUND }
            });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        LocalExecMockServer {
            addr,
            send_txs,
            tx_responses,
            bo_positions_snapshot,
            events_response,
            ws_push_tx,
            next_nonce,
            tx_calls,
            rest_calls,
            first_rest_at,
            server,
        }
    }

    pub(super) fn create_execution_client_with_config(
        config: LighterExecutionClientConfig,
    ) -> (
        LighterExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let venue = config.resolved_venue();

        let core = ExecutionClientCore::new(
            trader_id(),
            client_id(),
            venue,
            OmsType::Netting,
            account_id(),
            AccountType::Margin,
            None,
            cache.clone(),
        );

        let mut client = LighterExecutionClient::new(core, config).unwrap();
        client.dispatch.nonce_manager.refresh(
            TEST_ACCOUNT_INDEX_I64,
            TEST_API_KEY_INDEX,
            TEST_NEXT_NONCE,
        );

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
        client.emitter.set_sender(sender);

        (client, cache, receiver)
    }

    pub(super) fn register_test_instrument(
        client: &LighterExecutionClient,
        cache: &Rc<RefCell<Cache>>,
    ) -> InstrumentId {
        let instrument_id =
            client
                .registry
                .insert(TEST_MARKET_INDEX, "ETH", LighterProductType::Perp);
        let instrument = InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("ETH-PERP"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(Currency::from("USDC"))
                .settlement_currency(Currency::from("USDC"))
                .is_inverse(false)
                .price_precision(2)
                .size_precision(4)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.0001"))
                .min_notional(Money::from("10.000000 USDC"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );

        cache.borrow_mut().add_instrument(instrument).unwrap();

        instrument_id
    }

    pub(super) fn test_order_factory() -> OrderFactory {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        OrderFactory::new(
            trader_id(),
            strategy_id(),
            Some(0),
            Some(0),
            clock,
            false,
            false,
        )
    }

    pub(super) fn test_limit_order(
        factory: &mut OrderFactory,
        instrument_id: InstrumentId,
        client_order_id: &str,
    ) -> OrderAny {
        test_limit_order_with(
            factory,
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            TimeInForce::Gtc,
            None,
            false,
        )
    }

    pub(super) fn test_limit_order_with(
        factory: &mut OrderFactory,
        instrument_id: InstrumentId,
        client_order_id: &str,
        side: OrderSide,
        tif: TimeInForce,
        expire_time: Option<UnixNanos>,
        reduce_only: bool,
    ) -> OrderAny {
        factory.limit(
            instrument_id,
            side,
            Quantity::from("0.1000"),
            Price::from("2361.31"),
            Some(tif),
            expire_time,
            Some(false),
            Some(reduce_only),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(ClientOrderId::from(client_order_id)),
        )
    }

    pub(super) fn cache_order(cache: &Rc<RefCell<Cache>>, order: OrderAny) {
        cache
            .borrow_mut()
            .add_order(order, None, Some(client_id()), false)
            .unwrap();
    }

    pub(super) fn cache_accepted_order(
        cache: &Rc<RefCell<Cache>>,
        order: OrderAny,
        venue_order_id: VenueOrderId,
        client_id: Option<ClientId>,
    ) -> (InstrumentId, ClientOrderId) {
        let instrument_id = order.instrument_id();
        let client_order_id = order.client_order_id();
        let trader_id = order.trader_id();
        let strategy_id = order.strategy_id();
        cache
            .borrow_mut()
            .add_order(order, None, client_id, false)
            .unwrap();

        let accepted = OrderEventAny::Accepted(OrderAccepted::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            account_id(),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
        ));
        cache.borrow_mut().update_order(&accepted).unwrap();

        (instrument_id, client_order_id)
    }

    pub(super) fn cache_pending_cancel_order(
        cache: &Rc<RefCell<Cache>>,
        order: OrderAny,
        venue_order_id: VenueOrderId,
        causation_id: Option<UUID4>,
    ) {
        let (instrument_id, client_order_id) =
            cache_accepted_order(cache, order, venue_order_id, Some(client_id()));

        apply_pending_cancel(
            cache,
            instrument_id,
            client_order_id,
            venue_order_id,
            causation_id,
        );
    }

    pub(super) fn apply_pending_cancel(
        cache: &Rc<RefCell<Cache>>,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        causation_id: Option<UUID4>,
    ) {
        let mut pending_cancel = OrderPendingCancel::new(
            trader_id(),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(account_id()),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            Some(venue_order_id),
        );

        pending_cancel.causation_id = causation_id;
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingCancel(pending_cancel))
            .unwrap();
    }

    pub(super) fn submit_order_list_command(
        orders: &[OrderAny],
        order_list_id: &str,
    ) -> SubmitOrderList {
        let order_list = OrderList::new(
            OrderListId::from(order_list_id),
            orders[0].instrument_id(),
            strategy_id(),
            orders.iter().map(|order| order.client_order_id()).collect(),
            UnixNanos::default(),
        );

        let order_inits = orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect();

        SubmitOrderList::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            order_list,
            order_inits,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        )
    }

    pub(super) async fn wait_for_unacknowledged_sends(
        client: &LighterExecutionClient,
        count: usize,
    ) {
        wait_until_async(
            || async { client.dispatch.pending_sendtx_len() == count },
            Duration::from_secs(15),
        )
        .await;

        // Each send holds the gate until the client has handled its result
        let _gate = tokio::time::timeout(
            Duration::from_secs(15),
            client.nonce_submission_gate.write(),
        )
        .await
        .expect("timed out waiting for sends to release their nonces");
    }

    pub(super) async fn recv_order_event(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) -> OrderEventAny {
        let event = tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .expect("timed out waiting for execution event")
            .expect("execution event channel closed");

        match event {
            ExecutionEvent::Order(event) => event,
            event => panic!("expected order event, was {event:?}"),
        }
    }

    pub(super) fn assert_nonce_reusable(dispatch: &WsDispatchState) {
        assert_eq!(
            dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE - 1),
        );
        assert_eq!(
            dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            TEST_NEXT_NONCE,
        );
    }

    pub(super) fn test_native_group(
        instrument_id: InstrumentId,
        grouping: LighterGroupingType,
    ) -> Vec<OrderAny> {
        let has_parent = grouping != LighterGroupingType::OneCancelsTheOther;

        let ids = [
            ClientOrderId::from("O-GROUP-ENTRY"),
            ClientOrderId::from("O-GROUP-SL"),
            ClientOrderId::from("O-GROUP-TP"),
        ];

        let mut orders = Vec::new();
        if has_parent {
            orders.push(
                OrderTestBuilder::new(OrderType::Limit)
                    .trader_id(trader_id())
                    .strategy_id(strategy_id())
                    .instrument_id(instrument_id)
                    .client_order_id(ids[0])
                    .side(OrderSide::Buy)
                    .quantity(Quantity::from("0.1000"))
                    .price(Price::from("2300.00"))
                    .order_list_id(OrderListId::from("OL-GROUP"))
                    .contingency_type(ContingencyType::Oto)
                    .linked_order_ids(if grouping == LighterGroupingType::OneTriggersTheOther {
                        vec![ids[1]]
                    } else {
                        vec![ids[1], ids[2]]
                    })
                    .build(),
            );
        }

        let count = if grouping == LighterGroupingType::OneTriggersTheOther {
            1
        } else {
            2
        };

        let children = [
            (
                OrderType::StopLimit,
                Price::from("2190.00"),
                Price::from("2200.00"),
            ),
            (
                OrderType::LimitIfTouched,
                Price::from("2390.00"),
                Price::from("2400.00"),
            ),
        ];

        for (index, (kind, price, trigger)) in children.into_iter().take(count).enumerate() {
            let mut builder = OrderTestBuilder::new(kind);
            builder
                .trader_id(trader_id())
                .strategy_id(strategy_id())
                .instrument_id(instrument_id)
                .client_order_id(ids[index + 1])
                .side(OrderSide::Sell)
                .quantity(Quantity::from("0.1000"))
                .price(price)
                .trigger_price(trigger)
                .reduce_only(true)
                .order_list_id(OrderListId::from("OL-GROUP"));

            if has_parent {
                builder.parent_order_id(ids[0]);
            }

            if count == 2 {
                builder
                    .contingency_type(ContingencyType::Oco)
                    .linked_order_ids(vec![ids[2 - index]]);
            }

            orders.push(builder.build());
        }

        orders
    }

    pub(super) async fn wait_for_spawned_tasks(client: &LighterExecutionClient) {
        wait_until_async(
            || async { client.pending_tasks_all_finished() },
            Duration::from_secs(2),
        )
        .await;
    }

    pub(super) fn dispatcher_emitter() -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let mut emitter = ExecutionEventEmitter::new(
            get_atomic_clock_realtime(),
            trader_id(),
            account_id(),
            AccountType::Margin,
            None,
        );

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
        emitter.set_sender(sender);
        (emitter, receiver)
    }

    /// Test rig that owns a `WsDispatchState`, a process-global instrument
    /// cache entry, a `MarketRegistry`, and an emitter wired to a receiver.
    /// Used by every dispatcher test to keep the call-site short.
    pub(super) struct DispatcherRig {
        pub(super) dispatch: WsDispatchState,
        pub(super) registry: Arc<MarketRegistry>,
        pub(super) emitter: ExecutionEventEmitter,
        pub(super) rx: tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        pub(super) instrument_id: InstrumentId,
        pub(super) cloid: ClientOrderId,
    }

    pub(super) fn dispatcher_rig(cloid_suffix: &str) -> DispatcherRig {
        let registry = Arc::new(MarketRegistry::new());
        // All dispatcher tests share the same instrument (ETH-PERP) so
        // `LIGHTER_INSTRUMENT_CACHE` only ever holds one entry; per-test
        // isolation comes from the per-rig `WsDispatchState` and the
        // unique cloid built from `cloid_suffix`.
        let instrument_id = registry.insert(TEST_MARKET_INDEX, "ETH", LighterProductType::Perp);
        let instrument = InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("ETH-PERP"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(Currency::from("USDC"))
                .settlement_currency(Currency::from("USDC"))
                .is_inverse(false)
                .price_precision(2)
                .size_precision(4)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.0001"))
                .min_notional(Money::from("10.000000 USDC"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );
        LIGHTER_INSTRUMENT_CACHE.insert(instrument_id, instrument);
        let (emitter, rx) = dispatcher_emitter();

        DispatcherRig {
            dispatch: WsDispatchState::new(),
            registry,
            emitter,
            rx,
            instrument_id,
            cloid: ClientOrderId::new(format!("CLOID-{cloid_suffix}")),
        }
    }

    pub(super) fn register_identity(rig: &DispatcherRig) {
        register_identity_for(rig, OrderType::Limit);
    }

    pub(super) fn register_identity_for(rig: &DispatcherRig, order_type: OrderType) {
        let derived = rig.dispatch.derive_client_order_index(&rig.cloid);
        let client_order_index = rig.dispatch.register_cloid(derived, rig.cloid).unwrap();
        rig.dispatch.register_order_identity(
            rig.cloid,
            OrderIdentity::new(
                rig.instrument_id,
                strategy_id(),
                OrderSide::Buy,
                order_type,
                client_order_index,
            ),
        );
        rig.dispatch
            .mark_order_submission(&rig.cloid, TEST_SUBMISSION_NONCE);
    }

    pub(super) fn dispatcher_test_order(
        rig: &DispatcherRig,
        status: LighterOrderStatus,
    ) -> LighterOrder {
        let derived = rig.dispatch.derive_client_order_index(&rig.cloid);
        rig.dispatch.register_cloid(derived, rig.cloid).unwrap();

        LighterOrder {
            order_index: 281_476_929_510_110,
            client_order_index: derived,
            order_id: "281476929510110".to_string(),
            order_version: None,
            client_order_id: derived.to_string(),
            market_index: TEST_MARKET_INDEX,
            market_kind: None,
            market_symbol: None,
            owner_account_index: TEST_ACCOUNT_INDEX_I64,
            initial_base_amount: Decimal::from_str("0.0050").unwrap(),
            price: Decimal::from_str("2352.74").unwrap(),
            nonce: TEST_ORDER_NONCE,
            remaining_base_amount: Decimal::from_str("0.0050").unwrap(),
            is_ask: false,
            base_size: 50,
            base_price: 235_274,
            filled_base_amount: Decimal::ZERO,
            filled_quote_amount: Decimal::ZERO,
            side: Some(LighterOrderSide::Buy),
            order_type: LighterOrderKind::Limit,
            time_in_force: LighterOrderTimeInForce::GoodTillTime,
            reduce_only: false,
            trigger_price: Decimal::ZERO,
            order_expiry: 1_780_360_584_479,
            status,
            trigger_status: LighterTriggerStatus::Na,
            trigger_time: 0,
            parent_order_index: 0,
            parent_order_id: "0".to_string(),
            to_trigger_order_id_0: "0".to_string(),
            to_trigger_order_id_1: "0".to_string(),
            to_cancel_order_id_0: "0".to_string(),
            integrator_fee_collector_index: "0".to_string(),
            integrator_taker_fee: Decimal::ZERO,
            integrator_maker_fee: Decimal::ZERO,
            order_flags: None,
            block_height: 227_535_532,
            timestamp: 1_777_941_383_576,
            created_at: 1_777_941_383_576,
            updated_at: 1_777_941_383_900,
            transaction_time: 1_777_941_383_576_735,
        }
    }

    pub(super) fn dispatcher_test_trade(rig: &DispatcherRig, user_is_bidder: bool) -> LighterTrade {
        let derived = rig.dispatch.derive_client_order_index(&rig.cloid);
        rig.dispatch.register_cloid(derived, rig.cloid).unwrap();

        LighterTrade {
            trade_id: 19_209_006_902,
            trade_id_str: Some("19209006902".to_string()),
            tx_hash: "000000128b1ee814".to_string(),
            trade_type: LighterTradeType::Trade,
            market_id: TEST_MARKET_INDEX,
            market_kind: None,
            market_symbol: None,
            size: Decimal::from_str("0.1336").unwrap(),
            price: Decimal::from_str("2352.73").unwrap(),
            usd_amount: Decimal::from_str("314.324728").unwrap(),
            ask_id: 281_476_929_510_102,
            ask_id_str: Some("281476929510102".to_string()),
            ask_order_version: None,
            bid_id: 562_947_905_631_053,
            bid_id_str: Some("562947905631053".to_string()),
            bid_order_version: None,
            ask_client_id: if user_is_bidder { 0 } else { derived },
            ask_client_id_str: Some(if user_is_bidder {
                "0".to_string()
            } else {
                derived.to_string()
            }),
            bid_client_id: if user_is_bidder { derived } else { 0 },
            bid_client_id_str: Some(if user_is_bidder {
                derived.to_string()
            } else {
                "0".to_string()
            }),
            ask_account_id: if user_is_bidder {
                91_249
            } else {
                TEST_ACCOUNT_INDEX_I64
            },
            bid_account_id: if user_is_bidder {
                TEST_ACCOUNT_INDEX_I64
            } else {
                91_249
            },
            is_maker_ask: false,
            block_height: 227_535_535,
            timestamp: 1_777_941_384_181,
            taker_fee: Some(196),
            integrator_taker_fee: None,
            integrator_taker_fee_collector_index: None,
            taker_position_size_before: None,
            taker_entry_quote_before: None,
            taker_initial_margin_fraction_before: None,
            taker_position_sign_changed: None,
            taker_allocated_margin_usdc_before: None,
            taker_allocated_margin_usdc_after: None,
            maker_fee: Some(28),
            integrator_maker_fee: None,
            integrator_maker_fee_collector_index: None,
            maker_position_size_before: None,
            maker_entry_quote_before: None,
            maker_initial_margin_fraction_before: None,
            maker_position_sign_changed: None,
            maker_allocated_margin_usdc_before: None,
            maker_allocated_margin_usdc_after: None,
            transaction_time: 1_777_941_384_181_586,
            ask_account_pnl: None,
            bid_account_pnl: None,
        }
    }

    /// Drain all pending events from the rig's receiver. Useful when a
    /// test wants to assert what landed without timing-sensitive
    /// `recv_order_event` waits.
    pub(super) fn drain_events(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) -> Vec<ExecutionEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }

        events
    }

    pub(super) fn forced_probed_index(cloid: ClientOrderId) -> (i64, i64) {
        let source = WsDispatchState::new();
        let base_index = source.derive_client_order_index(&cloid);
        source
            .cloid_map
            .insert(base_index, ClientOrderId::from("O-FORCED-COLLISION"));
        let client_order_index = source.register_cloid(base_index, cloid).unwrap();
        (base_index, client_order_index)
    }

    pub(super) fn reconciliation_raw_order(
        client_order_index: i64,
        venue_order_id: VenueOrderId,
        status: LighterOrderStatus,
    ) -> LighterOrder {
        let rig = dispatcher_rig("RECONCILIATION-RAW");
        let mut raw = dispatcher_test_order(&rig, status);
        raw.order_index = venue_order_id.as_str().parse().unwrap();
        raw.order_id = venue_order_id.to_string();
        raw.client_order_index = client_order_index;
        raw.client_order_id = client_order_index.to_string();
        raw
    }

    pub(super) fn reconciliation_fill_report(
        instrument_id: InstrumentId,
        client_order_index: i64,
        venue_order_id: VenueOrderId,
        trade_id: &str,
    ) -> FillReport {
        FillReport::new(
            account_id(),
            instrument_id,
            venue_order_id,
            TradeId::new(trade_id),
            OrderSide::Buy,
            Quantity::from("0.1336"),
            Price::from("2352.73"),
            Money::from("0.000196 USDC"),
            LiquiditySide::Taker,
            Some(ClientOrderId::new(client_order_index.to_string())),
            None,
            UnixNanos::from(1),
            UnixNanos::from(2),
            Some(UUID4::new()),
        )
    }

    pub(super) fn enqueue_create(
        client: &LighterExecutionClient,
        order: &OrderAny,
        nonce: i64,
    ) -> i64 {
        let client_order_index = client
            .dispatch
            .derive_client_order_index(&order.client_order_id());
        client
            .dispatch
            .register_cloid(client_order_index, order.client_order_id())
            .unwrap();
        client.dispatch.register_order_identity(
            order.client_order_id(),
            OrderIdentity::new(
                order.instrument_id(),
                order.strategy_id(),
                order.order_side(),
                order.order_type(),
                client_order_index,
            ),
        );
        let now = UnixNanos::from(1_000_000_000);
        client.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Create {
                order: Box::new(order.clone()),
                client_order_index,
            },
            submitted_at: now,
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: format!("hash{nonce:02x}"),
        });

        client.dispatch.nonce_manager.refresh(
            TEST_ACCOUNT_INDEX_I64,
            TEST_API_KEY_INDEX,
            nonce + 1,
        );
        let _ = client
            .dispatch
            .nonce_manager
            .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX);
        client_order_index
    }

    impl From<i64> for NonceAllocation {
        fn from(nonce: i64) -> Self {
            Self { nonce, id: 0 }
        }
    }

    pub(super) fn enqueue_other(
        client: &LighterExecutionClient,
        allocation: impl Into<NonceAllocation>,
    ) {
        let NonceAllocation { nonce, id } = allocation.into();
        client.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Other,
            submitted_at: UnixNanos::from(1_000_000_000),
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: id,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: format!("hash{nonce:02x}"),
        });
    }

    pub(super) fn enqueue_cancel(
        client: &LighterExecutionClient,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        allocation: impl Into<NonceAllocation>,
    ) -> UUID4 {
        let command_id = UUID4::new();
        let pending = enqueue_cancel_pending(
            client,
            instrument_id,
            client_order_id,
            venue_order_id,
            allocation,
            command_id,
        );
        promote_cancel_submission(&client.dispatch, &pending);
        command_id
    }

    pub(super) fn enqueue_cancel_pending(
        client: &LighterExecutionClient,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        allocation: impl Into<NonceAllocation>,
        command_id: UUID4,
    ) -> PendingSendTx {
        let NonceAllocation { nonce, id } = allocation.into();
        client
            .dispatch
            .register_cancel_command(client_order_id, command_id, true);

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(command_id),
                emit_cancel_rejected: true,
                strategy_id: strategy_id(),
                instrument_id,
                client_order_id,
                venue_order_id: Some(venue_order_id),
            },
            submitted_at: UnixNanos::from(1_000_000_000),
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: id,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: format!("hash{nonce:02x}"),
        };

        client.dispatch.enqueue_pending_sendtx(pending.clone());

        pending
    }

    pub(super) fn enqueue_modify(
        client: &LighterExecutionClient,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        allocation: impl Into<NonceAllocation>,
    ) -> UUID4 {
        let NonceAllocation { nonce, id } = allocation.into();

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        client.dispatch.set_pending_modify_action(&command);
        client.dispatch.set_pending_modify_shape(
            &command,
            OrderShapeSnapshot {
                quantity: command.quantity.unwrap(),
                price: command.price,
                trigger_price: command.trigger_price,
            },
            None,
        );

        client
            .dispatch
            .set_pending_modify_nonce(&client_order_id, command.command_id, 0, nonce);
        client.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Modify {
                command_id: command.command_id,
                strategy_id: strategy_id(),
                instrument_id,
                client_order_id,
                venue_order_id: Some(venue_order_id),
            },
            submitted_at: UnixNanos::from(1_000_000_000),
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: id,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: format!("hash{nonce:02x}"),
        });

        command.command_id
    }

    pub(super) fn acked_probe_context(client: &LighterExecutionClient) -> AckedOrderProbeContext {
        AckedOrderProbeContext {
            http_client: client.http_client.clone(),
            registry: Arc::clone(&client.registry),
            credential: test_credential(),
            dispatch: client.dispatch.clone(),
            account_id: client.core.account_id,
            clock: client.clock,
            emitter: client.emitter.clone(),
            connection_epoch: client.ws_client.connection_epoch_atomic(),
            cancellation_token: client.cancellation_token.clone(),
            pending_tasks: client.pending_tasks.spawner().unwrap(),
        }
    }

    pub(super) fn failed_modify_tx(pending: &PendingSendTx) -> LighterTx {
        LighterTx {
            code: 200,
            message: None,
            hash: pending.tx_hash.clone(),
            tx_type: LighterTxType::ModifyOrder as u8,
            info: String::new(),
            event_info: serde_json::json!({"ae":"invalid order price"}).to_string(),
            status: LighterTxStatus::Failed,
            account_index: TEST_ACCOUNT_INDEX_I64,
            nonce: pending.nonce,
            api_key_index: pending.api_key_index,
            transaction_index: None,
            l1_address: None,
            expire_at: None,
            block_height: None,
            queued_at: None,
            executed_at: None,
            sequence_index: None,
            parent_hash: None,
            transaction_time: None,
            committed_at: None,
            verified_at: None,
        }
    }

    pub(super) async fn spawn_create_probe_server(
        tx: &LighterTx,
    ) -> (LighterHttpClient, tokio::task::JoinHandle<()>) {
        let body = serde_json::to_string(tx).unwrap();

        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { r#"{"code":200,"orders":[]}"# }),
            )
            .route(
                "/api/v1/tx",
                get(move || {
                    let body = body.clone();
                    async move { body }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();
        (client, server)
    }

    pub(super) async fn spawn_next_nonce_server(nonce: i64) -> String {
        let body = serde_json::to_string(&LighterNextNonce {
            code: 200,
            message: None,
            nonce,
        })
        .unwrap();

        let app = Router::new().route(
            "/api/v1/nextNonce",
            get(move || {
                let body = body.clone();
                async move { body }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        format!("http://{addr}")
    }

    pub(super) async fn spawn_counting_next_nonce_server(nonce: i64) -> (String, Arc<AtomicUsize>) {
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_for_route = Arc::clone(&requests);

        let body = serde_json::to_string(&LighterNextNonce {
            code: 200,
            message: None,
            nonce,
        })
        .unwrap();

        let app = Router::new().route(
            "/api/v1/nextNonce",
            get(move || {
                requests_for_route.fetch_add(1, Ordering::SeqCst);
                let body = body.clone();
                async move { body }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        (format!("http://{addr}"), requests)
    }

    pub(super) fn reduce_order_replay() -> (
        DispatcherRig,
        Rc<RefCell<Cache>>,
        ExecutionEngine,
        LighterOrder,
    ) {
        let rig = dispatcher_rig("REDUCE-REPLAY");
        let mut frame = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        frame.initial_base_amount = Decimal::from_str("0.0027").unwrap();
        frame.remaining_base_amount = frame.initial_base_amount;
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0027"))
            .price(Price::from("2352.74"))
            .build();
        rig.dispatch.register_create_identity(&order).unwrap();
        rig.dispatch
            .mark_order_submission(&rig.cloid, TEST_SUBMISSION_NONCE);
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(
                LIGHTER_INSTRUMENT_CACHE
                    .get(&rig.instrument_id)
                    .unwrap()
                    .value()
                    .clone(),
            )
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client_id()), false)
            .unwrap();
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
        engine.process(&OrderEventAny::Submitted(OrderSubmitted::new(
            trader_id(),
            strategy_id(),
            rig.instrument_id,
            rig.cloid,
            account_id(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
        )));
        (rig, cache, engine, frame)
    }

    pub(super) fn dispatch_reduce_frame(rig: &DispatcherRig, frame: &LighterOrder, deferred: bool) {
        if deferred {
            dispatch_deferred_order(rig.cloid, frame, &rig.dispatch, &rig.emitter);
        } else {
            dispatch_lighter_order(
                frame,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(3),
            );
        }
    }

    pub(super) fn consume_reduce_events(
        rig: &mut DispatcherRig,
        engine: &mut ExecutionEngine,
    ) -> Vec<OrderEventAny> {
        let mut orders = Vec::new();

        for event in drain_events(&mut rig.rx) {
            match event {
                ExecutionEvent::Order(event) => {
                    engine.process(&event);
                    orders.push(event);
                }
                ExecutionEvent::Report(report) => engine.reconcile_execution_report(&report),
                other => panic!("unexpected event: {other:?}"),
            }
        }

        orders
    }

    pub(super) fn replay_startup_trade(
        trade: &LighterTrade,
        terminal: Option<&LighterOrder>,
        dispatch: &WsDispatchState,
        emitter: &ExecutionEventEmitter,
        registry: &Arc<MarketRegistry>,
        ts_fill: UnixNanos,
    ) {
        let publish_trade = || {
            dispatch_lighter_trade(
                trade,
                dispatch,
                emitter,
                registry,
                account_id(),
                trader_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                ts_fill,
            );
        };

        publish_trade();

        if let Some(terminal) = terminal {
            dispatch_lighter_order(
                terminal,
                dispatch,
                emitter,
                registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                ts_fill,
            );
        }

        publish_trade();
    }

    pub(super) fn replay_startup_execution(
        rig: &mut DispatcherRig,
        engine: &RefCell<ExecutionEngine>,
        paired_status: Option<OrderStatus>,
        trade_id: TradeId,
    ) {
        let events = drain_events(&mut rig.rx);

        if let Some(expected) = paired_status {
            let [ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills))] =
                events.as_slice()
            else {
                panic!("expected one bundled execution report");
            };

            assert_eq!(report.order_status, expected);
            assert_eq!(fills[0].trade_id, trade_id);
        }

        for event in events {
            let ExecutionEvent::Report(report) = event else {
                panic!("expected WebSocket execution report");
            };

            engine.borrow_mut().reconcile_execution_report(&report);
        }
    }

    pub(super) fn startup_sell_fill(
        rig: &DispatcherRig,
    ) -> (LighterOrder, LighterOrder, LighterTrade) {
        let mut open = dispatcher_test_order(rig, LighterOrderStatus::Open);
        open.is_ask = true;
        open.side = Some(LighterOrderSide::Sell);
        open.client_order_index = 0;
        open.client_order_id = "0".to_string();
        open.time_in_force = LighterOrderTimeInForce::PostOnly;
        let mut trade = dispatcher_test_trade(rig, false);
        trade.timestamp =
            i64::try_from(get_atomic_clock_realtime().get_time_ns().as_millis()).unwrap() - 1000;
        open.created_at = trade.timestamp - 2000;
        open.updated_at = open.created_at;
        trade.ask_id = open.order_index;
        trade.ask_id_str = Some(open.order_id.clone());
        trade.ask_client_id = 0;
        trade.ask_client_id_str = Some("0".to_string());
        trade.size = open.initial_base_amount;
        trade.usd_amount = trade.size * trade.price;
        let mut terminal = open.clone();
        terminal.status = LighterOrderStatus::Filled;
        terminal.filled_base_amount = trade.size;
        terminal.filled_quote_amount = trade.usd_amount;
        terminal.remaining_base_amount = Decimal::ZERO;
        terminal.updated_at = trade.timestamp;

        (open, terminal, trade)
    }

    pub(super) async fn serve_order_history(
        client: &mut LighterExecutionClient,
        order: LighterOrder,
        trades: Vec<LighterTrade>,
    ) -> tokio::task::JoinHandle<()> {
        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let order = order.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":[order]})) }
                }),
            )
            .route(
                "/api/v1/trades",
                get(move || {
                    let trades = trades.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"trades":trades})) }
                }),
            );

        serve_child_reports(client, app).await
    }

    pub(super) fn test_margin_account() -> MarginAccount {
        MarginAccount::new(
            AccountState::new(
                account_id(),
                AccountType::Margin,
                vec![AccountBalance::new(
                    Money::from("10000.00000000 USDC"),
                    Money::from("0.00000000 USDC"),
                    Money::from("10000.00000000 USDC"),
                )],
                Vec::new(),
                true,
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                Some(Currency::from("USDC")),
            ),
            true,
        )
    }

    #[derive(Clone, Copy)]
    pub(super) enum ChildFillEvidence {
        Lookup,
        Buffered,
        BufferedTrade,
        Bulk,
        BulkDuringModify,
        ModifyFrames,
        Retry,
        Working,
        StaleCancel,
        MalformedThenStale,
        DirectQuery,
        TargetedReport,
        TargetedReportTask,
        Restored,
    }

    impl ChildFillEvidence {
        pub(super) fn is_targeted_query(self) -> bool {
            matches!(
                self,
                Self::DirectQuery | Self::TargetedReport | Self::TargetedReportTask
            )
        }
    }

    pub(super) fn later_order(instrument_id: InstrumentId, cloid: ClientOrderId) -> OrderAny {
        OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1336"))
            .price(Price::from("2352.73"))
            .build()
    }

    pub(super) fn child_modify_command(
        rig: &DispatcherRig,
        venue: Option<VenueOrderId>,
    ) -> ModifyOrder {
        ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            rig.instrument_id,
            rig.cloid,
            venue,
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )
    }

    pub(super) fn child_report_replay(
        restored: bool,
    ) -> (
        LighterExecutionClient,
        DispatcherRig,
        LighterOrder,
        Rc<RefCell<Cache>>,
    ) {
        let (mut rig, cache, mut engine, frame) = reduce_order_replay();
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);
        let cached = cache_replay_child(&cache, rig.cloid);
        let mut client = create_execution_client_with_cache(cache.clone());
        client.registry = rig.registry.clone();
        client.emitter = rig.emitter.clone();
        client.dispatch.note_active_market(frame.market_index);

        if restored {
            client
                .dispatch
                .restore_reconciled_order(
                    &cached,
                    frame.client_order_index,
                    VenueOrderId::new(&frame.order_id),
                    false,
                )
                .unwrap();
        } else {
            client.dispatch.seed_order_restoration(cached);
        }

        (client, rig, frame, cache)
    }

    pub(super) fn cache_replay_child(cache: &Rc<RefCell<Cache>>, cloid: ClientOrderId) -> OrderAny {
        let mut history = cache
            .borrow()
            .order(&cloid)
            .unwrap()
            .events()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();

        let OrderEventAny::Initialized(init) = &mut history[0] else {
            panic!("expected initialization");
        };

        init.parent_order_id = Some(ClientOrderId::new("OFFLINE-PARENT"));
        let cached = OrderAny::from_events(history).unwrap();
        cache
            .borrow_mut()
            .add_order(cached.clone(), None, Some(client_id()), true)
            .unwrap();
        cached
    }

    pub(super) async fn serve_child_order(
        client: &mut LighterExecutionClient,
        frame: LighterOrder,
    ) -> tokio::task::JoinHandle<()> {
        let app = Router::new().route(
            "/api/v1/accountOrders",
            get(move || {
                let frame = frame.clone();
                async move { axum::Json(serde_json::json!({"code":200,"orders":[frame]})) }
            }),
        );

        serve_child_reports(client, app).await
    }

    pub(super) async fn serve_child_reports(
        client: &mut LighterExecutionClient,
        app: Router,
    ) -> tokio::task::JoinHandle<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            30,
            None,
        )
        .unwrap();

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        })
    }

    pub(super) async fn assert_acked_child_cancel_deferred(
        client: &LighterExecutionClient,
        rig: &DispatcherRig,
        venue: VenueOrderId,
    ) {
        enqueue_cancel(client, rig.instrument_id, rig.cloid, venue, 12);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        assert!(
            !recover_acked_action_report(&pending, &acked_probe_context(client))
                .await
                .unwrap()
        );
        assert_eq!(
            client.dispatch.pending_cancel_nonce(&rig.cloid),
            Some((0, 12))
        );
        assert_eq!(
            client.dispatch.pending_order_action(&rig.cloid),
            Some(PendingOrderAction::Cancel)
        );
    }

    pub(super) fn child_recovery_routes(
        frame: LighterOrder,
        trade: LighterTrade,
        fill_evidence: ChildFillEvidence,
        hits: Arc<AtomicUsize>,
    ) -> Router {
        let zero = child_recovery_zero_fill_row(frame.clone());

        let (targeted_first, targeted_later, frame) = match fill_evidence {
            ChildFillEvidence::Bulk | ChildFillEvidence::BulkDuringModify => {
                (Some(zero.clone()), Some(zero), frame)
            }
            ChildFillEvidence::ModifyFrames | ChildFillEvidence::Restored => (None, None, zero),
            ChildFillEvidence::Retry => (Some(frame), Some(zero.clone()), zero),
            ChildFillEvidence::StaleCancel => (Some(zero), Some(frame.clone()), frame),
            ChildFillEvidence::MalformedThenStale => {
                let mut stale = zero;
                stale.status = LighterOrderStatus::Canceled;
                stale.time_in_force = LighterOrderTimeInForce::GoodTillTime;
                (Some(frame), Some(stale.clone()), stale)
            }
            ChildFillEvidence::Working => {
                let mut working = frame;
                working.status = LighterOrderStatus::Open;
                (Some(working), Some(zero.clone()), zero)
            }
            evidence if evidence.is_targeted_query() => {
                let mut filled = frame;
                filled.status = LighterOrderStatus::Filled;
                filled.filled_base_amount = filled.initial_base_amount;
                filled.filled_quote_amount = filled.filled_base_amount * filled.price;
                (Some(filled), Some(zero.clone()), zero)
            }
            _ => (None, None, frame),
        };

        let fail_first_sweep = matches!(fill_evidence, ChildFillEvidence::Retry);
        let trades_unavailable = fill_evidence.is_targeted_query() || trade.size.is_zero();

        let lookups = Arc::new(AtomicUsize::new(0));
        Router::new()
            .route(
                "/api/v1/accountOrders",
                get(move || {
                    let lookup = lookups.fetch_add(1, Ordering::Relaxed);
                    let row = if lookup == 0 {
                        &targeted_first
                    } else {
                        &targeted_later
                    };

                    let orders = row.clone().into_iter().collect::<Vec<_>>();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":orders})) }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let frame = frame.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":[frame]})) }
                }),
            )
            .route(
                "/api/v1/trades",
                get(move |Query(query): Query<AHashMap<String, String>>| {
                    let trade = trade.clone();
                    let hits = hits.clone();

                    async move {
                        let trades = if query.contains_key("order_index") {
                            let attempt = hits.fetch_add(1, Ordering::Relaxed);
                            if trades_unavailable || (fail_first_sweep && attempt == 0) {
                                return axum::Json(serde_json::json!({
                                    "code": 21100,
                                    "message": "account not found",
                                }));
                            }

                            vec![trade]
                        } else {
                            Vec::new()
                        };

                        axum::Json(serde_json::json!({"code":200,"trades":trades}))
                    }
                }),
            )
    }

    pub(super) fn child_recovery_zero_fill_row(mut order: LighterOrder) -> LighterOrder {
        order.filled_base_amount = Decimal::ZERO;
        order.filled_quote_amount = Decimal::ZERO;
        order
    }

    pub(super) fn child_status_command(
        rig: &DispatcherRig,
        venue: VenueOrderId,
    ) -> GenerateOrderStatusReport {
        GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from(4),
            Some(rig.instrument_id),
            Some(rig.cloid),
            Some(venue),
            None,
            None,
        )
    }

    pub(super) fn create_execution_client_with_cache(
        cache: Rc<RefCell<Cache>>,
    ) -> LighterExecutionClient {
        let core = ExecutionClientCore::new(
            trader_id(),
            client_id(),
            test_config().resolved_venue(),
            OmsType::Netting,
            account_id(),
            AccountType::Margin,
            None,
            cache,
        );

        LighterExecutionClient::new(core, test_config()).unwrap()
    }

    pub(super) fn binary_option_fixture_instrument(
        status: LighterMarketStatus,
        is_frozen: bool,
        start_ms: i64,
        end_ms: i64,
        order_quote_limit: &str,
        taker_delay_ms: Option<u64>,
        ts_init: UnixNanos,
    ) -> (InstrumentAny, BinaryOptionBookLifecycle) {
        let mut page: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/http_binary_option_events.json"
        ))
        .unwrap();
        let event = &mut page["events"][1];
        if let Some(delay_ms) = taker_delay_ms {
            event["metadata"]["DelayMsOptions"] =
                serde_json::json!({"normal": 140, "active_case": delay_ms});
            event["metadata"]["ActiveDelay"] = serde_json::json!("active_case");
        }

        let book = &mut event["order_books"][0];
        book["status"] = serde_json::json!(status.as_ref());
        book["is_frozen"] = serde_json::json!(is_frozen);
        book["start_timestamp"] = serde_json::json!(start_ms);
        book["end_timestamp"] = serde_json::json!(end_ms);
        book["order_quote_limit"] = serde_json::json!(order_quote_limit);
        book["min_base_amount"] = serde_json::json!("5.0000");
        book["min_quote_amount"] = serde_json::json!("1.000000");
        book["stats"]["status"] = serde_json::json!(status.as_ref());

        let events: LighterEvents = serde_json::from_value(page).unwrap();
        let registry = MarketRegistry::new();
        let mut parsed = parse_binary_option_events_with_lifecycle(
            &registry,
            &events.events[1..2],
            None,
            ts_init,
        )
        .unwrap();
        parsed.remove(0)
    }

    pub(super) fn binary_option_test_client(
        status: LighterMarketStatus,
        is_frozen: bool,
        start_ms: i64,
        end_ms: i64,
        now_ms: u64,
        order_quote_limit: &str,
        taker_delay_ms: Option<u64>,
    ) -> (
        LighterExecutionClient,
        InstrumentAny,
        Rc<RefCell<Cache>>,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let (instrument, lifecycle) = binary_option_fixture_instrument(
            status,
            is_frozen,
            start_ms,
            end_ms,
            order_quote_limit,
            taker_delay_ms,
            UnixNanos::from_millis(now_ms),
        );
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();

        let mut client = create_execution_client_with_cache(cache.clone());
        client.config.binary_options = Some(LighterBinaryOptionsConfig::default());
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            UnixNanos::from_millis(now_ms),
        )));
        client.registry.insert(
            lifecycle.market_id,
            instrument.raw_symbol().as_str(),
            LighterProductType::BinaryOptions,
        );
        client.binary_option_state.record_lifecycle(
            &instrument,
            lifecycle,
            instrument.ts_init(),
            0,
        );
        cache_instruments_for_reports(std::slice::from_ref(&instrument));
        client
            .ws_client
            .cache_instrument(lifecycle.market_id, instrument.clone());
        client.dispatch.nonce_manager.refresh(
            TEST_ACCOUNT_INDEX_I64,
            TEST_API_KEY_INDEX,
            TEST_NEXT_NONCE,
        );
        client
            .nonce_ready_connection_epoch
            .store(client.ws_client.connection_epoch(), Ordering::Release);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
        client.emitter.set_sender(tx);
        seed_usdc_account_state(&client.dispatch, "10000.000000");

        (client, instrument, cache, rx)
    }

    pub(super) fn seed_usdc_account_state(dispatch: &WsDispatchState, free_usdc: &str) {
        let usdc = Currency::USDC();
        let total = Money::from(format!("{free_usdc} USDC"));
        let balance = AccountBalance::new(total, Money::zero(usdc), total);
        dispatch.cache_account_state(AccountState::new(
            AccountId::from("LIGHTER-001"),
            AccountType::Margin,
            vec![balance],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ));
    }
}
