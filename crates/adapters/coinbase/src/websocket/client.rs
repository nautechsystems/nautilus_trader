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
    ConnectionUrl, TransportError,
    http::create_standard_nautilus_headers,
    mode::ConnectionMode,
    ratelimiter::{RateLimiter, clock::MonotonicClock, quota::Quota},
    websocket::{
        SubscriptionState, TransportBackend, WebSocketClient, WebSocketConfig,
        channel_epoch_message_handler, channel_message_handler,
    },
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use url::Url;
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
        handler::{
            BookCommand, BookWriteCancellation, FeedCommand, FeedCommands, FeedFrames, FeedHandler,
            FeedOutput, HandlerCommand, NautilusWsMessage,
        },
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

static WS_CONNECTION_LIMITER: LazyLock<Arc<RateLimiter<Ustr, MonotonicClock>>> =
    LazyLock::new(|| {
        let quota = COINBASE_WS_CONNECTION_QUOTA.allow_burst(NonZeroU32::MIN);
        Arc::new(RateLimiter::new_with_quota(Some(quota), Vec::new()))
    });

/// WebSocket client for Coinbase Advanced Trade market data and user streams.
///
/// Manages connection lifecycle, subscription state, and JWT authentication.
/// Spawns a [`FeedHandler`] task that parses raw messages into Nautilus types.
#[derive(Debug)]
pub struct CoinbaseWebSocketClient {
    url: ConnectionUrl,
    connection_mode: Arc<ArcSwap<AtomicU8>>,
    signal: Arc<AtomicBool>,
    cmd_tx: Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<FeedCommand>>>,
    out_rx: Option<FeedReceiver>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    /// Maps a canonical wire `product_id` to the `product_id` the caller
    /// subscribed or submitted with. Coinbase rewrites aliased products to
    /// their canonical form on the wire (e.g. `BTC-USDC -> BTC-USD`), so
    /// inbound messages must be re-keyed to the caller's id before parsing.
    subscription_aliases: Arc<AtomicMap<Ustr, Ustr>>,
    book_subscriptions: Arc<Mutex<AHashMap<Ustr, BookSubscription>>>,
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
            book_subscriptions: Arc::clone(&self.book_subscriptions),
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
            book_subscriptions: Arc::new(Mutex::new(AHashMap::new())),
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
        if let Err(e) = cmd_tx.send(HandlerCommand::SetAccountId(account_id).into()) {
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

        let (client, raw_rx) = self.connect_transport(cfg).await?;

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, out_rx) = feed_channel(self.route_market_data);

        self.out_rx = Some(out_rx);
        let connection_mode = client.connection_mode_atomic();
        let reconnect_handle = client.reconnect_handle();
        log::debug!("Coinbase WebSocket connected: {}", self.url.origin());

        if let Err(e) = cmd_tx.send(HandlerCommand::SetClient(client).into()) {
            anyhow::bail!("Failed to send SetClient command: {e}");
        }

        if let Some(control) = &self.socket_control {
            control.register(move || reconnect_handle.request_reconnect());
        }

        {
            let mut command_sender = self.cmd_tx.write().await;

            // Restore bar type registrations from previous session
            for (key, bar_type) in &self.bar_types {
                let command = HandlerCommand::AddBarType {
                    key: key.clone(),
                    bar_type: *bar_type,
                };

                if let Err(e) = cmd_tx.send(command.into()) {
                    log::error!("Failed to restore bar type {key}: {e}");
                }
            }

            if let Some(account_id) = self.account_id
                && let Err(e) = cmd_tx.send(HandlerCommand::SetAccountId(account_id).into())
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
                &mut self.book_subscriptions.lock(),
            );

