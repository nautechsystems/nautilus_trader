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

//! Binance Spot WebSocket API client for SBE trading.
//!
//! ## Connection Details
//!
//! - Endpoint: `ws-api.binance.com:443/ws-api/v3`
//! - Request signing: Ed25519 or HMAC-SHA256. Binance requires Ed25519 for `session.logon`.
//! - SBE responses: Enabled via `responseFormat=sbe` query parameter
//! - Connection validity: 24 hours
//! - Ping/pong: Every 20 seconds

use std::{
    fmt::Debug,
    num::NonZeroU32,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use arc_swap::ArcSwap;
use nautilus_core::string::secret::{REDACTED, SecretString};
use nautilus_live::{SocketControl, task::TaskGroup};
use nautilus_network::{
    http::create_standard_nautilus_headers,
    mode::ConnectionMode,
    ratelimiter::quota::Quota,
    websocket::{
        AuthTracker, PingHandler, TransportBackend, WebSocketClient, WebSocketConfig,
        channel_message_handler,
    },
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    error::{BinanceWsApiError, BinanceWsApiResult},
    handler::BinanceSpotWsTradingHandler,
    messages::{BinanceSpotWsTradingCommand, BinanceSpotWsTradingMessage},
};
use crate::{
    common::{
        consts::{BINANCE_API_KEY_HEADER, BINANCE_SPOT_SBE_WS_API_URL},
        credential::SigningCredential,
    },
    spot::http::query::{CancelOrderParams, CancelReplaceOrderParams, NewOrderParams},
};

/// Environment variable key for Binance API key.
pub const BINANCE_API_KEY: &str = "BINANCE_API_KEY";

/// Environment variable key for Binance API secret.
pub const BINANCE_API_SECRET: &str = "BINANCE_API_SECRET";

/// Pre-interned rate limit key for order operations (place/cancel/replace).
///
/// Binance WebSocket API: 1200 requests per minute per IP (20/sec).
pub static BINANCE_WS_RATE_LIMIT_KEY_ORDER: LazyLock<[Ustr; 1]> =
    LazyLock::new(|| [Ustr::from("order")]);

/// Binance WebSocket API order rate limit: 1200 per minute (20/sec).
///
/// Based on Binance documentation for WebSocket API rate limits.
// Constant values are provably valid
#[expect(clippy::missing_panics_doc)]
#[must_use]
pub fn binance_ws_order_quota() -> Quota {
    Quota::per_second(NonZeroU32::new(20).expect("non-zero")).expect("valid constant")
}

/// Binance Spot WebSocket API client for SBE trading.
///
/// This client provides order management via WebSocket with SBE-encoded responses,
/// complementing the HTTP client with lower-latency order submission.
#[derive(Clone)]
pub struct BinanceSpotWsTradingClient {
    url: SecretString,
    credential: Arc<SigningCredential>,
    heartbeat: Option<u64>,
    signal: Arc<AtomicBool>,
    connection_mode: Arc<ArcSwap<AtomicU8>>,
    user_data_tracker: AuthTracker,
    cmd_tx:
        Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<BinanceSpotWsTradingCommand>>>,
    out_rx: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<BinanceSpotWsTradingMessage>>>>,
    handler_tasks: Arc<TaskGroup>,
    connect_lock: Arc<tokio::sync::Mutex<()>>,
    request_id_counter: Arc<AtomicU64>,
    cancellation_token: Arc<Mutex<CancellationToken>>,
    transport_backend: TransportBackend,
    proxy_url: Option<SecretString>,
    recv_window_ms: Option<u64>,
    socket_control: Option<SocketControl>,
}

impl Debug for BinanceSpotWsTradingClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BinanceSpotWsTradingClient))
            .field("url", &REDACTED)
            .field("credential", &REDACTED)
            .field("heartbeat", &self.heartbeat)
            .finish_non_exhaustive()
    }
}

