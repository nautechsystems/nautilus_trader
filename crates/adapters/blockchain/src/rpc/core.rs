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

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    fmt::Debug,
    sync::Arc,
    time::Duration,
};

use alloy::primitives::Address;
use nautilus_core::{
    hex,
    string::secret::{REDACTED, SecretString},
};
use nautilus_live::SocketControl;
#[cfg(feature = "hypersync")]
use nautilus_model::defi::DexType;
use nautilus_model::defi::{
    Block, Chain, PoolIdentifier,
    rpc::{RpcLog, RpcNodeWssResponse},
};
use nautilus_network::{
    RECONNECTED,
    dst::time,
    error::SendError,
    http::create_standard_nautilus_headers,
    websocket::{
        TransportBackend, WebSocketClient, WebSocketConfig, channel_epoch_message_handler,
    },
};
use tokio_tungstenite::tungstenite::Message;

#[cfg(feature = "hypersync")]
use crate::exchanges::get_dex_extended;
use crate::rpc::{
    error::BlockchainRpcClientError,
    log::{extract_address, extract_log_index, extract_transaction_hash},
    types::{BlockchainMessage, RpcEventType},
    utils::{
        extract_rpc_subscription_id, is_subscription_confirmation_response, is_subscription_event,
        is_unsubscribe_confirmation_response,
    },
};

const RPC_CONNECT_TIMEOUT_MS: u64 = 10_000;

/// Core implementation of a blockchain RPC client that serves as the base for all chain-specific clients.
///
/// It provides a shared implementation of common blockchain RPC functionality, handling:
/// - WebSocket connection management with blockchain RPC node.
/// - Subscription lifecycle (creation, tracking, and termination).
/// - Message serialization and deserialization of RPC messages.
/// - Event type mapping and dispatching.
/// - Automatic subscription re-establishment on reconnection.
pub struct CoreBlockchainRpcClient {
    /// The blockchain network type this client connects to.
    chain: Chain,
    /// WebSocket secure URL for the blockchain node's RPC endpoint.
    wss_rpc_url: String,
    /// Auto-incrementing counter for generating unique RPC request IDs.
    request_id: u64,
    /// Tracks in-flight subscription requests by request ID with event type and connection epoch.
    pending_subscription_request: HashMap<u64, (RpcEventType, u64)>,
    /// Request ids pruned by reconnect whose confirmations arrive too late to act on.
    dead_subscription_requests: HashSet<u64>,
    /// Tracks active subscription IDs with event type and owning connection epoch.
    subscription_event_types: HashMap<String, (RpcEventType, u64)>,
    /// The active WebSocket client connection.
    wss_client: Option<Arc<WebSocketClient>>,
    /// Channel receiver for consuming WebSocket messages.
    wss_consumer_rx: Option<tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>>,
    /// Tracks desired subscriptions that need to be re-established on reconnection.
    subscriptions: HashMap<RpcEventType, RpcSubscription>,
    /// WebSocket transport backend (defaults to `Sockudo`).
    transport_backend: TransportBackend,
    /// Optional proxy URL for the WebSocket connection.
    proxy_url: Option<SecretString>,
    socket_control: Option<SocketControl>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "Keep market data inline on the receive path"
)]
pub(crate) enum RpcStreamUpdate {
    Message(BlockchainMessage),
    Reconnected { block_confirmed: bool },
    BlockSubscriptionConfirmed,
    BlockSubscriptionFailed(BlockchainRpcClientError),
    PoolSubscriptionFailed(BlockchainRpcClientError),
}

impl RpcStreamUpdate {
    fn subscription_failed(event_type: RpcEventType, error: BlockchainRpcClientError) -> Self {
        if event_type == RpcEventType::NewBlock {
            Self::BlockSubscriptionFailed(error)
        } else {
            Self::PoolSubscriptionFailed(error)
        }
    }
}

impl Debug for CoreBlockchainRpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(CoreBlockchainRpcClient))
            .field("chain", &self.chain)
            .field("wss_rpc_url", &REDACTED)
            .field("request_id", &self.request_id)
            .field(
                "pending_subscription_request",
                &self.pending_subscription_request,
            )
            .field(
                "dead_subscription_requests",
                &self.dead_subscription_requests,
            )
            .field("subscription_event_types", &self.subscription_event_types)
            .field(
                "wss_client",
                &self.wss_client.as_ref().map(|_| "<WebSocketClient>"),
            )
            .field(
                "wss_consumer_rx",
                &self.wss_consumer_rx.as_ref().map(|_| "<Receiver>"),
            )
            .field("subscription_count", &self.subscriptions.len())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RpcSubscription {
    name: String,
    filter: Option<serde_json::Value>,
}

impl RpcSubscription {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            filter: None,
        }
    }

    fn pool_logs(addresses: &[Address], event_signature: &str) -> Self {
        let mut addresses: Vec<String> = addresses
            .iter()
            .map(|address| format!("{address:?}"))
            .collect();
        addresses.sort();
        addresses.dedup();

        Self {
            name: "logs".to_string(),
            filter: Some(serde_json::json!({
                "address": addresses,
                "topics": [event_signature],
            })),
        }
    }

    fn params(&self) -> Vec<serde_json::Value> {
        let mut params = vec![serde_json::json!(self.name)];
        if let Some(filter) = &self.filter {
            params.push(filter.clone());
        }
        params
    }
}

impl CoreBlockchainRpcClient {
    #[must_use]
    pub fn new(chain: Chain, wss_rpc_url: String, proxy_url: Option<String>) -> Self {
        Self {
            chain,
            wss_rpc_url,
            request_id: 1,
            wss_client: None,
            pending_subscription_request: HashMap::new(),
            dead_subscription_requests: HashSet::new(),
            subscription_event_types: HashMap::new(),
            wss_consumer_rx: None,
            subscriptions: HashMap::new(),
            transport_backend: TransportBackend::default(),
            proxy_url: proxy_url.map(SecretString::from),
            socket_control: None,
        }
    }

    /// Sets the transport backend for the next [`Self::connect`].
    #[must_use]
    pub fn with_transport_backend(mut self, backend: TransportBackend) -> Self {
        self.transport_backend = backend;
        self
    }

    /// Updates the transport backend in place.
    pub fn set_transport_backend(&mut self, backend: TransportBackend) {
        self.transport_backend = backend;
    }

    /// Configures socket state reporting and reconnect control.
    pub fn set_socket_control(&mut self, control: SocketControl) {
        self.socket_control = Some(control);
    }

