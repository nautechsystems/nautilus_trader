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

//! WebSocket client for the Deribit API.
//!
//! The [`DeribitWebSocketClient`] provides connectivity to Deribit's WebSocket API using
//! JSON-RPC 2.0. It supports subscribing to market data channels including trades, order books,
//! and tickers.

use std::{
    fmt::Debug,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use arc_swap::ArcSwap;
use futures_util::{FutureExt, Stream, StreamExt, stream::FuturesUnordered};
use nautilus_common::{enums::LogColor, log_debug};
use nautilus_core::{
    AtomicMap, AtomicSet, UUID4, env::get_or_env_var_opt, string::secret::SecretString,
    time::get_atomic_clock_realtime,
};
use nautilus_live::{SocketControl, book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS, task::TaskGroup};
use nautilus_model::{
    data::BarType,
    enums::OrderSide,
    identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, TraderId},
    instruments::{Instrument, InstrumentAny},
    reports::{FillReport, OrderStatusReport},
};
use nautilus_network::{
    ConnectionUrl,
    error::SendError,
    http::create_standard_nautilus_headers,
    mode::ConnectionMode,
    ratelimiter::quota::Quota,
    websocket::{
        AuthTracker, SubscriptionState, TransportBackend, WebSocketClient, WebSocketConfig,
        channel_epoch_message_handler, channel_message_handler, split_topic,
    },
};
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    auth::{AuthState, enqueue_auth_request, enqueue_refresh_after_delay},
    enums::{DeribitUpdateInterval, DeribitWsChannel},
    error::{DeribitWsError, DeribitWsResult},
    handler::{
        CommandSender, DeribitWsFeedHandler, HandlerCommand, PrivateAuthentication, SocketCommands,
        SocketMessages,
    },
    messages::{
        DeribitCancelAllByInstrumentParams, DeribitCancelParams, DeribitEditParams,
        DeribitOrderParams, NautilusWsMessage,
    },
};
use crate::{
    common::{
        capabilities,
        consts::{
            DERIBIT_BOOK_DEFAULT_DEPTH, DERIBIT_TESTNET_WS_URL, DERIBIT_WS_HEARTBEAT_SECS,
            DERIBIT_WS_ORDER_KEY, DERIBIT_WS_ORDER_QUOTA, DERIBIT_WS_SUBSCRIPTION_KEY,
            DERIBIT_WS_SUBSCRIPTION_QUOTA, DERIBIT_WS_URL,
        },
        credential::{Credential, credential_env_vars},
        enums::DeribitEnvironment,
        parse::{bar_spec_to_resolution, ensure_supported_bar_price_type},
    },
    config::validate_heartbeat_interval,
};

/// Authentication timeout in seconds.
const AUTHENTICATION_TIMEOUT_SECS: u64 = 30;

/// Timeout in seconds for an already-started transport to become active.
pub(crate) const TRANSPORT_ACTIVE_TIMEOUT_SECS: f64 = 10.0;

const USER_ORDERS_CHANNEL: &str = "user.orders.any.any.raw";
const USER_TRADES_CHANNEL: &str = "user.trades.any.any.raw";
const USER_PORTFOLIO_CHANNEL: &str = "user.portfolio.any";

#[derive(Clone)]
struct PrivateSession {
    transport_epoch: Arc<AtomicU64>,
    authentication: tokio::sync::watch::Receiver<PrivateAuthentication>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrivateSubmitEpoch {
    Authenticated(u64),
    Pending(u64),
}

/// WebSocket client for connecting to Deribit.
#[derive(Clone)]
pub struct DeribitWebSocketClient {
    url: ConnectionUrl,
    environment: DeribitEnvironment,
    heartbeat_interval: Option<u64>,
    auth_timeout_secs: u64,
    credential: Option<Credential>,
    auth_state: Arc<tokio::sync::RwLock<Option<AuthState>>>,
    signal: Arc<AtomicBool>,
    connection_mode: Arc<ArcSwap<AtomicU8>>,
    private_session: Option<PrivateSession>,
    auth_tracker: AuthTracker,
    cmd_tx: Arc<RwLock<CommandSender>>,
    out_rx: Option<Arc<tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>>>,
    handler_tasks: Arc<TaskGroup>,
    connect_lock: Arc<tokio::sync::Mutex<()>>,
    subscriptions_state: SubscriptionState,
    subscriptions_lock: Arc<Mutex<()>>,
    instruments_cache: Arc<AtomicMap<Ustr, InstrumentAny>>,
    option_greeks_subs: Arc<AtomicSet<InstrumentId>>,
    mark_price_subs: Arc<AtomicSet<InstrumentId>>,
    index_price_subs: Arc<AtomicSet<InstrumentId>>,
    book_depth_subs: Arc<tokio::sync::Mutex<SubscriptionState>>,
    book_snapshot_timeout_secs: u64,
    book_stale_threshold_secs: u64,
    cancellation_token: CancellationToken,
    account_id: Option<AccountId>,
    portfolio_for_execution: bool,
    bars_timestamp_on_close: bool,
    subscribe_errors: Arc<Mutex<Vec<String>>>,
    transport_backend: TransportBackend,
    proxy_url: Option<SecretString>,
    socket_control: Option<SocketControl>,
}

impl Debug for DeribitWebSocketClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(DeribitWebSocketClient))
            .field("url", &self.url)
            .field("environment", &self.environment)
            .field("has_credentials", &self.credential.is_some())
            .field("is_authenticated", &self.auth_tracker.is_authenticated())
            .field(
                "has_auth_state",
                &self.auth_state.try_read().is_ok_and(|s| s.is_some()),
            )
            .field("heartbeat_interval", &self.heartbeat_interval)
            .finish_non_exhaustive()
    }
}

