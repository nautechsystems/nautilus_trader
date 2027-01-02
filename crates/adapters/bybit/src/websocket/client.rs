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

//! Bybit WebSocket client providing public market data streaming.
//!
//! Bybit API reference <https://bybit-exchange.github.io/docs/>.

use std::{
    collections::HashSet,
    fmt::Debug,
    num::NonZeroU32,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use arc_swap::ArcSwap;
#[cfg(test)]
use nautilus_common::live::get_runtime;
use nautilus_core::{
    AtomicMap, AtomicSet, UUID4,
    string::secret::{REDACTED, SecretString},
};
use nautilus_live::{
    SocketControl,
    book::snapshot::SnapshotGate,
    task::{SharedTaskSlot, TaskJoinOutcome},
};
use nautilus_model::{
    data::BarType,
    enums::{OrderSide, OrderType, TimeInForce, TriggerType},
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    types::{Price, Quantity},
};
use nautilus_network::{
    ConnectionUrl,
    http::create_standard_nautilus_headers,
    mode::ConnectionMode,
    ratelimiter::{RateLimiter, clock::MonotonicClock},
    websocket::{
        AuthTracker, InitialConnectRetryPolicy, SubscriptionState, TransportBackend,
        WebSocketClient, WebSocketConfig, channel_epoch_message_handler, split_topic,
    },
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;
use zeroize::Zeroizing;

use crate::{
    common::{
        consts::{BYBIT_NAUTILUS_BROKER_ID, BYBIT_WS_TOPIC_DELIMITER},
        credential::Credential,
        enums::{
            BybitBboSideType, BybitEnvironment, BybitKlineInterval, BybitOrderSide,
            BybitOrderSmpType, BybitOrderType, BybitPositionIdx, BybitProductType, BybitTpSlMode,
            BybitWsOrderRequestOp, resolve_trigger_type,
        },
        instruments::{option_definition_is_stale, validate_cached_option_price},
        parse::{
            extract_base_coin, extract_raw_symbol, live_bar_type_to_bybit_interval, map_order_type,
            map_time_in_force, order_trigger_params, spot_leverage, spot_market_unit,
        },
        rate_limit::{
            BYBIT_OPTION_SUBSCRIPTION_LIMIT, BybitRateLimiter, batch_send_limit, batch_weight,
            websocket_connection_key, websocket_connection_limiter,
        },
        symbol::BybitSymbol,
        urls::{bybit_ws_private_url, bybit_ws_public_url, bybit_ws_trade_url, diagnostic_origin},
    },
    http::client::BybitHttpClient,
    websocket::{
        enums::{BybitWsOperation, BybitWsPrivateChannel, BybitWsPublicChannel},
        error::{BybitWsError, BybitWsResult},
        handler::{BybitWsFeedHandler, BybitWsOrderCommand, HandlerCommand},
        messages::{
            BybitAuthRequest, BybitSubscription, BybitWsAmendOrderParams, BybitWsBatchAmendItem,
            BybitWsBatchAmendOrderArgs, BybitWsBatchCancelItem, BybitWsBatchCancelOrderArgs,
            BybitWsBatchPlaceItem, BybitWsBatchPlaceOrderArgs, BybitWsCancelOrderParams,
            BybitWsMessage, BybitWsPlaceOrderParams,
        },
        option_subscriptions::{BookWrite, OptionSubscription, OptionSubscriptions},
    },
};

const WEBSOCKET_AUTH_WINDOW_MS: i64 = 5_000;
const AUTH_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Legacy non-Spot batch endpoint maximum.
pub const BATCH_PROCESSING_LIMIT: usize = 20;
/// Public/market data WebSocket client for Bybit.
pub struct BybitWebSocketClient {
    url: ConnectionUrl,
    environment: BybitEnvironment,
    product_type: Option<BybitProductType>,
    credential: Option<Credential>,
    http_client: Option<BybitHttpClient>,
    requires_auth: bool,
    auth_tracker: AuthTracker,
    heartbeat: Option<u64>,
    auth_wait_timeout: Duration,
    connection_mode: Arc<ArcSwap<AtomicU8>>,
    cmd_tx: Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>>,
    out_rx: Option<Arc<tokio::sync::mpsc::UnboundedReceiver<BybitWsMessage>>>,
    signal: Arc<AtomicBool>,
    task_handle: Arc<SharedTaskSlot<()>>,
    connect_lock: Arc<tokio::sync::Mutex<()>>,
    subscriptions: SubscriptionState,
    subscription_guard: Arc<tokio::sync::Mutex<()>>,
    replay_guard: Arc<Mutex<()>>,
    option_subscriptions: Option<Arc<Mutex<OptionSubscriptions>>>,
    rate_limiter: BybitRateLimiter,
    recv_window_ms: Arc<AtomicU64>,
    account_id: Option<AccountId>,
    bar_types_cache: Arc<AtomicMap<String, BarType>>,
    instruments_cache: Arc<AtomicMap<Ustr, InstrumentAny>>,
    trade_subs: Arc<AtomicSet<InstrumentId>>,
    option_greeks_subs: Arc<AtomicSet<InstrumentId>>,
    transport_backend: TransportBackend,
    cancellation_token: Arc<ArcSwap<CancellationToken>>,
    proxy_url: Option<SecretString>,
    socket_control: Option<SocketControl>,
    redact_origin: bool,
}

#[derive(Debug)]
pub(crate) struct BookSubscription {
    pub(crate) depth: u32,
    registered: AtomicBool,
}

impl BookSubscription {
    pub(crate) fn new(depth: u32) -> Self {
        Self {
            depth,
            registered: AtomicBool::new(false),
        }
    }
}

struct ConnectRollback {
    signal: Arc<AtomicBool>,
    cancellation_token: Arc<ArcSwap<CancellationToken>>,
    task_handle: Arc<SharedTaskSlot<()>>,
    armed: bool,
}

impl ConnectRollback {
    fn new(client: &BybitWebSocketClient) -> Self {
        Self {
            signal: Arc::clone(&client.signal),
            cancellation_token: Arc::clone(&client.cancellation_token),
            task_handle: Arc::clone(&client.task_handle),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ConnectRollback {
    fn drop(&mut self) {
        if self.armed {
            self.signal.store(true, Ordering::Release);
            self.cancellation_token.load().cancel();
            self.task_handle.abort();
        }
    }
}

impl Debug for BybitWebSocketClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BybitWebSocketClient))
            .field("url", &self.diagnostic_url())
            .field("environment", &self.environment)
            .field("product_type", &self.product_type)
            .field("requires_auth", &self.requires_auth)
            .field("heartbeat", &self.heartbeat)
            .field("confirmed_subscriptions", &self.subscriptions.len())
            .finish()
    }
}

impl Clone for BybitWebSocketClient {
    fn clone(&self) -> Self {
        Self {
            url: self.url.clone(),
            environment: self.environment,
            product_type: self.product_type,
            credential: self.credential.clone(),
            http_client: self.http_client.clone(),
            requires_auth: self.requires_auth,
            auth_tracker: self.auth_tracker.clone(),
            heartbeat: self.heartbeat,
            auth_wait_timeout: self.auth_wait_timeout,
            connection_mode: Arc::clone(&self.connection_mode),
            cmd_tx: Arc::clone(&self.cmd_tx),
            out_rx: None, // Each clone gets its own receiver
            signal: Arc::clone(&self.signal),
            task_handle: Arc::clone(&self.task_handle),
            connect_lock: Arc::clone(&self.connect_lock),
            subscriptions: self.subscriptions.clone(),
            subscription_guard: Arc::clone(&self.subscription_guard),
            replay_guard: Arc::clone(&self.replay_guard),
            option_subscriptions: self.option_subscriptions.clone(),
            rate_limiter: self.rate_limiter.clone(),
            recv_window_ms: Arc::clone(&self.recv_window_ms),
            account_id: self.account_id,
            bar_types_cache: Arc::clone(&self.bar_types_cache),
            instruments_cache: Arc::clone(&self.instruments_cache),
            trade_subs: Arc::clone(&self.trade_subs),
            option_greeks_subs: Arc::clone(&self.option_greeks_subs),
            transport_backend: self.transport_backend,
            cancellation_token: Arc::clone(&self.cancellation_token),
            proxy_url: self.proxy_url.clone(),
            socket_control: self.socket_control.clone(),
            redact_origin: self.redact_origin,
        }
    }
}

impl BybitWebSocketClient {
    fn initial_connect_retry_policy() -> InitialConnectRetryPolicy {
        InitialConnectRetryPolicy {
            max_attempts: NonZeroU32::new(5).expect("initial connect attempts must be non-zero"),
            delay_initial: Duration::from_millis(500),
            delay_max: Duration::from_secs(5),
            backoff_factor: 2.0,
            jitter_ms: 250,
        }
    }

    /// Creates a new Bybit public WebSocket client.
    #[must_use]
    pub fn new_public(url: Option<String>, heartbeat: u64) -> Self {
        Self::new_public_with(
            BybitProductType::Linear,
            BybitEnvironment::Mainnet,
            url,
            heartbeat,
            TransportBackend::default(),
            None,
        )
    }

    /// Sets the timeout for waiting on (re)authentication before failing an
    /// authenticated operation. Defaults to `AUTH_WAIT_TIMEOUT` (5s).
    ///
    /// An authentication request that gets no venue reply within this timeout fails, and the
    /// client discards the messages it holds for replay after a reconnect.
    pub fn set_auth_wait_timeout(&mut self, timeout: Duration) {
        self.auth_wait_timeout = timeout;
    }

    /// Sets the receive window sent with WebSocket trade commands.
    pub fn set_recv_window_ms(&self, recv_window_ms: u64) {
        self.recv_window_ms.store(recv_window_ms, Ordering::Release);
    }

    /// Creates a new Bybit public WebSocket client targeting the specified product/environment.
    #[must_use]
    pub fn new_public_with(
        product_type: BybitProductType,
        environment: BybitEnvironment,
        url: Option<String>,
        heartbeat: u64,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> Self {
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();

        let initial_mode = AtomicU8::new(ConnectionMode::Closed.as_u8());
        let connection_mode = Arc::new(ArcSwap::from_pointee(initial_mode));
        let resolved_url = url.unwrap_or_else(|| bybit_ws_public_url(product_type, environment));
        let rate_limiter =
            BybitRateLimiter::for_websocket(&resolved_url, None, proxy_url.as_deref());

        Self {
            url: resolved_url.into(),
            environment,
            product_type: Some(product_type),
            credential: None,
            http_client: None,
            requires_auth: false,
            auth_tracker: AuthTracker::new(),
            heartbeat: Some(heartbeat),
            auth_wait_timeout: AUTH_WAIT_TIMEOUT,
            connection_mode,
            cmd_tx: Arc::new(tokio::sync::RwLock::new(cmd_tx)),
            out_rx: None,
            signal: Arc::new(AtomicBool::new(false)),
            task_handle: Arc::new(SharedTaskSlot::new()),
            connect_lock: Arc::new(tokio::sync::Mutex::new(())),
            subscriptions: SubscriptionState::new(BYBIT_WS_TOPIC_DELIMITER),
            subscription_guard: Arc::new(tokio::sync::Mutex::new(())),
            replay_guard: Arc::new(Mutex::new(())),
            option_subscriptions: (product_type == BybitProductType::Option)
                .then(|| Arc::new(Mutex::new(OptionSubscriptions::default()))),
            rate_limiter,
            recv_window_ms: Arc::new(AtomicU64::new(5_000)),
            bar_types_cache: Arc::new(AtomicMap::new()),
            instruments_cache: Arc::new(AtomicMap::new()),
            trade_subs: Arc::new(AtomicSet::new()),
            option_greeks_subs: Arc::new(AtomicSet::new()),
            account_id: None,
            transport_backend,
            cancellation_token: Arc::new(ArcSwap::from_pointee(CancellationToken::new())),
            proxy_url: proxy_url.map(SecretString::from),
            socket_control: None,
            redact_origin: false,
        }
    }

    /// Marks diagnostics redacted when configured credentials make this origin secret.
    ///
    /// Public clients do not store those credentials, so the caller that has them
    /// applies the same classification as config `Debug`.
    #[must_use]
    pub(crate) fn redact_secret_origin(
        mut self,
        api_key: Option<&str>,
        api_secret: Option<&str>,
    ) -> Self {
        if diagnostic_origin(self.url.expose(), api_key, api_secret) == REDACTED {
            self.redact_origin = true;
        }

        self
    }

    fn diagnostic_url(&self) -> String {
        if self.redact_origin {
            return REDACTED.to_string();
        }

        let api_key = self.credential.as_ref().map(Credential::api_key);
        let api_secret = self.credential.as_ref().map(Credential::api_secret_str);
        diagnostic_origin(self.url.expose(), api_key, api_secret)
    }

    /// Configures socket state reporting and reconnect control.
    #[must_use]
    pub fn with_socket_control(mut self, control: SocketControl) -> Self {
        self.socket_control = Some(control);
        self
    }

    /// Creates a new Bybit private WebSocket client.
    ///
    /// If `api_key` or `api_secret` are not provided, they will be loaded from
    /// environment variables based on the environment:
    /// - Demo: `BYBIT_DEMO_API_KEY`, `BYBIT_DEMO_API_SECRET`
    /// - Testnet: `BYBIT_TESTNET_API_KEY`, `BYBIT_TESTNET_API_SECRET`
    /// - Mainnet: `BYBIT_API_KEY`, `BYBIT_API_SECRET`
    #[must_use]
    pub fn new_private(
        environment: BybitEnvironment,
        api_key: Option<String>,
        api_secret: Option<String>,
        url: Option<String>,
        heartbeat: u64,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> Self {
        let credential = Credential::resolve(api_key, api_secret, environment);

        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();

        let initial_mode = AtomicU8::new(ConnectionMode::Closed.as_u8());
        let connection_mode = Arc::new(ArcSwap::from_pointee(initial_mode));
        let resolved_url = url.unwrap_or_else(|| bybit_ws_private_url(environment).to_string());
        let rate_limiter = BybitRateLimiter::for_websocket(
            &resolved_url,
            credential.as_ref().map(Credential::api_key),
            proxy_url.as_deref(),
        );

        Self {
            url: resolved_url.into(),
            environment,
            product_type: None,
            credential,
            http_client: None,
            requires_auth: true,
            auth_tracker: AuthTracker::new(),
            heartbeat: Some(heartbeat),
            auth_wait_timeout: AUTH_WAIT_TIMEOUT,
            connection_mode,
            cmd_tx: Arc::new(tokio::sync::RwLock::new(cmd_tx)),
            out_rx: None,
            signal: Arc::new(AtomicBool::new(false)),
            task_handle: Arc::new(SharedTaskSlot::new()),
            connect_lock: Arc::new(tokio::sync::Mutex::new(())),
            subscriptions: SubscriptionState::new(BYBIT_WS_TOPIC_DELIMITER),
            subscription_guard: Arc::new(tokio::sync::Mutex::new(())),
            replay_guard: Arc::new(Mutex::new(())),
            option_subscriptions: None,
            rate_limiter,
            recv_window_ms: Arc::new(AtomicU64::new(5_000)),
            bar_types_cache: Arc::new(AtomicMap::new()),
            instruments_cache: Arc::new(AtomicMap::new()),
            trade_subs: Arc::new(AtomicSet::new()),
            option_greeks_subs: Arc::new(AtomicSet::new()),
            account_id: None,
            transport_backend,
            cancellation_token: Arc::new(ArcSwap::from_pointee(CancellationToken::new())),
            proxy_url: proxy_url.map(SecretString::from),
            socket_control: None,
            redact_origin: false,
        }
    }

    /// Creates a new Bybit trade WebSocket client for order operations.
    ///
    /// Shares the HTTP client's credentials and maker fee cache.
    #[must_use]
    pub fn new_trade(
        environment: BybitEnvironment,
        http_client: BybitHttpClient,
        url: Option<String>,
        heartbeat: u64,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> Self {
        let credential = http_client.credential().cloned();

        let (cmd_tx, _) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();

        let initial_mode = AtomicU8::new(ConnectionMode::Closed.as_u8());
        let connection_mode = Arc::new(ArcSwap::from_pointee(initial_mode));
        let resolved_url = url.unwrap_or_else(|| bybit_ws_trade_url(environment).to_string());
        let rate_limiter = BybitRateLimiter::for_websocket(
            &resolved_url,
            credential.as_ref().map(Credential::api_key),
            proxy_url.as_deref(),
        );

        Self {
            url: resolved_url.into(),
            environment,
            product_type: None,
            credential,
            http_client: Some(http_client),
            requires_auth: true,
            auth_tracker: AuthTracker::new(),
            heartbeat: Some(heartbeat),
            auth_wait_timeout: AUTH_WAIT_TIMEOUT,
            connection_mode,
            cmd_tx: Arc::new(tokio::sync::RwLock::new(cmd_tx)),
            out_rx: None,
            signal: Arc::new(AtomicBool::new(false)),
            task_handle: Arc::new(SharedTaskSlot::new()),
            connect_lock: Arc::new(tokio::sync::Mutex::new(())),
            subscriptions: SubscriptionState::new(BYBIT_WS_TOPIC_DELIMITER),
            subscription_guard: Arc::new(tokio::sync::Mutex::new(())),
            replay_guard: Arc::new(Mutex::new(())),
            option_subscriptions: None,
            rate_limiter,
            recv_window_ms: Arc::new(AtomicU64::new(5_000)),
            bar_types_cache: Arc::new(AtomicMap::new()),
            instruments_cache: Arc::new(AtomicMap::new()),
            trade_subs: Arc::new(AtomicSet::new()),
            option_greeks_subs: Arc::new(AtomicSet::new()),
            account_id: None,
            transport_backend,
            cancellation_token: Arc::new(ArcSwap::from_pointee(CancellationToken::new())),
            proxy_url: proxy_url.map(SecretString::from),
            socket_control: None,
            redact_origin: false,
        }
    }

    pub(crate) fn begin_shutdown(&self) {
        self.cancellation_token.load().cancel();
        self.signal.store(true, Ordering::Release);
    }

    /// Establishes the WebSocket connection.
    ///
    /// Clears subscription state from earlier sessions, so callers resubscribe after connecting.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying WebSocket connection cannot be established,
    /// after retrying multiple times with exponential backoff.
    pub async fn connect(&mut self) -> BybitWsResult<()> {
        self.connect_with_epoch().await.map(|_| ())
    }

    pub(crate) async fn connect_with_epoch(&mut self) -> BybitWsResult<ConnectionEpoch> {
        let connect_lock = Arc::clone(&self.connect_lock);
        let _guard = connect_lock.lock().await;
        self.connect_locked().await
    }

    async fn connect_locked(&mut self) -> BybitWsResult<ConnectionEpoch> {
        if !self.task_handle.is_empty() {
            self.close_locked().await?;
        }

        self.signal.store(false, Ordering::Relaxed);
        let cancellation_token = CancellationToken::new();
        self.cancellation_token
            .store(Arc::new(cancellation_token.clone()));

        let (raw_handler, raw_rx) = channel_epoch_message_handler();

        // Inbound Ping frames are answered by the transport, so no ping handler is needed;
        // the reader routes them away from the message channel and the handler never sees them.

        let ping_msg = serde_json::to_string(&BybitSubscription {
            op: BybitWsOperation::Ping,
            args: vec![],
            req_id: None,
        })?;

        let config = WebSocketConfig {
            url: self.url.expose().to_owned(),
            headers: Self::default_headers(),
            heartbeat_interval_secs: self.heartbeat,
            heartbeat_payload: Some(ping_msg),
            connect_timeout_ms: Some(5_000),
            reconnect_delay_initial_ms: Some(500),
            reconnect_delay_max_ms: Some(5_000),
            reconnect_backoff_factor: Some(1.5),
            reconnect_jitter_ms: Some(250),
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

        let message_rate_limiter = Arc::new(RateLimiter::<Ustr, MonotonicClock>::new_with_quota(
            None,
            vec![],
        ));
        let connection_rate_limiter = websocket_connection_limiter(
            self.url.expose(),
            self.proxy_url.as_ref().map(SecretString::expose_secret),
        );
        let connection_rate_keys: Arc<[Ustr]> = Arc::from([websocket_connection_key()]);

        let client = WebSocketClient::epoch_builder()
            .config(config.clone())
            .epoch_handler(raw_handler.clone())
            .rate_limiter(Arc::clone(&message_rate_limiter))
            .connection_rate_limiter(Arc::clone(&connection_rate_limiter))
            .connection_rate_keys(Arc::clone(&connection_rate_keys))
            .initial_connect_retry_policy(Self::initial_connect_retry_policy())
            .cancellation_token(cancellation_token.clone())
            .maybe_state_sink(self.socket_control.as_ref().map(SocketControl::sink))
            .connect()
            .await
            .map_err(|e| {
                BybitWsError::Transport(format!(
                    "WebSocket connection failed: {}: {}",
                    self.diagnostic_url(),
                    e.redacted_message()
                ))
            })?;

        let connection_mode = client.connection_mode_atomic();

        let connection_epoch = ConnectionEpoch {
            initial: client.connection_epoch(),
            current: client.connection_epoch_atomic(),
        };

        let reconnect_handle = client.reconnect_handle();
        client.set_auth_tracker(self.auth_tracker.clone(), self.requires_auth);

        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel::<BybitWsMessage>();
        self.out_rx = Some(Arc::new(out_rx));

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();

        // Queue the client first so no subscribe reaches the handler before it
        cmd_tx
            .send(HandlerCommand::SetClient(client))
            .map_err(|e| BybitWsError::Send(e.to_string()))?;

        {
            // Commands sent before this swap went to a closed channel and close skips
            // unsubscribes, so the new session starts from clean subscription state.
            let _guard = self.subscription_guard.lock().await;
            let mut command_sender = self.cmd_tx.write().await;
            self.subscriptions.clear();
            self.trade_subs.store(AHashSet::new());
            self.bar_types_cache.store(AHashMap::new());

            if let Some(options) = &self.option_subscriptions {
                options.lock().clear();
            }

            *command_sender = cmd_tx.clone();
            self.connection_mode.store(connection_mode);
        }

        let signal = Arc::clone(&self.signal);
        let subscriptions = self.subscriptions.clone();
        let subscription_guard = Arc::clone(&self.subscription_guard);
        let replay_guard = Arc::clone(&self.replay_guard);
        let credential = self.credential.clone();
        let requires_auth = self.requires_auth;
        let cmd_tx_for_reconnect = cmd_tx.clone();
        let auth_tracker = self.auth_tracker.clone();
        let option_subscriptions = self.option_subscriptions.clone();

        let mut handler = BybitWsFeedHandler::new(
            cancellation_token,
            cmd_rx,
            raw_rx,
            out_tx.clone(),
            auth_tracker.clone(),
            self.auth_wait_timeout,
            subscriptions.clone(),
            requires_auth,
            option_subscriptions.clone(),
            Arc::clone(self.order_instruments()),
            self.rate_limiter.clone(),
            Arc::clone(&self.recv_window_ms),
        );

        let mut rollback = ConnectRollback::new(self);

        if let Err(e) = self.task_handle.spawn(async move {
            // Run message processing with reconnection handling
            loop {
                match handler.next().await {
                    Some(BybitWsMessage::Reconnected) => {
                        if signal.load(Ordering::Relaxed) {
                            continue;
                        }

                        log::info!("WebSocket reconnected");

                        if let Some(options) = &option_subscriptions {
                            let topics = options.lock().reset(&subscriptions);
                            let cmd = HandlerCommand::SendOptionSubscriptions { topics };
                            if let Err(e) = cmd_tx_for_reconnect.send(cmd) {
                                log::error!("Failed to queue option subscription replay: {e}");
                            }
                        } else if !requires_auth {
                            replay_public_subscriptions(
                                &subscriptions,
                                &subscription_guard,
                                &replay_guard,
                                &cmd_tx_for_reconnect,
                                &mut handler,
                            )
                            .await;
                        } else {
                            subscriptions.reset_after_reconnect();
                        }

                        if requires_auth {
                            log::debug!("Re-authenticating after reconnection");

                            if let Some(cred) = &credential {
                                // Begin auth attempt so succeed() will update state
                                let _rx = auth_tracker.begin();

                                let expires = jiff::Timestamp::now().as_millisecond()
                                    + WEBSOCKET_AUTH_WINDOW_MS;
                                let signature = cred.sign_websocket_auth(expires);

                                let auth_message = Zeroizing::new(BybitAuthRequest {
                                    op: BybitWsOperation::Auth,
                                    args: vec![
                                        Value::String(cred.api_key().to_string()),
                                        Value::Number(expires.into()),
                                        Value::String(signature),
                                    ],
                                });

                                if let Ok(payload) =
                                    serde_json::to_string(&*auth_message).map(SecretString::from)
                                {
                                    let cmd = HandlerCommand::Authenticate { payload };
                                    if let Err(e) = cmd_tx_for_reconnect.send(cmd) {
                                        log::error!(
                                            "Failed to send reconnection auth command: error={e}"
                                        );
                                    }
                                } else {
                                    log::error!("Failed to serialize reconnection auth message");
                                }
                            }
                        }

                        // Forward to out_tx so caller sees the Reconnected message
                        if out_tx.send(BybitWsMessage::Reconnected).is_err() {
                            if handler.is_stopped() {
                                log::debug!("Receiver dropped, stopping");
                            } else {
                                log::error!("Receiver dropped, stopping");
                            }
                            break;
                        }
                    }
                    Some(BybitWsMessage::Auth(ref auth)) => {
                        let is_success = auth.success.unwrap_or(false) || auth.ret_code == Some(0);
                        if is_success && option_subscriptions.is_none() {
                            log::debug!("Authenticated, resubscribing");
                            replay_authenticated_subscriptions(
                                &subscriptions,
                                &cmd_tx_for_reconnect,
                            );
                        }

                        if out_tx.send(BybitWsMessage::Auth(auth.clone())).is_err() {
                            if handler.is_stopped() {
                                log::debug!("Failed to send message (receiver dropped)");
                            } else {
                                log::error!("Failed to send message (receiver dropped)");
                            }
                            break;
                        }
                    }
                    Some(msg) => {
                        if out_tx.send(msg).is_err() {
                            if handler.is_stopped() {
                                log::debug!("Failed to send message (receiver dropped)");
                            } else {
                                log::error!("Failed to send message (receiver dropped)");
                            }
                            break;
                        }
                    }
                    None => {
                        // Stream ended - check if it's a stop signal
                        if handler.is_stopped() {
                            log::debug!("Stop signal received, ending message processing");
                            break;
                        }
                        // Otherwise it's an unexpected stream end
                        log::warn!("WebSocket stream ended unexpectedly");
                        break;
                    }
                }
            }

            log::debug!("Handler task exiting");
        }) {
            let shutdown_result = self.close_locked().await;
            return Err(BybitWsError::ClientError(match shutdown_result {
                Ok(()) => format!("Failed to start WebSocket handler task: {e}"),
                Err(shutdown_error) => format!(
                    "Failed to start WebSocket handler task: {e}; startup rollback failed: \
                     {shutdown_error}"
                ),
            }));
        }

        if let Some(control) = &self.socket_control {
            control.register(move || reconnect_handle.request_reconnect());
        }

        if requires_auth && let Err(e) = self.authenticate_if_required().await {
            let result = match self.close_locked().await {
                Ok(()) => Err(e),
                Err(shutdown_error) => Err(BybitWsError::ClientError(format!(
                    "{e}; startup rollback failed: {shutdown_error}"
                ))),
            };
            rollback.disarm();
            return result;
        }

        rollback.disarm();
        Ok(connection_epoch)
    }

    /// Disconnects the WebSocket client and stops the background task.
    pub async fn close(&mut self) -> BybitWsResult<()> {
        let connect_lock = Arc::clone(&self.connect_lock);
        let _guard = connect_lock.lock().await;
        self.close_locked().await
    }

    async fn close_locked(&self) -> BybitWsResult<()> {
        log::debug!("Starting close process");

        self.signal.store(true, Ordering::Relaxed);
        self.cancellation_token.load().cancel();

        let cmd = HandlerCommand::Disconnect;
        if let Err(e) = self.cmd_tx.read().await.send(cmd) {
            log::debug!(
                "Failed to send disconnect command (handler may already be shut down): {e}"
            );
        }

        let task_result = if self.task_handle.is_empty() {
            log::debug!("No task handle to await");
            Ok(())
        } else {
            log::debug!("Waiting for task handle to complete");

            if let Some(outcome) = self
                .task_handle
                .finish(Duration::from_secs(2), Duration::from_secs(2))
                .await
            {
                match outcome {
                    TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => Ok(()),
                    TaskJoinOutcome::Failed(error) => Err(BybitWsError::ClientError(format!(
                        "WebSocket handler task failed: {error}"
                    ))),
                    TaskJoinOutcome::Incomplete => Err(BybitWsError::ClientError(
                        "WebSocket handler task did not stop after abort".to_string(),
                    )),
                }
            } else {
                Ok(())
            }
        };

        self.auth_tracker.invalidate();

        if let Some(control) = &self.socket_control {
            control.deregister();
        }

        log::debug!("Closed");

        task_result
    }

    /// Returns a value indicating whether the client is active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        let connection_mode_arc = self.connection_mode.load();
        ConnectionMode::from_atomic(&connection_mode_arc).is_active()
            && !self.signal.load(Ordering::Relaxed)
    }

    /// Returns a value indicating whether the client is closed.
    pub fn is_closed(&self) -> bool {
        let connection_mode_arc = self.connection_mode.load();
        ConnectionMode::from_atomic(&connection_mode_arc).is_closed()
            || self.signal.load(Ordering::Relaxed)
    }

    pub(crate) fn is_authenticated_on(&self, epoch: &ConnectionEpoch) -> bool {
        self.is_active()
            && self.auth_tracker.is_authenticated()
            && epoch.current.load(Ordering::Acquire) == epoch.initial
    }

    /// Waits until the WebSocket client becomes active or times out.
    ///
    /// # Errors
    ///
    /// Returns an error if the timeout is exceeded before the client becomes active.
    pub async fn wait_until_active(&self, timeout_secs: f64) -> BybitWsResult<()> {
        let timeout = tokio::time::Duration::from_secs_f64(timeout_secs);

        tokio::time::timeout(timeout, async {
            while !self.is_active() {
                tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            BybitWsError::ClientError(format!(
                "WebSocket connection timeout after {timeout_secs} seconds"
            ))
        })?;

        Ok(())
    }

    /// Subscribe to the provided topic strings.
    pub async fn subscribe(&self, topics: Vec<String>) -> BybitWsResult<()> {
        if topics.is_empty() {
            return Ok(());
        }
        let _guard = self.subscription_guard.lock().await;
        self.subscribe_locked(topics).await
    }

    async fn subscribe_locked(&self, topics: Vec<String>) -> BybitWsResult<()> {
        log::debug!("Subscribing to topics: {topics:?}");

        let cmd = {
            let mut options = self.option_subscriptions.as_ref().map(|state| state.lock());
            let topics = self.register_subscribe(topics)?;
            if topics.is_empty() {
                return Ok(());
            }

            if let Some(options) = &mut options {
                for topic in &topics {
                    options.enqueue(topic, OptionSubscription::Subscribe(None));
                }

                HandlerCommand::SendOptionSubscriptions { topics }
            } else {
                let topics = subscription_payloads(topics, &BybitWsOperation::Subscribe)?;
                HandlerCommand::Subscribe { topics }
            }
        };

        self.cmd_tx
            .read()
            .await
            .send(cmd)
            .map_err(|e| BybitWsError::Send(format!("Failed to send subscribe command: {e}")))?;

        Ok(())
    }

    // Adds a reference to each topic, returning only the topics no other
    // subscription holds; the caller holds the subscription guard
    fn register_subscribe(&self, topics: Vec<String>) -> BybitWsResult<Vec<String>> {
        self.validate_option_subscription_limit(&topics)?;

        // Use reference counting to deduplicate subscriptions
        let mut topics_to_send = Vec::new();

        for topic in topics {
            // Returns true if this is the first subscription (ref count 0 -> 1)
            if self.subscriptions.add_reference(&topic) {
                self.subscriptions.mark_subscribe(&topic);
                topics_to_send.push(topic);
            } else {
                log::debug!("Already subscribed to {topic}, skipping duplicate subscription");
            }
        }

        Ok(topics_to_send)
    }

    fn validate_option_subscription_limit(&self, topics: &[String]) -> BybitWsResult<()> {
        if self.product_type == Some(BybitProductType::Option) {
            let occupied_topics = self
                .subscriptions
                .all_topics()
                .into_iter()
                .chain(self.subscriptions.pending_unsubscribe_topics())
                .collect::<HashSet<_>>();
            let new_topics = topics
                .iter()
                .filter(|topic| !occupied_topics.contains(topic.as_str()))
                .collect::<HashSet<_>>()
                .len();
            Self::validate_option_subscription_count(occupied_topics.len() + new_topics)?;
        }

        Ok(())
    }

    fn validate_option_subscription_count(requested: usize) -> BybitWsResult<()> {
        if requested > BYBIT_OPTION_SUBSCRIPTION_LIMIT {
            return Err(BybitWsError::ClientError(format!(
                "Option WebSocket subscription limit is {BYBIT_OPTION_SUBSCRIPTION_LIMIT} arguments per connection, requested {requested}"
            )));
        }

        Ok(())
    }

    /// Unsubscribe from the provided topics.
    pub async fn unsubscribe(&self, topics: Vec<String>) -> BybitWsResult<()> {
        self.unsubscribe_topics(topics, None).await
    }

    async fn unsubscribe_topics(
        &self,
        topics: Vec<String>,
        book: Option<&BookSubscription>,
    ) -> BybitWsResult<()> {
        if topics.is_empty() {
            return Ok(());
        }

        let _guard = self.subscription_guard.lock().await;
        self.unsubscribe_locked(topics, book).await
    }

    async fn unsubscribe_locked(
        &self,
        topics: Vec<String>,
        book: Option<&BookSubscription>,
    ) -> BybitWsResult<()> {
        log::debug!("Attempting to unsubscribe from topics: {topics:?}");

        if self.signal.load(Ordering::Relaxed) {
            log::debug!("Shutdown signal detected, skipping unsubscribe");
            return Ok(());
        }

        if book.is_some_and(|book| !book.registered.swap(false, Ordering::Relaxed)) {
            return Ok(());
        }

        let cmd = {
            let mut options = self.option_subscriptions.as_ref().map(|state| state.lock());
            let topics = self.register_unsubscribe(topics);
            if topics.is_empty() {
                return Ok(());
            }

            if let Some(options) = &mut options {
                for topic in &topics {
                    options.enqueue(topic, OptionSubscription::Unsubscribe);
                }

                HandlerCommand::SendOptionSubscriptions { topics }
            } else {
                let topics = subscription_payloads(topics, &BybitWsOperation::Unsubscribe)?;
                HandlerCommand::Unsubscribe { topics }
            }
        };

        if let Err(e) = self.cmd_tx.read().await.send(cmd) {
            log::debug!("Failed to send unsubscribe command: error={e}");
        }

        Ok(())
    }

    fn register_unsubscribe(&self, topics: Vec<String>) -> Vec<String> {
        let mut topics_to_send = Vec::new();

        for topic in topics {
            if self.subscriptions.remove_reference(&topic) {
                self.subscriptions.mark_unsubscribe(&topic);
                topics_to_send.push(topic);
            } else {
                log::debug!("Topic {topic} still has active subscriptions, not unsubscribing");
            }
        }

        topics_to_send
    }

    /// Returns a stream of venue-typed [`BybitWsMessage`] items.
    ///
    /// # Panics
    ///
    /// Panics if called before [`Self::connect`] or if the stream has already been taken.
    pub fn stream(&mut self) -> impl futures_util::Stream<Item = BybitWsMessage> + use<> {
        let rx = self
            .out_rx
            .take()
            .expect("Stream receiver already taken or client not connected");
        let mut rx = Arc::try_unwrap(rx).expect("Cannot take ownership - other references exist");
        async_stream::stream! {
            while let Some(msg) = rx.recv().await {
                yield msg;
            }
        }
    }

    /// Returns the number of confirmed subscription topics.
    ///
    /// Releasing the last local reference to a topic removes it from the count.
    #[must_use]
    pub fn subscription_count(&self) -> usize {
        self.subscriptions.len()
    }

    /// Returns the credential associated with this client, if any.
    #[must_use]
    pub fn credential(&self) -> Option<&Credential> {
        self.credential.as_ref()
    }

    /// Sets the account ID for account message parsing.
    pub fn set_account_id(&mut self, account_id: AccountId) {
        self.account_id = Some(account_id);
    }

    /// Returns the account ID if set.
    #[must_use]
    pub fn account_id(&self) -> Option<AccountId> {
        self.account_id
    }

    /// Returns the product type for public connections.
    #[must_use]
    pub fn product_type(&self) -> Option<BybitProductType> {
        self.product_type
    }

    /// Returns a reference to the bar types cache.
    #[must_use]
    pub fn bar_types_cache(&self) -> &Arc<AtomicMap<String, BarType>> {
        &self.bar_types_cache
    }

    /// Adds an instrument to the shared instruments cache, retaining a newer option definition.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        let symbol = instrument.id().symbol.inner();
        if !matches!(instrument, InstrumentAny::CryptoOption(_)) {
            self.instruments_cache.insert(symbol, instrument);
            return;
        }

        self.instruments_cache.rcu(|cache| {
            if !option_definition_is_stale(cache.get(&symbol), &instrument) {
                cache.insert(symbol, instrument.clone());
            }
        });
    }

    /// Returns a snapshot of the instruments cache keyed by symbol.
    #[must_use]
    pub fn instruments_snapshot(&self) -> ahash::AHashMap<Ustr, InstrumentAny> {
        (**self.instruments_cache.load()).clone()
    }

    /// Adds an instrument ID to the option greeks subscription set.
    pub fn add_option_greeks_sub(&self, instrument_id: InstrumentId) {
        self.option_greeks_subs.insert(instrument_id);
    }

    /// Removes an instrument ID from the option greeks subscription set.
    pub fn remove_option_greeks_sub(&self, instrument_id: &InstrumentId) {
        self.option_greeks_subs.remove(instrument_id);
    }

    /// Returns a reference to the option greeks subscription set.
    #[must_use]
    pub fn option_greeks_subs(&self) -> &Arc<AtomicSet<InstrumentId>> {
        &self.option_greeks_subs
    }

    /// Returns a reference to the trade subscriptions set.
    #[must_use]
    pub fn trade_subs(&self) -> &Arc<AtomicSet<InstrumentId>> {
        &self.trade_subs
    }

    /// Returns a reference to the live instruments cache Arc.
    #[must_use]
    pub fn instruments_cache_ref(&self) -> &Arc<AtomicMap<Ustr, InstrumentAny>> {
        &self.instruments_cache
    }

    /// Subscribes to orderbook updates for a specific instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/public/orderbook>
    pub async fn subscribe_orderbook(
        &self,
        instrument_id: InstrumentId,
        depth: u32,
    ) -> BybitWsResult<()> {
        let topic = orderbook_topic(instrument_id, depth);
        self.subscribe(vec![topic]).await
    }

    pub(crate) async fn subscribe_quote(
        &self,
        instrument_id: InstrumentId,
        subscription: &BookSubscription,
        cancel: &CancellationToken,
    ) -> BybitWsResult<()> {
        let _guard = self.subscription_guard.lock().await;
        let sender = self.cmd_tx.read().await;

        if cancel.is_cancelled() {
            return Ok(());
        }

        let topic = orderbook_topic(instrument_id, subscription.depth);
        if self.subscriptions.get_reference_count(&topic) == 0 {
            let payload = subscription_payload(topic.clone(), BybitWsOperation::Subscribe)?;

            let cmd = HandlerCommand::Subscribe {
                topics: vec![payload],
            };

            self.subscriptions.mark_subscribe(&topic);

            if let Err(e) = sender.send(cmd) {
                self.subscriptions.mark_unsubscribe(&topic);
                self.subscriptions.confirm_unsubscribe(&topic);
                return Err(BybitWsError::Send(format!(
                    "Failed to send subscribe command: {e}"
                )));
            }
        } else if sender.is_closed() {
            return Err(BybitWsError::Send(
                "Failed to send subscribe command: channel closed".to_string(),
            ));
        }

        self.subscriptions.add_reference(&topic);
        subscription.registered.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Subscribes to an order book topic, opening `gate` once the connection confirms the
    /// subscribe write.
    ///
    /// A topic another subscription already holds, such as the depth-1 topic quotes use, sends
    /// nothing and opens `gate` at once. A failed write returns [`BybitWsError::Transport`]; any
    /// other error means the request never reached the connection.
    pub(crate) async fn subscribe_book(
        &self,
        instrument_id: InstrumentId,
        subscription: &BookSubscription,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> BybitWsResult<()> {
        let (completion, receiver) = tokio::sync::oneshot::channel();

        {
            let _guard = self.subscription_guard.lock().await;

            if cancel.is_cancelled() {
                return Ok(());
            }

            let topic = orderbook_topic(instrument_id, subscription.depth);

            let cmd = {
                let mut options = self.option_subscriptions.as_ref().map(|state| state.lock());
                let mut topics = self.register_subscribe(vec![topic])?;
                subscription.registered.store(true, Ordering::Relaxed);

                let Some(topic) = topics.pop() else {
                    gate.open();
                    return Ok(());
                };

                if let Some(options) = &mut options {
                    let book_write = BookWrite { gate, completion };
                    options.enqueue(&topic, OptionSubscription::Subscribe(Some(book_write)));

                    HandlerCommand::SendOptionSubscriptions {
                        topics: vec![topic],
                    }
                } else {
                    let payload = subscription_payload(topic, BybitWsOperation::Subscribe)?;

                    HandlerCommand::SubscribeBook {
                        payload,
                        gate,
                        completion,
                    }
                }
            };

            self.cmd_tx.read().await.send(cmd).map_err(|e| {
                BybitWsError::Send(format!("Failed to send subscribe command: {e}"))
            })?;
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(()),
            result = receiver => result.map_err(|e| self.book_completion_error(&e))?,
        }
    }

    /// Requests a fresh snapshot by replacing an order book subscription on the current
    /// connection.
    pub(crate) async fn resubscribe_book(
        &self,
        instrument_id: InstrumentId,
        depth: u32,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> BybitWsResult<()> {
        let topic = orderbook_topic(instrument_id, depth);
        let (completion, receiver) = tokio::sync::oneshot::channel();
        let sender = self.cmd_tx.read().await;

        if cancel.is_cancelled() {
            return Err(BybitWsError::ClientError(
                "Book recovery canceled".to_string(),
            ));
        }

        let cmd = if let Some(options) = &self.option_subscriptions {
            let mut options = options.lock();

            if self.subscriptions.get_reference_count(&topic) == 0 {
                return Err(BybitWsError::ClientError(
                    "Book recovery topic is no longer subscribed".to_string(),
                ));
            }

            let book_write = BookWrite { gate, completion };
            options.enqueue(
                &topic,
                OptionSubscription::ReplaceBook { cancel, book_write },
            );

            HandlerCommand::SendOptionSubscriptions {
                topics: vec![topic],
            }
        } else {
            HandlerCommand::ResubscribeBook {
                topic,
                cancel,
                gate,
                completion,
            }
        };

        sender
            .send(cmd)
            .map_err(|e| BybitWsError::Send(format!("Failed to send resubscribe command: {e}")))?;
        drop(sender);

        receiver.await.map_err(|e| self.book_completion_error(&e))?
    }

    fn book_completion_error(&self, e: &tokio::sync::oneshot::error::RecvError) -> BybitWsError {
        if self.option_subscriptions.is_some() {
            BybitWsError::Transport("Option book write superseded or interrupted".to_string())
        } else {
            BybitWsError::Send(e.to_string())
        }
    }

    /// Unsubscribes from orderbook updates for a specific instrument.
    pub async fn unsubscribe_orderbook(
        &self,
        instrument_id: InstrumentId,
        depth: u32,
    ) -> BybitWsResult<()> {
        let topic = orderbook_topic(instrument_id, depth);
        self.unsubscribe(vec![topic]).await
    }

    pub(crate) async fn unsubscribe_book(
        &self,
        instrument_id: InstrumentId,
        subscription: &BookSubscription,
    ) -> BybitWsResult<()> {
        let topic = orderbook_topic(instrument_id, subscription.depth);
        self.unsubscribe_topics(vec![topic], Some(subscription))
            .await
    }

    /// Subscribes to public trade updates for a specific instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/public/trade>
    pub async fn subscribe_trades(&self, instrument_id: InstrumentId) -> BybitWsResult<()> {
        let topic = self.trade_topic(instrument_id);
        let _guard = self.subscription_guard.lock().await;

        if self.option_subscriptions.is_some() {
            let sender = self.cmd_tx.read().await;
            return self.update_option_subscription(&sender, &topic, true, || {
                self.trade_subs.insert(instrument_id);
            });
        }

        self.trade_subs.insert(instrument_id);
        self.subscribe_locked(vec![topic]).await
    }

    /// Unsubscribes from public trade updates for a specific instrument.
    pub async fn unsubscribe_trades(&self, instrument_id: InstrumentId) -> BybitWsResult<()> {
        let topic = self.trade_topic(instrument_id);
        let _guard = self.subscription_guard.lock().await;
        self.trade_subs.remove(&instrument_id);
        self.unsubscribe_locked(vec![topic], None).await
    }

    pub(crate) fn queue_trade_subscription(
        &self,
        instrument_id: InstrumentId,
        subscribe: bool,
        publish: impl Fn(bool),
    ) -> BybitWsResult<()> {
        let topic = self.trade_topic(instrument_id);
        self.queue_data_subscription(&topic, subscribe, |active| {
            if active {
                self.trade_subs.insert(instrument_id);
            } else {
                self.trade_subs.remove(&instrument_id);
            }

            publish(active);
        })
    }

    fn trade_topic(&self, instrument_id: InstrumentId) -> String {
        let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());
        let topic_symbol = match self.product_type {
            Some(BybitProductType::Option) => extract_base_coin(raw_symbol),
            _ => raw_symbol,
        };

        format!(
            "{}.{topic_symbol}",
            BybitWsPublicChannel::PublicTrade.as_ref()
        )
    }

    /// Subscribes to public liquidation updates for a specific instrument.
    ///
    /// Bybit publishes this stream for linear and inverse contracts only.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/public/all-liquidation>
    pub async fn subscribe_liquidations(&self, instrument_id: InstrumentId) -> BybitWsResult<()> {
        let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());
        let topic = format!(
            "{}.{raw_symbol}",
            BybitWsPublicChannel::AllLiquidation.as_ref()
        );
        self.subscribe(vec![topic]).await
    }

    /// Unsubscribes from public liquidation updates for a specific instrument.
    pub async fn unsubscribe_liquidations(&self, instrument_id: InstrumentId) -> BybitWsResult<()> {
        let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());
        let topic = format!(
            "{}.{raw_symbol}",
            BybitWsPublicChannel::AllLiquidation.as_ref()
        );
        self.unsubscribe(vec![topic]).await
    }

    /// Subscribes to ticker updates for a specific instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/public/ticker>
    pub async fn subscribe_ticker(&self, instrument_id: InstrumentId) -> BybitWsResult<()> {
        self.subscribe(vec![ticker_topic(instrument_id)]).await
    }

    /// Unsubscribes from ticker updates for a specific instrument.
    pub async fn unsubscribe_ticker(&self, instrument_id: InstrumentId) -> BybitWsResult<()> {
        self.unsubscribe(vec![ticker_topic(instrument_id)]).await
    }

    pub(crate) fn queue_ticker_subscription(
        &self,
        instrument_id: InstrumentId,
        subscribe: bool,
        publish: impl Fn(bool),
    ) -> BybitWsResult<()> {
        self.queue_data_subscription(&ticker_topic(instrument_id), subscribe, publish)
    }

    pub(crate) fn ensure_subscription_admission(&self) -> BybitWsResult<()> {
        self.ensure_subscription_sender(&*self.subscription_sender()?)
    }

    fn subscription_sender(
        &self,
    ) -> BybitWsResult<
        tokio::sync::RwLockReadGuard<'_, tokio::sync::mpsc::UnboundedSender<HandlerCommand>>,
    > {
        self.cmd_tx.try_read().map_err(|_| {
            BybitWsError::Send("WebSocket handler sender is being replaced".to_string())
        })
    }

    fn queue_data_subscription(
        &self,
        topic: &str,
        subscribe: bool,
        publish: impl Fn(bool),
    ) -> BybitWsResult<()> {
        let sender = self.subscription_sender()?;

        if self.option_subscriptions.is_some() {
            return self
                .update_option_subscription(&sender, topic, subscribe, || publish(subscribe));
        }

        // Order local intent and the queued command with the reconnect snapshot and replay
        let _guard = self.replay_guard.lock();

        if !subscribe {
            let payload = subscription_payload(topic.to_string(), BybitWsOperation::Unsubscribe)?;

            if !self.subscriptions.remove_reference(topic) {
                return Ok(());
            }

            let cmd = HandlerCommand::Unsubscribe {
                topics: vec![payload],
            };

            self.subscriptions.mark_unsubscribe(topic);
            publish(false);

            if self.signal.load(Ordering::Relaxed) || sender.send(cmd).is_err() {
                self.subscriptions.confirm_unsubscribe(topic);
            }

            return Ok(());
        }

        self.ensure_subscription_sender(&sender)?;

        if self.subscriptions.get_reference_count(topic) == 0 {
            let payload = subscription_payload(topic.to_string(), BybitWsOperation::Subscribe)?;

            let cmd = HandlerCommand::Subscribe {
                topics: vec![payload],
            };

            self.subscriptions.mark_subscribe(topic);
            publish(true);

            if let Err(e) = sender.send(cmd) {
                publish(false);
                self.subscriptions.mark_unsubscribe(topic);
                self.subscriptions.confirm_unsubscribe(topic);
                return Err(BybitWsError::Send(format!(
                    "Failed to send subscribe command: {e}"
                )));
            }
        }

        self.subscriptions.add_reference(topic);

        Ok(())
    }

    fn update_option_subscription(
        &self,
        sender: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        topic: &str,
        subscribe: bool,
        publish: impl FnOnce(),
    ) -> BybitWsResult<()> {
        let mut options = self
            .option_subscriptions
            .as_ref()
            .expect("Option WebSocket must track option subscriptions")
            .lock();

        let wake = || {
            sender
                .send(HandlerCommand::SendOptionSubscriptions {
                    topics: vec![topic.to_string()],
                })
                .map_err(|e| e.to_string())
        };

        if subscribe {
            self.ensure_subscription_sender(sender)?;

            if self.subscriptions.get_reference_count(topic) == 0 {
                self.validate_option_topic_limit(topic)?;

                // The handler takes the option lock before reading the queued operation
                wake().map_err(|e| {
                    BybitWsError::Send(format!("Failed to send subscribe command: {e}"))
                })?;

                self.subscriptions.mark_subscribe(topic);
                options.enqueue(topic, OptionSubscription::Subscribe(None));
            }

            self.subscriptions.add_reference(topic);
        } else if self.subscriptions.remove_reference(topic) {
            self.subscriptions.mark_unsubscribe(topic);

            let queued = !options.discard_unsent_replay(topic)
                && !self.signal.load(Ordering::Relaxed)
                && wake()
                    .inspect_err(|e| log::debug!("Failed to send unsubscribe command: error={e}"))
                    .is_ok();

            if queued {
                options.enqueue(topic, OptionSubscription::Unsubscribe);
            } else {
                self.subscriptions.confirm_unsubscribe(topic);
            }
        }

        publish();
        Ok(())
    }

    fn ensure_subscription_sender(
        &self,
        sender: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
    ) -> BybitWsResult<()> {
        if self.signal.load(Ordering::Relaxed) || sender.is_closed() {
            return Err(BybitWsError::Send(
                "Failed to send subscribe command: channel closed".to_string(),
            ));
        }

        Ok(())
    }

    fn validate_option_topic_limit(&self, topic: &str) -> BybitWsResult<()> {
        // The option lock keeps topics from moving between the three disjoint tracker states
        let subscribing = self.subscriptions.pending_subscribe();
        let unsubscribing = self.subscriptions.pending_unsubscribe();
        let occupied = self.subscriptions.len()
            + subscribing
                .values()
                .map(|symbols| symbols.len())
                .sum::<usize>()
            + unsubscribing
                .values()
                .map(|symbols| symbols.len())
                .sum::<usize>();

        if occupied < BYBIT_OPTION_SUBSCRIPTION_LIMIT {
            return Ok(());
        }

        let (channel, symbol) = split_topic(topic, self.subscriptions.delimiter());

        let already_occupied = symbol
            .filter(|symbol| !symbol.is_empty())
            .and_then(|symbol| Ustr::from_existing(channel).zip(Ustr::from_existing(symbol)))
            .is_some_and(|(channel, symbol)| {
                self.subscriptions.is_subscribed(&channel, &symbol)
                    || unsubscribing
                        .get(&channel)
                        .is_some_and(|symbols| symbols.contains(&symbol))
            });

        Self::validate_option_subscription_count(occupied + usize::from(!already_occupied))
    }

    /// Subscribes to bar updates for an instrument and interval.
    ///
    /// Bybit klines require `EXTERNAL` aggregation, `LAST` prices, and a supported interval.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client targets an options stream or the bar type uses an option instrument.
    /// - The bar type does not meet the kline requirements.
    /// - The client cannot queue the subscription.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/public/kline>
    pub async fn subscribe_bars(&self, bar_type: BarType) -> BybitWsResult<()> {
        let topic = self.validated_bar_topic(bar_type)?;
        let _guard = self.subscription_guard.lock().await;

        // Coordinate with reference counting to avoid duplicate cache entries
        if self.subscriptions.get_reference_count(&topic) == 0 {
            self.bar_types_cache.insert(topic.clone(), bar_type);
        }

        self.subscribe_locked(vec![topic]).await
    }

    /// Releases one subscription to bar updates for an instrument and interval.
    ///
    /// Other subscriptions to the same topic stay active.
    ///
    /// # Errors
    ///
    /// Returns an error if the client or bar type does not meet the kline requirements in
    /// [`Self::subscribe_bars`].
    pub async fn unsubscribe_bars(&self, bar_type: BarType) -> BybitWsResult<()> {
        let topic = self.validated_bar_topic(bar_type)?;
        let _guard = self.subscription_guard.lock().await;

        // Coordinate with reference counting to preserve cache for other subscribers
        if self.subscriptions.get_reference_count(&topic) == 1 {
            self.bar_types_cache.remove(&topic);
        }

        self.unsubscribe_locked(vec![topic], None).await
    }

    pub(crate) fn queue_bar_subscription(
        &self,
        bar_type: BarType,
        interval: BybitKlineInterval,
        subscribe: bool,
    ) -> BybitWsResult<()> {
        let topic = bar_topic(bar_type, interval);
        self.queue_data_subscription(&topic, subscribe, |active| {
            if active {
                self.bar_types_cache.insert(topic.clone(), bar_type);
            } else {
                self.bar_types_cache.remove(&topic);
            }
        })
    }

    fn validated_bar_topic(&self, bar_type: BarType) -> BybitWsResult<String> {
        let interval = live_bar_type_to_bybit_interval(bar_type, self.product_type)
            .map_err(|e| BybitWsError::ClientError(e.to_string()))?;
        Ok(bar_topic(bar_type, interval))
    }

    /// Subscribes to order updates.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails or if not authenticated.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/private/order>
    pub async fn subscribe_orders(&self) -> BybitWsResult<()> {
        if !self.requires_auth {
            return Err(BybitWsError::Authentication(
                "Order subscription requires authentication".to_string(),
            ));
        }
        self.subscribe(vec![BybitWsPrivateChannel::Order.as_ref().to_string()])
            .await
    }

    /// Unsubscribes from order updates.
    pub async fn unsubscribe_orders(&self) -> BybitWsResult<()> {
        self.unsubscribe(vec![BybitWsPrivateChannel::Order.as_ref().to_string()])
            .await
    }

    /// Subscribes to execution/fill updates.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails or if not authenticated.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/private/execution>
    pub async fn subscribe_executions(&self) -> BybitWsResult<()> {
        if !self.requires_auth {
            return Err(BybitWsError::Authentication(
                "Execution subscription requires authentication".to_string(),
            ));
        }
        self.subscribe(vec![BybitWsPrivateChannel::Execution.as_ref().to_string()])
            .await
    }

    /// Unsubscribes from execution/fill updates.
    pub async fn unsubscribe_executions(&self) -> BybitWsResult<()> {
        self.unsubscribe(vec![BybitWsPrivateChannel::Execution.as_ref().to_string()])
            .await
    }

    /// Subscribes to fast execution updates (slim payload, lower latency).
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails or if not authenticated.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/private/fast-execution>
    pub async fn subscribe_executions_fast(&self) -> BybitWsResult<()> {
        if !self.requires_auth {
            return Err(BybitWsError::Authentication(
                "Fast execution subscription requires authentication".to_string(),
            ));
        }
        self.subscribe(vec![
            BybitWsPrivateChannel::ExecutionFast.as_ref().to_string(),
        ])
        .await
    }

    /// Unsubscribes from fast execution updates.
    pub async fn unsubscribe_executions_fast(&self) -> BybitWsResult<()> {
        self.unsubscribe(vec![
            BybitWsPrivateChannel::ExecutionFast.as_ref().to_string(),
        ])
        .await
    }

    /// Subscribes to position updates.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails or if not authenticated.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/private/position>
    pub async fn subscribe_positions(&self) -> BybitWsResult<()> {
        if !self.requires_auth {
            return Err(BybitWsError::Authentication(
                "Position subscription requires authentication".to_string(),
            ));
        }
        self.subscribe(vec![BybitWsPrivateChannel::Position.as_ref().to_string()])
            .await
    }

    /// Unsubscribes from position updates.
    pub async fn unsubscribe_positions(&self) -> BybitWsResult<()> {
        self.unsubscribe(vec![BybitWsPrivateChannel::Position.as_ref().to_string()])
            .await
    }

    /// Subscribes to wallet/balance updates.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription request fails or if not authenticated.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/websocket/private/wallet>
    pub async fn subscribe_wallet(&self) -> BybitWsResult<()> {
        if !self.requires_auth {
            return Err(BybitWsError::Authentication(
                "Wallet subscription requires authentication".to_string(),
            ));
        }
        self.subscribe(vec![BybitWsPrivateChannel::Wallet.as_ref().to_string()])
            .await
    }

    /// Unsubscribes from wallet/balance updates.
    pub async fn unsubscribe_wallet(&self) -> BybitWsResult<()> {
        self.unsubscribe(vec![BybitWsPrivateChannel::Wallet.as_ref().to_string()])
            .await
    }

    pub(crate) async fn require_authenticated_on(
        &self,
        epoch: &ConnectionEpoch,
    ) -> BybitWsResult<()> {
        self.require_authenticated().await?;

        if !self.is_authenticated_on(epoch) {
            return Err(BybitWsError::Authentication(
                "Authenticated WebSocket connection is no longer available".to_string(),
            ));
        }

        Ok(())
    }

    /// Waits for the session to be authenticated, aborting early if the client
    /// enters a terminal state (closed or disconnecting) during the wait.
    async fn require_authenticated(&self) -> BybitWsResult<()> {
        if self.is_closed() {
            return Err(BybitWsError::ClientError(
                "WebSocket client is closed".to_string(),
            ));
        }

        if self.auth_tracker.is_authenticated() {
            return Ok(());
        }

        tokio::select! {
            authenticated = self.auth_tracker.wait_for_authenticated(self.auth_wait_timeout) => {
                if authenticated {
                    Ok(())
                } else {
                    Err(BybitWsError::Authentication(
                        "Must be authenticated".to_string(),
                    ))
                }
            }
            () = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(100)).await;

                    if self.is_closed() {
                        return;
                    }
                }
            } => {
                Err(BybitWsError::ClientError(
                    "WebSocket client closed during authentication wait".to_string(),
                ))
            }
        }
    }

    /// Allocates correlation IDs for product-specific batch chunks.
    #[must_use]
    pub(crate) fn batch_request_ids(category: BybitProductType, order_count: usize) -> Vec<String> {
        let request_count = order_count.div_ceil(batch_send_limit(category));
        (0..request_count)
            .map(|_| UUID4::new().to_string())
            .collect()
    }

    fn batch_category(
        mut categories: impl Iterator<Item = BybitProductType>,
    ) -> BybitWsResult<BybitProductType> {
        let category = categories.next().ok_or_else(|| {
            BybitWsError::ClientError("Batch order request cannot be empty".to_string())
        })?;

        if categories.any(|candidate| candidate != category) {
            return Err(BybitWsError::ClientError(
                "Batch order request cannot mix product categories".to_string(),
            ));
        }
        Ok(category)
    }

    /// Places an order via WebSocket, returning the request ID for correlation.
    ///
    /// # Errors
    ///
    /// Returns an error if the order request fails or if not authenticated.
    pub async fn place_order(&self, params: BybitWsPlaceOrderParams) -> BybitWsResult<String> {
        let req_id = UUID4::new().to_string();
        self.place_order_with_id(params, req_id.clone(), None)
            .await?;
        Ok(req_id)
    }

    pub(crate) async fn place_order_with_id(
        &self,
        params: BybitWsPlaceOrderParams,
        req_id: String,
        option_price_instrument: Option<InstrumentId>,
    ) -> BybitWsResult<()> {
        self.require_authenticated().await?;
        let category = params.category;

        let referer = self
            .include_referer(&params)
            .then(|| BYBIT_NAUTILUS_BROKER_ID.to_string());

        let command = BybitWsOrderCommand {
            req_id,
            op: BybitWsOrderRequestOp::Create,
            category,
            weight: 1,
            referer,
            args: vec![serde_json::to_value(params)?],
            option_price_instrument,
        };
        self.send_cmd(HandlerCommand::SendOrder { command }).await
    }

    /// Amends an existing order via WebSocket, returning the request ID for correlation.
    ///
    /// # Errors
    ///
    /// Returns an error if the amend request fails or if not authenticated.
    pub async fn amend_order(&self, params: BybitWsAmendOrderParams) -> BybitWsResult<String> {
        let req_id = UUID4::new().to_string();
        self.amend_order_with_id(params, req_id.clone(), None)
            .await?;
        Ok(req_id)
    }

    pub(crate) async fn amend_order_with_id(
        &self,
        params: BybitWsAmendOrderParams,
        req_id: String,
        option_price_instrument: Option<InstrumentId>,
    ) -> BybitWsResult<()> {
        self.require_authenticated().await?;
        let command = BybitWsOrderCommand {
            category: params.category,
            req_id,
            op: BybitWsOrderRequestOp::Amend,
            weight: 1,
            referer: None,
            args: vec![serde_json::to_value(params)?],
            option_price_instrument,
        };
        self.send_cmd(HandlerCommand::SendOrder { command }).await
    }

    /// Cancels an order via WebSocket, returning the request ID for correlation.
    ///
    /// # Errors
    ///
    /// Returns an error if the cancel request fails or if not authenticated.
    pub async fn cancel_order(&self, params: BybitWsCancelOrderParams) -> BybitWsResult<String> {
        let req_id = UUID4::new().to_string();
        self.cancel_order_with_id(params, req_id.clone()).await?;
        Ok(req_id)
    }

    pub(crate) async fn cancel_order_with_id(
        &self,
        params: BybitWsCancelOrderParams,
        req_id: String,
    ) -> BybitWsResult<()> {
        self.require_authenticated().await?;
        let command = BybitWsOrderCommand {
            category: params.category,
            req_id,
            op: BybitWsOrderRequestOp::Cancel,
            weight: 1,
            referer: None,
            args: vec![serde_json::to_value(params)?],
            option_price_instrument: None,
        };
        self.send_cmd(HandlerCommand::SendOrder { command }).await
    }

    /// Batch creates multiple orders via WebSocket, returning the request ID for correlation.
    ///
    /// # Errors
    ///
    /// Returns an error if the batch request fails or if not authenticated.
    pub async fn batch_place_orders(
        &self,
        orders: Vec<BybitWsPlaceOrderParams>,
    ) -> BybitWsResult<Vec<String>> {
        self.batch_place_orders_tracked(orders, None, |_, _| {})
            .await
    }

    pub(crate) async fn batch_place_orders_tracked(
        &self,
        orders: Vec<BybitWsPlaceOrderParams>,
        option_price_instrument: Option<InstrumentId>,
        mut register: impl FnMut(&str, Range<usize>),
    ) -> BybitWsResult<Vec<String>> {
        self.require_authenticated().await?;

        if orders.is_empty() {
            return Ok(Vec::new());
        }

        let category = Self::batch_category(orders.iter().map(|order| order.category))?;
        let limit = batch_send_limit(category);
        let mut limit_attribution = AHashMap::new();
        let mut chunks: Vec<(bool, Vec<BybitWsPlaceOrderParams>)> = Vec::new();

        for order in orders {
            let include = order.order_type != BybitOrderType::Limit
                || *limit_attribution
                    .entry(order.symbol)
                    .or_insert_with(|| self.include_referer(&order));

            match chunks.last_mut() {
                Some((previous, chunk)) if *previous == include && chunk.len() < limit => {
                    chunk.push(order);
                }
                _ => chunks.push((include, vec![order])),
            }
        }

        let mut commands = Vec::with_capacity(chunks.len());
        let mut req_ids = Vec::with_capacity(chunks.len());
        let mut start = 0;
        for (include, chunk) in chunks {
            let end = start + chunk.len();
            let req_id = UUID4::new().to_string();
            commands.push(self.build_batch_place_command(
                chunk,
                req_id.clone(),
                include,
                option_price_instrument,
            )?);
            register(&req_id, start..end);
            req_ids.push(req_id);
            start = end;
        }

        self.send_cmd(HandlerCommand::SendOrders { commands })
            .await?;
        Ok(req_ids)
    }

    fn build_batch_place_command(
        &self,
        orders: Vec<BybitWsPlaceOrderParams>,
        req_id: String,
        include_referer: bool,
        option_price_instrument: Option<InstrumentId>,
    ) -> BybitWsResult<BybitWsOrderCommand> {
        let category = orders[0].category;
        let order_count = orders.len();
        let referer = include_referer.then(|| BYBIT_NAUTILUS_BROKER_ID.to_string());

        let request_items: Vec<BybitWsBatchPlaceItem> = orders
            .into_iter()
            .map(|order| BybitWsBatchPlaceItem {
                symbol: order.symbol,
                side: order.side,
                order_type: order.order_type,
                qty: order.qty,
                is_leverage: order.is_leverage,
                market_unit: order.market_unit,
                price: order.price,
                time_in_force: order.time_in_force,
                order_link_id: order.order_link_id,
                reduce_only: order.reduce_only,
                close_on_trigger: order.close_on_trigger,
                trigger_price: order.trigger_price,
                trigger_by: order.trigger_by,
                trigger_direction: order.trigger_direction,
                tpsl_mode: order.tpsl_mode,
                take_profit: order.take_profit,
                stop_loss: order.stop_loss,
                tp_trigger_by: order.tp_trigger_by,
                sl_trigger_by: order.sl_trigger_by,
                sl_trigger_price: order.sl_trigger_price,
                tp_trigger_price: order.tp_trigger_price,
                sl_order_type: order.sl_order_type,
                tp_order_type: order.tp_order_type,
                sl_limit_price: order.sl_limit_price,
                tp_limit_price: order.tp_limit_price,
                order_iv: order.order_iv,
                smp_type: order.smp_type,
                mmp: order.mmp,
                position_idx: order.position_idx,
                bbo_side_type: order.bbo_side_type,
                bbo_level: order.bbo_level,
                order_filter: order.order_filter,
            })
            .collect();

        let args = BybitWsBatchPlaceOrderArgs {
            category,
            request: request_items,
        };

        Ok(BybitWsOrderCommand {
            req_id,
            op: BybitWsOrderRequestOp::CreateBatch,
            category,
            weight: batch_weight(category, order_count),
            referer,
            args: vec![serde_json::to_value(args)?],
            option_price_instrument,
        })
    }

    /// Batch amends multiple orders via WebSocket.
    ///
    /// # Errors
    ///
    /// Returns an error if the batch request fails or if not authenticated.
    pub async fn batch_amend_orders(
        &self,
        orders: Vec<BybitWsAmendOrderParams>,
    ) -> BybitWsResult<Vec<String>> {
        self.require_authenticated().await?;

        if orders.is_empty() {
            log::warn!("Batch amend orders called with empty orders list");
            return Ok(vec![]);
        }

        let category = Self::batch_category(orders.iter().map(|order| order.category))?;
        let req_ids = Self::batch_request_ids(category, orders.len());
        self.batch_amend_orders_with_ids(orders, req_ids.clone(), None)
            .await?;
        Ok(req_ids)
    }

    pub(crate) async fn batch_amend_orders_with_ids(
        &self,
        orders: Vec<BybitWsAmendOrderParams>,
        req_ids: Vec<String>,
        option_price_instrument: Option<InstrumentId>,
    ) -> BybitWsResult<()> {
        self.require_authenticated().await?;
        let category = Self::batch_category(orders.iter().map(|order| order.category))?;
        let chunk_limit = batch_send_limit(category);
        if req_ids.len() != orders.len().div_ceil(chunk_limit) {
            return Err(BybitWsError::ClientError(
                "Batch request ID count does not match order chunks".to_string(),
            ));
        }

        let mut commands = Vec::with_capacity(req_ids.len());
        for (orders, req_id) in orders.chunks(chunk_limit).zip(req_ids) {
            commands.push(Self::build_batch_amend_command(
                orders.to_vec(),
                req_id,
                option_price_instrument,
            )?);
        }
        self.send_cmd(HandlerCommand::SendOrders { commands }).await
    }

    fn build_batch_amend_command(
        orders: Vec<BybitWsAmendOrderParams>,
        req_id: String,
        option_price_instrument: Option<InstrumentId>,
    ) -> BybitWsResult<BybitWsOrderCommand> {
        let category = orders[0].category;
        let order_count = orders.len();

        let request_items = orders
            .into_iter()
            .map(|order| BybitWsBatchAmendItem {
                symbol: order.symbol,
                order_id: order.order_id,
                order_link_id: order.order_link_id,
                qty: order.qty,
                price: order.price,
                trigger_price: order.trigger_price,
                take_profit: order.take_profit,
                stop_loss: order.stop_loss,
                tp_trigger_by: order.tp_trigger_by,
                sl_trigger_by: order.sl_trigger_by,
                order_iv: order.order_iv,
            })
            .collect();

        let args = BybitWsBatchAmendOrderArgs {
            category,
            request: request_items,
        };

        Ok(BybitWsOrderCommand {
            req_id,
            op: BybitWsOrderRequestOp::AmendBatch,
            category,
            weight: batch_weight(category, order_count),
            referer: None,
            args: vec![serde_json::to_value(args)?],
            option_price_instrument,
        })
    }

    /// Batch cancels multiple orders via WebSocket, returning the request ID for correlation.
    ///
    /// # Errors
    ///
    /// Returns an error if the batch request fails or if not authenticated.
    pub async fn batch_cancel_orders(
        &self,
        orders: Vec<BybitWsCancelOrderParams>,
    ) -> BybitWsResult<Vec<String>> {
        self.require_authenticated().await?;

        if orders.is_empty() {
            log::warn!("Batch cancel orders called with empty orders list");
            return Ok(vec![]);
        }

        let category = Self::batch_category(orders.iter().map(|order| order.category))?;
        let req_ids = Self::batch_request_ids(category, orders.len());
        self.batch_cancel_orders_with_ids(orders, req_ids.clone())
            .await?;
        Ok(req_ids)
    }

    pub(crate) async fn batch_cancel_orders_with_ids(
        &self,
        orders: Vec<BybitWsCancelOrderParams>,
        req_ids: Vec<String>,
    ) -> BybitWsResult<()> {
        self.require_authenticated().await?;

        if orders.is_empty() {
            return Ok(());
        }

        let category = Self::batch_category(orders.iter().map(|order| order.category))?;
        let chunk_limit = batch_send_limit(category);
        if req_ids.len() != orders.len().div_ceil(chunk_limit) {
            return Err(BybitWsError::ClientError(
                "Batch request ID count does not match order chunks".to_string(),
            ));
        }

        let mut commands = Vec::with_capacity(req_ids.len());
        for (orders, req_id) in orders.chunks(chunk_limit).zip(req_ids) {
            commands.push(Self::build_batch_cancel_command(orders.to_vec(), req_id)?);
        }
        self.send_cmd(HandlerCommand::SendOrders { commands }).await
    }

    fn build_batch_cancel_command(
        orders: Vec<BybitWsCancelOrderParams>,
        req_id: String,
    ) -> BybitWsResult<BybitWsOrderCommand> {
        let category = orders[0].category;
        let order_count = orders.len();

        let request_items: Vec<BybitWsBatchCancelItem> = orders
            .into_iter()
            .map(|order| BybitWsBatchCancelItem {
                symbol: order.symbol,
                order_id: order.order_id,
                order_link_id: order.order_link_id,
            })
            .collect();

        let args = BybitWsBatchCancelOrderArgs {
            category,
            request: request_items,
        };

        Ok(BybitWsOrderCommand {
            req_id,
            op: BybitWsOrderRequestOp::CancelBatch,
            category,
            weight: batch_weight(category, order_count),
            referer: None,
            args: vec![serde_json::to_value(args)?],
            option_price_instrument: None,
        })
    }

    /// Submits an order using Nautilus domain objects.
    ///
    /// Loads explicit option price rules from the trade client's instrument cache.
    ///
    /// # Errors
    ///
    /// Returns an error if the session is unauthenticated, the option price is invalid,
    /// the required instrument is missing, or submission fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn submit_order(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        is_quote_quantity: bool,
        time_in_force: Option<TimeInForce>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        is_leverage: bool,
        position_idx: Option<BybitPositionIdx>,
        bbo_side_type: Option<BybitBboSideType>,
        bbo_level: Option<String>,
        smp_type: Option<BybitOrderSmpType>,
    ) -> BybitWsResult<String> {
        let use_cash_price = bbo_side_type.is_none();
        if use_cash_price {
            self.validate_order_price(product_type, instrument_id, price)?;
        }

        let params = self.build_place_order_params(
            product_type,
            instrument_id,
            client_order_id,
            order_side,
            order_type,
            quantity,
            is_quote_quantity,
            time_in_force,
            price,
            trigger_price,
            trigger_type,
            post_only,
            reduce_only,
            is_leverage,
            None,
            None,
            position_idx,
            bbo_side_type,
            bbo_level,
            smp_type,
        )?;

        let req_id = UUID4::new().to_string();
        let option_price_instrument =
            (product_type == BybitProductType::Option && use_cash_price && price.is_some())
                .then_some(instrument_id);
        self.place_order_with_id(params, req_id.clone(), option_price_instrument)
            .await?;
        Ok(req_id)
    }

    /// Modifies an existing order using Nautilus domain objects.
    ///
    /// Loads explicit option price rules from the trade client's instrument cache.
    ///
    /// # Errors
    ///
    /// Returns an error if the session is unauthenticated, the option price is invalid,
    /// the required instrument is missing, or modification fails.
    pub async fn modify_order(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: Option<VenueOrderId>,
        quantity: Option<Quantity>,
        price: Option<Price>,
    ) -> BybitWsResult<String> {
        self.validate_order_price(product_type, instrument_id, price)?;

        let params = self.build_amend_order_params(
            product_type,
            instrument_id,
            venue_order_id,
            Some(client_order_id),
            quantity,
            price,
        )?;

        let req_id = UUID4::new().to_string();
        let option_price_instrument =
            (product_type == BybitProductType::Option && price.is_some()).then_some(instrument_id);
        self.amend_order_with_id(params, req_id.clone(), option_price_instrument)
            .await?;
        Ok(req_id)
    }

    fn validate_order_price(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        price: Option<Price>,
    ) -> BybitWsResult<()> {
        validate_cached_option_price(self.order_instruments(), product_type, instrument_id, price)
            .map_err(|e| BybitWsError::ClientError(format!("{e:#}")))
    }

    fn order_instruments(&self) -> &Arc<AtomicMap<Ustr, InstrumentAny>> {
        self.http_client
            .as_ref()
            .map_or(&self.instruments_cache, |http| &http.instruments_cache)
    }

    /// Cancels an order using Nautilus domain objects.
    ///
    /// # Errors
    ///
    /// Returns an error if cancellation fails or if not authenticated.
    pub async fn cancel_order_by_id(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: Option<VenueOrderId>,
    ) -> BybitWsResult<String> {
        let params = self.build_cancel_order_params(
            product_type,
            instrument_id,
            venue_order_id,
            Some(client_order_id),
        )?;

        self.cancel_order(params).await
    }

    /// Builds order params for placing an order.
    #[expect(clippy::too_many_arguments)]
    pub fn build_place_order_params(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        is_quote_quantity: bool,
        time_in_force: Option<TimeInForce>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        is_leverage: bool,
        take_profit: Option<Price>,
        stop_loss: Option<Price>,
        position_idx: Option<BybitPositionIdx>,
        bbo_side_type: Option<BybitBboSideType>,
        bbo_level: Option<String>,
        smp_type: Option<BybitOrderSmpType>,
    ) -> BybitWsResult<BybitWsPlaceOrderParams> {
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())
            .map_err(|e| BybitWsError::ClientError(e.to_string()))?;
        let raw_symbol = Ustr::from(bybit_symbol.raw_symbol());

        let bybit_side = match order_side {
            OrderSide::Buy => BybitOrderSide::Buy,
            OrderSide::Sell => BybitOrderSide::Sell,
        };

        let (bybit_order_type, is_stop_order) = map_order_type(order_type).map_err(|_| {
            BybitWsError::ClientError(format!("Unsupported order type: {order_type:?}"))
        })?;

        let bybit_tif =
            map_time_in_force(bybit_order_type, time_in_force, post_only).map_err(|tif| {
                BybitWsError::ClientError(format!("Unsupported time in force: {tif:?}"))
            })?;
        let market_unit = spot_market_unit(product_type, bybit_order_type, is_quote_quantity);
        let is_leverage_value = spot_leverage(product_type, is_leverage);
        let (order_filter, trigger_dir) =
            order_trigger_params(product_type, order_type, order_side, is_stop_order);

        let params = BybitWsPlaceOrderParams {
            category: product_type,
            symbol: raw_symbol,
            side: bybit_side,
            order_type: bybit_order_type,
            qty: quantity.to_string(),
            is_leverage: is_leverage_value,
            market_unit,
            price: if bbo_side_type.is_some() {
                None
            } else {
                price.map(|p| p.to_string())
            },
            time_in_force: bybit_tif,
            order_link_id: Some(client_order_id.to_string()),
            reduce_only: reduce_only.filter(|&r| r),
            close_on_trigger: None,
            trigger_price: trigger_price
                .filter(|_| is_stop_order)
                .map(|p| p.to_string()),
            trigger_by: trigger_dir.map(|_| resolve_trigger_type(trigger_type)),
            trigger_direction: trigger_dir.map(|d| d as i32),
            tpsl_mode: if take_profit.is_some() || stop_loss.is_some() {
                Some(BybitTpSlMode::Full)
            } else {
                None
            },
            take_profit: take_profit.map(|p| p.to_string()),
            stop_loss: stop_loss.map(|p| p.to_string()),
            tp_trigger_by: take_profit.map(|_| resolve_trigger_type(trigger_type)),
            sl_trigger_by: stop_loss.map(|_| resolve_trigger_type(trigger_type)),
            sl_trigger_price: None,
            tp_trigger_price: None,
            sl_order_type: None,
            tp_order_type: None,
            sl_limit_price: None,
            tp_limit_price: None,
            order_iv: None,
            smp_type,
            mmp: None,
            position_idx,
            bbo_side_type,
            bbo_level,
            order_filter,
        };

        Ok(params)
    }

    /// Builds order params for amending an order.
    pub fn build_amend_order_params(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        client_order_id: Option<ClientOrderId>,
        quantity: Option<Quantity>,
        price: Option<Price>,
    ) -> BybitWsResult<BybitWsAmendOrderParams> {
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())
            .map_err(|e| BybitWsError::ClientError(e.to_string()))?;
        let raw_symbol = Ustr::from(bybit_symbol.raw_symbol());

        Ok(BybitWsAmendOrderParams {
            category: product_type,
            symbol: raw_symbol,
            order_id: venue_order_id.map(|v| v.to_string()),
            order_link_id: client_order_id.map(|c| c.to_string()),
            qty: quantity.map(|q| q.to_string()),
            price: price.map(|p| p.to_string()),
            trigger_price: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            order_iv: None,
        })
    }

    /// Builds order params for canceling an order via WebSocket.
    ///
    /// # Errors
    ///
    /// Returns an error if symbol parsing fails or if neither `venue_order_id`
    /// nor `client_order_id` is provided.
    pub fn build_cancel_order_params(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        client_order_id: Option<ClientOrderId>,
    ) -> BybitWsResult<BybitWsCancelOrderParams> {
        if venue_order_id.is_none() && client_order_id.is_none() {
            return Err(BybitWsError::ClientError(
                "Either venue_order_id or client_order_id must be provided".to_string(),
            ));
        }

        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())
            .map_err(|e| BybitWsError::ClientError(e.to_string()))?;
        let raw_symbol = Ustr::from(bybit_symbol.raw_symbol());

        Ok(BybitWsCancelOrderParams {
            category: product_type,
            symbol: raw_symbol,
            order_id: venue_order_id.map(|v| v.to_string()),
            order_link_id: client_order_id.map(|c| c.to_string()),
        })
    }

    fn include_referer(&self, order: &BybitWsPlaceOrderParams) -> bool {
        !(order.order_type == BybitOrderType::Limit
            && self
                .http_client
                .as_ref()
                .is_some_and(|http| http.has_maker_rebate(order.category, order.symbol.as_str())))
    }

    fn default_headers() -> Vec<(String, String)> {
        let mut headers = create_standard_nautilus_headers();
        headers.push(("Content-Type".to_string(), "application/json".to_string()));
        headers
    }

    async fn authenticate_if_required(&self) -> BybitWsResult<()> {
        if !self.requires_auth {
            return Ok(());
        }

        let credential = self.credential.as_ref().ok_or_else(|| {
            BybitWsError::Authentication("Credentials required for authentication".to_string())
        })?;

        let expires = jiff::Timestamp::now().as_millisecond() + WEBSOCKET_AUTH_WINDOW_MS;
        let signature = credential.sign_websocket_auth(expires);

        let auth_message = Zeroizing::new(BybitAuthRequest {
            op: BybitWsOperation::Auth,
            args: vec![
                Value::String(credential.api_key().to_string()),
                Value::Number(expires.into()),
                Value::String(signature),
            ],
        });

        let payload = SecretString::from(serde_json::to_string(&*auth_message)?);
        drop(auth_message);

        // Begin auth attempt so succeed() will update state
        let _rx = self.auth_tracker.begin();

        self.cmd_tx
            .read()
            .await
            .send(HandlerCommand::Authenticate { payload })
            .map_err(|e| BybitWsError::Send(format!("Failed to send auth command: {e}")))?;

        Ok(())
    }

    async fn send_cmd(&self, cmd: HandlerCommand) -> BybitWsResult<()> {
        self.cmd_tx
            .read()
            .await
            .send(cmd)
            .map_err(|e| BybitWsError::Send(e.to_string()))
    }
}