    /// Establishes a WebSocket connection to the blockchain node and sets up the message channel.
    ///
    /// Configures automatic reconnection with exponential backoff and subscription re-establishment.
    /// Reconnection is handled via the `RECONNECTED` message in the message stream.
    ///
    /// # Errors
    ///
    /// Returns an error if the WebSocket connection fails.
    pub async fn connect(&mut self) -> anyhow::Result<()> {
        let (handler, rx) = channel_epoch_message_handler();

        // Most blockchain RPC nodes require a heartbeat to keep the connection alive
        let heartbeat_interval = 30;
        let headers = create_standard_nautilus_headers();

        let config = WebSocketConfig {
            url: self.wss_rpc_url.clone(),
            headers,
            heartbeat_interval_secs: Some(heartbeat_interval),
            heartbeat_payload: None,
            connect_timeout_ms: Some(RPC_CONNECT_TIMEOUT_MS),
            reconnect_delay_initial_ms: Some(1_000),
            reconnect_delay_max_ms: Some(30_000),
            reconnect_backoff_factor: Some(2.0),
            reconnect_jitter_ms: Some(1_000),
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

        let client = WebSocketClient::epoch_builder()
            .config(config)
            .epoch_handler(handler)
            .maybe_state_sink(self.socket_control.as_ref().map(SocketControl::sink))
            .connect()
            .await?;
        let reconnect_handle = client.reconnect_handle();
        if let Some(control) = &self.socket_control {
            control.register(move || reconnect_handle.request_reconnect());
        }

        self.wss_client = Some(Arc::new(client));
        self.wss_consumer_rx = Some(rx);

        Ok(())
    }

    /// Registers a subscription for the specified event type.
    async fn subscribe_events(
        &mut self,
        event_type: RpcEventType,
        subscription: RpcSubscription,
    ) -> Result<(), BlockchainRpcClientError> {
        if self.subscriptions.contains_key(&event_type) {
            return Ok(());
        }

        self.subscriptions.insert(event_type, subscription.clone());
        if let Err(e) = self
            .send_subscription_request(event_type, &subscription)
            .await
        {
            self.subscriptions.remove(&event_type);
            return Err(e);
        }

        Ok(())
    }

    async fn replace_subscription(
        &mut self,
        event_type: RpcEventType,
        subscription: RpcSubscription,
    ) -> Result<(), BlockchainRpcClientError> {
        if self.subscriptions.get(&event_type) == Some(&subscription) {
            return Ok(());
        }

        self.unsubscribe_event_type(event_type).await?;
        self.subscribe_events(event_type, subscription).await
    }

    async fn send_subscription_request(
        &mut self,
        event_type: RpcEventType,
        subscription: &RpcSubscription,
    ) -> Result<(), BlockchainRpcClientError> {
        let Some(client) = &self.wss_client else {
            return Err(BlockchainRpcClientError::ClientError(String::from(
                "Client not connected",
            )));
        };

        log::debug!(
            "Subscribing to '{}' on chain '{}'",
            subscription.name,
            self.chain.name
        );
        let request_id = self.request_id;
        self.request_id += 1;
        let message = serde_json::json!({
            "method": "eth_subscribe",
            "id": request_id,
            "jsonrpc": "2.0",
            "params": subscription.params()
        });

        // Yield before recording so cancelling recovery here leaves the request eligible to retry
        tokio::task::yield_now().await;

        let mut retry = true;

        let result = loop {
            let connection_epoch = match Self::wait_for_subscription_epoch(client).await {
                Ok(epoch) => epoch,
                Err(e) => break Err(e),
            };

            self.pending_subscription_request
                .insert(request_id, (event_type, connection_epoch));
            // With no rate-limit keys, only a connection change can suspend before enqueue.
            // A cooperative yield could otherwise strand pending state on the active epoch.
            let result = tokio::task::unconstrained(client.send_text_on_connection(
                message.to_string(),
                None,
                connection_epoch,
            ))
            .await;

            if !retry || !matches!(result, Err(SendError::ConnectionChanged)) {
                break result;
            }

            // The writer did not queue a frame on the replacement connection
            self.pending_subscription_request.remove(&request_id);
            retry = false;
        };

        result.map_err(|e| {
            self.pending_subscription_request.remove(&request_id);
            BlockchainRpcClientError::ClientError(format!(
                "Sending RPC subscription for {event_type:?} failed: {e}"
            ))
        })
    }

    async fn wait_for_subscription_epoch(client: &WebSocketClient) -> Result<u64, SendError> {
        time::timeout(Duration::from_millis(RPC_CONNECT_TIMEOUT_MS), async {
            loop {
                // Sample the epoch first so a concurrent reconnect cannot bind pending state
                // to a writer whose connection has not become active.
                let epoch = client.connection_epoch();
                let mode = client.connection_mode();
                if mode.is_active() {
                    return Ok(epoch);
                }

                if mode.is_terminal() {
                    return Err(SendError::Closed);
                }

                time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| SendError::Timeout)?
    }

    fn reset_subscriptions_after_reconnect(&mut self, connection_epoch: u64) {
        // The replacement reader can deliver a confirmation before the reconnect marker
        self.subscription_event_types
            .retain(|_, (_, epoch)| *epoch == connection_epoch);
        self.dead_subscription_requests.extend(
            self.pending_subscription_request
                .extract_if(|_, (_, epoch)| *epoch != connection_epoch)
                .map(|(request_id, _)| request_id),
        );
    }

    /// Sends every desired subscription lacking a live id or fresh request.
    ///
    /// Runs after reconnect recovery and at the start of every receive so a
    /// cancelled restore still converges on the next call.
    async fn ensure_subscribed(&mut self) {
        let (is_active, connection_epoch) = match &self.wss_client {
            Some(client) => (client.is_active(), client.connection_epoch()),
            None => return,
        };

        if !is_active {
            return;
        }

        let missing = self.missing_subscriptions(connection_epoch);
        if !missing.is_empty() {
            log::info!(
                "Re-establishing {} subscription(s) for chain '{}'",
                missing.len(),
                self.chain.name
            );
        }

        for (event_type, subscription) in missing {
            let active = self
                .wss_client
                .as_ref()
                .is_some_and(|client| client.is_active());

            if !active {
                break;
            }

            if let Err(e) = self
                .send_subscription_request(event_type, &subscription)
                .await
            {
                log::warn!("RPC subscription recovery failed: {e}");
            }
        }
    }

    /// Desired subscriptions with neither a live id nor a fresh request on this connection.
    fn missing_subscriptions(&self, connection_epoch: u64) -> Vec<(RpcEventType, RpcSubscription)> {
        self.subscriptions
            .iter()
            .filter(|(event_type, _)| {
                let live = self
                    .subscription_event_types
                    .values()
                    .any(|(live_type, epoch)| {
                        live_type == *event_type && *epoch == connection_epoch
                    });

                let fresh = self.pending_subscription_request.values().any(
                    |(pending_type, pending_epoch)| {
                        pending_type == *event_type && *pending_epoch == connection_epoch
                    },
                );

                !live && !fresh
            })
            .map(|(event_type, subscription)| (*event_type, subscription.clone()))
            .collect()
    }

    /// Terminates a subscription with the blockchain node using the provided subscription ID.
    async fn unsubscribe_events(
        &mut self,
        subscription_id: String,
        connection_epoch: u64,
    ) -> Result<(), BlockchainRpcClientError> {
        if let Some(client) = &self.wss_client {
            if client.connection_epoch() != connection_epoch {
                return Ok(());
            }

            log::debug!(
                "Unsubscribing from '{}' on chain {}",
                subscription_id,
                self.chain.name
            );
            let msg = serde_json::json!({
                "method": "eth_unsubscribe",
                "id": self.request_id,
                "jsonrpc": "2.0",
                "params": [subscription_id]
            });
            self.request_id += 1;

            // Yield first so pre-queue suspension cannot drop this untracked send
            tokio::task::yield_now().await;

            if let Err(e) = client
                .send_text_on_connection(msg.to_string(), None, connection_epoch)
                .await
            {
                log::error!("Error sending unsubscribe message: {e:?}");
            }
            Ok(())
        } else {
            Err(BlockchainRpcClientError::ClientError(String::from(
                "Client not connected",
            )))
        }
    }

    async fn unsubscribe_event_type(
        &mut self,
        event_type: RpcEventType,
    ) -> Result<(), BlockchainRpcClientError> {
        let subscription_ids_to_remove: Vec<_> = self
            .subscription_event_types
            .iter()
            .filter(|(_, (active_event_type, _))| *active_event_type == event_type)
            .map(|(id, (_, epoch))| (id.clone(), *epoch))
            .collect();

        for (id, epoch) in subscription_ids_to_remove {
            self.unsubscribe_events(id.clone(), epoch).await?;
            self.subscription_event_types.remove(&id);
        }

        // Forget only current-connection requests outright: older ones died with
        // their connection, so record them instead of cleaning up the new session.
        let current_epoch = self
            .wss_client
            .as_ref()
            .map(|client| client.connection_epoch());
        let dead_requests = &mut self.dead_subscription_requests;
        self.pending_subscription_request.retain(
            |request_id, (pending_event_type, pending_epoch)| {
                if *pending_event_type != event_type {
                    return true;
                }

                if current_epoch.is_some_and(|current| *pending_epoch != current) {
                    dead_requests.insert(*request_id);
                }

                false
            },
        );

        self.subscriptions.remove(&event_type);

        Ok(())
    }

    /// Routes a subscribe confirmation to its pending request, replacement, or cleanup.
    ///
    /// Confirmations for reconnect-pruned requests are ignored because their server
    /// subscription died with the old connection, and a result colliding with a live
    /// id is never unsubscribed; anything else unknown is unsubscribed so the node
    /// holds no orphan subscription.
    async fn handle_subscription_confirmation(
        &mut self,
        json: &serde_json::Value,
        epoch: u64,
    ) -> Result<Option<RpcEventType>, BlockchainRpcClientError> {
        let subscription_request_id = json
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                BlockchainRpcClientError::InternalRpcClientError(
                    "Missing subscription request id".to_string(),
                )
            })?;

        let result = json
            .get("result")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                BlockchainRpcClientError::InternalRpcClientError(
                    "Missing subscription id".to_string(),
                )
            })?;

