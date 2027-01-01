// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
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

//! WebSocket client for the Derive JSON-RPC stream.
//!
//! [`DeriveWebSocketClient`] orchestrates connection lifecycle, session
//! authentication, reconnection recovery, public market-data subscriptions,
//! and authenticated execution RPCs. The actual I/O runs in
//! `super::handler::FeedHandler`; the client communicates with it through an
//! unbounded command channel and consumes [`DeriveWsMessage`] events.

use std::{
    fmt::Debug,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use alloy::signers::local::PrivateKeySigner;
use arc_swap::ArcSwap;
use nautilus_common::live::dst::time;
use nautilus_core::{
    UUID4, UnixNanos,
    string::secret::{REDACTED, SecretString},
    time::get_atomic_clock_realtime,
};
use nautilus_live::{
    SocketControl,
    book::snapshot::SnapshotGate,
    task::{SharedTaskSlot, TaskJoinOutcome, TaskSlot, finish_task},
};
use nautilus_network::{
    ConnectionUrl, SocketState, SocketStateSink,
    backoff::ExponentialBackoff,
    http::{Url, create_standard_nautilus_headers},
    mode::{ConnectionMode, ReconnectRequestOutcome},
    ratelimiter::clock::MonotonicClock,
    websocket::{
        AuthTracker, SubscriptionState, TransportBackend, WebSocketClient, WebSocketConfig,
        WebSocketReconnectHandle, channel_epoch_message_handler,
    },
};
use parking_lot::{Mutex, MutexGuard};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;
use zeroize::Zeroizing;

use super::{
    error::{DeriveWsError, RequestResult, Result},
    handler::{DeriveWsMessage, FeedHandler, HandlerCommand, PendingResponse},
    messages::{
        DeriveWsChannel, WsLoginParams, WsLoginResult, WsSetCancelOnDisconnectParams,
        WsSetCancelOnDisconnectResult, WsSubscribeParams, WsSubscribeResult, WsUnsubscribeParams,
        WsUnsubscribeResult, methods,
    },
};
use crate::{
    book::{recovery::BookRecovery, sync::BookSyncTracker},
    common::{
        consts::{
            RECONNECT_BACKOFF_FACTOR, RECONNECT_BASE_BACKOFF, RECONNECT_JITTER_MS,
            RECONNECT_MAX_BACKOFF, RECONNECT_TIMEOUT, WS_HEARTBEAT_SECS, WS_HEARTBEAT_TIMEOUT,
            WS_REQUEST_TIMEOUT,
        },
        enums::DeriveEnvironment,
        parse::salvage_rows,
        rate_limit::{DeriveRateLimiter, RateClass, RateReservation, rate_class_for_method},
        retry::should_retry_ws_error,
        urls,
    },
    http::{
        models::{
            DeriveCancelByInstrumentResult, DeriveCancelByLabelResult, DeriveEmptyResult,
            DeriveOpenOrdersResult, DeriveOrder, DeriveOrderResult, DeriveReplaceOutcome,
            DeriveReplaceResult, DeriveTrade,
        },
        query::{
            DeriveCancelAllParams, DeriveCancelByInstrumentParams, DeriveCancelByLabelParams,
            DeriveCancelParams, DeriveCancelTriggerOrderParams, DeriveGetTriggerOrdersParams,
            DeriveOrderParams, DeriveReplaceParams, DeriveTriggerOrderParams,
        },
    },
    signing::auth::build_ws_login,
};

/// Credentials for `public/login`. The session-key signer never escapes the
/// client; only the wallet address is exposed via [`Debug`].
#[derive(Clone)]
pub struct DeriveWsCredentials {
    /// Owner's EOA or multisig address (`0x`-prefixed, 42 chars).
    pub wallet_address: String,
    /// secp256k1 session-key signer.
    pub signer: PrivateKeySigner,
}

impl DeriveWsCredentials {
    /// Constructs credentials by parsing `session_key_hex` into a signer.
    ///
    /// # Errors
    ///
    /// Returns an error if the session-key hex cannot be parsed.
    pub fn new(wallet_address: impl Into<String>, session_key_hex: &str) -> Result<Self> {
        let signer: PrivateKeySigner = session_key_hex
            .parse()
            .map_err(|e| DeriveWsError::transport(format!("invalid session key: {e}")))?;
        Ok(Self {
            wallet_address: wallet_address.into(),
            signer,
        })
    }
}

impl Debug for DeriveWsCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(DeriveWsCredentials))
            .field("wallet_address", &self.wallet_address)
            .field("signer", &REDACTED)
            .finish()
    }
}

// Wallet limiter shared with the command handles so each frame is
// paced in the caller's task before it is enqueued for the feed handler.
type WsRateLimiter = DeriveRateLimiter;

const MAX_SESSION_RECOVERY_ATTEMPTS: u32 = 3;
pub(super) const SUBSCRIPTION_ACCEPTED_STATUSES: &[&str] = &["ok", "already subscribed"];
pub(super) const UNAUTHENTICATED_CONNECTION_EPOCH: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReconnectWindow {
    pub(crate) epoch: u64,
    pub(crate) start: UnixNanos,
}

#[derive(Debug, Default)]
struct ReconnectCoverage {
    session_epoch: Option<u64>,
    session_start: Option<UnixNanos>,
    pending: Option<ReconnectWindow>,
}

impl ReconnectCoverage {
    fn record_session(&mut self, epoch: u64, started: UnixNanos) {
        if self.session_epoch.is_some_and(|current| epoch <= current) {
            return;
        }

        self.pending = self
            .pending
            .map(|window| window.start)
            .or(self.session_start)
            .map(|start| ReconnectWindow { epoch, start });
        self.session_epoch = Some(epoch);
        self.session_start = Some(started);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ReconnectSocket {
    mode: Arc<AtomicU8>,
    epoch: Arc<AtomicU64>,
    authenticated_epoch: Arc<AtomicU64>,
    coverage: Arc<Mutex<ReconnectCoverage>>,
}

impl ReconnectSocket {
    pub(crate) fn active_epoch(&self) -> Option<u64> {
        let epoch = self.epoch.load(Ordering::Acquire);
        self.is_active(epoch).then_some(epoch)
    }

    pub(crate) fn pending(&self) -> Option<ReconnectWindow> {
        self.coverage.lock().pending
    }

    pub(crate) fn is_active(&self, epoch: u64) -> bool {
        session_connection_is_active(&self.mode, &self.epoch, epoch)
            && self.authenticated_epoch.load(Ordering::Acquire) == epoch
    }

    pub(crate) fn commit_recovery<R>(&self, epoch: u64, commit: impl FnOnce() -> R) -> Option<R> {
        let _coverage = self.coverage.lock();
        self.is_active(epoch).then(commit)
    }

    pub(crate) fn publish(
        &self,
        window: ReconnectWindow,
        complete: bool,
        send: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        let Some(mut coverage) = self.lock_current(window) else {
            return Ok(false);
        };

        // A disconnect after this check still records a gap at the next recovery
        send()?;

        if complete {
            coverage.pending = None;
        }

        Ok(true)
    }

    fn lock_current(&self, window: ReconnectWindow) -> Option<MutexGuard<'_, ReconnectCoverage>> {
        let coverage = self.coverage.lock();
        (coverage.pending == Some(window) && self.is_active(window.epoch)).then_some(coverage)
    }
}

/// WebSocket client for the Derive JSON-RPC stream.
///
/// Construct with [`Self::new`] (public-only) or [`Self::with_credentials`]
/// when private channels and signed actions are needed. Call [`Self::connect`]
/// before any subscribe call; [`Self::disconnect`] tears the connection down.
#[derive(Debug)]
pub struct DeriveWebSocketClient {
    url: ConnectionUrl,
    transport_backend: TransportBackend,
    proxy_url: Option<SecretString>,
    connection_mode: Arc<ArcSwap<AtomicU8>>,
    connection_epoch: Arc<ArcSwap<AtomicU64>>,
    signal: Arc<AtomicBool>,
    auth_tracker: AuthTracker,
    authenticated_epoch: Arc<AtomicU64>,
    credentials: Option<DeriveWsCredentials>,
    next_id: Arc<AtomicU64>,
    cmd_tx: Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>>,
    out_rx: Option<tokio::sync::mpsc::UnboundedReceiver<DeriveWsMessage>>,
    subscriptions: Arc<SubscriptionState>,
    subscription_lock: Arc<tokio::sync::Mutex<()>>,
    book_sync: Option<(BookSyncTracker, Duration)>,
    task_handle: TaskSlot<()>,
    send_task: Arc<SharedTaskSlot<()>>,
    recovery_task: Arc<SharedTaskSlot<()>>,
    shutdown_errors: Vec<String>,
    connect_timeout: Duration,
    request_timeout: Duration,
    conn_id: Arc<ArcSwap<String>>,
    rate_limiter: Arc<WsRateLimiter>,
    socket_control: Option<SocketControl>,
    reconnect_coverage: Option<Arc<Mutex<ReconnectCoverage>>>,
}

/// Cloneable command handle for Derive public market data subscriptions.
#[derive(Clone, Debug)]
pub struct DeriveWebSocketSubscriptionHandle {
    cmd_tx: Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>>,
    subscriptions: Arc<SubscriptionState>,
    subscription_lock: Arc<tokio::sync::Mutex<()>>,
    book_sync: Option<(BookSyncTracker, Duration)>,
    connection_epoch: Arc<ArcSwap<AtomicU64>>,
    request_timeout: Duration,
    rate_limiter: Arc<WsRateLimiter>,
}

/// Cloneable handle for issuing signed `private/*` trading requests over the
/// WebSocket transport.
///
/// Carries the same `cmd_tx` the owning [`DeriveWebSocketClient`] swaps on
/// connect/reconnect, so a handle obtained at construction stays valid for the
/// client's lifetime. The handle is transport-only: it sends the pre-signed
/// body and surfaces the venue's JSON-RPC outcome. Session authorization is the
/// client's responsibility (via `public/login`).
#[derive(Clone, Debug)]
pub struct DeriveWsExecutionHandle {
    cmd_tx: Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>>,
    auth_tracker: AuthTracker,
    request_timeout: Duration,
    conn_id: Arc<ArcSwap<String>>,
    rate_limiter: Arc<WsRateLimiter>,
}

#[derive(Debug)]
pub(crate) struct MatchingRateLimitReservation {
    method: &'static str,
    quota: RateReservation<MonotonicClock>,
}

impl DeriveWebSocketClient {
    /// Builds a public-only client. URL falls back to the environment default
    /// when `url` is `None`.
    #[must_use]
    pub fn new(
        url: Option<String>,
        environment: DeriveEnvironment,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> Self {
        let url = url.unwrap_or_else(|| urls::ws_url(environment).to_string());
        Self::build(url, transport_backend, proxy_url, None, None, None)
    }

    /// Builds a client that will issue `public/login` on connect and replay
    /// it after each reconnect.
    ///
    /// `max_matching_requests_per_second` sets the shared wallet matching
    /// allowance. `max_per_instrument_matching_requests_per_second` sets the
    /// independent token refill rate for perpetuals, spot, and options.
    /// Unset values preserve existing shared settings or use reference defaults.
    /// Clients for the same wallet on the same API host share the first explicit
    /// settings.
    /// See [`crate::common::rate_limit`].
    #[must_use]
    pub fn with_credentials(
        url: Option<String>,
        environment: DeriveEnvironment,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
        credentials: DeriveWsCredentials,
        max_matching_requests_per_second: Option<u32>,
        max_per_instrument_matching_requests_per_second: Option<u32>,
    ) -> Self {
        let url = url.unwrap_or_else(|| urls::ws_url(environment).to_string());
        Self::build(
            url,
            transport_backend,
            proxy_url,
            Some(credentials),
            max_matching_requests_per_second,
            max_per_instrument_matching_requests_per_second,
        )
    }

    fn build(
        url: String,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
        credentials: Option<DeriveWsCredentials>,
        matching_tps: Option<u32>,
        instrument_tps: Option<u32>,
    ) -> Self {
        let connection_mode = Arc::new(ArcSwap::new(Arc::new(AtomicU8::new(
            ConnectionMode::Closed as u8,
        ))));

        let connection_epoch = Arc::new(ArcSwap::new(Arc::new(AtomicU64::new(0))));

        // Placeholder channel; replaced by connect() before commands are issued.
        let (placeholder_tx, _) = tokio::sync::mpsc::unbounded_channel();

        let rate_limiter = Arc::new(DeriveRateLimiter::shared(
            &url,
            credentials
                .as_ref()
                .map(|credentials| credentials.wallet_address.as_str()),
            matching_tps,
            instrument_tps,
        ));

        Self {
            url: url.into(),
            transport_backend,
            proxy_url: proxy_url.map(SecretString::from),
            connection_mode,
            connection_epoch,
            signal: Arc::new(AtomicBool::new(false)),
            auth_tracker: AuthTracker::new(),
            authenticated_epoch: Arc::new(AtomicU64::new(UNAUTHENTICATED_CONNECTION_EPOCH)),
            credentials,
            next_id: Arc::new(AtomicU64::new(1)),
            cmd_tx: Arc::new(tokio::sync::RwLock::new(placeholder_tx)),
            out_rx: None,
            subscriptions: Arc::new(SubscriptionState::new('.')),
            subscription_lock: Arc::new(tokio::sync::Mutex::new(())),
            book_sync: None,
            task_handle: TaskSlot::new(),
            send_task: Arc::new(SharedTaskSlot::new()),
            recovery_task: Arc::new(SharedTaskSlot::new()),
            shutdown_errors: Vec::new(),
            connect_timeout: RECONNECT_TIMEOUT,
            request_timeout: WS_REQUEST_TIMEOUT,
            conn_id: Arc::new(ArcSwap::from_pointee(UUID4::new().to_string())),
            rate_limiter,
            socket_control: None,
            reconnect_coverage: None,
        }
    }

    #[must_use]
    pub(crate) fn with_book_sync(mut self, tracker: BookSyncTracker, timeout: Duration) -> Self {
        self.book_sync = Some((tracker, timeout));
        self
    }

    /// Configures socket state reporting and reconnect control.
    #[must_use]
    pub fn with_socket_control(mut self, control: SocketControl) -> Self {
        self.socket_control = Some(control);
        self
    }

    #[must_use]
    pub(crate) fn with_execution_recovery(mut self) -> Self {
        self.reconnect_coverage = Some(Arc::new(Mutex::new(ReconnectCoverage::default())));
        self
    }

    pub(crate) fn reconnect_socket(&self) -> Option<ReconnectSocket> {
        Some(ReconnectSocket {
            mode: self.connection_mode.load_full(),
            epoch: self.connection_epoch.load_full(),
            authenticated_epoch: Arc::clone(&self.authenticated_epoch),
            coverage: self.reconnect_coverage.clone()?,
        })
    }

    /// Returns the configured WebSocket URL.
    #[must_use]
    pub fn url(&self) -> &str {
        self.url.expose()
    }

    /// Sets the per-operation WebSocket timeout (login, subscribe, reads, writes).
    ///
    /// Must be called before `connect()`. Defaults to `WS_REQUEST_TIMEOUT`.
    pub fn set_request_timeout(&mut self, timeout: Duration) {
        self.request_timeout = timeout;
    }

    pub(crate) fn set_connect_timeout(&mut self, timeout: Duration) {
        self.connect_timeout = timeout;
    }

    /// Returns `true` when credentials are configured and the venue has
    /// confirmed the latest `public/login`. Cleared on reconnect.
    #[must_use]
    pub fn is_authenticated(&self) -> bool {
        self.auth_tracker.is_authenticated()
            && self.is_active()
            && self.authenticated_epoch.load(Ordering::Acquire)
                == self.connection_epoch.load().load(Ordering::Acquire)
    }

    /// Returns `true` while the underlying transport is in the active state.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.connection_mode.load().load(Ordering::Relaxed) == ConnectionMode::Active as u8
    }

