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

//! Orders WebSocket client for Ax.

use std::{
    collections::VecDeque,
    fmt::Debug,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use arc_swap::ArcSwap;
use dashmap::{DashMap, mapref::entry::Entry};
use nautilus_common::cache::InstrumentLookupError;
use nautilus_core::{
    AtomicMap, UUID4,
    nanos::UnixNanos,
    string::secret::SecretString,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControl,
    task::{SharedTaskSlot, TaskJoinOutcome},
};
use nautilus_model::{
    enums::TimeInForce,
    events::OrderInitialized,
    identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, TraderId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    types::{Price, Quantity},
};
use nautilus_network::{
    ConnectionUrl,
    http::create_standard_nautilus_headers,
    mode::ConnectionMode,
    websocket::{
        AuthTracker, InitialConnectRetryPolicy, PingHandler, ReconnectHeaders, TransportBackend,
        WebSocketClient, WebSocketConfig, auth::AuthResultReceiver, channel_epoch_message_handler,
    },
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::handler::{AxOrdersWsFeedHandler, HandlerCommand, WsOrderInfo};
use crate::{
    common::{
        consts::AX_NAUTILUS_TAG,
        enums::{AxOrderRequestType, AxOrderSide, AxSelfTradeBehavior, AxTimeInForce},
        parse::{client_order_id_to_cid, quantity_to_contracts},
    },
    websocket::messages::{AxOrdersWsMessage, AxWsPlaceOrder, OrderMetadata},
};

/// Result type for Ax orders WebSocket operations.
pub type AxOrdersWsResult<T> = Result<T, AxOrdersWsClientError>;

/// Shared caches for order state tracking between the client and consumers.
#[derive(Clone, Debug)]
pub struct OrdersCaches {
    /// Maps client order IDs to order metadata.
    pub orders_metadata: Arc<DashMap<ClientOrderId, OrderMetadata>>,
    /// Maps venue order IDs to client order IDs.
    pub venue_to_client_id: Arc<DashMap<VenueOrderId, ClientOrderId>>,
    /// Maps AX cid values to client order IDs.
    pub cid_to_client_order_id: Arc<DashMap<u64, ClientOrderId>>,
    pub(crate) pending_modifies: Arc<DashMap<VenueOrderId, (ClientOrderId, usize, bool)>>,
    pub(crate) cancel_tracking: Arc<Mutex<CancelTracking>>,
}

#[derive(Debug, Default)]
pub(crate) struct CancelTracking {
    pub submissions: AHashSet<ClientOrderId>,
    pub intents: AHashMap<UUID4, (ClientOrderId, Option<VenueOrderId>)>,
    pub attempts: AHashMap<UUID4, (UUID4, ClientOrderId, VenueOrderId)>,
    pub direct_cancels: AHashMap<ClientOrderId, VecDeque<(VenueOrderId, UUID4)>>,
    pub ambiguous_cancel_rejections: AHashSet<(ClientOrderId, VenueOrderId)>,
    pub ambiguous_replaces: AHashSet<VenueOrderId>,
}

impl CancelTracking {
    pub(crate) fn remove_direct_cancel(
        &mut self,
        client_order_id: ClientOrderId,
        command_id: UUID4,
    ) {
        if let Some(entries) = self.direct_cancels.get_mut(&client_order_id) {
            if let Some(index) = entries.iter().position(|(_, id)| *id == command_id) {
                entries.remove(index);
            }

            if entries.is_empty() {
                self.direct_cancels.remove(&client_order_id);
            }
        }
    }
}

impl Default for OrdersCaches {
    fn default() -> Self {
        Self {
            orders_metadata: Arc::new(DashMap::new()),
            venue_to_client_id: Arc::new(DashMap::new()),
            cid_to_client_order_id: Arc::new(DashMap::new()),
            pending_modifies: Arc::new(DashMap::new()),
            cancel_tracking: Arc::new(Mutex::new(CancelTracking::default())),
        }
    }
}

/// Error type for the Ax orders WebSocket client.
#[derive(Clone, Debug)]
pub enum AxOrdersWsClientError {
    /// Transport/connection error.
    Transport(String),
    /// Channel send error.
    ChannelError(String),
    /// Authentication error.
    AuthenticationError(String),
    /// Client-side validation error.
    ClientError(String),
}

impl core::fmt::Display for AxOrdersWsClientError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Transport(msg) => write!(f, "Transport error: {msg}"),
            Self::ChannelError(msg) => write!(f, "Channel error: {msg}"),
            Self::AuthenticationError(msg) => write!(f, "Authentication error: {msg}"),
            Self::ClientError(msg) => write!(f, "Client error: {msg}"),
        }
    }
}

