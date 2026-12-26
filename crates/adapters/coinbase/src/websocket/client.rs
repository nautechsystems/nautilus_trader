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

//! WebSocket client for the Coinbase Advanced Trade API.
//!
//! Manages connection lifecycle, JWT-authenticated subscriptions, and dispatches
//! parsed Nautilus messages through the [`FeedHandler`].

use std::{
    num::NonZeroU32,
    str::FromStr,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use anyhow::Context;
use arc_swap::ArcSwap;
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::{AtomicMap, datetime::MILLISECONDS_IN_SECOND, string::secret::SecretString};
use nautilus_live::{
    SocketControl,
    book::snapshot::SnapshotGate,
    task::{TaskJoinOutcome, TaskSlot, finish_task},
};
use nautilus_model::{
    data::BarType,
    identifiers::{AccountId, InstrumentId},
    instruments::{Instrument, InstrumentAny},
};
use nautilus_network::{
    ConnectionUrl,
    http::create_standard_nautilus_headers,
    mode::ConnectionMode,
    ratelimiter::quota::Quota,
    websocket::{
        SubscriptionState, TransportBackend, WebSocketClient, WebSocketConfig,
        channel_message_handler,
    },
};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::{
    common::{
        consts::{
            RECONNECT_BACKOFF_FACTOR, RECONNECT_BASE_BACKOFF, RECONNECT_JITTER_MS,
            RECONNECT_MAX_BACKOFF, RECONNECT_TIMEOUT, WS_DISCONNECT_TIMEOUT, WS_HEARTBEAT_SECS,
        },
        credential::CoinbaseCredential,
        enums::CoinbaseWsChannel,
    },
    websocket::{
        error::CoinbaseWsError,
        handler::{FeedHandler, HandlerCommand, NautilusWsMessage},
        messages::{CoinbaseWsAction, CoinbaseWsSubscription},
    },
};

/// Coinbase WebSocket connection rate limit (8 per second per IP).
pub static COINBASE_WS_CONNECTION_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(8).expect("non-zero")).expect("valid constant")
});

/// Coinbase WebSocket subscribe/unsubscribe rate limit (8 per second per IP).
pub static COINBASE_WS_SUBSCRIPTION_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(8).expect("non-zero")).expect("valid constant")
});

/// Rate-limit key for subscribe/unsubscribe operations.
pub const COINBASE_RATE_LIMIT_KEY_SUBSCRIPTION: &str = "subscription";

/// Pre-interned [`COINBASE_RATE_LIMIT_KEY_SUBSCRIPTION`] slice.
pub static COINBASE_WS_SUBSCRIPTION_KEYS: LazyLock<[Ustr; 1]> =
    LazyLock::new(|| [Ustr::from(COINBASE_RATE_LIMIT_KEY_SUBSCRIPTION)]);

/// WebSocket client for Coinbase Advanced Trade market data and user streams.
///
/// Manages connection lifecycle, subscription state, and JWT authentication.
/// Spawns a [`FeedHandler`] task that parses raw messages into Nautilus types.
#[derive(Debug)]
pub struct CoinbaseWebSocketClient {
    url: ConnectionUrl,
    connection_mode: Arc<ArcSwap<AtomicU8>>,
    signal: Arc<AtomicBool>,
    cmd_tx: Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>>,
    out_rx: Option<tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    /// Maps a canonical wire `product_id` to the `product_id` the caller
    /// subscribed or submitted with. Coinbase rewrites aliased products to
    /// their canonical form on the wire (e.g. `BTC-USDC -> BTC-USD`), so
    /// inbound messages must be re-keyed to the caller's id before parsing.
    subscription_aliases: Arc<AtomicMap<Ustr, Ustr>>,
    market_data_subscriptions: Arc<AtomicMap<MarketDataTopic, Vec<InstrumentId>>>,
    route_market_data: bool,
    bar_types: ahash::AHashMap<String, BarType>,
    subscriptions: SubscriptionState,
    credential: Option<CoinbaseCredential>,
    account_id: Option<AccountId>,
    task_handle: TaskSlot<()>,
    shutdown_errors: Vec<String>,
    transport_backend: TransportBackend,
    connect_timeout_ms: u64,
    proxy_url: Option<SecretString>,
    socket_control: Option<SocketControl>,
}

impl Clone for CoinbaseWebSocketClient {
    fn clone(&self) -> Self {
        Self {
            url: self.url.clone(),
            connection_mode: Arc::clone(&self.connection_mode),
            signal: Arc::clone(&self.signal),
            cmd_tx: Arc::clone(&self.cmd_tx),
            out_rx: None,
            instruments: Arc::clone(&self.instruments),
            subscription_aliases: Arc::clone(&self.subscription_aliases),
            market_data_subscriptions: Arc::clone(&self.market_data_subscriptions),
            route_market_data: self.route_market_data,
            bar_types: self.bar_types.clone(),
            subscriptions: self.subscriptions.clone(),
            credential: self.credential.clone(),
            account_id: self.account_id,
            task_handle: TaskSlot::new(),
            shutdown_errors: Vec::new(),
            transport_backend: self.transport_backend,
            connect_timeout_ms: self.connect_timeout_ms,
            proxy_url: self.proxy_url.clone(),
            socket_control: self.socket_control.clone(),
        }
    }
}

impl CoinbaseWebSocketClient {
    /// Creates a new [`CoinbaseWebSocketClient`] for public market data.
    pub fn new(url: &str, transport_backend: TransportBackend, proxy_url: Option<String>) -> Self {
        let (placeholder_tx, _) = tokio::sync::mpsc::unbounded_channel();

        Self {
            url: url.into(),
            connection_mode: Arc::new(ArcSwap::from_pointee(AtomicU8::new(
                ConnectionMode::Closed.as_u8(),
            ))),
            signal: Arc::new(AtomicBool::new(false)),
            cmd_tx: Arc::new(tokio::sync::RwLock::new(placeholder_tx)),
            out_rx: None,
            instruments: Arc::new(AtomicMap::new()),
            subscription_aliases: Arc::new(AtomicMap::new()),
            market_data_subscriptions: Arc::new(AtomicMap::new()),
            route_market_data: false,
            bar_types: ahash::AHashMap::new(),
            subscriptions: SubscriptionState::new('|'),
            credential: None,
            account_id: None,
            task_handle: TaskSlot::new(),
            shutdown_errors: Vec::new(),
            transport_backend,
            connect_timeout_ms: RECONNECT_TIMEOUT.as_millis() as u64,
            proxy_url: proxy_url.map(SecretString::from),
            socket_control: None,
        }
    }