    /// Establishes the WebSocket connection and spawns the I/O handler task.
    ///
    /// When credentials are configured, issues `public/login` and awaits the
    /// venue's acknowledgement before returning.
    ///
    /// # Errors
    ///
    /// Returns an error if the WebSocket handshake or login flow fails.
    pub async fn connect(&mut self) -> Result<()> {
        // Fast path requires authenticated session when creds are configured;
        // otherwise fall through and rebuild so `Ok` always implies authenticated.
        let auth_ok = self.credentials.is_none() || self.is_authenticated();
        if self.is_active() && auth_ok && self.task_handle.is_some() {
            log::warn!("Derive WebSocket already connected");
            return Ok(());
        }

        // Tear down stale state so we don't orphan the old handler task on rebuild.
        if self.task_handle.is_some()
            || !self.send_task.is_empty()
            || !self.recovery_task.is_empty()
        {
            log::debug!("Tearing down stale Derive WebSocket state before connect");
            self.teardown().await?;
        }

        self.signal.store(false, Ordering::Release);
        let setup_guard = DeriveWebSocketSetupGuard::new(self.shutdown_handle());

        self.authenticated_epoch
            .store(UNAUTHENTICATED_CONNECTION_EPOCH, Ordering::Release);

        let (epoch_handler, raw_rx) = channel_epoch_message_handler();
        let cfg = self.build_websocket_config()?;

        // Rate limiting runs caller-side via `self.rate_limiter` before frames
        // are enqueued, so the network client's own limiter is left unconfigured
        // and never sleeps inside the single feed-handler task.
        let client = WebSocketClient::epoch_builder()
            .config(cfg)
            .epoch_handler(epoch_handler)
            .maybe_state_sink(self.transport_state_sink())
            .connect()
            .await
            .map_err(|e| DeriveWsError::transport(e.to_string()))?;

        let transport_started = self.reconnect_coverage.as_ref().map(|coverage| {
            coverage.lock().session_epoch = None;
            get_atomic_clock_realtime().get_time_ns()
        });

        // Register the tracker so the network controller clears
        // `is_authenticated()` on dead-socket detection, not just on the
        // later RECONNECTED sentinel.
        client.set_auth_tracker(self.auth_tracker.clone(), false);

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel::<DeriveWsMessage>();

        self.out_rx = Some(out_rx);
        self.conn_id.store(Arc::new(UUID4::new().to_string()));

        let connection_mode = client.connection_mode_atomic();
        let connection_epoch = client.connection_epoch_atomic();
        let reconnect_handle = client.reconnect_handle();
        if let Err(e) = cmd_tx.send(HandlerCommand::SetClient(client)) {
            return Err(DeriveWsError::transport(format!(
                "failed to send SetClient command: {e}",
            )));
        }

        {
            let mut command_sender = self.cmd_tx.write().await;
            *command_sender = cmd_tx.clone();
            self.connection_epoch.store(Arc::clone(&connection_epoch));
            self.connection_mode.store(Arc::clone(&connection_mode));
        }

        log::debug!("Derive WebSocket connected: {}", self.url.origin());

        let recovery = SessionRecovery {
            subscription: self.subscription_handle(),
            cmd_tx: cmd_tx.clone(),
            auth_tracker: self.auth_tracker.clone(),
            authenticated_epoch: Arc::clone(&self.authenticated_epoch),
            connection_mode: Arc::clone(&connection_mode),
            connection_epoch: Arc::clone(&connection_epoch),
            credentials: self.credentials.clone(),
            signal: Arc::clone(&self.signal),
            reconnect_coverage: self.reconnect_coverage.clone(),
            reconnect_handle: self
                .reconnect_coverage
                .as_ref()
                .map(|_| reconnect_handle.clone()),
        };

        let handler = FeedHandler::new(
            Arc::clone(&self.signal),
            cmd_rx,
            raw_rx,
            Arc::clone(&self.next_id),
            self.auth_tracker.clone(),
            Arc::clone(&self.authenticated_epoch),
            Arc::clone(&self.send_task),
        )
        .with_book_sync(self.book_sync.clone());

        if let Err(e) = self.task_handle.spawn(run_session_handler(
            handler,
            recovery,
            out_tx,
            Arc::clone(&self.recovery_task),
            Arc::clone(&self.conn_id),
        )) {
            let shutdown_result = self.teardown().await;
            return Err(DeriveWsError::transport(match shutdown_result {
                Ok(()) => format!("failed to start WebSocket handler task: {e}"),
                Err(shutdown_error) => format!(
                    "failed to start WebSocket handler task: {e}; startup rollback failed: \
                     {shutdown_error}"
                ),
            }));
        }

        if let Some(control) = &self.socket_control {
            control.register(move || reconnect_handle.request_reconnect());
        }

        if let Some(creds) = self.credentials.clone() {
            let epoch = match self
                .authenticate_session(&cmd_tx, &connection_mode, &connection_epoch, &creds)
                .await
            {
                Ok(epoch) => epoch,
                Err(e) => {
                    // A retry must rebuild the unauthenticated transport
                    log::warn!(
                        "Derive WebSocket login failed; tearing down transport: {}",
                        e.redacted_message()
                    );
                    self.teardown().await?;
                    return Err(e);
                }
            };

            if let (Some(coverage), Some(started)) = (&self.reconnect_coverage, transport_started) {
                coverage.lock().record_session(epoch, started);
            }
        }

        setup_guard.disarm();
        Ok(())
    }

    fn build_websocket_config(&self) -> Result<WebSocketConfig> {
        let headers = create_standard_nautilus_headers();
        let url = Url::parse(self.url.expose())
            .map_err(|_| DeriveWsError::transport("invalid Derive WebSocket URL"))?;

        Ok(WebSocketConfig {
            url: url.into(),
            headers,
            heartbeat_interval_secs: Some(WS_HEARTBEAT_SECS),
            heartbeat_payload: None,
            connect_timeout_ms: Some(self.connect_timeout.as_millis() as u64),
            reconnect_delay_initial_ms: Some(RECONNECT_BASE_BACKOFF.as_millis() as u64),
            reconnect_delay_max_ms: Some(RECONNECT_MAX_BACKOFF.as_millis() as u64),
            reconnect_backoff_factor: Some(RECONNECT_BACKOFF_FACTOR),
            reconnect_jitter_ms: Some(RECONNECT_JITTER_MS),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: Some(WS_HEARTBEAT_TIMEOUT.as_secs()),
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: self.transport_backend,
            proxy_url: self
                .proxy_url
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        })
    }

    async fn authenticate_session(
        &self,
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        connection_mode: &AtomicU8,
        connection_epoch: &AtomicU64,
        creds: &DeriveWsCredentials,
    ) -> Result<u64> {
        let _receiver = self.auth_tracker.begin();
        let expected_epoch = connection_epoch.load(Ordering::Acquire);

        match send_login_request(
            &self.rate_limiter,
            cmd_tx,
            creds,
            self.request_timeout,
            expected_epoch,
        )
        .await
        {
            Ok(())
                if complete_session_authentication(
                    &self.auth_tracker,
                    &self.authenticated_epoch,
                    connection_mode,
                    connection_epoch,
                    expected_epoch,
                ) =>
            {
                log::debug!("Derive WebSocket authenticated");
                Ok(expected_epoch)
            }
            Ok(()) => {
                let e = DeriveWsError::transport(
                    "connection changed while completing WebSocket authentication",
                );
                self.authenticated_epoch
                    .store(UNAUTHENTICATED_CONNECTION_EPOCH, Ordering::Release);
                self.auth_tracker.fail(e.to_string());
                Err(e)
            }
            Err(e) => {
                self.authenticated_epoch
                    .store(UNAUTHENTICATED_CONNECTION_EPOCH, Ordering::Release);
                self.auth_tracker.fail(e.to_string());
                Err(e)
            }
        }
    }

    fn transport_state_sink(&self) -> Option<SocketStateSink> {
        let Some(coverage) = self.reconnect_coverage.clone() else {
            return self.socket_control.as_ref().map(SocketControl::sink);
        };

        let authenticated_epoch = Arc::clone(&self.authenticated_epoch);

        let invalidate = move |state| {
            if state == SocketState::Disconnected {
                // Publish transport loss after any recovery commit already holding the window
                let _coverage = coverage.lock();
                authenticated_epoch.store(UNAUTHENTICATED_CONNECTION_EPOCH, Ordering::Release);
            }
        };

        Some(if let Some(control) = &self.socket_control {
            control.sink_with(invalidate)
        } else {
            SocketStateSink::new(invalidate)
        })
    }

    pub(crate) fn begin_shutdown(&self) {
        self.shutdown_handle().begin_shutdown();
    }

    pub(crate) fn shutdown_handle(&self) -> DeriveWebSocketShutdownHandle {
        DeriveWebSocketShutdownHandle {
            signal: Arc::clone(&self.signal),
            recovery_task: Arc::clone(&self.recovery_task),
        }
    }

    /// Signals the handler to disconnect, aborts the spawn task, and resets
    /// the client's transport-related state. Shared by [`Self::disconnect`]
    /// and the login-failure branch of [`Self::connect`].
    async fn teardown(&mut self) -> Result<()> {
        self.begin_shutdown();

        if let Err(e) = self.cmd_tx.read().await.send(HandlerCommand::Disconnect) {
            log::debug!(
                "Failed to enqueue Disconnect command (handler may already be shut down): {e}",
            );
        }

        let handler_outcome = finish_task(
            &mut self.task_handle,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await;
        self.record_task_outcome("WebSocket handler task", handler_outcome);

        if self.task_handle.is_some() {
            return self.finish_shutdown();
        }

        for (label, slot) in [
            ("WebSocket recovery worker", Arc::clone(&self.recovery_task)),
            ("WebSocket send worker", Arc::clone(&self.send_task)),
        ] {
            let outcome = slot
                .finish(Duration::from_secs(1), Duration::from_secs(2))
                .await;
            self.record_task_outcome(label, outcome);

            if !slot.is_empty() {
                return self.finish_shutdown();
            }
        }

        // Subscriptions are also dropped: the venue session ended with the
        // transport, so a fresh connect() must re-issue them.
        let (placeholder_tx, _) = tokio::sync::mpsc::unbounded_channel();
        *self.cmd_tx.write().await = placeholder_tx;
        self.out_rx = None;
        self.connection_mode
            .store(Arc::new(AtomicU8::new(ConnectionMode::Closed as u8)));
        self.connection_epoch.store(Arc::new(AtomicU64::new(0)));
        self.auth_tracker.invalidate();
        self.authenticated_epoch
            .store(UNAUTHENTICATED_CONNECTION_EPOCH, Ordering::Release);
        self.subscriptions.clear();

        if let Some((tracker, _)) = &self.book_sync {
            tracker.clear();
        }

        self.signal.store(false, Ordering::Relaxed);
        self.finish_shutdown()
    }

    fn record_task_outcome(&mut self, label: &str, outcome: Option<TaskJoinOutcome<()>>) {
        match outcome {
            None | Some(TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted) => {}
            Some(TaskJoinOutcome::Failed(error)) => {
                self.shutdown_errors
                    .push(format!("{label} failed: {error}"));
            }
            Some(TaskJoinOutcome::Incomplete) => {
                self.shutdown_errors
                    .push(format!("{label} did not stop after abort"));
            }
        }
    }

    fn finish_shutdown(&mut self) -> Result<()> {
        if let Some(control) = &self.socket_control {
            control.deregister();
        }

        if self.shutdown_errors.is_empty() {
            Ok(())
        } else {
            Err(DeriveWsError::transport(
                std::mem::take(&mut self.shutdown_errors).join("; "),
            ))
        }
    }

    /// Disconnects the WebSocket connection and awaits the handler task.
    ///
    /// # Errors
    ///
    /// Returns an error if teardown observes a handler, recovery, or send worker task failure or
    /// an incomplete stop after abort.
    pub async fn disconnect(&mut self) -> Result<()> {
        log::debug!("Disconnecting Derive WebSocket");
        self.teardown().await
    }

    /// Subscribes to `ticker_slim.{instrument_name}.{interval}`. `interval` is the
    /// millisecond cadence string the venue exposes (e.g. `"100"`, `"1000"`).
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn subscribe_ticker(&self, instrument_name: &str, interval: &str) -> Result<()> {
        self.subscription_handle()
            .subscribe_ticker(instrument_name, interval)
            .await
    }

    /// Unsubscribes from `ticker_slim.{instrument_name}.{interval}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn unsubscribe_ticker(&self, instrument_name: &str, interval: &str) -> Result<()> {
        self.subscription_handle()
            .unsubscribe_ticker(instrument_name, interval)
            .await
    }

    /// Subscribes to `orderbook.{instrument_name}.{group}.{depth}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn subscribe_orderbook(
        &self,
        instrument_name: &str,
        group: &str,
        depth: &str,
    ) -> Result<()> {
        self.subscription_handle()
            .subscribe_orderbook(instrument_name, group, depth)
            .await
    }