impl std::error::Error for AxOrdersWsClientError {}

impl From<&'static str> for AxOrdersWsClientError {
    fn from(msg: &'static str) -> Self {
        Self::ClientError(msg.to_string())
    }
}

/// Orders WebSocket client for Ax.
///
/// Provides authenticated order management including placing, canceling,
/// and monitoring order status via WebSocket.
pub struct AxOrdersWebSocketClient {
    clock: &'static AtomicTime,
    url: ConnectionUrl,
    heartbeat: Option<u64>,
    reconnect_headers: Arc<Mutex<Option<ReconnectHeaders>>>,
    connection_mode: Arc<ArcSwap<AtomicU8>>,
    cmd_tx: Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>>,
    out_rx: Option<Arc<tokio::sync::mpsc::UnboundedReceiver<AxOrdersWsMessage>>>,
    signal: Arc<AtomicBool>,
    cancellation_token: Arc<ArcSwap<CancellationToken>>,
    task_handle: Arc<SharedTaskSlot<()>>,
    connect_lock: Arc<tokio::sync::Mutex<()>>,
    auth_tracker: AuthTracker,
    instruments_cache: Arc<AtomicMap<Ustr, InstrumentAny>>,
    caches: OrdersCaches,
    request_id_counter: Arc<AtomicI64>,
    account_id: AccountId,
    trader_id: TraderId,
    transport_backend: TransportBackend,
    proxy_url: Option<SecretString>,
    cancel_on_disconnect: Option<bool>,
    socket_control: Option<SocketControl>,
}

impl Debug for AxOrdersWebSocketClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct(stringify!(AxOrdersWebSocketClient))
            .field("url", &self.url)
            .field("heartbeat", &self.heartbeat)
            .field("account_id", &self.account_id)
            .finish()
    }
}

impl Clone for AxOrdersWebSocketClient {
    fn clone(&self) -> Self {
        Self {
            clock: self.clock,
            url: self.url.clone(),
            heartbeat: self.heartbeat,
            reconnect_headers: Arc::clone(&self.reconnect_headers),
            connection_mode: Arc::clone(&self.connection_mode),
            cmd_tx: Arc::clone(&self.cmd_tx),
            out_rx: None, // Each clone gets its own receiver
            signal: Arc::clone(&self.signal),
            cancellation_token: Arc::clone(&self.cancellation_token),
            task_handle: Arc::clone(&self.task_handle),
            connect_lock: Arc::clone(&self.connect_lock),
            auth_tracker: self.auth_tracker.clone(),
            instruments_cache: Arc::clone(&self.instruments_cache),
            caches: self.caches.clone(),
            request_id_counter: Arc::clone(&self.request_id_counter),
            account_id: self.account_id,
            trader_id: self.trader_id,
            transport_backend: self.transport_backend,
            proxy_url: self.proxy_url.clone(),
            cancel_on_disconnect: self.cancel_on_disconnect,
            socket_control: self.socket_control.clone(),
        }
    }
}

impl AxOrdersWebSocketClient {
    fn initial_connect_retry_policy() -> InitialConnectRetryPolicy {
        InitialConnectRetryPolicy {
            max_attempts: NonZeroU32::new(5).expect("initial connect attempts must be non-zero"),
            delay_initial: Duration::from_millis(500),
            delay_max: Duration::from_secs(5),
            backoff_factor: 2.0,
            jitter_ms: 250,
        }
    }