impl BinanceSpotWsTradingClient {
    /// Creates a new [`BinanceSpotWsTradingClient`] instance.
    #[must_use]
    pub fn new(
        url: Option<String>,
        api_key: String,
        api_secret: String,
        heartbeat: Option<u64>,
        transport_backend: TransportBackend,
    ) -> Self {
        let url =
            SecretString::from(url.unwrap_or_else(|| BINANCE_SPOT_SBE_WS_API_URL.to_string()));
        let credential = Arc::new(SigningCredential::new(api_key, api_secret));

        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();

        Self {
            url,
            credential,
            heartbeat,
            signal: Arc::new(AtomicBool::new(false)),
            connection_mode: Arc::new(ArcSwap::new(Arc::new(AtomicU8::new(
                ConnectionMode::Closed as u8,
            )))),
            user_data_tracker: AuthTracker::new(),
            cmd_tx: Arc::new(tokio::sync::RwLock::new(cmd_tx)),
            out_rx: Arc::new(Mutex::new(None)),
            handler_tasks: Arc::new(TaskGroup::new()),
            connect_lock: Arc::new(tokio::sync::Mutex::new(())),
            request_id_counter: Arc::new(AtomicU64::new(1)),
            cancellation_token: Arc::new(Mutex::new(CancellationToken::new())),
            transport_backend,
            proxy_url: None,
            recv_window_ms: None,
            socket_control: None,
        }
    }

    /// Configures the proxy used by the WebSocket connection.
    #[must_use]
    pub fn with_proxy(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url.map(SecretString::from);
        self
    }

    /// Configures socket state reporting and reconnect control.
    #[must_use]
    pub fn with_socket_control(mut self, control: SocketControl) -> Self {
        self.socket_control = Some(control);
        self
    }

    /// Configures the receive window added to signed WebSocket API requests.
    #[must_use]
    pub const fn with_recv_window(mut self, recv_window_ms: Option<u64>) -> Self {
        self.recv_window_ms = recv_window_ms;
        self
    }

    /// Creates a new client with credentials sourced from environment variables.
    ///
    /// Falls back to env vars if `api_key` or `api_secret` are `None`:
    /// - `BINANCE_API_KEY` for the API key
    /// - `BINANCE_API_SECRET` for the API secret
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing from environment.
    pub fn with_env(
        url: Option<String>,
        api_key: Option<String>,
        api_secret: Option<String>,
        heartbeat: Option<u64>,
        transport_backend: TransportBackend,
    ) -> anyhow::Result<Self> {
        let api_key = nautilus_core::env::get_or_env_var(api_key, BINANCE_API_KEY)?;
        let api_secret = nautilus_core::env::get_or_env_var(api_secret, BINANCE_API_SECRET)?;
        Ok(Self::new(
            url,
            api_key,
            api_secret,
            heartbeat,
            transport_backend,
        ))
    }

    /// Creates a new client with credentials loaded entirely from environment variables.
    ///
    /// Reads:
    /// - `BINANCE_API_KEY` for the API key
    /// - `BINANCE_API_SECRET` for the API secret
    ///
    /// # Errors
    ///
    /// Returns an error if environment variables are missing.
    pub fn from_env(url: Option<String>, heartbeat: Option<u64>) -> anyhow::Result<Self> {
        Self::with_env(url, None, None, heartbeat, TransportBackend::default())
    }

    /// Returns whether the client is actively connected.
    #[must_use]
    pub fn is_active(&self) -> bool {
        let mode_u8 = self.connection_mode.load().load(Ordering::Relaxed);
        mode_u8 == ConnectionMode::Active as u8
    }

    /// Returns whether the private user data stream is active on the current connection.
    #[must_use]
    pub fn is_user_data_active(&self) -> bool {
        self.is_active() && self.user_data_tracker.is_authenticated()
    }

    /// Marks the private user data stream active on the current connection.
    pub fn mark_user_data_active(&self) {
        self.user_data_tracker.succeed();
    }

    /// Marks the private user data stream inactive.
    pub fn mark_user_data_inactive(&self) {
        self.user_data_tracker.invalidate();
    }