    /// Unsubscribes from `orderbook.{instrument_name}.{group}.{depth}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn unsubscribe_orderbook(
        &self,
        instrument_name: &str,
        group: &str,
        depth: &str,
    ) -> Result<()> {
        self.subscription_handle()
            .unsubscribe_orderbook(instrument_name, group, depth)
            .await
    }

    /// Subscribes to `trades.{instrument_type}.{currency}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn subscribe_trades(&self, instrument_type: &str, currency: &str) -> Result<()> {
        self.subscription_handle()
            .subscribe_trades(instrument_type, currency)
            .await
    }

    /// Unsubscribes from `trades.{instrument_type}.{currency}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn unsubscribe_trades(&self, instrument_type: &str, currency: &str) -> Result<()> {
        self.subscription_handle()
            .unsubscribe_trades(instrument_type, currency)
            .await
    }

    /// Subscribes to a list of channel topics in a single `subscribe` frame.
    ///
    /// Used by the execution client to bulk-subscribe to the private
    /// `{subaccount_id}.orders`, `{subaccount_id}.trades`, and
    /// `{subaccount_id}.balances` channels after login.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn subscribe_channels<C>(&self, channels: Vec<C>) -> Result<()>
    where
        C: Into<DeriveWsChannel>,
    {
        self.subscription_handle()
            .subscribe_channels(channels)
            .await
    }

    pub(crate) async fn subscribe_initial_channels(
        &self,
        channels: Vec<DeriveWsChannel>,
    ) -> Result<()> {
        time::timeout(self.request_timeout, self.subscribe_channels(channels))
            .await
            .map_err(|_| DeriveWsError::Timeout {
                method: methods::PUBLIC_SUBSCRIBE.to_string(),
            })?
    }

    pub(crate) async fn wait_for_authenticated_session(&self) -> bool {
        self.auth_tracker
            .wait_for_authenticated(self.request_timeout)
            .await
            && self.is_authenticated()
    }

    /// Unsubscribes from a list of channel topics in a single
    /// `unsubscribe` frame.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn unsubscribe_channels<C>(&self, channels: Vec<C>) -> Result<()>
    where
        C: Into<DeriveWsChannel>,
    {
        self.subscription_handle()
            .unsubscribe_channels(channels)
            .await
    }

    /// Returns the next event emitted by the handler.
    pub async fn next_event(&mut self) -> Option<DeriveWsMessage> {
        if let Some(rx) = self.out_rx.as_mut() {
            rx.recv().await
        } else {
            None
        }
    }

    /// Returns the count of channels the client currently has confirmed
    /// subscriptions for.
    #[must_use]
    pub fn subscription_count(&self) -> usize {
        self.subscriptions.len()
    }

    /// Returns a cloneable handle for issuing subscription commands.
    #[must_use]
    pub fn subscription_handle(&self) -> DeriveWebSocketSubscriptionHandle {
        DeriveWebSocketSubscriptionHandle {
            cmd_tx: Arc::clone(&self.cmd_tx),
            subscriptions: Arc::clone(&self.subscriptions),
            subscription_lock: Arc::clone(&self.subscription_lock),
            book_sync: self.book_sync.clone(),
            connection_epoch: Arc::clone(&self.connection_epoch),
            request_timeout: self.request_timeout,
            rate_limiter: Arc::clone(&self.rate_limiter),
        }
    }

    /// Enables or disables Derive's persisted, wallet-wide cancel-on-disconnect setting.
    ///
    /// Requires `Trade(All)` scope across all subaccounts. The venue only cancels the dropped
    /// connection's `mmp: true` orders and RFQ quotes; trigger and algo orders are excluded.
    /// The stored setting applies to each connection at login and persists until disabled.
    /// This client never toggles it automatically. Before relying on a change, wait for an
    /// acknowledgement and a matching account read, then disconnect and reconnect affected
    /// clients. Do not assume a change affects existing connections.
    /// See <https://docs.derive.xyz/trading/cancel-on-disconnect>.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails.
    /// - The response is rejected or malformed.
    /// - The transport fails or the request times out.
    ///
    /// A timeout, lost response, or malformed response leaves the setting uncertain; coordinate
    /// other clients and reassert the intended value before relying on it. Account reads can
    /// lag an acknowledged WebSocket change.
    pub async fn set_cancel_on_disconnect(&self, enabled: bool) -> Result<()> {
        let creds = self
            .credentials
            .as_ref()
            .ok_or_else(|| DeriveWsError::MissingCredentials {
                operation: methods::PRIVATE_SET_CANCEL_ON_DISCONNECT.to_string(),
            })?;

        self.execution_handle()
            .require_authenticated(methods::PRIVATE_SET_CANCEL_ON_DISCONNECT)
            .await?;

        let params = WsSetCancelOnDisconnectParams {
            wallet: creds.wallet_address.clone(),
            enabled,
        };

        let cmd_tx = self.cmd_tx.read().await.clone();
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        let _: WsSetCancelOnDisconnectResult = rpc
            .send_typed(
                methods::PRIVATE_SET_CANCEL_ON_DISCONNECT,
                &params,
                RequestRateLimit::Await(None),
                None,
            )
            .await?;
        Ok(())
    }

    /// Returns a cloneable handle for issuing signed `private/*` trading
    /// requests.
    ///
    /// The handle shares the client's command channel, so it stays valid across
    /// reconnects (the channel is swapped behind a shared lock). Obtain it once
    /// and clone it into each order-submission task.
    #[must_use]
    pub fn execution_handle(&self) -> DeriveWsExecutionHandle {
        DeriveWsExecutionHandle {
            cmd_tx: Arc::clone(&self.cmd_tx),
            auth_tracker: self.auth_tracker.clone(),
            request_timeout: self.request_timeout,
            conn_id: Arc::clone(&self.conn_id),
            rate_limiter: Arc::clone(&self.rate_limiter),
        }
    }

    /// Takes the event receiver from the client.
    ///
    /// This lets the live data client own the receive loop while subscription
    /// commands continue through [`Self::subscription_handle`].
    pub fn take_event_receiver(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<DeriveWsMessage>> {
        self.out_rx.take()
    }
}

impl Drop for DeriveWebSocketClient {
    fn drop(&mut self) {
        self.begin_shutdown();

        if let Some(handle) = self.task_handle.as_ref() {
            handle.abort();
        }

        if let Some(control) = &self.socket_control {
            control.deregister();
        }
    }
}

struct SessionRecovery {
    subscription: DeriveWebSocketSubscriptionHandle,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
    auth_tracker: AuthTracker,
    authenticated_epoch: Arc<AtomicU64>,
    connection_mode: Arc<AtomicU8>,
    connection_epoch: Arc<AtomicU64>,
    credentials: Option<DeriveWsCredentials>,
    signal: Arc<AtomicBool>,
    reconnect_coverage: Option<Arc<Mutex<ReconnectCoverage>>>,
    reconnect_handle: Option<WebSocketReconnectHandle>,
}

async fn run_session_handler(
    mut handler: FeedHandler,
    recovery: SessionRecovery,
    out_tx: tokio::sync::mpsc::UnboundedSender<DeriveWsMessage>,
    recovery_task: Arc<SharedTaskSlot<()>>,
    conn_id: Arc<ArcSwap<String>>,
) {
    let (recovery_tx, recovery_rx) = tokio::sync::mpsc::unbounded_channel();
    let cmd_tx = recovery.cmd_tx.clone();
    if let Err(e) = recovery_task.spawn(recovery.run(recovery_rx, out_tx.clone())) {
        let _ = out_tx.send(DeriveWsMessage::SessionRecoveryFailed(format!(
            "failed to start recovery worker: {e}"
        )));
        let _ = cmd_tx.send(HandlerCommand::Disconnect);
        return;
    }

    loop {
        match handler.next().await {
            Some((epoch, DeriveWsMessage::Reconnected)) => {
                log::info!("Derive WebSocket re-establishing session after reconnect");
                conn_id.store(Arc::new(UUID4::new().to_string()));

                if recovery_tx.send(epoch).is_err() {
                    log::error!("Derive WebSocket recovery task stopped unexpectedly");
                    let _ = cmd_tx.send(HandlerCommand::Disconnect);
                }
            }
            Some((_, msg)) => {
                if out_tx.send(msg).is_err() {
                    log::debug!("Derive outer receiver dropped, exiting stream loop");
                    break;
                }
            }
            None => {
                log::debug!("Derive handler task ended");
                break;
            }
        }
    }

    recovery_task.abort();
}

impl SessionRecovery {
    async fn run(
        self,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<u64>,
        out_tx: tokio::sync::mpsc::UnboundedSender<DeriveWsMessage>,
    ) {
        if self.signal.load(Ordering::Acquire) {
            return;
        }

        while let Some(requested_epoch) = rx.recv().await {
            let started = get_atomic_clock_realtime().get_time_ns();

            match self.recover_until_current(&mut rx, requested_epoch).await {
                Ok(epoch) => {
                    if let Some(coverage) = &self.reconnect_coverage {
                        let mut coverage = coverage.lock();

                        if !session_connection_is_active(
                            &self.connection_mode,
                            &self.connection_epoch,
                            epoch,
                        ) {
                            continue;
                        }

                        coverage.record_session(epoch, started);
                    }

                    if out_tx.send(DeriveWsMessage::Reconnected).is_err() {
                        log::debug!("Derive outer receiver dropped during recovery");
                    }
                }
                Err(_) if self.signal.load(Ordering::Acquire) => return,
                Err(e) => {
                    let reason = e.to_string();
                    self.authenticated_epoch
                        .store(UNAUTHENTICATED_CONNECTION_EPOCH, Ordering::Release);
                    self.auth_tracker.fail(reason.clone());

                    log::error!(
                        "Derive WebSocket session recovery failed: {}",
                        e.redacted_message()
                    );
                    let _ = out_tx.send(DeriveWsMessage::SessionRecoveryFailed(reason));
                    let _ = self.cmd_tx.send(HandlerCommand::Disconnect);
                    return;
                }
            }
        }
    }

    async fn recover_until_current(
        &self,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<u64>,
        mut requested_epoch: u64,
    ) -> Result<u64> {
        let _guard = self.subscription.subscription_lock.lock().await;
        let mut backoff = ExponentialBackoff::new(
            RECONNECT_BASE_BACKOFF,
            RECONNECT_MAX_BACKOFF,
            RECONNECT_BACKOFF_FACTOR,
            RECONNECT_JITTER_MS,
            false,
        )
        .expect("valid Derive reconnect backoff");
        let retry_on_replacement = self.reconnect_handle.is_some();
        let mut failed_attempts = 0;

        loop {
            while let Ok(epoch) = rx.try_recv() {
                requested_epoch = requested_epoch.max(epoch);
            }

            if retry_on_replacement {
                failed_attempts = 0;
            }

            let result = match recover_session(self, requested_epoch, &mut failed_attempts).await {
                Err(e) if self.is_terminal_recovery_error(&e, failed_attempts) => return Err(e),
                result => result,
            };

            if self.is_current(requested_epoch) {
                match result {
                    Ok(()) => return Ok(requested_epoch),
                    Err(e) => {
                        requested_epoch = self
                            .retry_on_new_transport(rx, requested_epoch, &mut backoff, e)
                            .await?;
                    }
                }
            } else if self.signal.load(Ordering::Acquire)
                || matches!(
                    ConnectionMode::from_atomic(&self.connection_mode),
                    ConnectionMode::Disconnect | ConnectionMode::Closed
                )
            {
                return Err(result.err().unwrap_or(DeriveWsError::NotConnected));
            } else {
                requested_epoch = next_recovery_epoch(rx, requested_epoch)
                    .await
                    .ok_or(DeriveWsError::NotConnected)?;
            }
        }
    }

    fn is_terminal_recovery_error(&self, error: &DeriveWsError, failed_attempts: u32) -> bool {
        (!matches!(error, DeriveWsError::NotConnected) && !should_retry_ws_error(error))
            || (self.reconnect_handle.is_none() && failed_attempts == MAX_SESSION_RECOVERY_ATTEMPTS)
    }

    async fn retry_on_new_transport(
        &self,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<u64>,
        epoch: u64,
        backoff: &mut ExponentialBackoff,
        cause: DeriveWsError,
    ) -> Result<u64> {
        let Some(reconnect_handle) = &self.reconnect_handle else {
            return Err(cause);
        };

        if !should_retry_ws_error(&cause) {
            return Err(cause);
        }

        let delay = backoff.next_duration();
        log::warn!(
            "Derive execution session recovery failed: {}; retrying on a new transport in {delay:?}",
            cause.redacted_message()
        );
        tokio::select! {
            biased;
            next = next_recovery_epoch(rx, epoch) => return next.ok_or(cause),
            () = time::sleep(delay) => {}
        }

        if self.signal.load(Ordering::Acquire) {
            return Err(cause);
        }

        match ConnectionMode::from_atomic(&self.connection_mode) {
            ConnectionMode::Active if self.is_current(epoch) => {
                if !matches!(
                    reconnect_handle.request_reconnect(),
                    ReconnectRequestOutcome::Accepted
                        | ReconnectRequestOutcome::AlreadyReconnecting
                ) {
                    return Err(cause);
                }
            }
            ConnectionMode::Active | ConnectionMode::Reconnect => {}
            ConnectionMode::Disconnect | ConnectionMode::Closed => return Err(cause),
        }

        next_recovery_epoch(rx, epoch).await.ok_or(cause)
    }

    fn is_current(&self, epoch: u64) -> bool {
        session_connection_is_active(&self.connection_mode, &self.connection_epoch, epoch)
    }
}

async fn next_recovery_epoch(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<u64>,
    previous_epoch: u64,
) -> Option<u64> {
    while let Some(epoch) = rx.recv().await {
        if epoch > previous_epoch {
            return Some(epoch);
        }
    }

    None
}

#[derive(Clone, Debug)]
pub(crate) struct DeriveWebSocketShutdownHandle {
    signal: Arc<AtomicBool>,
    recovery_task: Arc<SharedTaskSlot<()>>,
}

impl DeriveWebSocketShutdownHandle {
    pub(crate) fn begin_shutdown(&self) {
        self.signal.store(true, Ordering::Release);
        self.recovery_task.abort();
    }
}

struct DeriveWebSocketSetupGuard {
    shutdown: DeriveWebSocketShutdownHandle,
    armed: bool,
}

impl DeriveWebSocketSetupGuard {
    fn new(shutdown: DeriveWebSocketShutdownHandle) -> Self {
        Self {
            shutdown,
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for DeriveWebSocketSetupGuard {
    fn drop(&mut self) {
        if self.armed {
            self.shutdown.begin_shutdown();
        }
    }
}

impl DeriveWebSocketSubscriptionHandle {
    pub(crate) async fn subscribe_book_gated(&self, channel: String) -> Result<()> {
        let _guard = self.subscription_lock.lock().await;
        self.book_request_locked(methods::PUBLIC_SUBSCRIBE, channel, None, None)
            .await
    }

    pub(crate) async fn replace_book_gated(
        &self,
        channel: String,
        cancel: CancellationToken,
        recovery: &Arc<BookRecovery>,
        gate: SnapshotGate,
    ) -> Result<()> {
        let _guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(DeriveWsError::NotConnected),
            guard = self.subscription_lock.lock() => guard,
        };
        self.book_sync
            .as_ref()
            .and_then(|(tracker, _)| tracker.begin_recovery_write(&channel, recovery, gate))
            .ok_or(DeriveWsError::NotConnected)?;
        let epoch = self.connection_epoch.load().load(Ordering::Acquire);

        // Keep replay ownership through an interrupted replacement
        self.remember_subscription(&channel);
        self.book_request_locked(
            methods::PUBLIC_UNSUBSCRIBE,
            channel.clone(),
            Some(cancel.clone()),
            Some(epoch),
        )
        .await?;
        self.book_request_locked(
            methods::PUBLIC_SUBSCRIBE,
            channel,
            Some(cancel),
            Some(epoch),
        )
        .await
    }

    async fn book_request_locked(
        &self,
        method: &'static str,
        channel: String,
        cancel: Option<CancellationToken>,
        epoch: Option<u64>,
    ) -> Result<()> {
        let topic = DeriveWsChannel::from(channel.clone());

        let params = WsSubscribeParams {
            channels: vec![topic.clone()],
        };

        self.remember_subscription(&channel);
        self.rate_limiter
            .await_class_ready(rate_class_for_method(method, false), None)
            .await;

        let write = self
            .book_sync
            .as_ref()
            .and_then(|(tracker, _)| tracker.write(&channel))
            .ok_or(DeriveWsError::NotConnected)?;
        let generation = write.generation.clone();
        let cancel = cancel.unwrap_or_else(|| generation.clone());
        let epoch = epoch.unwrap_or_else(|| self.connection_epoch.load().load(Ordering::Acquire));

        if cancel.is_cancelled() || generation.is_cancelled() {
            return Err(DeriveWsError::NotConnected);
        }

        let cmd_tx = self.cmd_tx.read().await.clone();
        let mut response = PendingResponse::enqueue(
            &cmd_tx,
            method,
            SecretString::from(serde_json::to_string(&params)?),
            Some(epoch),
            Some(cancel.clone()),
        )?;

        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => response.close().unwrap_or(Err(DeriveWsError::NotConnected)),
            () = generation.cancelled() => response.close().unwrap_or(Err(DeriveWsError::NotConnected)),
            result = response.wait(method, self.request_timeout) => result.map_err(DeriveWsError::from),
        };
        let value = outcome?;
        if method == methods::PUBLIC_SUBSCRIBE {
            let result: WsSubscribeResult = decode_default_result(&value)?;
            subscription_outcome(&params.channels, &result, &self.subscriptions)
        } else {
            let result: WsUnsubscribeResult = decode_default_result(&value)?;

            // The data client's channel registry retains ownership during replacement
            if unsubscribe_failure(&result, &topic).is_some() {
                Err(DeriveWsError::Subscription {
                    details: format!("{channel}: unsubscribe not confirmed"),
                })
            } else {
                Ok(())
            }
        }
    }

    pub(crate) fn has_subscription(&self, channel: &str) -> bool {
        let (name, symbol) = channel.split_once('.').unwrap_or((channel, ""));
        self.subscriptions
            .is_subscribed(&Ustr::from(name), &Ustr::from(symbol))
    }

    pub(crate) fn forget_subscription(&self, channel: &str) {
        self.subscriptions.mark_unsubscribe(channel);
        self.subscriptions.confirm_unsubscribe(channel);
    }

    pub(crate) fn remember_subscription(&self, channel: &str) {
        self.subscriptions.mark_subscribe(channel);
    }

    /// Subscribes to `ticker_slim.{instrument_name}.{interval}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn subscribe_ticker(&self, instrument_name: &str, interval: &str) -> Result<()> {
        self.subscribe_channels(vec![DeriveWsChannel::ticker_slim(
            instrument_name,
            interval,
        )])
        .await
    }