    /// Creates a new Ax orders WebSocket client.
    #[must_use]
    pub fn new(
        url: String,
        account_id: AccountId,
        trader_id: TraderId,
        heartbeat: u64,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> Self {
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();

        let initial_mode = AtomicU8::new(ConnectionMode::Closed.as_u8());
        let connection_mode = Arc::new(ArcSwap::from_pointee(initial_mode));

        Self {
            clock: get_atomic_clock_realtime(),
            url: url.into(),
            heartbeat: Some(heartbeat),
            reconnect_headers: Arc::new(Mutex::new(None)),
            connection_mode,
            cmd_tx: Arc::new(tokio::sync::RwLock::new(cmd_tx)),
            out_rx: None,
            signal: Arc::new(AtomicBool::new(false)),
            cancellation_token: Arc::new(ArcSwap::from_pointee(CancellationToken::new())),
            task_handle: Arc::new(SharedTaskSlot::new()),
            connect_lock: Arc::new(tokio::sync::Mutex::new(())),
            auth_tracker: AuthTracker::default(),
            instruments_cache: Arc::new(AtomicMap::new()),
            caches: OrdersCaches::default(),
            request_id_counter: Arc::new(AtomicI64::new(1)),
            account_id,
            trader_id,
            transport_backend,
            proxy_url: proxy_url.map(SecretString::from),
            cancel_on_disconnect: None,
            socket_control: None,
        }
    }

    pub(crate) fn with_cancel_on_disconnect(mut self, enabled: bool) -> AxOrdersWsResult<Self> {
        let url = orders_ws_url(self.url.expose(), enabled)?;
        self.url = url.into();
        self.cancel_on_disconnect = Some(enabled);
        Ok(self)
    }

    /// Configures socket state reporting and reconnect control.
    #[must_use]
    pub fn with_socket_control(mut self, control: SocketControl) -> Self {
        self.socket_control = Some(control);
        self
    }

    fn generate_ts_init(&self) -> UnixNanos {
        self.clock.get_time_ns()
    }

    /// Returns the WebSocket URL.
    #[must_use]
    pub fn url(&self) -> &str {
        self.url.expose()
    }

    /// Returns the account ID.
    #[must_use]
    pub fn account_id(&self) -> AccountId {
        self.account_id
    }

    /// Returns whether the client is currently connected and active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        let connection_mode_arc = self.connection_mode.load();
        ConnectionMode::from_atomic(&connection_mode_arc).is_active()
            && !self.signal.load(Ordering::Acquire)
    }

    pub(crate) fn is_authenticated(&self) -> bool {
        self.auth_tracker.is_authenticated()
    }