impl DeribitWebSocketClient {
    /// Creates a new [`DeribitWebSocketClient`] instance.
    ///
    /// Falls back to environment variables if credentials are not provided.
    ///
    /// # Errors
    ///
    /// Returns an error if the heartbeat interval is outside [10, 300] seconds or only one of
    /// `api_key` or `api_secret` is provided.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        url: Option<String>,
        api_key: Option<String>,
        api_secret: Option<String>,
        heartbeat_interval: u64,
        auth_timeout_secs: Option<u64>,
        environment: DeribitEnvironment,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        Self::new_inner(
            url,
            api_key,
            api_secret,
            heartbeat_interval,
            auth_timeout_secs,
            environment,
            true,
            transport_backend,
            proxy_url,
        )
    }

    /// Internal constructor with control over environment variable fallback.
    #[expect(clippy::too_many_arguments)]
    fn new_inner(
        url: Option<String>,
        api_key: Option<String>,
        api_secret: Option<String>,
        heartbeat_interval: u64,
        auth_timeout_secs: Option<u64>,
        environment: DeribitEnvironment,
        env_fallback: bool,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        validate_heartbeat_interval(heartbeat_interval)?;

        let url = url.unwrap_or_else(|| match environment {
            DeribitEnvironment::Testnet => DERIBIT_TESTNET_WS_URL.to_string(),
            DeribitEnvironment::Mainnet => DERIBIT_WS_URL.to_string(),
        });

        // Resolve credential from config or environment variables (if env_fallback is true)
        let credential =
            Credential::resolve_with_env_fallback(api_key, api_secret, environment, env_fallback)?;

        if credential.is_some() {
            log::debug!("Credentials loaded ({environment})");
        } else {
            log::debug!("No credentials configured - unauthenticated mode");
        }

        let signal = Arc::new(AtomicBool::new(false));
        let subscriptions_state = SubscriptionState::new('.');

        Ok(Self {
            url: url.into(),
            environment,
            heartbeat_interval: Some(heartbeat_interval),
            auth_timeout_secs: auth_timeout_secs.unwrap_or(AUTHENTICATION_TIMEOUT_SECS),
            credential,
            auth_state: Arc::new(tokio::sync::RwLock::new(None)),
            signal,
            connection_mode: Arc::new(ArcSwap::from_pointee(AtomicU8::new(
                ConnectionMode::Closed.as_u8(),
            ))),
            private_session: None,
            auth_tracker: AuthTracker::new(),
            cmd_tx: {
                let (tx, _) = tokio::sync::mpsc::unbounded_channel();
                Arc::new(RwLock::new(CommandSender::Unscoped(tx)))
            },
            out_rx: None,
            handler_tasks: Arc::new(TaskGroup::new()),
            connect_lock: Arc::new(tokio::sync::Mutex::new(())),
            subscriptions_state,
            subscriptions_lock: Arc::new(Mutex::new(())),
            instruments_cache: Arc::new(AtomicMap::new()),
            option_greeks_subs: Arc::new(AtomicSet::new()),
            mark_price_subs: Arc::new(AtomicSet::new()),
            index_price_subs: Arc::new(AtomicSet::new()),
            book_depth_subs: Arc::new(tokio::sync::Mutex::new(SubscriptionState::new('.'))),
            book_snapshot_timeout_secs: DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS,
            book_stale_threshold_secs: 120,
            cancellation_token: CancellationToken::new(),
            account_id: None,
            portfolio_for_execution: false,
            bars_timestamp_on_close: true,
            subscribe_errors: Arc::new(Mutex::new(Vec::new())),
            transport_backend,
            proxy_url: proxy_url.map(SecretString::from),
            socket_control: None,
        })
    }

    pub(crate) fn begin_shutdown(&self) {
        self.signal.store(true, Ordering::Relaxed);
        self.handler_tasks.begin_shutdown();
        self.cancellation_token.cancel();
    }

    pub(crate) fn with_portfolio_for_execution(mut self, enabled: bool) -> Self {
        self.portfolio_for_execution = enabled;
        self
    }

    /// Configures socket state reporting and reconnect control.
    #[must_use]
    pub fn with_socket_control(mut self, control: SocketControl) -> Self {
        self.socket_control = Some(control);
        self
    }

    /// Configures the order book snapshot and stale-feed timers, in seconds.
    ///
    /// A zero value disables the corresponding timer.
    #[must_use]
    pub fn with_book_timeouts(
        mut self,
        snapshot_timeout_secs: u64,
        stale_threshold_secs: u64,
    ) -> Self {
        self.book_snapshot_timeout_secs = snapshot_timeout_secs;
        self.book_stale_threshold_secs = stale_threshold_secs;
        self
    }

    /// Creates a new public (unauthenticated) client.
    ///
    /// Does NOT fall back to environment variables for credentials.
    ///
    /// # Errors
    ///
    /// Returns an error if initialization fails.
    pub fn new_public(
        environment: DeribitEnvironment,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        Self::new_inner(
            None,
            None,
            None,
            DERIBIT_WS_HEARTBEAT_SECS,
            None,
            environment,
            false,
            TransportBackend::default(),
            proxy_url,
        )
    }

    /// Creates an unauthenticated client with a custom URL.
    ///
    /// Does NOT fall back to environment variables for credentials.
    /// Useful for testing against mock servers.
    ///
    /// # Errors
    ///
    /// Returns an error if the heartbeat interval is outside [10, 300] seconds.
    pub fn new_unauthenticated(
        url: Option<String>,
        heartbeat_interval: u64,
        environment: DeribitEnvironment,
    ) -> anyhow::Result<Self> {
        Self::new_inner(
            url,
            None,
            None,
            heartbeat_interval,
            None,
            environment,
            false,
            TransportBackend::default(),
            None,
        )
    }

    /// Creates an authenticated client with credentials.
    ///
    /// Resolves each credential from the provided argument first, falling back
    /// to the environment variable for the given `environment`:
    /// - Testnet: `DERIBIT_TESTNET_API_KEY` and `DERIBIT_TESTNET_API_SECRET`
    /// - Mainnet: `DERIBIT_API_KEY` and `DERIBIT_API_SECRET`
    ///
    /// # Errors
    ///
    /// Returns an error if neither the argument nor the environment variable
    /// provides a credential.
    pub fn with_credentials(
        environment: DeribitEnvironment,
        api_key: Option<String>,
        api_secret: Option<String>,
        auth_timeout_secs: Option<u64>,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        let (key_env, secret_env) = credential_env_vars(environment);

        let api_key = get_or_env_var_opt(api_key, key_env)
            .ok_or_else(|| anyhow::anyhow!("Missing environment variable: {key_env}"))?;
        let api_secret = get_or_env_var_opt(api_secret, secret_env)
            .ok_or_else(|| anyhow::anyhow!("Missing environment variable: {secret_env}"))?;

        Self::new(
            None,
            Some(api_key),
            Some(api_secret),
            DERIBIT_WS_HEARTBEAT_SECS,
            auth_timeout_secs,
            environment,
            TransportBackend::default(),
            proxy_url,
        )
    }

    /// Returns the current connection mode.
    fn connection_mode(&self) -> ConnectionMode {
        ConnectionMode::from_atomic(&self.connection_mode.load())
    }

    /// Returns whether the client is actively connected.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.connection_mode() == ConnectionMode::Active
    }

    /// Returns the WebSocket URL.
    #[must_use]
    pub fn url(&self) -> &str {
        self.url.expose()
    }

    /// Returns the environment for this client.
    #[must_use]
    pub fn environment(&self) -> DeribitEnvironment {
        self.environment
    }

    /// Returns whether the client is closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        let mode = self.connection_mode();
        mode == ConnectionMode::Disconnect || mode == ConnectionMode::Closed
    }

    /// Cancel all pending WebSocket requests.
    pub fn cancel_all_requests(&self) {
        self.cancellation_token.cancel();
    }

    /// Returns the cancellation token for this client.
    #[must_use]
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    pub(crate) fn is_session_ready(&self) -> bool {
        if !self.is_active() || self.signal.load(Ordering::Relaxed) {
            return false;
        }

        let Some(session) = &self.private_session else {
            return !self.has_credentials() && self.account_id.is_none();
        };

        let epoch = session.transport_epoch.load(Ordering::Acquire);
        let authenticated =
            *session.authentication.borrow() == PrivateAuthentication::Authenticated(epoch);

        authenticated
            && self.is_authenticated()
            && (self.account_id.is_none() || self.private_subscriptions_confirmed())
            && self.is_active()
            && session.transport_epoch.load(Ordering::Acquire) == epoch
    }

    pub(crate) async fn await_session_ready(&self) -> DeribitWsResult<()> {
        let timeout = Duration::from_secs_f64(TRANSPORT_ACTIVE_TIMEOUT_SECS);
        let deadline = tokio::time::Instant::now() + timeout;
        let timed_out =
            || DeribitWsError::Timeout("WebSocket session did not become ready".to_string());

        tokio::time::timeout_at(deadline, async {
            while !self.is_session_ready() {
                if self.is_closed() || self.signal.load(Ordering::Relaxed) {
                    return Err(DeribitWsError::NotConnected);
                }

                if self.private_session.as_ref().is_some_and(|session| {
                    let epoch = session.transport_epoch.load(Ordering::Acquire);
                    let failed =
                        *session.authentication.borrow() == PrivateAuthentication::Failed(epoch);

                    failed
                        && self.is_active()
                        && session.transport_epoch.load(Ordering::Acquire) == epoch
                }) {
                    return Err(DeribitWsError::Authentication(
                        "WebSocket re-authentication failed".to_string(),
                    ));
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            if tokio::time::Instant::now() >= deadline {
                Err(timed_out())
            } else {
                Ok(())
            }
        })
        .await
        .map_err(|_| timed_out())?
    }

    fn private_subscriptions_confirmed(&self) -> bool {
        let confirmed = self.subscriptions_state.confirmed();
        [
            USER_ORDERS_CHANNEL,
            USER_TRADES_CHANNEL,
            USER_PORTFOLIO_CHANNEL,
        ]
        .into_iter()
        .all(|topic| {
            let (channel, symbol) = split_topic(topic, self.subscriptions_state.delimiter());
            confirmed
                .get(&Ustr::from(channel))
                .is_some_and(|symbols| symbols.contains(&Ustr::from(symbol.unwrap_or_default())))
        })
    }

    /// Waits until the client is active or timeout expires.
    ///
    /// # Errors
    ///
    /// Returns an error if the timeout expires before the client becomes active.
    pub async fn wait_until_active(&self, timeout_secs: f64) -> DeribitWsResult<()> {
        let timeout = tokio::time::Duration::from_secs_f64(timeout_secs);

        tokio::time::timeout(timeout, async {
            while !self.is_active() {
                tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            DeribitWsError::Timeout(format!(
                "WebSocket connection timeout after {timeout_secs} seconds"
            ))
        })?;

        Ok(())
    }

    /// Waits until all pending subscriptions are confirmed by the server.
    ///
    /// # Errors
    ///
    /// Returns an error if the timeout expires before all subscriptions are confirmed.
    pub async fn wait_for_subscriptions_confirmed(&self, timeout_secs: f64) -> DeribitWsResult<()> {
        let timeout = Duration::from_secs_f64(timeout_secs);

        tokio::time::timeout(timeout, async {
            loop {
                // Fail fast on permanent subscribe errors
                let subscribe_error = {
                    let mut errors = self.subscribe_errors.lock();
                    if errors.is_empty() {
                        None
                    } else {
                        let msg = errors.join("; ");
                        errors.clear();
                        Some(msg)
                    }
                };

                if let Some(msg) = subscribe_error {
                    return Err(DeribitWsError::Subscribe(msg));
                }

                let pending = self.subscriptions_state.pending_subscribe_topics();
                if pending.is_empty() {
                    return Ok(());
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            let pending = self.subscriptions_state.pending_subscribe_topics();
            DeribitWsError::Timeout(format!(
                "Subscription confirmation timeout after {timeout_secs}s, \
                still pending: {pending:?}"
            ))
        })?
    }

    /// Caches instruments for use during message parsing.
    pub fn cache_instruments(&self, instruments: &[InstrumentAny]) {
        self.instruments_cache.rcu(|cache| {
            for instrument in instruments {
                cache.insert(instrument.raw_symbol().inner(), instrument.clone());
            }
        });
    }

    /// Caches a single instrument.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        self.instruments_cache
            .insert(instrument.raw_symbol().inner(), instrument);
    }

    pub(crate) fn clear_cached_instruments(&self) {
        self.instruments_cache.store(AHashMap::new());
    }

    /// Sets the shared option greeks subscription set for handler-side gating.
    pub fn set_option_greeks_subs(&mut self, subs: Arc<AtomicSet<InstrumentId>>) {
        self.option_greeks_subs = subs;
    }

    /// Sets the shared mark price subscription set for handler-side gating.
    pub fn set_mark_price_subs(&mut self, subs: Arc<AtomicSet<InstrumentId>>) {
        self.mark_price_subs = subs;
    }

    /// Sets the shared index price subscription set for handler-side gating.
    pub fn set_index_price_subs(&mut self, subs: Arc<AtomicSet<InstrumentId>>) {
        self.index_price_subs = subs;
    }

    /// Registers an instrument for mark price emission from ticker messages.
    pub fn add_mark_price_sub(&self, instrument_id: InstrumentId) {
        self.mark_price_subs.insert(instrument_id);
    }

    /// Unregisters an instrument from mark price emission.
    pub fn remove_mark_price_sub(&self, instrument_id: &InstrumentId) {
        self.mark_price_subs.remove(instrument_id);
    }

    /// Registers an instrument for index price emission from ticker messages.
    pub fn add_index_price_sub(&self, instrument_id: InstrumentId) {
        self.index_price_subs.insert(instrument_id);
    }

    /// Unregisters an instrument from index price emission.
    pub fn remove_index_price_sub(&self, instrument_id: &InstrumentId) {
        self.index_price_subs.remove(instrument_id);
    }

    /// Registers an instrument for option greeks emission from ticker messages.
    pub fn add_option_greeks_sub(&self, instrument_id: InstrumentId) {
        self.option_greeks_subs.insert(instrument_id);
    }

    /// Unregisters an instrument from option greeks emission.
    pub fn remove_option_greeks_sub(&self, instrument_id: &InstrumentId) {
        self.option_greeks_subs.remove(instrument_id);
    }

    /// Connects to the Deribit WebSocket API.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection fails.
    pub async fn connect(&mut self) -> anyhow::Result<()> {
        let connect_lock = Arc::clone(&self.connect_lock);
        let _connect_guard = connect_lock.lock().await;

        log_debug!(
            "Connecting to WebSocket: {}",
            self.url.origin(),
            color = LogColor::Blue
        );

        if !self.handler_tasks.is_open() || !self.handler_tasks.is_empty() {
            self.signal.store(true, Ordering::Relaxed);
            self.handler_tasks.begin_shutdown();
            self.finish_handler()
                .await
                .map_err(|e| anyhow::anyhow!("failed to stop prior WebSocket handler: {e}"))?;
            self.handler_tasks.start_generation().map_err(|e| {
                anyhow::anyhow!("failed to start WebSocket handler task generation: {e}")
            })?;
        }

        let handler_spawner = self.handler_tasks.spawner().map_err(|e| {
            anyhow::anyhow!("failed to acquire WebSocket handler task spawner: {e}")
        })?;

        // Reset stop signal and subscription state so callers can
        // resubscribe cleanly after a manual disconnect/connect cycle.
        self.signal.store(false, Ordering::Relaxed);

        if self.cancellation_token.is_cancelled() {
            self.cancellation_token = CancellationToken::new();
        }

        {
            let _guard = self.subscriptions_lock.lock();
            self.subscriptions_state.clear();
        }

        self.book_depth_subs.lock().await.clear();

        // No-op ping handler: handler responds to pings directly
        // Inbound Ping frames are answered by the transport, so no ping handler is needed;
        // the reader routes them away from the message channel and the handler never sees them.

        // Configure WebSocket client
        let headers = create_standard_nautilus_headers();

        let config = WebSocketConfig {
            url: self.url.expose().to_owned(),
            headers,
            heartbeat_interval_secs: self.heartbeat_interval,
            heartbeat_payload: None, // Deribit uses JSON-RPC heartbeat, not text ping
            connect_timeout_ms: Some(5_000),
            reconnect_delay_initial_ms: None,
            reconnect_delay_max_ms: None,
            reconnect_backoff_factor: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: self.transport_backend,
            proxy_url: self
                .proxy_url
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        // Configure rate limits
        let keyed_quotas = vec![
            (
                DERIBIT_WS_SUBSCRIPTION_KEY.to_string(),
                *DERIBIT_WS_SUBSCRIPTION_QUOTA,
            ),
            (DERIBIT_WS_ORDER_KEY.to_string(), *DERIBIT_WS_ORDER_QUOTA),
        ];

        // Connect the WebSocket
        let (ws_client, raw_rx) = self.connect_transport(config, keyed_quotas).await?;

        let connection_mode = ws_client.connection_mode_atomic();
        let reconnect_handle = ws_client.reconnect_handle();

        // Create message channels
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let cmd_tx = CommandSender::Scoped(cmd_tx);
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();

        self.out_rx = Some(Arc::new(out_rx));

        self.subscribe_errors.lock().clear();

        // Create handler
        let mut handler = DeribitWsFeedHandler::new_with_messages(
            self.signal.clone(),
            SocketCommands::Scoped(cmd_rx),
            raw_rx,
            out_tx,
            self.auth_tracker.clone(),
            self.subscriptions_state.clone(),
            self.option_greeks_subs.clone(),
            self.mark_price_subs.clone(),
            self.index_price_subs.clone(),
            self.account_id,
            self.bars_timestamp_on_close,
            self.subscribe_errors.clone(),
        )
        .with_cancellation_token(self.handler_tasks.cancellation_token())
        .with_instruments_cache(Arc::clone(&self.instruments_cache))
        .with_portfolio_for_execution(self.portfolio_for_execution);

        handler = self.attach_private_session(&ws_client, handler);

        handler.set_book_depth_subs(self.book_depth_subs.clone());
        handler.set_book_sync(
            cmd_tx.clone(),
            Duration::from_secs(self.book_snapshot_timeout_secs),
            Duration::from_secs(self.book_stale_threshold_secs),
        );

        if let Some(control) = &self.socket_control {
            control.register(move || reconnect_handle.request_reconnect());
        }

        {
            let mut command_sender = self.cmd_tx.write();
            let _ = cmd_tx.send(HandlerCommand::SetClient(ws_client));
            if let Some(interval) = self.heartbeat_interval {
                let _ = cmd_tx.send(HandlerCommand::SetHeartbeat { interval });
            }

            *command_sender = cmd_tx.clone();
            self.connection_mode.store(connection_mode);
        }

        // Spawn handler task
        let subscriptions_state = self.subscriptions_state.clone();
        let subscriptions_lock = Arc::clone(&self.subscriptions_lock);
        let credential = self.credential.clone();
        let auth_tracker = self.auth_tracker.clone();
        let auth_state = self.auth_state.clone();
        let heartbeat_interval = self.heartbeat_interval;

        let handler_task = async move {
            const MAX_REAUTH_ATTEMPTS: u32 = 3;

            let mut pending_reauth = false;
            let mut reauth_attempts: u32 = 0;

            let mut refresh_cancel = CancellationToken::new();
            let mut retry_cancel = CancellationToken::new();
            let mut lifecycle_futures = FuturesUnordered::new();

            loop {
                let message = {
                    // `handler.next()` can dequeue work before awaiting transport I/O, so keep the
                    // same future alive while handler-owned lifecycle futures complete.
                    let next = handler.next();
                    tokio::pin!(next);

                    loop {
                        tokio::select! {
                            message = &mut next => break message,
                            _ = lifecycle_futures.next(), if !lifecycle_futures.is_empty() => {}
                        }
                    }
                };

                match message {
                    Some(msg) => match msg {
                        NautilusWsMessage::Reconnected => {
                            log::info!("Reconnected to WebSocket");

                            // Cancel stale refresh and retry tasks from prior connection
                            refresh_cancel.cancel();
                            refresh_cancel = CancellationToken::new();
                            retry_cancel.cancel();
                            retry_cancel = CancellationToken::new();

                            // Deribit scopes `set_heartbeat` to the connection, so the replacement
                            // starts with heartbeats off and the venue sends no further
                            // `test_request` until they are re-armed.
                            if let Some(interval) = heartbeat_interval {
                                let _ = cmd_tx.send(HandlerCommand::SetHeartbeat { interval });
                            }

                            {
                                let _guard = subscriptions_lock.lock();
                                let channels = subscriptions_state.reset_after_reconnect();
                                if credential.is_none() && !channels.is_empty() {
                                    let _ = cmd_tx.send(HandlerCommand::Subscribe { channels });
                                }
                            }

                            // Check if we need to re-authenticate
                            if let Some(cred) = &credential {
                                log::info!("Re-authenticating after reconnection...");

                                let _rx = auth_tracker.begin();
                                pending_reauth = true;
                                reauth_attempts = 1;

                                let previous_scope =
                                    auth_state.read().await.as_ref().map(|s| s.scope.clone());

                                enqueue_auth_request(cred, previous_scope, |command| {
                                    cmd_tx.send(command)
                                });
                            }
                        }
                        NautilusWsMessage::Authenticated(result) => {
                            let result = *result;
                            let timestamp = get_atomic_clock_realtime().get_time_ms();
                            let new_auth_state = AuthState::from_auth_result(&result, timestamp);
                            *auth_state.write().await = Some(new_auth_state);

                            refresh_cancel.cancel();
                            refresh_cancel = CancellationToken::new();
                            retry_cancel.cancel();
                            retry_cancel = CancellationToken::new();

                            let refresh_sender = cmd_tx.clone();
                            lifecycle_futures.push(
                                enqueue_refresh_after_delay(
                                    result.expires_in,
                                    result.refresh_token.clone(),
                                    move |command| refresh_sender.send(command),
                                    refresh_cancel.clone(),
                                )
                                .boxed(),
                            );

                            if pending_reauth {
                                pending_reauth = false;
                                reauth_attempts = 0;
                                log::info!(
                                    "Re-authentication successful (scope: {}), resubscribing to channels",
                                    result.scope
                                );

                                let _guard = subscriptions_lock.lock();
                                let channels = subscriptions_state.all_topics();
                                if !channels.is_empty() {
                                    let _ = cmd_tx.send(HandlerCommand::Subscribe { channels });
                                }
                            } else {
                                log::debug!(
                                    "Auth state stored: scope={}, expires_in={}s",
                                    result.scope,
                                    result.expires_in
                                );
                            }
                        }
                        NautilusWsMessage::AuthenticationFailed(reason) => {
                            if pending_reauth && reauth_attempts < MAX_REAUTH_ATTEMPTS {
                                let delay_secs = 1_u64 << reauth_attempts; // 2s, 4s
                                log::warn!(
                                    "Re-authentication attempt {reauth_attempts}/{MAX_REAUTH_ATTEMPTS} \
                                    failed: {reason} - retrying in {delay_secs}s",
                                );
                                reauth_attempts += 1;

                                // Spawn delayed retry so the handler loop keeps
                                // processing messages during the backoff
                                if let Some(cred) = &credential {
                                    let cred = cred.clone();
                                    let auth_state = auth_state.clone();
                                    let auth_tracker = auth_tracker.clone();
                                    let cmd_tx = cmd_tx.clone();
                                    let cancel = retry_cancel.clone();

                                    lifecycle_futures.push(
                                        async move {
                                            tokio::select! {
                                                () = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
                                                () = cancel.cancelled() => return,
                                            }
                                            let _rx = auth_tracker.begin();
                                            let previous_scope = auth_state
                                                .read()
                                                .await
                                                .as_ref()
                                                .map(|s| s.scope.clone());
                                            enqueue_auth_request(&cred, previous_scope, |command| cmd_tx.send(command));
                                        }
                                        .boxed(),
                                    );
                                }
                            } else if pending_reauth {
                                pending_reauth = false;
                                reauth_attempts = 0;
                                handler.fail_private_authentication();
                                log::error!(
                                    "Re-authentication failed after {MAX_REAUTH_ATTEMPTS} \
                                    attempts: {reason} \
                                    - resubscribing to public channels only"
                                );

                                let _guard = subscriptions_lock.lock();
                                let all = subscriptions_state.all_topics();
                                let mut public_channels = Vec::new();

                                for ch in &all {
                                    if DeribitWsChannel::requires_auth(ch) {
                                        // Release private channels so future subscribe
                                        // calls aren't skipped as already referenced
                                        subscriptions_state.mark_unsubscribe(ch);
                                        subscriptions_state.confirm_unsubscribe(ch);
                                        subscriptions_state.remove_reference(ch);
                                        handler
                                            .drop_released_book_tracking(std::slice::from_ref(ch));
                                    } else {
                                        public_channels.push(ch.clone());
                                    }
                                }

                                if !public_channels.is_empty() {
                                    let _ = cmd_tx.send(HandlerCommand::Subscribe {
                                        channels: public_channels,
                                    });
                                }
                            } else {
                                log::error!("Authentication failed: {reason}");
                            }
                        }
                        _ => {}
                    },
                    None => {
                        log::debug!("Handler returned None, stopping task");
                        break;
                    }
                }
            }
        };

        if let Err(e) = handler_spawner.spawn(handler_task) {
            if let Some(control) = &self.socket_control {
                control.deregister();
            }

            self.out_rx = None;
            anyhow::bail!("failed to register WebSocket handler task: {e}");
        }

        log::debug!("Connected to WebSocket");

        Ok(())
    }

    fn attach_private_session(
        &mut self,
        transport: &WebSocketClient,
        handler: DeribitWsFeedHandler,
    ) -> DeribitWsFeedHandler {
        if !self.has_credentials() {
            self.private_session = None;
            return handler;
        }

        let (authentication, status) = tokio::sync::watch::channel(PrivateAuthentication::Initial);
        self.private_session = Some(PrivateSession {
            transport_epoch: transport.connection_epoch_atomic(),
            authentication: status,
        });

        handler.with_private_authentication(authentication)
    }

    async fn connect_transport(
        &self,
        config: WebSocketConfig,
        keyed_quotas: Vec<(String, Quota)>,
    ) -> anyhow::Result<(WebSocketClient, SocketMessages)> {
        let state_sink = self.socket_control.as_ref().map(SocketControl::sink);

        if self.has_credentials() {
            let (handler, rx) = channel_epoch_message_handler();
            let transport = WebSocketClient::epoch_builder()
                .config(config)
                .epoch_handler(handler)
                .keyed_quotas(keyed_quotas)
                .default_quota(*DERIBIT_WS_SUBSCRIPTION_QUOTA)
                .maybe_state_sink(state_sink)
                .connect()
                .await?;
            transport.set_auth_tracker(self.auth_tracker.clone(), false);
            return Ok((transport, SocketMessages::Scoped(rx)));
        }

        let (handler, rx) = channel_message_handler();
        let transport = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .keyed_quotas(keyed_quotas)
            .default_quota(*DERIBIT_WS_SUBSCRIPTION_QUOTA)
            .maybe_state_sink(state_sink)
            .connect()
            .await?;
        Ok((transport, SocketMessages::Unscoped(rx)))
    }

    /// Closes the WebSocket connection.
    ///
    /// # Errors
    ///
    /// Returns an error if the close operation fails.
    pub async fn close(&self) -> DeribitWsResult<()> {
        self.begin_shutdown();
        let connect_lock = Arc::clone(&self.connect_lock);
        let _connect_guard = connect_lock.lock().await;
        self.close_locked().await
    }

    async fn close_locked(&self) -> DeribitWsResult<()> {
        log::debug!("Closing WebSocket connection");
        self.begin_shutdown();

        let _ = self.command_sender().send(HandlerCommand::Disconnect);

        self.finish_handler().await?;

        self.auth_tracker.invalidate();

        if let Some(control) = &self.socket_control {
            control.deregister();
        }

        Ok(())
    }

    async fn finish_handler(&self) -> DeribitWsResult<()> {
        self.handler_tasks
            .finish_shutdown(Duration::from_secs(2), Duration::from_secs(2))
            .await
            .map_err(|e| {
                DeribitWsError::ClientError(format!("WebSocket handler shutdown failed: {e}"))
            })
    }

    /// Returns a stream of WebSocket messages.
    ///
    /// # Errors
    ///
    /// Returns an error if called before `connect()` or if called more than once.
    pub fn stream(&mut self) -> DeribitWsResult<impl Stream<Item = NautilusWsMessage> + 'static> {
        let rx = self.out_rx.take().ok_or_else(|| {
            DeribitWsError::ClientError(
                "Stream receiver already taken or not connected".to_string(),
            )
        })?;

        let mut rx = Arc::try_unwrap(rx).map_err(|_| {
            DeribitWsError::ClientError(
                "Cannot take stream ownership - other references exist".to_string(),
            )
        })?;

        Ok(async_stream::stream! {
            while let Some(msg) = rx.recv().await {
                yield msg;
            }
        })
    }

    /// Returns whether the client has credentials configured.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.credential.is_some()
    }

    /// Returns whether the client is authenticated.
    #[must_use]
    pub fn is_authenticated(&self) -> bool {
        self.auth_tracker.is_authenticated()
    }

    /// Authenticates the WebSocket session with Deribit.
    ///
    /// Uses the `client_signature` grant type with HMAC-SHA256 signature.
    /// This must be called before subscribing to raw data streams.
    ///
    /// # Arguments
    ///
    /// * `session_name` - Optional session name for session-scoped authentication.
    ///   When provided, uses `session:<name>` scope which allows skipping `access_token`
    ///   in subsequent private requests. When `None`, uses default `connection` scope.
    ///   Recommended to use session scope for order execution compatibility.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No credentials are configured.
    /// - The authentication request fails.
    /// - The authentication times out.
    pub async fn authenticate(&self, session_name: Option<&str>) -> DeribitWsResult<()> {
        let credential = self.credential.as_ref().ok_or_else(|| {
            DeribitWsError::Authentication("API credentials not configured".to_string())
        })?;

        // Determine scope
        let scope = session_name.map(|name| format!("session:{name}"));

        log::debug!("Authenticating WebSocket...");

        let rx = self.auth_tracker.begin();

        // Send authentication request
        let cmd_tx = self.command_sender().clone();
        enqueue_auth_request(credential, scope, |command| cmd_tx.send(command));

        // Wait for authentication result with timeout
        match self
            .auth_tracker
            .wait_for_result::<DeribitWsError>(Duration::from_secs(self.auth_timeout_secs), rx)
            .await
        {
            Ok(()) => {
                log::debug!("WebSocket authenticated successfully");
                Ok(())
            }
            Err(e) => {
                log::error!("WebSocket authentication failed: error={e}");
                Err(e)
            }
        }
    }

    /// Authenticates with session scope using the provided session name.
    ///
    /// Use `DERIBIT_DATA_SESSION_NAME` for data clients and
    /// `DERIBIT_EXECUTION_SESSION_NAME` for execution clients.
    ///
    /// # Errors
    ///
    /// Returns an error if authentication fails.
    pub async fn authenticate_session(&self, session_name: &str) -> DeribitWsResult<()> {
        self.authenticate(Some(session_name)).await
    }

    /// Returns the current authentication state containing tokens.
    ///
    /// Returns `None` if not authenticated or tokens haven't been stored yet.
    pub async fn auth_state(&self) -> Option<AuthState> {
        self.auth_state.read().await.clone()
    }

    /// Returns the current access token if available.
    pub async fn access_token(&self) -> Option<SecretString> {
        self.auth_state
            .read()
            .await
            .as_ref()
            .map(|s| s.access_token.clone())
    }

    /// Sets the account ID for order/fill reports.
    pub fn set_account_id(&mut self, account_id: AccountId) {
        self.account_id = Some(account_id);
    }

    /// Sets whether bar timestamps should use the close time.
    ///
    /// When `true` (default), bar `ts_event` is set to the bar's close time.
    pub fn set_bars_timestamp_on_close(&mut self, value: bool) {
        self.bars_timestamp_on_close = value;
    }

    async fn send_subscribe(&self, channels: Vec<String>) -> DeribitWsResult<()> {
        self.queue_subscribe(channels)
    }

    fn queue_subscribe(&self, channels: Vec<String>) -> DeribitWsResult<()> {
        let _guard = self.subscriptions_lock.lock();
        self.validate_book_intervals(&channels)?;
        let mut channels_to_subscribe = Vec::new();

        for channel in channels {
            if self.subscriptions_state.add_reference(&channel) {
                self.subscriptions_state.mark_subscribe(&channel);
                channels_to_subscribe.push(channel);
            } else {
                log::debug!("Already subscribed to {channel}, skipping duplicate subscription");
            }
        }

        if channels_to_subscribe.is_empty() {
            return Ok(());
        }

        if let Err(e) = self.command_sender().send(HandlerCommand::Subscribe {
            channels: channels_to_subscribe.clone(),
        }) {
            // Roll back: remove reference and clear pending_subscribe
            for channel in &channels_to_subscribe {
                self.subscriptions_state.remove_reference(channel);
                self.subscriptions_state.mark_unsubscribe(channel);
                self.subscriptions_state.confirm_unsubscribe(channel);
            }

            return Err(DeribitWsError::Send(e.to_string()));
        }

        log::debug!(
            "Sent subscribe for {} channels",
            channels_to_subscribe.len()
        );
        Ok(())
    }

    fn validate_book_intervals(&self, channels: &[String]) -> DeribitWsResult<()> {
        let mut requested = AHashMap::new();

        for channel in channels {
            if let Some(instrument) = non_grouped_book_instrument(channel)
                && let Some(previous) = requested.insert(instrument, channel.as_str())
                && previous != channel
            {
                return Err(DeribitWsError::Subscribe(format!(
                    "Conflicting book channels for {instrument}: {previous}, {channel}"
                )));
            }
        }

        if !requested.is_empty() {
            for active in self.subscriptions_state.all_topics() {
                if let Some(instrument) = non_grouped_book_instrument(&active)
                    && let Some(channel) = requested.get(instrument)
                    && *channel != active
                {
                    return Err(DeribitWsError::Subscribe(format!(
                        "Unsubscribe from {active} before subscribing to {channel}"
                    )));
                }
            }
        }

        Ok(())
    }

    async fn send_unsubscribe(&self, channels: Vec<String>) -> DeribitWsResult<()> {
        self.queue_unsubscribe(channels)
    }

    pub(crate) fn queue_unsubscribe(&self, channels: Vec<String>) -> DeribitWsResult<()> {
        let _guard = self.subscriptions_lock.lock();
        let mut channels_to_unsubscribe = Vec::new();

        for channel in channels {
            if self.subscriptions_state.remove_reference(&channel) {
                self.subscriptions_state.mark_unsubscribe(&channel);
                channels_to_unsubscribe.push(channel);
            } else {
                log::debug!("Still has references to {channel}, skipping unsubscription");
            }
        }

        if channels_to_unsubscribe.is_empty() {
            return Ok(());
        }

        if let Err(e) = self.command_sender().send(HandlerCommand::Unsubscribe {
            channels: channels_to_unsubscribe.clone(),
        }) {
            // Send only fails when the handler task is dead, meaning the
            // connection is broken. Restore refcount and mark confirmed so
            // the topic is not wedged in pending_unsubscribe. This may
            // promote a pending_subscribe topic to confirmed, but that is
            // harmless: connect() calls clear() on the next connection
            // attempt, resetting all subscription state.
            for channel in &channels_to_unsubscribe {
                self.subscriptions_state.confirm_unsubscribe(channel);
                self.subscriptions_state.add_reference(channel);
                self.subscriptions_state.mark_subscribe(channel);
                self.subscriptions_state.confirm_subscribe(channel);
            }

            return Err(DeribitWsError::Send(e.to_string()));
        }

        log::debug!(
            "Sent unsubscribe for {} channels",
            channels_to_unsubscribe.len()
        );
        Ok(())
    }

    /// Subscribes to trade updates for an instrument.
    ///
    /// # Arguments
    ///
    /// * `instrument_id` - The instrument to subscribe to
    /// * `interval` - Update interval. Defaults to `Ms100` (100ms). `Raw` requires authentication.
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails or raw is requested without authentication.
    pub async fn subscribe_trades(
        &self,
        instrument_id: InstrumentId,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        self.validate_public_trades(instrument_id)?;
        let interval = interval.unwrap_or_default();
        self.check_auth_requirement(interval)?;
        let channel =
            DeribitWsChannel::Trades.format_channel(instrument_id.symbol.as_str(), Some(interval));
        self.send_subscribe(vec![channel]).await
    }

    /// Unsubscribes from trade updates for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_trades(
        &self,
        instrument_id: InstrumentId,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let interval = interval.unwrap_or_default();
        let channel =
            DeribitWsChannel::Trades.format_channel(instrument_id.symbol.as_str(), Some(interval));
        self.send_unsubscribe(vec![channel]).await
    }

    /// Subscribes to order book updates for an instrument.
    ///
    /// # Arguments
    ///
    /// * `instrument_id` - The instrument to subscribe to
    /// * `interval` - Update interval. Defaults to `Ms100` (100ms). `Raw` requires authentication.
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails, raw is requested without authentication, or
    /// the instrument already has a different non-grouped interval on this connection.
    pub async fn subscribe_book(
        &self,
        instrument_id: InstrumentId,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let interval = interval.unwrap_or_default();
        self.check_auth_requirement(interval)?;
        let channel =
            DeribitWsChannel::Book.format_channel(instrument_id.symbol.as_str(), Some(interval));
        self.send_subscribe(vec![channel]).await
    }

    /// Unsubscribes from order book updates for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_book(
        &self,
        instrument_id: InstrumentId,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let interval = interval.unwrap_or_default();
        let channel =
            DeribitWsChannel::Book.format_channel(instrument_id.symbol.as_str(), Some(interval));
        self.send_unsubscribe(vec![channel]).await
    }

    /// Subscribes to grouped (depth-limited) order book updates for an instrument.
    ///
    /// Uses the Deribit grouped book channel format: `book.{instrument}.{group}.{depth}.{interval}`
    ///
    /// Depth is normalized to Deribit supported values: 1, 10, or 20.
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails or raw is requested without authentication.
    pub async fn subscribe_book_grouped(
        &self,
        instrument_id: InstrumentId,
        group: &str,
        depth: u32,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let channel = grouped_book_channel(instrument_id, group, depth, interval);
        log::debug!("Subscribing to grouped book channel: {channel}");
        self.send_subscribe(vec![channel]).await
    }

    pub(crate) async fn subscribe_book_depth(
        &self,
        instrument_id: InstrumentId,
        group: &str,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let channel =
            grouped_book_channel(instrument_id, group, DERIBIT_BOOK_DEFAULT_DEPTH, interval);
        let depth_subs = self.book_depth_subs.lock().await;
        depth_subs.add_reference(&channel);
        if let Err(e) = self.send_subscribe(vec![channel.clone()]).await {
            depth_subs.remove_reference(&channel);
            return Err(e);
        }

        Ok(())
    }

    /// Unsubscribes from grouped (depth-limited) order book updates for an instrument.
    ///
    /// Depth is normalized to Deribit supported values: 1, 10, or 20.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_book_grouped(
        &self,
        instrument_id: InstrumentId,
        group: &str,
        depth: u32,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let channel = grouped_book_channel(instrument_id, group, depth, interval);
        self.send_unsubscribe(vec![channel]).await
    }

    pub(crate) fn queue_subscribe_book_deltas(&self, channel: &str) -> DeribitWsResult<()> {
        self.check_channel_auth_requirement(channel)?;
        self.queue_subscribe(vec![channel.to_owned()])
    }

    pub(crate) fn check_channel_auth_requirement(&self, channel: &str) -> DeribitWsResult<()> {
        if DeribitWsChannel::requires_auth(channel) {
            self.check_auth_requirement(DeribitUpdateInterval::Raw)?;
        }

        Ok(())
    }

    pub(crate) fn has_subscription_reference(&self, channel: &str) -> bool {
        self.subscriptions_state.get_reference_count(channel) > 0
    }

    pub(crate) async fn unsubscribe_book_depth(
        &self,
        instrument_id: InstrumentId,
        group: &str,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let channel =
            grouped_book_channel(instrument_id, group, DERIBIT_BOOK_DEFAULT_DEPTH, interval);
        let depth_subs = self.book_depth_subs.lock().await;
        if depth_subs.get_reference_count(&channel) == 0 {
            return Ok(());
        }

        self.send_unsubscribe(vec![channel.clone()]).await?;
        depth_subs.remove_reference(&channel);
        Ok(())
    }

    /// Subscribes to ticker updates for an instrument.
    ///
    /// # Arguments
    ///
    /// * `instrument_id` - The instrument to subscribe to
    /// * `interval` - Update interval. Defaults to `Ms100` (100ms). `Raw` requires authentication.
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails or raw is requested without authentication.
    pub async fn subscribe_ticker(
        &self,
        instrument_id: InstrumentId,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let interval = interval.unwrap_or_default();
        self.check_auth_requirement(interval)?;
        let channel =
            DeribitWsChannel::Ticker.format_channel(instrument_id.symbol.as_str(), Some(interval));
        self.send_subscribe(vec![channel]).await
    }

    /// Unsubscribes from ticker updates for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_ticker(
        &self,
        instrument_id: InstrumentId,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let interval = interval.unwrap_or_default();
        let channel =
            DeribitWsChannel::Ticker.format_channel(instrument_id.symbol.as_str(), Some(interval));
        self.send_unsubscribe(vec![channel]).await
    }

    /// Subscribes to quote (best bid/ask) updates for an instrument.
    ///
    /// Note: Quote channel does not support interval parameter.
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails.
    pub async fn subscribe_quotes(&self, instrument_id: InstrumentId) -> DeribitWsResult<()> {
        let channel = DeribitWsChannel::Quote.format_channel(instrument_id.symbol.as_str(), None);
        self.send_subscribe(vec![channel]).await
    }

    /// Unsubscribes from quote updates for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_quotes(&self, instrument_id: InstrumentId) -> DeribitWsResult<()> {
        let channel = DeribitWsChannel::Quote.format_channel(instrument_id.symbol.as_str(), None);
        self.send_unsubscribe(vec![channel]).await
    }

    /// Subscribes to instrument status changes for lifecycle notifications.
    ///
    /// Channel format: `instrument.state.{kind}.{currency}`
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails.
    pub async fn subscribe_instrument_status(
        &self,
        kind: &str,
        currency: &str,
    ) -> DeribitWsResult<()> {
        let channel = DeribitWsChannel::format_instrument_state_channel(kind, currency);
        self.send_subscribe(vec![channel]).await
    }

    /// Unsubscribes from instrument status changes.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_instrument_status(
        &self,
        kind: &str,
        currency: &str,
    ) -> DeribitWsResult<()> {
        let channel = DeribitWsChannel::format_instrument_state_channel(kind, currency);
        self.send_unsubscribe(vec![channel]).await
    }

    /// Subscribes to volatility index updates for the given index name.
    ///
    /// Channel format: `deribit_volatility_index.{index_name}`
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails.
    pub async fn subscribe_volatility_index(&self, index_name: &str) -> DeribitWsResult<()> {
        let channel = DeribitWsChannel::VolatilityIndex.format_channel(index_name, None);
        self.send_subscribe(vec![channel]).await
    }

    /// Unsubscribes from volatility index updates for the given index name.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_volatility_index(&self, index_name: &str) -> DeribitWsResult<()> {
        let channel = DeribitWsChannel::VolatilityIndex.format_channel(index_name, None);
        self.send_unsubscribe(vec![channel]).await
    }

    /// Subscribes to perpetual interest rates updates.
    ///
    /// Channel format: `perpetual.{instrument_name}.{interval}`
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails.
    pub async fn subscribe_perpetual_interests_rates_updates(
        &self,
        instrument_id: InstrumentId,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let interval = interval.unwrap_or(DeribitUpdateInterval::Ms100);
        let channel = DeribitWsChannel::Perpetual
            .format_channel(instrument_id.symbol.as_str(), Some(interval));

        self.send_subscribe(vec![channel]).await
    }

    /// Unsubscribes from perpetual interest rates updates.
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails.
    pub async fn unsubscribe_perpetual_interest_rates_updates(
        &self,
        instrument_id: InstrumentId,
        interval: Option<DeribitUpdateInterval>,
    ) -> DeribitWsResult<()> {
        let interval = interval.unwrap_or(DeribitUpdateInterval::Ms100);
        let channel = DeribitWsChannel::Perpetual
            .format_channel(instrument_id.symbol.as_str(), Some(interval));

        self.send_unsubscribe(vec![channel]).await
    }

    /// Subscribes to chart/OHLC bar updates for an instrument.
    ///
    /// # Arguments
    ///
    /// * `instrument_id` - The instrument to subscribe to
    /// * `resolution` - Bar resolution: "1", "3", "5", "10", "15", "30", "60", "120", "180",
    ///   "360", "720", "1D" (minutes or 1D for daily)
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails.
    pub async fn subscribe_chart(
        &self,
        instrument_id: InstrumentId,
        resolution: &str,
    ) -> DeribitWsResult<()> {
        self.validate_public_trades(instrument_id)?;
        // Chart channel format: chart.trades.{instrument}.{resolution}
        let channel = format!("chart.trades.{}.{}", instrument_id.symbol, resolution);
        self.send_subscribe(vec![channel]).await
    }

    fn validate_public_trades(&self, instrument_id: InstrumentId) -> DeribitWsResult<()> {
        if let Some(instrument) = self
            .instruments_cache
            .get_cloned(&instrument_id.symbol.inner())
        {
            capabilities::validate_public_trades(&instrument)
                .map_err(|e| DeribitWsError::Subscribe(e.to_string()))?;
        }

        Ok(())
    }

    /// Unsubscribes from chart/OHLC bar updates.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_chart(
        &self,
        instrument_id: InstrumentId,
        resolution: &str,
    ) -> DeribitWsResult<()> {
        let channel = format!("chart.trades.{}.{}", instrument_id.symbol, resolution);
        self.send_unsubscribe(vec![channel]).await
    }

    /// Subscribes to bar updates for an instrument using a `BarType` specification.
    ///
    /// Converts the `BarType` to the nearest supported Deribit resolution and subscribes
    /// to the chart channel.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails.
    pub async fn subscribe_bars(&self, bar_type: BarType) -> DeribitWsResult<()> {
        ensure_supported_bar_price_type(bar_type)
            .map_err(|e| DeribitWsError::ClientError(e.to_string()))?;

        let resolution = bar_spec_to_resolution(&bar_type);
        self.subscribe_chart(bar_type.instrument_id(), &resolution)
            .await
    }

    /// Unsubscribes from bar updates for an instrument using a `BarType` specification.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscription request fails.
    pub async fn unsubscribe_bars(&self, bar_type: BarType) -> DeribitWsResult<()> {
        ensure_supported_bar_price_type(bar_type)
            .map_err(|e| DeribitWsError::ClientError(e.to_string()))?;

        let resolution = bar_spec_to_resolution(&bar_type);
        self.unsubscribe_chart(bar_type.instrument_id(), &resolution)
            .await
    }

    /// Checks if authentication is required for the given interval.
    ///
    /// # Errors
    ///
    /// Returns an error if raw interval is requested but client is not authenticated.
    fn check_auth_requirement(&self, interval: DeribitUpdateInterval) -> DeribitWsResult<()> {
        if interval.requires_auth() && !self.is_authenticated() {
            return Err(DeribitWsError::Authentication(
                "Raw streams require authentication. Call authenticate() first.".to_string(),
            ));
        }

        Ok(())
    }

    /// Subscribes to user order updates for all instruments.
    ///
    /// Requires authentication. Subscribes to `user.orders.any.any.raw` channel.
    ///
    /// # Errors
    ///
    /// Returns an error if client is not authenticated or subscription fails.
    pub async fn subscribe_user_orders(&self) -> DeribitWsResult<()> {
        if !self.is_authenticated() {
            return Err(DeribitWsError::Authentication(
                "User orders subscription requires authentication".to_string(),
            ));
        }

        self.send_subscribe(vec![USER_ORDERS_CHANNEL.to_string()])
            .await
    }

    /// Unsubscribes from user order updates for all instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_user_orders(&self) -> DeribitWsResult<()> {
        self.send_unsubscribe(vec![USER_ORDERS_CHANNEL.to_string()])
            .await
    }

    /// Subscribes to user trade/fill updates for all instruments.
    ///
    /// Requires authentication. Subscribes to `user.trades.any.any.raw` channel.
    ///
    /// # Errors
    ///
    /// Returns an error if client is not authenticated or subscription fails.
    pub async fn subscribe_user_trades(&self) -> DeribitWsResult<()> {
        if !self.is_authenticated() {
            return Err(DeribitWsError::Authentication(
                "User trades subscription requires authentication".to_string(),
            ));
        }

        self.send_subscribe(vec![USER_TRADES_CHANNEL.to_string()])
            .await
    }

    /// Unsubscribes from user trade/fill updates for all instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_user_trades(&self) -> DeribitWsResult<()> {
        self.send_unsubscribe(vec![USER_TRADES_CHANNEL.to_string()])
            .await
    }

    /// Subscribes to user portfolio updates for all currencies.
    ///
    /// Requires authentication. Subscribes to `user.portfolio.any` channel which
    /// provides real-time account balance and margin updates for all currencies
    /// (BTC, ETH, USDC, USDT, etc.).
    ///
    /// # Errors
    ///
    /// Returns an error if client is not authenticated or subscription fails.
    pub async fn subscribe_user_portfolio(&self) -> DeribitWsResult<()> {
        if !self.is_authenticated() {
            return Err(DeribitWsError::Authentication(
                "User portfolio subscription requires authentication".to_string(),
            ));
        }

        self.send_subscribe(vec![USER_PORTFOLIO_CHANNEL.to_string()])
            .await
    }

    /// Unsubscribes from user portfolio updates for all currencies.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe_user_portfolio(&self) -> DeribitWsResult<()> {
        self.send_unsubscribe(vec![USER_PORTFOLIO_CHANNEL.to_string()])
            .await
    }

    /// Subscribes to multiple channels at once.
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails or a non-grouped book channel conflicts with
    /// another interval for the same instrument. In the latter case, the entire batch is rejected.
    pub async fn subscribe(&self, channels: Vec<String>) -> DeribitWsResult<()> {
        self.send_subscribe(channels).await
    }

    /// Unsubscribes from multiple channels at once.
    ///
    /// # Errors
    ///
    /// Returns an error if unsubscription fails.
    pub async fn unsubscribe(&self, channels: Vec<String>) -> DeribitWsResult<()> {
        self.send_unsubscribe(channels).await
    }

    /// Submits an order to Deribit via WebSocket.
    ///
    /// Routes to `private/buy` or `private/sell` JSON-RPC method based on order side.
    /// Requires authentication (call `authenticate_session()` first).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client is not authenticated.
    /// - The command fails to send.
    pub async fn submit_order(
        &self,
        order_side: OrderSide,
        params: DeribitOrderParams,
        client_order_id: ClientOrderId,
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
    ) -> DeribitWsResult<()> {
        let command = order_command(
            order_side,
            params,
            client_order_id,
            trader_id,
            strategy_id,
            instrument_id,
            None,
        );
        self.send_order_command(command, None)
    }

    pub(crate) fn private_submit_epoch(
        &self,
        expected_epoch: Option<u64>,
    ) -> DeribitWsResult<PrivateSubmitEpoch> {
        let session = self
            .private_session
            .as_ref()
            .ok_or(DeribitWsError::NotConnected)?;

        if self.cancellation_token.is_cancelled() {
            return Err(DeribitWsError::CanceledBeforeSend);
        }

        let epoch = session.transport_epoch.load(Ordering::Acquire);

        if expected_epoch.is_some_and(|expected| expected != epoch) {
            return Err(DeribitWsError::TransportSend(SendError::ConnectionChanged));
        }

        if !self.is_active() {
            return Err(DeribitWsError::NotConnected);
        }

        match *session.authentication.borrow() {
            PrivateAuthentication::Authenticated(authenticated) if authenticated == epoch => {
                if !self.is_authenticated() {
                    return Err(DeribitWsError::Authentication(
                        "Private WebSocket session is not authenticated".to_string(),
                    ));
                }

                Ok(PrivateSubmitEpoch::Authenticated(epoch))
            }
            PrivateAuthentication::Initial => Err(DeribitWsError::Authentication(
                "Private WebSocket session has not authenticated".to_string(),
            )),
            PrivateAuthentication::Failed(failed) if failed == epoch => {
                Err(DeribitWsError::Authentication(
                    "Private WebSocket re-authentication failed".to_string(),
                ))
            }
            _ => Ok(PrivateSubmitEpoch::Pending(epoch)),
        }
    }

    pub(crate) async fn await_reauthentication(&self, epoch: u64) -> DeribitWsResult<()> {
        let session = self
            .private_session
            .as_ref()
            .ok_or(DeribitWsError::NotConnected)?;
        let mut authentication = session.authentication.clone();
        let timeout = tokio::time::sleep(Duration::from_secs(self.auth_timeout_secs));
        let deadline = timeout.deadline();

        let timed_out = || {
            DeribitWsError::Authentication(
                "Timed out waiting for private WebSocket re-authentication".to_string(),
            )
        };

        let wait = async {
            loop {
                authentication.borrow_and_update();

                if matches!(
                    self.private_submit_epoch(Some(epoch))?,
                    PrivateSubmitEpoch::Authenticated(_)
                ) {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(timed_out());
                    }

                    return Ok(());
                }

                authentication
                    .changed()
                    .await
                    .map_err(|_| DeribitWsError::NotConnected)?;
            }
        };

        tokio::select! {
            biased;
            () = self.cancellation_token.cancelled() => Err(DeribitWsError::CanceledBeforeSend),
            () = timeout => Err(timed_out()),
            result = wait => result,
        }
    }

    pub(crate) fn send_order_command(
        &self,
        command: HandlerCommand,
        authenticated_epoch: Option<u64>,
    ) -> DeribitWsResult<()> {
        if let Some(epoch) = authenticated_epoch {
            if !matches!(
                self.private_submit_epoch(Some(epoch))?,
                PrivateSubmitEpoch::Authenticated(_)
            ) {
                return Err(DeribitWsError::Authentication(
                    "Private WebSocket authentication changed before submission".to_string(),
                ));
            }

            return self
                .command_sender()
                .send_on_connection(command, Some(epoch))
                .map_err(|_| DeribitWsError::AdmissionClosed);
        }

        if !self.is_authenticated() {
            return Err(DeribitWsError::Authentication(
                "Submit order requires authentication. Call authenticate_session() first."
                    .to_string(),
            ));
        }

        self.command_sender()
            .send(command)
            .map_err(|_| DeribitWsError::AdmissionClosed)?;

        Ok(())
    }

    /// Modifies an existing order on Deribit via WebSocket.
    ///
    /// The order parameters are sent using the `private/edit` JSON-RPC method.
    /// Requires authentication (call `authenticate_session()` first).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client is not authenticated.
    /// - The command fails to send.
    pub async fn modify_order(
        &self,
        params: DeribitEditParams,
        client_order_id: ClientOrderId,
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
    ) -> DeribitWsResult<()> {
        self.modify_order_with_causation(
            params,
            client_order_id,
            trader_id,
            strategy_id,
            instrument_id,
            None,
        )
        .await
    }

    pub(crate) async fn modify_order_with_causation(
        &self,
        params: DeribitEditParams,
        client_order_id: ClientOrderId,
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        causation_id: Option<UUID4>,
    ) -> DeribitWsResult<()> {
        if !self.is_authenticated() {
            return Err(DeribitWsError::Authentication(
                "Modify order requires authentication. Call authenticate_session() first."
                    .to_string(),
            ));
        }

        log::debug!(
            "Sending modify order: order_id={}, amount={}, price={:?}, client_order_id={client_order_id}",
            params.order_id,
            params.amount,
            params.price,
        );

        self.command_sender()
            .send(HandlerCommand::Edit {
                causation_id,
                params,
                client_order_id,
                trader_id,
                strategy_id,
                instrument_id,
            })
            .map_err(|_| DeribitWsError::AdmissionClosed)?;

        Ok(())
    }

    /// Cancels an existing order on Deribit via WebSocket.
    ///
    /// The order is cancelled using the `private/cancel` JSON-RPC method.
    /// Requires authentication (call `authenticate_session()` first).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client is not authenticated.
    /// - The command fails to send.
    pub async fn cancel_order(
        &self,
        order_id: &str,
        client_order_id: ClientOrderId,
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
    ) -> DeribitWsResult<()> {
        self.cancel_order_with_causation(
            order_id,
            client_order_id,
            trader_id,
            strategy_id,
            instrument_id,
            None,
        )
        .await
    }

    pub(crate) async fn cancel_order_with_causation(
        &self,
        order_id: &str,
        client_order_id: ClientOrderId,
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        causation_id: Option<UUID4>,
    ) -> DeribitWsResult<()> {
        if !self.is_authenticated() {
            return Err(DeribitWsError::Authentication(
                "Cancel order requires authentication. Call authenticate_session() first."
                    .to_string(),
            ));
        }

        let params = DeribitCancelParams {
            order_id: order_id.to_string(),
        };

        log::debug!("Sending cancel order: order_id={order_id}, client_order_id={client_order_id}");

        self.command_sender()
            .send(HandlerCommand::Cancel {
                causation_id,
                params,
                client_order_id,
                trader_id,
                strategy_id,
                instrument_id,
            })
            .map_err(|_| DeribitWsError::AdmissionClosed)?;

        Ok(())
    }

    /// Cancels all orders for a specific instrument on Deribit via WebSocket.
    ///
    /// Uses the `private/cancel_all_by_instrument` JSON-RPC method.
    /// Requires authentication (call `authenticate_session()` first).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client is not authenticated.
    /// - The command fails to send.
    pub async fn cancel_all_orders(
        &self,
        instrument_id: InstrumentId,
        order_type: Option<String>,
    ) -> DeribitWsResult<()> {
        if !self.is_authenticated() {
            return Err(DeribitWsError::Authentication(
                "Cancel all orders requires authentication. Call authenticate_session() first."
                    .to_string(),
            ));
        }

        let instrument_name = instrument_id.symbol.to_string();

        let params = DeribitCancelAllByInstrumentParams {
            instrument_name: instrument_name.clone(),
            order_type,
        };

        log::debug!("Sending cancel_all_orders: instrument={instrument_name}");

        self.command_sender()
            .send(HandlerCommand::CancelAllByInstrument {
                params,
                instrument_id,
            })
            .map_err(|_| DeribitWsError::AdmissionClosed)?;

        Ok(())
    }

    /// Queries the state of an order on Deribit via WebSocket.
    ///
    /// Uses the `private/get_order_state` JSON-RPC method.
    /// Requires authentication (call `authenticate_session()` first).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client is not authenticated.
    /// - The command fails to send.
    pub async fn query_order(
        &self,
        order_id: &str,
        client_order_id: ClientOrderId,
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
    ) -> DeribitWsResult<()> {
        if !self.is_authenticated() {
            return Err(DeribitWsError::Authentication(
                "Query order state requires authentication. Call authenticate_session() first."
                    .to_string(),
            ));
        }

        log::debug!("Sending query_order: order_id={order_id}, client_order_id={client_order_id}");

        self.command_sender()
            .send(HandlerCommand::GetOrderState {
                order_id: order_id.to_string(),
                client_order_id,
                trader_id,
                strategy_id,
                instrument_id,
            })
            .map_err(|e| DeribitWsError::Send(e.to_string()))?;

        Ok(())
    }

    /// Queues an order found by an HTTP lookup for the task that handles private messages and
    /// command replies.
    ///
    /// `fills` must belong to the order in `report` and total at least its filled quantity and at most
    /// its quantity. The client drops recent fills that it already reported. For an order that it
    /// submitted, it also drops:
    ///
    /// - A working `report` and its `fills`, if the client already knows that the order was accepted or
    ///   closed.
    /// - Any `report` and its `fills`, if only one of the two order IDs in `report` matches the order.
    ///
    /// # Errors
    ///
    /// Returns an error if the command fails to send.
    pub fn report_order(
        &self,
        report: OrderStatusReport,
        fills: Vec<FillReport>,
    ) -> DeribitWsResult<()> {
        self.command_sender()
            .send(HandlerCommand::ReportOrder {
                report: Box::new(report),
                fills,
            })
            .map_err(|e| DeribitWsError::Send(e.to_string()))
    }

    fn command_sender(&self) -> RwLockReadGuard<'_, CommandSender> {
        self.cmd_tx.read()
    }
}