    /// Unsubscribes from `ticker_slim.{instrument_name}.{interval}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn unsubscribe_ticker(&self, instrument_name: &str, interval: &str) -> Result<()> {
        self.unsubscribe_channels(vec![DeriveWsChannel::ticker_slim(
            instrument_name,
            interval,
        )])
        .await
    }

    /// Subscribes to `orderbook.{instrument_name}.{group}.{depth}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn subscribe_orderbook(
        &self,
        instrument_name: &str,
        group: &str,
        depth: &str,
    ) -> Result<()> {
        self.subscribe_channels(vec![DeriveWsChannel::orderbook(
            instrument_name,
            group,
            depth,
        )])
        .await
    }

    /// Unsubscribes from `orderbook.{instrument_name}.{group}.{depth}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn unsubscribe_orderbook(
        &self,
        instrument_name: &str,
        group: &str,
        depth: &str,
    ) -> Result<()> {
        self.unsubscribe_channels(vec![DeriveWsChannel::orderbook(
            instrument_name,
            group,
            depth,
        )])
        .await
    }

    /// Subscribes to `trades.{instrument_type}.{currency}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn subscribe_trades(&self, instrument_type: &str, currency: &str) -> Result<()> {
        self.subscribe_channels(vec![DeriveWsChannel::trades(instrument_type, currency)])
            .await
    }

    /// Unsubscribes from `trades.{instrument_type}.{currency}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn unsubscribe_trades(&self, instrument_type: &str, currency: &str) -> Result<()> {
        self.unsubscribe_channels(vec![DeriveWsChannel::trades(instrument_type, currency)])
            .await
    }

    /// Subscribes to multiple channel topics in a single `subscribe` frame.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn subscribe_channels<C>(&self, channels: Vec<C>) -> Result<()>
    where
        C: Into<DeriveWsChannel>,
    {
        let channels = channels.into_iter().map(Into::into).collect::<Vec<_>>();
        if channels.is_empty() {
            return Ok(());
        }

        let _guard = self.subscription_lock.lock().await;
        let params = WsSubscribeParams { channels };
        for topic in channel_topics(&params.channels) {
            self.subscriptions.mark_subscribe(&topic);
        }

        let cmd_tx = self.cmd_tx.read().await.clone();
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        let result: WsSubscribeResult = rpc
            .send_default(
                methods::PUBLIC_SUBSCRIBE,
                &params,
                RequestRateLimit::Await(None),
                None,
            )
            .await?;

        subscription_outcome(&params.channels, &result, &self.subscriptions)
    }

    /// Unsubscribes from multiple channel topics in a single
    /// `unsubscribe` frame.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue raises a JSON-RPC error or the transport fails.
    pub async fn unsubscribe_channels<C>(&self, channels: Vec<C>) -> Result<()>
    where
        C: Into<DeriveWsChannel>,
    {
        let _guard = self.subscription_lock.lock().await;
        self.send_unsubscribe_channels(channels.into_iter().map(Into::into).collect())
            .await
    }

    pub(crate) async fn unsubscribe_ownerless_channels(
        &self,
        channels: &mut Vec<String>,
        has_owners: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let _guard = self.subscription_lock.lock().await;
        channels.retain(|channel| !has_owners(channel) && self.has_subscription(channel));
        self.send_unsubscribe_channels(channels.iter().cloned().map(Into::into).collect())
            .await
    }

    async fn send_unsubscribe_channels(&self, channels: Vec<DeriveWsChannel>) -> Result<()> {
        if channels.is_empty() {
            return Ok(());
        }

        for topic in channel_topics(&channels) {
            self.subscriptions.mark_unsubscribe(&topic);
        }

        let params = WsUnsubscribeParams { channels };
        let cmd_tx = self.cmd_tx.read().await.clone();
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        let result: WsUnsubscribeResult = rpc
            .send_default(
                methods::PUBLIC_UNSUBSCRIBE,
                &params,
                RequestRateLimit::Await(None),
                None,
            )
            .await?;

        unsubscribe_outcome(&params.channels, &result, &self.subscriptions)
    }
}

pub(crate) enum BoundCancelAdmission<G> {
    Send(G),
    Activated,
    Stop,
}

impl DeriveWsExecutionHandle {
    pub(crate) async fn cancel_bound_order<G>(
        &self,
        params: &DeriveCancelParams,
        trigger: Option<&DeriveCancelTriggerOrderParams>,
        epoch: u64,
        mut before_enqueue: impl FnMut(bool) -> BoundCancelAdmission<G>,
    ) -> RequestResult<Option<DeriveOrder>> {
        let mut trigger = trigger;
        loop {
            let (method, instrument, body) = match trigger {
                Some(trigger) => (
                    methods::PRIVATE_CANCEL_TRIGGER_ORDER,
                    None,
                    serde_json::to_string(trigger)?,
                ),
                None => (
                    methods::PRIVATE_CANCEL,
                    Some(params.instrument_name),
                    serde_json::to_string(params)?,
                ),
            };

            self.require_authenticated(method).await?;
            self.rate_limiter
                .await_class_ready(
                    rate_class_for_method(method, instrument.is_some()),
                    instrument.as_ref(),
                )
                .await;
            let cmd_tx = self.cmd_tx.read().await.clone();

            let mut response = match before_enqueue(trigger.is_some()) {
                BoundCancelAdmission::Send(_guard) => PendingResponse::enqueue(
                    &cmd_tx,
                    method,
                    SecretString::from(body),
                    Some(epoch),
                    None,
                )?,
                BoundCancelAdmission::Activated => {
                    trigger = None;
                    continue;
                }
                BoundCancelAdmission::Stop => return Ok(None),
            };

            let response = response.wait(method, self.request_timeout).await?;
            return if trigger.is_some() {
                Ok(Some(serde_json::from_str(response.get())?))
            } else {
                decode_default_result::<DeriveEmptyResult>(&response)?;
                Ok(None)
            };
        }
    }

    /// Returns the current WebSocket connection id used by trigger orders.
    #[must_use]
    pub fn conn_id(&self) -> String {
        self.conn_id.load_full().as_ref().clone()
    }

    /// Submits a signed order via `private/order`.
    ///
    /// `params` must be the fully-built signed body from
    /// [`crate::http::query::order_to_derive_payload`]. Returns the accepted
    /// order echoed by the venue.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue rejects the request, local throttling prevents dispatch, or
    /// the submission outcome is ambiguous.
    pub async fn submit_order(&self, params: &DeriveOrderParams) -> Result<DeriveOrder> {
        let reservation = self
            .reserve_matching_request(methods::PRIVATE_ORDER, &params.instrument_name)
            .await?;
        self.submit_order_after_rate_limit(params, reservation, || {})
            .await
            .map(|result| result.order)
            .map_err(Into::into)
    }

    async fn prepare_reserved_dispatch(
        &self,
        method: &'static str,
        reservation: MatchingRateLimitReservation,
        before_enqueue: impl FnOnce(),
    ) -> Result<tokio::sync::mpsc::UnboundedSender<HandlerCommand>> {
        self.ensure_authenticated(method)?;
        debug_assert_eq!(reservation.method, method);
        let cmd_tx = self.cmd_tx.read().await.clone();
        self.ensure_authenticated(reservation.method)?;
        self.commit_matching_reservation(reservation)?;
        before_enqueue();
        Ok(cmd_tx)
    }

    pub(crate) async fn submit_order_after_rate_limit(
        &self,
        params: &DeriveOrderParams,
        reservation: MatchingRateLimitReservation,
        before_enqueue: impl FnOnce(),
    ) -> RequestResult<DeriveOrderResult> {
        let cmd_tx = self
            .prepare_reserved_dispatch(methods::PRIVATE_ORDER, reservation, before_enqueue)
            .await?;
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        rpc.send_typed(
            methods::PRIVATE_ORDER,
            params,
            RequestRateLimit::Reserved,
            None,
        )
        .await
    }

    /// Submits a signed trigger order via `private/order`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue rejects the request, local throttling prevents dispatch, or
    /// the submission outcome is ambiguous.
    pub async fn submit_trigger_order(
        &self,
        params: &DeriveTriggerOrderParams,
    ) -> Result<DeriveOrder> {
        let reservation = self
            .reserve_matching_request(
                methods::PRIVATE_TRIGGER_ORDER,
                &params.order.instrument_name,
            )
            .await?;
        self.submit_order_after_rate_limit(&params.order, reservation, || {})
            .await
            .map(|result| result.order)
            .map_err(Into::into)
    }

    /// Modifies a working order by cancelling it and submitting a replacement
    /// through the venue's `private/replace`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue rejects the request, local throttling prevents dispatch, or
    /// the submission outcome is ambiguous.
    pub async fn modify_order(&self, params: &DeriveReplaceParams) -> Result<DeriveReplaceOutcome> {
        let reservation = self
            .reserve_matching_request(methods::PRIVATE_REPLACE, &params.order.instrument_name)
            .await?;
        let response = self
            .modify_order_after_rate_limit(params, reservation, || {})
            .await?;
        response
            .result
            .and_then(|result| {
                result.into_outcome(
                    &params.order_id_to_cancel,
                    &params.order.label,
                    params.order.envelope.subaccount_id,
                    params.order.instrument_name.as_str(),
                )
            })
            .map_err(|message| {
                DeriveWsError::Serde(<serde_json::Error as serde::de::Error>::custom(message))
            })
    }

    pub(crate) async fn modify_order_after_rate_limit(
        &self,
        params: &DeriveReplaceParams,
        reservation: MatchingRateLimitReservation,
        before_enqueue: impl FnOnce(),
    ) -> RequestResult<DeriveReplaceResponse> {
        let cmd_tx = self
            .prepare_reserved_dispatch(methods::PRIVATE_REPLACE, reservation, before_enqueue)
            .await?;
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        let response = rpc
            .send_raw(
                methods::PRIVATE_REPLACE,
                params,
                RequestRateLimit::Reserved,
                None,
            )
            .await?;
        Ok(DeriveReplaceResponse::from_raw(&response))
    }