    /// Returns whether the client is closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        let connection_mode_arc = self.connection_mode.load();
        ConnectionMode::from_atomic(&connection_mode_arc).is_closed()
            || self.signal.load(Ordering::Acquire)
    }

    /// Generates a unique request ID.
    fn next_request_id(&self) -> i64 {
        self.request_id_counter.fetch_add(1, Ordering::Relaxed)
    }

    /// Caches an instrument for use during message parsing.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        let symbol = instrument.symbol().inner();
        self.instruments_cache.insert(symbol, instrument);
    }

    /// Caches multiple instruments for use during message parsing.
    pub fn cache_instruments(&self, instruments: &[InstrumentAny]) {
        self.instruments_cache.rcu(|m| {
            for inst in instruments {
                m.insert(inst.symbol().inner(), inst.clone());
            }
        });
    }

    /// Updates the token used by future automatic reconnect attempts.
    ///
    /// Updating the token does not interrupt the active WebSocket connection.
    ///
    /// # Errors
    ///
    /// Returns an error if the reconnect header cannot be updated.
    pub fn update_auth_token(&self, token: &str) -> AxOrdersWsResult<()> {
        let value = format!("Bearer {token}");

        if let Some(headers) = self.reconnect_headers.lock().as_ref() {
            headers
                .update("Authorization", &value)
                .map_err(|e| AxOrdersWsClientError::Transport(e.to_string()))?;
        }
        Ok(())
    }

    /// Returns a cached instrument by symbol.
    #[must_use]
    pub fn get_cached_instrument(&self, symbol: &Ustr) -> Option<InstrumentAny> {
        self.instruments_cache.get_cloned(symbol)
    }

    /// Returns the shared order caches.
    #[must_use]
    pub fn caches(&self) -> &OrdersCaches {
        &self.caches
    }

    /// Returns the instruments cache.
    #[must_use]
    pub fn instruments_cache(&self) -> Arc<AtomicMap<Ustr, InstrumentAny>> {
        Arc::clone(&self.instruments_cache)
    }

    /// Returns the orders metadata cache.
    #[must_use]
    pub fn orders_metadata(&self) -> &Arc<DashMap<ClientOrderId, OrderMetadata>> {
        &self.caches.orders_metadata
    }

    /// Returns the cid to client order ID mapping for order correlation.
    #[must_use]
    pub fn cid_to_client_order_id(&self) -> &Arc<DashMap<u64, ClientOrderId>> {
        &self.caches.cid_to_client_order_id
    }

    /// Resolves a cid to a `ClientOrderId` if the mapping exists.
    #[must_use]
    pub fn resolve_cid(&self, cid: u64) -> Option<ClientOrderId> {
        self.caches.cid_to_client_order_id.get(&cid).map(|v| *v)
    }

    /// Registers an external order with the WebSocket handler for event tracking.
    ///
    /// This allows the handler to create proper events (e.g., `OrderCanceled`, `OrderFilled`)
    /// for orders that were reconciled externally and not submitted through this client.
    ///
    /// Returns `false` if the instrument is not cached (registration skipped).
    pub fn register_external_order(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        instrument_id: InstrumentId,
        strategy_id: StrategyId,
    ) -> bool {
        if self.caches.orders_metadata.contains_key(&client_order_id) {
            return true;
        }

        // Required for correct precision on fills
        let symbol = instrument_id.symbol.inner();
        let Some(instrument) = self.get_cached_instrument(&symbol) else {
            log::warn!(
                "Cannot register external order {client_order_id}: \
                 instrument {instrument_id} not in cache"
            );
            return false;
        };

        let metadata = OrderMetadata {
            trader_id: self.trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            order_init: None,
            is_accepted: true,
            venue_order_id: Some(venue_order_id),
            ts_init: self.generate_ts_init(),
            size_precision: instrument.size_precision(),
            price_precision: instrument.price_precision(),
            quote_currency: instrument.quote_currency(),
        };

        self.caches
            .orders_metadata
            .insert(client_order_id, metadata);
        self.caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);

        log::debug!(
            "Registered external order {client_order_id} ({venue_order_id}) for {instrument_id} [{strategy_id}]"
        );

        true
    }

    /// Establishes the WebSocket connection with authentication.
    ///
    /// # Arguments
    ///
    /// * `bearer_token` - The bearer token for authentication.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection cannot be established.
    pub async fn connect(&mut self, bearer_token: &str) -> AxOrdersWsResult<()> {
        let connect_lock = Arc::clone(&self.connect_lock);
        let _guard = connect_lock.lock().await;

        self.finish_previous_handler().await?;

        self.signal.store(false, Ordering::Release);
        let cancellation_token = CancellationToken::new();
        self.cancellation_token
            .store(Arc::new(cancellation_token.clone()));

        let (raw_handler, raw_rx) = channel_epoch_message_handler();

        // No-op ping handler: handler owns the WebSocketClient and responds to pings directly
        let ping_handler: PingHandler = Arc::new(move |_payload: Vec<u8>| {
            // Handler responds to pings internally via select! loop
        });

        let mut headers = create_standard_nautilus_headers();
        headers.push((
            "Authorization".to_string(),
            format!("Bearer {bearer_token}"),
        ));

        let config = WebSocketConfig {
            url: self.url.expose().to_owned(),
            headers,
            heartbeat_interval_secs: self.heartbeat,
            heartbeat_payload: None, // Ax server sends heartbeats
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
                .map(|url| url.expose_secret().to_owned()),
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::epoch_builder()
            .config(config.clone())
            .epoch_handler(raw_handler.clone())
            .ping_handler(ping_handler.clone())
            .initial_connect_retry_policy(Self::initial_connect_retry_policy())
            .cancellation_token(cancellation_token)
            .maybe_state_sink(self.socket_control.as_ref().map(SocketControl::sink))
            .connect()
            .await
            .map_err(|e| {
                AxOrdersWsClientError::Transport(format!(
                    "WebSocket connection failed: {}: {}",
                    self.url.origin(),
                    e.redacted_message()
                ))
            })?;

        if self.cancel_on_disconnect.is_some() {
            client.set_auth_tracker(self.auth_tracker.clone(), true);
        }

        let connection_mode = client.connection_mode_atomic();
        let reconnect_handle = client.reconnect_handle();
        *self.reconnect_headers.lock() = Some(client.reconnect_headers());

        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel::<AxOrdersWsMessage>();
        self.out_rx = Some(Arc::new(out_rx));

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        cmd_tx
            .send(HandlerCommand::SetClient(client))
            .map_err(|e| AxOrdersWsClientError::ChannelError(e.to_string()))?;

        if self.cancel_on_disconnect.is_none() {
            cmd_tx
                .send(HandlerCommand::SessionAuthenticated)
                .map_err(|e| AxOrdersWsClientError::ChannelError(e.to_string()))?;
        }

        {
            let mut command_sender = self.cmd_tx.write().await;
            *command_sender = cmd_tx.clone();
            self.connection_mode.store(connection_mode);
        }

        let login = self.cancel_on_disconnect.map(|_| self.auth_tracker.begin());
        let cancel_on_disconnect = self.cancel_on_disconnect;
        let signal = Arc::clone(&self.signal);
        let auth_tracker = self.auth_tracker.clone();
        let orders_metadata = Arc::clone(&self.caches.orders_metadata);
        let venue_to_client_order_id = Arc::clone(&self.caches.venue_to_client_id);
        let cancel_tracking = Arc::clone(&self.caches.cancel_tracking);

        if let Err(e) = self.task_handle.spawn(async move {
            let mut handler = AxOrdersWsFeedHandler::new(
                signal.clone(),
                cmd_rx,
                raw_rx,
                auth_tracker.clone(),
                cancel_on_disconnect,
                orders_metadata,
                venue_to_client_order_id,
                cancel_tracking.clone(),
            );

            while let Some(msg) = handler.next().await {
                if matches!(msg, AxOrdersWsMessage::Reconnected) {
                    log::info!("WebSocket reconnected, authentication will be restored");
                }

                if out_tx.send(msg).is_err() {
                    log::debug!("Output channel closed");
                    break;
                }
            }

            log::debug!("Handler loop exited");
        }) {
            self.out_rx = None;

            if login.is_some() {
                self.auth_tracker
                    .fail("Failed to start orders WebSocket handler");
            }

            return Err(AxOrdersWsClientError::Transport(format!(
                "Failed to start WebSocket handler task: {e}"
            )));
        }

        if let Some(receiver) = login {
            self.await_login(receiver).await?;
        }

        if let Some(control) = &self.socket_control {
            control.register(move || reconnect_handle.request_reconnect());
        }

        Ok(())
    }

    async fn finish_previous_handler(&self) -> AxOrdersWsResult<()> {
        if !self.task_handle.is_empty() && !self.task_handle.is_finished() {
            return Err(AxOrdersWsClientError::ClientError(
                "WebSocket handler is already running".to_string(),
            ));
        }

        if let Some(outcome) = self
            .task_handle
            .finish(Duration::from_secs(2), Duration::from_secs(2))
            .await
        {
            match outcome {
                TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => {}
                TaskJoinOutcome::Failed(error) => {
                    return Err(AxOrdersWsClientError::ClientError(format!(
                        "Previous WebSocket handler failed: {error}"
                    )));
                }
                TaskJoinOutcome::Incomplete => {
                    return Err(AxOrdersWsClientError::ClientError(
                        "Previous WebSocket handler did not stop within shutdown bounds"
                            .to_string(),
                    ));
                }
            }
        }

        Ok(())
    }

    async fn await_login(&mut self, receiver: AuthResultReceiver) -> AxOrdersWsResult<()> {
        let error = match receiver.await {
            Ok(Ok(())) => None,
            Ok(Err(message)) => Some(message),
            Err(_) => Some("Orders WebSocket login channel closed".to_string()),
        };

        let Some(error) = error else {
            return Ok(());
        };

        self.auth_tracker.fail(error.clone());

        if let Err(cleanup_error) = self.close_inner().await {
            return Err(AxOrdersWsClientError::AuthenticationError(format!(
                "{error}; cleanup failed: {cleanup_error}"
            )));
        }

        Err(AxOrdersWsClientError::AuthenticationError(error))
    }

    /// Submits the AX priced order shape using Nautilus domain types.
    ///
    /// Retains `order_init` for event correlation and the original order type and side.
    /// The remaining arguments describe the current wire order, including a market order's
    /// preview price and IOC time-in-force. `self_trade` carries the venue `st` option parsed
    /// from strategy order params.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The time-in-force is not supported.
    /// - The instrument is not found in the cache.
    /// - The order command cannot be sent.
    #[expect(clippy::too_many_arguments)]
    pub async fn submit_order(
        &self,
        order_init: &OrderInitialized,
        quantity: Quantity,
        time_in_force: TimeInForce,
        price: Price,
        post_only: bool,
        self_trade: Option<AxSelfTradeBehavior>,
        command_id: Option<UUID4>,
    ) -> AxOrdersWsResult<i64> {
        let trader_id = order_init.trader_id;
        let strategy_id = order_init.strategy_id;
        let instrument_id = order_init.instrument_id;
        let client_order_id = order_init.client_order_id;
        let order_side = order_init.order_side;
        // Get instrument from cache for precision
        let symbol = instrument_id.symbol.inner();
        let instrument = self.get_cached_instrument(&symbol).ok_or_else(|| {
            AxOrdersWsClientError::ClientError(
                InstrumentLookupError::not_found(instrument_id).to_string(),
            )
        })?;

        let ax_side = AxOrderSide::from(order_side);

        let qty_contracts = quantity_to_contracts(quantity)
            .map_err(|e| AxOrdersWsClientError::ClientError(e.to_string()))?;

        let request_id = self.next_request_id();
        let ax_tif = AxTimeInForce::try_from(time_in_force)?;
        let cid = client_order_id_to_cid(&client_order_id);

        reserve_cid_mapping(&self.caches, cid, client_order_id)?;

        // Store order metadata for event correlation (after validation to avoid stale entries)
        let metadata = OrderMetadata {
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            order_init: Some(order_init.clone()),
            is_accepted: false,
            venue_order_id: None,
            ts_init: self.generate_ts_init(),
            size_precision: instrument.size_precision(),
            price_precision: instrument.price_precision(),
            quote_currency: instrument.quote_currency(),
        };
        self.caches
            .orders_metadata
            .insert(client_order_id, metadata);

        let order = AxWsPlaceOrder {
            rid: request_id,
            t: AxOrderRequestType::PlaceOrder,
            s: symbol,
            d: ax_side,
            q: qty_contracts,
            p: price.as_decimal(),
            tif: ax_tif,
            po: post_only,
            st: self_trade,
            tag: Some(AX_NAUTILUS_TAG.to_string()),
            cid: Some(cid),
        };

        let order_info = WsOrderInfo {
            client_order_id,
            symbol,
            cid,
            command_id,
        };

        let result = self
            .send_cmd(HandlerCommand::PlaceOrder {
                request_id,
                order,
                order_info,
            })
            .await;

        result?;
        Ok(request_id)
    }

    /// Cancels an order via WebSocket.
    ///
    /// Uses the tracked venue order ID first, including a replacement ID.
    /// The supplied `venue_order_id` is a fallback for orders without a tracked ID.
    ///
    /// # Errors
    ///
    /// Returns an error if no venue order ID is known or the cancel command cannot be sent.
    pub async fn cancel_order(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: Option<VenueOrderId>,
    ) -> AxOrdersWsResult<i64> {
        self.cancel_order_with_command_id(client_order_id, venue_order_id, None)
            .await
    }

    pub(crate) async fn cancel_order_with_command_id(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: Option<VenueOrderId>,
        command_id: Option<UUID4>,
    ) -> AxOrdersWsResult<i64> {
        let venue_order_id = self
            .caches
            .orders_metadata
            .get(&client_order_id)
            .and_then(|metadata| metadata.venue_order_id)
            .or(venue_order_id)
            .ok_or_else(|| {
                AxOrdersWsClientError::ClientError(format!(
                    "Cannot cancel order {client_order_id}: missing venue_order_id"
                ))
            })?;

        let order_id = venue_order_id.to_string();
        let request_id = self.next_request_id();

        self.send_cmd(HandlerCommand::CancelOrder {
            request_id,
            order_id,
            client_order_id,
            command_id,
        })
        .await?;

        Ok(request_id)
    }

    pub(crate) async fn send_pending_cancels(&self, confirmed_parent: Option<VenueOrderId>) {
        if self.caches.cancel_tracking.lock().intents.is_empty() {
            return;
        }

        let sender = self.cmd_tx.read().await;
        let mut tracking = self.caches.cancel_tracking.lock();
        let confirmed_parent =
            confirmed_parent.filter(|id| tracking.ambiguous_replaces.contains(id));
        let CancelTracking {
            intents, attempts, ..
        } = &mut *tracking;

        for (&command_id, (client_order_id, attempted)) in intents {
            let client_order_id = *client_order_id;

            let Some(metadata) = self.caches.orders_metadata.get(&client_order_id) else {
                continue;
            };

            let Some(active) = metadata.venue_order_id else {
                continue;
            };

            if *attempted == Some(active)
                || (confirmed_parent != Some(active)
                    && self.caches.pending_modifies.contains_key(&active))
            {
                continue;
            }

            let attempt_id = UUID4::new();

            let command = HandlerCommand::CancelOrder {
                request_id: self.next_request_id(),
                order_id: active.to_string(),
                client_order_id,
                command_id: Some(attempt_id),
            };

            if sender.send(command).is_ok() {
                *attempted = Some(active);
                attempts.insert(attempt_id, (command_id, client_order_id, active));
            }
        }
    }

    /// Requests open orders via WebSocket.
    ///
    /// # Errors
    ///
    /// Returns an error if the request command cannot be sent.
    pub async fn get_open_orders(&self) -> AxOrdersWsResult<i64> {
        let request_id = self.next_request_id();

        self.send_cmd(HandlerCommand::GetOpenOrders { request_id })
            .await?;

        Ok(request_id)
    }

    /// Returns a stream of WebSocket messages.
    ///
    /// # Panics
    ///
    /// Panics if called before `connect()` or if the stream has already been taken.
    pub fn stream(&mut self) -> impl futures_util::Stream<Item = AxOrdersWsMessage> + 'static {
        let rx = self
            .out_rx
            .take()
            .expect("Stream receiver already taken or client not connected - stream() can only be called once");
        let mut rx = Arc::try_unwrap(rx).expect(
            "Cannot take ownership of stream - client was cloned and other references exist",
        );
        async_stream::stream! {
            while let Some(msg) = rx.recv().await {
                yield msg;
            }
        }
    }

    pub(crate) fn begin_shutdown(&self) {
        self.cancellation_token.load().cancel();
        self.signal.store(true, Ordering::Release);
    }

    /// Disconnects the WebSocket connection gracefully.
    pub async fn disconnect(&self) {
        log::debug!("Disconnecting WebSocket");
        let _ = self.send_cmd(HandlerCommand::Disconnect).await;
    }

    /// Closes the WebSocket connection and cleans up resources.
    ///
    /// # Errors
    ///
    /// Returns an error if the handler task fails or does not stop after abort.
    pub async fn close(&mut self) -> anyhow::Result<()> {
        let connect_lock = Arc::clone(&self.connect_lock);
        let _guard = connect_lock.lock().await;
        self.close_inner().await
    }

    async fn close_inner(&mut self) -> anyhow::Result<()> {
        log::debug!("Closing WebSocket client");

        // Send disconnect first to allow graceful cleanup before signal
        self.cancellation_token.load().cancel();
        let _ = self.send_cmd(HandlerCommand::Disconnect).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.signal.store(true, Ordering::Release);
        self.auth_tracker.fail("Orders WebSocket disconnected");

        let outcome = self
            .task_handle
            .finish(Duration::from_secs(2), Duration::from_secs(2))
            .await;
        *self.reconnect_headers.lock() = None;
        self.out_rx = None;

        if let Some(control) = &self.socket_control {
            control.deregister();
        }

        match outcome {
            None | Some(TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted) => Ok(()),
            Some(TaskJoinOutcome::Failed(error)) => Err(anyhow::anyhow!(
                "Architect AX orders WebSocket handler failed: {error}"
            )),
            Some(TaskJoinOutcome::Incomplete) => Err(anyhow::anyhow!(
                "Architect AX orders WebSocket handler did not stop after abort"
            )),
        }
    }

    async fn send_cmd(&self, cmd: HandlerCommand) -> AxOrdersWsResult<()> {
        let guard = self.cmd_tx.read().await;
        guard
            .send(cmd)
            .map_err(|e| AxOrdersWsClientError::ChannelError(e.to_string()))
    }
}