    /// Returns whether the client is closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        let mode_u8 = self.connection_mode.load().load(Ordering::Relaxed);
        mode_u8 == ConnectionMode::Closed as u8
    }

    /// Generates the next request ID.
    pub fn next_request_id(&self) -> String {
        let id = self.request_id_counter.fetch_add(1, Ordering::Relaxed);
        format!("req-{id}")
    }

    /// Connects to the WebSocket API server.
    ///
    /// # Errors
    ///
    /// Returns an error if connection fails.
    pub async fn connect(&mut self) -> BinanceWsApiResult<()> {
        let connect_lock = Arc::clone(&self.connect_lock);
        let _connect_guard = connect_lock.lock().await;

        if !self.handler_tasks.is_open() || !self.handler_tasks.is_empty() {
            self.disconnect_handler().await?;
            self.handler_tasks.start_generation().map_err(|e| {
                BinanceWsApiError::ClientError(format!(
                    "failed to start WebSocket handler task generation: {e}"
                ))
            })?;
        }
        let handler_spawner = self.handler_tasks.spawner().map_err(|e| {
            BinanceWsApiError::ClientError(format!(
                "failed to acquire WebSocket handler task spawner: {e}"
            ))
        })?;
        self.signal.store(false, Ordering::Relaxed);
        self.user_data_tracker.invalidate();
        *self.cancellation_token.lock() = CancellationToken::new();

        let (raw_handler, raw_rx) = channel_message_handler();
        let ping_handler: PingHandler = Arc::new(move |_| {});

        let mut headers = create_standard_nautilus_headers();
        headers.push((
            BINANCE_API_KEY_HEADER.to_string(),
            self.credential.api_key().to_string(),
        ));

        let config = WebSocketConfig {
            url: self.url.expose_secret().to_owned(),
            headers,
            heartbeat_interval_secs: self.heartbeat,
            heartbeat_payload: None,
            connect_timeout_ms: Some(5_000),
            reconnect_delay_initial_ms: Some(500),
            reconnect_delay_max_ms: Some(5_000),
            reconnect_backoff_factor: Some(2.0),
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

        // Configure rate limits for order operations
        let keyed_quotas = vec![(
            BINANCE_WS_RATE_LIMIT_KEY_ORDER[0].to_string(),
            binance_ws_order_quota(),
        )];

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(raw_handler)
            .ping_handler(ping_handler)
            .keyed_quotas(keyed_quotas)
            .default_quota(binance_ws_order_quota())
            .maybe_state_sink(self.socket_control.as_ref().map(SocketControl::sink))
            .connect()
            .await
            .map_err(|e| BinanceWsApiError::ConnectionError(e.to_string()))?;

        client.set_auth_tracker(self.user_data_tracker.clone(), true);
        let connection_mode = client.connection_mode_atomic();
        let reconnect_handle = client.reconnect_handle();

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();

        cmd_tx
            .send(BinanceSpotWsTradingCommand::SetClient(client))
            .map_err(|e| BinanceWsApiError::HandlerUnavailable(e.to_string()))?;

        {
            let mut rx_guard = self.out_rx.lock();
            *rx_guard = Some(out_rx);
        }

        {
            let mut tx_guard = self.cmd_tx.write().await;
            *tx_guard = cmd_tx;
            self.connection_mode.store(connection_mode);
        }

        let signal = self.signal.clone();
        let credential = self.credential.clone();
        let mut handler =
            BinanceSpotWsTradingHandler::new(signal, cmd_rx, raw_rx, out_tx, credential)
                .with_recv_window(self.recv_window_ms);

        if let Some(control) = &self.socket_control {
            control.register(move || reconnect_handle.request_reconnect());
        }

        let cancellation_token = self.cancellation_token.lock().clone();

        let handler_task = async move {
            tokio::select! {
                () = cancellation_token.cancelled() => {
                    log::debug!("Handler task cancelled");
                }
                _ = handler.run() => {
                    log::debug!("Handler run completed");
                }
            }
        };

        if let Err(e) = handler_spawner.spawn(handler_task) {
            if let Some(control) = &self.socket_control {
                control.deregister();
            }
            self.out_rx.lock().take();
            return Err(BinanceWsApiError::HandlerUnavailable(format!(
                "failed to register handler task: {e}"
            )));
        }

        Ok(())
    }

    /// Disconnects from the WebSocket API server.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler task fails or does not stop after abort.
    pub async fn disconnect(&mut self) -> BinanceWsApiResult<()> {
        let connect_lock = Arc::clone(&self.connect_lock);
        let _connect_guard = connect_lock.lock().await;

        self.disconnect_handler().await
    }

    pub(crate) fn begin_shutdown(&self) {
        self.handler_tasks.begin_shutdown();
        self.signal.store(true, Ordering::Relaxed);
        self.cancellation_token.lock().cancel();
    }

    async fn disconnect_handler(&self) -> BinanceWsApiResult<()> {
        self.handler_tasks.begin_shutdown();
        self.signal.store(true, Ordering::Relaxed);

        if let Err(e) = self
            .cmd_tx
            .read()
            .await
            .send(BinanceSpotWsTradingCommand::Disconnect)
        {
            log::debug!("Failed to send disconnect command: {e}");
        }

        self.cancellation_token.lock().cancel();

        let result = self
            .handler_tasks
            .finish_shutdown(Duration::from_secs(2), Duration::from_secs(2))
            .await
            .map_err(|e| {
                BinanceWsApiError::ClientError(format!("handler task shutdown failed: {e}"))
            });

        if let Some(control) = &self.socket_control {
            control.deregister();
        }
        result
    }

    /// Places a new order via WebSocket API.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn place_order(&self, params: NewOrderParams) -> BinanceWsApiResult<String> {
        let id = self.next_request_id();
        self.place_order_with_id(id.clone(), params).await?;
        Ok(id)
    }

    /// Places a new order via WebSocket API using a pre-generated request ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn place_order_with_id(
        &self,
        id: String,
        params: NewOrderParams,
    ) -> BinanceWsApiResult<()> {
        let cmd = BinanceSpotWsTradingCommand::PlaceOrder { id, params };
        self.send_cmd(cmd).await
    }

    /// Cancels an order via WebSocket API.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn cancel_order(&self, params: CancelOrderParams) -> BinanceWsApiResult<String> {
        let id = self.next_request_id();
        self.cancel_order_with_id(id.clone(), params).await?;
        Ok(id)
    }

    /// Cancels an order via WebSocket API using a pre-generated request ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn cancel_order_with_id(
        &self,
        id: String,
        params: CancelOrderParams,
    ) -> BinanceWsApiResult<()> {
        let cmd = BinanceSpotWsTradingCommand::CancelOrder { id, params };
        self.send_cmd(cmd).await
    }

    /// Cancels and replaces an order atomically via WebSocket API.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn cancel_replace_order(
        &self,
        params: CancelReplaceOrderParams,
    ) -> BinanceWsApiResult<String> {
        let id = self.next_request_id();
        self.cancel_replace_order_with_id(id.clone(), params)
            .await?;
        Ok(id)
    }

    /// Cancels and replaces an order atomically via WebSocket API using a pre-generated request ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn cancel_replace_order_with_id(
        &self,
        id: String,
        params: CancelReplaceOrderParams,
    ) -> BinanceWsApiResult<()> {
        let cmd = BinanceSpotWsTradingCommand::CancelReplaceOrder { id, params };
        self.send_cmd(cmd).await
    }

    /// Cancels all open orders for a symbol via WebSocket API.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn cancel_all_orders(&self, symbol: impl Into<String>) -> BinanceWsApiResult<String> {
        let id = self.next_request_id();
        self.cancel_all_orders_with_id(id.clone(), symbol).await?;
        Ok(id)
    }

    /// Cancels all open orders for a symbol via WebSocket API using a pre-generated request ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn cancel_all_orders_with_id(
        &self,
        id: String,
        symbol: impl Into<String>,
    ) -> BinanceWsApiResult<()> {
        let cmd = BinanceSpotWsTradingCommand::CancelAllOrders {
            id,
            symbol: symbol.into(),
        };

        self.send_cmd(cmd).await
    }

    /// Receives the next message from the handler.
    ///
    /// Returns `None` if the receiver is closed or not initialized.
    pub async fn recv(&self) -> Option<BinanceSpotWsTradingMessage> {
        // Take the receiver out of the mutex to avoid holding it across await
        let rx_opt = {
            let mut rx_guard = self.out_rx.lock();
            rx_guard.take()
        };

        if let Some(mut rx) = rx_opt {
            let result = rx.recv().await;

            let mut rx_guard = self.out_rx.lock();
            *rx_guard = Some(rx);
            result
        } else {
            None
        }
    }

    /// Authenticates the WebSocket session via `session.logon`.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn session_logon(&self) -> BinanceWsApiResult<()> {
        self.send_cmd(BinanceSpotWsTradingCommand::SessionLogon)
            .await
    }

    /// Subscribes to the user data stream via `userDataStream.subscribe`.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler is unavailable.
    pub async fn subscribe_user_data(&self) -> BinanceWsApiResult<()> {
        self.send_cmd(BinanceSpotWsTradingCommand::SubscribeUserData)
            .await
    }

    async fn send_cmd(&self, cmd: BinanceSpotWsTradingCommand) -> BinanceWsApiResult<()> {
        self.cmd_tx
            .read()
            .await
            .send(cmd)
            .map_err(|e| BinanceWsApiError::HandlerUnavailable(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use nautilus_testkit::connection::race_command_with_publication;
    use rstest::rstest;

    use super::*;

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

        let mut ws_client = BinanceSpotWsTradingClient::new(
            Some(url),
            "startup-key".to_string(),
            "startup-secret".to_string(),
            None,
            TransportBackend::default(),
        );
        let observer = ws_client.clone();

        let command = BinanceSpotWsTradingCommand::CancelOrder {
            id: "startup-73".to_string(),
            params: CancelOrderParams::by_order_id("ETHUSDT", 724),
        };

        race_command_with_publication(
            Arc::clone(&ws_client.cmd_tx),
            ws_client.connect(),
            move || command,
            || observer.is_active(),
        )
        .await
        .expect("connect failed");
        let received = tokio::time::timeout(Duration::from_secs(2), received_rx.recv()).await;
        ws_client.disconnect().await.expect("disconnect failed");
        server.abort();

        let mut payload = received
            .expect("startup command must reach server")
            .unwrap();
        let timestamp = payload["params"]
            .as_object_mut()
            .unwrap()
            .remove("timestamp")
            .unwrap();
        let signature = payload["params"]
            .as_object_mut()
            .unwrap()
            .remove("signature")
            .unwrap();
        let timestamp = timestamp.as_u64().unwrap();
        let query = format!("apiKey=startup-key&orderId=724&symbol=ETHUSDT&timestamp={timestamp}");
        assert_eq!(
            signature,
            serde_json::json!(observer.credential.sign(&query))
        );
        assert_eq!(
            payload,
            serde_json::json!({
                "id": "startup-73",
                "method": "order.cancel",
                "params": {
                    "apiKey": "startup-key",
                    "symbol": "ETHUSDT",
                    "orderId": 724
                }
            })
        );
    }

    #[rstest]
    fn test_operational_options_are_preserved() {
        let client = BinanceSpotWsTradingClient::new(
            None,
            "api-key".to_string(),
            "hmac-secret".to_string(),
            None,
            TransportBackend::default(),
        )
        .with_proxy(Some("http://proxy.example:8080".to_string()))
        .with_recv_window(Some(45_000));

        assert_eq!(
            client.proxy_url.as_ref().map(SecretString::expose_secret),
            Some("http://proxy.example:8080")
        );
        assert_eq!(client.recv_window_ms, Some(45_000));
    }

    #[rstest]
    fn test_url_is_redacted() {
        let url = "wss://stream.example/ws/private-listen-key";
        let client = BinanceSpotWsTradingClient::new(
            Some(url.to_string()),
            "api-key".to_string(),
            "hmac-secret".to_string(),
            None,
            TransportBackend::default(),
        );

        let debug = format!("{client:?}");

        assert_eq!(client.url.expose_secret(), url);
        assert!(debug.contains(REDACTED));
        assert!(!debug.contains("private-listen-key"));
    }
}