        let event_type = match self
            .pending_subscription_request
            .entry(subscription_request_id)
        {
            Entry::Occupied(entry) if entry.get().1 == epoch => entry.remove().0,
            Entry::Occupied(_) => return Ok(None),
            Entry::Vacant(_) => {
                // Requests pruned by reconnect died with their connection,
                // their server subscription is already gone
                if self
                    .dead_subscription_requests
                    .remove(&subscription_request_id)
                {
                    log::debug!(
                        "Ignoring confirmation for request '{subscription_request_id}' pruned by reconnect on chain '{}'",
                        self.chain.name
                    );
                    return Ok(None);
                }

                // Never unsubscribe an id that is live: under
                // connection-local id reuse the stale result can collide
                // with the replacement subscription.
                if self
                    .subscription_event_types
                    .get(result)
                    .is_some_and(|(_, live_epoch)| *live_epoch == epoch)
                {
                    log::debug!(
                        "Skipping unsubscribe for stale confirmation colliding with live id '{result}' on chain '{}'",
                        self.chain.name
                    );
                    return Ok(None);
                }

                log::debug!(
                    "Unsubscribing from stale subscription confirmation '{result}' on chain '{}'",
                    self.chain.name
                );
                self.unsubscribe_events(result.to_string(), epoch).await?;
                return Ok(None);
            }
        };