impl Drop for AxOrdersWebSocketClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self.task_handle) == 1 && !self.task_handle.is_empty() {
            self.cancellation_token.load().cancel();
            self.signal.store(true, Ordering::Release);
            self.task_handle.abort();

            if let Some(control) = &self.socket_control {
                control.deregister();
            }
        }
    }
}

fn orders_ws_url(url: &str, cancel_on_disconnect: bool) -> AxOrdersWsResult<String> {
    let (without_fragment, fragment) = url
        .split_once('#')
        .map_or((url, None), |(base, fragment)| (base, Some(fragment)));

    let (base, query) = without_fragment
        .split_once('?')
        .map_or((without_fragment, None), |(base, query)| {
            (base, Some(query))
        });

    let mut retained = Vec::new();

    if let Some(query) = query {
        for segment in query.split('&').filter(|segment| !segment.is_empty()) {
            let pairs: Vec<(String, String)> =
                serde_urlencoded::from_str(segment).map_err(|e| {
                    AxOrdersWsClientError::ClientError(format!(
                        "Invalid orders WebSocket query encoding: {e}"
                    ))
                })?;

            if pairs
                .first()
                .is_some_and(|(key, _)| key == "cancel_on_disconnect")
            {
                continue;
            }

            retained.push(segment);
        }
    }

    if cancel_on_disconnect {
        retained.push("cancel_on_disconnect=true");
    }

    let mut url = base.to_string();
    if !retained.is_empty() {
        url.push('?');
        url.push_str(&retained.join("&"));
    }

    if let Some(fragment) = fragment {
        url.push('#');
        url.push_str(fragment);
    }

    Ok(url)
}