            *command_sender = cmd_tx.clone();
            drop(command_sender);
            self.connection_mode.store(connection_mode);
        }

        let signal = Arc::clone(&self.signal);
        let subscriptions = self.subscriptions.clone();
        let book_subscriptions = Arc::clone(&self.book_subscriptions);
        let credential = self.credential.clone();
        let cmd_tx_reconnect = cmd_tx.clone();
        let aliases_for_handler = Arc::clone(&self.subscription_aliases);
        let market_data_subscriptions = self
            .route_market_data
            .then(|| Arc::clone(&self.market_data_subscriptions));
        let instruments = Arc::clone(&self.instruments);

        if let Err(e) = self.task_handle.spawn(async move {
            let mut handler = FeedHandler::with_frames(
                signal,
                FeedCommands::Client(cmd_rx),
                raw_rx,
                aliases_for_handler,
            )
            .with_instruments(instruments)
            .with_market_data_subscriptions(market_data_subscriptions);

            loop {
                match handler.next_output().await {
                    Some(FeedOutput::Message(NautilusWsMessage::Reconnected)) => {
                        let mut books = book_subscriptions.lock();
                        subscriptions.reset_after_reconnect();
                        resubscribe_all(
                            &subscriptions,
                            &credential,
                            &cmd_tx_reconnect,
                            Some(&out_tx),
                            &mut books,
                        );

                        if !out_tx.send(FeedOutput::Message(NautilusWsMessage::Reconnected)) {
                            log::debug!("Output channel closed");
                            break;
                        }
                    }
                    Some(msg) => {
                        if !out_tx.send(msg) {
                            log::debug!("Output channel closed");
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

    async fn connect_transport(
        &self,
        config: WebSocketConfig,
    ) -> Result<(WebSocketClient, FeedFrames), TransportError> {
        let keyed_quotas = vec![(
            COINBASE_RATE_LIMIT_KEY_SUBSCRIPTION.to_string(),
            *COINBASE_WS_SUBSCRIPTION_QUOTA,
        )];
        let connection_key = connection_rate_key(config.proxy_url.as_deref());
        let connection_rate_keys = Arc::from([connection_key]);
        let state_sink = self.socket_control.as_ref().map(SocketControl::sink);

        if self.route_market_data {
            let (handler, frames) = channel_epoch_message_handler();
            let client = WebSocketClient::epoch_builder()
                .config(config)
                .epoch_handler(handler)
                .keyed_quotas(keyed_quotas)
                .default_quota(*COINBASE_WS_CONNECTION_QUOTA)
                .connection_rate_limiter(Arc::clone(&WS_CONNECTION_LIMITER))
                .connection_rate_keys(connection_rate_keys)
                .maybe_state_sink(state_sink)
                .connect()
                .await?;
            Ok((client, FeedFrames::Connection(frames)))
        } else {
            let (handler, frames) = channel_message_handler();
            let client = WebSocketClient::builder()
                .config(config)
                .message_handler(handler)
                .keyed_quotas(keyed_quotas)
                .default_quota(*COINBASE_WS_CONNECTION_QUOTA)
                .connection_rate_limiter(Arc::clone(&WS_CONNECTION_LIMITER))
                .connection_rate_keys(connection_rate_keys)
                .maybe_state_sink(state_sink)
                .connect()
                .await?;
            Ok((client, FeedFrames::Direct(frames)))
        }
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
            .send(
                HandlerCommand::Subscribe {
                    channel: sub.channel,
                    product_ids: sub.product_ids,
                    payload: sub.payload,
                }
                .into(),
            )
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
            .send(
                HandlerCommand::Unsubscribe {
                    channel: unsub.channel,
                    product_ids: unsub.product_ids,
                    payload: unsub.payload,
                }
                .into(),
            )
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
            && let Err(e) = cmd_tx.send(command.into())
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

    pub(crate) fn subscribe_book(
        &self,
        product_id: Ustr,
        requested_id: Ustr,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> Result<Option<BookWriteResponse>, CoinbaseWsError> {
        let subscribe = self.book_payload(CoinbaseWsAction::Subscribe, product_id)?;
        let cmd_tx = self
            .cmd_tx
            .try_read()
            .map_err(|e| CoinbaseWsError::ChannelSend(e.to_string()))?;
        let mut books = self.book_subscriptions.lock();
        self.record_book_subscription(&mut books, product_id, requested_id, gate.clone());

        if cmd_tx.is_closed() || self.signal.load(Ordering::Acquire) {
            return Ok(None);
        }

        let publication = books[&product_id].publication.clone();
        let (command, response) =
            book_write(product_id, vec![subscribe], Some(publication), cancel, gate);
        Ok(cmd_tx.send(command).is_ok().then_some(response))
    }

    pub(crate) fn unsubscribe_book(
        &self,
        product_id: Ustr,
        retire: impl FnOnce(),
    ) -> Result<(), CoinbaseWsError> {
        let unsubscribe = self.book_payload(CoinbaseWsAction::Unsubscribe, product_id)?;
        let cmd_tx = self
            .cmd_tx
            .try_read()
            .map_err(|e| CoinbaseWsError::ChannelSend(e.to_string()))?;
        let mut books = self.book_subscriptions.lock();
        let book = books.remove(&product_id);
        if let Some(book) = &book {
            self.retire_book_subscription(product_id, book);
        }

        retire();

        if book.is_some() {
            let (command, _) = book_write(
                product_id,
                vec![unsubscribe],
                None,
                CancellationToken::new(),
                SnapshotGate::default(),
            );
            let _ = cmd_tx.send(command);
        }

        Ok(())
    }

    pub(crate) fn resolve_book_subscription(&self, provisional_id: Ustr, product_id: Ustr) {
        let mut books = self.book_subscriptions.lock();

        let Some(book) = books.remove(&provisional_id) else {
            return;
        };

        self.retire_book_subscription(provisional_id, &book);
        self.record_book_subscription(&mut books, product_id, provisional_id, book.gate);
    }

    fn record_book_subscription(
        &self,
        books: &mut AHashMap<Ustr, BookSubscription>,
        product_id: Ustr,
        requested_id: Ustr,
        gate: SnapshotGate,
    ) {
        if let Some(previous) = books.insert(
            product_id,
            BookSubscription {
                requested_id,
                gate,
                replay_cancel: CancellationToken::new(),
                publication: Arc::default(),
            },
        ) {
            self.retire_book_subscription(product_id, &previous);
        }

        self.register_subscription_alias(product_id, requested_id);
        self.subscriptions.mark_subscribe(&book_topic(product_id));
    }

    pub(crate) fn reset_book_subscriptions(&self) {
        let mut books = self.book_subscriptions.lock();
        if books.is_empty() {
            return;
        }

        for (&product_id, book) in books.iter() {
            self.cancel_book_subscription(product_id, book);
        }

        self.subscription_aliases.rcu(|aliases| {
            aliases.retain(|product_id, requested_id| {
                books
                    .get(product_id)
                    .is_none_or(|book| book.requested_id != *requested_id)
            });
        });

        books.clear();
    }

    fn retire_book_subscription(&self, product_id: Ustr, book: &BookSubscription) {
        self.cancel_book_subscription(product_id, book);
        self.subscription_aliases.rcu(|aliases| {
            if aliases.get(&product_id) == Some(&book.requested_id) {
                aliases.remove(&product_id);
            }
        });
    }

    fn cancel_book_subscription(&self, product_id: Ustr, book: &BookSubscription) {
        book.replay_cancel.cancel();
        book.publication.cancel();
        self.subscriptions.mark_unsubscribe(&book_topic(product_id));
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

        let receiver = {
            let cmd_tx = self.cmd_tx.read().await;
            let mut books = self.book_subscriptions.lock();

            let Some(book) = books
                .get_mut(&product_id)
                .filter(|_| !cancel.is_cancelled())
            else {
                return Err(CoinbaseWsError::ChannelSend(
                    "book subscription cancelled".to_string(),
                ));
            };

            let (command, receiver) = book_write(
                product_id,
                vec![unsubscribe, subscribe],
                Some(book.new_publication()),
                cancel,
                gate,
            );
            cmd_tx
                .send(command)
                .map_err(|e| CoinbaseWsError::ChannelSend(e.to_string()))?;
            receiver
        };

        receiver
            .await
            .map_err(|e| CoinbaseWsError::ChannelSend(e.to_string()))?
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

    /// Returns the next parsed message from the feed handler.
    pub async fn next_message(&mut self) -> Option<NautilusWsMessage> {
        match self.out_rx.as_mut()? {
            FeedReceiver::Direct(receiver) => receiver.recv().await,
            FeedReceiver::Managed(receiver) => loop {
                if let Some(message) = receiver.recv().await?.into_message() {
                    return Some(message);
                }
            },
        }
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
        if let Err(e) = cmd_tx.send(HandlerCommand::Disconnect.into()) {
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

    /// Takes the receiver for parsed WebSocket messages.
    ///
    /// Returns `None` when the receiver is absent or owned by the data client.
    pub fn take_out_rx(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>> {
        if matches!(self.out_rx, Some(FeedReceiver::Direct(_)))
            && let Some(FeedReceiver::Direct(receiver)) = self.out_rx.take()
        {
            return Some(receiver);
        }

        None
    }

    pub(crate) fn take_data_rx(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<FeedOutput>> {
        if let Some(FeedReceiver::Managed(receiver)) = self.out_rx.take() {
            return Some(receiver);
        }

        None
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
        if let Err(e) = cmd_tx.send(HandlerCommand::AddBarType { key, bar_type }.into()) {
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

fn connection_rate_key(proxy_url: Option<&str>) -> Ustr {
    let Some(proxy_url) = proxy_url else {
        return Ustr::from("direct");
    };

    let Ok(proxy) = Url::parse(proxy_url) else {
        return Ustr::from("invalid proxy");
    };

    let key = match proxy.host_str().zip(proxy.port_or_known_default()) {
        Some((host, port)) => Ustr::from(&format!("{}:{port}", host.trim_end_matches('.'))),
        None => Ustr::from("invalid proxy"),
    };

    // URL parsing duplicates potentially credential-bearing input.
    let _serialization = SecretString::from(String::from(proxy));
    key
}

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

pub(crate) type BookWriteResponse = tokio::sync::oneshot::Receiver<Result<(), CoinbaseWsError>>;

enum FeedSender {
    Direct(tokio::sync::mpsc::UnboundedSender<NautilusWsMessage>),
    Managed(tokio::sync::mpsc::UnboundedSender<FeedOutput>),
}

impl FeedSender {
    fn send(&self, output: FeedOutput) -> bool {
        match self {
            Self::Direct(sender) => output
                .into_message()
                .is_none_or(|msg| sender.send(msg).is_ok()),
            Self::Managed(sender) => sender.send(output).is_ok(),
        }
    }
}

#[derive(Debug)]
enum FeedReceiver {
    Direct(tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>),
    Managed(tokio::sync::mpsc::UnboundedReceiver<FeedOutput>),
}

fn feed_channel(managed: bool) -> (FeedSender, FeedReceiver) {
    if managed {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (FeedSender::Managed(tx), FeedReceiver::Managed(rx))
    } else {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (FeedSender::Direct(tx), FeedReceiver::Direct(rx))
    }
}

#[derive(Debug)]
struct BookSubscription {
    requested_id: Ustr,
    gate: SnapshotGate,
    replay_cancel: CancellationToken,
    publication: Arc<BookWriteCancellation>,
}

impl BookSubscription {
    fn new_publication(&mut self) -> Arc<BookWriteCancellation> {
        self.publication.cancel();
        self.publication = Arc::default();
        self.publication.clone()
    }
}

fn book_topic(product_id: Ustr) -> String {
    format!("{}|{product_id}", CoinbaseWsChannel::Level2.as_ref())
}

fn book_write(
    product_id: Ustr,
    payloads: Vec<SecretString>,
    publication: Option<Arc<BookWriteCancellation>>,
    cancel: CancellationToken,
    gate: SnapshotGate,
) -> (FeedCommand, BookWriteResponse) {
    let (completion, response) = tokio::sync::oneshot::channel();

    let command = FeedCommand::Book(BookCommand {
        product_id,
        payloads,
        publication,
        cancel,
        gate,
        completion,
    });

    (command, response)
}

fn resubscribe_all(
    subscriptions: &SubscriptionState,
    credential: &Option<CoinbaseCredential>,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<FeedCommand>,
    out_tx: Option<&FeedSender>,
    book_subscriptions: &mut AHashMap<Ustr, BookSubscription>,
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

        let jwt = match replay_jwt(credential.as_ref(), channel_enum, &topic) {
            Ok(jwt) => jwt,
            Err(message) => {
                log::error!("{message}");

                if let Some(tx) = out_tx {
                    tx.send(FeedOutput::Message(NautilusWsMessage::Error(message)));
                }

                continue;
            }
        };

        let sub = CoinbaseWsSubscription {
            msg_type: CoinbaseWsAction::Subscribe,
            product_ids: product_id.into_iter().map(Ustr::from).collect(),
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

        let command = replay_command(sub, book_subscriptions);
        if let Err(e) = cmd_tx.send(command) {
            log::error!("Failed to resubscribe {topic}: {e}");
        }
    }
}

fn replay_jwt(
    credential: Option<&CoinbaseCredential>,
    channel: CoinbaseWsChannel,
    topic: &str,
) -> Result<Option<SecretString>, String> {
    match credential.map(CoinbaseCredential::build_ws_jwt).transpose() {
        Ok(Some(token)) => Ok(Some(token)),
        Ok(None) if channel.requires_auth() => Err(format!(
            "JWT required for {channel} but no credentials configured; topic {topic} not restored"
        )),
        Err(e) if channel.requires_auth() => Err(format!(
            "JWT required for {channel} but build failed: {e}; topic {topic} not restored"
        )),
        _ => Ok(None),
    }
}

fn replay_command(
    sub: ProtectedSubscription,
    book_subscriptions: &mut AHashMap<Ustr, BookSubscription>,
) -> FeedCommand {
    if sub.channel == CoinbaseWsChannel::Level2
        && let [product_id] = sub.product_ids.as_slice()
        && let Some(book) = book_subscriptions.get_mut(product_id)
    {
        book.replay_cancel.cancel();
        book.replay_cancel = CancellationToken::new();
        return book_write(
            *product_id,
            vec![sub.payload],
            Some(book.new_publication()),
            book.replay_cancel.clone(),
            book.gate.clone(),
        )
        .0;
    }

    HandlerCommand::Subscribe {
        channel: sub.channel,
        product_ids: sub.product_ids,
        payload: sub.payload,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use std::{io::ErrorKind, task::Poll};

    use futures_util::{SinkExt, StreamExt};
    use nautilus_common::{
        live::{dst::time::Instant, runner::set_system_event_sender},
        messages::{SystemEvent, system::SocketState},
    };
    use nautilus_core::UnixNanos;
    use nautilus_live::task::TaskGroup;
    use nautilus_model::{enums::BookAction, identifiers::ClientId};
    use nautilus_network::{RECONNECTED, websocket::SubscriptionState};
    use nautilus_testkit::{clock::with_clock_hold, connection::race_command_with_publication};
    use rstest::rstest;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::{
        book::{
            BookSequenceOutcome,
            recovery::{spawn_recovery_monitor, spawn_recovery_task},
            sync::BookSyncTracker,
        },
        common::testing::load_test_fixture,
        http::{models::ProductsResponse, parse::parse_instrument},
    };

    #[rstest]
    #[case(false)]
    #[case(true)]
    #[tokio::test(start_paused = true)]
    async fn connection_rate_limit_shares_initial_attempts(#[case] first_is_data: bool) {
        let mut ws_client = test_transport_client("http://first.invalid", first_is_data);
        let error = ws_client.connect().await.unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(TransportError::InvalidUrl(_))
        ));
        drop(ws_client);

        let mut ws_client = test_transport_client("http://second.invalid", !first_is_data);

        let connect = ws_client.connect();
        tokio::pin!(connect);
        assert!(futures_util::poll!(&mut connect).is_pending());
        tokio::time::advance(Duration::from_millis(124)).await;
        assert!(futures_util::poll!(&mut connect).is_pending());

        tokio::time::advance(Duration::from_millis(2)).await;
        let error = connect.await.unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(TransportError::InvalidUrl(_))
        ));
    }

    #[rstest]
    #[case("http://other-user:secret@PROXY.invalid.:80/other", true)]
    #[case("http://proxy.invalid:8080", false)]
    #[tokio::test(start_paused = true)]
    async fn connection_rate_limit_scopes_proxy_by_address(
        #[case] proxy: &str,
        #[case] shares: bool,
    ) {
        let mut ws_client = CoinbaseWebSocketClient::new(
            "http://first.invalid",
            TransportBackend::Tungstenite,
            Some("http://proxy.invalid".to_string()),
        );

        let error = ws_client.connect().await.unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(TransportError::InvalidUrl(_))
        ));

        let mut ws_client = CoinbaseWebSocketClient::new(
            "http://second.invalid",
            TransportBackend::Tungstenite,
            Some(proxy.to_string()),
        )
        .with_market_data_routing();
        let connect = ws_client.connect();
        tokio::pin!(connect);
        let result = futures_util::poll!(&mut connect);
        assert_eq!(result.is_pending(), shares);
    }

    #[rstest]
    #[case(false, false)]
    #[case(true, false)]
    #[case(false, true)]
    #[case(true, true)]
    #[tokio::test]
    async fn connection_rate_limit_gates_reconnect_after_peer_loss(
        #[case] market_data: bool,
        #[case] disconnect: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}");
        let (drop_peer, drop_peer_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            drop_peer_rx.await.unwrap();
            drop(socket);
            listener
        });

        let (state_tx, mut states) = tokio::sync::mpsc::unbounded_channel();
        set_system_event_sender(state_tx);
        let control = SocketControl::new(ClientId::new("COINBASE"), None, "reconnect-test");
        let ws_client = test_transport_client(&url, market_data).with_socket_control(control);
        let config = test_transport_config(url, 1000);
        let (transport, frames) = ws_client.connect_transport(config).await.unwrap();
        let SystemEvent::SocketState(change) = states.try_recv().unwrap();
        assert_eq!(change.state, SocketState::Connected);

        tokio::time::pause();
        with_clock_hold("peer loss and reconnect", async {
            tokio::time::advance(Duration::from_millis(125)).await;
            let direct = connection_rate_key(None);
            assert_eq!(WS_CONNECTION_LIMITER.check_key(&direct), Ok(()));

            drop_peer.send(()).unwrap();
            let listener = server.await.unwrap();
            let SystemEvent::SocketState(change) = states.recv().await.unwrap();
            assert_eq!(change.state, SocketState::Disconnected);
            assert!(transport.is_reconnecting());

            tokio::time::advance(Duration::from_millis(124)).await;

            {
                let dial = listener.accept();
                tokio::pin!(dial);
                assert!(
                    futures_util::poll!(&mut dial).is_pending(),
                    "reconnect dial bypassed the connection quota"
                );
            }

            if disconnect {
                tokio::time::resume();
                transport.disconnect().await;
                assert!(transport.is_disconnected());
                assert!(matches!(
                    listener.into_std().unwrap().accept(),
                    Err(accept_error) if accept_error.kind() == ErrorKind::WouldBlock
                ));
            } else {
                tokio::time::advance(Duration::from_millis(2)).await;
                let (stream, _) = listener.accept().await.unwrap();
                let _socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                assert!(WS_CONNECTION_LIMITER.check_key(&direct).is_err());
                tokio::time::resume();
                let frame = reconnect_frame(frames).await;
                assert_eq!(
                    frame,
                    (market_data.then_some(1), Message::Text(RECONNECTED.into()))
                );
                assert!(transport.is_active());
                transport.disconnect().await;
            }
        })
        .await;
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    #[tokio::test]
    async fn connection_rate_limit_preserves_message_quotas(#[case] market_data: bool) {
        let (url, _received_rx, server) = capture_subscription_commands().await;
        let (transport, _frames) = connect_test_transport(url, market_data).await;
        tokio::time::pause();

        for key in [COINBASE_RATE_LIMIT_KEY_SUBSCRIPTION, "fallback"] {
            let keys = [Ustr::from(key)];

            for index in 0..8 {
                let frame = index.to_string();
                let send = transport.send_text(frame, Some(&keys));
                tokio::pin!(send);
                assert!(matches!(
                    futures_util::poll!(&mut send),
                    Poll::Ready(Ok(()))
                ));
            }

            let send = transport.send_text("8".to_string(), Some(&keys));
            tokio::pin!(send);
            assert!(futures_util::poll!(&mut send).is_pending());
        }

        transport.disconnect().await;
        server.await.unwrap();
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    #[tokio::test(start_paused = true)]
    async fn connection_rate_limit_preserves_dial_timeout(#[case] market_data: bool) {
        let ws_client = test_transport_client("http://reserve.invalid", market_data);
        let config = test_transport_config("http://reserve.invalid".to_string(), 500);
        assert!(matches!(
            ws_client.connect_transport(config).await,
            Err(TransportError::InvalidUrl(_))
        ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}");
        let ws_client = test_transport_client(&url, market_data);
        let config = test_transport_config(url, 50);
        let connect = ws_client.connect_transport(config);
        tokio::pin!(connect);
        assert!(futures_util::poll!(&mut connect).is_pending());

        tokio::time::advance(Duration::from_millis(51)).await;
        assert!(futures_util::poll!(&mut connect).is_pending());

        with_clock_hold("accepting the paced dial", async {
            tokio::time::advance(Duration::from_millis(76)).await;
            let _stream = tokio::select! {
                biased;
                result = &mut connect => panic!("dial ended before the peer accepted it: {result:?}"),
                accept = listener.accept() => accept.unwrap().0,
            };

            tokio::time::advance(Duration::from_millis(51)).await;
            assert!(
                matches!(connect.await, Err(TransportError::Io(error)) if error.kind() == ErrorKind::TimedOut)
            );
        })
        .await;
    }

    fn test_transport_client(url: &str, market_data: bool) -> CoinbaseWebSocketClient {
        let ws_client = CoinbaseWebSocketClient::new(url, TransportBackend::Tungstenite, None);
        if market_data {
            ws_client.with_market_data_routing()
        } else {
            ws_client
        }
    }

    fn test_transport_config(url: String, connect_timeout_ms: u64) -> WebSocketConfig {
        WebSocketConfig::builder()
            .url(url)
            .backend(TransportBackend::Tungstenite)
            .connect_timeout_ms(connect_timeout_ms)
            .build()
            .unwrap()
    }

    async fn connect_test_transport(
        url: String,
        market_data: bool,
    ) -> (WebSocketClient, FeedFrames) {
        let ws_client = test_transport_client(&url, market_data);
        let config = test_transport_config(url, 1000);
        ws_client.connect_transport(config).await.unwrap()
    }

    async fn reconnect_frame(frames: FeedFrames) -> (Option<u64>, Message) {
        match frames {
            FeedFrames::Direct(mut frames) => (None, frames.recv().await.unwrap()),
            FeedFrames::Connection(mut frames) => {
                let (epoch, message) = frames.recv().await.unwrap();
                (Some(epoch), message)
            }
        }
    }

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
            move || command.into(),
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
            resubscribe_all(
                &ws_client.subscriptions,
                &None,
                &replay_tx,
                None,
                &mut ws_client.book_subscriptions.lock(),
            );

            let replay = std::iter::from_fn(|| replay_rx.try_recv().ok())
                .find(|cmd| {
                    matches!(
                        cmd,
                        FeedCommand::Direct(HandlerCommand::Subscribe {
                            channel: CoinbaseWsChannel::Candles,
                            ..
                        })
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
    async fn queued_book_replay_cannot_revive_retired_demand() {
        let (url, mut received_rx, server) = capture_subscription_commands().await;
        let mut ws = CoinbaseWebSocketClient::new(&url, TransportBackend::default(), None);
        ws.connect().await.unwrap();

        let product = Ustr::from("BTC-USD");
        let channel = CoinbaseWsChannel::Level2;
        let subscribe =
            serde_json::json!({"type": "subscribe", "channel": "level2", "product_ids": [product]});
        let unsubscribe = serde_json::json!({"type": "unsubscribe", "channel": "level2", "product_ids": [product]});
        let first_gate = SnapshotGate::default();
        first_gate.lock().close();
        let latest_gate = SnapshotGate::default();
        latest_gate.lock().close();

        let wire_activity = async {
            assert_eq!(received_rx.recv().await.unwrap()["channel"], "heartbeats");
            let first = ws
                .subscribe_book(
                    product,
                    product,
                    CancellationToken::new(),
                    first_gate.clone(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(received_rx.recv().await.unwrap(), subscribe);
            first.await.unwrap().unwrap();

            let (replay_tx, mut replay_rx) = tokio::sync::mpsc::unbounded_channel();
            resubscribe_all(
                &ws.subscriptions,
                &None,
                &replay_tx,
                None,
                &mut ws.book_subscriptions.lock(),
            );
            let replay = std::iter::from_fn(|| replay_rx.try_recv().ok())
                .find(|cmd| matches!(cmd, FeedCommand::Book(_)))
                .unwrap();

            ws.unsubscribe_book(product, || {}).unwrap();
            let latest = ws
                .subscribe_book(
                    product,
                    product,
                    CancellationToken::new(),
                    latest_gate.clone(),
                )
                .unwrap()
                .unwrap();

            ws.cmd_tx.read().await.send(replay).unwrap();
            ws.subscribe(CoinbaseWsChannel::Ticker, &[product])
                .await
                .unwrap();

            latest.await.unwrap().unwrap();
            assert!(!first_gate.lock().is_closed());
            assert!(!latest_gate.lock().is_closed());
            assert!(
                ws.subscriptions
                    .is_subscribed(&Ustr::from(channel.as_ref()), &product)
            );
            assert_eq!(received_rx.recv().await.unwrap(), unsubscribe);
            assert_eq!(received_rx.recv().await.unwrap(), subscribe);
            assert_eq!(
                received_rx.recv().await.unwrap(),
                serde_json::json!({"type": "subscribe", "channel": "ticker", "product_ids": [product]}),
            );
        };

        tokio::time::timeout(Duration::from_secs(5), wire_activity)
            .await
            .expect("book subscription wire deadline");
        ws.disconnect().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn unsubscribe_invalidates_queued_alias_replacement_snapshot() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}");
        let mut ws_client = CoinbaseWebSocketClient::new(&url, TransportBackend::default(), None)
            .with_market_data_routing();
        let product = Ustr::from("BTC-USD");
        let alias = InstrumentId::from("BTC-USDC.COINBASE");
        let products: ProductsResponse =
            serde_json::from_str(&load_test_fixture("http_products.json")).unwrap();
        let requested = products
            .products
            .iter()
            .find(|p| p.product_id == alias.symbol.inner())
            .unwrap();
        let instrument = parse_instrument(requested, UnixNanos::default()).unwrap();
        ws_client.cache_instrument(instrument);

        tokio::time::timeout(Duration::from_secs(5), async {
            let accept = async {
                let (stream, _) = listener.accept().await.unwrap();
                tokio_tungstenite::accept_async(stream).await.unwrap()
            };

            let (connected, mut socket) = tokio::join!(ws_client.connect(), accept);
            connected.unwrap();
            let mut output = ws_client.take_data_rx().unwrap();
            let initial = ws_client
                .subscribe_book(
                    product,
                    alias.symbol.inner(),
                    CancellationToken::new(),
                    SnapshotGate::default(),
                )
                .unwrap()
                .unwrap();
            initial.await.unwrap().unwrap();
            ws_client
                .resubscribe_book(product, CancellationToken::new(), SnapshotGate::default())
                .await
                .unwrap();

            let snapshot = load_test_fixture("ws_l2_data_snapshot.json");
            socket.send(Message::Text(snapshot.into())).await.unwrap();

            let FeedOutput::Book {
                deltas,
                publication,
            } = output.recv().await.unwrap()
            else {
                panic!("Expected a guarded replacement snapshot");
            };

            assert_eq!(deltas.instrument_id, alias);
            assert_eq!(deltas.deltas[0].action, BookAction::Clear);
            assert!(publication.is_current());

            ws_client.unsubscribe_book(product, || {}).unwrap();
            assert!(!publication.is_current());
            assert!(!ws_client.subscription_aliases().contains_key(&product));
            ws_client.disconnect().await.unwrap();
        })
        .await
        .expect("alias replacement deadline");
    }

    #[tokio::test]
    async fn book_retirement_precedes_unsubscribe_and_rejects_delayed_recovery() {
        let ws = CoinbaseWebSocketClient::new("wss://test", TransportBackend::default(), None);
        let (commands, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        *ws.cmd_tx.write().await = commands;

        let product = Ustr::from("BTC-USD");
        let tracker = BookSyncTracker::default();
        let instrument = InstrumentId::from("BTC-USD.COINBASE");
        let now = Instant::now();
        tracker.record_subscription(instrument, now, SnapshotGate::default());
        assert!(tracker.record_snapshot(instrument, now));
        assert_eq!(tracker.mark_connection_gap(), [instrument]);
        let recovery = tracker.claim_recovery(instrument).unwrap();
        let delayed = ws.resubscribe_book(
            product,
            recovery.cancellation.child_token(),
            SnapshotGate::default(),
        );

        ws.subscribe_book(
            product,
            product,
            CancellationToken::new(),
            SnapshotGate::default(),
        )
        .unwrap();
        assert!(matches!(receiver.try_recv().unwrap(), FeedCommand::Book(_)));

        ws.unsubscribe_book(product, || {
            assert_eq!(
                receiver.try_recv().unwrap_err(),
                tokio::sync::mpsc::error::TryRecvError::Empty
            );
            tracker.remove(instrument);
        })
        .unwrap();

        let new_owner = ws
            .subscribe_book(
                product,
                product,
                CancellationToken::new(),
                SnapshotGate::default(),
            )
            .unwrap();
        assert!(new_owner.is_some());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), delayed)
                .await
                .unwrap(),
            Err(CoinbaseWsError::ChannelSend(message)) if message == "book subscription cancelled"
        ));

        for action in ["unsubscribe", "subscribe"] {
            let FeedCommand::Book(BookCommand { payloads, .. }) = receiver.try_recv().unwrap()
            else {
                panic!("Expected a book subscription command");
            };

            let [payload] = payloads.as_slice() else {
                panic!("Expected one book subscription payload");
            };

            assert_eq!(
                serde_json::from_str::<serde_json::Value>(payload.expose_secret()).unwrap(),
                serde_json::json!({"type": action, "channel": "level2", "product_ids": [product]})
            );
        }

        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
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
        assert_eq!(tracker.resync(&products, timeout, now), 1);
        let expired_at = now + timeout;
        let mut expired = tracker.claim_expired_snapshots(&products, expired_at);
        let (instrument_id, product_id, recovery) = expired.pop().unwrap();
        assert_eq!(instrument_id, id);
        assert_eq!(product_id, id.symbol.inner());
        assert!(expired.is_empty());
        assert!(tracker.record_snapshot(id, expired_at));

        let tasks = TaskGroup::new();
        spawn_recovery_task(
            instrument_id,
            product_id,
            recovery,
            ws_client.clone(),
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

    #[tokio::test]
    async fn reconnect_snapshot_monitor_replaces_only_the_expired_book() {
        let (url, mut received, server) = capture_subscription_commands().await;
        let mut ws = CoinbaseWebSocketClient::new(&url, TransportBackend::default(), None);
        ws.connect().await.unwrap();

        let tracker = BookSyncTracker::default();
        let products = Arc::new(AtomicMap::new());
        let alias = InstrumentId::from("BTC-USDC.COINBASE");
        let eth = InstrumentId::from("ETH-USD.COINBASE");
        let canonical = Ustr::from("BTC-USD");
        products.insert(alias, canonical);
        products.insert(eth, eth.symbol.inner());
        let now = Instant::now();
        let timeout = Duration::from_millis(20);

        let initial = ws
            .subscribe_book(
                canonical,
                alias.symbol.inner(),
                CancellationToken::new(),
                SnapshotGate::default(),
            )
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), initial)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(tracker.resync(&products, timeout, now), 2);
        assert!(tracker.record_snapshot(eth, now));

        let tasks = TaskGroup::new();
        spawn_recovery_monitor(
            tracker.clone(),
            ws.clone(),
            products,
            timeout,
            &tasks.spawner().unwrap(),
        );

        let wire = tokio::time::timeout(Duration::from_secs(5), async {
            [
                received.recv().await.unwrap(),
                received.recv().await.unwrap(),
                received.recv().await.unwrap(),
                received.recv().await.unwrap(),
            ]
        })
        .await
        .unwrap();

        tasks.begin_shutdown();
        tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(1))
            .await
            .unwrap();
        ws.disconnect().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(wire[0]["channel"], "heartbeats");
        assert_eq!(
            wire[1],
            serde_json::json!({"type": "subscribe", "channel": "level2", "product_ids": [canonical]})
        );
        assert_eq!(
            wire[2],
            serde_json::json!({"type": "unsubscribe", "channel": "level2", "product_ids": [canonical]})
        );
        assert_eq!(
            wire[3],
            serde_json::json!({"type": "subscribe", "channel": "level2", "product_ids": [canonical]})
        );
        assert_eq!(
            tracker.validate_update(eth, Instant::now()),
            BookSequenceOutcome::Accept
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
        resubscribe_all(&subs, &None, &tx, None, &mut AHashMap::new());

        let cmd = rx.try_recv().unwrap();
        match cmd {
            FeedCommand::Direct(HandlerCommand::Subscribe {
                channel,
                product_ids,
                payload,
            }) => {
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
        resubscribe_all(&subs, &None, &tx, None, &mut AHashMap::new());

        let cmd = rx.try_recv().unwrap();
        match cmd {
            FeedCommand::Direct(HandlerCommand::Subscribe {
                channel,
                product_ids,
                ..
            }) => {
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
        resubscribe_all(&subs, &None, &tx, None, &mut AHashMap::new());

        let cmd1 = rx.try_recv().unwrap();
        let cmd2 = rx.try_recv().unwrap();

        assert!(matches!(
            cmd1,
            FeedCommand::Direct(HandlerCommand::Subscribe { .. })
        ));
        assert!(matches!(
            cmd2,
            FeedCommand::Direct(HandlerCommand::Subscribe { .. })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_resubscribe_all_empty_subscriptions() {
        let subs = SubscriptionState::new('|');

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &tx, None, &mut AHashMap::new());

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_resubscribe_all_unknown_channel_skipped() {
        let subs = SubscriptionState::new('|');
        subs.mark_subscribe("nonexistent_channel|BTC-USD");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        resubscribe_all(&subs, &None, &tx, None, &mut AHashMap::new());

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
        resubscribe_all(&subs, &None, &tx, None, &mut AHashMap::new());

        let cmd = rx.try_recv().unwrap();
        match cmd {
            FeedCommand::Direct(HandlerCommand::Subscribe { channel, .. }) => {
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
        resubscribe_all(&subs, &None, &tx, None, &mut AHashMap::new());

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
        resubscribe_all(
            &subs,
            &None,
            &cmd_tx,
            Some(&FeedSender::Direct(out_tx)),
            &mut AHashMap::new(),
        );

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
        resubscribe_all(
            &subs,
            &bad_credential,
            &cmd_tx,
            Some(&FeedSender::Direct(out_tx)),
            &mut AHashMap::new(),
        );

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