impl Drop for BybitWebSocketClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self.task_handle) == 1 && !self.task_handle.is_empty() {
            self.cancellation_token.load().cancel();
            self.signal.store(true, Ordering::Relaxed);
            self.task_handle.abort();
        }
    }
}

#[derive(Debug)]
pub(crate) struct ConnectionEpoch {
    initial: u64,
    current: Arc<AtomicU64>,
}

async fn replay_public_subscriptions(
    subscriptions: &SubscriptionState,
    subscription_guard: &tokio::sync::Mutex<()>,
    replay_guard: &Mutex<()>,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
    handler: &mut BybitWsFeedHandler,
) {
    let _guard = subscription_guard.lock().await;
    let _replay = replay_guard.lock();
    handler.capture_public_commands();
    let topics = subscriptions.reset_after_reconnect();
    replay_subscriptions(topics, cmd_tx);
}

fn replay_authenticated_subscriptions(
    subscriptions: &SubscriptionState,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
) {
    let topics = subscriptions.all_topics();
    for topic in &topics {
        subscriptions.mark_subscribe(topic);
    }

    replay_subscriptions(topics, cmd_tx);
}

fn replay_subscriptions(
    topics: Vec<String>,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
) {
    if topics.is_empty() {
        return;
    }

    log::debug!(
        "Resubscribing to confirmed subscriptions: count={}",
        topics.len()
    );

    let mut payloads = Vec::with_capacity(topics.len());

    for topic in topics {
        if let Ok(payload) = subscription_payload(topic, BybitWsOperation::Subscribe) {
            payloads.push(payload);
        }
    }

    let cmd = HandlerCommand::Subscribe { topics: payloads };
    if let Err(e) = cmd_tx.send(cmd) {
        log::error!("Failed to send resubscribe command: {e}");
    }
}