        if self.subscriptions.contains_key(&event_type) {
            if self
                .subscription_event_types
                .get(result)
                .is_some_and(|(_, live_epoch)| *live_epoch > epoch)
            {
                return Ok(None);
            }

            self.subscription_event_types
                .insert(result.to_string(), (event_type, epoch));
            Ok(Some(event_type))
        } else {
            self.unsubscribe_events(result.to_string(), epoch).await?;
            Ok(None)
        }
    }

    fn handle_subscription_rejection(
        &mut self,
        request_id: u64,
        error: &serde_json::Value,
        epoch: u64,
        current: bool,
    ) -> Option<RpcStreamUpdate> {
        let Entry::Occupied(entry) = self.pending_subscription_request.entry(request_id) else {
            return None;
        };

        if entry.get().1 != epoch {
            return None;
        }

        let (event_type, _) = entry.remove();

        if !current {
            return None;
        }

        self.subscriptions.remove(&event_type);

        let message = if let Some(code) = error.get("code").and_then(serde_json::Value::as_i64) {
            format!(
                "RPC subscription for {event_type:?} rejected with code {code} (request {request_id})"
            )
        } else {
            format!("RPC subscription for {event_type:?} rejected (request {request_id})")
        };

        Some(RpcStreamUpdate::subscription_failed(
            event_type,
            BlockchainRpcClientError::ClientError(message),
        ))
    }

    /// Waits for and returns the next available message from the WebSocket channel.
    pub async fn wait_on_rpc_channel(&mut self) -> Option<Message> {
        self.wait_on_rpc_frame().await.map(|(_, message)| message)
    }

    /// Returns the next blockchain data message from the RPC WebSocket.
    ///
    /// Processes subscription confirmations and restores subscriptions after reconnecting.
    ///
    /// # Errors
    ///
    /// Returns an error if the node rejects a subscription, the channel closes, or a message cannot
    /// be parsed or processed. Call the matching subscribe method again to retry a rejected
    /// subscription.
    pub async fn next_rpc_message(
        &mut self,
    ) -> Result<BlockchainMessage, BlockchainRpcClientError> {
        loop {
            match self.next_rpc_update().await? {
                RpcStreamUpdate::Message(message) => return Ok(message),
                RpcStreamUpdate::BlockSubscriptionFailed(e)
                | RpcStreamUpdate::PoolSubscriptionFailed(e) => return Err(e),
                RpcStreamUpdate::Reconnected {
                    block_confirmed: _block_confirmed,
                } => {}
                RpcStreamUpdate::BlockSubscriptionConfirmed => {}
            }
        }
    }

    pub(crate) async fn next_rpc_update(
        &mut self,
    ) -> Result<RpcStreamUpdate, BlockchainRpcClientError> {
        // Repair any restore a cancelled call left behind
        self.ensure_subscribed().await;

        while let Some((epoch, msg)) = self.wait_on_rpc_frame().await {
            let text = match msg {
                Message::Text(text) => text,
                Message::Pong(_) => continue,
                _ => {
                    return Err(BlockchainRpcClientError::UnsupportedRpcResponseType(
                        msg.to_string(),
                    ));
                }
            };

            if text == RECONNECTED {
                if !self.is_current_epoch(epoch) {
                    continue;
                }

                log::info!("Detected reconnection for chain '{}'", self.chain.name);
                self.reset_subscriptions_after_reconnect(epoch);
                let block_confirmed = self
                    .subscription_event_types
                    .values()
                    .any(|(event_type, _)| *event_type == RpcEventType::NewBlock);
                return Ok(RpcStreamUpdate::Reconnected { block_confirmed });
            }

            let json = serde_json::from_str::<serde_json::Value>(&text)
                .map_err(|e| BlockchainRpcClientError::MessageParsingError(e.to_string()))?;

            if is_subscription_event(&json) {
                return self
                    .parse_subscription_event(json, epoch)
                    .map(RpcStreamUpdate::Message);
            }

            if let Some(update) = self.handle_subscription_response(json, epoch).await? {
                return Ok(update);
            }
        }

        Err(BlockchainRpcClientError::NoMessageReceived)
    }

    async fn wait_on_rpc_frame(&mut self) -> Option<(u64, Message)> {
        self.wss_consumer_rx.as_mut()?.recv().await
    }

    async fn handle_subscription_response(
        &mut self,
        json: serde_json::Value,
        epoch: u64,
    ) -> Result<Option<RpcStreamUpdate>, BlockchainRpcClientError> {
        let current = self.is_current_epoch(epoch);

        if let Some(error) = json.get("error")
            && let Some(request_id) = json.get("id").and_then(serde_json::Value::as_u64)
        {
            if self.dead_subscription_requests.remove(&request_id)
                || self.pending_subscription_request.contains_key(&request_id)
            {
                return Ok(self.handle_subscription_rejection(request_id, error, epoch, current));
            }
        } else if is_unsubscribe_confirmation_response(&json) {
            log::debug!(
                "Received unsubscribe confirmation on chain '{}'",
                self.chain.name
            );
            return Ok(None);
        } else if is_subscription_confirmation_response(&json) {
            let event_type = self.handle_subscription_confirmation(&json, epoch).await?;
            return Ok((current && event_type == Some(RpcEventType::NewBlock))
                .then_some(RpcStreamUpdate::BlockSubscriptionConfirmed));
        }

        if !current {
            return Ok(None);
        }

        Err(BlockchainRpcClientError::UnsupportedRpcResponseType(
            json.to_string(),
        ))
    }

    fn is_current_epoch(&self, epoch: u64) -> bool {
        self.wss_client
            .as_ref()
            .is_none_or(|client| client.connection_epoch() == epoch)
    }

    fn parse_subscription_event(
        &self,
        json: serde_json::Value,
        epoch: u64,
    ) -> Result<BlockchainMessage, BlockchainRpcClientError> {
        let subscription_id = extract_rpc_subscription_id(&json).ok_or_else(|| {
            BlockchainRpcClientError::InternalRpcClientError(
                "Error parsing subscription id from valid rpc response".to_string(),
            )
        })?;

        let event_type = self
            .subscription_event_types
            .get(subscription_id)
            .filter(|(_, live_epoch)| *live_epoch == epoch)
            .map(|(event_type, _)| *event_type)
            .ok_or_else(|| {
                BlockchainRpcClientError::InternalRpcClientError(format!(
                    "Event type not found for defined subscription id {subscription_id}"
                ))
            })?;

        if event_type == RpcEventType::NewBlock {
            let response =
                serde_json::from_value::<RpcNodeWssResponse<Block>>(json).map_err(|e| {
                    BlockchainRpcClientError::MessageParsingError(format!(
                        "Error parsing rpc response to block with error {e}"
                    ))
                })?;

            let mut block = response.params.result;
            block.set_chain(self.chain.name);
            return Ok(BlockchainMessage::Block(block));
        }

        let log = Self::parse_rpc_log_response(json)?;
        self.blockchain_message_from_pool_log(event_type, &log)
    }

    fn parse_rpc_log_response(json: serde_json::Value) -> Result<RpcLog, BlockchainRpcClientError> {
        serde_json::from_value::<RpcNodeWssResponse<RpcLog>>(json)
            .map(|response| response.params.result)
            .map_err(|e| {
                BlockchainRpcClientError::MessageParsingError(format!(
                    "Error parsing rpc response to log with error {e}"
                ))
            })
    }

    #[cfg(feature = "hypersync")]
    fn blockchain_message_from_pool_log(
        &self,
        event_type: RpcEventType,
        log: &RpcLog,
    ) -> Result<BlockchainMessage, BlockchainRpcClientError> {
        if log.removed {
            return Self::blockchain_message_from_removed_pool_log(log)
                .map_err(|e| BlockchainRpcClientError::MessageParsingError(e.to_string()));
        }

        let dex = Self::pool_event_dex(event_type)?;
        let dex_extended = get_dex_extended(self.chain.name, &dex).ok_or_else(|| {
            BlockchainRpcClientError::InternalRpcClientError(format!(
                "DEX {dex} is not registered for chain {}",
                self.chain.name
            ))
        })?;

        match event_type {
            RpcEventType::PoolSwap(_) => dex_extended
                .parse_swap_event_rpc(log)
                .map(BlockchainMessage::SwapEvent),
            RpcEventType::PoolMint(_) => dex_extended
                .parse_mint_event_rpc(log)
                .map(BlockchainMessage::MintEvent),
            RpcEventType::PoolBurn(_) => dex_extended
                .parse_burn_event_rpc(log)
                .map(BlockchainMessage::BurnEvent),
            RpcEventType::PoolCollect(_) => dex_extended
                .parse_collect_event_rpc(log)
                .map(BlockchainMessage::CollectEvent),
            RpcEventType::PoolFlash(_) => dex_extended
                .parse_flash_event_rpc(log)
                .map(BlockchainMessage::FlashEvent),
            RpcEventType::PoolFeeProtocolUpdate(_) => dex_extended
                .parse_fee_protocol_update_event_rpc(log)
                .map(BlockchainMessage::FeeProtocolUpdateEvent),
            RpcEventType::PoolFeeProtocolCollect(_) => dex_extended
                .parse_fee_protocol_collect_event_rpc(log)
                .map(BlockchainMessage::FeeProtocolCollectEvent),
            RpcEventType::NewBlock => Err(anyhow::anyhow!(
                "NewBlock event type cannot parse pool logs"
            )),
        }
        .map_err(|e| BlockchainRpcClientError::MessageParsingError(e.to_string()))
    }

    #[cfg(not(feature = "hypersync"))]
    fn blockchain_message_from_pool_log(
        &self,
        event_type: RpcEventType,
        log: &RpcLog,
    ) -> Result<BlockchainMessage, BlockchainRpcClientError> {
        if log.removed {
            return Self::blockchain_message_from_removed_pool_log(log)
                .map_err(|e| BlockchainRpcClientError::MessageParsingError(e.to_string()));
        }

        Err(BlockchainRpcClientError::UnsupportedRpcResponseType(
            format!("RPC pool log parsing for {event_type:?} requires the hypersync feature"),
        ))
    }

    fn blockchain_message_from_removed_pool_log(log: &RpcLog) -> anyhow::Result<BlockchainMessage> {
        let pool_identifier = PoolIdentifier::from_address(extract_address(log)?);
        let transaction_hash = extract_transaction_hash(log)?;
        let _transaction_hash_bytes =
            hex::decode_array::<32>(transaction_hash.trim_start_matches("0x").as_bytes())?;
        let log_index = extract_log_index(log)?;

        Ok(BlockchainMessage::PoolLogRemoved {
            pool_identifier,
            transaction_hash,
            log_index,
        })
    }

    #[cfg(feature = "hypersync")]
    fn pool_event_dex(event_type: RpcEventType) -> Result<DexType, BlockchainRpcClientError> {
        match event_type {
            RpcEventType::PoolSwap(dex)
            | RpcEventType::PoolMint(dex)
            | RpcEventType::PoolBurn(dex)
            | RpcEventType::PoolCollect(dex)
            | RpcEventType::PoolFlash(dex)
            | RpcEventType::PoolFeeProtocolUpdate(dex)
            | RpcEventType::PoolFeeProtocolCollect(dex) => Ok(dex),
            RpcEventType::NewBlock => Err(BlockchainRpcClientError::InternalRpcClientError(
                "NewBlock event type has no DEX".to_string(),
            )),
        }
    }

    /// Requests real-time block updates from the blockchain node.
    ///
    /// Call [`Self::next_rpc_message`] to process the node's response.
    ///
    /// # Errors
    ///
    /// Returns an error if the client cannot send the request.
    pub async fn subscribe_blocks(&mut self) -> Result<(), BlockchainRpcClientError> {
        self.subscribe_events(RpcEventType::NewBlock, RpcSubscription::new("newHeads"))
            .await
    }

    /// Updates the pool-log subscription for one event type with the given addresses.
    ///
    /// An unchanged filter keeps its existing subscription. Pass an empty address list to
    /// cancel the subscription for that event type. Call [`Self::next_rpc_message`] to process
    /// the node's response.
    ///
    /// # Errors
    ///
    /// Returns an error if the event type is `NewBlock` or the client cannot send the request.
    pub async fn subscribe_pool_events(
        &mut self,
        event_type: RpcEventType,
        addresses: &[Address],
        event_signature: String,
    ) -> Result<(), BlockchainRpcClientError> {
        if matches!(event_type, RpcEventType::NewBlock) {
            return Err(BlockchainRpcClientError::InvalidParameters(
                "NewBlock is not a pool event subscription".to_string(),
            ));
        }

        if addresses.is_empty() {
            return self.unsubscribe_event_type(event_type).await;
        }

        self.replace_subscription(
            event_type,
            RpcSubscription::pool_logs(addresses, &event_signature),
        )
        .await
    }

    /// Cancels the subscription to real-time block updates.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscription request fails or if the client is not connected.
    pub async fn unsubscribe_blocks(&mut self) -> Result<(), BlockchainRpcClientError> {
        self.unsubscribe_event_type(RpcEventType::NewBlock).await
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::address;
    use nautilus_model::defi::{Blockchain, Chain, DexType};
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn debug_redacts_websocket_rpc_url() {
        const USERINFO_SECRET: &str = "core-wss-userinfo-secret";
        const PATH_SECRET: &str = "core-wss-path-secret";
        const QUERY_SECRET: &str = "core-wss-query-secret";
        let wss_rpc_url = format!(
            "wss://rpc-user:{USERINFO_SECRET}@rpc.example.com/{PATH_SECRET}?api_key={QUERY_SECRET}"
        );
        let client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
            wss_rpc_url.clone(),
            None,
        );

        let debug = format!("{client:?}");

        assert!(debug.contains("wss_rpc_url: \"<redacted>\""));
        assert!(!debug.contains(USERINFO_SECRET));
        assert!(!debug.contains(PATH_SECRET));
        assert!(!debug.contains(QUERY_SECRET));
        assert!(!debug.contains(&wss_rpc_url));
    }

    #[rstest]
    fn pool_logs_subscription_params_use_logs_filter_with_sorted_addresses() {
        let event_signature =
            "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67".to_string();
        let subscription = RpcSubscription::pool_logs(
            &[
                address!("2222222222222222222222222222222222222222"),
                address!("1111111111111111111111111111111111111111"),
            ],
            &event_signature,
        );

        let params = subscription.params();
        let filter = &params[1];

        assert_eq!(params[0], serde_json::json!("logs"));
        assert_eq!(
            filter["address"],
            serde_json::json!([
                "0x1111111111111111111111111111111111111111",
                "0x2222222222222222222222222222222222222222",
            ])
        );
        assert_eq!(filter["topics"], serde_json::json!([event_signature]));
    }

    #[cfg(feature = "hypersync")]
    #[rstest]
    fn pool_event_dex_rejects_block_event_type() {
        assert!(CoreBlockchainRpcClient::pool_event_dex(RpcEventType::NewBlock).is_err());
        assert_eq!(
            CoreBlockchainRpcClient::pool_event_dex(RpcEventType::PoolSwap(DexType::UniswapV3))
                .unwrap(),
            DexType::UniswapV3
        );
    }

    #[rstest]
    fn removed_pool_log_returns_removal_message() {
        let client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );
        let log = removed_pool_log();

        let message = client
            .blockchain_message_from_pool_log(RpcEventType::PoolSwap(DexType::UniswapV3), &log)
            .expect("removed logs should not fail conversion");

        let BlockchainMessage::PoolLogRemoved {
            pool_identifier,
            transaction_hash,
            log_index,
        } = message
        else {
            panic!("expected pool log removal message");
        };

        assert_eq!(
            pool_identifier,
            PoolIdentifier::from_address(address!("1111111111111111111111111111111111111111"))
        );
        assert_eq!(
            transaction_hash,
            "0x24058dde7caf5b8b70041de8b27731f20f927365f210247c3e720e947b9098e7"
        );
        assert_eq!(log_index, 42);
    }

    #[rstest]
    #[case("address", "Invalid contract address length: expected 20 bytes, was 0")]
    #[case("missing_transaction_hash", "Missing transaction hash")]
    #[case("malformed_transaction_hash", "invalid hex character: 0x7a")]
    #[case("empty_transaction_hash", "expected 64 hex characters, was 0")]
    #[case("short_transaction_hash", "expected 64 hex characters, was 62")]
    #[case("log_index", "Missing log index")]
    #[case(
        "malformed_log_index",
        "Invalid hex u32: invalid digit found in string"
    )]
    fn removed_pool_log_rejects_invalid_identity(
        #[case] invalid_field: &str,
        #[case] expected_message: &str,
    ) {
        let client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );
        let mut log = removed_pool_log();
        match invalid_field {
            "address" => log.address = "0x".to_string(),
            "missing_transaction_hash" => log.transaction_hash = None,
            "malformed_transaction_hash" => log.transaction_hash = Some("z".repeat(64)),
            "empty_transaction_hash" => log.transaction_hash = Some(String::new()),
            "short_transaction_hash" => {
                log.transaction_hash = Some(format!("0x{}", "a".repeat(62)));
            }
            "log_index" => log.log_index = None,
            "malformed_log_index" => log.log_index = Some("0xzz".to_string()),
            _ => unreachable!(),
        }

        let error = client
            .blockchain_message_from_pool_log(RpcEventType::PoolSwap(DexType::UniswapV3), &log)
            .expect_err("invalid removal identity should fail conversion");

        let BlockchainRpcClientError::MessageParsingError(message) = error else {
            panic!("expected message parsing error");
        };

        assert_eq!(message, expected_message);
    }

    fn removed_pool_log() -> RpcLog {
        RpcLog {
            removed: true,
            log_index: Some("0x2a".to_string()),
            transaction_index: Some("0x0".to_string()),
            transaction_hash: Some(
                "0x24058dde7caf5b8b70041de8b27731f20f927365f210247c3e720e947b9098e7".to_string(),
            ),
            block_hash: Some("0x1".to_string()),
            block_number: Some("0x1".to_string()),
            address: "0x1111111111111111111111111111111111111111".to_string(),
            data: "0x".to_string(),
            topics: vec![],
        }
    }

    #[tokio::test]
    async fn next_rpc_message_returns_removed_pool_log() {
        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );
        client.subscription_event_types.insert(
            "0xpool".to_string(),
            (RpcEventType::PoolSwap(DexType::UniswapV3), 0),
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.wss_consumer_rx = Some(rx);
        tx.send((0, Message::Text(
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "eth_subscription",
                "params": {
                    "subscription": "0xpool",
                    "result": {
                        "removed": true,
                        "logIndex": "0x2a",
                        "transactionIndex": "0x0",
                        "transactionHash": "0x24058dde7caf5b8b70041de8b27731f20f927365f210247c3e720e947b9098e7",
                        "blockHash": "0x1",
                        "blockNumber": "0x1",
                        "address": "0x1111111111111111111111111111111111111111",
                        "data": "0x",
                        "topics": []
                    }
                }
            })
            .to_string()
            .into(),
        )))
        .expect("removed pool log should enqueue");
        drop(tx);

        let message = client
            .next_rpc_message()
            .await
            .expect("removed pool log should parse");

        let BlockchainMessage::PoolLogRemoved {
            pool_identifier,
            transaction_hash,
            log_index,
        } = message
        else {
            panic!("expected pool log removal message");
        };

        assert_eq!(
            pool_identifier,
            PoolIdentifier::from_address(address!("1111111111111111111111111111111111111111"))
        );
        assert_eq!(
            transaction_hash,
            "0x24058dde7caf5b8b70041de8b27731f20f927365f210247c3e720e947b9098e7"
        );
        assert_eq!(log_index, 42);
    }

    #[tokio::test]
    async fn next_rpc_message_skips_unsubscribe_confirmation() {
        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.wss_consumer_rx = Some(rx);
        tx.send((
            0,
            Message::Text(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": true})
                    .to_string()
                    .into(),
            ),
        ))
        .expect("unsubscribe ack should enqueue");
        drop(tx);

        let error = client
            .next_rpc_message()
            .await
            .expect_err("unsubscribe ack should be skipped");

        assert!(matches!(error, BlockchainRpcClientError::NoMessageReceived));
    }

    #[tokio::test]
    async fn unchanged_pool_filter_preserves_pending_subscription() {
        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1).unwrap().clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );

        let event_type = RpcEventType::PoolSwap(DexType::UniswapV3);
        let first = address!("1111111111111111111111111111111111111111");
        let second = address!("2222222222222222222222222222222222222222");
        let signature = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
        let subscription = RpcSubscription::pool_logs(&[first, second], signature);
        client
            .subscriptions
            .insert(event_type, subscription.clone());
        client
            .pending_subscription_request
            .insert(9, (event_type, 4));

        client
            .subscribe_pool_events(event_type, &[second, first, second], signature.to_string())
            .await
            .unwrap();

        assert_eq!(
            client.subscriptions,
            HashMap::from([(event_type, subscription)])
        );
        assert_eq!(
            client.pending_subscription_request,
            HashMap::from([(9, (event_type, 4))])
        );
    }

    #[cfg(not(any(madsim, feature = "turmoil")))]
    #[tokio::test]
    async fn exhausted_budget_does_not_leave_an_unwritten_pending_subscription() {
        use std::pin::pin;

        use futures_util::{StreamExt, poll};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1).unwrap().clone(),
            format!("ws://{}", listener.local_addr().unwrap()),
            None,
        );

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });

        client.connect().await.unwrap();
        let mut socket = server.await.unwrap();
        client
            .subscriptions
            .insert(RpcEventType::NewBlock, RpcSubscription::new("newHeads"));

        let client = tokio::spawn(async move {
            {
                let mut restore = pin!(client.ensure_subscribed());
                assert!(poll!(&mut restore).is_pending());

                while tokio::task::coop::has_budget_remaining() {
                    tokio::task::consume_budget().await;
                }

                assert!(poll!(&mut restore).is_pending());
            }

            client
        })
        .await
        .unwrap();

        let request = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("pending restore did not enqueue a frame")
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        let request: serde_json::Value = serde_json::from_str(&request).unwrap();
        assert_eq!(
            request,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "eth_subscribe", "params": ["newHeads"],
            })
        );
        assert_eq!(
            client.pending_subscription_request,
            HashMap::from([(1, (RpcEventType::NewBlock, 0))]),
        );
    }

    #[cfg(not(any(madsim, feature = "turmoil")))]
    #[tokio::test]
    async fn subscribe_blocks_send_failure_clears_request_and_desired_subscription() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1).unwrap().clone(),
            format!("ws://{}", listener.local_addr().unwrap()),
            None,
        );

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });

        client.connect().await.unwrap();
        let _socket = server.await.unwrap();
        client.wss_client.as_ref().unwrap().disconnect().await;

        let error = client.subscribe_blocks().await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Client error: Sending RPC subscription for NewBlock failed: send failed: client closed or disconnecting",
        );
        assert!(client.pending_subscription_request.is_empty());
        assert!(client.subscriptions.is_empty());
        assert!(client.subscription_event_types.is_empty());
    }

    #[cfg(not(any(madsim, feature = "turmoil")))]
    #[tokio::test]
    async fn subscription_recovery_keeps_desired_state_when_send_fails() {
        use std::pin::pin;

        use futures_util::poll;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1).unwrap().clone(),
            format!("ws://{}", listener.local_addr().unwrap()),
            None,
        );

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });

        client.connect().await.unwrap();
        let _socket = server.await.unwrap();
        let ws = Arc::clone(client.wss_client.as_ref().unwrap());
        client
            .subscriptions
            .insert(RpcEventType::NewBlock, RpcSubscription::new("newHeads"));

        {
            let mut restore = pin!(client.ensure_subscribed());
            assert!(poll!(&mut restore).is_pending());
            assert!(poll!(&mut restore).is_pending());
            ws.disconnect().await;
            restore.await;
        }

        assert_eq!(
            client.subscriptions.keys().copied().collect::<Vec<_>>(),
            [RpcEventType::NewBlock],
        );
        assert!(client.pending_subscription_request.is_empty());
        assert!(client.subscription_event_types.is_empty());
    }

    #[cfg(feature = "turmoil")]
    #[rstest]
    #[case::completed(false)]
    #[case::cancelled(true)]
    fn subscribe_blocks_retries_after_writer_rejects_old_connection(#[case] cancel: bool) {
        use std::pin::pin;

        use futures_util::{SinkExt, StreamExt, poll};
        use tokio_tungstenite::accept_async;
        use turmoil::{Builder, net::TcpListener};

        let dialed = Arc::new(tokio::sync::Notify::new());
        let handshake = Arc::new(tokio::sync::Notify::new());
        let mut sim = Builder::new().build();
        let server_dialed = Arc::clone(&dialed);
        let server_handshake = Arc::clone(&handshake);
        sim.host("rpc-node", move || {
            let dialed = Arc::clone(&server_dialed);
            let handshake = Arc::clone(&server_handshake);

            async move {
                let listener = TcpListener::bind("0.0.0.0:8545").await?;
                let (stream, _) = listener.accept().await?;
                let old_socket = tokio::spawn(async move {
                    let mut socket = accept_async(stream).await.unwrap();
                    assert!(!matches!(socket.next().await, Some(Ok(Message::Text(_)))));
                });

                let (stream, _) = listener.accept().await?;
                dialed.notify_one();
                handshake.notified().await;
                let mut socket = accept_async(stream).await?;
                let request = socket.next().await.unwrap()?.into_text()?;
                let request: serde_json::Value = serde_json::from_str(&request)?;
                assert_eq!(request["method"], "eth_subscribe");
                assert_eq!(request["params"], serde_json::json!(["newHeads"]));
                old_socket.await?;
                let response = serde_json::json!({
                    "id": request["id"], "jsonrpc": "2.0", "result": "0x1",
                });
                socket
                    .send(Message::Text(response.to_string().into()))
                    .await?;
                std::future::pending::<()>().await;
                Ok(())
            }
        });

        sim.client("client", async move {
            let mut client = CoreBlockchainRpcClient::new(
                Chain::new(Blockchain::Ethereum, 1),
                "ws://rpc-node:8545".to_string(),
                None,
            );

            client.connect().await.unwrap();
            let socket = Arc::clone(client.wss_client.as_ref().unwrap());
            let initial_epoch = socket.connection_epoch();

            {
                let mut subscribe = pin!(client.subscribe_blocks());
                assert!(poll!(&mut subscribe).is_pending());
                assert!(poll!(&mut subscribe).is_pending());
                assert!(socket.request_reconnect());
                assert_eq!(socket.connection_epoch(), initial_epoch);

                tokio::select! {
                    biased;
                    result = &mut subscribe => panic!("submission finished before the handshake: {result:?}"),
                    ready = tokio::time::timeout(Duration::from_secs(5), dialed.notified()) => {
                        ready.expect("replacement socket was not dialed");
                    }
                }
                assert!(poll!(&mut subscribe).is_pending());

                if !cancel {
                    handshake.notify_one();
                    tokio::time::timeout(Duration::from_secs(5), subscribe)
                        .await
                        .expect("subscribe should finish after reconnect")?;
                }
            }

            if cancel {
                assert!(client.pending_subscription_request.is_empty());
                handshake.notify_one();
            }

            let first =
                tokio::time::timeout(Duration::from_secs(5), client.next_rpc_update())
                    .await
                    .expect("first update should arrive")?;
            let second = tokio::time::timeout(Duration::from_secs(5), client.next_rpc_update())
                .await
                .expect("second update should arrive")?;
            assert_eq!(socket.connection_epoch(), initial_epoch + 1);
            assert!(matches!(
                (first, second),
                (RpcStreamUpdate::Reconnected { block_confirmed: false }, RpcStreamUpdate::BlockSubscriptionConfirmed)
                    | (RpcStreamUpdate::BlockSubscriptionConfirmed, RpcStreamUpdate::Reconnected { block_confirmed: true })
            ));
            assert_eq!(
                client.subscription_event_types,
                HashMap::from([(
                    "0x1".to_string(),
                    (RpcEventType::NewBlock, initial_epoch + 1)
                )]),
            );
            Ok(())
        });

        sim.run().unwrap();
    }

    #[tokio::test]
    async fn late_reconnect_notification_keeps_current_subscription() {
        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1).unwrap().clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.wss_consumer_rx = Some(rx);
        let pool_event = RpcEventType::PoolSwap(DexType::UniswapV3);
        client
            .subscription_event_types
            .insert("old".to_string(), (pool_event, 0));
        client
            .pending_subscription_request
            .insert(1, (pool_event, 0));
        client
            .pending_subscription_request
            .insert(2, (RpcEventType::NewBlock, 1));
        client
            .pending_subscription_request
            .insert(3, (RpcEventType::PoolMint(DexType::UniswapV3), 0));
        client
            .subscriptions
            .insert(RpcEventType::NewBlock, RpcSubscription::new("newHeads"));
        client
            .subscriptions
            .insert(pool_event, RpcSubscription::new("logs"));
        let ack = serde_json::json!({"id": 2, "jsonrpc": "2.0", "result": "0x1"});
        let retired_ack = serde_json::json!({"id": 1, "jsonrpc": "2.0", "result": "0x1"});
        tx.send((1, Message::Text(ack.to_string().into()))).unwrap();
        tx.send((0, Message::Text(retired_ack.to_string().into())))
            .unwrap();
        tx.send((1, Message::Text(RECONNECTED.into()))).unwrap();

        let ack = client.next_rpc_update().await.unwrap();
        let reconnect = client.next_rpc_update().await.unwrap();

        assert!(matches!(ack, RpcStreamUpdate::BlockSubscriptionConfirmed));
        assert!(matches!(
            reconnect,
            RpcStreamUpdate::Reconnected {
                block_confirmed: true
            }
        ));
        assert_eq!(
            client.subscription_event_types,
            HashMap::from([("0x1".to_string(), (RpcEventType::NewBlock, 1))]),
        );
        assert!(client.pending_subscription_request.is_empty());
        assert_eq!(client.dead_subscription_requests, HashSet::from([3]));
        assert_eq!(
            client
                .missing_subscriptions(1)
                .iter()
                .map(|(event_type, _)| *event_type)
                .collect::<Vec<_>>(),
            [pool_event],
        );
    }

    #[tokio::test]
    async fn next_rpc_message_rejection_clears_only_the_matching_subscription() {
        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1).unwrap().clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );

        let pool_event = RpcEventType::PoolSwap(DexType::UniswapV3);
        client.subscriptions.insert(
            pool_event,
            RpcSubscription::pool_logs(
                &[address!("1111111111111111111111111111111111111111")],
                "0x01",
            ),
        );
        client
            .subscriptions
            .insert(RpcEventType::NewBlock, RpcSubscription::new("newHeads"));
        client
            .pending_subscription_request
            .insert(2, (pool_event, 0));
        client
            .pending_subscription_request
            .insert(3, (RpcEventType::NewBlock, 0));
        client.dead_subscription_requests.insert(1);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.wss_consumer_rx = Some(rx);

        for request_id in [1, 2] {
            let rejection = serde_json::json!({
                "jsonrpc": "2.0", "id": request_id,
                "error": {"code": -32602, "message": "Invalid params"},
            });
            tx.send((0, Message::Text(rejection.to_string().into())))
                .unwrap();
        }

        drop(tx);

        let error = client.next_rpc_message().await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Client error: RPC subscription for PoolSwap(UniswapV3) rejected with code -32602 (request 2)",
        );
        assert_eq!(
            client.pending_subscription_request,
            HashMap::from([(3, (RpcEventType::NewBlock, 0))]),
        );
        assert_eq!(
            client.subscriptions.keys().copied().collect::<Vec<_>>(),
            [RpcEventType::NewBlock]
        );
        assert!(client.dead_subscription_requests.is_empty());
        assert!(client.subscription_event_types.is_empty());
    }

    #[tokio::test]
    async fn next_rpc_message_sets_client_chain_on_new_block() {
        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(8453)
                .expect("Base chain should exist")
                .clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );
        client
            .subscription_event_types
            .insert("0xblocks".to_string(), (RpcEventType::NewBlock, 0));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.wss_consumer_rx = Some(rx);
        tx.send((
            0,
            Message::Text(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "eth_subscription",
                    "params": {
                        "subscription": "0xblocks",
                        "result": {
                            "hash": "0xabc",
                            "number": "0x10",
                            "parentHash": "0xdef",
                            "miner": "0x0000000000000000000000000000000000000001",
                            "gasLimit": "0x1c9c380",
                            "gasUsed": "0x5208",
                            "timestamp": "0x6553f100"
                        }
                    }
                })
                .to_string()
                .into(),
            ),
        ))
        .expect("block notification should enqueue");

        let message = client
            .next_rpc_message()
            .await
            .expect("block notification should parse");

        let BlockchainMessage::Block(block) = message else {
            panic!("expected block message");
        };

        assert_eq!(block.chain(), Blockchain::Base);
        assert_eq!(block.number, 16);
        assert_eq!(block.hash, "0xabc");
    }

    #[tokio::test]
    async fn stale_confirmation_matching_live_id_skips_unsubscribe() {
        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );
        client
            .subscription_event_types
            .insert("0x1".to_string(), (RpcEventType::NewBlock, 0));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.wss_consumer_rx = Some(rx);
        tx.send((
            0,
            Message::Text(
                serde_json::json!({"jsonrpc": "2.0", "id": 999, "result": "0x1"})
                    .to_string()
                    .into(),
            ),
        ))
        .expect("stale confirmation should enqueue");
        drop(tx);

        // Without a connection an unsubscribe attempt fails, so reaching the
        // drained channel proves the live id was left alone
        let error = client
            .next_rpc_message()
            .await
            .expect_err("live id collision should skip unsubscribe");

        assert!(matches!(error, BlockchainRpcClientError::NoMessageReceived));
    }

    #[tokio::test]
    async fn stale_confirmation_for_unknown_id_attempts_unsubscribe() {
        let mut client = CoreBlockchainRpcClient::new(
            Chain::from_chain_id(1)
                .expect("Ethereum chain should exist")
                .clone(),
            "ws://127.0.0.1:9".to_string(),
            None,
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.wss_consumer_rx = Some(rx);
        tx.send((
            0,
            Message::Text(
                serde_json::json!({"jsonrpc": "2.0", "id": 998, "result": "0xdead"})
                    .to_string()
                    .into(),
            ),
        ))
        .expect("stale confirmation should enqueue");
        drop(tx);

        let error = client
            .next_rpc_message()
            .await
            .expect_err("unknown id should attempt unsubscribe");

        let BlockchainRpcClientError::ClientError(message) = error else {
            panic!("expected client error from unsubscribe attempt");
        };

        assert_eq!(message, "Client not connected");
    }
}