    /// Cancels a single order via `private/cancel`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue rejects the request or the submission outcome is ambiguous.
    pub async fn cancel_order(&self, params: &DeriveCancelParams) -> Result<()> {
        self.cancel_order_with_evidence(params)
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn cancel_order_with_evidence(
        &self,
        params: &DeriveCancelParams,
    ) -> RequestResult<()> {
        self.require_authenticated(methods::PRIVATE_CANCEL).await?;
        let cmd_tx = self.cmd_tx.read().await.clone();
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        let _: DeriveEmptyResult = rpc
            .send_default(
                methods::PRIVATE_CANCEL,
                params,
                RequestRateLimit::Await(Some(params.instrument_name)),
                None,
            )
            .await?;
        Ok(())
    }

    /// Cancels every open order for one instrument via `private/cancel_by_instrument`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue rejects the request or the submission outcome is ambiguous.
    pub async fn cancel_by_instrument(
        &self,
        params: &DeriveCancelByInstrumentParams,
    ) -> Result<DeriveCancelByInstrumentResult> {
        self.cancel_by_instrument_with_evidence(params)
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn cancel_by_instrument_with_evidence(
        &self,
        params: &DeriveCancelByInstrumentParams,
    ) -> RequestResult<DeriveCancelByInstrumentResult> {
        self.require_authenticated(methods::PRIVATE_CANCEL_BY_INSTRUMENT)
            .await?;
        let cmd_tx = self.cmd_tx.read().await.clone();
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        rpc.send_typed(
            methods::PRIVATE_CANCEL_BY_INSTRUMENT,
            params,
            RequestRateLimit::Await(Some(params.instrument_name)),
            None,
        )
        .await
    }

    /// Cancels a single trigger order via `private/cancel_trigger_order`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue rejects the request or the submission outcome is ambiguous.
    pub async fn cancel_trigger_order(
        &self,
        params: &DeriveCancelTriggerOrderParams,
    ) -> Result<DeriveOrder> {
        self.require_authenticated(methods::PRIVATE_CANCEL_TRIGGER_ORDER)
            .await?;
        let cmd_tx = self.cmd_tx.read().await.clone();
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        rpc.send_typed(
            methods::PRIVATE_CANCEL_TRIGGER_ORDER,
            params,
            RequestRateLimit::Await(None),
            None,
        )
        .await
        .map_err(Into::into)
    }

    pub(crate) async fn cancel_trigger_order_current(
        &self,
        trigger: &DeriveCancelTriggerOrderParams,
        regular: &DeriveCancelParams,
        is_active: impl Fn() -> bool,
    ) -> RequestResult<Option<DeriveOrder>> {
        self.require_authenticated(methods::PRIVATE_CANCEL_TRIGGER_ORDER)
            .await?;
        self.rate_limiter
            .await_class_ready(RateClass::NonMatching, None)
            .await;
        let cmd_tx = self.cmd_tx.read().await.clone();

        if is_active() {
            return self
                .cancel_order_with_evidence(regular)
                .await
                .map(|()| None);
        }

        self.ensure_authenticated(methods::PRIVATE_CANCEL_TRIGGER_ORDER)?;
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        rpc.send_typed(
            methods::PRIVATE_CANCEL_TRIGGER_ORDER,
            trigger,
            RequestRateLimit::Reserved,
            None,
        )
        .await
        .map(Some)
    }

    /// Cancels open orders with the given label, optionally scoped to an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue rejects the request or the submission outcome is ambiguous.
    pub async fn cancel_by_label(
        &self,
        params: &DeriveCancelByLabelParams,
    ) -> Result<DeriveCancelByLabelResult> {
        self.cancel_by_label_with_evidence(params)
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn cancel_by_label_with_evidence(
        &self,
        params: &DeriveCancelByLabelParams,
    ) -> RequestResult<DeriveCancelByLabelResult> {
        self.require_authenticated(methods::PRIVATE_CANCEL_BY_LABEL)
            .await?;
        let cmd_tx = self.cmd_tx.read().await.clone();
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        rpc.send_typed(
            methods::PRIVATE_CANCEL_BY_LABEL,
            params,
            RequestRateLimit::Await(params.instrument_name),
            None,
        )
        .await
    }

    /// Returns currently untriggered trigger orders via
    /// `private/get_trigger_orders`.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue rejects the request or the submission outcome is ambiguous.
    pub async fn get_trigger_orders(
        &self,
        params: &DeriveGetTriggerOrdersParams,
    ) -> Result<DeriveOpenOrdersResult> {
        self.require_authenticated(methods::PRIVATE_GET_TRIGGER_ORDERS)
            .await?;
        let cmd_tx = self.cmd_tx.read().await.clone();
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        rpc.send_typed(
            methods::PRIVATE_GET_TRIGGER_ORDERS,
            params,
            RequestRateLimit::Await(None),
            None,
        )
        .await
        .map_err(Into::into)
    }

    /// Cancels every open order on the subaccount (the venue's
    /// `private/cancel_all`), optionally scoped to an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the venue rejects the request or the submission outcome is ambiguous.
    pub async fn cancel_all_orders(&self, params: &DeriveCancelAllParams) -> Result<()> {
        self.require_authenticated(methods::PRIVATE_CANCEL_ALL)
            .await?;
        let cmd_tx = self.cmd_tx.read().await.clone();
        let rpc = WsRpc::new(&self.rate_limiter, &cmd_tx, self.request_timeout);
        let _: DeriveEmptyResult = rpc
            .send_default(
                methods::PRIVATE_CANCEL_ALL,
                params,
                RequestRateLimit::Await(None),
                None,
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn reserve_matching_request(
        &self,
        operation: &'static str,
        instrument_name: &Ustr,
    ) -> Result<MatchingRateLimitReservation> {
        self.require_authenticated(operation).await?;
        debug_assert_eq!(rate_class_for_method(operation, true), RateClass::Matching);
        let quota = self
            .rate_limiter
            .reserve_matching_ready(instrument_name)
            .await;
        self.ensure_authenticated(operation)?;
        Ok(MatchingRateLimitReservation {
            method: operation,
            quota,
        })
    }

    fn commit_matching_reservation(&self, reservation: MatchingRateLimitReservation) -> Result<()> {
        reservation
            .quota
            .commit()
            .map_err(|retry_after| DeriveWsError::RateLimited { retry_after })
    }

    fn ensure_authenticated(&self, operation: &'static str) -> Result<()> {
        if self.auth_tracker.is_authenticated() {
            return Ok(());
        }

        Err(DeriveWsError::Authentication {
            operation: operation.to_string(),
            reason: "WebSocket session is not authenticated".to_string(),
        })
    }

    async fn require_authenticated(&self, operation: &'static str) -> Result<()> {
        if self
            .auth_tracker
            .wait_for_authenticated(self.request_timeout)
            .await
        {
            return Ok(());
        }

        Err(DeriveWsError::Authentication {
            operation: operation.to_string(),
            reason: "WebSocket session is not authenticated".to_string(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestRateLimit {
    /// Pace the request now, against the class buckets plus the carried
    /// instrument's per-instrument bucket when present.
    Await(Option<Ustr>),
    /// A matching reservation already consumed the cells; do not pace or
    /// consume again.
    Reserved,
}

#[derive(Clone, Copy)]
struct WsRpc<'a> {
    rate_limiter: &'a WsRateLimiter,
    cmd_tx: &'a tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
    timeout: Duration,
}

impl<'a> WsRpc<'a> {
    const fn new(
        rate_limiter: &'a WsRateLimiter,
        cmd_tx: &'a tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        timeout: Duration,
    ) -> Self {
        Self {
            rate_limiter,
            cmd_tx,
            timeout,
        }
    }

    async fn send_raw<P>(
        &self,
        method: &'static str,
        params: &P,
        rate_limit: RequestRateLimit,
        connection_epoch: Option<u64>,
    ) -> RequestResult<Box<RawValue>>
    where
        P: Serialize + ?Sized,
    {
        let params = SecretString::from(serde_json::to_string(params)?);

        if let RequestRateLimit::Await(instrument_name) = rate_limit {
            self.rate_limiter
                .await_class_ready(
                    rate_class_for_method(method, instrument_name.is_some()),
                    instrument_name.as_ref(),
                )
                .await;
        }

        let mut response =
            PendingResponse::enqueue(self.cmd_tx, method, params, connection_epoch, None)?;
        response.wait(method, self.timeout).await
    }

    // Treats a null/absent `result` as `R::default()` (subscribe/unsubscribe and empty cancels)
    async fn send_default<P, R>(
        &self,
        method: &'static str,
        params: &P,
        rate_limit: RequestRateLimit,
        connection_epoch: Option<u64>,
    ) -> RequestResult<R>
    where
        P: Serialize + ?Sized,
        R: Default + DeserializeOwned,
    {
        let value = self
            .send_raw(method, params, rate_limit, connection_epoch)
            .await?;
        decode_default_result(&value).map_err(Into::into)
    }

    // Decodes strictly without `Default` fallback for populated responses (`private/order`, etc.)
    async fn send_typed<P, R>(
        &self,
        method: &'static str,
        params: &P,
        rate_limit: RequestRateLimit,
        connection_epoch: Option<u64>,
    ) -> RequestResult<R>
    where
        P: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        let value = self
            .send_raw(method, params, rate_limit, connection_epoch)
            .await?;
        Ok(serde_json::from_str(value.get())?)
    }
}

fn decode_default_result<R>(value: &RawValue) -> Result<R>
where
    R: Default + DeserializeOwned,
{
    if value.get() == "null" {
        Ok(R::default())
    } else {
        Ok(serde_json::from_str(value.get())?)
    }
}

fn channel_topics(channels: &[DeriveWsChannel]) -> Vec<String> {
    channels.iter().map(ToString::to_string).collect()
}

async fn send_login_request(
    rate_limiter: &WsRateLimiter,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
    creds: &DeriveWsCredentials,
    timeout: Duration,
    connection_epoch: u64,
) -> Result<()> {
    rate_limiter.await_public_ready().await;
    let login = build_ws_login(&creds.wallet_address, &creds.signer)?;

    let params = Zeroizing::new(WsLoginParams {
        wallet: login.wallet,
        timestamp: login.timestamp,
        signature: login.signature,
    });

    let rpc = WsRpc::new(rate_limiter, cmd_tx, timeout);
    let value = rpc
        .send_raw(
            methods::PUBLIC_LOGIN,
            &*params,
            RequestRateLimit::Reserved,
            Some(connection_epoch),
        )
        .await?;

    let _: WsLoginResult =
        serde_json::from_str(value.get()).map_err(|e| DeriveWsError::Authentication {
            operation: methods::PUBLIC_LOGIN.to_string(),
            reason: format!("invalid login result: {e}"),
        })?;

    Ok(())
}

async fn recover_session(
    recovery: &SessionRecovery,
    expected_epoch: u64,
    failed_attempts: &mut u32,
) -> Result<()> {
    let subscription = &recovery.subscription;
    let retry_on_replacement = recovery.reconnect_handle.is_some();
    if !recovery.is_current(expected_epoch) {
        return Err(DeriveWsError::NotConnected);
    }

    let mut channels = subscription.subscriptions.reset_after_reconnect();
    channels.sort();
    let creds = recovery.credentials.as_ref();
    loop {
        match recover_session_attempt(recovery, channels.clone(), expected_epoch).await {
            Ok(()) => {
                if creds.is_some() {
                    if !complete_session_authentication(
                        &recovery.auth_tracker,
                        &recovery.authenticated_epoch,
                        &recovery.connection_mode,
                        &recovery.connection_epoch,
                        expected_epoch,
                    ) {
                        return Err(DeriveWsError::NotConnected);
                    }

                    log::info!("Derive WebSocket session re-authenticated");
                }

                return Ok(());
            }
            Err(e) if should_retry_ws_error(&e) => {
                *failed_attempts += 1;

                // Replacing the transport drains the abandoned response after a timeout
                if *failed_attempts == MAX_SESSION_RECOVERY_ATTEMPTS
                    || !recovery.is_current(expected_epoch)
                    || (retry_on_replacement && matches!(e, DeriveWsError::Timeout { .. }))
                {
                    return Err(e);
                }

                let multiplier = 1_u32 << (*failed_attempts - 1);
                let delay = RECONNECT_BASE_BACKOFF
                    .saturating_mul(multiplier)
                    .min(RECONNECT_MAX_BACKOFF);
                log::warn!(
                    "Derive WebSocket session recovery attempt {failed_attempts}/{MAX_SESSION_RECOVERY_ATTEMPTS} failed: {}; retrying in {delay:?}",
                    e.redacted_message(),
                );
                time::sleep(delay).await;
            }
            Err(e) => return Err(e),
        }
    }
}

async fn recover_session_attempt(
    recovery: &SessionRecovery,
    channels: Vec<String>,
    expected_epoch: u64,
) -> Result<()> {
    if !recovery.is_current(expected_epoch) {
        return Err(DeriveWsError::NotConnected);
    }

    let subscription = &recovery.subscription;
    if let Some(creds) = &recovery.credentials {
        send_login_request(
            &subscription.rate_limiter,
            &recovery.cmd_tx,
            creds,
            subscription.request_timeout,
            expected_epoch,
        )
        .await?;
    }

    subscribe_via_handler(
        &subscription.rate_limiter,
        &recovery.cmd_tx,
        channels,
        subscription.request_timeout,
        expected_epoch,
        &subscription.subscriptions,
    )
    .await
}

fn complete_session_authentication(
    auth_tracker: &AuthTracker,
    authenticated_epoch: &AtomicU64,
    connection_mode: &AtomicU8,
    connection_epoch: &AtomicU64,
    expected_epoch: u64,
) -> bool {
    if !session_connection_is_active(connection_mode, connection_epoch, expected_epoch) {
        return false;
    }

    authenticated_epoch.store(expected_epoch, Ordering::Release);
    auth_tracker.succeed();

    if session_connection_is_active(connection_mode, connection_epoch, expected_epoch) {
        true
    } else {
        authenticated_epoch.store(UNAUTHENTICATED_CONNECTION_EPOCH, Ordering::Release);
        auth_tracker.invalidate();
        false
    }
}

fn session_connection_is_active(
    connection_mode: &AtomicU8,
    connection_epoch: &AtomicU64,
    expected_epoch: u64,
) -> bool {
    ConnectionMode::from_atomic(connection_mode).is_active()
        && connection_epoch.load(Ordering::Acquire) == expected_epoch
}

async fn subscribe_via_handler(
    rate_limiter: &WsRateLimiter,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
    channels: Vec<String>,
    timeout: Duration,
    connection_epoch: u64,
    subscriptions: &SubscriptionState,
) -> Result<()> {
    if channels.is_empty() {
        return Ok(());
    }

    let params = WsSubscribeParams {
        channels: channels.into_iter().map(DeriveWsChannel::from).collect(),
    };

    let rpc = WsRpc::new(rate_limiter, cmd_tx, timeout);
    let result: WsSubscribeResult = rpc
        .send_default(
            methods::PUBLIC_SUBSCRIBE,
            &params,
            RequestRateLimit::Await(None),
            Some(connection_epoch),
        )
        .await?;

    subscription_outcome(&params.channels, &result, subscriptions)
}

fn subscription_outcome(
    requested: &[DeriveWsChannel],
    result: &WsSubscribeResult,
    subscriptions: &SubscriptionState,
) -> Result<()> {
    let mut failures = Vec::new();

    for channel in requested {
        let topic = channel.to_string();
        match result.status.get(channel) {
            Some(status)
                if SUBSCRIPTION_ACCEPTED_STATUSES.contains(&status.as_str())
                    && result.channels.contains(channel) =>
            {
                subscriptions.confirm_subscribe(&topic);
            }
            Some(status) if SUBSCRIPTION_ACCEPTED_STATUSES.contains(&status.as_str()) => {
                subscriptions.mark_failure(&topic);
                failures.push(format!("{topic}: not subscribed"));
            }
            other => {
                subscriptions.mark_failure(&topic);
                let reason = other.map_or("missing channel status", |status| status.as_str());
                failures.push(format!("{topic}: {reason}"));
            }
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(DeriveWsError::Subscription {
            details: failures.join(", "),
        })
    }
}

fn unsubscribe_outcome(
    requested: &[DeriveWsChannel],
    result: &WsUnsubscribeResult,
    subscriptions: &SubscriptionState,
) -> Result<()> {
    let mut failures = Vec::new();

    for channel in requested {
        let topic = channel.to_string();
        if let Some(reason) = unsubscribe_failure(result, channel) {
            failures.push(format!("{topic}: {reason}"));
        } else {
            subscriptions.confirm_unsubscribe(&topic);
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(DeriveWsError::Subscription {
            details: failures.join(", "),
        })
    }
}

fn unsubscribe_failure(
    result: &WsUnsubscribeResult,
    channel: &DeriveWsChannel,
) -> Option<&'static str> {
    match result.status.get(channel).map(Ustr::as_str) {
        Some("ok") if result.remaining_subscriptions.contains(channel) => Some("still subscribed"),
        Some("ok") => None,
        Some(status) => Some(status),
        None => Some("missing channel status"),
    }
}

pub(crate) struct DeriveReplaceResponse {
    pub result: std::result::Result<DeriveReplaceResult, String>,
    pub trades: Vec<DeriveTrade>,
}

impl DeriveReplaceResponse {
    fn from_raw(response: &RawValue) -> Self {
        #[derive(Deserialize)]
        struct Trades {
            #[serde(default)]
            trades: Vec<Box<RawValue>>,
        }
        let trades = serde_json::from_str::<Trades>(response.get())
            .map_or_default(|response| salvage_rows(response.trades));
        let result = serde_json::from_str(response.get()).map_err(|e| e.to_string());
        Self { result, trades }
    }
}

#[cfg(test)]
mod tests {
    use std::{env, time::SystemTime};

    use axum::{Json, Router, routing::post};
    use futures_util::StreamExt;
    use nautilus_common::live::{dst::time::Instant, get_runtime};
    use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
    use nautilus_model::identifiers::{ClientId, InstrumentId};
    use nautilus_testkit::connection::race_command_with_publication;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde_json::Value;

    use super::*;
    use crate::{
        common::{
            consts::REST_URL_TESTNET,
            enums::{DeriveOrderSide, DeriveOrderType, DeriveTimeInForce},
            rate_limit::{DERIVE_RATE_WINDOW_SECS, RateLimits, RequestLimiter},
            retry::{is_fatal_ws_error, is_write_outcome_ambiguous_ws},
        },
        http::{DeriveHttpClient, client::DeriveCredentials, query::DeriveSignedEnvelope},
        websocket::{error::RequestFailure, handler::RequestRegistration},
    };

    #[rstest]
    fn test_reconnect_coverage_retains_first_outstanding_session() {
        let mut coverage = ReconnectCoverage::default();
        coverage.record_session(0, UnixNanos::from(10));

        coverage.record_session(1, UnixNanos::from(50));
        coverage.record_session(1, UnixNanos::from(90));
        coverage.record_session(2, UnixNanos::from(100));
        assert_eq!(
            coverage.pending,
            Some(ReconnectWindow {
                epoch: 2,
                start: UnixNanos::from(10),
            })
        );

        coverage.pending = None;
        coverage.record_session(3, UnixNanos::from(150));
        assert_eq!(
            coverage.pending,
            Some(ReconnectWindow {
                epoch: 3,
                start: UnixNanos::from(100),
            })
        );
    }

    #[rstest]
    fn test_reconnect_publication_requires_active_authenticated_epoch() {
        let window = ReconnectWindow {
            epoch: 1,
            start: UnixNanos::from(20),
        };

        let socket = ReconnectSocket {
            mode: Arc::new(AtomicU8::new(ConnectionMode::Reconnect as u8)),
            epoch: Arc::new(AtomicU64::new(1)),
            authenticated_epoch: Arc::new(AtomicU64::new(1)),
            coverage: Arc::new(Mutex::new(ReconnectCoverage {
                pending: Some(window),
                ..Default::default()
            })),
        };

        assert!(
            !socket
                .publish(window, true, || panic!("inactive session"))
                .unwrap()
        );
        socket
            .mode
            .store(ConnectionMode::Active as u8, Ordering::Release);
        socket.authenticated_epoch.store(0, Ordering::Release);
        assert!(
            !socket
                .publish(window, true, || panic!("unauthenticated session"))
                .unwrap()
        );
        socket.authenticated_epoch.store(1, Ordering::Release);
        socket.epoch.store(2, Ordering::Release);
        assert!(
            !socket
                .publish(window, true, || panic!("superseded session"))
                .unwrap()
        );
        socket.epoch.store(1, Ordering::Release);
        assert!(
            socket
                .publish(window, true, || anyhow::bail!("receiver closed"))
                .is_err()
        );
        assert_eq!(socket.pending(), Some(window));
        assert!(socket.publish(window, false, || Ok(())).unwrap());
        assert_eq!(socket.pending(), Some(window));
        assert!(socket.publish(window, true, || Ok(())).unwrap());
        assert_eq!(socket.pending(), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_transport_loss_waits_for_admitted_recovery_commit() {
        use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
        use nautilus_model::identifiers::ClientId;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                    while socket.next().await.is_some() {}
                });
            }
        });

        let registry = SocketReconnectRegistry::default();
        let client_id = ClientId::from("DERIVE");
        let endpoint = "derive-recovery-commit";
        let mut client = DeriveWebSocketClient::new(
            Some(url),
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        )
        .with_socket_control(SocketControl::with_registry(
            client_id, None, endpoint, &registry,
        ))
        .with_execution_recovery();
        client.connect().await.unwrap();

        let socket = client.reconnect_socket().unwrap();

        let window = ReconnectWindow {
            epoch: socket.epoch.load(Ordering::Acquire),
            start: UnixNanos::from(20),
        };

        socket.coverage.lock().pending = Some(window);
        socket
            .authenticated_epoch
            .store(window.epoch, Ordering::Release);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let committing_socket = socket.clone();
        let commit = tokio::task::spawn_blocking(move || {
            committing_socket.commit_recovery(window.epoch, || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            })
        });

        entered_rx.await.unwrap();

        let handle = registry.handle(client_id, Ustr::from(endpoint)).unwrap();
        let mut reconnect = tokio::task::spawn_blocking(move || handle.request_reconnect());
        tokio::time::timeout(Duration::from_secs(5), async {
            while socket.is_active(window.epoch) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("transport starts reconnecting");

        let early = tokio::time::timeout(Duration::from_millis(100), &mut reconnect).await;
        release_tx.send(()).unwrap();
        assert_eq!(commit.await.unwrap(), Some(()));
        assert!(
            early.is_err(),
            "loss was published during a recovery commit"
        );
        assert_eq!(
            reconnect.await.unwrap(),
            SocketReconnectRequestOutcome::Accepted
        );
        assert_eq!(
            socket.commit_recovery(window.epoch, || panic!("stale window")),
            None::<()>
        );
        client.disconnect().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn command_during_sender_publication_reaches_initialized_handler() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (received_tx, mut received_rx) = tokio::sync::mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    let payload: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                    let _ = received_tx.send(payload);
                }
            }
        });

        let url = format!("ws://{addr}");

        let mut ws_client = DeriveWebSocketClient::new(
            Some(url),
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        let mode = Arc::clone(&ws_client.connection_mode);
        let (response_tx, _response_rx) = tokio::sync::oneshot::channel();

        let command = HandlerCommand::Request {
            method: "public/subscribe",
            params: SecretString::from(
                serde_json::json!({
                    "channels": [
                        "trades.ETH-USDC"
                    ]
                })
                .to_string(),
            ),
            connection_epoch: None,
            cancellation: None,
            registration: RequestRegistration::default(),
            response_tx,
        };

        race_command_with_publication(
            Arc::clone(&ws_client.cmd_tx),
            ws_client.connect(),
            move || command,
            || ConnectionMode::from_atomic(&mode.load()).is_active(),
        )
        .await
        .expect("connect failed");
        let received = tokio::time::timeout(Duration::from_secs(2), received_rx.recv()).await;
        ws_client.disconnect().await.expect("disconnect failed");
        server.abort();

        let payload = received
            .expect("startup command must reach server")
            .unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "public/subscribe",
                "params": {
                    "channels": [
                        "trades.ETH-USDC"
                    ]
                }
            })
        );
    }

    #[rstest]
    #[case("wss://stream.example.com/feed", "wss://stream.example.com")]
    #[case(
        "wss://SYN-user:SYN-password@stream.example.com:9443/SYN-path?token=SYN-query#SYN-fragment",
        "wss://stream.example.com:9443"
    )]
    fn test_debug_preserves_url_origin(#[case] url: &str, #[case] origin: &str) {
        let client = DeriveWebSocketClient::new(
            Some(url.to_string()),
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        let debug = format!("{client:?}");
        assert!(debug.contains(&format!("url: {origin:?}")));
        assert!(!debug.contains("SYN-"));
        assert_eq!(client.url.expose(), url);
    }

    #[rstest]
    #[case::subscription_lock(false)]
    #[case::rate_limit(true)]
    #[tokio::test]
    async fn test_queued_book_subscribe_uses_reconnected_generation(#[case] paced: bool) {
        let tracker = BookSyncTracker::default();
        let channel = "orderbook.ETH-USDC.1.10";
        tracker.record_subscription(channel, InstrumentId::from("ETH-USDC.DERIVE"));
        let client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        )
        .with_book_sync(tracker.clone(), Duration::from_secs(10));
        let mut handle = client.subscription_handle();

        handle.rate_limiter = Arc::new(RequestLimiter::new(
            RateLimits::new(None, None),
            MonotonicClock,
        ));

        handle.connection_epoch.load().store(1, Ordering::Release);
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *handle.cmd_tx.write().await = cmd_tx;
        if paced {
            while handle
                .rate_limiter
                .try_class_ready(RateClass::NonMatching, None)
                .is_ok()
            {}
        }

        let lock = Arc::clone(&handle.subscription_lock);

        let guard = if paced { None } else { Some(lock.lock().await) };
        let request = handle.subscribe_book_gated(channel.to_owned());
        tokio::pin!(request);
        assert!(futures_util::poll!(&mut request).is_pending());

        tracker.reset_on_reconnect(Duration::from_secs(10));
        handle.connection_epoch.load().store(2, Ordering::Release);
        drop(guard);
        let ack: Value =
            serde_json::from_str(include_str!("../../test_data/spot/ws_subscribe_ack.json"))
                .unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(async { request.await.unwrap() }, async {
                let HandlerCommand::Request {
                    method,
                    params,
                    connection_epoch,
                    cancellation,
                    response_tx,
                    ..
                } = cmd_rx.recv().await.unwrap()
                else {
                    panic!("expected book subscribe request");
                };
                let params: Value = serde_json::from_str(params.expose_secret()).unwrap();
                response_tx
                    .send(Ok(serde_json::value::to_raw_value(&ack["result"]).unwrap()))
                    .unwrap();

                assert_eq!(method, methods::PUBLIC_SUBSCRIBE);
                assert_eq!(params, serde_json::json!({"channels": [channel]}));
                assert_eq!(connection_epoch, Some(2));
                assert!(!cancellation.unwrap().is_cancelled());
            },);
        })
        .await
        .unwrap();
    }

    #[rstest]
    #[case::confirmed(true)]
    #[case::still_subscribed(false)]
    #[tokio::test]
    async fn test_replay_ack_cannot_open_queued_book_replacement(#[case] confirmed: bool) {
        let tracker = BookSyncTracker::default();
        let channel = "orderbook.ETH-USDC.1.10";
        let now = Instant::now();
        tracker.record_subscription(channel, InstrumentId::from("ETH-USDC.DERIVE"));
        tracker.write(channel).unwrap().gate.open();
        assert!(tracker.record_snapshot(channel, 100, None, now));
        let recovery = tracker
            .recoveries(Duration::from_secs(1), now + Duration::from_secs(2))
            .pop()
            .unwrap()
            .2;
        assert!(recovery.begin_replacement());
        tracker.reset_on_reconnect(Duration::from_secs(10));
        let client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        )
        .with_book_sync(tracker.clone(), Duration::from_secs(10));
        let mut handle = client.subscription_handle();

        handle.rate_limiter = Arc::new(RequestLimiter::new(
            RateLimits::new(None, None),
            MonotonicClock,
        ));

        handle.connection_epoch.load().store(2, Ordering::Release);
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *handle.cmd_tx.write().await = cmd_tx;
        let lock = Arc::clone(&handle.subscription_lock);
        let guard = lock.lock().await;
        let request = handle.replace_book_gated(
            channel.to_owned(),
            CancellationToken::new(),
            &recovery,
            recovery.gate.clone(),
        );
        tokio::pin!(request);
        assert!(futures_util::poll!(&mut request).is_pending());
        let replay = tracker.write(channel).unwrap();
        replay.gate.open();
        drop(guard);
        let ack: Value =
            serde_json::from_str(include_str!("../../test_data/spot/ws_subscribe_ack.json"))
                .unwrap();

        let methods = if confirmed {
            &[methods::PUBLIC_UNSUBSCRIBE, methods::PUBLIC_SUBSCRIBE][..]
        } else {
            &[methods::PUBLIC_UNSUBSCRIBE][..]
        };

        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(request, async {
                for &method in methods {
                    let HandlerCommand::Request {
                        method: actual_method,
                        params,
                        connection_epoch,
                        cancellation,
                        response_tx,
                        ..
                    } = cmd_rx.recv().await.unwrap()
                    else {
                        panic!("expected book replacement request");
                    };
                    let current = tracker.write(channel).unwrap();
                    assert!(current.gate.lock().is_closed());
                    assert!(!tracker.record_snapshot(channel, 101, Some(&current.generation), now));
                    assert!(replay.generation.is_cancelled());
                    assert_eq!(actual_method, method);
                    assert_eq!(
                        serde_json::from_str::<Value>(params.expose_secret()).unwrap(),
                        serde_json::json!({"channels": [channel]}),
                    );
                    assert_eq!(connection_epoch, Some(2));
                    assert!(!cancellation.unwrap().is_cancelled());
                    let result = if method == methods::PUBLIC_SUBSCRIBE {
                        current.gate.open();
                        ack["result"].clone()
                    } else if confirmed {
                        serde_json::json!({"status": {channel: "ok"}, "remaining_subscriptions": []})
                    } else {
                        serde_json::json!({"status": {channel: "ok"}, "remaining_subscriptions": [channel]})
                    };
                    response_tx
                        .send(Ok(serde_json::value::to_raw_value(&result).unwrap()))
                        .unwrap();
                }
            })
        })
        .await
        .unwrap();

        if confirmed {
            outcome.unwrap();
            assert!(tracker.record_snapshot(channel, 101, None, now));
        } else {
            let Err(DeriveWsError::Subscription { details }) = outcome else {
                panic!("expected failed unsubscribe, was {outcome:?}");
            };

            assert_eq!(details, format!("{channel}: unsubscribe not confirmed"));
            assert!(cmd_rx.try_recv().is_err());
            assert!(handle.has_subscription(channel));
        }

        assert_eq!(recovery.is_accepted(), confirmed);
    }

    #[tokio::test]
    async fn test_expired_matching_reservation_has_local_failure_evidence() {
        let client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        let mut handle = client.execution_handle();
        tokio::time::pause();

        handle.rate_limiter = Arc::new(RequestLimiter::new(
            RateLimits::new(None, None),
            MonotonicClock,
        ));

        let quota = handle
            .rate_limiter
            .reserve_matching_ready(&Ustr::from("ETH-PERP"))
            .await;
        time::sleep(Duration::from_secs(DERIVE_RATE_WINDOW_SECS)).await;
        for _ in 0..DERIVE_RATE_WINDOW_SECS {
            handle
                .rate_limiter
                .await_class_ready(RateClass::Matching, None)
                .await;
        }

        let reservation = MatchingRateLimitReservation {
            method: methods::PRIVATE_ORDER,
            quota,
        };

        let error = handle.commit_matching_reservation(reservation).unwrap_err();

        assert!(matches!(error, DeriveWsError::RateLimited { .. }));
        assert!(should_retry_ws_error(&error));
        assert!(!is_fatal_ws_error(&error));
        assert!(!is_write_outcome_ambiguous_ws(&error));
    }

    #[rstest]
    fn test_replace_response_preserves_order_with_undecodable_trade() {
        let order: Value = serde_json::from_str(include_str!(
            "../../test_data/perps/http_order_eth_partially_filled.json"
        ))
        .unwrap();
        let trade: Value = serde_json::from_str(include_str!(
            "../../test_data/perps/http_private_trade_eth.json"
        ))
        .unwrap();
        let response = DeriveReplaceResponse::from_raw(
            &serde_json::value::to_raw_value(&serde_json::json!({
                "order": order,
                "trades": [{"trade_id": "bad-row"}, trade],
            }))
            .unwrap(),
        );
        let outcome = response
            .result
            .unwrap()
            .into_outcome("old-order", "alpha-strategy", 42, "ETH-PERP")
            .unwrap();

        let DeriveReplaceOutcome::Replaced(order) = outcome else {
            panic!("expected replaced outcome");
        };

        let trades = response.trades;
        assert_eq!(order.order_id, "abc-123");
        assert_eq!(order.label, "alpha-strategy");
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].trade_id, "trade-xyz");
        assert_eq!(trades[0].order_id, "order-abc");
    }

    const SESSION_KEY_HEX: &str =
        "0x2ae8be44db8a590d20bffbe3b6872df9b569147d3bf6801a35a28281a4816bbd";

    #[rstest]
    #[case(Value::Null)]
    #[case(serde_json::json!("bad-nonce"))]
    #[case(serde_json::json!("18446744073709551616"))]
    fn test_replace_response_preserves_financial_rows_with_invalid_order_nonce(
        #[case] nonce: Value,
    ) {
        let mut order: Value = serde_json::from_str(include_str!(
            "../../test_data/perps/http_order_eth_partially_filled.json"
        ))
        .unwrap();
        let trade: DeriveTrade = serde_json::from_str(include_str!(
            "../../test_data/perps/http_private_trade_eth.json"
        ))
        .unwrap();
        order["nonce"] = nonce;
        let response = DeriveReplaceResponse::from_raw(
            &serde_json::value::to_raw_value(
                &serde_json::json!({"order": order, "trades": [trade]}),
            )
            .unwrap(),
        );
        assert!(response.result.is_err());
        assert_eq!(
            serde_json::to_value(response.trades).unwrap(),
            serde_json::to_value(vec![trade]).unwrap()
        );
    }

    #[tokio::test]
    async fn test_http_and_websocket_share_matching_consumption() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/private/cancel",
                    post(|| async { Json(serde_json::json!({"result": true})) }),
                ),
            )
            .await
            .unwrap();
        });

        let wallet = "0x000000000000000000000000000000000000ab01";
        let http = DeriveHttpClient::with_credentials(
            format!("http://{address}"),
            DeriveCredentials::new(wallet, SESSION_KEY_HEX).unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
        let ws = DeriveWebSocketClient::with_credentials(
            Some(format!("ws://{address}/ws")),
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
            DeriveWsCredentials::new(wallet.to_ascii_uppercase(), SESSION_KEY_HEX).unwrap(),
            None,
            None,
        );

        for _ in 0..5 {
            let result: bool = http
                .send_private_once("private/cancel", &serde_json::json!({}))
                .await
                .unwrap();
            assert!(result);
        }

        server.abort();
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let params = serde_json::json!({});
        let rpc = WsRpc::new(&ws.rate_limiter, &cmd_tx, Duration::from_secs(1));
        let request = rpc.send_raw(
            methods::PRIVATE_CANCEL,
            &params,
            RequestRateLimit::Await(None),
            None,
        );
        tokio::pin!(request);
        assert!(futures_util::poll!(&mut request).is_pending());
        assert!(matches!(
            cmd_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    #[case::scoped(Some("ETH-PERP"), 0, 3, 50)]
    #[case::unscoped(None, -1, 5, 48)]
    #[tokio::test]
    async fn test_http_and_websocket_charge_label_cancel_budget_by_scope(
        #[case] instrument: Option<&str>,
        #[case] count: i64,
        #[case] matching_remaining: u32,
        #[case] endpoint_remaining: u32,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let result = serde_json::json!({"cancelled_orders": count});
        let response = serde_json::json!({"result": result});

        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/private/cancel_by_label",
                    post(move || async { Json(response) }),
                ),
            )
            .await
            .unwrap();
        });

        let wallet = "0x000000000000000000000000000000000000ab03";
        let http = DeriveHttpClient::with_credentials(
            format!("http://{address}"),
            DeriveCredentials::new(wallet, SESSION_KEY_HEX).unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
        let ws = DeriveWebSocketClient::with_credentials(
            Some(format!("ws://{address}/ws")),
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
            DeriveWsCredentials::new(wallet, SESSION_KEY_HEX).unwrap(),
            None,
            None,
        );
        let handle = ws.execution_handle();
        handle.auth_tracker.succeed();
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *handle.cmd_tx.write().await = cmd_tx;
        let mut params = DeriveCancelByLabelParams::new(42, "same-label");
        if let Some(name) = instrument {
            params = params.with_instrument_name(name);
        }

        let http_result = http.cancel_by_label(&params).await.unwrap();
        let cancel = handle.cancel_by_label(&params);
        tokio::pin!(cancel);
        assert!(futures_util::poll!(cancel.as_mut()).is_pending());

        let HandlerCommand::Request {
            method,
            response_tx,
            ..
        } = cmd_rx.try_recv().unwrap()
        else {
            panic!("expected a label cancel request");
        };

        assert_eq!(method, methods::PRIVATE_CANCEL_BY_LABEL);
        response_tx
            .send(Ok(serde_json::value::to_raw_value(&result).unwrap()))
            .unwrap();
        let ws_result = cancel.await.unwrap();
        server.abort();

        assert_eq!(http_result.cancelled_orders, count);
        assert_eq!(ws_result.cancelled_orders, count);

        for (class, remaining) in [
            (RateClass::Matching, matching_remaining),
            (RateClass::CancelByLabel, endpoint_remaining),
        ] {
            for _ in 0..remaining {
                assert_eq!(handle.rate_limiter.try_class_ready(class, None), Ok(0));
            }

            assert!(handle.rate_limiter.try_class_ready(class, None).is_err());
        }
    }

    #[tokio::test]
    async fn test_login_builds_auth_timestamp_after_public_quota_wait() {
        let rate_limiter = RequestLimiter::new(RateLimits::new(None, None), MonotonicClock);
        for _ in 0..25 {
            rate_limiter.await_public_ready().await;
        }

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();

        let captured = tokio::spawn(async move {
            let Some(HandlerCommand::Request {
                method,
                params,
                response_tx,
                ..
            }) = cmd_rx.recv().await
            else {
                panic!("login request must enqueue");
            };

            assert_eq!(method, methods::PUBLIC_LOGIN);
            let params: Value = serde_json::from_str(params.expose_secret()).unwrap();
            let timestamp: u64 = params["timestamp"].as_str().unwrap().parse().unwrap();
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis();
            response_tx
                .send(Ok(serde_json::value::to_raw_value(&serde_json::json!([
                    77
                ]))
                .unwrap()))
                .unwrap();
            now.saturating_sub(u128::from(timestamp))
        });

        let started = tokio::time::Instant::now();
        send_login_request(
            &rate_limiter,
            &cmd_tx,
            &DeriveWsCredentials::new(
                "0x000000000000000000000000000000000000ab02",
                SESSION_KEY_HEX,
            )
            .unwrap(),
            Duration::from_secs(1),
            0,
        )
        .await
        .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(4));
        assert!(
            captured.await.unwrap() < 1_000,
            "login timestamp must remain fresh after the pacing wait"
        );
    }

    #[rstest]
    fn test_unsubscribe_outcome_clears_successes_after_failure() {
        let failed = "ticker_slim.ETH-PERP.1000";
        let confirmed = "ticker_slim.BTC-PERP.1000";
        let subscriptions = SubscriptionState::new('.');
        for topic in [failed, confirmed] {
            subscriptions.mark_subscribe(topic);
            subscriptions.confirm_subscribe(topic);
            subscriptions.mark_unsubscribe(topic);
        }

        let channels = [
            DeriveWsChannel::from(failed),
            DeriveWsChannel::from(confirmed),
        ];

        let response = serde_json::from_value(serde_json::json!({
            "status": {failed: "denied", confirmed: "ok"},
            "remaining_subscriptions": [failed],
        }))
        .unwrap();

        let error = unsubscribe_outcome(&channels, &response, &subscriptions).unwrap_err();

        let DeriveWsError::Subscription { details } = error else {
            panic!("expected subscription failure, was {error:?}");
        };

        assert_eq!(details, format!("{failed}: denied"));
        assert_eq!(subscriptions.pending_unsubscribe_topics(), vec![failed]);
    }

    #[tokio::test]
    #[ignore = "requires Derive public testnet network access"]
    async fn test_live_testnet_unsubscribe_acknowledgement() {
        let mut ws = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        ws.connect().await.unwrap();
        let cmd_tx = ws.cmd_tx.read().await.clone();
        let params = serde_json::json!({"channels": ["ticker_slim.ETH-PERP.1000"]});
        let rpc = WsRpc::new(&ws.rate_limiter, &cmd_tx, Duration::from_secs(15));
        let subscribe = rpc
            .send_raw(
                methods::PUBLIC_SUBSCRIBE,
                &params,
                RequestRateLimit::Await(None),
                None,
            )
            .await;
        let unsubscribe = rpc
            .send_raw(
                methods::PUBLIC_UNSUBSCRIBE,
                &params,
                RequestRateLimit::Await(None),
                None,
            )
            .await;
        ws.subscribe_ticker("ETH-PERP", "1000").await.unwrap();
        assert!(
            ws.subscription_handle()
                .has_subscription("ticker_slim.ETH-PERP.1000")
        );
        ws.unsubscribe_ticker("ETH-PERP", "1000").await.unwrap();
        assert!(
            !ws.subscription_handle()
                .has_subscription("ticker_slim.ETH-PERP.1000")
        );
        assert!(ws.subscriptions.pending_unsubscribe_topics().is_empty());
        ws.disconnect().await.unwrap();
        let subscribe: Value = serde_json::from_str(subscribe.unwrap().get()).unwrap();
        let unsubscribe: Value = serde_json::from_str(unsubscribe.unwrap().get()).unwrap();
        println!("Public testnet subscribe acknowledgement: {subscribe}");
        println!("Public testnet unsubscribe acknowledgement: {unsubscribe}");
        assert_eq!(subscribe["status"]["ticker_slim.ETH-PERP.1000"], "ok");
        assert_eq!(unsubscribe["status"]["ticker_slim.ETH-PERP.1000"], "ok");
        assert_eq!(
            unsubscribe["remaining_subscriptions"],
            serde_json::json!([])
        );
    }

    #[tokio::test]
    #[ignore = "requires Derive testnet credentials and network access"]
    async fn test_live_testnet_request_budget_scopes() {
        let wallet = env::var("DERIVE_TESTNET_WALLET_ADDRESS").expect("testnet wallet configured");
        let key = env::var("DERIVE_TESTNET_SESSION_PRIVATE_KEY").expect("testnet key configured");
        let subaccount: u64 = env::var("DERIVE_TESTNET_SUBACCOUNT_ID")
            .expect("testnet subaccount configured")
            .parse()
            .unwrap();
        let http = DeriveHttpClient::with_credentials(
            REST_URL_TESTNET,
            DeriveCredentials::new(&wallet, &key).unwrap(),
            Some(15),
            None,
            None,
        )
        .unwrap();
        let mut ws = DeriveWebSocketClient::with_credentials(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
            DeriveWsCredentials::new(&wallet, &key).unwrap(),
            None,
            None,
        );
        ws.connect()
            .await
            .expect("testnet WebSocket login succeeds");
        let cmd_tx = ws.cmd_tx.read().await.clone();
        let before: Value = http
            .send_private("public/getRateLimits", &serde_json::json!({}))
            .await
            .expect("authenticated HTTP budget query succeeds");
        let rpc = WsRpc::new(&ws.rate_limiter, &cmd_tx, Duration::from_secs(15));
        let ws_limits = rpc
            .send_raw(
                "public/getRateLimits",
                &serde_json::json!({}),
                RequestRateLimit::Await(None),
                None,
            )
            .await
            .expect("authenticated WebSocket budget query succeeds");
        println!("Testnet authenticated HTTP budgets: {before}");
        println!(
            "Testnet authenticated WebSocket budgets: {}",
            ws_limits.get()
        );
        let label = format!("nautilus-pacing-{}", UUID4::new());

        for scoped in [true, false] {
            let mut params = serde_json::json!({"subaccount_id": subaccount, "label": label});
            if scoped {
                params["instrument_name"] = serde_json::json!("ETH-PERP");
            }

            let result: Value = http
                .send_private_once("private/cancel_by_label", &params)
                .await
                .expect("testnet cancellation of unique empty label succeeds");
            let budgets: Value = http
                .send_private("public/getRateLimits", &serde_json::json!({}))
                .await
                .unwrap();
            println!("Testnet cancel-by-label scoped={scoped}: {result}; budgets={budgets}");
            let ws_budgets = rpc
                .send_raw(
                    "public/getRateLimits",
                    &serde_json::json!({}),
                    RequestRateLimit::Await(None),
                    None,
                )
                .await
                .unwrap();
            println!(
                "Testnet wallet budgets after HTTP scoped={scoped}: {}",
                ws_budgets.get()
            );
        }

        let started = tokio::time::Instant::now();
        let name = Ustr::from("ETH-PERP");
        let params = serde_json::json!({"subaccount_id": subaccount, "label": label, "instrument_name": name});

        for _ in 0..6 {
            let result = rpc
                .send_raw(
                    methods::PRIVATE_CANCEL_BY_LABEL,
                    &params,
                    RequestRateLimit::Await(Some(name)),
                    None,
                )
                .await
                .expect("paced testnet WebSocket scoped cancellation succeeds");
            let result: Value = serde_json::from_str(result.get()).unwrap();
            assert_eq!(result["cancelled_orders"], 0);
        }

        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(1),
            "six same-instrument cancels must exceed the local five-token burst"
        );
        println!(
            "Testnet six scoped WebSocket cancellations pass with local pacing in {elapsed:?}"
        );
        let after = rpc
            .send_raw(
                "public/getRateLimits",
                &serde_json::json!({}),
                RequestRateLimit::Await(None),
                None,
            )
            .await
            .unwrap();
        println!(
            "Testnet wallet budgets after paced WebSocket requests: {}",
            after.get()
        );
        ws.disconnect().await.unwrap();
        ws.connect()
            .await
            .expect("testnet reconnect authenticates with preserved pacing state");
        ws.disconnect().await.unwrap();
    }

    #[rstest]
    fn test_public_client_defaults_to_environment_url() {
        let client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Mainnet,
            TransportBackend::default(),
            None,
        );

        assert_eq!(client.url(), "wss://api.derive.xyz/v3/ws");
        assert!(!client.is_authenticated());
        assert!(!client.is_active());
        assert_eq!(client.subscription_count(), 0);
    }

    #[tokio::test]
    async fn test_execution_auth_barrier_waits_for_authentication() {
        let client = DeriveWebSocketClient::with_credentials(
            None,
            DeriveEnvironment::Mainnet,
            TransportBackend::default(),
            None,
            DeriveWsCredentials::new(
                "0x000000000000000000000000000000000000aaaa",
                "0x2ae8be44db8a590d20bffbe3b6872df9b569147d3bf6801a35a28281a4816bbd",
            )
            .unwrap(),
            None,
            None,
        );
        let execution = client.execution_handle();
        let auth_tracker = execution.auth_tracker.clone();
        let _receiver = auth_tracker.begin();
        let tracker_for_task = auth_tracker.clone();

        get_runtime().spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            tracker_for_task.succeed();
        });

        execution
            .require_authenticated(methods::PRIVATE_ORDER)
            .await
            .expect("barrier should wait for successful authentication");
    }

    #[tokio::test]
    async fn test_execution_auth_barrier_fails_on_terminal_auth_failure() {
        let client = DeriveWebSocketClient::with_credentials(
            None,
            DeriveEnvironment::Mainnet,
            TransportBackend::default(),
            None,
            DeriveWsCredentials::new(
                "0x000000000000000000000000000000000000aaaa",
                "0x2ae8be44db8a590d20bffbe3b6872df9b569147d3bf6801a35a28281a4816bbd",
            )
            .unwrap(),
            None,
            None,
        );
        let execution = client.execution_handle();
        let _receiver = execution.auth_tracker.begin();
        execution.auth_tracker.fail("bad signature");

        let error = execution
            .require_authenticated(methods::PRIVATE_ORDER)
            .await
            .expect_err("terminal auth failure must reject private operations");

        assert!(matches!(error, DeriveWsError::Authentication { .. }));
    }

    #[tokio::test]
    async fn test_session_recovery_waits_for_newer_epoch() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        tx.send(3).unwrap();
        drop(tx);

        assert_eq!(next_recovery_epoch(&mut rx, 2).await, Some(3));
        assert_eq!(next_recovery_epoch(&mut rx, 3).await, None);
    }

    #[rstest]
    #[case::fatal_credentials(14026, 1)]
    #[case::invalid_login_parameters(-32602, 1)]
    #[case::standalone_retry_budget(9002, 3)]
    #[tokio::test(start_paused = true)]
    async fn test_session_recovery_errors_survive_socket_replacement(
        #[case] code: i64,
        #[case] attempts: u64,
    ) {
        let client = DeriveWebSocketClient::with_credentials(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
            DeriveWsCredentials::new(
                "0x000000000000000000000000000000000000aaaa",
                "0x2ae8be44db8a590d20bffbe3b6872df9b569147d3bf6801a35a28281a4816bbd",
            )
            .unwrap(),
            None,
            None,
        );
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (epoch_tx, mut epoch_rx) = tokio::sync::mpsc::unbounded_channel();

        let recovery = SessionRecovery {
            subscription: client.subscription_handle(),
            cmd_tx,
            auth_tracker: client.auth_tracker.clone(),
            authenticated_epoch: Arc::clone(&client.authenticated_epoch),
            connection_mode: Arc::new(AtomicU8::new(ConnectionMode::Active as u8)),
            connection_epoch: Arc::new(AtomicU64::new(1)),
            credentials: client.credentials.clone(),
            signal: Arc::clone(&client.signal),
            reconnect_coverage: None,
            reconnect_handle: None,
        };

        let replies = async {
            for epoch in 1..=attempts {
                let HandlerCommand::Request {
                    method,
                    response_tx,
                    ..
                } = cmd_rx.recv().await.unwrap()
                else {
                    panic!("expected recovery login request")
                };

                assert_eq!(method, methods::PUBLIC_LOGIN);

                recovery
                    .connection_mode
                    .store(ConnectionMode::Reconnect as u8, Ordering::Release);
                response_tx
                    .send(Err(DeriveWsError::JsonRpc {
                        code,
                        message: "login rejected".to_string(),
                        data: None,
                    }))
                    .unwrap();

                if epoch < attempts {
                    recovery
                        .connection_epoch
                        .store(epoch + 1, Ordering::Release);
                    recovery
                        .connection_mode
                        .store(ConnectionMode::Active as u8, Ordering::Release);
                    epoch_tx.send(epoch + 1).unwrap();
                }
            }
        };

        let (result, ()) = time::timeout(Duration::from_secs(5), async {
            tokio::join!(recovery.recover_until_current(&mut epoch_rx, 1), replies)
        })
        .await
        .expect("recovery error must terminate without waiting for another transport");

        assert!(
            matches!(result, Err(DeriveWsError::JsonRpc { code: actual, .. }) if actual == code)
        );
        assert!(recovery.subscription.subscription_lock.try_lock().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_initial_subscription_times_out_waiting_for_session_recovery() {
        let mut client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        client.set_request_timeout(Duration::from_secs(1));
        let _recovery = client.subscription_lock.lock().await;

        let error = client
            .subscribe_initial_channels(vec![DeriveWsChannel::orders(42)])
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            DeriveWsError::Timeout { method } if method == methods::PUBLIC_SUBSCRIBE
        ));
    }

    #[rstest]
    fn test_testnet_client_routes_to_v3_url() {
        let client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        assert_eq!(client.url(), "wss://testnet.api.derive.xyz/v3/ws");
    }

    #[rstest]
    fn test_credentials_constructor_parses_session_key() {
        let creds = DeriveWsCredentials::new(
            "0x000000000000000000000000000000000000aaaa",
            "0x2ae8be44db8a590d20bffbe3b6872df9b569147d3bf6801a35a28281a4816bbd",
        )
        .unwrap();
        assert!(creds.wallet_address.starts_with("0x"));
        let client = DeriveWebSocketClient::with_credentials(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
            creds,
            None,
            None,
        );
        assert_eq!(client.url(), "wss://testnet.api.derive.xyz/v3/ws");
        assert!(!client.is_authenticated());
    }

    #[rstest]
    fn test_credentials_debug_redacts_signer() {
        let creds = DeriveWsCredentials::new(
            "0xWALLET",
            "0x2ae8be44db8a590d20bffbe3b6872df9b569147d3bf6801a35a28281a4816bbd",
        )
        .unwrap();
        let debug = format!("{creds:?}");
        assert!(debug.contains("redacted"));
        assert!(debug.contains("0xWALLET"));
        assert!(!debug.contains("2ae8be44"));
    }

    #[rstest]
    fn test_credentials_constructor_rejects_invalid_session_key() {
        let err = DeriveWsCredentials::new("0xWALLET", "not-a-hex-key").unwrap_err();
        assert!(err.to_string().contains("invalid session key"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_raw_closed_command_queue_is_definitive() {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        drop(cmd_rx);
        let rate_limiter: WsRateLimiter =
            RequestLimiter::new(RateLimits::new(None, None), MonotonicClock);
        let rpc = WsRpc::new(&rate_limiter, &cmd_tx, Duration::from_millis(50));
        let error: DeriveWsError = rpc
            .send_raw(
                methods::PRIVATE_REPLACE,
                &serde_json::json!({}),
                RequestRateLimit::Await(None),
                None,
            )
            .await
            .unwrap_err()
            .into();
        assert!(matches!(error, DeriveWsError::NotConnected));
        assert!(!is_write_outcome_ambiguous_ws(&error));
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_raw_times_out_when_no_response_arrives() {
        // Keep the receiver alive so the request enqueues, but never reply: the
        // bounded await must surface a Timeout rather than hang forever.
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let rate_limiter: WsRateLimiter =
            RequestLimiter::new(RateLimits::new(None, None), MonotonicClock);
        let rpc = WsRpc::new(&rate_limiter, &cmd_tx, Duration::from_millis(50));
        let err: DeriveWsError = rpc
            .send_raw(
                methods::PRIVATE_ORDER,
                &serde_json::json!({}),
                RequestRateLimit::Await(None),
                None,
            )
            .await
            .expect_err("must time out")
            .into();

        match err {
            DeriveWsError::Timeout { method } => assert_eq!(method, methods::PRIVATE_ORDER),
            other => panic!("expected Timeout, was {other:?}"),
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_request_typed_rejects_null_result() {
        // `private/order` and `private/replace` always return a populated
        // object on success; a null result is a protocol violation that must
        // surface as a serde error (classified ambiguous by the exec client).
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        tokio::spawn(async move {
            if let Some(HandlerCommand::Request { response_tx, .. }) = cmd_rx.recv().await {
                let _ = response_tx.send(Ok(RawValue::NULL.to_owned()));
            }
        });

        let rate_limiter: WsRateLimiter =
            RequestLimiter::new(RateLimits::new(None, None), MonotonicClock);
        let rpc = WsRpc::new(&rate_limiter, &cmd_tx, Duration::from_secs(1));
        let result: Result<DeriveOrderResult> = rpc
            .send_typed(
                methods::PRIVATE_ORDER,
                &serde_json::json!({}),
                RequestRateLimit::Await(None),
                None,
            )
            .await
            .map_err(Into::into);
        assert!(matches!(result, Err(DeriveWsError::Serde(_))));
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_default_decodes_null_result_as_default() {
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();

        tokio::spawn(async move {
            if let Some(HandlerCommand::Request { response_tx, .. }) = cmd_rx.recv().await {
                let _ = response_tx.send(Ok(RawValue::NULL.to_owned()));
            }
        });

        let rate_limiter: WsRateLimiter =
            RequestLimiter::new(RateLimits::new(None, None), MonotonicClock);
        let rpc = WsRpc::new(&rate_limiter, &cmd_tx, Duration::from_secs(1));
        let result: Vec<String> = rpc
            .send_default(
                methods::PRIVATE_CANCEL_ALL,
                &serde_json::json!({}),
                RequestRateLimit::Await(None),
                None,
            )
            .await
            .unwrap();
        assert!(result.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_authenticate_session_fails_when_connection_epoch_changes_mid_login() {
        let client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let mode = Arc::new(AtomicU8::new(ConnectionMode::Active as u8));
        let epoch = Arc::new(AtomicU64::new(7));
        let creds = DeriveWsCredentials::new(
            "0x000000000000000000000000000000000000ab02",
            SESSION_KEY_HEX,
        )
        .unwrap();

        let epoch_mover = Arc::clone(&epoch);

        tokio::spawn(async move {
            if let Some(HandlerCommand::Request { response_tx, .. }) = cmd_rx.recv().await {
                epoch_mover.store(8, Ordering::Release);
                let _ =
                    response_tx.send(Ok(serde_json::value::to_raw_value(&serde_json::json!([
                        42
                    ]))
                    .unwrap()));
            }
        });

        let err = client
            .authenticate_session(&cmd_tx, &mode, &epoch, &creds)
            .await
            .expect_err("stale epoch must fail session authentication");
        assert!(
            matches!(&err, DeriveWsError::Transport(msg) if msg.contains("connection changed")),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            client.authenticated_epoch.load(Ordering::Acquire),
            UNAUTHENTICATED_CONNECTION_EPOCH
        );
        assert!(!client.auth_tracker.is_authenticated());
    }

    #[rstest]
    #[tokio::test]
    async fn test_disconnect_reports_failed_worker_and_deregisters_socket_control() {
        let registry = SocketReconnectRegistry::default();
        let client_id = ClientId::from("DERIVE");
        let endpoint = "derive-teardown-failure";
        let control = SocketControl::with_registry(client_id, None, endpoint, &registry);
        let _sink = control.sink();
        control.register(|| SocketReconnectRequestOutcome::Accepted);
        assert!(registry.handle(client_id, Ustr::from(endpoint)).is_some());

        let mut client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        )
        .with_socket_control(control);

        client
            .task_handle
            .spawn(async {
                panic!("simulated handler panic");
            })
            .unwrap();

        let err = client
            .disconnect()
            .await
            .expect_err("panicking handler must surface as teardown error");
        assert!(
            matches!(&err, DeriveWsError::Transport(msg) if msg.contains("WebSocket handler task failed")),
            "unexpected teardown error: {err:?}"
        );
        assert!(registry.handle(client_id, Ustr::from(endpoint)).is_none());
        assert!(client.shutdown_errors.is_empty());
        assert!(client.disconnect().await.is_ok());
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_disconnect_deregisters_socket_control_on_incomplete_teardown() {
        let registry = SocketReconnectRegistry::default();
        let client_id = ClientId::from("DERIVE");
        let endpoint = "derive-teardown-incomplete";
        let control = SocketControl::with_registry(client_id, None, endpoint, &registry);
        let _sink = control.sink();
        control.register(|| SocketReconnectRequestOutcome::Accepted);
        assert!(registry.handle(client_id, Ustr::from(endpoint)).is_some());

        let mut client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        )
        .with_socket_control(control);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        client
            .task_handle
            .spawn(async move {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
            })
            .unwrap();

        entered_rx.await.unwrap();

        let err = client
            .disconnect()
            .await
            .expect_err("stalled handler must surface incomplete teardown error");
        assert!(
            matches!(&err, DeriveWsError::Transport(msg) if msg.contains("WebSocket handler task did not stop after abort")),
            "unexpected teardown error: {err:?}"
        );
        assert!(registry.handle(client_id, Ustr::from(endpoint)).is_none());
        assert!(client.shutdown_errors.is_empty());

        let _ = release_tx.send(());
    }

    #[rstest]
    #[tokio::test]
    async fn test_prepare_reserved_dispatch_skips_before_enqueue_when_unauthenticated() {
        let client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        let handle = client.execution_handle();
        let rate_limiter: WsRateLimiter =
            RequestLimiter::new(RateLimits::new(None, None), MonotonicClock);

        let reservation = MatchingRateLimitReservation {
            method: methods::PRIVATE_ORDER,
            quota: rate_limiter
                .reserve_matching_ready(&Ustr::from("ETH-PERP"))
                .await,
        };

        let params = DeriveOrderParams {
            envelope: DeriveSignedEnvelope {
                subaccount_id: 42,
                nonce: 1,
                signer: "0xsigner".to_string(),
                signature_expiry_sec: 1_700_000_000,
                signature: "0x00".into(),
            },
            instrument_name: "ETH-PERP".into(),
            direction: DeriveOrderSide::Buy,
            order_type: DeriveOrderType::Limit,
            time_in_force: DeriveTimeInForce::Gtc,
            limit_price: Decimal::ONE,
            amount: Decimal::ONE,
            max_fee: Decimal::ONE,
            label: "unauth-test".to_string(),
            referral_code: "nautilus".to_string(),
            reduce_only: None,
            mmp: None,
            trigger_price: None,
            trigger_price_type: None,
            trigger_type: None,
        };

        let invoked = AtomicBool::new(false);
        let err = handle
            .submit_order_after_rate_limit(&params, reservation, || {
                invoked.store(true, Ordering::Release);
            })
            .await
            .expect_err("unauthenticated submit must fail");

        assert!(matches!(
            err,
            RequestFailure::WebSocket(DeriveWsError::Authentication { .. })
        ));
        assert!(
            !invoked.load(Ordering::Acquire),
            "before_enqueue must not run when authentication fails"
        );
    }

    #[tokio::test]
    async fn test_unsubscribe_revalidates_ownership_after_waiting_for_subscription_lock() {
        let client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        let handle = client.subscription_handle();
        let channel = "ticker_slim.ETH-PERP.1000";
        handle.subscriptions.mark_subscribe(channel);
        handle.subscriptions.confirm_subscribe(channel);
        let mut channels = vec![channel.to_string()];
        let ownership = AtomicBool::new(false);
        let subscription = handle.subscription_lock.lock().await;
        let unsubscribe = handle
            .unsubscribe_ownerless_channels(&mut channels, |_| ownership.load(Ordering::Relaxed));
        tokio::pin!(unsubscribe);
        assert!(futures_util::poll!(unsubscribe.as_mut()).is_pending());

        ownership.store(true, Ordering::Relaxed);
        drop(subscription);
        unsubscribe.await.unwrap();

        assert!(handle.has_subscription(channel));
    }

    #[rstest]
    #[case::pending(false)]
    #[case::fired_during_pacing(true)]
    #[tokio::test]
    async fn test_trigger_cancel_selects_endpoint_after_pacing(
        #[case] fires: bool,
        #[values(false, true)] check_binding: bool,
    ) {
        let client = DeriveWebSocketClient::new(
            None,
            DeriveEnvironment::Testnet,
            TransportBackend::default(),
            None,
        );

        let mut handle = client.execution_handle();
        handle.auth_tracker.succeed();

        handle.rate_limiter = Arc::new(RequestLimiter::new(
            RateLimits::new(None, None),
            MonotonicClock,
        ));

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *handle.cmd_tx.write().await = cmd_tx;
        for _ in 0..crate::common::rate_limit::DERIVE_WEBSOCKET_NON_MATCHING_TPS
            * crate::common::rate_limit::DERIVE_RATE_BURST_MULTIPLIER
        {
            handle
                .rate_limiter
                .try_class_ready(RateClass::NonMatching, None)
                .unwrap();
        }

        assert!(
            handle
                .rate_limiter
                .try_class_ready(RateClass::NonMatching, None)
                .is_err()
        );
        let active = AtomicBool::new(false);
        let trigger = DeriveCancelTriggerOrderParams::new(42, "paced-trigger");
        let regular = DeriveCancelParams::new(42, "ETH-PERP", "paced-trigger");

        let cancel = async {
            if check_binding {
                handle
                    .cancel_bound_order(&regular, Some(&trigger), 2, |is_trigger| {
                        if is_trigger && active.load(Ordering::Acquire) {
                            BoundCancelAdmission::Activated
                        } else {
                            BoundCancelAdmission::Send(())
                        }
                    })
                    .await
            } else {
                handle
                    .cancel_trigger_order_current(&trigger, &regular, || {
                        active.load(Ordering::Acquire)
                    })
                    .await
            }
        };

        tokio::pin!(cancel);
        assert!(futures_util::poll!(cancel.as_mut()).is_pending());
        assert!(cmd_rx.try_recv().is_err());
        active.store(fires, Ordering::Release);
        let mut canceled: DeriveOrder = serde_json::from_str(include_str!(
            "../../test_data/perps/http_order_eth_partially_filled.json"
        ))
        .unwrap();
        canceled.order_id = "paced-trigger".into();
        canceled.order_status = crate::common::enums::DeriveOrderStatus::Cancelled;
        canceled.filled_amount = rust_decimal::Decimal::ZERO;
        canceled.average_price = rust_decimal::Decimal::ZERO;
        let expected = (!fires).then_some(canceled);

        let response = async {
            let HandlerCommand::Request {
                method,
                params,
                connection_epoch,
                response_tx,
                ..
            } = cmd_rx.recv().await.unwrap()
            else {
                panic!("expected one cancel request")
            };

            let params: Value = serde_json::from_str(params.expose_secret()).unwrap();

            let expected_method = if fires {
                methods::PRIVATE_CANCEL
            } else {
                methods::PRIVATE_CANCEL_TRIGGER_ORDER
            };

            assert_eq!(method, expected_method);
            assert_eq!(connection_epoch, check_binding.then_some(2));
            assert_eq!(params["subaccount_id"], serde_json::json!(42));
            assert_eq!(params["order_id"], serde_json::json!("paced-trigger"));
            assert_eq!(
                params.get("instrument_name"),
                fires
                    .then_some(&regular.instrument_name)
                    .map(|name| serde_json::json!(name))
                    .as_ref()
            );
            response_tx
                .send(Ok(serde_json::value::to_raw_value(&expected).unwrap()))
                .unwrap();
        };

        let (result, ()) = tokio::join!(cancel, response);
        assert_eq!(
            serde_json::to_value(result.unwrap()).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert!(cmd_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_reserved_send_does_not_wait_for_or_consume_second_quota_cell() {
        let rate_limiter: WsRateLimiter =
            RequestLimiter::new(RateLimits::new(None, None), MonotonicClock);

        for _ in 0..5 {
            rate_limiter
                .try_class_ready(RateClass::Matching, None)
                .expect("reservation consumes the matching window");
        }

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        tokio::spawn(async move {
            if let Some(HandlerCommand::Request { response_tx, .. }) = cmd_rx.recv().await {
                let _ = response_tx.send(Ok(serde_json::value::to_raw_value(
                    &serde_json::json!({"accepted": true}),
                )
                .unwrap()));
            }
        });

        let rpc = WsRpc::new(&rate_limiter, &cmd_tx, Duration::from_secs(1));
        let response = tokio::time::timeout(
            Duration::from_millis(100),
            rpc.send_raw(
                methods::PRIVATE_ORDER,
                &serde_json::json!({}),
                RequestRateLimit::Reserved,
                None,
            ),
        )
        .await
        .expect("reserved send must not wait for quota")
        .expect("reserved send succeeds");

        assert_eq!(
            serde_json::from_str::<Value>(response.get()).unwrap(),
            serde_json::json!({"accepted": true}),
        );
        assert!(
            rate_limiter
                .try_class_ready(RateClass::Matching, None)
                .is_err(),
            "reserved send must not consume a second cell",
        );
    }
}