fn subscription_payloads(topics: Vec<String>, op: &BybitWsOperation) -> BybitWsResult<Vec<String>> {
    topics
        .into_iter()
        .map(|topic| subscription_payload(topic, op.clone()))
        .collect()
}

fn subscription_payload(topic: String, op: BybitWsOperation) -> BybitWsResult<String> {
    let message = BybitSubscription {
        op,
        args: vec![topic.clone()],
        req_id: Some(topic),
    };

    serde_json::to_string(&message).map_err(|e| BybitWsError::Json(e.to_string()))
}

fn orderbook_topic(instrument_id: InstrumentId, depth: u32) -> String {
    let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());
    format!(
        "{}.{depth}.{raw_symbol}",
        BybitWsPublicChannel::OrderBook.as_ref()
    )
}

fn bar_topic(bar_type: BarType, interval: BybitKlineInterval) -> String {
    let instrument_id = bar_type.instrument_id();
    let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());
    format!(
        "{}.{interval}.{raw_symbol}",
        BybitWsPublicChannel::Kline.as_ref()
    )
}

fn ticker_topic(instrument_id: InstrumentId) -> String {
    let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());
    format!("{}.{raw_symbol}", BybitWsPublicChannel::Tickers.as_ref())
}

#[cfg(test)]
pub(crate) mod tests {
    use futures_util::{SinkExt, Stream, StreamExt};
    use nautilus_common::testing::wait_until_async;
    use nautilus_network::{mode::ReconnectRequestOutcome, websocket::auth::AuthState};
    use nautilus_testkit::{clock::with_clock_hold, connection::race_command_with_publication};
    use rstest::rstest;
    use serde_json::json;
    use tokio::{
        io::AsyncReadExt,
        net::{TcpListener, TcpStream},
    };
    use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