pub(crate) fn reserve_cid_mapping(
    caches: &OrdersCaches,
    cid: u64,
    client_order_id: ClientOrderId,
) -> AxOrdersWsResult<()> {
    match caches.cid_to_client_order_id.entry(cid) {
        Entry::Vacant(entry) => {
            entry.insert(client_order_id);
            Ok(())
        }
        Entry::Occupied(entry) => Err(AxOrdersWsClientError::ClientError(format!(
            "AX cid {cid} is already mapped to {}",
            entry.get(),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures_util::StreamExt;
    use nautilus_testkit::connection::race_command_with_publication;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::disabled_without_query("ws://ax/orders/ws", false, "ws://ax/orders/ws")]
    #[case::enabled_without_query(
        "ws://ax/orders/ws",
        true,
        "ws://ax/orders/ws?cancel_on_disconnect=true"
    )]
    #[case::disabled_removes_existing(
        "ws://ax/orders/ws?cancel_on_disconnect=true",
        false,
        "ws://ax/orders/ws"
    )]
    #[case::enabled_replaces_existing(
        "ws://ax/orders/ws?cancel_on_disconnect=false",
        true,
        "ws://ax/orders/ws?cancel_on_disconnect=true"
    )]
    #[case::enabled_deduplicates(
        "ws://ax/orders/ws?cancel_on_disconnect=false&cancel_on_disconnect=true",
        true,
        "ws://ax/orders/ws?cancel_on_disconnect=true"
    )]
    #[case::preserves_raw_query_and_fragment(
        "ws://ax/orders/ws?token=a%20b&flag&cancel_on_disconnect=false#fragment",
        true,
        "ws://ax/orders/ws?token=a%20b&flag&cancel_on_disconnect=true#fragment"
    )]
    #[case::removes_encoded_key(
        "ws://ax/orders/ws?token=a%20b&%63ancel_on_disconnect=false#fragment",
        false,
        "ws://ax/orders/ws?token=a%20b#fragment"
    )]
    fn test_orders_ws_url(
        #[case] url: &str,
        #[case] cancel_on_disconnect: bool,
        #[case] expected: &str,
    ) {
        assert_eq!(orders_ws_url(url, cancel_on_disconnect).unwrap(), expected);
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

        let mut ws_client = AxOrdersWebSocketClient::new(
            url,
            AccountId::from("AX-001"),
            TraderId::from("TRADER-001"),
            30,
            TransportBackend::default(),
            None,
        );
        let observer = ws_client.clone();
        let command = HandlerCommand::GetOpenOrders { request_id: 72 };
        race_command_with_publication(
            Arc::clone(&ws_client.cmd_tx),
            ws_client.connect("startup-token"),
            move || command,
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
        assert_eq!(
            payload,
            serde_json::json!({
                "rid": 72,
                "t": "o"
            })
        );
    }

    #[tokio::test]
    async fn test_drop_aborts_handler_task() {
        let client = AxOrdersWebSocketClient::new(
            "wss://example.com/orders/ws".to_string(),
            AccountId::from("AX-001"),
            TraderId::from("TRADER-001"),
            30,
            TransportBackend::default(),
            None,
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _dropped_tx = dropped_tx;
            started_tx.send(()).expect("started receiver");
            std::future::pending::<()>().await;
        });

        client.task_handle.insert(handle);
        started_rx.await.expect("handler task started");

        drop(client);

        tokio::time::timeout(Duration::from_secs(5), dropped_rx)
            .await
            .expect("handler task future should be dropped")
            .expect_err("aborted task should drop its sender");
    }

    #[rstest]
    fn test_reserve_cid_mapping_rejects_collision() {
        let caches = OrdersCaches::default();
        let cid = 123;
        let first_client_order_id = ClientOrderId::from("CID-123-A");
        let second_client_order_id = ClientOrderId::from("CID-123-B");

        reserve_cid_mapping(&caches, cid, first_client_order_id).unwrap();
        let result = reserve_cid_mapping(&caches, cid, second_client_order_id);

        assert!(matches!(
            result,
            Err(AxOrdersWsClientError::ClientError(msg))
                if msg == "AX cid 123 is already mapped to CID-123-A"
        ));
        assert_eq!(
            caches
                .cid_to_client_order_id
                .get(&cid)
                .map(|client_order_id| *client_order_id),
            Some(first_client_order_id),
        );
    }
}