    pub(crate) fn with_connect_timeout(mut self, timeout_secs: u64) -> Self {
        self.connect_timeout_ms = timeout_secs.saturating_mul(MILLISECONDS_IN_SECOND);
        self
    }

    pub(crate) fn with_market_data_routing(mut self) -> Self {
        self.route_market_data = true;
        self
    }

    /// Configures socket state reporting and reconnect control.
    #[must_use]
    pub fn with_socket_control(mut self, control: SocketControl) -> Self {
        self.socket_control = Some(control);
        self
    }

    /// Creates a new [`CoinbaseWebSocketClient`] with credentials for authenticated channels.
    pub fn with_credential(
        url: &str,
        credential: CoinbaseCredential,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> Self {
        let mut client = Self::new(url, transport_backend, proxy_url);
        client.credential = Some(credential);
        client
    }

    /// Sets the account ID used when emitting user-channel execution reports.
    ///
    /// Propagates to the feed handler when the connection is active so that
    /// subsequent user events carry the correct account identifier.
    pub async fn set_account_id(&mut self, account_id: AccountId) {
        self.account_id = Some(account_id);

        let cmd_tx = self.cmd_tx.read().await;
        if let Err(e) = cmd_tx.send(HandlerCommand::SetAccountId(account_id)) {
            log::debug!("Failed to send SetAccountId: {e}");
        }
    }

    /// Adds instruments to the cache shared with the WebSocket parser.
    #[expect(
        clippy::unused_async,
        reason = "preserves the public WebSocket client API"
    )]
    pub async fn initialize_instruments(&self, instruments: Vec<InstrumentAny>) {
        self.cache_instruments(&instruments);
    }

    // Coinbase closes clients that idle without a subscribe inside 5s, and
    // heartbeats keeps the connection alive when product topics are quiet.
    // Marking before `resubscribe_all` replays it on every reconnect.
    fn prime_default_subscriptions(&self) {
        self.subscriptions
            .mark_subscribe(CoinbaseWsChannel::Heartbeats.as_ref());
    }

    /// Establishes the WebSocket connection and spawns the feed handler.
    pub async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_active() || self.is_reconnecting() {
            log::warn!("WebSocket already connected or reconnecting");
            return Ok(());
        }

        if let Some(outcome) = finish_task(
            &mut self.task_handle,
            WS_DISCONNECT_TIMEOUT,
            WS_DISCONNECT_TIMEOUT,
        )
        .await
        {
            match outcome {
                TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => {}
                TaskJoinOutcome::Failed(error) => {
                    anyhow::bail!("Coinbase WebSocket handler failed: {error}");
                }
                TaskJoinOutcome::Incomplete => {
                    anyhow::bail!("Coinbase WebSocket handler did not stop after abort");
                }
            }
        }

        // Clear stop signal from any previous disconnect
        self.signal.store(false, Ordering::Relaxed);

        let (message_handler, raw_rx) = channel_message_handler();
        let headers = create_standard_nautilus_headers();

        let cfg = WebSocketConfig {
            url: self.url.expose().to_owned(),
            headers,
            // Coinbase uses TCP control-frame pings for transport keep-alive;
            // application-layer liveness comes from the heartbeats channel.
            heartbeat_interval_secs: Some(WS_HEARTBEAT_SECS),
            heartbeat_payload: None,
            connect_timeout_ms: Some(self.connect_timeout_ms),
            reconnect_delay_initial_ms: Some(RECONNECT_BASE_BACKOFF.as_millis() as u64),
            reconnect_delay_max_ms: Some(RECONNECT_MAX_BACKOFF.as_millis() as u64),
            reconnect_backoff_factor: Some(RECONNECT_BACKOFF_FACTOR),
            reconnect_jitter_ms: Some(RECONNECT_JITTER_MS),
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

        let keyed_quotas = vec![(
            COINBASE_RATE_LIMIT_KEY_SUBSCRIPTION.to_string(),
            *COINBASE_WS_SUBSCRIPTION_QUOTA,
        )];

        let client = WebSocketClient::builder()
            .config(cfg)
            .message_handler(message_handler)
            .keyed_quotas(keyed_quotas)
            .default_quota(*COINBASE_WS_CONNECTION_QUOTA)
            .maybe_state_sink(self.socket_control.as_ref().map(SocketControl::sink))
            .connect()
            .await?;

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();

        self.out_rx = Some(out_rx);
        let connection_mode = client.connection_mode_atomic();
        let reconnect_handle = client.reconnect_handle();
        log::debug!("Coinbase WebSocket connected: {}", self.url.origin());

        if let Err(e) = cmd_tx.send(HandlerCommand::SetClient(client)) {
            anyhow::bail!("Failed to send SetClient command: {e}");
        }

        if let Some(control) = &self.socket_control {
            control.register(move || reconnect_handle.request_reconnect());
        }

        {
            let mut command_sender = self.cmd_tx.write().await;

            // Restore bar type registrations from previous session
            for (key, bar_type) in &self.bar_types {
                if let Err(e) = cmd_tx.send(HandlerCommand::AddBarType {
                    key: key.clone(),
                    bar_type: *bar_type,
                }) {
                    log::error!("Failed to restore bar type {key}: {e}");
                }
            }

            if let Some(account_id) = self.account_id
                && let Err(e) = cmd_tx.send(HandlerCommand::SetAccountId(account_id))
            {
                log::error!("Failed to restore account_id: {e}");
            }

            self.prime_default_subscriptions();

            // Replay retained subscriptions from previous session
            resubscribe_all(
                &self.subscriptions,
                &self.credential,
                &cmd_tx,
                Some(&out_tx),
            );

            *command_sender = cmd_tx.clone();
            drop(command_sender);
            self.connection_mode.store(connection_mode);
        }

        let signal = Arc::clone(&self.signal);
        let subscriptions = self.subscriptions.clone();
        let credential = self.credential.clone();
        let cmd_tx_reconnect = cmd_tx.clone();
        let aliases_for_handler = Arc::clone(&self.subscription_aliases);
        let market_data_subscriptions = self
            .route_market_data
            .then(|| Arc::clone(&self.market_data_subscriptions));
        let instruments = Arc::clone(&self.instruments);

        if let Err(e) = self.task_handle.spawn(async move {
            let mut handler = FeedHandler::new(signal, cmd_rx, raw_rx, aliases_for_handler)
                .with_instruments(instruments)
                .with_market_data_subscriptions(market_data_subscriptions);

            loop {
                match handler.next().await {
                    Some(NautilusWsMessage::Reconnected) => {
                        subscriptions.reset_after_reconnect();
                        resubscribe_all(
                            &subscriptions,
                            &credential,
                            &cmd_tx_reconnect,
                            Some(&out_tx),
                        );

                        if let Err(e) = out_tx.send(NautilusWsMessage::Reconnected) {
                            log::debug!("Output channel closed: {e}");
                            break;
                        }
                    }
                    Some(msg) => {
                        if let Err(e) = out_tx.send(msg) {
                            log::debug!("Output channel closed: {e}");
                            break;
                        }
                    }
                    None => {
                        log::debug!("Feed handler stopped");
                        break;
                    }
                }
            }
        }) {
            self.out_rx = None;
            anyhow::bail!("Failed to start Coinbase WebSocket handler task: {e}");
        }

        Ok(())
    }

    /// Subscribes to a channel for the given product IDs.
    pub async fn subscribe(
        &self,
        channel: CoinbaseWsChannel,
        product_ids: &[Ustr],
    ) -> anyhow::Result<()> {
        let jwt = if channel.requires_auth() {
            let credential = self
                .credential
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Credentials required for {channel}"))?;
            Some(credential.build_ws_jwt()?)
        } else {
            self.credential.as_ref().and_then(|c| c.build_ws_jwt().ok())
        };

        let sub = protect_subscription(CoinbaseWsSubscription {
            msg_type: CoinbaseWsAction::Subscribe,
            product_ids: product_ids.to_vec(),
            channel,
            jwt,
        })?;

        let channel_str = channel.as_ref();

        if product_ids.is_empty() {
            self.subscriptions.mark_subscribe(channel_str);
        } else {
            for product_id in product_ids {
                let topic = format!("{channel_str}|{product_id}");
                self.subscriptions.mark_subscribe(&topic);
            }
        }

        let cmd_tx = self.cmd_tx.read().await;
        cmd_tx
            .send(HandlerCommand::Subscribe {
                channel: sub.channel,
                product_ids: sub.product_ids,
                payload: sub.payload,
            })
            .map_err(|e| anyhow::anyhow!("Failed to send Subscribe command: {e}"))
    }

    /// Unsubscribes from a channel for the given product IDs.
    pub async fn unsubscribe(
        &self,
        channel: CoinbaseWsChannel,
        product_ids: &[Ustr],
    ) -> anyhow::Result<()> {
        let jwt = self.credential.as_ref().and_then(|c| c.build_ws_jwt().ok());

        let unsub = protect_subscription(CoinbaseWsSubscription {
            msg_type: CoinbaseWsAction::Unsubscribe,
            product_ids: product_ids.to_vec(),
            channel,
            jwt,
        })?;

        let channel_str = channel.as_ref();

        if product_ids.is_empty() {
            self.subscriptions.mark_unsubscribe(channel_str);
        } else {
            for product_id in product_ids {
                let topic = format!("{channel_str}|{product_id}");
                self.subscriptions.mark_unsubscribe(&topic);
            }
        }

        let cmd_tx = self.cmd_tx.read().await;
        cmd_tx
            .send(HandlerCommand::Unsubscribe {
                channel: unsub.channel,
                product_ids: unsub.product_ids,
                payload: unsub.payload,
            })
            .map_err(|e| anyhow::anyhow!("Failed to send Unsubscribe command: {e}"))
    }

    pub(crate) fn subscribe_market_data(
        &self,
        channel: CoinbaseWsChannel,
        product_id: Ustr,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        let current = self.market_data_subscriptions.load();
        let topic = (channel, product_id);

        let previous = current.iter().find_map(|(&topic, owners)| {
            (topic.0 == channel && owners.contains(&instrument_id)).then_some(topic)
        });

        if previous
            .is_some_and(|previous| previous == topic || previous.1 != instrument_id.symbol.inner())
        {
            return Ok(());
        }

        let mut subscriptions = (**current).clone();
        let superseded = previous.filter(|previous| {
            subscriptions.get_mut(previous).is_some_and(|owners| {
                owners.retain(|&owner| owner != instrument_id);
                owners.is_empty()
            })
        });

        if let Some(superseded) = superseded {
            subscriptions.remove(&superseded);
        }

        let owners = subscriptions.entry(topic).or_default();
        let first = owners.is_empty();
        owners.push(instrument_id);

        if first {
            self.update_market_data_subscription(
                subscriptions,
                topic,
                CoinbaseWsAction::Subscribe,
                superseded,
            )
        } else {
            self.store_market_data_subscriptions(subscriptions, superseded);
            Ok(())
        }
    }

    pub(crate) fn unsubscribe_market_data(
        &self,
        channel: CoinbaseWsChannel,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        let current = self.market_data_subscriptions.load();

        let Some((&topic, owners)) = current.iter().find(|((subscribed_channel, _), owners)| {
            *subscribed_channel == channel && owners.contains(&instrument_id)
        }) else {
            return Ok(());
        };

        let mut subscriptions = (**current).clone();
        if owners.len() == 1 {
            subscriptions.remove(&topic);
            self.update_market_data_subscription(
                subscriptions,
                topic,
                CoinbaseWsAction::Unsubscribe,
                None,
            )
        } else {
            let mut owners = owners.clone();
            owners.retain(|&owner| owner != instrument_id);
            subscriptions.insert(topic, owners);
            self.market_data_subscriptions.store(subscriptions);
            Ok(())
        }
    }

    pub(crate) fn resolve_market_data_subscriptions(
        &self,
        resolve_product_id: impl Fn(InstrumentId) -> Ustr,
    ) {
        let current = self.market_data_subscriptions.load();
        if current.is_empty() {
            return;
        }

        let mut resolved: AHashMap<MarketDataTopic, Vec<InstrumentId>> = AHashMap::new();

        for (&(channel, _), owners) in current.iter() {
            for &instrument_id in owners {
                let product_id = resolve_product_id(instrument_id);
                resolved
                    .entry((channel, product_id))
                    .or_default()
                    .push(instrument_id);
            }
        }

        if **current == resolved {
            return;
        }

        for &(channel, product_id) in current
            .keys()
            .filter(|&topic| !resolved.contains_key(topic))
        {
            self.subscriptions
                .mark_unsubscribe(&format!("{channel}|{product_id}"));
        }

        for &(channel, product_id) in resolved
            .keys()
            .filter(|&topic| !current.contains_key(topic))
        {
            self.subscriptions
                .mark_subscribe(&format!("{channel}|{product_id}"));
        }

        self.market_data_subscriptions.store(resolved);
    }

    pub(crate) fn reset_market_data_subscriptions(&self) {
        for &(channel, product_id) in self.market_data_subscriptions.load().keys() {
            self.subscriptions
                .mark_unsubscribe(&format!("{channel}|{product_id}"));
        }

        self.market_data_subscriptions.store(AHashMap::new());
    }

    fn update_market_data_subscription(
        &self,
        subscriptions: AHashMap<MarketDataTopic, Vec<InstrumentId>>,
        (channel, product_id): MarketDataTopic,
        action: CoinbaseWsAction,
        superseded: Option<MarketDataTopic>,
    ) -> anyhow::Result<()> {
        let subscription = protect_subscription(CoinbaseWsSubscription {
            msg_type: action,
            product_ids: vec![product_id],
            channel,
            jwt: None,
        })?;

        // The data client serializes ownership changes and queues wire commands in the same order
        let cmd_tx = self
            .cmd_tx
            .try_read()
            .context("Coinbase WebSocket command sender is being replaced")?;
        self.store_market_data_subscriptions(subscriptions, superseded);

        let topic = format!("{channel}|{product_id}");

        let command = match action {
            CoinbaseWsAction::Subscribe => {
                self.subscriptions.mark_subscribe(&topic);

                HandlerCommand::Subscribe {
                    channel,
                    product_ids: subscription.product_ids,
                    payload: subscription.payload,
                }
            }
            CoinbaseWsAction::Unsubscribe => {
                self.subscriptions.mark_unsubscribe(&topic);

                HandlerCommand::Unsubscribe {
                    channel,
                    product_ids: subscription.product_ids,
                    payload: subscription.payload,
                }
            }
        };

        if !cmd_tx.is_closed()
            && let Err(e) = cmd_tx.send(command)
        {
            log::debug!("Coinbase market data subscription retained for reconnect: {e}");
        }

        Ok(())
    }

    fn store_market_data_subscriptions(
        &self,
        subscriptions: AHashMap<MarketDataTopic, Vec<InstrumentId>>,
        superseded: Option<MarketDataTopic>,
    ) {
        // A provisional alias can already target the resolved venue topic
        if let Some((channel, product_id)) = superseded {
            self.subscriptions
                .mark_unsubscribe(&format!("{channel}|{product_id}"));
        }

        self.market_data_subscriptions.store(subscriptions);
    }

    /// Subscribes to the `level2` channel for one product and waits for the write.
    ///
    /// `gate` opens once the subscribe frame is written; the book snapshot follows on the stream.
    ///
    /// # Errors
    ///
    /// Returns an error if the payload cannot be built, the feed handler is unavailable, the
    /// write fails, or `cancel` ends the write first.
    pub(crate) async fn subscribe_book(
        &self,
        product_id: Ustr,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> Result<(), CoinbaseWsError> {
        let subscribe = self.book_payload(CoinbaseWsAction::Subscribe, product_id)?;
        let channel = CoinbaseWsChannel::Level2;
        self.subscriptions
            .mark_subscribe(&format!("{}|{product_id}", channel.as_ref()));

        self.send_book_subscription(vec![subscribe], cancel, gate)
            .await
    }

    /// Replaces the `level2` subscription for one product with an unsubscribe and subscribe pair.
    ///
    /// Coinbase sends a fresh snapshot only for a new subscription, so a duplicate subscribe
    /// cannot recover a book. The retained subscription state is left unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error if a payload cannot be built, the feed handler is unavailable, a write
    /// fails, or `cancel` ends the writes first.
    pub(crate) async fn resubscribe_book(
        &self,
        product_id: Ustr,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> Result<(), CoinbaseWsError> {
        let unsubscribe = self.book_payload(CoinbaseWsAction::Unsubscribe, product_id)?;
        let subscribe = self.book_payload(CoinbaseWsAction::Subscribe, product_id)?;

        self.send_book_subscription(vec![unsubscribe, subscribe], cancel, gate)
            .await
    }

    fn book_payload(
        &self,
        action: CoinbaseWsAction,
        product_id: Ustr,
    ) -> Result<SecretString, CoinbaseWsError> {
        let jwt = self.credential.as_ref().and_then(|c| c.build_ws_jwt().ok());

        protect_subscription(CoinbaseWsSubscription {
            msg_type: action,
            product_ids: vec![product_id],
            channel: CoinbaseWsChannel::Level2,
            jwt,
        })
        .map(|subscription| subscription.payload)
        .map_err(|e| CoinbaseWsError::MessageSerialization(e.to_string()))
    }

    async fn send_book_subscription(
        &self,
        payloads: Vec<SecretString>,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> Result<(), CoinbaseWsError> {
        let (completion, receiver) = tokio::sync::oneshot::channel();
        let cmd_tx = self.cmd_tx.read().await;

        if cancel.is_cancelled() {
            return Err(CoinbaseWsError::ChannelSend(
                "book subscription cancelled".to_string(),
            ));
        }

        cmd_tx
            .send(HandlerCommand::BookSubscription {
                payloads,
                cancel,
                gate,
                completion,
            })
            .map_err(|e| CoinbaseWsError::ChannelSend(e.to_string()))?;

        drop(cmd_tx);
        receiver
            .await
            .map_err(|e| CoinbaseWsError::ChannelSend(e.to_string()))?
    }

    /// Returns the next parsed message from the feed handler.
    pub async fn next_message(&mut self) -> Option<NautilusWsMessage> {
        self.out_rx.as_mut()?.recv().await
    }

    /// Disconnects the WebSocket and stops the feed handler.
    pub(crate) fn begin_shutdown(&self) {
        self.signal.store(true, Ordering::Release);
    }

    /// Disconnects the WebSocket and stops the feed handler.
    pub async fn disconnect(&mut self) -> anyhow::Result<()> {
        // Send Disconnect command before setting the signal so the handler
        // processes it and calls notify_closed() on the inner WebSocket client
        let cmd_tx = self.cmd_tx.read().await;

        if let Err(e) = cmd_tx.send(HandlerCommand::Disconnect) {
            log::debug!("Failed to send Disconnect command: {e}");
        }
        drop(cmd_tx);

        // Release pairs with the handler's Acquire load; fallback for when
        // the command channel is full or closed.
        self.begin_shutdown();

        if let Some(outcome) = finish_task(
            &mut self.task_handle,
            WS_DISCONNECT_TIMEOUT,
            WS_DISCONNECT_TIMEOUT,
        )
        .await
        {
            match outcome {
                TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => {}
                TaskJoinOutcome::Failed(error) => {
                    self.shutdown_errors
                        .push(format!("Coinbase WebSocket handler failed: {error}"));
                }
                TaskJoinOutcome::Incomplete => {
                    self.shutdown_errors
                        .push("Coinbase WebSocket handler did not stop after abort".to_string());
                }
            }
        }

        // Wait for the inner WebSocket's connection_mode atomic to reach Closed
        // before returning. Without this, a subsequent connect() can observe a
        // stale Active/Reconnect state and early-return, leaving out_rx unset
        // and causing "WebSocket output receiver not available" on take.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        loop {
            let mode_ptr = self.connection_mode.load();

            if ConnectionMode::from_u8(mode_ptr.load(Ordering::Relaxed)).is_closed() {
                break;
            }

            if tokio::time::Instant::now() >= deadline {
                self.shutdown_errors
                    .push("Timed out waiting for WebSocket to reach Closed state".to_string());
                break;
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        if let Some(control) = &self.socket_control {
            control.deregister();
        }

        if self.shutdown_errors.is_empty() {
            Ok(())
        } else {
            let errors = std::mem::take(&mut self.shutdown_errors);
            anyhow::bail!(errors.join("; "))
        }
    }

    /// Returns true if the WebSocket connection is active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        let mode_ptr = self.connection_mode.load();
        let mode_val = mode_ptr.load(Ordering::Relaxed);
        ConnectionMode::from_u8(mode_val).is_active()
    }

    /// Returns true if the WebSocket is reconnecting after a transport drop.
    #[must_use]
    pub fn is_reconnecting(&self) -> bool {
        let mode_ptr = self.connection_mode.load();
        let mode_val = mode_ptr.load(Ordering::Relaxed);
        ConnectionMode::from_u8(mode_val).is_reconnect()
    }

    /// Returns a reference to the instrument cache.
    #[must_use]
    pub fn instruments(&self) -> &Arc<AtomicMap<InstrumentId, InstrumentAny>> {
        &self.instruments
    }

    /// Returns a reference to the canonical-to-subscribed alias map.
    #[must_use]
    pub fn subscription_aliases(&self) -> &Arc<AtomicMap<Ustr, Ustr>> {
        &self.subscription_aliases
    }

    /// Records that inbound messages carrying `canonical` should be re-keyed to
    /// `subscribed`. Caller is the data/exec client at subscribe or submit time
    /// when the local product id differs from Coinbase's canonical alias.
    pub fn register_subscription_alias(&self, canonical: Ustr, subscribed: Ustr) {
        self.subscription_aliases.insert(canonical, subscribed);
    }

    /// Removes an alias registration. Safe to call if no entry exists.
    pub fn unregister_subscription_alias(&self, canonical: &Ustr) {
        self.subscription_aliases.remove(canonical);
    }

    /// Returns the subscription state.
    #[must_use]
    pub fn subscriptions(&self) -> &SubscriptionState {
        &self.subscriptions
    }

    pub(crate) fn cache_instrument(&self, instrument: InstrumentAny) {
        self.instruments.insert(instrument.id(), instrument);
    }

    /// Updates an instrument in the cache shared with the WebSocket parser.
    #[expect(
        clippy::unused_async,
        reason = "preserves the public WebSocket client API"
    )]
    pub async fn update_instrument(&self, instrument: InstrumentAny) {
        self.cache_instrument(instrument);
    }

    pub(crate) fn cache_instruments(&self, instruments: &[InstrumentAny]) {
        if instruments.is_empty() {
            return;
        }

        self.instruments.rcu(|cache| {
            for instrument in instruments {
                cache.insert(instrument.id(), instrument.clone());
            }
        });
    }

    /// Takes the output message receiver, leaving `None` in its place.
    ///
    /// Used by the data client to move the receiver into a background consumption task.
    pub fn take_out_rx(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>> {
        self.out_rx.take()
    }

    /// Registers `bar_type` for candles whose wire `product_id` matches `key`.
    ///
    /// The registration takes effect the next time [`Self::connect`] starts a handler.
    pub fn register_bar_type(&mut self, key: String, bar_type: BarType) {
        self.bar_types.insert(key, bar_type);
    }

    /// Registers `bar_type` for candles whose wire `product_id` matches `key`.
    ///
    /// The handler uses the registration after processing the queued update. A new handler
    /// also restores the local registration when [`Self::connect`] starts it.
    pub async fn add_bar_type(&mut self, key: String, bar_type: BarType) {
        self.bar_types.insert(key.clone(), bar_type);

        let cmd_tx = self.cmd_tx.read().await;

        if let Err(e) = cmd_tx.send(HandlerCommand::AddBarType { key, bar_type }) {
            log::debug!("Failed to send AddBarType: {e}");
        }
    }
}

impl Drop for CoinbaseWebSocketClient {
    fn drop(&mut self) {
        if let Some(handle) = self.task_handle.as_ref() {
            self.signal.store(true, Ordering::Release);
            handle.abort();
        }
    }
}

pub(super) type MarketDataTopic = (CoinbaseWsChannel, Ustr);

struct ProtectedSubscription {
    channel: CoinbaseWsChannel,
    product_ids: Vec<Ustr>,
    payload: SecretString,
}

fn protect_subscription(
    mut subscription: CoinbaseWsSubscription,
) -> Result<ProtectedSubscription, serde_json::Error> {
    let payload = SecretString::from(serde_json::to_string(&subscription)?);

    Ok(ProtectedSubscription {
        channel: subscription.channel,
        product_ids: std::mem::take(&mut subscription.product_ids),
        payload,
    })
}

fn resubscribe_all(
    subscriptions: &SubscriptionState,
    credential: &Option<CoinbaseCredential>,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
    out_tx: Option<&tokio::sync::mpsc::UnboundedSender<NautilusWsMessage>>,
) {
    let topics = subscriptions.all_topics();

    if topics.is_empty() {
        log::debug!("No active subscriptions to restore");
        return;
    }

    log::info!(
        "Resubscribing to {} topics after reconnection",
        topics.len()
    );

    for topic in topics {
        let (channel, product_id) = match topic.split_once('|') {
            Some((ch, pid)) => (ch, Some(pid)),
            None => (topic.as_str(), None),
        };

        let channel_enum = match CoinbaseWsChannel::from_str(channel) {
            Ok(ch) => ch,
            Err(_) => {
                log::warn!("Unknown channel in topic: {topic}");
                continue;
            }
        };

        let jwt = match credential.as_ref() {
            Some(c) => match c.build_ws_jwt() {
                Ok(token) => Some(token),
                Err(e) => {
                    if channel_enum.requires_auth() {
                        let msg = format!(
                            "JWT required for {channel} but build failed: {e}; topic {topic} not restored"
                        );
                        log::error!("{msg}");

                        if let Some(tx) = out_tx {
                            let _ = tx.send(NautilusWsMessage::Error(msg));
                        }
                        continue;
                    }
                    None
                }
            },
            None => {
                if channel_enum.requires_auth() {
                    let msg = format!(
                        "JWT required for {channel} but no credentials configured; topic {topic} not restored"
                    );
                    log::error!("{msg}");

                    if let Some(tx) = out_tx {
                        let _ = tx.send(NautilusWsMessage::Error(msg));
                    }
                    continue;
                }
                None
            }
        };

        let product_ids = match product_id {
            Some(pid) => vec![Ustr::from(pid)],
            None => vec![],
        };

        let sub = CoinbaseWsSubscription {
            msg_type: CoinbaseWsAction::Subscribe,
            product_ids,
            channel: channel_enum,
            jwt,
        };

        let sub = match protect_subscription(sub) {
            Ok(sub) => sub,
            Err(e) => {
                log::error!("Failed to serialize subscription for {topic}: {e}");
                continue;
            }
        };

        if let Err(e) = cmd_tx.send(HandlerCommand::Subscribe {
            channel: sub.channel,
            product_ids: sub.product_ids,
            payload: sub.payload,
        }) {
            log::error!("Failed to resubscribe {topic}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use nautilus_common::live::dst::time::Instant;
    use nautilus_live::task::TaskGroup;
    use nautilus_network::websocket::SubscriptionState;
    use nautilus_testkit::connection::race_command_with_publication;
    use rstest::rstest;

    use super::*;
    use crate::book::{
        BookSequenceOutcome, BookSyncSignalKind, recovery::start_recovery, sync::BookSyncTracker,
    };

    #[rstest]
    #[tokio::test]
    async fn instrument_cache_updates_do_not_depend_on_the_command_sender() {
        let ws = CoinbaseWebSocketClient::new("wss://test", TransportBackend::default(), None);
        let retained = InstrumentAny::CryptoPerpetual(
            nautilus_model::instruments::stubs::crypto_perpetual_ethusdt(),
        );

        let mut first = match retained.clone() {
            InstrumentAny::CryptoPerpetual(instrument) => instrument,
            _ => unreachable!(),
        };

        first.id = "BTCUSDT.COINBASE".into();
        first.ts_event = 17.into();
        let mut latest = first.clone();
        latest.ts_event = 29.into();
        let first = InstrumentAny::CryptoPerpetual(first);
        let latest = InstrumentAny::CryptoPerpetual(latest);
        let _sender = ws.cmd_tx.write().await;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            ws.initialize_instruments(vec![retained.clone(), first])
                .await;
            ws.update_instrument(latest.clone()).await;
        })
        .await
        .unwrap();

        let snapshot = ws.instruments.load();
        assert_eq!(snapshot.len(), 2);

        for expected in [&retained, &latest] {
            assert!(snapshot[&expected.id()].same_definition(expected));
            assert_eq!(snapshot[&expected.id()].ts_event(), expected.ts_event());
        }

        ws.initialize_instruments(Vec::new()).await;
        assert!(Arc::ptr_eq(&snapshot, &ws.instruments.load()));
    }

    #[tokio::test]
    async fn command_during_sender_publication_reaches_initialized_handler() {
        let (url, mut received_rx, server) = capture_subscription_commands().await;
        let mut ws_client = CoinbaseWebSocketClient::new(&url, TransportBackend::default(), None);
        let observer = ws_client.clone();
        let expected = serde_json::json!({
            "type": "subscribe",
            "channel": "market_trades",
            "product_ids": [
                "BTC-USD"
            ]
        });

        let command = HandlerCommand::Subscribe {
            channel: CoinbaseWsChannel::MarketTrades,
            product_ids: vec![Ustr::from("BTC-USD")],
            payload: SecretString::from(expected.to_string()),
        };

        race_command_with_publication(
            Arc::clone(&ws_client.cmd_tx),
            ws_client.connect(),
            move || command,
            || observer.is_active(),
        )
        .await
        .expect("connect failed");

        let received = tokio::time::timeout(Duration::from_secs(2), async {
            let heartbeat = received_rx.recv().await.unwrap();
            let command = received_rx.recv().await.unwrap();
            (heartbeat, command)
        })
        .await;

        ws_client.disconnect().await.expect("disconnect failed");
        server.abort();

        let (heartbeat, payload) = received.expect("startup command must reach server");
        assert_eq!(
            heartbeat,
            serde_json::json!({
                "type": "subscribe",
                "channel": "heartbeats"
            })
        );
        assert_eq!(payload, expected);
    }

    #[tokio::test]
    async fn queued_candle_replay_cannot_revive_retired_topic() {
        let (url, mut received_rx, server) = capture_subscription_commands().await;
        let mut ws_client = CoinbaseWebSocketClient::new(&url, TransportBackend::default(), None)
            .with_market_data_routing();
        ws_client.connect().await.unwrap();

        let product = Ustr::from("BTC-USD");
        let owner = InstrumentId::from("BTC-USDC.COINBASE");
        let channel = CoinbaseWsChannel::Candles;
        let subscribe = serde_json::json!({"type": "subscribe", "channel": "candles", "product_ids": [product]});
        let unsubscribe = serde_json::json!({"type": "unsubscribe", "channel": "candles", "product_ids": [product]});

        let wire_activity = async {
            assert_eq!(received_rx.recv().await.unwrap()["channel"], "heartbeats");
            ws_client
                .subscribe_market_data(channel, product, owner)
                .unwrap();
            assert_eq!(received_rx.recv().await.unwrap(), subscribe);

            // Capture replay before retirement, then queue it after the unsubscribe
            let (replay_tx, mut replay_rx) = tokio::sync::mpsc::unbounded_channel();
            resubscribe_all(&ws_client.subscriptions, &None, &replay_tx, None);

            let replay = std::iter::from_fn(|| replay_rx.try_recv().ok())
                .find(|cmd| {
                    matches!(
                        cmd,
                        HandlerCommand::Subscribe {
                            channel: CoinbaseWsChannel::Candles,
                            ..
                        }
                    )
                })
                .unwrap();

            ws_client.unsubscribe_market_data(channel, owner).unwrap();
            ws_client.cmd_tx.read().await.send(replay).unwrap();
            ws_client
                .subscribe(CoinbaseWsChannel::Level2, &[product])
                .await
                .unwrap();

            assert_eq!(received_rx.recv().await.unwrap(), unsubscribe);
            assert_eq!(
                received_rx.recv().await.unwrap(),
                serde_json::json!({"type": "subscribe", "channel": "level2", "product_ids": [product]}),
            );

            ws_client
                .subscribe_market_data(channel, product, owner)
                .unwrap();
            assert_eq!(received_rx.recv().await.unwrap(), subscribe);
            ws_client.unsubscribe_market_data(channel, owner).unwrap();
            assert_eq!(received_rx.recv().await.unwrap(), unsubscribe);
        };

        tokio::time::timeout(Duration::from_secs(5), wire_activity)
            .await
            .expect("managed subscription wire deadline");
        ws_client.disconnect().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn snapshot_after_expiry_selection_prevents_replacement_writes() {
        let (url, mut received_rx, server) = capture_subscription_commands().await;
        let mut ws_client = CoinbaseWebSocketClient::new(&url, TransportBackend::default(), None);
        ws_client.connect().await.unwrap();
        let heartbeat = tokio::time::timeout(Duration::from_secs(5), received_rx.recv())
            .await
            .unwrap()
            .unwrap();

        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from("BTC-USD.COINBASE");
        let products = AtomicMap::new();
        products.insert(id, id.symbol.inner());
        let now = Instant::now();
        let timeout = Duration::from_secs(10);
        tracker.record_subscription(id, now, SnapshotGate::default());
        assert!(tracker.record_snapshot(id, now));
        tracker.reset_on_reconnect(&products);
        assert_eq!(tracker.seed_pending_snapshots(&products, timeout, now), 1);
        let expired_at = now + timeout;
        let expired = tracker.take_expired_snapshots(&products, expired_at);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].instrument_id, id);
        assert_eq!(expired[0].kind, BookSyncSignalKind::SnapshotMissing);
        assert!(tracker.record_snapshot(id, expired_at));

        let tasks = TaskGroup::new();
        start_recovery(
            expired[0].instrument_id,
            &products,
            &tracker,
            &ws_client,
            timeout,
            &tasks.spawner().unwrap(),
        );
        let recoveries = tasks.len();
        let update = tracker.validate_update(id, expired_at);

        ws_client.disconnect().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(heartbeat["channel"], "heartbeats");
        assert_eq!(recoveries, 0);
        assert_eq!(update, BookSequenceOutcome::Accept);
        assert_eq!(
            received_rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Disconnected,
        );
    }

    async fn capture_subscription_commands() -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (received_tx, received_rx) = tokio::sync::mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    let payload = serde_json::from_str(text.as_str()).unwrap();
                    let _ = received_tx.send(payload);
                }
            }
        });

        (format!("ws://{addr}"), received_rx, server)
    }

    #[rstest]
    #[case("wss://stream.example.com/feed", "wss://stream.example.com")]
    #[case(
        "wss://SYN-user:SYN-password@stream.example.com:9443/SYN-path?token=SYN-query#SYN-fragment",
        "wss://stream.example.com:9443"
    )]
    fn test_debug_preserves_url_origin(#[case] url: &str, #[case] origin: &str) {
        let client = CoinbaseWebSocketClient::new(url, TransportBackend::default(), None);
        let debug = format!("{client:?}");
        assert!(debug.contains(&format!("url: {origin:?}")));
        assert!(!debug.contains("SYN-"));
        assert_eq!(client.url.expose(), url);
    }

    #[rstest]
    fn test_debug_redacts_proxy_url() {
        let proxy_url = "http://user:password@proxy.example:8080";
        let client = CoinbaseWebSocketClient::new(
            "wss://test",
            TransportBackend::default(),
            Some(proxy_url.to_string()),
        );

        let debug = format!("{client:?}");

        assert!(debug.contains(REDACTED));
        assert!(!debug.contains(proxy_url));
    }

    #[rstest]
    fn test_drop_clone_does_not_signal_handler() {
        let client = CoinbaseWebSocketClient::new("wss://test", TransportBackend::default(), None);
        let clone = client.clone();

        drop(clone);

        assert!(!client.signal.load(Ordering::Acquire));
    }

    #[rstest]
    fn test_resubscribe_all_product_level_topic() {
        let subs = SubscriptionState::new('|');
        subs.mark_subscribe("level2|BTC-USD");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &tx, None);

        let cmd = rx.try_recv().unwrap();

        match cmd {
            HandlerCommand::Subscribe {
                channel,
                product_ids,
                payload,
            } => {
                let payload: serde_json::Value =
                    serde_json::from_str(payload.expose_secret()).unwrap();
                assert_eq!(channel, CoinbaseWsChannel::Level2);
                assert_eq!(product_ids, vec![Ustr::from("BTC-USD")]);
                assert!(payload.get("jwt").is_none());
            }
            other => panic!("Expected Subscribe, was {other:?}"),
        }
    }

    #[rstest]
    fn test_resubscribe_all_channel_level_topic() {
        let subs = SubscriptionState::new('|');
        subs.mark_subscribe("heartbeats");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &tx, None);

        let cmd = rx.try_recv().unwrap();

        match cmd {
            HandlerCommand::Subscribe {
                channel,
                product_ids,
                ..
            } => {
                assert_eq!(channel, CoinbaseWsChannel::Heartbeats);
                assert!(product_ids.is_empty());
            }
            other => panic!("Expected Subscribe, was {other:?}"),
        }
    }

    #[rstest]
    fn test_resubscribe_all_multiple_topics() {
        let subs = SubscriptionState::new('|');
        subs.mark_subscribe("market_trades|BTC-USD");
        subs.mark_subscribe("ticker|ETH-USD");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &tx, None);

        let cmd1 = rx.try_recv().unwrap();
        let cmd2 = rx.try_recv().unwrap();

        assert!(matches!(cmd1, HandlerCommand::Subscribe { .. }));
        assert!(matches!(cmd2, HandlerCommand::Subscribe { .. }));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_resubscribe_all_empty_subscriptions() {
        let subs = SubscriptionState::new('|');

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &tx, None);

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_resubscribe_all_unknown_channel_skipped() {
        let subs = SubscriptionState::new('|');
        subs.mark_subscribe("nonexistent_channel|BTC-USD");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &tx, None);

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case("level2|BTC-USD", CoinbaseWsChannel::Level2)]
    #[case("market_trades|ETH-USD", CoinbaseWsChannel::MarketTrades)]
    #[case("ticker|BTC-USD", CoinbaseWsChannel::Ticker)]
    #[case("ticker_batch|BTC-USD", CoinbaseWsChannel::TickerBatch)]
    #[case("candles|BTC-USD", CoinbaseWsChannel::Candles)]
    #[case("heartbeats", CoinbaseWsChannel::Heartbeats)]
    #[case("status", CoinbaseWsChannel::Status)]
    fn test_resubscribe_all_channel_mapping(
        #[case] topic: &str,
        #[case] expected_channel: CoinbaseWsChannel,
    ) {
        let subs = SubscriptionState::new('|');
        subs.mark_subscribe(topic);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &tx, None);

        let cmd = rx.try_recv().unwrap();

        match cmd {
            HandlerCommand::Subscribe { channel, .. } => {
                assert_eq!(channel, expected_channel);
            }
            other => panic!("Expected Subscribe, was {other:?}"),
        }
    }

    #[rstest]
    fn test_protected_subscription_preserves_wire_jwt_and_redacts_command_debug() {
        let jwt = "jwt-secret-value";
        let subscription = CoinbaseWsSubscription {
            msg_type: CoinbaseWsAction::Subscribe,
            product_ids: vec![Ustr::from("BTC-USD")],
            channel: CoinbaseWsChannel::User,
            jwt: Some(SecretString::from(jwt)),
        };
        let subscription_debug = format!("{subscription:?}");
        let protected = protect_subscription(subscription).unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(protected.payload.expose_secret()).unwrap();
        let command = HandlerCommand::Subscribe {
            channel: protected.channel,
            product_ids: protected.product_ids,
            payload: protected.payload,
        };
        let debug = format!("{command:?}");

        assert_eq!(payload["jwt"], jwt);
        assert!(subscription_debug.contains(REDACTED));
        assert!(!subscription_debug.contains(jwt));
        assert!(!debug.contains(jwt));
    }

    #[rstest]
    #[case("user|BTC-USD")]
    #[case("futures_balance_summary")]
    fn test_resubscribe_all_auth_channel_skipped_without_credentials(#[case] topic: &str) {
        let subs = SubscriptionState::new('|');
        subs.mark_subscribe(topic);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &tx, None);

        // Auth channels should be skipped when no credentials are provided
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case("user|BTC-USD", "user")]
    #[case("futures_balance_summary", "futures_balance_summary")]
    fn test_resubscribe_all_emits_error_for_auth_channel_without_credentials(
        #[case] topic: &str,
        #[case] channel: &str,
    ) {
        let subs = SubscriptionState::new('|');
        subs.mark_subscribe(topic);

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &cmd_tx, Some(&out_tx));

        // No subscribe command should be sent for an unauthenticated auth channel.
        assert!(cmd_rx.try_recv().is_err());

        let msg = out_rx
            .try_recv()
            .expect("Error event must be emitted when auth channel cannot resubscribe");

        match msg {
            NautilusWsMessage::Error(text) => {
                assert!(
                    text.contains(channel),
                    "error must mention the channel, was: {text}"
                );
                assert!(
                    text.contains(topic),
                    "error must mention the topic, was: {text}"
                );
            }
            other => panic!("expected Error variant, was {other:?}"),
        }
    }

    #[rstest]
    fn test_resubscribe_all_emits_error_when_jwt_build_fails() {
        let subs = SubscriptionState::new('|');
        let topic = "user|BTC-USD";
        subs.mark_subscribe(topic);

        // A credential with a malformed PEM secret causes build_ws_jwt() to fail
        // every time, exercising the JWT-build error branch.
        let bad_credential = Some(CoinbaseCredential::new(
            "organizations/test/apiKeys/test".to_string(),
            "not-a-pem-key".to_string(),
        ));

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &bad_credential, &cmd_tx, Some(&out_tx));

        assert!(cmd_rx.try_recv().is_err(), "no subscribe should be sent");
        let msg = out_rx
            .try_recv()
            .expect("Error event must be emitted when JWT build fails for an auth channel");

        match msg {
            NautilusWsMessage::Error(text) => {
                assert!(text.contains("user"), "error must mention channel: {text}");
                assert!(text.contains(topic), "error must mention topic: {text}");
            }
            other => panic!("expected Error variant, was {other:?}"),
        }
    }

    #[rstest]
    fn test_prime_default_subscriptions_marks_heartbeats() {
        let client = CoinbaseWebSocketClient::new("wss://test", TransportBackend::default(), None);
        assert!(client.subscriptions.all_topics().is_empty());

        client.prime_default_subscriptions();

        let topics = client.subscriptions.all_topics();
        assert!(topics.iter().any(|t| t == "heartbeats"), "{topics:?}");
    }

    #[rstest]
    fn test_ws_quotas_match_documented_limits() {
        assert_eq!(COINBASE_WS_CONNECTION_QUOTA.burst_size().get(), 8);
        assert_eq!(COINBASE_WS_SUBSCRIPTION_QUOTA.burst_size().get(), 8);
    }

    #[rstest]
    fn test_ws_subscription_rate_limit_key_is_stable() {
        assert_eq!(COINBASE_RATE_LIMIT_KEY_SUBSCRIPTION, "subscription");
        assert_eq!(
            COINBASE_WS_SUBSCRIPTION_KEYS[0],
            COINBASE_RATE_LIMIT_KEY_SUBSCRIPTION,
        );
    }
}