    use super::*;
    use crate::{
        common::{
            enums::{BybitMarketUnit, BybitTimeInForce},
            parse::parse_option_instrument,
            testing::{eth_option_definition, eth_option_instrument, load_test_json},
        },
        websocket::{
            handler::tests::create_test_handler, messages::BybitWsFrame, parse_bybit_ws_frame,
        },
    };

    const BTC_OPTION_TICKER: &str = "tickers.BTC-26MAR27-45000-C-USDT";
    const ETH_OPTION_TICKER: &str = "tickers.ETH-26MAR27-1400-C-USDT";

    pub(crate) async fn book_command_channel(
        client: &BybitWebSocketClient,
    ) -> (
        tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
        Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>>,
        SubscriptionState,
    ) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write().await = sender;

        (
            receiver,
            Arc::clone(&client.cmd_tx),
            client.subscriptions.clone(),
        )
    }

    pub(crate) fn option_subscription_state(
        client: &BybitWebSocketClient,
    ) -> (SubscriptionState, Arc<tokio::sync::Mutex<()>>) {
        (
            client.subscriptions.clone(),
            client.subscription_guard.clone(),
        )
    }

    async fn connect_option_client() -> (
        BybitWebSocketClient,
        TcpListener,
        WebSocketStream<TcpStream>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut ws_client = BybitWebSocketClient::new_public_with(
            BybitProductType::Option,
            BybitEnvironment::Testnet,
            Some(format!("ws://{address}")),
            60,
            TransportBackend::default(),
            None,
        );
        let (connected, socket) =
            tokio::join!(ws_client.connect(), accept_option_socket(&listener));
        connected.unwrap();
        (ws_client, listener, socket)
    }

    pub(crate) async fn accept_option_socket(listener: &TcpListener) -> WebSocketStream<TcpStream> {
        let (connection, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        tokio_tungstenite::accept_async(connection).await.unwrap()
    }

    pub(crate) async fn receive_option_request(
        socket: &mut WebSocketStream<TcpStream>,
        op: &str,
        topic: &str,
    ) -> String {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let request: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        let req_id = request["req_id"].as_str().unwrap();
        assert!(
            req_id.parse::<UUID4>().is_ok(),
            "Invalid request ID: {req_id}"
        );
        assert_eq!(
            request,
            json!({"op": op, "args": [topic], "req_id": req_id}),
        );
        req_id.to_string()
    }

    pub(crate) async fn send_option_frame(socket: &mut WebSocketStream<TcpStream>, value: Value) {
        let frame = Message::text(value.to_string());
        socket.send(frame).await.unwrap();
    }

    pub(crate) fn option_response(success_topics: &[&str], fail_topics: &[&str]) -> Value {
        json!({
            "success": !success_topics.is_empty(),
            "conn_id": "test-option",
            "data": {"successTopics": success_topics, "failTopics": fail_topics},
            "type": "COMMAND_RESP",
        })
    }

    pub(crate) async fn await_option_responses(
        socket: &mut WebSocketStream<TcpStream>,
        output: &mut (impl Stream<Item = BybitWsMessage> + Unpin),
    ) {
        let marker = json!({"success": false, "ret_msg": "option response checkpoint"});
        send_option_frame(socket, marker).await;
        let checkpoint = tokio::time::timeout(Duration::from_secs(5), output.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            checkpoint,
            BybitWsMessage::Error(e) if e.message == "option response checkpoint",
        ));
    }

    #[tokio::test]
    async fn option_subscription_ack_keeps_unmatched_topics_pending() {
        let (mut ws_client, _listener, mut socket) = connect_option_client().await;
        let mut output = Box::pin(ws_client.stream());
        let topics = vec![BTC_OPTION_TICKER.to_string(), ETH_OPTION_TICKER.to_string()];
        ws_client.subscribe(topics.clone()).await.unwrap();
        let btc_id = receive_option_request(&mut socket, "subscribe", BTC_OPTION_TICKER).await;
        let eth_id = receive_option_request(&mut socket, "subscribe", ETH_OPTION_TICKER).await;
        assert_ne!(btc_id, eth_id);

        let mut wrong_request = option_response(&[BTC_OPTION_TICKER], &[]);
        wrong_request["req_id"] = json!(eth_id);
        let mut wrong_operation = option_response(&[BTC_OPTION_TICKER], &[]);
        wrong_operation["req_id"] = json!(btc_id);
        wrong_operation["op"] = json!("unsubscribe");
        let wrong_legacy_topic = json!({
            "success": false,
            "op": "subscribe",
            "topic": ETH_OPTION_TICKER,
            "req_id": btc_id,
            "ret_msg": "already subscribed",
        });
        let wrong_legacy_success_topic = json!({
            "success": true,
            "op": "subscribe",
            "topic": ETH_OPTION_TICKER,
            "req_id": btc_id,
        });
        let malformed_legacy_topic = json!({
            "success": true,
            "op": "subscribe",
            "topic": 1,
            "req_id": btc_id,
        });

        for frame in [
            option_response(&[BTC_OPTION_TICKER], &[ETH_OPTION_TICKER]),
            option_response(&[BTC_OPTION_TICKER], &[BTC_OPTION_TICKER]),
            option_response(&["tickers.UNRELATED"], &[]),
            wrong_request,
            wrong_operation,
            wrong_legacy_topic,
            wrong_legacy_success_topic,
            malformed_legacy_topic,
            json!({
                "success": true,
                "op": "subscribe",
                "type": "COMMAND_RESP",
                "data": {"successTopics": [BTC_OPTION_TICKER]},
            }),
        ] {
            send_option_frame(&mut socket, frame).await;
        }

        await_option_responses(&mut socket, &mut output).await;
        let mut pending = ws_client.subscriptions.pending_subscribe_topics();
        pending.sort_unstable();
        assert_eq!(ws_client.subscription_count(), 0);
        assert_eq!(pending, topics);

        let legacy_ack = json!({"success": true, "op": "subscribe", "req_id": btc_id});
        send_option_frame(&mut socket, legacy_ack).await;
        send_option_frame(&mut socket, option_response(&[], &[ETH_OPTION_TICKER])).await;
        send_option_frame(&mut socket, option_response(&[BTC_OPTION_TICKER], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 1);
        assert_eq!(
            ws_client.subscriptions.pending_subscribe_topics(),
            [ETH_OPTION_TICKER]
        );
        assert_eq!(
            ws_client
                .subscriptions
                .get_reference_count(ETH_OPTION_TICKER),
            1
        );

        ws_client
            .unsubscribe(vec![BTC_OPTION_TICKER.to_string()])
            .await
            .unwrap();
        receive_option_request(&mut socket, "unsubscribe", BTC_OPTION_TICKER).await;
        send_option_frame(&mut socket, option_response(&[], &[BTC_OPTION_TICKER])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 0);
        assert_eq!(
            ws_client.subscriptions.pending_unsubscribe_topics(),
            [BTC_OPTION_TICKER]
        );
        assert_eq!(ws_client.subscriptions.all_topics(), [ETH_OPTION_TICKER]);
        ws_client.close().await.unwrap();
    }

    #[tokio::test]
    async fn option_subscription_ack_malformed_auth_does_not_trigger_legacy_replay() {
        let (mut ws_client, _listener, mut socket) = connect_option_client().await;
        let mut output = Box::pin(ws_client.stream());
        ws_client
            .subscribe(vec![BTC_OPTION_TICKER.to_string()])
            .await
            .unwrap();
        receive_option_request(&mut socket, "subscribe", BTC_OPTION_TICKER).await;

        let malformed = json!({"type": "COMMAND_RESP", "success": true, "op": "auth"});
        send_option_frame(&mut socket, malformed).await;
        let marker = json!({"success": false, "ret_msg": "malformed response checkpoint"});
        send_option_frame(&mut socket, marker).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = output.next().await.unwrap();

                if matches!(event, BybitWsMessage::Error(e) if e.message == "malformed response checkpoint") {
                    break;
                }
            }
        })
        .await
        .unwrap();

        ws_client
            .subscribe(vec![ETH_OPTION_TICKER.to_string()])
            .await
            .unwrap();
        receive_option_request(&mut socket, "subscribe", ETH_OPTION_TICKER).await;
        assert_eq!(ws_client.subscription_count(), 0);
        ws_client.close().await.unwrap();
    }

    #[tokio::test]
    async fn option_subscription_ack_serializes_rapid_unsubscribe_and_resubscribe() {
        let (mut ws_client, _listener, mut socket) = connect_option_client().await;
        let mut output = Box::pin(ws_client.stream());
        let topics = vec![BTC_OPTION_TICKER.to_string()];

        ws_client.subscribe(topics.clone()).await.unwrap();
        let initial_id = receive_option_request(&mut socket, "subscribe", BTC_OPTION_TICKER).await;
        ws_client.subscribe(topics.clone()).await.unwrap();
        ws_client.unsubscribe(topics.clone()).await.unwrap();
        ws_client.unsubscribe(topics.clone()).await.unwrap();
        ws_client.subscribe(topics.clone()).await.unwrap();
        ws_client
            .subscribe(vec![ETH_OPTION_TICKER.to_string()])
            .await
            .unwrap();
        receive_option_request(&mut socket, "subscribe", ETH_OPTION_TICKER).await;

        send_option_frame(&mut socket, option_response(&[BTC_OPTION_TICKER], &[])).await;
        let unsubscribe_id =
            receive_option_request(&mut socket, "unsubscribe", BTC_OPTION_TICKER).await;
        assert_ne!(initial_id, unsubscribe_id);
        assert_eq!(ws_client.subscription_count(), 0);
        assert_eq!(
            ws_client
                .subscriptions
                .get_reference_count(BTC_OPTION_TICKER),
            1
        );

        send_option_frame(&mut socket, option_response(&[BTC_OPTION_TICKER], &[])).await;
        let resubscribe_id =
            receive_option_request(&mut socket, "subscribe", BTC_OPTION_TICKER).await;
        assert_ne!(unsubscribe_id, resubscribe_id);
        assert_eq!(ws_client.subscription_count(), 0);

        let mut stale = option_response(&[BTC_OPTION_TICKER], &[]);
        stale["req_id"] = json!(unsubscribe_id);
        stale["op"] = json!("unsubscribe");
        send_option_frame(&mut socket, stale).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 0);

        send_option_frame(&mut socket, option_response(&[BTC_OPTION_TICKER], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 1);
        assert_eq!(
            ws_client.subscriptions.pending_subscribe_topics(),
            [ETH_OPTION_TICKER]
        );

        ws_client.unsubscribe(topics).await.unwrap();
        receive_option_request(&mut socket, "unsubscribe", BTC_OPTION_TICKER).await;
        assert_eq!(
            ws_client.subscriptions.pending_unsubscribe_topics(),
            [BTC_OPTION_TICKER]
        );
        send_option_frame(&mut socket, option_response(&[BTC_OPTION_TICKER], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 0);
        assert!(
            ws_client
                .subscriptions
                .pending_unsubscribe_topics()
                .is_empty()
        );
        assert_eq!(
            ws_client
                .subscriptions
                .get_reference_count(BTC_OPTION_TICKER),
            0
        );
        ws_client.close().await.unwrap();
    }

    #[tokio::test]
    async fn option_subscription_ack_reconnect_replays_only_desired_topics() {
        let (mut ws_client, listener, mut socket) = connect_option_client().await;
        let mut output = Box::pin(ws_client.stream());
        let topics = vec![BTC_OPTION_TICKER.to_string(), ETH_OPTION_TICKER.to_string()];
        ws_client.subscribe(topics).await.unwrap();
        receive_option_request(&mut socket, "subscribe", BTC_OPTION_TICKER).await;
        let eth_id = receive_option_request(&mut socket, "subscribe", ETH_OPTION_TICKER).await;
        send_option_frame(&mut socket, option_response(&[BTC_OPTION_TICKER], &[])).await;
        send_option_frame(&mut socket, option_response(&[ETH_OPTION_TICKER], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 2);

        ws_client
            .unsubscribe(vec![BTC_OPTION_TICKER.to_string()])
            .await
            .unwrap();
        receive_option_request(&mut socket, "unsubscribe", BTC_OPTION_TICKER).await;
        send_option_frame(
            &mut socket,
            option_response(&[BTC_OPTION_TICKER], &[ETH_OPTION_TICKER]),
        )
        .await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(
            ws_client.subscriptions.pending_unsubscribe_topics(),
            [BTC_OPTION_TICKER]
        );

        socket.close(None).await.unwrap();
        let mut replacement = accept_option_socket(&listener).await;
        let replay_id =
            receive_option_request(&mut replacement, "subscribe", ETH_OPTION_TICKER).await;
        let event = tokio::time::timeout(Duration::from_secs(5), output.next())
            .await
            .unwrap();
        assert!(matches!(event, Some(BybitWsMessage::Reconnected)));
        assert_ne!(eth_id, replay_id);
        assert_eq!(ws_client.subscription_count(), 0);
        assert_eq!(
            ws_client.subscriptions.pending_subscribe_topics(),
            [ETH_OPTION_TICKER]
        );
        assert!(
            ws_client
                .subscriptions
                .pending_unsubscribe_topics()
                .is_empty()
        );
        assert_eq!(
            ws_client
                .subscriptions
                .get_reference_count(ETH_OPTION_TICKER),
            1
        );
        assert_eq!(
            ws_client
                .subscriptions
                .get_reference_count(BTC_OPTION_TICKER),
            0
        );

        let mut stale = option_response(&[ETH_OPTION_TICKER], &[]);
        stale["req_id"] = json!(eth_id);
        send_option_frame(&mut replacement, stale).await;
        await_option_responses(&mut replacement, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 0);

        send_option_frame(&mut replacement, option_response(&[ETH_OPTION_TICKER], &[])).await;
        await_option_responses(&mut replacement, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 1);
        assert!(
            ws_client
                .subscriptions
                .pending_subscribe_topics()
                .is_empty()
        );
        ws_client.close().await.unwrap();
    }

    #[tokio::test]
    async fn option_subscription_ack_sequences_book_replacement_writes() {
        let (mut ws_client, _listener, mut socket) = connect_option_client().await;
        let mut output = Box::pin(ws_client.stream());
        let instrument_id = InstrumentId::from("BTC-26MAR27-45000-C-USDT-OPTION.BYBIT");
        let topic = "orderbook.25.BTC-26MAR27-45000-C-USDT";
        let initial_gate = SnapshotGate::default();
        initial_gate.lock().close();
        let book = BookSubscription::new(25);

        let (result, _) = tokio::join!(
            ws_client.subscribe_book(
                instrument_id,
                &book,
                CancellationToken::new(),
                initial_gate.clone()
            ),
            receive_option_request(&mut socket, "subscribe", topic),
        );
        result.unwrap();
        assert!(!initial_gate.lock().is_closed());
        send_option_frame(&mut socket, option_response(&[topic], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 1);

        let rejected_gate = SnapshotGate::default();
        rejected_gate.lock().close();
        let result = ws_client.resubscribe_book(
            instrument_id,
            25,
            CancellationToken::new(),
            rejected_gate.clone(),
        );

        let reject_removal = async {
            receive_option_request(&mut socket, "unsubscribe", topic).await;
            send_option_frame(&mut socket, option_response(&[], &[topic])).await;
        };

        let (result, ()) = tokio::join!(result, reject_removal);
        assert!(matches!(result, Err(BybitWsError::Transport(_))));
        assert!(rejected_gate.lock().is_closed());
        assert_eq!(ws_client.subscriptions.pending_subscribe_topics(), [topic]);

        let replacement_gate = SnapshotGate::default();
        replacement_gate.lock().close();
        let result = ws_client.resubscribe_book(
            instrument_id,
            25,
            CancellationToken::new(),
            replacement_gate.clone(),
        );

        let replace_subscription = async {
            receive_option_request(&mut socket, "unsubscribe", topic).await;
            assert!(replacement_gate.lock().is_closed());
            ws_client
                .subscribe(vec![ETH_OPTION_TICKER.to_string()])
                .await
                .unwrap();
            receive_option_request(&mut socket, "subscribe", ETH_OPTION_TICKER).await;
            send_option_frame(&mut socket, option_response(&[topic], &[])).await;
            receive_option_request(&mut socket, "subscribe", topic).await;
        };

        let (result, ()) = tokio::join!(result, replace_subscription);
        result.unwrap();
        assert!(!replacement_gate.lock().is_closed());
        assert_eq!(ws_client.subscription_count(), 0);
        send_option_frame(&mut socket, option_response(&[topic], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(ws_client.subscription_count(), 1);
        assert_eq!(
            ws_client.subscriptions.pending_subscribe_topics(),
            [ETH_OPTION_TICKER]
        );
        ws_client.close().await.unwrap();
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
        let mut ws_client = BybitWebSocketClient::new_public(Some(url), 30);
        let observer = ws_client.clone();
        let published = ws_client.clone();
        let prior_bar = BarType::from("ETHUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
        ws_client.trade_subs.insert(prior_bar.instrument_id());
        ws_client
            .bar_types_cache
            .insert("kline.5.ETHUSDT".to_string(), prior_bar);
        let expected = serde_json::json!({
            "op": "subscribe",
            "args": [
                "publicTrade.BTCUSDT"
            ]
        });

        let command = HandlerCommand::Subscribe {
            topics: vec![expected.to_string()],
        };

        race_command_with_publication(
            Arc::clone(&ws_client.cmd_tx),
            ws_client.connect(),
            move || {
                assert!(published.trade_subs.load().is_empty());
                assert!(published.bar_types_cache.load().is_empty());
                command
            },
            || observer.is_active(),
        )
        .await
        .expect("connect failed");
        let received = tokio::time::timeout(Duration::from_secs(2), received_rx.recv()).await;
        ws_client.close().await.expect("disconnect failed");
        server.abort();

        let payload = received
            .expect("startup command must reach server")
            .unwrap();
        assert_eq!(payload, expected);
    }

    #[rstest]
    #[tokio::test]
    async fn test_typed_registration_during_sender_publication() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut client = BybitWebSocketClient::new_public(Some(url), 30);
        let observer = client.clone();
        let instrument = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");

        let server = tokio::spawn(async move {
            let mut socket = accept_option_socket(&listener).await;
            let mut topics = Vec::new();

            for _ in 0..2 {
                let frame = socket.next().await.unwrap().unwrap();
                let payload: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(payload["op"], "subscribe");
                let args = payload["args"].as_array().unwrap();
                assert_eq!(args.len(), 1);
                topics.push(args[0].as_str().unwrap().to_string());
            }

            (socket, topics)
        });

        let sender = Arc::clone(&client.cmd_tx);

        {
            let publication = sender.read().await;
            let mut connect = std::pin::pin!(client.connect());
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    assert!(futures_util::poll!(&mut connect).is_pending());

                    if sender.try_read().is_err() {
                        break;
                    }

                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("connect must wait to publish its sender");

            let mut subscribe = std::pin::pin!(async {
                tokio::try_join!(
                    observer.subscribe_trades(instrument),
                    observer.subscribe_bars(bar_type)
                )
            });
            assert!(futures_util::poll!(&mut subscribe).is_pending());
            drop(publication);

            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::try_join!(connect, subscribe)
            })
            .await
            .unwrap()
            .unwrap();
        }

        let (_socket, mut topics) = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        topics.sort_unstable();
        assert_eq!(topics, ["kline.1.BTCUSDT", "publicTrade.BTCUSDT"]);
        let trades = observer.trade_subs.load();
        let bars = observer.bar_types_cache.load();
        assert_eq!((trades.len(), trades.contains(&instrument)), (1, true));
        assert_eq!(
            (bars.len(), bars.get("kline.1.BTCUSDT")),
            (1, Some(&bar_type))
        );
        client.close().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_typed_metadata_waits_for_subscription_registration() {
        let client = BybitWebSocketClient::new_public(None, 20);
        let observer = client.clone();
        let (_commands, _, subscriptions) = book_command_channel(&client).await;
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");
        let trade_topic = "publicTrade.BTCUSDT";
        let bar_topic = "kline.1.BTCUSDT";

        let guard = client.subscription_guard.lock().await;
        let mut subscribe = std::pin::pin!(async {
            tokio::try_join!(
                observer.subscribe_trades(instrument_id),
                observer.subscribe_bars(bar_type)
            )
        });
        assert!(futures_util::poll!(&mut subscribe).is_pending());
        assert!(observer.trade_subs.load().is_empty());
        assert!(observer.bar_types_cache.load().is_empty());
        assert!(subscriptions.all_topics().is_empty());
        drop(guard);
        subscribe.await.unwrap();

        let guard = client.subscription_guard.lock().await;
        let mut unsubscribe = std::pin::pin!(async {
            tokio::try_join!(
                observer.unsubscribe_trades(instrument_id),
                observer.unsubscribe_bars(bar_type)
            )
        });
        assert!(futures_util::poll!(&mut unsubscribe).is_pending());
        assert!(observer.trade_subs.contains(&instrument_id));
        assert_eq!(
            observer.bar_types_cache.load().get(bar_topic).copied(),
            Some(bar_type)
        );
        assert_eq!(subscriptions.get_reference_count(trade_topic), 1);
        assert_eq!(subscriptions.get_reference_count(bar_topic), 1);
        drop(guard);
        unsubscribe.await.unwrap();

        assert!(observer.trade_subs.load().is_empty());
        assert!(observer.bar_types_cache.load().is_empty());
        assert!(subscriptions.all_topics().is_empty());
    }

    #[rstest]
    #[case("wss://stream.example.com/feed", "wss://stream.example.com")]
    #[case(
        "wss://SYN-user:SYN-password@stream.example.com:9443/SYN-path?token=SYN-query#SYN-fragment",
        "wss://stream.example.com:9443"
    )]
    #[case("https://ab12cd34ef56gh78.example.com/SYN-path", "<redacted>")]
    fn test_debug_preserves_url_origin(#[case] url: &str, #[case] origin: &str) {
        let client = BybitWebSocketClient::new_public(Some(url.to_string()), 30);
        let debug = format!("{client:?}");
        assert!(debug.contains(&format!("url: {origin:?}")));
        assert!(!debug.contains("SYN-"));
        assert_eq!(client.url.expose(), url);
    }

    #[rstest]
    fn test_debug_keeps_configured_secret_origin_redacted_without_stored_credential() {
        let url = "wss://secret99.example.com/v5/public/linear";
        let client = BybitWebSocketClient::new_public(Some(url.to_string()), 30)
            .redact_secret_origin(Some("secret99"), None);
        let debug = format!("{client:?}");

        assert!(debug.contains("url: \"<redacted>\""));
        assert!(!debug.contains("secret99"));
        assert_eq!(client.url.expose(), url);
    }

    #[rstest]
    fn test_debug_redacts_origin_containing_api_secret() {
        let client = BybitWebSocketClient::new_private(
            BybitEnvironment::Testnet,
            Some("test-key".to_string()),
            Some("secret99".to_string()),
            Some("wss://secret99.example.com/v5/private".to_string()),
            30,
            TransportBackend::default(),
            None,
        );
        let debug = format!("{client:?}");

        assert!(debug.contains("url: \"<redacted>\""));
        assert!(!debug.contains("secret99"));
    }

    #[tokio::test]
    async fn test_drop_clone_does_not_cancel_handler() {
        let client = BybitWebSocketClient::new_public(Some("wss://test".to_string()), 30);
        let cancellation_token = CancellationToken::new();
        client
            .cancellation_token
            .store(Arc::new(cancellation_token.clone()));
        client
            .task_handle
            .insert(get_runtime().spawn(std::future::pending()));
        let clone = client.clone();

        drop(clone);

        assert!(!cancellation_token.is_cancelled());
        assert!(!client.task_handle.is_empty());
    }

    #[tokio::test]
    async fn shutdown_during_batch_quota_wait_rejects_unwritten_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (requests_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();

            while let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) =
                socket.next().await
            {
                let payload: Value = serde_json::from_str(&text).unwrap();
                if payload["op"] == "auth" {
                    socket
                        .send(tokio_tungstenite::tungstenite::Message::text(
                            load_test_json("ws_auth_success.json"),
                        ))
                        .await
                        .unwrap();
                } else {
                    requests_tx
                        .send(payload["reqId"].as_str().unwrap().to_string())
                        .unwrap();
                }
            }
        });

        let mut client = BybitWebSocketClient::new_private(
            BybitEnvironment::Testnet,
            Some("shutdown-batch-key".to_string()),
            Some("test-secret".to_string()),
            Some(url),
            30,
            TransportBackend::default(),
            None,
        );
        client.connect().await.unwrap();
        let mut messages = std::pin::pin!(client.stream());
        client.rate_limiter.observe_account(
            "/v5/order/create-batch",
            Some(BybitProductType::Linear),
            1,
            1,
            None,
        );

        let batch = |id: &str| BybitWsOrderCommand {
            req_id: id.to_string(),
            op: BybitWsOrderRequestOp::CreateBatch,
            category: BybitProductType::Linear,
            weight: 1,
            referer: None,
            args: vec![serde_json::json!({"category": "linear"})],
            option_price_instrument: None,
        };

        client
            .send_cmd(HandlerCommand::SendOrders {
                commands: vec![batch("first"), batch("second")],
            })
            .await
            .unwrap();

        let first = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap();
        assert_eq!(first.as_deref(), Some("first"));
        client.begin_shutdown();

        let rejected = tokio::time::timeout(Duration::from_secs(5), async {
            let mut rejected = Vec::new();

            while let Some(message) = messages.next().await {
                if let BybitWsMessage::OrderNotSent { request_id, .. } = message {
                    rejected.push(request_id);
                }
            }

            rejected
        })
        .await
        .unwrap();

        client.close().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(requests.recv().await, None);
        assert_eq!(rejected, ["second"]);
    }

    #[tokio::test]
    async fn test_reauthentication_without_reply_fails_authentication() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (reauth_tx, reauth_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let mut first = tokio_tungstenite::accept_async(first).await.unwrap();
            first.next().await.unwrap().unwrap();
            first
                .send(tokio_tungstenite::tungstenite::Message::text(
                    load_test_json("ws_auth_success.json"),
                ))
                .await
                .unwrap();
            drop(first);
            let (replacement, _) = listener.accept().await.unwrap();
            let mut replacement = tokio_tungstenite::accept_async(replacement).await.unwrap();
            // The venue never replies to re-authentication
            reauth_tx
                .send(replacement.next().await.unwrap().unwrap())
                .unwrap();
            std::future::pending::<()>().await;
        });

        let mut client = BybitWebSocketClient::new_private(
            BybitEnvironment::Testnet,
            Some("test_api_key".to_string()),
            Some("test_api_secret".to_string()),
            Some(format!("ws://{addr}")),
            20,
            TransportBackend::default(),
            None,
        );
        client.set_auth_wait_timeout(Duration::from_millis(200));
        client.connect().await.unwrap();
        let reauth = tokio::time::timeout(Duration::from_secs(10), reauth_rx)
            .await
            .unwrap()
            .unwrap();
        let payload: Value = serde_json::from_str(reauth.to_text().unwrap()).unwrap();
        wait_until_async(
            || async { client.auth_tracker.auth_state() == AuthState::Failed },
            Duration::from_secs(2),
        )
        .await;

        assert_eq!(payload["op"], "auth");
        client.close().await.unwrap();
        server.abort();
    }

    // An unconnected client rejects every command, so success proves nothing was sent
    #[tokio::test]
    async fn test_subscribe_book_opens_gate_for_held_topic_without_sending() {
        let client = BybitWebSocketClient::new_public(None, 20);
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let topic = "orderbook.1.BTCUSDT";
        assert!(client.subscriptions.add_reference(topic));
        let gate = SnapshotGate::default();
        gate.lock().close();
        let book = BookSubscription::new(1);

        let result = client
            .subscribe_book(instrument_id, &book, CancellationToken::new(), gate.clone())
            .await;

        assert!(result.is_ok());
        assert!(!gate.lock().is_closed());
        assert_eq!(client.subscriptions.get_reference_count(topic), 2);
    }

    #[rstest]
    #[case::unshared(false)]
    #[case::shared_quotes(true)]
    #[tokio::test]
    async fn test_cancelled_book_does_not_register_after_unsubscribe(#[case] quotes: bool) {
        let client = BybitWebSocketClient::new_public(None, 20);
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");

        let depth = if quotes { 1 } else { 50 };
        let topic = orderbook_topic(instrument_id, depth);
        let book = BookSubscription::new(depth);
        let cancel = CancellationToken::new();
        let gate = SnapshotGate::default();
        gate.lock().close();
        let (mut commands, _, subscriptions) = book_command_channel(&client).await;

        let replay = if quotes {
            client
                .subscribe_orderbook(instrument_id, depth)
                .await
                .unwrap();
            assert!(matches!(
                commands.try_recv().unwrap(),
                HandlerCommand::Subscribe { .. }
            ));
            subscriptions.confirm_subscribe(&topic);
            vec![topic.clone()]
        } else {
            Vec::new()
        };

        let guard = client.subscription_guard.lock().await;
        let mut unsubscribe = std::pin::pin!(client.unsubscribe_book(instrument_id, &book));
        let mut subscribe = std::pin::pin!(client.subscribe_book(
            instrument_id,
            &book,
            cancel.clone(),
            gate.clone()
        ));
        assert!(futures_util::poll!(&mut unsubscribe).is_pending());
        assert!(futures_util::poll!(&mut subscribe).is_pending());
        cancel.cancel();
        drop(guard);
        unsubscribe.await.unwrap();
        subscribe.await.unwrap();

        assert_eq!(
            subscriptions.get_reference_count(&topic),
            usize::from(quotes)
        );
        assert_eq!(subscriptions.all_topics(), replay);
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert!(gate.lock().is_closed());
        commands.try_recv().unwrap_err();
    }

    #[rstest]
    #[case::unshared(false)]
    #[case::shared_book(true)]
    #[tokio::test]
    async fn test_cancelled_quote_does_not_register_after_unsubscribe(#[case] book_active: bool) {
        let ws_client = BybitWebSocketClient::new_public(None, 20);
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let topic = "orderbook.1.BTCUSDT";
        let book = BookSubscription::new(1);
        let quote = BookSubscription::new(1);
        let cancel = CancellationToken::new();
        let (mut commands, _, subscriptions) = book_command_channel(&ws_client).await;

        if book_active {
            let mut subscribe = std::pin::pin!(ws_client.subscribe_book(
                instrument_id,
                &book,
                CancellationToken::new(),
                SnapshotGate::default(),
            ));
            assert!(futures_util::poll!(&mut subscribe).is_pending());

            let HandlerCommand::SubscribeBook { completion, .. } = commands.try_recv().unwrap()
            else {
                panic!("Expected the book subscribe");
            };

            completion.send(Ok(())).unwrap();
            subscribe.await.unwrap();
            subscriptions.confirm_subscribe(topic);
        }

        let guard = ws_client.subscription_guard.lock().await;
        let mut unsubscribe = std::pin::pin!(ws_client.unsubscribe_book(instrument_id, &quote));
        let mut subscribe =
            std::pin::pin!(ws_client.subscribe_quote(instrument_id, &quote, &cancel));
        assert!(futures_util::poll!(&mut unsubscribe).is_pending());
        assert!(futures_util::poll!(&mut subscribe).is_pending());
        cancel.cancel();
        drop(guard);
        unsubscribe.await.unwrap();
        assert_eq!(
            subscriptions.get_reference_count(topic),
            usize::from(book_active)
        );
        subscribe.await.unwrap();

        let expected = if book_active { vec![topic] } else { Vec::new() };
        assert_eq!(
            subscriptions.get_reference_count(topic),
            usize::from(book_active)
        );
        assert_eq!(subscriptions.all_topics(), expected);
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        commands.try_recv().unwrap_err();
    }

    #[tokio::test]
    async fn test_trade_subscription_rolls_back_if_sender_closes_during_registration() {
        let client = BybitWebSocketClient::new_public(None, 20);
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let (commands, _, subscriptions) = book_command_channel(&client).await;
        let commands = std::cell::RefCell::new(commands);
        let active = std::cell::Cell::new(false);
        let result = client.queue_trade_subscription(instrument_id, true, |subscribed| {
            active.set(subscribed);

            if subscribed {
                commands.borrow_mut().close();
            }
        });

        assert!(matches!(result, Err(BybitWsError::Send(_))));
        assert!(!active.get());
        assert!(client.trade_subs.is_empty());
        assert_eq!(subscriptions.get_reference_count("publicTrade.BTCUSDT"), 0);
        assert!(subscriptions.all_topics().is_empty());
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert!(commands.borrow().is_empty());
    }

    #[rstest]
    #[case::trade(true, "publicTrade.BTCUSDT")]
    #[case::bar(false, "kline.1.BTCUSDT")]
    #[tokio::test]
    async fn test_subscription_state_at_handler_wake(#[case] trade: bool, #[case] topic: &str) {
        use std::task::{Context, Wake, Waker};

        struct SubscriptionWake {
            client: BybitWebSocketClient,
            snapshots: std::sync::mpsc::Sender<(bool, bool, bool)>,
        }

        impl Wake for SubscriptionWake {
            fn wake(self: Arc<Self>) {
                self.snapshots
                    .send((
                        self.client.replay_guard.is_locked(),
                        !self.client.trade_subs.is_empty(),
                        !self.client.bar_types_cache.is_empty(),
                    ))
                    .unwrap();
            }
        }

        let client = BybitWebSocketClient::new_public(None, 20);
        let (mut commands, sender, subscriptions) = book_command_channel(&client).await;
        let sender = sender.read().await.clone();
        let bar = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");

        let update = |subscribe| {
            if trade {
                client.queue_trade_subscription(bar.instrument_id(), subscribe, |_| ())
            } else {
                client.queue_bar_subscription(bar, BybitKlineInterval::Minute1, subscribe)
            }
            .unwrap();
        };

        let (tx, rx) = std::sync::mpsc::channel();

        let waker = Waker::from(Arc::new(SubscriptionWake {
            client: client.clone(),
            snapshots: tx,
        }));

        let mut cx = Context::from_waker(&waker);
        assert!(commands.poll_recv(&mut cx).is_pending());

        let mut check = |active: bool| {
            assert_eq!(
                rx.try_recv().unwrap(),
                (true, active && trade, active && !trade)
            );

            let topics = match commands.try_recv().unwrap() {
                HandlerCommand::Subscribe { topics } if active => topics,
                HandlerCommand::Unsubscribe { topics } if !active => topics,
                _ => panic!("Unexpected subscription command for {topic}"),
            };

            assert_eq!(topics.len(), 1);
            assert_eq!(
                serde_json::from_str::<Value>(&topics[0]).unwrap()["args"],
                json!([topic])
            );
            assert!(commands.poll_recv(&mut cx).is_pending());
        };

        let replay = || async {
            replay_public_subscriptions(
                &subscriptions,
                &client.subscription_guard,
                &client.replay_guard,
                &sender,
                &mut create_test_handler(),
            )
            .await;
        };

        update(true);
        check(true);
        replay().await;
        check(true);

        let guard = client.subscription_guard.lock().await;
        let mut replay = std::pin::pin!(replay());
        assert!(futures_util::poll!(&mut replay).is_pending());
        update(false);
        check(false);
        drop(guard);
        replay.await;
        assert!(commands.is_empty());
    }

    #[rstest]
    #[case::brief_loss(false)]
    #[case::extended_loss(true)]
    #[tokio::test]
    async fn test_public_replay_replaces_buffered_and_queued_commands(
        #[case] extended: bool,
        #[values(true, false)] retire: bool,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (message_handler, raw_rx) = channel_epoch_message_handler();
        let address = listener.local_addr().unwrap();
        let config = WebSocketConfig::builder()
            .url(format!("ws://{address}"))
            .connect_timeout_ms(5_000)
            .reconnect_delay_initial_ms(10)
            .build()
            .unwrap();
        let connect = WebSocketClient::epoch_builder()
            .config(config)
            .epoch_handler(message_handler)
            .connect();
        let (transport, _first) = tokio::join!(connect, accept_option_socket(&listener));
        let transport = transport.unwrap();
        let reconnect = transport.reconnect_handle();

        let ws_client = BybitWebSocketClient::new_public(None, 20);
        let (commands, sender, subscriptions) = book_command_channel(&ws_client).await;
        let sender = sender.read().await.clone();

        let mut handler = BybitWsFeedHandler::new(
            CancellationToken::new(),
            commands,
            raw_rx,
            tokio::sync::mpsc::unbounded_channel().0,
            ws_client.auth_tracker.clone(),
            AUTH_WAIT_TIMEOUT,
            subscriptions.clone(),
            false,
            None,
            Arc::clone(ws_client.order_instruments()),
            ws_client.rate_limiter.clone(),
            Arc::clone(&ws_client.recv_window_ms),
        );

        sender.send(HandlerCommand::SetClient(transport)).unwrap();

        let btc = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let eth = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let bar = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");
        let interval = BybitKlineInterval::Minute1;
        ws_client
            .queue_trade_subscription(btc, true, |_| ())
            .unwrap();
        ws_client
            .queue_bar_subscription(bar, interval, true)
            .unwrap();
        ws_client
            .queue_bar_subscription(bar, interval, true)
            .unwrap();

        // Poll the handler through enqueue, then request reconnect before the writer runs
        let mut next = Box::pin(handler.next());
        assert!(futures_util::poll!(&mut next).is_pending());
        assert_eq!(
            reconnect.request_reconnect(),
            ReconnectRequestOutcome::Accepted
        );

        if retire {
            ws_client
                .queue_trade_subscription(btc, false, |_| ())
                .unwrap();
        }

        ws_client
            .queue_bar_subscription(bar, interval, false)
            .unwrap();
        ws_client.subscribe_ticker(btc).await.unwrap();
        assert!(futures_util::poll!(&mut next).is_pending());

        if extended {
            let fail_attempt = async {
                let mut attempt = tokio::time::timeout(Duration::from_secs(10), async {
                    let (mut attempt, _) = listener.accept().await.unwrap();
                    let mut request = [0; 4];
                    attempt.read_exact(&mut request).await.unwrap();
                    assert_eq!(&request, b"GET ");
                    attempt
                })
                .await
                .unwrap();

                // Withhold the upgrade past the retry budget and observe the peer close
                tokio::time::pause();
                with_clock_hold("failed reconnect handshake", async {
                    tokio::time::advance(Duration::from_secs(125)).await;
                    attempt.read_to_end(&mut Vec::new()).await.unwrap();
                })
                .await;

                tokio::time::resume();
            };

            tokio::select! {
                biased;
                event = &mut next => panic!("Unexpected message: {event:?}"),
                () = fail_attempt => {}
            }
        }

        let mut replacement = accept_option_socket(&listener).await;
        let event = tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .unwrap();
        assert!(matches!(event, Some(BybitWsMessage::Reconnected)));

        // These commands are still queued when the reconnect branch snapshots intent
        ws_client
            .queue_trade_subscription(eth, true, |_| ())
            .unwrap();
        ws_client.subscribe_ticker(eth).await.unwrap();
        ws_client.unsubscribe_ticker(eth).await.unwrap();
        replay_public_subscriptions(
            &subscriptions,
            &ws_client.subscription_guard,
            &ws_client.replay_guard,
            &sender,
            &mut handler,
        )
        .await;
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(subscriptions.get_reference_count("kline.1.BTCUSDT"), 1);

        ws_client
            .queue_trade_subscription(eth, false, |_| ())
            .unwrap();
        ws_client.subscribe_ticker(eth).await.unwrap();

        let receive = async {
            let mut expected = vec![
                ("subscribe", "kline.1.BTCUSDT"),
                ("subscribe", "publicTrade.ETHUSDT"),
                ("subscribe", "tickers.BTCUSDT"),
                ("unsubscribe", "publicTrade.ETHUSDT"),
                ("subscribe", "tickers.ETHUSDT"),
            ];

            if !retire {
                expected.insert(1, ("subscribe", "publicTrade.BTCUSDT"));
            }

            for (op, topic) in expected {
                let frame = replacement.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(request, json!({"op": op, "args": [topic], "req_id": topic}));
            }
        };

        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(5), receive) => result.unwrap(),
            event = handler.next() => panic!("Unexpected message: {event:?}"),
        }
        sender.send(HandlerCommand::Disconnect).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap();
        assert!(event.is_none());
    }

    #[tokio::test]
    async fn test_public_replay_waits_for_final_quote_release() {
        let ws_client = BybitWebSocketClient::new_public(None, 20);
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let topic = "orderbook.1.BTCUSDT";
        let quote = BookSubscription::new(1);
        let cancel = CancellationToken::new();
        let (mut commands, sender, subscriptions) = book_command_channel(&ws_client).await;
        let sender = sender.read().await.clone();
        ws_client
            .subscribe_quote(instrument_id, &quote, &cancel)
            .await
            .unwrap();
        assert!(matches!(
            commands.try_recv().unwrap(),
            HandlerCommand::Subscribe { .. }
        ));
        subscriptions.confirm_subscribe(topic);
        assert_eq!(subscriptions.all_topics(), [topic]);

        let guard = ws_client.subscription_guard.lock().await;
        cancel.cancel();
        let mut unsubscribe = std::pin::pin!(ws_client.unsubscribe_book(instrument_id, &quote));
        let mut handler = create_test_handler();
        let mut replay = std::pin::pin!(replay_public_subscriptions(
            &subscriptions,
            &ws_client.subscription_guard,
            &ws_client.replay_guard,
            &sender,
            &mut handler,
        ));
        assert!(futures_util::poll!(&mut unsubscribe).is_pending());
        assert!(futures_util::poll!(&mut replay).is_pending());
        drop(guard);
        unsubscribe.await.unwrap();
        replay.await;

        let HandlerCommand::Unsubscribe { topics } = commands.try_recv().unwrap() else {
            panic!("Expected the final quote unsubscribe");
        };

        assert_eq!(topics.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&topics[0]).unwrap()["args"],
            json!([topic])
        );
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert!(subscriptions.is_empty());
        commands.try_recv().unwrap_err();
    }

    #[rstest]
    #[case::price(
        "BTCUSDT-LINEAR.BYBIT-1-MINUTE-INDEX-EXTERNAL",
        "Invalid bar type: Bybit bars only support LAST price type, received INDEX"
    )]
    #[case::interval(
        "BTCUSDT-LINEAR.BYBIT-2-MINUTE-LAST-EXTERNAL",
        "Bybit only supports minute intervals 1, 3, 5, 15, 30 (use HOUR for >= 60)"
    )]
    #[case::source(
        "BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-INTERNAL",
        "Invalid bar type: Bybit bars only support EXTERNAL aggregation source, received INTERNAL"
    )]
    #[case::option(
        "BTC-27MAR26-70000-P-OPTION.BYBIT-1-MINUTE-LAST-EXTERNAL",
        "Bybit does not support kline/bar data for options"
    )]
    #[tokio::test]
    async fn test_invalid_bar_operation_preserves_external_subscription(
        #[case] bar_type: &str,
        #[case] reason: &str,
        #[values(true, false)] subscribe: bool,
    ) {
        let client = BybitWebSocketClient::new_public(None, 20);
        let (mut commands, sender, subscriptions) = book_command_channel(&client).await;
        let external = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");
        let invalid = BarType::from(bar_type);
        let topic = "kline.1.BTCUSDT";
        client.subscribe_bars(external).await.unwrap();

        let HandlerCommand::Subscribe { topics } = commands.try_recv().unwrap() else {
            panic!("Expected the initial bar subscription");
        };

        assert_eq!(topics.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&topics[0]).unwrap()["args"],
            json!([topic])
        );
        subscriptions.confirm_subscribe(topic);

        let result = if subscribe {
            client.subscribe_bars(invalid).await
        } else {
            client.unsubscribe_bars(invalid).await
        };

        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Client error: {reason}")
        );
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(client.bar_types_cache.len(), 1);
        assert_eq!(
            client.bar_types_cache.get_cloned(&topic.to_string()),
            Some(external)
        );
        assert!(subscriptions.pending_subscribe_topics().is_empty());
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert!(commands.is_empty());

        let sender = sender.read().await.clone();
        replay_public_subscriptions(
            &subscriptions,
            &client.subscription_guard,
            &client.replay_guard,
            &sender,
            &mut create_test_handler(),
        )
        .await;

        let HandlerCommand::Subscribe { topics } = commands.try_recv().unwrap() else {
            panic!("Expected the external bar subscription replay");
        };

        assert_eq!(topics.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&topics[0]).unwrap()["args"],
            json!([topic])
        );
        assert!(commands.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_option_socket_rejects_linear_bar_operations() {
        let client = BybitWebSocketClient::new_public_with(
            BybitProductType::Option,
            BybitEnvironment::Testnet,
            None,
            20,
            TransportBackend::default(),
            None,
        );
        let (commands, _, subscriptions) = book_command_channel(&client).await;
        let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");

        let subscribe = client.subscribe_bars(bar_type).await.unwrap_err();
        let unsubscribe = client.unsubscribe_bars(bar_type).await.unwrap_err();
        let reason = "Client error: Bybit does not support kline/bar data for options";

        assert_eq!(subscribe.to_string(), reason);
        assert_eq!(unsubscribe.to_string(), reason);
        assert!(client.bar_types_cache.is_empty());
        assert!(subscriptions.all_topics().is_empty());
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert!(commands.is_empty());
    }

    #[tokio::test]
    async fn test_subscribe_book_keeps_gate_closed_when_send_fails() {
        let client = BybitWebSocketClient::new_public(None, 20);
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let gate = SnapshotGate::default();
        gate.lock().close();
        let book = BookSubscription::new(50);

        let error = client
            .subscribe_book(instrument_id, &book, CancellationToken::new(), gate.clone())
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "WebSocket send error: Failed to send subscribe command: channel closed"
        );
        assert!(gate.lock().is_closed());
        assert_eq!(
            client
                .subscriptions
                .get_reference_count("orderbook.50.BTCUSDT"),
            1
        );
    }

    #[rstest]
    fn classify_orderbook_snapshot() {
        let json: Value = serde_json::from_str(&load_test_json("ws_orderbook_snapshot.json"))
            .expect("invalid fixture");
        let frame = parse_bybit_ws_frame(json);
        assert!(matches!(frame, BybitWsFrame::Orderbook(_)));
    }

    #[rstest]
    fn classify_trade_snapshot() {
        let json: Value =
            serde_json::from_str(&load_test_json("ws_public_trade.json")).expect("invalid fixture");
        let frame = parse_bybit_ws_frame(json);
        assert!(matches!(frame, BybitWsFrame::Trade(_)));
    }

    #[rstest]
    fn classify_ticker_linear_snapshot() {
        let json: Value = serde_json::from_str(&load_test_json("ws_ticker_linear.json"))
            .expect("invalid fixture");
        let frame = parse_bybit_ws_frame(json);
        assert!(matches!(frame, BybitWsFrame::TickerLinear(_)));
    }

    #[rstest]
    fn classify_ticker_option_snapshot() {
        let json: Value = serde_json::from_str(&load_test_json("ws_ticker_option.json"))
            .expect("invalid fixture");
        let frame = parse_bybit_ws_frame(json);
        assert!(matches!(frame, BybitWsFrame::TickerOption(_)));
    }

    #[rstest]
    fn test_race_unsubscribe_failure_recovery() {
        let subscriptions = SubscriptionState::new(BYBIT_WS_TOPIC_DELIMITER);
        let topic = "publicTrade.BTCUSDT";

        subscriptions.mark_subscribe(topic);
        subscriptions.confirm_subscribe(topic);
        assert_eq!(subscriptions.len(), 1);

        subscriptions.mark_unsubscribe(topic);
        assert_eq!(subscriptions.len(), 0);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), vec![topic]);

        subscriptions.confirm_unsubscribe(topic);
        subscriptions.mark_subscribe(topic);
        subscriptions.confirm_subscribe(topic);

        assert_eq!(subscriptions.len(), 1);
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert!(subscriptions.pending_subscribe_topics().is_empty());

        let all = subscriptions.all_topics();
        assert_eq!(all.len(), 1);
        assert!(all.iter().any(|i| i == topic));
    }

    #[rstest]
    fn test_race_resubscribe_before_unsubscribe_ack() {
        let subscriptions = SubscriptionState::new(BYBIT_WS_TOPIC_DELIMITER);
        let topic = "orderbook.50.BTCUSDT";

        subscriptions.mark_subscribe(topic);
        subscriptions.confirm_subscribe(topic);
        assert_eq!(subscriptions.len(), 1);

        subscriptions.mark_unsubscribe(topic);
        assert_eq!(subscriptions.len(), 0);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), vec![topic]);

        subscriptions.mark_subscribe(topic);
        assert_eq!(subscriptions.pending_subscribe_topics(), vec![topic]);

        subscriptions.confirm_unsubscribe(topic);
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(subscriptions.pending_subscribe_topics(), vec![topic]);

        subscriptions.confirm_subscribe(topic);
        assert_eq!(subscriptions.len(), 1);
        assert!(subscriptions.pending_subscribe_topics().is_empty());

        let all = subscriptions.all_topics();
        assert_eq!(all.len(), 1);
        assert!(all.iter().any(|i| i == topic));
    }

    #[rstest]
    fn test_race_late_subscribe_confirmation_after_unsubscribe() {
        let subscriptions = SubscriptionState::new(BYBIT_WS_TOPIC_DELIMITER);
        let topic = "tickers.ETHUSDT";

        subscriptions.mark_subscribe(topic);
        assert_eq!(subscriptions.pending_subscribe_topics(), vec![topic]);

        subscriptions.mark_unsubscribe(topic);
        assert!(subscriptions.pending_subscribe_topics().is_empty());
        assert_eq!(subscriptions.pending_unsubscribe_topics(), vec![topic]);

        subscriptions.confirm_subscribe(topic);
        assert_eq!(subscriptions.len(), 0);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), vec![topic]);

        subscriptions.confirm_unsubscribe(topic);

        assert!(subscriptions.is_empty());
        assert!(subscriptions.all_topics().is_empty());
    }

    #[rstest]
    fn test_race_reconnection_with_pending_states() {
        let subscriptions = SubscriptionState::new(BYBIT_WS_TOPIC_DELIMITER);

        let trade_btc = "publicTrade.BTCUSDT";
        subscriptions.mark_subscribe(trade_btc);
        subscriptions.confirm_subscribe(trade_btc);

        let trade_eth = "publicTrade.ETHUSDT";
        subscriptions.mark_subscribe(trade_eth);

        let book_btc = "orderbook.50.BTCUSDT";
        subscriptions.mark_subscribe(book_btc);
        subscriptions.confirm_subscribe(book_btc);
        subscriptions.mark_unsubscribe(book_btc);

        let topics_to_restore = subscriptions.all_topics();

        assert_eq!(topics_to_restore.len(), 2);
        assert!(topics_to_restore.iter().any(|i| i == trade_btc));
        assert!(topics_to_restore.iter().any(|i| i == trade_eth));
        assert!(!topics_to_restore.iter().any(|i| i == book_btc));
    }

    #[tokio::test]
    async fn test_option_trade_limit_refusal_leaves_no_typed_membership() {
        let ws_client = BybitWebSocketClient::new_public_with(
            BybitProductType::Option,
            BybitEnvironment::Testnet,
            None,
            20,
            TransportBackend::default(),
            None,
        );
        let (mut commands, _, subscriptions) = book_command_channel(&ws_client).await;
        let first = InstrumentId::from("BTC-26MAR27-45000-C-OPTION.BYBIT");
        let refused = InstrumentId::from("ETH-26MAR27-1600-C-OPTION.BYBIT");
        let trade_topic = "publicTrade.BTC";
        let refused_topic = "publicTrade.ETH";

        for index in 0..BYBIT_OPTION_SUBSCRIPTION_LIMIT - 1 {
            let topic = format!("tickers.OPTION-TRADE-DIAGNOSIS-{index}");
            subscriptions.add_reference(&topic);
            subscriptions.mark_subscribe(&topic);
            subscriptions.confirm_subscribe(&topic);
        }

        ws_client.subscribe_trades(first).await.unwrap();
        ws_client.subscribe_trades(first).await.unwrap();
        ws_client
            .subscribe(vec![trade_topic.to_string()])
            .await
            .unwrap();
        let error = ws_client.subscribe_trades(refused).await.unwrap_err();
        let expected_error = format!(
            "Client error: Option WebSocket subscription limit is {BYBIT_OPTION_SUBSCRIPTION_LIMIT} arguments per connection, requested {}",
            BYBIT_OPTION_SUBSCRIPTION_LIMIT + 1,
        );

        assert_eq!(error.to_string(), expected_error);
        assert_eq!(subscriptions.get_reference_count(trade_topic), 3);
        assert_eq!(subscriptions.get_reference_count(refused_topic), 0);
        assert_eq!(subscriptions.pending_subscribe_topics(), [trade_topic]);
        assert_eq!(
            *ws_client.trade_subs.load().as_ref(),
            AHashSet::from([first])
        );

        let HandlerCommand::SendOptionSubscriptions { topics } = commands.try_recv().unwrap()
        else {
            panic!("Expected the accepted option trade subscription wake");
        };

        assert_eq!(topics, [trade_topic]);
        assert!(matches!(
            commands.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        ws_client.unsubscribe_trades(first).await.unwrap();
        ws_client.unsubscribe_trades(first).await.unwrap();
        assert_eq!(subscriptions.get_reference_count(trade_topic), 1);
        assert_eq!(subscriptions.pending_subscribe_topics(), [trade_topic]);
        ws_client
            .unsubscribe(vec![trade_topic.to_string()])
            .await
            .unwrap();

        let HandlerCommand::SendOptionSubscriptions { topics } = commands.try_recv().unwrap()
        else {
            panic!("Expected the last reference to wake an option unsubscription");
        };

        assert_eq!(topics, [trade_topic]);
        assert_eq!(subscriptions.get_reference_count(trade_topic), 0);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), [trade_topic]);
    }

    #[tokio::test]
    async fn test_option_trade_closed_sender_leaves_no_registration() {
        let ws_client = BybitWebSocketClient::new_public_with(
            BybitProductType::Option,
            BybitEnvironment::Testnet,
            None,
            20,
            TransportBackend::default(),
            None,
        );
        let (mut commands, _, subscriptions) = book_command_channel(&ws_client).await;
        commands.close();
        let instrument_id = InstrumentId::from("BTC-26MAR27-45000-C-OPTION.BYBIT");
        let error = ws_client.subscribe_trades(instrument_id).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "WebSocket send error: Failed to send subscribe command: channel closed"
        );
        assert_eq!(subscriptions.get_reference_count("publicTrade.BTC"), 0);
        assert!(subscriptions.all_topics().is_empty());
        assert!(ws_client.trade_subs.is_empty());
        assert!(commands.recv().await.is_none());
    }

    #[tokio::test]
    async fn option_limit_counts_pending_unsubscriptions() {
        let client = BybitWebSocketClient::new_public_with(
            BybitProductType::Option,
            BybitEnvironment::Mainnet,
            Some("ws://option-pending-limit.invalid/v5/public/option".to_string()),
            20,
            TransportBackend::default(),
            None,
        );

        for index in 0..BYBIT_OPTION_SUBSCRIPTION_LIMIT {
            let topic = format!("tickers.OPTION-{index}");
            assert!(client.subscriptions.add_reference(&topic));
            client.subscriptions.mark_subscribe(&topic);
            client.subscriptions.confirm_subscribe(&topic);
        }
        let pending = "tickers.OPTION-0";
        assert!(client.subscriptions.remove_reference(pending));
        client.subscriptions.mark_unsubscribe(pending);

        let new_symbol = "BYBIT-OPTION-LIMIT-UNINTERNED";
        let new_topic = format!("tickers.{new_symbol}");
        assert!(Ustr::from_existing(new_symbol).is_none());
        let error = client.subscribe(vec![new_topic.clone()]).await.unwrap_err();

        let options = client.option_subscriptions.as_ref().unwrap().lock();
        let ticker_error = client.validate_option_topic_limit(&new_topic).unwrap_err();
        assert_eq!(ticker_error.to_string(), error.to_string());
        client.validate_option_topic_limit(pending).unwrap();
        drop(options);

        assert!(Ustr::from_existing(new_symbol).is_none());
        assert_eq!(client.subscriptions.get_reference_count(&new_topic), 0);
        assert_eq!(
            client.subscriptions.pending_unsubscribe_topics(),
            vec![pending]
        );
    }

    #[tokio::test]
    async fn test_option_ticker_retirement_before_replay_releases_capacity() {
        let ws_client = BybitWebSocketClient::new_public_with(
            BybitProductType::Option,
            BybitEnvironment::Testnet,
            None,
            20,
            TransportBackend::default(),
            None,
        );
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        *ws_client.cmd_tx.write().await = sender;
        let subscriptions = &ws_client.subscriptions;
        let instrument_id = InstrumentId::from("OPTION-REPLAY-OPTION.BYBIT");
        let topic = "tickers.OPTION-REPLAY";
        subscriptions.add_reference(topic);
        subscriptions.mark_subscribe(topic);
        subscriptions.confirm_subscribe(topic);

        let options = ws_client.option_subscriptions.as_ref().unwrap();
        assert_eq!(options.lock().reset(subscriptions), [topic]);

        for index in 0..BYBIT_OPTION_SUBSCRIPTION_LIMIT - 1 {
            let occupied = format!("tickers.OPTION-CONFIRMED-{index}");
            subscriptions.add_reference(&occupied);
            subscriptions.mark_subscribe(&occupied);
            subscriptions.confirm_subscribe(&occupied);
        }

        let replacement = InstrumentId::from("BYBIT-REPLAY-CAPACITY-NEW-OPTION.BYBIT");
        let replacement_topic = "tickers.BYBIT-REPLAY-CAPACITY-NEW";

        let error = ws_client
            .queue_ticker_subscription(replacement, true, |_| {
                panic!("Refused demand cannot be published");
            })
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Client error: Option WebSocket subscription limit is 2000 arguments per connection, requested 2001",
        );
        assert_eq!(subscriptions.get_reference_count(replacement_topic), 0);

        ws_client
            .queue_ticker_subscription(instrument_id, false, |_| ())
            .unwrap();
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert!(subscriptions.pending_subscribe_topics().is_empty());
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty),
        ));

        ws_client
            .queue_ticker_subscription(replacement, true, |_| ())
            .unwrap();
        assert_eq!(subscriptions.get_reference_count(replacement_topic), 1);
        assert_eq!(
            subscriptions.pending_subscribe_topics(),
            [replacement_topic]
        );

        let HandlerCommand::SendOptionSubscriptions { topics } = receiver.try_recv().unwrap()
        else {
            panic!("Expected the replacement ticker wake");
        };

        assert_eq!(topics, [replacement_topic]);
    }

    #[tokio::test]
    async fn batch_chunks_enter_handler_atomically() {
        let client = BybitWebSocketClient::new_trade(
            BybitEnvironment::Testnet,
            trade_http_client(),
            None,
            20,
            TransportBackend::default(),
            None,
        );
        client
            .connection_mode
            .load()
            .store(ConnectionMode::Active.as_u8(), Ordering::Release);
        client.auth_tracker.succeed();
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write().await = cmd_tx;
        let orders = (0..21)
            .map(|index| BybitWsCancelOrderParams {
                category: BybitProductType::Linear,
                symbol: Ustr::from("BTCUSDT"),
                order_id: Some(format!("order-{index}")),
                order_link_id: Some(format!("client-order-{index}")),
            })
            .collect::<Vec<_>>();
        let req_ids =
            BybitWebSocketClient::batch_request_ids(BybitProductType::Linear, orders.len());

        client
            .batch_cancel_orders_with_ids(orders, req_ids.clone())
            .await
            .unwrap();

        let command = cmd_rx.recv().await.expect("expected batch command");
        let HandlerCommand::SendOrders { commands } = command else {
            panic!("expected atomic batch command, was {command:?}");
        };
        assert_eq!(commands.len(), 3);
        assert_eq!(
            commands
                .iter()
                .map(|command| command.req_id.as_str())
                .collect::<Vec<_>>(),
            req_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(
            commands
                .iter()
                .map(|command| command.weight)
                .collect::<Vec<_>>(),
            vec![10, 10, 1]
        );
        assert!(cmd_rx.try_recv().is_err());
    }

    #[rstest]
    fn standalone_option_caches_retain_newer_price_steps() {
        let http = trade_http_client();
        let ws = BybitWebSocketClient::new_public(None, 30);
        let previous = eth_option_instrument(1.into());
        let instrument_id = previous.id();
        let mut changed = eth_option_definition();
        let steps = changed.price_filter.tick_size_step.as_mut().unwrap();
        steps[0].max = "4".to_string();
        steps[1].min = "4".to_string();
        let current = parse_option_instrument(&changed, 2.into(), 2.into()).unwrap();
        for instrument in [current, previous] {
            http.cache_instrument(instrument.clone());
            ws.cache_instrument(instrument);
        }

        let price = Some(Price::from("4.79"));
        let product = BybitProductType::Option;
        let expected = "Bybit option price 4.79 must be a multiple of tick size 0.1";
        assert_eq!(
            http.validate_order_price(product, instrument_id, price)
                .unwrap_err()
                .to_string(),
            expected
        );
        assert_eq!(
            ws.validate_order_price(product, instrument_id, price)
                .unwrap_err()
                .to_string(),
            format!("Client error: {expected}")
        );
    }

    #[rstest]
    #[case::fine("4.79", true)]
    #[case::off_grid("5.01", false)]
    #[tokio::test]
    async fn option_domain_order_prices_validate_before_send(
        #[case] price: &str,
        #[case] sent: bool,
        #[values(true, false)] create: bool,
    ) {
        let http = trade_http_client();
        let instrument = eth_option_instrument(0.into());
        let instrument_id = instrument.id();
        http.cache_instrument(instrument);
        let ws_client = BybitWebSocketClient::new_trade(
            BybitEnvironment::Testnet,
            http,
            None,
            20,
            TransportBackend::default(),
            None,
        );
        ws_client
            .connection_mode
            .load()
            .store(ConnectionMode::Active.as_u8(), Ordering::Release);
        ws_client.auth_tracker.succeed();
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *ws_client.cmd_tx.write().await = cmd_tx;
        let order_id = ClientOrderId::from("standalone-option-order");
        let product = BybitProductType::Option;
        let order_price = Some(Price::from(price));

        let result = if create {
            ws_client
                .submit_order(
                    product,
                    instrument_id,
                    order_id,
                    OrderSide::Buy,
                    OrderType::Limit,
                    Quantity::from("0.5"),
                    false,
                    None,
                    order_price,
                    None,
                    None,
                    None,
                    None,
                    false,
                    None,
                    None,
                    None,
                    None,
                )
                .await
        } else {
            ws_client
                .modify_order(product, instrument_id, order_id, None, None, order_price)
                .await
        };

        if sent {
            let request_id = result.unwrap();

            let HandlerCommand::SendOrder { command } = cmd_rx.try_recv().unwrap() else {
                panic!("expected standalone option order");
            };

            let op = if create {
                BybitWsOrderRequestOp::Create
            } else {
                BybitWsOrderRequestOp::Amend
            };

            assert_eq!(command.req_id, request_id);
            assert_eq!(command.op, op);
            assert_eq!(command.args[0]["symbol"], "ETH-24SEP27-7000-C-USDT");
            assert_eq!(command.args[0]["price"], price);
        } else {
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Bybit option price 5.01 must be a multiple of tick size 0.1")
            );
            assert!(matches!(
                cmd_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test]
    async fn option_batch_chunks_preserve_request_correlation() {
        let client = BybitWebSocketClient::new_trade(
            BybitEnvironment::Testnet,
            trade_http_client(),
            None,
            20,
            TransportBackend::default(),
            None,
        );
        client
            .connection_mode
            .load()
            .store(ConnectionMode::Active.as_u8(), Ordering::Release);
        client.auth_tracker.succeed();
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write().await = cmd_tx;

        let place_template = BybitWsPlaceOrderParams {
            category: BybitProductType::Option,
            symbol: Ustr::from("BTC-30JUN25-100000-C"),
            side: BybitOrderSide::Buy,
            order_type: BybitOrderType::Limit,
            qty: "0.1".to_string(),
            is_leverage: None,
            market_unit: None,
            price: Some("500".to_string()),
            time_in_force: Some(BybitTimeInForce::Gtc),
            order_link_id: None,
            reduce_only: None,
            close_on_trigger: None,
            trigger_price: None,
            trigger_by: None,
            trigger_direction: None,
            tpsl_mode: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            sl_trigger_price: None,
            tp_trigger_price: None,
            sl_order_type: None,
            tp_order_type: None,
            sl_limit_price: None,
            tp_limit_price: None,
            order_iv: Some("0.80".to_string()),
            smp_type: None,
            mmp: Some(true),
            position_idx: None,
            bbo_side_type: None,
            bbo_level: None,
            order_filter: None,
        };
        let place_order_link_ids = (0..6)
            .map(|index| format!("option-place-{index}"))
            .collect::<Vec<_>>();
        let place_orders = place_order_link_ids
            .iter()
            .map(|order_link_id| BybitWsPlaceOrderParams {
                order_link_id: Some(order_link_id.clone()),
                ..place_template.clone()
            })
            .collect::<Vec<_>>();

        let place_req_ids = client.batch_place_orders(place_orders).await.unwrap();

        let command = cmd_rx.recv().await.expect("expected place batch command");
        let HandlerCommand::SendOrders { commands } = command else {
            panic!("expected atomic place batch command, was {command:?}");
        };
        assert_option_batch_commands(
            &commands,
            &place_req_ids,
            BybitWsOrderRequestOp::CreateBatch,
            &place_order_link_ids,
            batch_nested_items,
        );

        let amend_template = BybitWsAmendOrderParams {
            category: BybitProductType::Option,
            symbol: Ustr::from("BTC-30JUN25-100000-C"),
            order_id: Some("venue-option-amend".to_string()),
            order_link_id: None,
            qty: Some("0.23".to_string()),
            price: Some("510.5".to_string()),
            trigger_price: Some("505.5".to_string()),
            take_profit: Some("530.5".to_string()),
            stop_loss: Some("490.5".to_string()),
            tp_trigger_by: Some(crate::common::enums::BybitTriggerType::MarkPrice),
            sl_trigger_by: Some(crate::common::enums::BybitTriggerType::IndexPrice),
            order_iv: Some("0.91".to_string()),
        };
        let amend_order_link_ids = (0..6)
            .map(|index| format!("option-amend-{index}"))
            .collect::<Vec<_>>();
        let amend_orders = amend_order_link_ids
            .iter()
            .map(|order_link_id| BybitWsAmendOrderParams {
                order_link_id: Some(order_link_id.clone()),
                ..amend_template.clone()
            })
            .collect::<Vec<_>>();
        let amend_req_ids =
            BybitWebSocketClient::batch_request_ids(BybitProductType::Option, amend_orders.len());

        client
            .batch_amend_orders_with_ids(amend_orders, amend_req_ids.clone(), None)
            .await
            .unwrap();

        let command = cmd_rx.recv().await.expect("expected amend batch command");
        let HandlerCommand::SendOrders { commands } = command else {
            panic!("expected atomic amend batch command, was {command:?}");
        };
        assert_option_batch_commands(
            &commands,
            &amend_req_ids,
            BybitWsOrderRequestOp::AmendBatch,
            &amend_order_link_ids,
            batch_nested_items,
        );
        assert!(commands.iter().all(|command| command.args.len() == 1));
        assert!(
            commands
                .iter()
                .all(|command| command.args[0]["category"] == "option")
        );
        assert_eq!(
            commands[0].args[0]["request"][0],
            serde_json::json!({
                "symbol": "BTC-30JUN25-100000-C",
                "orderId": "venue-option-amend",
                "orderLinkId": "option-amend-0",
                "qty": "0.23",
                "price": "510.5",
                "triggerPrice": "505.5",
                "takeProfit": "530.5",
                "stopLoss": "490.5",
                "tpTriggerBy": "MarkPrice",
                "slTriggerBy": "IndexPrice",
                "orderIv": "0.91",
            })
        );
        assert!(
            commands
                .iter()
                .flat_map(batch_nested_items)
                .all(|order| order.get("category").is_none())
        );

        let cancel_order_link_ids = (0..6)
            .map(|index| format!("option-cancel-{index}"))
            .collect::<Vec<_>>();
        let cancel_orders = cancel_order_link_ids
            .iter()
            .enumerate()
            .map(|(index, order_link_id)| BybitWsCancelOrderParams {
                category: BybitProductType::Option,
                symbol: Ustr::from("BTC-30JUN25-100000-C"),
                order_id: Some(format!("venue-option-{index}")),
                order_link_id: Some(order_link_id.clone()),
            })
            .collect::<Vec<_>>();
        let cancel_req_ids =
            BybitWebSocketClient::batch_request_ids(BybitProductType::Option, cancel_orders.len());

        client
            .batch_cancel_orders_with_ids(cancel_orders, cancel_req_ids.clone())
            .await
            .unwrap();

        let command = cmd_rx.recv().await.expect("expected cancel batch command");
        let HandlerCommand::SendOrders { commands } = command else {
            panic!("expected atomic cancel batch command, was {command:?}");
        };
        assert_option_batch_commands(
            &commands,
            &cancel_req_ids,
            BybitWsOrderRequestOp::CancelBatch,
            &cancel_order_link_ids,
            batch_nested_items,
        );
        assert!(cmd_rx.try_recv().is_err());
    }

    fn assert_option_batch_commands(
        commands: &[BybitWsOrderCommand],
        req_ids: &[String],
        op: BybitWsOrderRequestOp,
        order_link_ids: &[String],
        items: for<'a> fn(&'a BybitWsOrderCommand) -> &'a [Value],
    ) {
        assert_eq!(req_ids.len(), 2);
        assert_ne!(req_ids[0], req_ids[1]);
        assert_eq!(commands.len(), 2);
        assert_eq!(
            commands
                .iter()
                .map(|command| command.req_id.as_str())
                .collect::<Vec<_>>(),
            req_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(commands.iter().all(|command| command.op == op));
        assert_eq!(
            commands
                .iter()
                .map(|command| items(command).len())
                .collect::<Vec<_>>(),
            vec![5, 1]
        );
        assert_eq!(
            commands
                .iter()
                .flat_map(items)
                .map(|order| order["orderLinkId"].as_str().unwrap().to_string())
                .collect::<Vec<_>>(),
            order_link_ids
        );
        assert!(commands.iter().all(|command| command.weight == 1));
    }

    fn batch_nested_items(command: &BybitWsOrderCommand) -> &[Value] {
        command.args[0]["request"].as_array().unwrap()
    }

    #[rstest]
    fn batch_place_command_carries_smp_type_per_order() {
        let client = BybitWebSocketClient::new_trade(
            BybitEnvironment::Testnet,
            trade_http_client(),
            None,
            20,
            TransportBackend::default(),
            None,
        );

        let expectations = [
            (Some(BybitOrderSmpType::CancelMaker), Some("CancelMaker")),
            (Some(BybitOrderSmpType::CancelBoth), Some("CancelBoth")),
            (None, None),
        ];

        let orders = expectations
            .into_iter()
            .enumerate()
            .map(|(index, (smp_type, _))| {
                client
                    .build_place_order_params(
                        BybitProductType::Linear,
                        InstrumentId::from("ETHUSDT-LINEAR.BYBIT"),
                        ClientOrderId::from(format!("smp-batch-{index}").as_str()),
                        OrderSide::Buy,
                        OrderType::Limit,
                        Quantity::from("1.0"),
                        false,
                        Some(TimeInForce::Gtc),
                        Some(Price::from("50000.0")),
                        None,
                        None,
                        None,
                        None,
                        false,
                        None,
                        None,
                        None,
                        None,
                        None,
                        smp_type,
                    )
                    .expect("failed to build params")
            })
            .collect::<Vec<_>>();

        let command = client
            .build_batch_place_command(orders, "req-smp-batch".to_string(), true, None)
            .expect("failed to build batch command");

        let items = batch_nested_items(&command);

        assert_eq!(items.len(), expectations.len());

        for (item, (_, expected)) in items.iter().zip(expectations) {
            assert_eq!(item.get("smpType").and_then(Value::as_str), expected);
            assert!(item.get("orderFilter").is_none());
        }
    }

    #[rstest]
    fn batch_place_command_carries_spot_order_filter_per_order() {
        let client = BybitWebSocketClient::new_public(None, 20);
        let orders = [
            (OrderType::Limit, "plain", None),
            (
                OrderType::LimitIfTouched,
                "touched",
                Some(Price::from("2080.35")),
            ),
        ]
        .map(|(order_type, cid, trigger)| {
            client
                .build_place_order_params(
                    BybitProductType::Spot,
                    InstrumentId::from("ETHUSDT-SPOT.BYBIT"),
                    ClientOrderId::from(cid),
                    OrderSide::Buy,
                    order_type,
                    Quantity::from("1.0"),
                    false,
                    Some(TimeInForce::Gtc),
                    Some(Price::from("2000.50")),
                    trigger,
                    None,
                    None,
                    None,
                    false,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
        });

        let command = client
            .build_batch_place_command(orders.into(), "req-spot-batch".to_string(), true, None)
            .unwrap();
        let items = batch_nested_items(&command);

        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["orderLinkId"], "plain");
        assert!(items[0].get("orderFilter").is_none());
        assert!(items[0].get("triggerPrice").is_none());
        assert_eq!(items[1]["orderLinkId"], "touched");
        assert_eq!(items[1]["orderFilter"], "StopOrder");
        assert_eq!(items[1]["triggerPrice"], "2080.35");

        for item in items {
            assert!(item.get("triggerBy").is_none());
            assert!(item.get("triggerDirection").is_none());
        }
    }

    #[rstest]
    fn test_race_duplicate_subscribe_messages_idempotent() {
        let subscriptions = SubscriptionState::new(BYBIT_WS_TOPIC_DELIMITER);
        let topic = "publicTrade.BTCUSDT";

        subscriptions.mark_subscribe(topic);
        subscriptions.confirm_subscribe(topic);
        assert_eq!(subscriptions.len(), 1);

        subscriptions.mark_subscribe(topic);
        assert!(subscriptions.pending_subscribe_topics().is_empty());
        assert_eq!(subscriptions.len(), 1);

        subscriptions.confirm_subscribe(topic);
        assert_eq!(subscriptions.len(), 1);

        let all = subscriptions.all_topics();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0], topic);
    }

    #[rstest]
    #[case::spot_with_leverage(BybitProductType::Spot, true, Some(1))]
    #[case::spot_without_leverage(BybitProductType::Spot, false, Some(0))]
    #[case::linear_with_leverage(BybitProductType::Linear, true, None)]
    #[case::linear_without_leverage(BybitProductType::Linear, false, None)]
    #[case::inverse_with_leverage(BybitProductType::Inverse, true, None)]
    #[case::option_with_leverage(BybitProductType::Option, true, None)]
    fn test_is_leverage_parameter(
        #[case] product_type: BybitProductType,
        #[case] is_leverage: bool,
        #[case] expected: Option<i32>,
    ) {
        let symbol = match product_type {
            BybitProductType::Spot => "BTCUSDT-SPOT.BYBIT",
            BybitProductType::Linear => "ETHUSDT-LINEAR.BYBIT",
            BybitProductType::Inverse => "BTCUSD-INVERSE.BYBIT",
            BybitProductType::Option => "BTC-31MAY24-50000-C-OPTION.BYBIT",
        };

        let instrument_id = InstrumentId::from(symbol);
        let client_order_id = ClientOrderId::from("test-order-1");
        let quantity = Quantity::from("1.0");

        let client = BybitWebSocketClient::new_trade(
            BybitEnvironment::Testnet,
            trade_http_client(),
            None,
            20,
            TransportBackend::default(),
            None,
        );

        let params = client
            .build_place_order_params(
                product_type,
                instrument_id,
                client_order_id,
                OrderSide::Buy,
                OrderType::Limit,
                quantity,
                false,
                Some(TimeInForce::Gtc),
                Some(Price::from("50000.0")),
                None,
                None,
                None,
                None,
                is_leverage,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .expect("Failed to build params");

        assert_eq!(params.is_leverage, expected);
    }

    #[rstest]
    #[case::spot_market_quote_quantity(
        BybitProductType::Spot,
        OrderType::Market,
        true,
        Some(BybitMarketUnit::QuoteCoin)
    )]
    #[case::spot_market_base_quantity(
        BybitProductType::Spot,
        OrderType::Market,
        false,
        Some(BybitMarketUnit::BaseCoin)
    )]
    #[case::spot_limit_no_unit(BybitProductType::Spot, OrderType::Limit, false, None)]
    #[case::spot_limit_quote(BybitProductType::Spot, OrderType::Limit, true, None)]
    #[case::linear_market_no_unit(BybitProductType::Linear, OrderType::Market, false, None)]
    #[case::inverse_market_no_unit(BybitProductType::Inverse, OrderType::Market, true, None)]
    fn test_is_quote_quantity_parameter(
        #[case] product_type: BybitProductType,
        #[case] order_type: OrderType,
        #[case] is_quote_quantity: bool,
        #[case] expected: Option<BybitMarketUnit>,
    ) {
        let symbol = match product_type {
            BybitProductType::Spot => "BTCUSDT-SPOT.BYBIT",
            BybitProductType::Linear => "ETHUSDT-LINEAR.BYBIT",
            BybitProductType::Inverse => "BTCUSD-INVERSE.BYBIT",
            BybitProductType::Option => "BTC-31MAY24-50000-C-OPTION.BYBIT",
        };

        let instrument_id = InstrumentId::from(symbol);
        let client_order_id = ClientOrderId::from("test-order-1");
        let quantity = Quantity::from("1.0");

        let client = BybitWebSocketClient::new_trade(
            BybitEnvironment::Testnet,
            trade_http_client(),
            None,
            20,
            TransportBackend::default(),
            None,
        );

        let params = client
            .build_place_order_params(
                product_type,
                instrument_id,
                client_order_id,
                OrderSide::Buy,
                order_type,
                quantity,
                is_quote_quantity,
                Some(TimeInForce::Gtc),
                if order_type == OrderType::Market {
                    None
                } else {
                    Some(Price::from("50000.0"))
                },
                None,
                None,
                None,
                None,
                false,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .expect("Failed to build params");

        assert_eq!(params.market_unit, expected);
    }

    #[rstest]
    fn test_build_place_order_params_with_bbo_omits_price() {
        let client = BybitWebSocketClient::new_trade(
            BybitEnvironment::Testnet,
            trade_http_client(),
            None,
            20,
            TransportBackend::default(),
            None,
        );

        let params = client
            .build_place_order_params(
                BybitProductType::Linear,
                InstrumentId::from("ETHUSDT-LINEAR.BYBIT"),
                ClientOrderId::from("test-bbo-order-1"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("1.0"),
                false,
                Some(TimeInForce::Gtc),
                Some(Price::from("50000.0")),
                None,
                None,
                None,
                None,
                false,
                None,
                None,
                None,
                Some(BybitBboSideType::Queue),
                Some("2".to_string()),
                None,
            )
            .expect("Failed to build params");

        assert_eq!(params.price, None);
        assert_eq!(params.bbo_side_type, Some(BybitBboSideType::Queue));
        assert_eq!(params.bbo_level.as_deref(), Some("2"));
    }

    fn trade_http_client() -> BybitHttpClient {
        BybitHttpClient::with_credentials(
            "test-key".to_string(),
            "test-secret".to_string(),
            Some("http://127.0.0.1:1".to_string()),
            2,
            0,
            1,
            1,
            5_000,
            None,
        )
        .unwrap()
    }
}