pub(crate) fn order_command(
    order_side: OrderSide,
    params: DeribitOrderParams,
    client_order_id: ClientOrderId,
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    causation_id: Option<UUID4>,
) -> HandlerCommand {
    log::debug!(
        "Preparing {} order: instrument={}, amount={}, price={:?}, client_order_id={}",
        order_side,
        params.instrument_name,
        params.amount,
        params.price,
        client_order_id
    );

    match order_side {
        OrderSide::Buy => HandlerCommand::Buy {
            causation_id,
            params,
            client_order_id,
            trader_id,
            strategy_id,
            instrument_id,
        },
        OrderSide::Sell => HandlerCommand::Sell {
            causation_id,
            params,
            client_order_id,
            trader_id,
            strategy_id,
            instrument_id,
        },
    }
}

fn non_grouped_book_instrument(channel: &str) -> Option<&str> {
    let (instrument, interval) = channel.strip_prefix("book.")?.split_once('.')?;
    (!instrument.is_empty() && !interval.is_empty() && !interval.contains('.'))
        .then_some(instrument)
}

pub(crate) fn grouped_book_channel(
    instrument_id: InstrumentId,
    group: &str,
    depth: u32,
    interval: Option<DeribitUpdateInterval>,
) -> String {
    let interval = match interval {
        Some(DeribitUpdateInterval::Raw) | None => DeribitUpdateInterval::Ms100,
        Some(i) => i,
    };

    let depth = if depth < 5 {
        1
    } else if depth < 15 {
        10
    } else {
        20
    };

    format!(
        "book.{}.{group}.{depth}.{}",
        instrument_id.symbol,
        interval.as_str()
    )
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use nautilus_common::config::ConfigError;
    use nautilus_core::UnixNanos;
    use rstest::rstest;

    use super::*;
    use crate::{
        common::{
            parse::parse_deribit_instrument_any,
            rpc::DeribitJsonRpcResponse,
            testing::{load_test_json, routed_spot_instrument},
        },
        http::models::DeribitInstrument,
    };

    #[rstest]
    #[case::zero(0)]
    #[case::below_minimum(9)]
    #[case::above_maximum(301)]
    fn test_new_rejects_invalid_heartbeat_interval(#[case] interval: u64) {
        let error = DeribitWebSocketClient::new(
            None,
            Some("test-key".to_string()),
            Some("test-secret".to_string()),
            interval,
            None,
            DeribitEnvironment::Testnet,
            TransportBackend::default(),
            None,
        )
        .unwrap_err();

        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::range(
                "heartbeat_interval_secs",
                format!("must be in range [10, 300] seconds, was {interval} seconds"),
            )),
        );
    }

    #[rstest]
    #[case::minimum(10)]
    #[case::maximum(300)]
    fn test_new_accepts_heartbeat_interval_boundary(#[case] interval: u64) {
        let client = DeribitWebSocketClient::new(
            None,
            Some("test-key".to_string()),
            Some("test-secret".to_string()),
            interval,
            None,
            DeribitEnvironment::Testnet,
            TransportBackend::default(),
            None,
        )
        .unwrap();

        assert_eq!(client.heartbeat_interval, Some(interval));
    }

    #[rstest]
    fn shutdown_from_a_clone_cancels_the_active_retry_token() {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let stale = client.clone();
        let active = client.handler_tasks.cancellation_token();

        stale.begin_shutdown();

        assert!(active.is_cancelled());
    }

    #[tokio::test]
    async fn routed_spot_rejects_trades_and_charts_but_subscribes_books() {
        let ws_client =
            DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *ws_client.cmd_tx.write() = CommandSender::Unscoped(tx);
        let instrument = routed_spot_instrument();
        let instrument_id = instrument.id();
        ws_client.cache_instruments(std::slice::from_ref(&instrument));

        let trades_error = ws_client
            .subscribe_trades(instrument_id, None)
            .await
            .unwrap_err();
        let chart_error = ws_client
            .subscribe_chart(instrument_id, "1")
            .await
            .unwrap_err();
        let bars_error = ws_client
            .subscribe_bars("BTC_USDC.DERIBIT-1-MINUTE-LAST-EXTERNAL".parse().unwrap())
            .await
            .unwrap_err();
        ws_client.subscribe_book(instrument_id, None).await.unwrap();
        let command = rx.try_recv().unwrap();

        for error in [trades_error, chart_error, bars_error] {
            assert_eq!(
                error.to_string(),
                "Subscribe error: Deribit routed spot does not support public trades or charts for BTC_USDC.DERIBIT"
            );
        }

        assert!(
            matches!(command, HandlerCommand::Subscribe { channels } if channels == vec!["book.BTC_USDC.100ms"])
        );
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn non_grouped_book_intervals_are_exclusive() {
        let ws_client =
            DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *ws_client.cmd_tx.write() = CommandSender::Unscoped(tx);
        let clone = ws_client.clone();
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let first = "book.BTC-PERPETUAL.100ms";
        let second = "book.BTC-PERPETUAL.agg2";
        let grouped = "book.BTC-PERPETUAL.none.10.100ms";

        let conflict = ws_client
            .subscribe(vec![first.to_owned(), second.to_owned()])
            .await;
        assert!(matches!(conflict, Err(DeribitWsError::Subscribe(_))));
        assert!(ws_client.subscriptions_state.all_topics().is_empty());
        assert_eq!(ws_client.subscriptions_state.get_reference_count(first), 0);
        assert_eq!(ws_client.subscriptions_state.get_reference_count(second), 0);
        assert!(rx.try_recv().is_err());

        ws_client.subscribe_book(instrument_id, None).await.unwrap();
        clone.subscribe(vec![first.to_owned()]).await.unwrap();
        assert!(matches!(
            clone
                .subscribe_book(instrument_id, Some(DeribitUpdateInterval::Agg2))
                .await,
            Err(DeribitWsError::Subscribe(_))
        ));
        assert_eq!(ws_client.subscriptions_state.get_reference_count(first), 2);
        assert_eq!(ws_client.subscriptions_state.get_reference_count(second), 0);

        ws_client.subscribe(vec![grouped.to_owned()]).await.unwrap();
        clone.unsubscribe_book(instrument_id, None).await.unwrap();
        assert!(matches!(
            clone
                .subscribe_book(instrument_id, Some(DeribitUpdateInterval::Agg2))
                .await,
            Err(DeribitWsError::Subscribe(_))
        ));
        ws_client
            .unsubscribe_book(instrument_id, None)
            .await
            .unwrap();
        clone
            .subscribe_book(instrument_id, Some(DeribitUpdateInterval::Agg2))
            .await
            .unwrap();

        for (subscribe, channel) in [
            (true, first),
            (true, grouped),
            (false, first),
            (true, second),
        ] {
            let command = rx.try_recv().unwrap();
            match command {
                HandlerCommand::Subscribe { channels } if subscribe => {
                    assert_eq!(channels, [channel]);
                }
                HandlerCommand::Unsubscribe { channels } if !subscribe => {
                    assert_eq!(channels, [channel]);
                }
                _ => panic!("unexpected subscription command"),
            }
        }

        assert!(rx.try_recv().is_err());
        assert_eq!(ws_client.subscriptions_state.get_reference_count(first), 0);
        assert_eq!(ws_client.subscriptions_state.get_reference_count(second), 1);
        assert_eq!(
            ws_client.subscriptions_state.get_reference_count(grouped),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn active_state_waits_for_sender_publication() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();

            while matches!(socket.next().await, Some(Ok(_))) {}
        });

        let mut ws_client = DeribitWebSocketClient::new_unauthenticated(
            Some(format!("ws://{addr}")),
            30,
            DeribitEnvironment::Testnet,
        )
        .unwrap();
        let observer = ws_client.clone();
        let sender = Arc::clone(&ws_client.cmd_tx);
        let (held_tx, held_rx) = tokio::sync::oneshot::channel();

        let publication = tokio::task::spawn_blocking(move || {
            let guard = sender.read();
            held_tx.send(()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);

            while sender.try_read().is_some() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "connect must queue its writer"
                );
                std::thread::yield_now();
            }

            let active = observer.is_active();
            drop(guard);
            active
        });

        held_rx.await.unwrap();
        ws_client.connect().await.unwrap();
        let active_before_publication = publication.await.unwrap();
        let active_after_publication = ws_client.is_active();
        ws_client.close().await.unwrap();
        server.abort();

        assert!(!active_before_publication);
        assert!(active_after_publication);
    }

    struct DropSignal(Arc<AtomicBool>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[tokio::test]
    async fn test_last_client_owner_drop_aborts_handler_task() {
        let client = DeribitWebSocketClient::new_unauthenticated(
            Some("ws://127.0.0.1:0/ws/api/v2".to_string()),
            30,
            DeribitEnvironment::Testnet,
        )
        .unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let drop_signal = DropSignal(Arc::clone(&dropped));
        client
            .handler_tasks
            .spawn(async move {
                let _drop_signal = drop_signal;
                started_tx.send(()).expect("started receiver");
                std::future::pending::<()>().await;
            })
            .expect("handler task should register");

        started_rx.await.expect("handler task started");
        let clone = client.clone();

        drop(client);
        assert!(!dropped.load(Ordering::Acquire));
        drop(clone);

        tokio::time::timeout(Duration::from_secs(1), async {
            while !dropped.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("handler task aborted");
    }

    #[rstest]
    #[case::depth_last(true)]
    #[case::deltas_last(false)]
    #[tokio::test]
    async fn test_book_depth_shared_subscription_lifetime(#[case] depth_last: bool) {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write() = CommandSender::Unscoped(tx);
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let channel = "book.BTC-PERPETUAL.none.10.100ms";
        client
            .subscribe_book_depth(instrument_id, "none", None)
            .await
            .unwrap();
        client
            .subscribe_book_depth(instrument_id, "none", None)
            .await
            .unwrap();
        client
            .subscribe_book_grouped(instrument_id, "none", 10, None)
            .await
            .unwrap();

        assert_eq!(
            client
                .book_depth_subs
                .lock()
                .await
                .get_reference_count(channel),
            2
        );
        assert_eq!(client.subscriptions_state.get_reference_count(channel), 3);

        let HandlerCommand::Subscribe { channels } = rx.try_recv().unwrap() else {
            panic!("expected subscribe");
        };

        assert_eq!(channels, [channel]);
        assert!(rx.try_recv().is_err());

        client
            .unsubscribe_book_depth(instrument_id, "none", None)
            .await
            .unwrap();
        assert_eq!(
            client
                .book_depth_subs
                .lock()
                .await
                .get_reference_count(channel),
            1
        );
        assert_eq!(client.subscriptions_state.get_reference_count(channel), 2);
        assert!(rx.try_recv().is_err());

        if depth_last {
            client
                .unsubscribe_book_grouped(instrument_id, "none", 10, None)
                .await
                .unwrap();
        } else {
            client
                .unsubscribe_book_depth(instrument_id, "none", None)
                .await
                .unwrap();
        }

        assert_eq!(
            client
                .book_depth_subs
                .lock()
                .await
                .get_reference_count(channel),
            usize::from(depth_last)
        );
        assert_eq!(client.subscriptions_state.get_reference_count(channel), 1);
        assert!(rx.try_recv().is_err());

        if depth_last {
            client
                .unsubscribe_book_depth(instrument_id, "none", None)
                .await
                .unwrap();
        } else {
            client
                .unsubscribe_book_grouped(instrument_id, "none", 10, None)
                .await
                .unwrap();
        }

        let HandlerCommand::Unsubscribe { channels } = rx.try_recv().unwrap() else {
            panic!("expected unsubscribe");
        };

        assert_eq!(channels, [channel]);
        assert_eq!(
            client
                .book_depth_subs
                .lock()
                .await
                .get_reference_count(channel),
            0
        );
        assert_eq!(client.subscriptions_state.get_reference_count(channel), 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_book_depth_unsubscribe_without_reference_preserves_grouped_subscription() {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write() = CommandSender::Unscoped(tx);
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let channel = "book.BTC-PERPETUAL.none.10.100ms";
        client
            .subscribe_book_grouped(instrument_id, "none", 10, None)
            .await
            .unwrap();

        let HandlerCommand::Subscribe { channels } = rx.try_recv().unwrap() else {
            panic!("expected subscribe");
        };

        assert_eq!(channels, [channel]);

        client
            .unsubscribe_book_depth(instrument_id, "none", None)
            .await
            .unwrap();

        assert_eq!(
            client
                .book_depth_subs
                .lock()
                .await
                .get_reference_count(channel),
            0
        );
        assert_eq!(client.subscriptions_state.get_reference_count(channel), 1);
        assert_eq!(client.subscriptions_state.all_topics(), [channel]);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_book_depth_subscribe_send_failure_restores_intent() {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let error = client
            .subscribe_book_depth(instrument_id, "none", None)
            .await
            .unwrap_err();

        assert!(matches!(error, DeribitWsError::Send(_)));
        assert_eq!(
            client
                .book_depth_subs
                .lock()
                .await
                .get_reference_count("book.BTC-PERPETUAL.none.10.100ms"),
            0
        );
        assert_eq!(
            client
                .subscriptions_state
                .get_reference_count("book.BTC-PERPETUAL.none.10.100ms"),
            0
        );
    }

    #[tokio::test]
    async fn test_book_depth_unsubscribe_send_failure_preserves_intent() {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let channel = "book.BTC-PERPETUAL.none.10.100ms";
        client.book_depth_subs.lock().await.add_reference(channel);
        client.subscriptions_state.add_reference(channel);
        client.subscriptions_state.mark_subscribe(channel);
        client.subscriptions_state.confirm_subscribe(channel);
        let error = client
            .unsubscribe_book_depth(instrument_id, "none", None)
            .await
            .unwrap_err();

        assert!(matches!(error, DeribitWsError::Send(_)));
        assert_eq!(
            client
                .book_depth_subs
                .lock()
                .await
                .get_reference_count(channel),
            1
        );
        assert_eq!(client.subscriptions_state.get_reference_count(channel), 1);
        assert_eq!(client.subscriptions_state.all_topics(), [channel]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_unsubscribe_send_failure_restores_subscription() {
        let client = DeribitWebSocketClient::new_unauthenticated(
            Some("ws://127.0.0.1:0/ws/api/v2".to_string()),
            30,
            DeribitEnvironment::Testnet,
        )
        .unwrap();
        let channel = "trades.BTC-PERPETUAL.raw";
        client.subscriptions_state.add_reference(channel);
        client.subscriptions_state.mark_subscribe(channel);
        client.subscriptions_state.confirm_subscribe(channel);

        let error = client
            .send_unsubscribe(vec![channel.to_string()])
            .await
            .unwrap_err();

        assert!(matches!(error, DeribitWsError::Send(_)));
        assert_eq!(client.subscriptions_state.get_reference_count(channel), 1);
        assert_eq!(client.subscriptions_state.len(), 1);
        assert_eq!(client.subscriptions_state.all_topics(), [channel]);
        assert!(
            client
                .subscriptions_state
                .pending_subscribe_topics()
                .is_empty()
        );
        assert!(
            client
                .subscriptions_state
                .pending_unsubscribe_topics()
                .is_empty()
        );
    }

    #[rstest]
    #[case::active(ConnectionMode::Active)]
    #[case::reconnect(ConnectionMode::Reconnect)]
    fn test_cache_instruments_updates_shared_snapshot(#[case] mode: ConnectionMode) {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write() = CommandSender::Unscoped(tx);
        client
            .connection_mode
            .store(Arc::new(AtomicU8::new(mode.as_u8())));
        let response: DeribitJsonRpcResponse<Vec<DeribitInstrument>> =
            serde_json::from_str(&load_test_json("http_get_instruments.json")).unwrap();
        let definition = response.result.unwrap().remove(0);
        let ts_init = UnixNanos::default();
        let instrument = parse_deribit_instrument_any(&definition, ts_init, ts_init)
            .unwrap()
            .unwrap();

        client.cache_instruments(std::slice::from_ref(&instrument));
        client.cache_instrument(instrument.clone());

        let cached = client
            .instruments_cache
            .get_cloned(&instrument.raw_symbol().inner())
            .unwrap();
        assert!(cached.same_definition(&instrument));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::data(false)]
    #[case::execution(true)]
    fn test_session_ready_rejects_previous_socket_acknowledgments(#[case] execution: bool) {
        let mut client =
            DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let (authentication, status) =
            tokio::sync::watch::channel(PrivateAuthentication::Authenticated(0));
        client.private_session = Some(PrivateSession {
            transport_epoch: Arc::new(AtomicU64::new(1)),
            authentication: status,
        });

        client
            .connection_mode
            .load()
            .store(ConnectionMode::Active.as_u8(), Ordering::Release);
        client.auth_tracker.succeed();
        if execution {
            client.set_account_id(AccountId::from("DERIBIT-001"));
            for channel in [
                USER_ORDERS_CHANNEL,
                USER_TRADES_CHANNEL,
                USER_PORTFOLIO_CHANNEL,
            ] {
                client.subscriptions_state.mark_subscribe(channel);
                client.subscriptions_state.confirm_subscribe(channel);
            }
        }

        assert!(!client.is_session_ready());

        authentication.send_replace(PrivateAuthentication::Authenticated(1));

        assert!(client.is_session_ready());
    }

    #[rstest]
    #[case::disconnect(ConnectionMode::Disconnect)]
    #[case::closed(ConnectionMode::Closed)]
    #[tokio::test(start_paused = true)]
    async fn test_wait_for_session_ready_rejects_terminal_transport(#[case] mode: ConnectionMode) {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        client
            .connection_mode
            .load()
            .store(mode.as_u8(), Ordering::Release);

        assert!(matches!(
            client.await_session_ready().await,
            Err(DeribitWsError::NotConnected)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn test_wait_for_session_ready_rejects_late_recovery() {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let mode = client.connection_mode.load();
        mode.store(ConnectionMode::Reconnect.as_u8(), Ordering::Release);
        let mut ready = std::pin::pin!(client.await_session_ready());
        assert!(futures_util::poll!(ready.as_mut()).is_pending());

        let elapsed =
            Duration::from_secs_f64(TRANSPORT_ACTIVE_TIMEOUT_SECS) + Duration::from_millis(1);
        tokio::time::advance(elapsed).await;
        mode.store(ConnectionMode::Active.as_u8(), Ordering::Release);

        assert!(matches!(
            ready.await,
            Err(DeribitWsError::Timeout(reason)) if reason == "WebSocket session did not become ready"
        ));
    }

    #[rstest]
    fn test_clear_cached_instruments_updates_shared_snapshot() {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let response: DeribitJsonRpcResponse<Vec<DeribitInstrument>> =
            serde_json::from_str(&load_test_json("http_get_instruments.json")).unwrap();
        let definition = response.result.unwrap().remove(0);
        let ts_init = UnixNanos::default();
        let instrument = parse_deribit_instrument_any(&definition, ts_init, ts_init)
            .unwrap()
            .unwrap();
        let symbol = instrument.raw_symbol().inner();
        let clone = client.clone();
        client.cache_instrument(instrument);

        client.clear_cached_instruments();

        assert!(!clone.instruments_cache.contains_key(&symbol));
    }

    fn order_params(client_order_id: &str) -> DeribitOrderParams {
        DeribitOrderParams {
            instrument_name: "BTC-PERPETUAL".to_string(),
            amount: rust_decimal::Decimal::new(1, 0),
            order_type: "limit".to_string(),
            label: Some(client_order_id.to_string()),
            price: Some(rust_decimal::Decimal::new(50_000, 0)),
            time_in_force: Some("good_til_cancelled".to_string()),
            post_only: None,
            reject_post_only: None,
            reduce_only: None,
            trigger_price: None,
            trigger: None,
            max_show: None,
            valid_until: None,
        }
    }

    #[tokio::test]
    async fn unauthenticated_submit_sends_no_command() {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write() = CommandSender::Unscoped(tx);
        let client_order_id = ClientOrderId::new("auth-closed-001");

        let error = client
            .submit_order(
                OrderSide::Buy,
                order_params(client_order_id.as_str()),
                client_order_id,
                TraderId::from("TESTER-001"),
                StrategyId::from("S-001"),
                InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
            )
            .await
            .unwrap_err();

        assert!(matches!(error, DeribitWsError::Authentication(_)));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn closed_command_channel_sends_no_order_command() {
        let client = DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        client.auth_tracker.succeed();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        *client.cmd_tx.write() = CommandSender::Unscoped(tx);
        let client_order_id = ClientOrderId::new("admission-closed-001");

        let error = client
            .submit_order(
                OrderSide::Sell,
                order_params(client_order_id.as_str()),
                client_order_id,
                TraderId::from("TESTER-001"),
                StrategyId::from("S-001"),
                InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
            )
            .await
            .unwrap_err();

        assert!(matches!(error, DeribitWsError::AdmissionClosed));
    }

    fn pending_private_session() -> (
        DeribitWebSocketClient,
        tokio::sync::watch::Sender<PrivateAuthentication>,
        Arc<AtomicU64>,
    ) {
        let mut client =
            DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let (authentication, status) =
            tokio::sync::watch::channel(PrivateAuthentication::Authenticated(0));
        let transport_epoch = Arc::new(AtomicU64::new(1));
        client.private_session = Some(PrivateSession {
            transport_epoch: Arc::clone(&transport_epoch),
            authentication: status,
        });

        client
            .connection_mode
            .load()
            .store(ConnectionMode::Active.as_u8(), Ordering::Release);
        (client, authentication, transport_epoch)
    }

    #[rstest]
    fn reduce_only_admission_rejects_disconnected_transport() {
        let (client, _authentication, _transport_epoch) = pending_private_session();
        client
            .connection_mode
            .load()
            .store(ConnectionMode::Reconnect.as_u8(), Ordering::Release);

        assert!(matches!(
            client.private_submit_epoch(None),
            Err(DeribitWsError::NotConnected)
        ));
    }

    #[rstest]
    #[case::before_authentication(PrivateAuthentication::Pending)]
    #[case::after_authentication(PrivateAuthentication::Authenticated(2))]
    #[tokio::test(start_paused = true)]
    async fn deferred_order_rejects_replacement_epoch(#[case] replacement: PrivateAuthentication) {
        let (client, authentication, transport_epoch) = pending_private_session();
        assert_eq!(
            client.private_submit_epoch(None).unwrap(),
            PrivateSubmitEpoch::Pending(1)
        );
        let mut pending = std::pin::pin!(client.await_reauthentication(1));
        assert!(futures_util::poll!(&mut pending).is_pending());

        transport_epoch.store(2, Ordering::Release);

        if replacement == PrivateAuthentication::Authenticated(2) {
            client.auth_tracker.succeed();
        }

        authentication.send_replace(replacement);

        assert!(matches!(
            pending.await,
            Err(DeribitWsError::TransportSend(SendError::ConnectionChanged))
        ));
    }

    #[rstest]
    #[case::pending(false)]
    #[case::late_success(true)]
    #[tokio::test(start_paused = true)]
    async fn deferred_order_authentication_times_out(#[case] late_success: bool) {
        let (client, authentication, _transport_epoch) = pending_private_session();
        let mut pending = std::pin::pin!(client.await_reauthentication(1));
        assert!(futures_util::poll!(&mut pending).is_pending());
        tokio::time::advance(Duration::from_secs(client.auth_timeout_secs)).await;
        if late_success {
            client.auth_tracker.succeed();
            authentication.send_replace(PrivateAuthentication::Authenticated(1));
        }

        assert!(matches!(
            pending.await,
            Err(DeribitWsError::Authentication(reason))
                if reason == "Timed out waiting for private WebSocket re-authentication"
        ));
    }

    #[rstest]
    fn authenticated_order_stays_bound_to_the_authorized_socket() {
        let mut client =
            DeribitWebSocketClient::new_public(DeribitEnvironment::Testnet, None).unwrap();
        let (_authentication, status) =
            tokio::sync::watch::channel(PrivateAuthentication::Authenticated(2));
        let (orders, mut received) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write() = CommandSender::Scoped(orders);
        let transport_epoch = Arc::new(AtomicU64::new(2));
        client.private_session = Some(PrivateSession {
            transport_epoch: Arc::clone(&transport_epoch),
            authentication: status,
        });

        client
            .connection_mode
            .load()
            .store(ConnectionMode::Active.as_u8(), Ordering::Release);
        client.auth_tracker.succeed();
        let client_order_id = ClientOrderId::from("scoped-close");

        let command = || {
            order_command(
                OrderSide::Sell,
                order_params(client_order_id.as_str()),
                client_order_id,
                TraderId::from("TESTER-001"),
                StrategyId::from("S-001"),
                InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
                None,
            )
        };

        assert_eq!(
            client.private_submit_epoch(None).unwrap(),
            PrivateSubmitEpoch::Authenticated(2)
        );
        let epoch = Some(2);
        client.send_order_command(command(), epoch).unwrap();
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        client
            .command_sender()
            .send(HandlerCommand::CancelAllByInstrument {
                params: DeribitCancelAllByInstrumentParams {
                    instrument_name: instrument_id.symbol.to_string(),
                    order_type: None,
                },
                instrument_id,
            })
            .unwrap();

        let (sent, sent_epoch) = received.try_recv().unwrap();
        let (cancel_all, cancel_epoch) = received.try_recv().unwrap();
        transport_epoch.store(3, Ordering::Release);
        let error = client.send_order_command(command(), epoch).unwrap_err();

        assert_eq!(sent_epoch, Some(2));
        assert!(matches!(
            cancel_all,
            HandlerCommand::CancelAllByInstrument { .. }
        ));
        assert_eq!(cancel_epoch, None);
        assert!(
            matches!(sent, HandlerCommand::Sell { client_order_id: id, .. } if id == client_order_id)
        );
        assert!(matches!(
            error,
            DeribitWsError::TransportSend(SendError::ConnectionChanged)
        ));
        assert!(matches!(
            received.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }
}
