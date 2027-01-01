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

use std::{
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use arc_swap::{ArcSwap, ArcSwapOption};
use dashmap::DashMap;
#[cfg(test)]
use nautilus_common::live::get_runtime;
use nautilus_common::{
    cache::{InstrumentLookupError, fifo::FifoCacheMap},
    live::dst::{self, time::Instant},
};
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::{
    AtomicMap, UnixNanos, datetime::MILLISECONDS_IN_SECOND, string::secret::SecretString,
    time::get_atomic_clock_realtime,
};
use nautilus_live::{
    SocketControl,
    book::snapshot::SnapshotGate,
    task::{SharedTaskSlot, TaskGroupGuard, TaskJoinOutcome},
};
use nautilus_model::{
    data::BarType,
    enums::{OrderSide, OrderType, TimeInForce},
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    reports::OrderStatusReport,
    types::{Price, Quantity},
};
use nautilus_network::{
    ConnectionUrl, SocketStateSink,
    http::create_standard_nautilus_headers,
    mode::{ConnectionMode, ReconnectRequestOutcome},
    websocket::{
        AuthTracker, EpochMessageHandler, SubscriptionState, TransportBackend, WebSocketClient,
        WebSocketConfig, WebSocketReconnectHandle, channel_epoch_message_handler,
    },
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::{
    book::sync::BookSyncTracker,
    common::{
        consts::{HEARTBEAT_INTERVAL, HTTP_TIMEOUT, HYPERLIQUID_WS_CONNECTIONS_MAX, ws_url},
        enums::{HyperliquidBarInterval, HyperliquidEnvironment},
        parse::{
            bar_type_to_interval, derive_trigger_limit_price, determine_order_list_grouping,
            extract_error_message, extract_inner_error, extract_inner_errors,
            normalize_or_validate_wire_price, order_to_hyperliquid_request_with_optional_decimals,
            parse_outcome_symbol, time_in_force_to_hyperliquid_tif, validate_derived_price,
            validate_order_instructions, validate_order_type_instructions,
        },
    },
    config::HyperliquidBookFeed,
    http::{
        client::HyperliquidHttpClient,
        error::{Error as HyperliquidError, Result as HyperliquidResult},
        models::{
            HyperliquidExchangeAction, HyperliquidExchangeCancelByCloidRequest,
            HyperliquidExchangeCancelOrderRequest, HyperliquidExchangeGrouping,
            HyperliquidExchangeLimitParams, HyperliquidExchangeModifyOrderRequest,
            HyperliquidExchangeModifyTarget, HyperliquidExchangeOrderKind,
            HyperliquidExchangePlaceOrderRequest, HyperliquidExchangeResponse,
            HyperliquidExchangeTif, HyperliquidExchangeTpSl, HyperliquidExchangeTriggerParams,
            RESPONSE_STATUS_OK,
        },
        rate_limits::exec_action_weight,
    },
    websocket::{
        book::{
            BookStreamOptions, BookStreamRegistration, BookStreamRegistry, BookStreamRelease,
            BookStreamUse, PendingBookWrite,
        },
        enums::HyperliquidWsChannel,
        error::HyperliquidWsError,
        handler::{FeedHandler, HandlerCommand, subscription_to_key},
        messages::{
            ExecutionReport, NautilusWsMessage, PostRequest, PostResponse, PostResponsePayload,
            SubscriptionRequest,
        },
        parse::clear_invalid_trigger_price,
        post::{PostIds, PostRouter},
        rate_limits::{WebSocketRateLimits, shared_websocket_limits},
        reconciliation::{
            RECONCILIATION_SNAPSHOT_TIMEOUT, ReconciliationSnapshot, ReconciliationSubscriptions,
        },
        trades::{TradeStreamRegistry, TradeStreamUse},
    },
};

const RESPONSE_STATUS_ERR: &str = "err";

static NEXT_WEBSOCKET_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

/// FIFO bound on the cloid -> `ClientOrderId` resolution cache so missed
/// evictions self-recover (see GH-3972 cancel-replace drain path).
pub(super) const CLOID_CACHE_CAPACITY: usize = 10_000;

#[derive(Clone, Copy, Debug)]
pub(super) struct CloidMapping {
    pub(super) client_order_id: ClientOrderId,
    pub(super) reduce_only: Option<bool>,
}

/// Shared cloid -> `ClientOrderId` cache used by the WS handler.
pub(super) type CloidCache = Arc<Mutex<FifoCacheMap<Ustr, CloidMapping, CLOID_CACHE_CAPACITY>>>;

/// Represents the different data types available from asset context subscriptions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum AssetContextDataType {
    MarkPrice,
    IndexPrice,
    FundingRate,
    OpenInterest,
}

#[derive(Debug)]
struct SocketSinkGeneration(Arc<AtomicU64>);

impl SocketSinkGeneration {
    fn new() -> Self {
        Self(Arc::new(AtomicU64::new(0)))
    }

    fn advance(&self) -> u64 {
        self.0.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }

    fn counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.0)
    }
}

impl Drop for SocketSinkGeneration {
    fn drop(&mut self) {
        self.advance();
    }
}

/// Hyperliquid WebSocket client.
///
/// Orchestrates WebSocket connection and subscriptions using a command-based architecture,
/// where the inner `FeedHandler` owns the `WebSocketClient` and handles all I/O.
#[derive(Debug)]
pub struct HyperliquidWebSocketClient {
    url: ConnectionUrl,
    connection_mode: Arc<ArcSwap<AtomicU8>>,
    connection_epoch: Arc<ArcSwap<AtomicU64>>,
    reconnect_handle: Arc<ArcSwapOption<WebSocketReconnectHandle>>,
    signal: Arc<AtomicBool>,
    cmd_tx: Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>>,
    out_rx: Option<tokio::sync::mpsc::UnboundedReceiver<(NautilusWsMessage, Option<u64>)>>,
    auth_tracker: AuthTracker,
    subscriptions: SubscriptionState,
    book_feed: HyperliquidBookFeed,
    book_streams: BookStreamRegistry,
    trade_streams: TradeStreamRegistry,
    trade_stream_lock: Arc<Mutex<()>>,
    quote_streams: Arc<DashMap<Ustr, ()>>,
    skipped_expired_topics: Arc<DashMap<String, ()>>,
    instruments: Arc<AtomicMap<Ustr, InstrumentAny>>,
    cache_tx: Arc<Mutex<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>>,
    bar_types: Arc<AtomicMap<String, BarType>>,
    asset_context_subs: Arc<DashMap<Ustr, AHashSet<AssetContextDataType>>>,
    all_dex_asset_ctxs_instrument_ids: Arc<AtomicMap<Ustr, Vec<Option<InstrumentId>>>>,
    cloid_cache: CloidCache,
    post_router: Arc<PostRouter>,
    post_ids: Arc<PostIds>,
    rate_limits: Arc<WebSocketRateLimits>,
    client_id: u64,
    connection_permit: Arc<Mutex<Option<tokio::sync::OwnedSemaphorePermit>>>,
    post_timeout: Duration,
    socket_sink_generation: Arc<SocketSinkGeneration>,
    task_handle: Arc<SharedTaskSlot<()>>,
    connect_lock: Arc<tokio::sync::Mutex<()>>,
    account_id: Option<AccountId>,
    transport_backend: TransportBackend,
    connect_timeout_ms: u64,
    proxy_url: Option<SecretString>,
    socket_sink: Option<SocketStateSink>,
    socket_control: Option<SocketControl>,
}

impl Clone for HyperliquidWebSocketClient {
    fn clone(&self) -> Self {
        Self {
            url: self.url.clone(),
            connection_mode: Arc::clone(&self.connection_mode),
            connection_epoch: Arc::clone(&self.connection_epoch),
            reconnect_handle: Arc::clone(&self.reconnect_handle),
            signal: Arc::clone(&self.signal),
            cmd_tx: Arc::clone(&self.cmd_tx),
            out_rx: None,
            auth_tracker: self.auth_tracker.clone(),
            subscriptions: self.subscriptions.clone(),
            book_feed: self.book_feed,
            book_streams: self.book_streams.clone(),
            trade_streams: self.trade_streams.clone(),
            trade_stream_lock: Arc::clone(&self.trade_stream_lock),
            quote_streams: Arc::clone(&self.quote_streams),
            skipped_expired_topics: Arc::clone(&self.skipped_expired_topics),
            instruments: Arc::clone(&self.instruments),
            cache_tx: Arc::clone(&self.cache_tx),
            bar_types: Arc::clone(&self.bar_types),
            asset_context_subs: Arc::clone(&self.asset_context_subs),
            all_dex_asset_ctxs_instrument_ids: Arc::clone(&self.all_dex_asset_ctxs_instrument_ids),
            cloid_cache: Arc::clone(&self.cloid_cache),
            post_router: Arc::clone(&self.post_router),
            post_ids: Arc::clone(&self.post_ids),
            rate_limits: Arc::clone(&self.rate_limits),
            client_id: self.client_id,
            connection_permit: Arc::clone(&self.connection_permit),
            post_timeout: self.post_timeout,
            socket_sink_generation: Arc::clone(&self.socket_sink_generation),
            task_handle: Arc::clone(&self.task_handle),
            connect_lock: Arc::clone(&self.connect_lock),
            account_id: self.account_id,
            transport_backend: self.transport_backend,
            connect_timeout_ms: self.connect_timeout_ms,
            proxy_url: self.proxy_url.clone(),
            socket_sink: self.socket_sink.clone(),
            socket_control: self.socket_control.clone(),
        }
    }
}

impl HyperliquidWebSocketClient {
    /// Creates a new Hyperliquid WebSocket client without connecting.
    ///
    /// If `url` is `None`, the appropriate URL will be determined from the `environment`:
    /// - `Mainnet`: `wss://api.hyperliquid.xyz/ws`
    /// - `Testnet`: `wss://api.hyperliquid-testnet.xyz/ws`
    ///
    /// The connection will be established when `connect()` is called.
    pub fn new(
        url: Option<String>,
        environment: HyperliquidEnvironment,
        account_id: Option<AccountId>,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
    ) -> Self {
        Self::new_with_book_feed(
            url,
            environment,
            account_id,
            transport_backend,
            proxy_url,
            HyperliquidBookFeed::default(),
        )
    }

    /// Creates a client with a fixed order book source before any clones or subscriptions exist.
    pub fn new_with_book_feed(
        url: Option<String>,
        environment: HyperliquidEnvironment,
        account_id: Option<AccountId>,
        transport_backend: TransportBackend,
        proxy_url: Option<String>,
        book_feed: HyperliquidBookFeed,
    ) -> Self {
        let url = url.unwrap_or_else(|| ws_url(environment).to_string());
        let rate_limits = shared_websocket_limits(environment, &url, proxy_url.as_deref());
        let connection_mode = Arc::new(ArcSwap::new(Arc::new(AtomicU8::new(
            ConnectionMode::Closed as u8,
        ))));
        let (cmd_tx, _) = tokio::sync::mpsc::unbounded_channel();

        Self {
            url: url.into(),
            connection_mode,
            connection_epoch: Arc::new(ArcSwap::from_pointee(AtomicU64::new(0))),
            reconnect_handle: Arc::new(ArcSwapOption::empty()),
            signal: Arc::new(AtomicBool::new(false)),
            auth_tracker: AuthTracker::new(),
            subscriptions: SubscriptionState::new(':'),
            book_feed,
            book_streams: BookStreamRegistry::default(),
            trade_streams: TradeStreamRegistry::default(),
            trade_stream_lock: Arc::new(Mutex::new(())),
            quote_streams: Arc::new(DashMap::new()),
            skipped_expired_topics: Arc::new(DashMap::new()),
            instruments: Arc::new(AtomicMap::new()),
            cache_tx: Arc::new(Mutex::new(cmd_tx.clone())),
            bar_types: Arc::new(AtomicMap::new()),
            asset_context_subs: Arc::new(DashMap::new()),
            all_dex_asset_ctxs_instrument_ids: Arc::new(AtomicMap::new()),
            cloid_cache: Arc::new(Mutex::new(FifoCacheMap::new())),
            post_router: PostRouter::with_inflight(Arc::clone(&rate_limits.post_slots)),
            post_ids: Arc::new(PostIds::new(1)),
            rate_limits,
            client_id: NEXT_WEBSOCKET_CLIENT_ID.fetch_add(1, Ordering::Relaxed),
            connection_permit: Arc::new(Mutex::new(None)),
            post_timeout: HTTP_TIMEOUT,
            cmd_tx: Arc::new(tokio::sync::RwLock::new(cmd_tx)),
            out_rx: None,
            socket_sink_generation: Arc::new(SocketSinkGeneration::new()),
            task_handle: Arc::new(SharedTaskSlot::new()),
            connect_lock: Arc::new(tokio::sync::Mutex::new(())),
            account_id,
            transport_backend,
            connect_timeout_ms: 15_000,
            proxy_url: proxy_url.map(SecretString::from),
            socket_sink: None,
            socket_control: None,
        }
    }

    /// Configures socket state reporting for the underlying transport.
    #[must_use]
    pub fn with_state_sink(mut self, state_sink: SocketStateSink) -> Self {
        self.socket_sink = Some(state_sink);
        self
    }

    pub(crate) fn with_connect_timeout(mut self, timeout_secs: u64) -> Self {
        self.connect_timeout_ms = timeout_secs.saturating_mul(MILLISECONDS_IN_SECOND);
        self
    }

    /// Configures state reporting and reconnect control for the underlying transport.
    #[must_use]
    pub(crate) fn with_socket_control(mut self, control: SocketControl) -> Self {
        self.socket_control = Some(control);
        self
    }

    /// Establishes the WebSocket connection and waits for the message handler to initialize.
    pub async fn connect(&mut self) -> anyhow::Result<()> {
        let connect_lock = Arc::clone(&self.connect_lock);
        let _guard = connect_lock.lock().await;
        self.connect_locked().await
    }

    async fn connect_locked(&mut self) -> anyhow::Result<()> {
        if self.is_active() {
            log::warn!("WebSocket already connected");
            return Ok(());
        }

        if !self.task_handle.is_empty() {
            self.disconnect_locked().await?;
        }

        if self.connection_permit.lock().is_none() {
            let permit = self.reserve_connection()?;
            *self.connection_permit.lock() = Some(permit);
        }

        // A fresh socket has no venue-side subscriptions; stale book stream
        // entries must not gate the venue subscribe for re-subscriptions
        self.book_streams.clear();

        let (message_handler, raw_rx) = channel_epoch_message_handler();
        let client_result = self
            .connect_transport(
                self.connection_config(),
                message_handler,
                self.socket_control
                    .as_ref()
                    .map(SocketControl::sink)
                    .or_else(|| self.transport_state_sink()),
            )
            .await;

        let client = match client_result {
            Ok(client) => client,
            Err(e) => {
                self.connection_permit.lock().take();
                return Err(e);
            }
        };

        let reconnect_handle = client.reconnect_handle();

        if let Some(control) = &self.socket_control {
            let handle = reconnect_handle.clone();
            control.register(move || handle.request_reconnect());
        }

        // Create channels for handler communication
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
        // Declare after `cmd_rx` so cancellation invalidates the sink before dropping `client`
        let sink_generation = self.socket_sink_generation.counter();
        let sink_guard = TaskGroupGuard::new(&[], move || {
            sink_generation.fetch_add(1, Ordering::AcqRel);
        });

        self.out_rx = Some(out_rx);
        let connection_mode = client.connection_mode_atomic();
        let connection_epoch = client.connection_epoch_atomic();
        let (initialized_tx, initialized_rx) = tokio::sync::oneshot::channel();

        if let Err(e) = cmd_tx.send(HandlerCommand::SetClient {
            client,
            initialized: initialized_tx,
        }) {
            self.release_limit_reservations();
            anyhow::bail!("Failed to send SetClient command: {e}");
        }

        {
            let mut command_sender = self.cmd_tx.write().await;
            // Synchronous cache updates share the snapshot and sender handoff
            let mut cache_sender = self.cache_tx.lock();
            // Initialize handler with existing instruments
            let instruments_vec: Vec<InstrumentAny> =
                self.instruments.load().values().cloned().collect();

            if !instruments_vec.is_empty()
                && let Err(e) = cmd_tx.send(HandlerCommand::InitializeInstruments(instruments_vec))
            {
                log::error!("Failed to send InitializeInstruments: {e}");
            }

            for (coin, uses) in self.trade_streams.snapshot() {
                if let Err(e) = cmd_tx.send(HandlerCommand::UpdateTradeSubs { coin, uses }) {
                    log::error!("Failed to send UpdateTradeSubs: {e}");
                }
            }

            let all_dex_asset_ctxs_instrument_ids = self
                .all_dex_asset_ctxs_instrument_ids
                .load()
                .iter()
                .map(|(dex, instrument_ids)| (*dex, instrument_ids.clone()))
                .collect();

            if let Err(e) = cmd_tx.send(HandlerCommand::CacheAllDexAssetCtxsInstrumentIds(
                all_dex_asset_ctxs_instrument_ids,
            )) {
                log::error!("Failed to send CacheAllDexAssetCtxsInstrumentIds: {e}");
            }

            *cache_sender = cmd_tx.clone();
            *command_sender = cmd_tx.clone();
        }

        // Spawn handler task
        let signal = Arc::clone(&self.signal);
        let account_id = self.account_id;
        let subscriptions = self.subscriptions.clone();
        let book_streams = self.book_streams.clone();
        let instruments = Arc::clone(&self.instruments);
        let cloid_cache = Arc::clone(&self.cloid_cache);
        let post_router = Arc::clone(&self.post_router);
        let quote_streams = Arc::clone(&self.quote_streams);
        let trade_streams = self.trade_streams.clone();
        let asset_context_subs = Arc::clone(&self.asset_context_subs);
        let skipped_expired_topics = Arc::clone(&self.skipped_expired_topics);
        let rate_limits = Arc::clone(&self.rate_limits);
        let client_id = self.client_id;
        let connection_permit = Arc::clone(&self.connection_permit);

        if let Err(e) = self.task_handle.spawn(async move {
            let mut handler = FeedHandler::new(
                signal,
                cmd_rx,
                raw_rx,
                out_tx,
                account_id,
                subscriptions.clone(),
                cloid_cache,
                post_router,
                Arc::clone(&rate_limits),
                client_id,
                skipped_expired_topics,
            );

            let retire_expired_outcomes = |handler: &mut FeedHandler| {
                let now_ns = get_atomic_clock_realtime().get_time_ns();
                let instruments = instruments.load();

                for topic in subscriptions.all_topics() {
                    let Ok(subscription) = subscription_from_topic(&topic) else {
                        continue;
                    };

                    if !is_expired_outcome_subscription(&subscription, &instruments, now_ns) {
                        continue;
                    }

                    log::warn!("Skipping resubscription to expired HIP-4 outcome: topic={topic}");

                    handler.skip_expired(&topic);

                    // A queued subscribe registered the stream again and owns its state
                    if rate_limits.is_subscription_queued(client_id, &topic) {
                        continue;
                    }

                    match &subscription {
                        SubscriptionRequest::L2Book { coin, .. }
                        | SubscriptionRequest::L2 { coin, .. } => book_streams.remove(coin),
                        SubscriptionRequest::Bbo { coin } => {
                            quote_streams.remove(coin);
                        }
                        SubscriptionRequest::Trades { coin } => trade_streams.remove(coin),
                        SubscriptionRequest::ActiveAssetCtx { coin } => {
                            asset_context_subs.remove(coin);
                        }
                        _ => {}
                    }

                    handler.clear_stream_uses(&subscription);
                }
            };

            let resubscribe_all = async |handler: &mut FeedHandler| {
                let topics = subscriptions.all_topics();
                if topics.is_empty() {
                    log::debug!("No active subscriptions to restore after reconnection");
                    return;
                }

                log::info!(
                    "Resubscribing to {} active subscriptions after reconnection",
                    topics.len()
                );

                for topic in topics {
                    let subscription = subscription_from_topic(&topic).inspect_err(|e| {
                        log::error!(
                            "Failed to reconstruct subscription from topic: topic={topic}, {e}"
                        );
                    });

                    let Ok(mut subscription) = subscription else {
                        continue;
                    };

                    // Topic text omits the book's precision options
                    if let SubscriptionRequest::L2Book {
                        coin,
                        n_sig_figs,
                        mantissa,
                    }
                    | SubscriptionRequest::L2 {
                        coin,
                        n_sig_figs,
                        mantissa,
                    } = &mut subscription
                        && let Some(options) = book_streams.options(coin)
                    {
                        *n_sig_figs = options.n_sig_figs;
                        *mantissa = options.mantissa;
                    }

                    if !handler.replay_subscription(subscription).await {
                        break;
                    }
                }
            };

            loop {
                match handler.next().await {
                    Some(NautilusWsMessage::Reconnected) => {
                        let pending_unsubscribe = subscriptions.pending_unsubscribe_topics();
                        rate_limits.release_subscriptions(
                            client_id,
                            pending_unsubscribe.iter().map(String::as_str),
                        );
                        subscriptions.reset_after_reconnect();
                        log::info!("WebSocket reconnected");

                        // The data client reads the skipped topics when it handles `Reconnected`
                        retire_expired_outcomes(&mut handler);
                        if handler.send(NautilusWsMessage::Reconnected).is_err() {
                            if handler.is_stopped() {
                                log::debug!("Failed to send reconnect event (receiver dropped)");
                            } else {
                                log::error!("Failed to send reconnect event (receiver dropped)");
                            }
                            break;
                        }

                        resubscribe_all(&mut handler).await;
                        handler.complete_replay();
                    }
                    Some(msg) => {
                        if handler.send(msg).is_err() {
                            if handler.is_stopped() {
                                log::debug!("Failed to send message (receiver dropped)");
                            } else {
                                log::error!("Failed to send message (receiver dropped)");
                            }
                            break;
                        }
                    }
                    None => {
                        if handler.is_stopped() {
                            log::debug!("Stop signal received, ending message processing");
                            break;
                        }
                        log::warn!("WebSocket stream ended unexpectedly");
                        break;
                    }
                }
            }
            rate_limits.release_client(client_id);
            connection_permit.lock().take();
            log::debug!("Handler task completed");
        }) {
            self.out_rx = None;
            self.release_limit_reservations();
            anyhow::bail!("Failed to start Hyperliquid WebSocket handler task: {e}");
        }

        self.wait_for_initialization(initialized_rx, connection_mode, reconnect_handle)
            .await?;
        sink_guard.disarm();

        self.connection_epoch.store(connection_epoch);
        log::debug!("Hyperliquid WebSocket connected: {}", self.url.origin());

        Ok(())
    }

    pub(crate) async fn request_reconciliation_snapshot(
        &self,
        user: &str,
        dexes: &[Option<Ustr>],
    ) -> anyhow::Result<ReconciliationSnapshot> {
        let subscriptions = ReconciliationSubscriptions::new(user, dexes);
        let sink = self.reserve_reconciliation_socket(&subscriptions)?;

        let mut config = self.connection_config();
        config.reconnect_max_attempts = Some(0);
        let (handler, receiver) = channel_epoch_message_handler();
        let deadline = tokio::time::Instant::now() + RECONCILIATION_SNAPSHOT_TIMEOUT;
        let socket = tokio::time::timeout_at(
            deadline,
            self.connect_transport(config, handler, Some(sink)),
        )
        .await
        .context("timed out connecting the reconciliation WebSocket")??;
        let message_key = self.rate_limits.message_key();
        let (mut result, response) = tokio::sync::oneshot::channel();

        // Keep the socket alive for graceful disconnect if the caller is cancelled.
        dst::task::spawn(async move {
            let snapshot = tokio::select! {
                biased;
                () = result.closed() => None,
                snapshot = async {
                    tokio::time::timeout_at(
                        deadline,
                        subscriptions.collect(&socket, receiver, message_key),
                    )
                    .await
                    .context("timed out collecting Hyperliquid reconciliation snapshots")?
                } => Some(snapshot),
            };

            socket.disconnect().await;
            let stopped = socket.is_disconnected();
            drop(socket);

            if let Some(snapshot) = snapshot {
                let snapshot = if stopped {
                    snapshot
                } else {
                    Err(anyhow::anyhow!(
                        "Hyperliquid reconciliation WebSocket did not stop"
                    ))
                };

                let _ = result.send(snapshot);
            }
        });

        response
            .await
            .context("Hyperliquid reconciliation WebSocket task stopped")?
    }

    fn reserve_reconciliation_socket(
        &self,
        subscriptions: &ReconciliationSubscriptions,
    ) -> anyhow::Result<SocketStateSink> {
        let connection_slot = self.reserve_connection()?;
        let client_id = NEXT_WEBSOCKET_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        let rate_limits = Arc::clone(&self.rate_limits);
        let reservations = TaskGroupGuard::new(&[], move || {
            rate_limits.release_client(client_id);
            drop(connection_slot);
        });

        for key in subscriptions.keys() {
            self.rate_limits
                .reserve_subscription_key(client_id, key, Some(subscriptions.user()))
                .map_err(anyhow::Error::msg)?;
        }

        // The reader and writer each hold the sink until their tasks are dropped.
        Ok(SocketStateSink::new(move |_| {
            let _ = &reservations;
        }))
    }

    fn reserve_connection(&self) -> anyhow::Result<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.rate_limits.connection_slots)
            .try_acquire_owned()
            .map_err(|_| {
                anyhow::anyhow!(
                    "Hyperliquid allows at most {HYPERLIQUID_WS_CONNECTIONS_MAX} WebSocket connections per route"
                )
            })
    }

    fn connection_config(&self) -> WebSocketConfig {
        WebSocketConfig {
            url: self.url.expose().to_owned(),
            headers: create_standard_nautilus_headers(),
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(self.connect_timeout_ms),
            reconnect_delay_initial_ms: Some(250),
            reconnect_delay_max_ms: Some(5_000),
            reconnect_backoff_factor: Some(2.0),
            reconnect_jitter_ms: Some(200),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: Some(HEARTBEAT_INTERVAL.as_secs() * 3),
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: self.transport_backend,
            proxy_url: self
                .proxy_url
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        }
    }

    fn advance_socket_sink_generation(&self) -> u64 {
        self.socket_sink_generation.advance()
    }

    fn transport_state_sink(&self) -> Option<SocketStateSink> {
        let generation = self.advance_socket_sink_generation();
        let sink = self.socket_sink.clone()?;
        let active_generation = self.socket_sink_generation.counter();
        Some(sink.with_filter(move |_| active_generation.load(Ordering::Acquire) == generation))
    }

    async fn connect_transport(
        &self,
        config: WebSocketConfig,
        handler: EpochMessageHandler,
        sink: Option<SocketStateSink>,
    ) -> anyhow::Result<WebSocketClient> {
        let connection_rate_keys: Arc<[Ustr]> = Arc::from([self.rate_limits.connection_key()]);
        Ok(WebSocketClient::epoch_builder()
            .config(config)
            .epoch_handler(handler)
            .rate_limiter(Arc::clone(&self.rate_limits.messages))
            .connection_rate_limiter(Arc::clone(&self.rate_limits.connections))
            .connection_rate_keys(connection_rate_keys)
            .maybe_state_sink(sink)
            .connect()
            .await?)
    }

    async fn wait_for_initialization(
        &mut self,
        initialized: tokio::sync::oneshot::Receiver<()>,
        connection_mode: Arc<AtomicU8>,
        reconnect_handle: WebSocketReconnectHandle,
    ) -> anyhow::Result<()> {
        let setup_guard = TaskGroupGuard::new(&[], || {
            self.advance_socket_sink_generation();
            self.task_handle.abort();
            self.release_limit_reservations();
        });

        let result = tokio::time::timeout(HTTP_TIMEOUT, initialized)
            .await
            .context("Hyperliquid WebSocket handler initialization timed out")
            .and_then(|result| {
                result.context("Hyperliquid WebSocket handler stopped before initialization")
            });

        if result.is_ok() {
            self.reconnect_handle
                .store(Some(Arc::new(reconnect_handle)));
            self.connection_mode.store(connection_mode);
            setup_guard.disarm();
            return Ok(());
        }

        drop(setup_guard);
        self.out_rx = None;
        self.disconnect_locked().await?;
        result
    }

    pub fn set_post_timeout(&mut self, timeout: Duration) {
        self.post_timeout = timeout;
    }

    pub(crate) fn begin_shutdown(&self) {
        self.signal.store(true, Ordering::Relaxed);
    }

    pub(crate) fn clear_shutdown_signal(&self) {
        self.signal.store(false, Ordering::Relaxed);
    }

    /// Replaces state owned by a terminated WebSocket generation.
    ///
    /// This must run only after the handler task has stopped. Replacing the
    /// shared containers, rather than clearing them, prevents old clones or
    /// in-flight work from mutating a subsequent connection generation.
    pub(crate) fn reset_runtime_state(&mut self) {
        self.release_limit_reservations();
        self.subscriptions = SubscriptionState::new(':');
        self.book_streams = BookStreamRegistry::default();
        self.trade_streams = TradeStreamRegistry::default();
        self.trade_stream_lock = Arc::new(Mutex::new(()));
        self.quote_streams = Arc::new(DashMap::new());
        self.skipped_expired_topics = Arc::new(DashMap::new());
        self.instruments = Arc::new(AtomicMap::new());
        let (cache_tx, _) = tokio::sync::mpsc::unbounded_channel();
        self.cache_tx = Arc::new(Mutex::new(cache_tx));
        self.bar_types = Arc::new(AtomicMap::new());
        self.asset_context_subs = Arc::new(DashMap::new());
        self.all_dex_asset_ctxs_instrument_ids = Arc::new(AtomicMap::new());
        self.cloid_cache = Arc::new(Mutex::new(FifoCacheMap::new()));
        self.out_rx = None;

        if let Some(control) = &self.socket_control {
            control.deregister();
        }
        self.advance_socket_sink_generation();
        self.reconnect_handle.store(None);
        self.reconnect_handle = Arc::new(ArcSwapOption::empty());
        self.connection_mode
            .store(Arc::new(AtomicU8::new(ConnectionMode::Closed as u8)));
        self.clear_shutdown_signal();
    }

    /// Disconnects the WebSocket connection.
    pub async fn disconnect(&mut self) -> anyhow::Result<()> {
        let connect_lock = Arc::clone(&self.connect_lock);
        let _guard = connect_lock.lock().await;
        self.disconnect_locked().await
    }

    async fn disconnect_locked(&self) -> anyhow::Result<()> {
        log::debug!("Disconnecting Hyperliquid WebSocket");

        if let Some(control) = &self.socket_control {
            control.deregister();
        }
        self.advance_socket_sink_generation();
        self.reconnect_handle.store(None);
        self.signal.store(true, Ordering::Relaxed);

        if let Err(e) = self.cmd_tx.read().await.send(HandlerCommand::Disconnect) {
            log::debug!(
                "Failed to send disconnect command (handler may already be shut down): {e}"
            );
        }

        if self.task_handle.is_empty() {
            log::debug!("No task handle to await");
        } else {
            log::debug!("Waiting for task handle to complete");

            if let Some(outcome) = self
                .task_handle
                .finish(Duration::from_secs(2), Duration::from_secs(2))
                .await
            {
                match outcome {
                    TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => {}
                    TaskJoinOutcome::Failed(error) => {
                        self.release_limit_reservations();
                        anyhow::bail!("Hyperliquid WebSocket handler failed: {error}");
                    }
                    TaskJoinOutcome::Incomplete => {
                        self.release_limit_reservations();
                        anyhow::bail!("Hyperliquid WebSocket handler did not stop after abort");
                    }
                }
            }
        }
        self.release_limit_reservations();
        log::debug!("Disconnected");
        Ok(())
    }

    /// Requests a full transport reconnect.
    ///
    /// Transitions the connection from `Active` to `Reconnect`; the network
    /// layer re-establishes the socket with backoff and the handler replays all
    /// active subscriptions once reconnected. Returns `false` when the
    /// connection is not active (already reconnecting, disconnecting, or
    /// closed), leaving any in-flight transition untouched.
    pub fn request_reconnect(&self) -> bool {
        self.reconnect_handle
            .load()
            .as_deref()
            .is_some_and(|handle| handle.request_reconnect() == ReconnectRequestOutcome::Accepted)
    }

    /// Send a typed exchange action through the Hyperliquid WebSocket post API.
    ///
    /// The supplied HTTP client is used only as the canonical signer for the
    /// action envelope. The signed payload is sent over the active WebSocket
    /// connection and the response is correlated by post id.
    pub async fn post_action_exec(
        &self,
        signer: &HyperliquidHttpClient,
        action: &HyperliquidExchangeAction,
    ) -> HyperliquidResult<HyperliquidExchangeResponse> {
        self.post_action_exec_with_timeout(signer, action, self.post_timeout, None)
            .await
    }

    /// Send a typed exchange action with a caller-specified timeout and optional expiry.
    pub async fn post_action_exec_with_timeout(
        &self,
        signer: &HyperliquidHttpClient,
        action: &HyperliquidExchangeAction,
        timeout: Duration,
        expires_after: Option<u64>,
    ) -> HyperliquidResult<HyperliquidExchangeResponse> {
        self.post_action_result(signer, action, timeout, expires_after)
            .await
            .map_err(PostRequestError::into_error)
    }

    pub(crate) async fn post_action_command(
        &self,
        signer: &HyperliquidHttpClient,
        action: &HyperliquidExchangeAction,
    ) -> Result<HyperliquidExchangeResponse, PostRequestError> {
        self.post_action_result(signer, action, self.post_timeout, None)
            .await
    }

    async fn post_action_result(
        &self,
        signer: &HyperliquidHttpClient,
        action: &HyperliquidExchangeAction,
        timeout: Duration,
        expires_after: Option<u64>,
    ) -> Result<HyperliquidExchangeResponse, PostRequestError> {
        let weight = exec_action_weight(action);
        let payload = signer
            .sign_action_exec_request(action, expires_after)
            .map_err(PostRequestError::BeforeDispatch)?;
        let response = self
            .send_post_request_result(PostRequest::Action { payload }, timeout)
            .await?;

        match response.response {
            PostResponsePayload::Action { payload } => {
                let parsed = self
                    .parse_post_action_payload(&payload)
                    .map_err(PostRequestError::AfterDispatch)?;

                self.check_post_action_response(parsed)
            }
            PostResponsePayload::Error { payload } => Err(PostRequestError::AfterDispatch(
                map_post_payload_error(payload, weight),
            )),
            PostResponsePayload::Info { payload } => Err(PostRequestError::AfterDispatch(
                HyperliquidError::decode(self.post_decode_context(&payload, "unexpected_info")),
            )),
        }
    }

    /// Submit an order through the Hyperliquid WebSocket post API.
    ///
    /// The HTTP client supplies signing credentials, builder attribution, and
    /// cached instrument metadata. The action itself is sent over WebSocket.
    ///
    /// Returns an [`OrderStatusReport`] describing the venue's immediate
    /// response (`Filled` for an atomic IOC fill, `Accepted` for a resting
    /// order), or `None` when the venue deferred the order without an oid (for
    /// example a `waitingForFill` trigger child): the order stays `SUBMITTED`
    /// until the user-events stream delivers the first `OrderAccepted`.
    ///
    /// # Errors
    ///
    /// Returns an error if the order fails validation before posting, including an unsupported time in
    /// force or post-only instruction. Request failures and venue rejections also return errors.
    #[allow(
        clippy::too_many_arguments,
        reason = "matches the Python and HTTP order submit surface"
    )]
    pub async fn submit_order(
        &self,
        signer: &HyperliquidHttpClient,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        time_in_force: TimeInForce,
        price: Option<Price>,
        trigger_price: Option<Price>,
        post_only: bool,
        reduce_only: bool,
    ) -> HyperliquidResult<Option<OrderStatusReport>> {
        let symbol = instrument_id.symbol.inner();
        let asset = signer.get_asset_index_for_symbol(symbol).ok_or_else(|| {
            HyperliquidError::bad_request(format!(
                "Asset index not found for symbol: {symbol}. Ensure instruments are loaded."
            ))
        })?;
        let is_buy = matches!(order_side, OrderSide::Buy);
        let price_precision = signer.get_price_precision_for_symbol(symbol);

        let price_decimal = match price {
            Some(px) => normalize_or_validate_wire_price(
                px.as_decimal(),
                "Price",
                price_precision,
                signer.normalize_prices(),
            )
            .map_err(|e| HyperliquidError::bad_request(format!("{e}")))?,
            None if matches!(order_type, OrderType::Market) => Decimal::ZERO,
            None if matches!(
                order_type,
                OrderType::StopMarket | OrderType::MarketIfTouched
            ) =>
            {
                match trigger_price {
                    Some(tp) => {
                        let price = derive_trigger_limit_price(
                            tp.as_decimal(),
                            is_buy,
                            price_precision.unwrap_or(2),
                            signer.market_order_slippage_bps(),
                        );
                        validate_derived_price(order_type, price)
                            .map_err(|e| HyperliquidError::bad_request(e.to_string()))?;
                        price
                    }
                    None => Decimal::ZERO,
                }
            }
            None => {
                return Err(HyperliquidError::bad_request(
                    "Limit orders require a price",
                ));
            }
        };

        let size_decimal = quantity.as_decimal().normalize();
        let kind = hyperliquid_order_kind(
            order_type,
            time_in_force,
            post_only,
            trigger_price,
            signer.normalize_prices(),
            price_precision,
        )?;

        let order = HyperliquidExchangePlaceOrderRequest {
            asset,
            is_buy,
            price: price_decimal,
            size: size_decimal,
            reduce_only,
            kind,
            cloid: Some(signer.get_or_generate_client_order_id_cloid(client_order_id)),
        };

        if let Some(cloid) = order.cloid {
            self.cache_order_cloid_mapping(
                Ustr::from(&cloid.to_hex()),
                client_order_id,
                Some(reduce_only),
            );
        }
        let action = HyperliquidExchangeAction::Order {
            orders: vec![order],
            grouping: HyperliquidExchangeGrouping::Na,
            builder: signer.builder_attribution(),
        };
        let response = self.post_action_exec(signer, &action).await?;

        // Verdict first: a real rejection must still error
        ensure_ws_action_accepted(&response, "Order submission")?;

        let payload_bytes = Self::response_bytes(&response);

        let HyperliquidExchangeAction::Order { orders, .. } = action else {
            unreachable!("constructed an order action");
        };

        // Past the verdict, a build failure is local; defer to WS, never reject
        let report = signer
            .build_submit_order_report(
                instrument_id,
                client_order_id,
                order_side,
                order_type,
                quantity,
                time_in_force,
                price,
                trigger_price,
                response,
            )
            .and_then(|report| {
                report
                    .map(|report| {
                        HyperliquidHttpClient::with_submitted_prices(
                            report,
                            &orders[0],
                            price_precision,
                        )
                    })
                    .transpose()
            });

        Ok(self.resolve_submit_report(report, payload_bytes))
    }

    /// Submit multiple orders through the Hyperliquid WebSocket post API.
    ///
    /// Returns one [`OrderStatusReport`] per accepted order in submission
    /// order. Deferred trigger children of a `normalTpsl` bracket are absent
    /// from the result; they stay `SUBMITTED` until the user-events stream
    /// delivers an `OrderAccepted` with the real oid.
    ///
    /// # Errors
    ///
    /// Returns an error if any order cannot be validated or converted before posting, including
    /// orders with a display quantity, a post-only trigger limit, or a quote-denominated quantity.
    /// Only the execution client has the market data for quote-to-base conversion.
    /// Request failures and venue rejections also return errors.
    pub async fn submit_orders(
        &self,
        signer: &HyperliquidHttpClient,
        orders: &[&OrderAny],
    ) -> HyperliquidResult<Vec<OrderStatusReport>> {
        let mut hyperliquid_orders = Vec::with_capacity(orders.len());
        let mut client_order_ids = Vec::with_capacity(orders.len());

        for order in orders {
            if order.is_quote_quantity() {
                return Err(HyperliquidError::bad_request(format!(
                    "Quote-denominated quantity order {} must submit through the execution \
                     client for quote-to-base conversion",
                    order.client_order_id()
                )));
            }

            validate_order_instructions(order)
                .map_err(|e| HyperliquidError::bad_request(e.to_string()))?;
            let instrument_id = order.instrument_id();
            let symbol = instrument_id.symbol.inner();
            let asset = signer.get_asset_index_for_symbol(symbol).ok_or_else(|| {
                HyperliquidError::bad_request(format!(
                    "Asset index not found for symbol: {symbol}. Ensure instruments are loaded."
                ))
            })?;
            let price_decimals = signer.get_price_precision_for_symbol(symbol);
            let request = order_to_hyperliquid_request_with_optional_decimals(
                order,
                asset,
                price_decimals,
                signer.normalize_prices(),
                signer.market_order_slippage_bps(),
                None,
            )
            .map_err(|e| HyperliquidError::bad_request(format!("Failed to convert order: {e}")))?;

            // A market order has a zero placeholder on this path
            if order.order_type() != OrderType::Market {
                validate_derived_price(order.order_type(), request.price)
                    .map_err(|e| HyperliquidError::bad_request(e.to_string()))?;
            }

            client_order_ids.push(order.client_order_id());
            hyperliquid_orders.push(request);
        }

        for (request, client_order_id) in hyperliquid_orders.iter_mut().zip(client_order_ids) {
            let cloid = signer.get_or_generate_client_order_id_cloid(client_order_id);
            request.cloid = Some(cloid);
            self.cache_order_cloid_mapping(
                Ustr::from(&cloid.to_hex()),
                client_order_id,
                Some(request.reduce_only),
            );
        }

        let grouping =
            determine_order_list_grouping(&orders.iter().copied().cloned().collect::<Vec<_>>());
        let action = HyperliquidExchangeAction::Order {
            orders: hyperliquid_orders,
            grouping,
            builder: signer.builder_attribution(),
        };
        let response = self.post_action_exec(signer, &action).await?;

        ensure_ws_action_accepted(&response, "Order list submission")?;

        let payload_bytes = Self::response_bytes(&response);

        let HyperliquidExchangeAction::Order {
            orders: requests, ..
        } = action
        else {
            unreachable!("constructed an order action");
        };

        // Past the verdict, a build failure is local; defer to WS, never reject
        let reports = signer.build_submit_orders_reports_with_requests(
            orders,
            Some(&requests),
            grouping,
            response,
        );
        Ok(self.resolve_submit_report(reports, payload_bytes))
    }

    /// Cancel an order through the Hyperliquid WebSocket post API.
    pub async fn cancel_order(
        &self,
        signer: &HyperliquidHttpClient,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> HyperliquidResult<()> {
        let symbol = instrument_id.symbol.inner();
        let asset = signer.get_asset_index_for_symbol(symbol).ok_or_else(|| {
            HyperliquidError::bad_request(format!(
                "Asset index not found for symbol: {symbol}. Ensure instruments are loaded."
            ))
        })?;
        let action = if let Some(client_order_id) = client_order_id {
            if let Some(cloid) = signer.cached_client_order_id_cloid(&client_order_id) {
                HyperliquidExchangeAction::CancelByCloid {
                    cancels: vec![HyperliquidExchangeCancelByCloidRequest { asset, cloid }],
                    fast: None,
                }
            } else if let Some(oid) = venue_order_id {
                let oid = oid
                    .as_str()
                    .parse::<u64>()
                    .map_err(|_| HyperliquidError::bad_request("Invalid venue order ID format"))?;
                HyperliquidExchangeAction::Cancel {
                    cancels: vec![HyperliquidExchangeCancelOrderRequest { asset, oid }],
                    fast: None,
                }
            } else {
                let cloid = signer.get_or_generate_client_order_id_cloid(client_order_id);
                HyperliquidExchangeAction::CancelByCloid {
                    cancels: vec![HyperliquidExchangeCancelByCloidRequest { asset, cloid }],
                    fast: None,
                }
            }
        } else if let Some(oid) = venue_order_id {
            let oid = oid
                .as_str()
                .parse::<u64>()
                .map_err(|_| HyperliquidError::bad_request("Invalid venue order ID format"))?;
            HyperliquidExchangeAction::Cancel {
                cancels: vec![HyperliquidExchangeCancelOrderRequest { asset, oid }],
                fast: None,
            }
        } else {
            return Err(HyperliquidError::bad_request(
                "Either client_order_id or venue_order_id must be provided",
            ));
        };
        let response = self.post_action_exec(signer, &action).await?;

        ensure_ws_action_accepted(&response, "Cancel order")
    }

    /// Cancel multiple orders through one Hyperliquid WebSocket post action.
    pub async fn cancel_orders(
        &self,
        signer: &HyperliquidHttpClient,
        cancels: &[(InstrumentId, ClientOrderId, Option<VenueOrderId>)],
    ) -> HyperliquidResult<Vec<Option<String>>> {
        let mut cloid_requests = Vec::new();
        let mut cloid_indices = Vec::new();
        let mut oid_requests = Vec::new();
        let mut oid_indices = Vec::new();
        let mut results = vec![None; cancels.len()];

        for (index, (instrument_id, client_order_id, venue_order_id)) in cancels.iter().enumerate()
        {
            let symbol = instrument_id.symbol.inner();
            let Some(asset) = signer.get_asset_index_for_symbol(symbol) else {
                results[index] = Some(format!(
                    "Asset index not found for symbol: {symbol}. Ensure instruments are loaded."
                ));
                continue;
            };

            if let Some(cloid) = signer.cached_client_order_id_cloid(client_order_id) {
                cloid_requests.push(HyperliquidExchangeCancelByCloidRequest { asset, cloid });
                cloid_indices.push(index);
            } else if let Some(venue_order_id) = venue_order_id {
                match venue_order_id.as_str().parse::<u64>() {
                    Ok(oid) => {
                        oid_requests.push(HyperliquidExchangeCancelOrderRequest { asset, oid });
                        oid_indices.push(index);
                    }
                    Err(_) => {
                        results[index] = Some("Invalid venue order ID format".to_string());
                    }
                }
            } else {
                let cloid = signer.get_or_generate_client_order_id_cloid(*client_order_id);
                cloid_requests.push(HyperliquidExchangeCancelByCloidRequest { asset, cloid });
                cloid_indices.push(index);
            }
        }

        if cloid_requests.is_empty() && oid_requests.is_empty() {
            return Ok(results);
        }

        if !cloid_requests.is_empty() {
            let action = HyperliquidExchangeAction::CancelByCloid {
                cancels: cloid_requests,
                fast: None,
            };
            let errors = self
                .post_cancel_action_errors(signer, &action, cloid_indices.len())
                .await?;

            for (index, error) in cloid_indices.into_iter().zip(errors) {
                results[index] = error;
            }
        }

        if !oid_requests.is_empty() {
            let action = HyperliquidExchangeAction::Cancel {
                cancels: oid_requests,
                fast: None,
            };
            let errors = self
                .post_cancel_action_errors(signer, &action, oid_indices.len())
                .await?;

            for (index, error) in oid_indices.into_iter().zip(errors) {
                results[index] = error;
            }
        }

        Ok(results)
    }

    async fn post_cancel_action_errors(
        &self,
        signer: &HyperliquidHttpClient,
        action: &HyperliquidExchangeAction,
        request_count: usize,
    ) -> HyperliquidResult<Vec<Option<String>>> {
        match self.post_cancel_action(signer, action).await {
            Ok(response) if response.is_ok() => {
                match cancel_errors_for_requests(extract_inner_errors(&response), request_count) {
                    Ok(errors) => Ok(errors),
                    Err(e) => Ok(vec![Some(e.to_string()); request_count]),
                }
            }
            Ok(response) => Ok(self.cancel_response_errors(&response, request_count)),
            Err(e) => Err(e),
        }
    }

    async fn post_cancel_action(
        &self,
        signer: &HyperliquidHttpClient,
        action: &HyperliquidExchangeAction,
    ) -> HyperliquidResult<HyperliquidExchangeResponse> {
        let weight = exec_action_weight(action);

        let payload = signer.sign_action_exec_request(action, None)?;
        let response = self
            .send_post_request(PostRequest::Action { payload }, self.post_timeout)
            .await?;

        match response.response {
            PostResponsePayload::Action { payload } => self.parse_post_action_payload(&payload),
            PostResponsePayload::Error { payload } => Err(map_post_payload_error(payload, weight)),
            PostResponsePayload::Info { payload } => Err(HyperliquidError::decode(
                self.post_decode_context(&payload, "unexpected_info"),
            )),
        }
    }

    fn response_bytes(response: &HyperliquidExchangeResponse) -> usize {
        match response {
            HyperliquidExchangeResponse::Status { response, .. } => response.to_string().len(),
            HyperliquidExchangeResponse::Error { error } => error.len(),
        }
    }

    fn resolve_submit_report<T: Default>(
        &self,
        result: HyperliquidResult<T>,
        payload_bytes: usize,
    ) -> T {
        match result {
            Ok(report) => report,
            Err(_) => {
                log::warn!(
                    "Failed to build WebSocket submit report: class=order_status, client_id={}, payload_bytes={payload_bytes}, category=conversion; awaiting WS reconciliation",
                    self.client_id,
                );
                T::default()
            }
        }
    }

    fn parse_post_action_payload(
        &self,
        payload: &serde_json::Value,
    ) -> HyperliquidResult<HyperliquidExchangeResponse> {
        HyperliquidExchangeResponse::deserialize(payload).map_err(|e| {
            let category = format!("{:?}", e.classify());
            let context = self.post_decode_context(payload, &category);
            HyperliquidError::Serde(<serde_json::Error as serde::de::Error>::custom(context))
        })
    }

    fn check_post_action_response(
        &self,
        parsed: HyperliquidExchangeResponse,
    ) -> Result<HyperliquidExchangeResponse, PostRequestError> {
        self.check_post_status(&parsed)
            .map_err(PostRequestError::AfterDispatch)?;

        match &parsed {
            HyperliquidExchangeResponse::Status { status, response }
                if status == RESPONSE_STATUS_ERR =>
            {
                let reason = response
                    .as_str()
                    .map_or_else(|| response.to_string(), str::to_string);
                let error = HyperliquidError::bad_request(format!("API error: {reason}"));
                Err(PostRequestError::Rejected {
                    error,
                    reason: extract_error_message(&parsed),
                })
            }
            HyperliquidExchangeResponse::Error { error } => Err(PostRequestError::Rejected {
                error: HyperliquidError::bad_request(format!("API error: {error}")),
                reason: error.clone(),
            }),
            _ => Ok(parsed),
        }
    }

    fn cancel_response_errors(
        &self,
        response: &HyperliquidExchangeResponse,
        request_count: usize,
    ) -> Vec<Option<String>> {
        let reason = self
            .check_post_status(response)
            .err()
            .map_or_else(|| extract_error_message(response), |e| e.to_string());
        let reason = format!("Cancel orders failed: {reason}");
        vec![Some(reason); request_count]
    }

    fn check_post_status(&self, parsed: &HyperliquidExchangeResponse) -> HyperliquidResult<()> {
        if let HyperliquidExchangeResponse::Status { status, response } = parsed
            && status != RESPONSE_STATUS_OK
            && status != RESPONSE_STATUS_ERR
        {
            let context = self.post_decode_context(response, "unexpected_status");
            return Err(HyperliquidError::bad_request(context));
        }

        Ok(())
    }

    fn post_decode_context(&self, payload: &serde_json::Value, category: &str) -> String {
        format!(
            "Invalid WebSocket post response: class=action, client_id={}, payload_bytes={}, category={category}",
            self.client_id,
            payload.to_string().len(),
        )
    }

    /// Modify an order through the Hyperliquid WebSocket post API.
    ///
    /// # Errors
    ///
    /// Returns an error if the modify target or replacement order fails validation before posting,
    /// including an unsupported time in force or post-only instruction. Request failures and venue
    /// rejections also return errors.
    #[allow(
        clippy::too_many_arguments,
        reason = "matches the Python and HTTP order modify surface"
    )]
    pub async fn modify_order(
        &self,
        signer: &HyperliquidHttpClient,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        order_side: OrderSide,
        order_type: OrderType,
        price: Price,
        quantity: Quantity,
        trigger_price: Option<Price>,
        reduce_only: bool,
        post_only: bool,
        time_in_force: TimeInForce,
        client_order_id: Option<ClientOrderId>,
    ) -> HyperliquidResult<()> {
        let symbol = instrument_id.symbol.inner();
        let asset = signer.get_asset_index_for_symbol(symbol).ok_or_else(|| {
            HyperliquidError::bad_request(format!(
                "Asset index not found for symbol: {symbol}. Ensure instruments are loaded."
            ))
        })?;
        let oid = match client_order_id
            .as_ref()
            .and_then(|id| signer.unique_cached_client_order_id_cloid(id))
        {
            Some(cloid) => HyperliquidExchangeModifyTarget::Cloid(cloid),
            None => {
                let Some(venue_order_id) = venue_order_id.as_ref() else {
                    return Err(HyperliquidError::bad_request(
                        "venue_order_id or unique cached CLOID is required for modify",
                    ));
                };
                HyperliquidExchangeModifyTarget::from_venue_order_id(venue_order_id)
                    .map_err(|_| HyperliquidError::bad_request("Invalid venue order ID format"))?
            }
        };
        let is_buy = matches!(order_side, OrderSide::Buy);
        let price_decimals = signer.get_price_precision_for_symbol(symbol);
        let price = normalize_or_validate_wire_price(
            price.as_decimal(),
            "Price",
            price_decimals,
            signer.normalize_prices(),
        )
        .map_err(|e| HyperliquidError::bad_request(format!("{e}")))?;
        let kind = hyperliquid_order_kind(
            order_type,
            time_in_force,
            post_only,
            trigger_price,
            signer.normalize_prices(),
            price_decimals,
        )?;
        let cloid =
            client_order_id.map(|id| (id, signer.get_or_generate_client_order_id_cloid(id)));
        let order = HyperliquidExchangePlaceOrderRequest {
            asset,
            is_buy,
            price,
            size: quantity.as_decimal().normalize(),
            reduce_only,
            kind,
            cloid: cloid.map(|(_, cloid)| cloid),
        };

        if let Some((client_order_id, cloid)) = cloid {
            self.cache_order_cloid_mapping(
                Ustr::from(&cloid.to_hex()),
                client_order_id,
                Some(reduce_only),
            );
        }
        let action = HyperliquidExchangeAction::Modify {
            modify: HyperliquidExchangeModifyOrderRequest { oid, order },
        };
        let response = self.post_action_exec(signer, &action).await?;

        ensure_ws_action_accepted(&response, "Modify order")
    }

    async fn send_post_request(
        &self,
        request: PostRequest,
        timeout: Duration,
    ) -> HyperliquidResult<PostResponse> {
        self.send_post_request_result(request, timeout)
            .await
            .map_err(PostRequestError::into_error)
    }

    async fn send_post_request_result(
        &self,
        request: PostRequest,
        timeout: Duration,
    ) -> Result<PostResponse, PostRequestError> {
        let id = self.post_ids.next();
        let Some(deadline) = tokio::time::Instant::now().checked_add(timeout) else {
            return Err(PostRequestError::BeforeDispatch(HyperliquidError::Timeout));
        };

        let cancellation_token = CancellationToken::new();
        let rx = tokio::select! {
            biased;
            () = tokio::time::sleep_until(deadline) => return Err(PostRequestError::BeforeDispatch(HyperliquidError::Timeout)),
            result = self.post_router.register_with_cancellation(id, &cancellation_token) => result.map_err(PostRequestError::BeforeDispatch)?,
        };

        let _cancellation_guard = cancellation_token.drop_guard_ref();

        let send_result = {
            let cmd_tx = tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => {
                    self.cancel_post_registration(id, &cancellation_token).await;
                    return Err(PostRequestError::BeforeDispatch(HyperliquidError::Timeout));
                }
                cmd_tx = self.cmd_tx.read() => cmd_tx,
            };

            if cancellation_token.is_cancelled() || tokio::time::Instant::now() >= deadline {
                self.cancel_post_registration(id, &cancellation_token).await;
                return Err(PostRequestError::BeforeDispatch(HyperliquidError::Timeout));
            }

            cmd_tx.send(HandlerCommand::Post {
                id,
                request,
                deadline,
                cancellation_token: cancellation_token.clone(),
            })
        };

        if let Err(e) = send_result {
            self.cancel_post_registration(id, &cancellation_token).await;
            return Err(PostRequestError::BeforeDispatch(
                HyperliquidError::transport(format!("post command channel closed: {e}")),
            ));
        }

        self.await_post_response(id, rx, deadline, &cancellation_token)
            .await
            .map_err(PostRequestError::AfterDispatch)
    }

    async fn await_post_response(
        &self,
        id: u64,
        rx: tokio::sync::oneshot::Receiver<PostResponse>,
        deadline: tokio::time::Instant,
        cancellation_token: &CancellationToken,
    ) -> HyperliquidResult<PostResponse> {
        tokio::select! {
            biased;
            result = rx => match result {
                Ok(response) => Ok(response),
                Err(_closed) => {
                    self.cancel_post_registration(id, cancellation_token).await;
                    Err(HyperliquidError::transport("post response channel closed"))
                },
            },
            () = tokio::time::sleep_until(deadline) => {
                self.cancel_post_registration(id, cancellation_token).await;
                Err(HyperliquidError::Timeout)
            },
        }
    }

    async fn cancel_post_registration(&self, id: u64, cancellation_token: &CancellationToken) {
        cancellation_token.cancel();
        self.post_router
            .cancel_registration(id, cancellation_token)
            .await;
    }

    /// Returns true if the WebSocket is actively connected.
    pub fn is_active(&self) -> bool {
        let mode = self.connection_mode.load();
        mode.load(Ordering::Relaxed) == ConnectionMode::Active as u8
    }

    pub(crate) fn active_connection_epoch(&self) -> Option<u64> {
        let mode = self.connection_mode.load();
        (mode.load(Ordering::Acquire) == ConnectionMode::Active as u8)
            .then(|| self.connection_epoch.load().load(Ordering::Acquire))
    }

    /// Returns the URL of this WebSocket client.
    pub fn url(&self) -> &str {
        self.url.expose()
    }

    /// Caches multiple instruments.
    ///
    /// Clears the existing cache first, then adds all provided instruments.
    /// Instruments are keyed by their `raw_symbol` which is unique per instrument:
    /// - Perps use base currency (e.g., "BTC")
    /// - Spot uses @{`pair_index`} format (e.g., "@107") or slash format for PURR
    pub fn cache_instruments(&mut self, instruments: Vec<InstrumentAny>) {
        let mut map = AHashMap::new();

        for inst in instruments {
            let coin = inst.raw_symbol().inner();
            map.insert(coin, inst);
        }
        let count = map.len();
        let _guard = self.cache_tx.lock();
        self.instruments.store(map);
        log::debug!("Hyperliquid instrument cache initialized with {count} instruments");
    }

    /// Caches a single instrument.
    ///
    /// Any existing instrument with the same `raw_symbol` will be replaced.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        self.merge_instruments(&[instrument]);
    }

    pub(crate) fn merge_instruments(&self, instruments: &[InstrumentAny]) {
        if instruments.is_empty() {
            return;
        }

        let cmd_tx = self.cache_tx.lock();
        self.instruments.rcu(|cache| {
            for instrument in instruments {
                cache.insert(instrument.raw_symbol().inner(), instrument.clone());
            }
        });

        // Before connect() the handler isn't running; this send will fail and that's expected
        // because connect() replays the instruments via InitializeInstruments
        for instrument in instruments {
            let _ = cmd_tx.send(HandlerCommand::UpdateInstrument(instrument.clone()));
        }
    }

    /// Returns a shared reference to the instrument cache.
    #[must_use]
    pub fn instruments_cache(&self) -> Arc<AtomicMap<Ustr, InstrumentAny>> {
        self.instruments.clone()
    }

    /// Caches spot fill coin mappings for instrument lookup.
    ///
    /// Hyperliquid WebSocket fills for spot use `@{pair_index}` format (e.g., `@107`),
    /// while instruments are identified by full symbols (e.g., `HYPE-USDC-SPOT`).
    /// This mapping allows the handler to look up instruments from spot fills.
    pub fn cache_spot_fill_coins(&self, mapping: AHashMap<Ustr, Ustr>) {
        if let Ok(cmd_tx) = self.cmd_tx.try_read() {
            let _ = cmd_tx.send(HandlerCommand::CacheSpotFillCoins(mapping));
        }
    }

    /// Caches a venue CLOID to `client_order_id` mapping for order/fill resolution.
    ///
    /// This mapping allows WebSocket order status and fill reports to be resolved back to
    /// the original `client_order_id`.
    ///
    /// This writes directly to a shared cache that the handler reads from, avoiding any
    /// race conditions between caching and WebSocket message processing.
    pub fn cache_cloid_mapping(&self, cloid: Ustr, client_order_id: ClientOrderId) {
        self.cache_order_cloid_mapping(cloid, client_order_id, None);
    }

    pub(crate) fn cache_order_cloid_mapping(
        &self,
        cloid: Ustr,
        client_order_id: ClientOrderId,
        reduce_only: Option<bool>,
    ) {
        log::debug!("Caching cloid mapping: {cloid} -> {client_order_id}");
        let mut cache = self.cloid_cache.lock();
        let reduce_only = reduce_only.or_else(|| {
            cache
                .get(&cloid)
                .filter(|entry| entry.client_order_id == client_order_id)
                .and_then(|entry| entry.reduce_only)
        });

        cache.insert(
            cloid,
            CloidMapping {
                client_order_id,
                reduce_only,
            },
        );
    }

    /// Removes a cloid mapping from the cache.
    ///
    /// Called on terminal order state. The cache is FIFO-bounded so missed
    /// removals self-evict (see GH-3972 cancel-replace drain).
    pub fn remove_cloid_mapping(&self, cloid: &Ustr) {
        if self.cloid_cache.lock().remove(cloid).is_some() {
            log::debug!("Removed cloid mapping: {cloid}");
        }
    }

    /// Clears all cloid mappings from the cache.
    ///
    /// Useful for cleanup during reconnection or shutdown.
    pub fn clear_cloid_cache(&self) {
        let mut cache = self.cloid_cache.lock();
        let count = cache.len();
        cache.clear();

        if count > 0 {
            log::debug!("Cleared {count} cloid mappings from cache");
        }
    }

    /// Returns the number of cloid mappings in the cache.
    #[must_use]
    pub fn cloid_cache_len(&self) -> usize {
        self.cloid_cache.lock().len()
    }

    /// Looks up a `client_order_id` by its venue CLOID.
    ///
    /// Returns `Some(ClientOrderId)` if the mapping exists, `None` otherwise.
    #[must_use]
    pub fn get_cloid_mapping(&self, cloid: &Ustr) -> Option<ClientOrderId> {
        self.cloid_cache
            .lock()
            .get(cloid)
            .map(|entry| entry.client_order_id)
    }

    /// Gets an instrument from the cache by ID.
    ///
    /// Searches the cache for a matching instrument ID.
    pub fn get_instrument(&self, id: &InstrumentId) -> Option<InstrumentAny> {
        self.instruments
            .load()
            .values()
            .find(|inst| inst.id() == *id)
            .cloned()
    }

    /// Gets an instrument from the cache by `raw_symbol` (coin).
    pub fn get_instrument_by_symbol(&self, symbol: &Ustr) -> Option<InstrumentAny> {
        self.instruments.get_cloned(symbol)
    }

    /// Returns the count of confirmed subscriptions.
    pub fn subscription_count(&self) -> usize {
        self.subscriptions.len()
    }

    pub(crate) fn is_skipped_expired_book(&self, instrument_id: &InstrumentId) -> bool {
        self.get_instrument(instrument_id)
            .is_some_and(|instrument| {
                let coin = instrument.raw_symbol().inner();
                let subscription = self.book_subscription(coin, BookStreamOptions::default());
                let topic = subscription_to_key(&subscription);

                // A new subscription can register the stream before its write clears the topic
                self.skipped_expired_topics.contains_key(&topic)
                    && self.book_streams.options(&coin).is_none()
            })
    }

    pub(crate) fn is_skipped_expired_quote(&self, instrument_id: &InstrumentId) -> bool {
        self.get_instrument(instrument_id)
            .is_some_and(|instrument| {
                let coin = instrument.raw_symbol().inner();
                let topic = subscription_to_key(&SubscriptionRequest::Bbo { coin });
                self.skipped_expired_topics.contains_key(&topic)
                    && !self.quote_streams.contains_key(&coin)
            })
    }

    pub(crate) async fn wait_for_subscriptions_confirmed(
        &self,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        tokio::time::timeout(timeout, async {
            while !self.subscriptions.pending_subscribe_topics().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Subscriptions still pending after {timeout:?}: {:?}",
                self.subscriptions.pending_subscribe_topics()
            )
        })
    }

    /// Gets a bar type from the cache by coin and interval.
    ///
    /// This looks up the subscription key created when subscribing to bars.
    pub fn get_bar_type(&self, coin: &str, interval: &str) -> Option<BarType> {
        // Use canonical key format matching subscribe_bars
        let key = format!("candle:{coin}:{interval}");
        self.bar_types.load().get(&key).copied()
    }

    /// Subscribe to L2 order book for an instrument.
    pub async fn subscribe_book(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.subscribe_book_with_options(instrument_id, None, None)
            .await
    }

    /// Subscribe to L2 order book with optional `nSigFigs` / `mantissa`
    /// precision controls passed through to the configured venue book stream.
    ///
    /// One venue book stream per coin is shared with depth snapshots;
    /// the first logical use opens the stream and its options win. Requesting
    /// different options while the stream is active logs a warning.
    pub async fn subscribe_book_with_options(
        &self,
        instrument_id: InstrumentId,
        n_sig_figs: Option<u32>,
        mantissa: Option<u32>,
    ) -> anyhow::Result<()> {
        self.subscribe_book_stream(instrument_id, BookStreamUse::Deltas, n_sig_figs, mantissa)
            .await
    }

    /// Subscribes the coin's book stream for order book deltas, opening `gate` once the
    /// subscription is written.
    ///
    /// A stream already open for depth snapshots is replaced so the book starts from a fresh
    /// snapshot. Returns without registering when `cancel` has already fired, and stops waiting
    /// once it fires; a queued write still completes so the venue matches the registry.
    pub(crate) async fn subscribe_book_gated(
        &self,
        instrument_id: InstrumentId,
        n_sig_figs: Option<u32>,
        mantissa: Option<u32>,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> Result<(), HyperliquidWsError> {
        let Some(instrument) = self.get_instrument(&instrument_id) else {
            let message = InstrumentLookupError::not_found(instrument_id).to_string();
            return Err(HyperliquidWsError::ClientError(message));
        };

        let coin = instrument.raw_symbol().inner();
        let cmd_tx = self.cmd_tx.read().await;

        if cancel.is_cancelled() {
            return Ok(());
        }

        cmd_tx
            .send(HandlerCommand::UpdateInstrument(instrument))
            .map_err(|e| HyperliquidWsError::ChannelSend(e.to_string()))?;

        let registration =
            self.register_book_stream(coin, BookStreamUse::Deltas, n_sig_figs, mantissa);

        let subscription = self.book_subscription(coin, registration.options);
        let write = match self.enqueue_book_write(
            &cmd_tx,
            subscription,
            !registration.subscribe,
            cancel,
            gate,
        ) {
            Ok(write) => write,
            Err(e) => {
                if registration.new_use {
                    self.book_streams.release(&coin, BookStreamUse::Deltas);
                }

                return Err(e);
            }
        };

        drop(cmd_tx);
        write.wait().await
    }

    /// Registers a compact consumer and queues a gated write when it needs a fresh snapshot.
    pub(crate) async fn subscribe_compact_book(
        &self,
        instrument_id: InstrumentId,
        stream_use: BookStreamUse,
        options: BookStreamOptions,
        publication: CancellationToken,
        book_sync: &BookSyncTracker,
    ) -> anyhow::Result<Option<PendingBookWrite>> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();
        let cmd_tx = self.cmd_tx.write().await;

        if publication.is_cancelled() {
            return Ok(None);
        }

        cmd_tx
            .send(HandlerCommand::UpdateInstrument(instrument))
            .map_err(|e| anyhow::anyhow!("Failed to send UpdateInstrument command: {e}"))?;

        if stream_use == BookStreamUse::Depth {
            cmd_tx.send(HandlerCommand::SetDepthSub {
                coin,
                subscribed: true,
            })?;
        }

        let registration =
            self.register_book_stream(coin, stream_use, options.n_sig_figs, options.mantissa);
        let subscription = self.book_subscription(coin, registration.options);

        match book_sync.register_compact(
            instrument_id,
            stream_use,
            registration,
            publication,
            Instant::now(),
            |cancel, gate| {
                self.enqueue_book_write(
                    &cmd_tx,
                    subscription,
                    !registration.subscribe,
                    cancel,
                    gate,
                )
            },
        ) {
            Ok(write) => Ok(write),
            Err(e) => {
                self.book_streams.release(&coin, stream_use);

                if stream_use == BookStreamUse::Depth {
                    let _ = cmd_tx.send(HandlerCommand::SetDepthSub {
                        coin,
                        subscribed: false,
                    });
                }

                Err(e.into())
            }
        }
    }

    /// Releases a compact consumer under the same command lock that admits replacements.
    pub(crate) async fn unsubscribe_compact_book(
        &self,
        instrument_id: InstrumentId,
        stream_use: BookStreamUse,
        book_sync: &BookSyncTracker,
    ) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();
        let cmd_tx = self.cmd_tx.write().await;

        if self.book_streams.options(&coin).is_none() {
            book_sync.release_compact(
                instrument_id,
                stream_use,
                BookStreamRelease::Unsubscribe(BookStreamOptions::default()),
            );
            return Ok(());
        }

        let release = self.book_streams.release(&coin, stream_use);
        book_sync.release_compact(instrument_id, stream_use, release);

        if stream_use == BookStreamUse::Depth {
            cmd_tx.send(HandlerCommand::SetDepthSub {
                coin,
                subscribed: false,
            })?;
        }

        if let BookStreamRelease::Unsubscribe(options) = release {
            self.send_unsubscription(&cmd_tx, self.book_subscription(coin, options))?;
        }

        Ok(())
    }

    /// Subscribe to order book depth-10 snapshots.
    ///
    /// Reuses the same venue book subscription as
    /// [`Self::subscribe_book`] and flags the handler to additionally publish
    /// native depth snapshots for this coin.
    pub async fn subscribe_book_depth(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.subscribe_book_depth_with_options(instrument_id, None, None)
            .await
    }

    /// Subscribe to depth-10 snapshots with optional `nSigFigs` /
    /// `mantissa` precision controls.
    ///
    /// Shares the coin's book stream with deltas subscribers; the first
    /// logical use opens the stream and its options win. Requesting different
    /// options while the stream is active logs a warning.
    pub async fn subscribe_book_depth_with_options(
        &self,
        instrument_id: InstrumentId,
        n_sig_figs: Option<u32>,
        mantissa: Option<u32>,
    ) -> anyhow::Result<()> {
        self.subscribe_book_stream(instrument_id, BookStreamUse::Depth, n_sig_figs, mantissa)
            .await
    }

    /// Unsubscribe from order book depth-10 snapshots.
    ///
    /// Clears the depth emission flag and tears down the underlying
    /// book stream unless active deltas subscribers still need it.
    pub async fn unsubscribe_book_depth(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.unsubscribe_book_stream(instrument_id, BookStreamUse::Depth)
            .await
    }

    /// Subscribe to best bid/offer (BBO) quotes for an instrument.
    pub async fn subscribe_quotes(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();

        let cmd_tx = self.cmd_tx.read().await;
        self.quote_streams.insert(coin, ());

        // Update the handler's coin→instrument mapping for this subscription
        if let Err(e) = cmd_tx.send(HandlerCommand::UpdateInstrument(instrument.clone())) {
            self.quote_streams.remove(&coin);
            anyhow::bail!("Failed to send UpdateInstrument command: {e}");
        }

        let subscription = SubscriptionRequest::Bbo { coin };

        if let Err(e) = self.send_subscription(&cmd_tx, subscription) {
            self.quote_streams.remove(&coin);
            return Err(e);
        }
        Ok(())
    }

    /// Subscribe to all mid prices across markets.
    pub async fn subscribe_all_mids(&self) -> anyhow::Result<()> {
        self.subscribe_all_mids_with_dex(None).await
    }

    /// Subscribe to aggregate asset contexts across all perp dexes.
    pub async fn subscribe_all_dexs_asset_ctxs(&self) -> anyhow::Result<()> {
        self.send_subscription(
            &*self.cmd_tx.read().await,
            SubscriptionRequest::AllDexsAssetCtxs,
        )?;
        Ok(())
    }

    /// Subscribe to all mid prices across markets, optionally scoped to a specific dex.
    pub async fn subscribe_all_mids_with_dex(&self, dex: Option<&str>) -> anyhow::Result<()> {
        let cmd_tx = self.cmd_tx.read().await;

        let subscription = SubscriptionRequest::AllMids {
            dex: dex.map(ToString::to_string),
        };

        self.send_subscription(&cmd_tx, subscription)?;
        Ok(())
    }

    /// Unsubscribe from all mid prices across markets.
    pub async fn unsubscribe_all_mids(&self) -> anyhow::Result<()> {
        self.unsubscribe_all_mids_with_dex(None).await
    }

    /// Unsubscribe from aggregate asset contexts across all perp dexes.
    pub async fn unsubscribe_all_dexs_asset_ctxs(&self) -> anyhow::Result<()> {
        self.send_unsubscription(
            &*self.cmd_tx.read().await,
            SubscriptionRequest::AllDexsAssetCtxs,
        )?;
        Ok(())
    }

    /// Unsubscribe from all mid prices across markets, optionally scoped to a specific dex.
    pub async fn unsubscribe_all_mids_with_dex(&self, dex: Option<&str>) -> anyhow::Result<()> {
        let cmd_tx = self.cmd_tx.read().await;

        let subscription = SubscriptionRequest::AllMids {
            dex: dex.map(ToString::to_string),
        };

        self.send_unsubscription(&cmd_tx, subscription)?;
        Ok(())
    }

    /// Subscribe to trades for an instrument.
    pub async fn subscribe_trades(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.subscribe_trade_stream(instrument_id, TradeStreamUse::Ticks)
            .await
    }

    /// Subscribe to complete public trades for an instrument.
    pub async fn subscribe_public_trades(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.subscribe_trade_stream(instrument_id, TradeStreamUse::PublicTrades)
            .await
    }

    async fn subscribe_trade_stream(
        &self,
        instrument_id: InstrumentId,
        stream_use: TradeStreamUse,
    ) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();

        let cmd_tx = self.cmd_tx.read().await;

        // Update the handler's coin→instrument mapping for this subscription
        cmd_tx
            .send(HandlerCommand::UpdateInstrument(instrument.clone()))
            .map_err(|e| anyhow::anyhow!("Failed to send UpdateInstrument command: {e}"))?;

        // Keep registry mutations and their handler commands ordered across
        // concurrent generic/custom subscriptions for the same coin.
        let _trade_stream_guard = self.trade_stream_lock.lock();
        let registration = self.trade_streams.register(coin, stream_use);
        cmd_tx
            .send(HandlerCommand::UpdateTradeSubs {
                coin,
                uses: registration.uses,
            })
            .map_err(|e| anyhow::anyhow!("Failed to send UpdateTradeSubs command: {e}"))?;

        if registration.subscribe
            && let Err(e) = self.send_subscription(&cmd_tx, SubscriptionRequest::Trades { coin })
        {
            let rollback = self.trade_streams.release(&coin, stream_use);
            let _ = cmd_tx.send(HandlerCommand::UpdateTradeSubs {
                coin,
                uses: rollback.uses,
            });
            return Err(e);
        }
        Ok(())
    }

    /// Subscribe to mark price updates for an instrument.
    pub async fn subscribe_mark_prices(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.subscribe_asset_context_data(instrument_id, AssetContextDataType::MarkPrice)
            .await
    }

    /// Subscribe to index/oracle price updates for an instrument.
    pub async fn subscribe_index_prices(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.subscribe_asset_context_data(instrument_id, AssetContextDataType::IndexPrice)
            .await
    }

    /// Subscribe to candle/bar data for a specific coin and interval.
    pub async fn subscribe_bars(&self, bar_type: BarType) -> anyhow::Result<()> {
        let instrument_id = bar_type.instrument_id();
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();
        let interval = bar_type_to_interval(&bar_type)?;
        let subscription = SubscriptionRequest::Candle { coin, interval };

        // Cache the bar type for parsing using canonical key
        let key = format!("candle:{coin}:{interval}");
        self.bar_types.insert(key.clone(), bar_type);

        let cmd_tx = self.cmd_tx.read().await;

        cmd_tx
            .send(HandlerCommand::UpdateInstrument(instrument.clone()))
            .map_err(|e| anyhow::anyhow!("Failed to send UpdateInstrument command: {e}"))?;

        cmd_tx
            .send(HandlerCommand::AddBarType {
                key: key.clone(),
                bar_type,
            })
            .map_err(|e| anyhow::anyhow!("Failed to send AddBarType command: {e}"))?;

        if let Err(e) = self.send_subscription(&cmd_tx, subscription) {
            self.bar_types.remove(&key);
            let _ = cmd_tx.send(HandlerCommand::RemoveBarType { key });
            return Err(e);
        }
        Ok(())
    }

    /// Subscribe to funding rate updates for an instrument.
    pub async fn subscribe_funding_rates(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.subscribe_asset_context_data(instrument_id, AssetContextDataType::FundingRate)
            .await
    }

    /// Subscribe to open interest updates for an instrument.
    pub async fn subscribe_open_interest(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.subscribe_asset_context_data(instrument_id, AssetContextDataType::OpenInterest)
            .await
    }

    /// Subscribe to order updates for a specific user address.
    pub async fn subscribe_order_updates(&self, user: &str) -> anyhow::Result<()> {
        let subscription = SubscriptionRequest::OrderUpdates {
            user: user.to_string(),
        };
        self.send_subscription(&*self.cmd_tx.read().await, subscription)?;
        Ok(())
    }

    /// Subscribe to user events (fills, funding, liquidations) for a specific user address.
    pub async fn subscribe_user_events(&self, user: &str) -> anyhow::Result<()> {
        let subscription = SubscriptionRequest::UserEvents {
            user: user.to_string(),
        };
        self.send_subscription(&*self.cmd_tx.read().await, subscription)?;
        Ok(())
    }

    /// Subscribes to perp account state and spot balances for a user address.
    pub(crate) async fn subscribe_account_state(
        &self,
        user: &str,
        is_portfolio_margin: bool,
    ) -> anyhow::Result<()> {
        let cmd_tx = self.cmd_tx.read().await;
        self.send_subscription(
            &cmd_tx,
            SubscriptionRequest::ClearinghouseState {
                user: user.to_string(),
            },
        )?;

        self.send_subscription(
            &cmd_tx,
            SubscriptionRequest::SpotState {
                user: user.to_string(),
                is_portfolio_margin,
            },
        )?;

        Ok(())
    }

    /// Subscribe to user fills for a specific user address.
    ///
    /// Note: This channel is redundant with `userEvents` which already includes fills.
    /// Prefer using `subscribe_user_events` or `subscribe_all_user_channels` instead.
    pub async fn subscribe_user_fills(&self, user: &str) -> anyhow::Result<()> {
        let subscription = SubscriptionRequest::UserFills {
            user: user.to_string(),
            aggregate_by_time: None,
        };
        self.send_subscription(&*self.cmd_tx.read().await, subscription)?;
        Ok(())
    }

    /// Subscribe to all user channels (order updates + user events) for convenience.
    ///
    /// Note: `userEvents` already includes fills, so we don't subscribe to `userFills`
    /// separately to avoid duplicate fill messages.
    ///
    /// This does **not** include opt-in TWAP custom-data channels
    /// (`userTwapHistory` / `userTwapSliceFills`).
    pub async fn subscribe_all_user_channels(&self, user: &str) -> anyhow::Result<()> {
        self.subscribe_order_updates(user).await?;
        self.subscribe_user_events(user).await?;
        Ok(())
    }

    /// Subscribe to TWAP history for a user address (`userTwapHistory`).
    ///
    /// Opt-in custom data. The address need not be the adapter trading account.
    pub async fn subscribe_user_twap_history(&self, user: &str) -> anyhow::Result<()> {
        let subscription = SubscriptionRequest::UserTwapHistory {
            user: user.to_string(),
        };
        self.send_subscription(&*self.cmd_tx.read().await, subscription)?;
        Ok(())
    }

    /// Unsubscribe from TWAP history for a user address.
    pub async fn unsubscribe_user_twap_history(&self, user: &str) -> anyhow::Result<()> {
        let subscription = SubscriptionRequest::UserTwapHistory {
            user: user.to_string(),
        };
        self.send_unsubscription(&*self.cmd_tx.read().await, subscription)?;
        Ok(())
    }

    /// Subscribe to TWAP slice fills for a user address (`userTwapSliceFills`).
    ///
    /// Opt-in custom data. The address need not be the adapter trading account.
    pub async fn subscribe_user_twap_slice_fills(&self, user: &str) -> anyhow::Result<()> {
        let subscription = SubscriptionRequest::UserTwapSliceFills {
            user: user.to_string(),
        };
        self.send_subscription(&*self.cmd_tx.read().await, subscription)?;
        Ok(())
    }

    /// Unsubscribe from TWAP slice fills for a user address.
    pub async fn unsubscribe_user_twap_slice_fills(&self, user: &str) -> anyhow::Result<()> {
        let subscription = SubscriptionRequest::UserTwapSliceFills {
            user: user.to_string(),
        };
        self.send_unsubscription(&*self.cmd_tx.read().await, subscription)?;
        Ok(())
    }

    /// Unsubscribe from L2 order book for an instrument.
    ///
    /// Tears down the venue book stream unless active depth subscribers
    /// still need it.
    pub async fn unsubscribe_book(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.unsubscribe_book_stream(instrument_id, BookStreamUse::Deltas)
            .await
    }

    /// Resubscribes the venue book stream for an instrument in place.
    ///
    /// Sends an unsubscribe immediately followed by a subscribe, both echoing
    /// the stream's original precision options (the venue matches unsubscribes
    /// by full payload). Registry state is left untouched so the logical
    /// deltas/depth uses and first-wins options survive the cycle. Used by
    /// stale-stream recovery, where a plain subscribe would be gated off by
    /// the existing registry entry.
    pub async fn resubscribe_book(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();

        // Serialize the registry check with local book commands
        let cmd_tx = self.cmd_tx.write().await;

        let Some(options) = self.book_streams.options(&coin) else {
            log::debug!("Skipping book resubscribe for {coin}: stream no longer registered");
            return Ok(());
        };

        let subscription = self.book_subscription(coin, options);

        self.send_stream_resubscribe(&cmd_tx, subscription)
    }

    /// Replaces the coin's book subscription to request a fresh snapshot, opening `gate`
    /// once the subscription is written.
    ///
    /// Echoes the stream's original precision options and leaves registry state untouched, as
    /// [`Self::resubscribe_book`] does.
    pub(crate) async fn resubscribe_book_gated(
        &self,
        instrument_id: InstrumentId,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> Result<(), HyperliquidWsError> {
        let Some(instrument) = self.get_instrument(&instrument_id) else {
            let message = InstrumentLookupError::not_found(instrument_id).to_string();
            return Err(HyperliquidWsError::ClientError(message));
        };

        let coin = instrument.raw_symbol().inner();

        // Serialize the registry check with local book commands
        let cmd_tx = self.cmd_tx.write().await;

        if cancel.is_cancelled() {
            return Err(HyperliquidWsError::ClientError(
                "Book recovery canceled".to_string(),
            ));
        }

        let Some(options) = self.book_streams.options(&coin) else {
            return Err(HyperliquidWsError::ClientError(format!(
                "Book stream for {coin} is no longer registered"
            )));
        };

        let subscription = self.book_subscription(coin, options);

        let write = self.enqueue_book_write(&cmd_tx, subscription, true, cancel, gate)?;

        drop(cmd_tx);

        write
            .completion
            .await
            .map_err(|e| HyperliquidWsError::ChannelSend(e.to_string()))?
    }

    fn enqueue_book_write(
        &self,
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        subscription: SubscriptionRequest,
        replace: bool,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> Result<PendingBookWrite, HyperliquidWsError> {
        let (completion, receiver) = tokio::sync::oneshot::channel();
        let write_cancel = cancel.clone();
        let write = |subscription| HandlerCommand::WriteBook {
            subscription,
            replace,
            cancel: write_cancel,
            gate,
            completion,
        };

        if replace {
            cmd_tx
                .send(write(subscription))
                .map_err(|e| HyperliquidWsError::ChannelSend(e.to_string()))?;
        } else {
            self.send_reserved_command(subscription, |subscription| {
                cmd_tx
                    .send(write(subscription))
                    .map_err(|_| tokio::sync::mpsc::error::SendError(()))
            })
            .map_err(|e| HyperliquidWsError::ChannelSend(e.to_string()))?;
        }

        Ok(PendingBookWrite {
            cancel,
            completion: receiver,
        })
    }

    fn book_subscription(&self, coin: Ustr, options: BookStreamOptions) -> SubscriptionRequest {
        let BookStreamOptions {
            n_sig_figs,
            mantissa,
        } = options;

        match self.book_feed {
            HyperliquidBookFeed::L2Book => SubscriptionRequest::L2Book {
                coin,
                n_sig_figs,
                mantissa,
            },
            HyperliquidBookFeed::L2 => SubscriptionRequest::L2 {
                coin,
                n_sig_figs,
                mantissa,
            },
        }
    }

    async fn subscribe_book_stream(
        &self,
        instrument_id: InstrumentId,
        stream_use: BookStreamUse,
        n_sig_figs: Option<u32>,
        mantissa: Option<u32>,
    ) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();

        // Keep registry changes and their queued commands in the same order
        let cmd_tx = self.cmd_tx.write().await;
        cmd_tx
            .send(HandlerCommand::UpdateInstrument(instrument))
            .map_err(|e| anyhow::anyhow!("Failed to send UpdateInstrument command: {e}"))?;

        let registration = self.register_book_stream(coin, stream_use, n_sig_figs, mantissa);

        let enable_depth = || {
            if stream_use == BookStreamUse::Depth {
                cmd_tx
                    .send(HandlerCommand::SetDepthSub {
                        coin,
                        subscribed: true,
                    })
                    .map_err(|_| tokio::sync::mpsc::error::SendError(()))?;
            }

            Ok(())
        };

        let result = if registration.subscribe {
            let subscription = self.book_subscription(coin, registration.options);
            self.send_reserved_command(subscription, |subscription| {
                enable_depth()?;
                cmd_tx
                    .send(HandlerCommand::Subscribe {
                        subscriptions: vec![subscription],
                    })
                    .map_err(|_| tokio::sync::mpsc::error::SendError(()))
            })
        } else {
            enable_depth().map_err(|e| anyhow::anyhow!("Failed to send SetDepthSub command: {e}"))
        };

        if result.is_err() && registration.new_use {
            self.book_streams.release(&coin, stream_use);
        }

        result
    }

    fn register_book_stream(
        &self,
        coin: Ustr,
        stream_use: BookStreamUse,
        n_sig_figs: Option<u32>,
        mantissa: Option<u32>,
    ) -> BookStreamRegistration {
        let registration = self.book_streams.register(
            coin,
            stream_use,
            BookStreamOptions {
                n_sig_figs,
                mantissa,
            },
        );

        if registration.options_mismatch {
            log::warn!(
                "Requested book options for {coin} (n_sig_figs={n_sig_figs:?}, mantissa={mantissa:?}) \
                differ from the active stream ({:?}), keeping active options",
                registration.options,
            );
        }

        registration
    }

    async fn unsubscribe_book_stream(
        &self,
        instrument_id: InstrumentId,
        stream_use: BookStreamUse,
    ) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();
        let cmd_tx = self.cmd_tx.write().await;
        if stream_use == BookStreamUse::Depth {
            cmd_tx
                .send(HandlerCommand::SetDepthSub {
                    coin,
                    subscribed: false,
                })
                .map_err(|e| anyhow::anyhow!("Failed to send SetDepthSub command: {e}"))?;
        }

        match self.book_streams.release(&coin, stream_use) {
            BookStreamRelease::Unsubscribe(options) => {
                let subscription = self.book_subscription(coin, options);

                self.send_unsubscription(&cmd_tx, subscription)?;
            }
            BookStreamRelease::Retained => {
                let remaining_use = match stream_use {
                    BookStreamUse::Deltas => "depth",
                    BookStreamUse::Depth => "deltas",
                };
                log::debug!("Keeping shared book stream for {coin}: {remaining_use} use remains");
            }
        }
        Ok(())
    }

    /// Unsubscribe from quote ticks for an instrument.
    pub async fn unsubscribe_quotes(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();

        let subscription = SubscriptionRequest::Bbo { coin };
        let cmd_tx = self.cmd_tx.read().await;

        self.quote_streams.remove(&coin);

        self.send_unsubscription(&cmd_tx, subscription)?;
        Ok(())
    }

    /// Resubscribes the venue `bbo` stream for an instrument in place
    /// (unsubscribe immediately followed by subscribe). Used by stale-stream
    /// recovery.
    pub async fn resubscribe_quotes(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();

        // Keep the registration check atomic with the resubscribe pair
        let cmd_tx = self.cmd_tx.write().await;

        if !self.quote_streams.contains_key(&coin) {
            log::debug!("Skipping bbo resubscribe for {coin}: stream no longer registered");
            return Ok(());
        }

        self.send_stream_resubscribe(&cmd_tx, SubscriptionRequest::Bbo { coin })
    }

    fn send_stream_resubscribe(
        &self,
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        subscription: SubscriptionRequest,
    ) -> anyhow::Result<()> {
        cmd_tx
            .send(HandlerCommand::Resubscribe { subscription })
            .map_err(|e| anyhow::anyhow!("Failed to send resubscribe command: {e}"))
    }

    /// Unsubscribe from trades for an instrument.
    pub async fn unsubscribe_trades(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.unsubscribe_trade_stream(instrument_id, TradeStreamUse::Ticks)
            .await
    }

    /// Unsubscribe from complete public trades for an instrument.
    pub async fn unsubscribe_public_trades(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        self.unsubscribe_trade_stream(instrument_id, TradeStreamUse::PublicTrades)
            .await
    }

    async fn unsubscribe_trade_stream(
        &self,
        instrument_id: InstrumentId,
        stream_use: TradeStreamUse,
    ) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();

        let cmd_tx = self.cmd_tx.read().await;
        // Keep registry mutations and their handler commands ordered across
        // concurrent generic/custom unsubscriptions for the same coin.
        let _trade_stream_guard = self.trade_stream_lock.lock();
        let release = self.trade_streams.release(&coin, stream_use);
        cmd_tx
            .send(HandlerCommand::UpdateTradeSubs {
                coin,
                uses: release.uses,
            })
            .map_err(|e| anyhow::anyhow!("Failed to send UpdateTradeSubs command: {e}"))?;

        if release.unsubscribe {
            self.send_unsubscription(&cmd_tx, SubscriptionRequest::Trades { coin })?;
        }
        Ok(())
    }

    /// Unsubscribe from mark price updates for an instrument.
    pub async fn unsubscribe_mark_prices(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        self.unsubscribe_asset_context_data(instrument_id, AssetContextDataType::MarkPrice)
            .await
    }

    /// Unsubscribe from index/oracle price updates for an instrument.
    pub async fn unsubscribe_index_prices(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        self.unsubscribe_asset_context_data(instrument_id, AssetContextDataType::IndexPrice)
            .await
    }

    /// Unsubscribe from candle/bar data.
    pub async fn unsubscribe_bars(&self, bar_type: BarType) -> anyhow::Result<()> {
        let instrument_id = bar_type.instrument_id();
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();
        let interval = bar_type_to_interval(&bar_type)?;
        let subscription = SubscriptionRequest::Candle { coin, interval };

        let key = format!("candle:{coin}:{interval}");
        self.bar_types.remove(&key);

        let cmd_tx = self.cmd_tx.read().await;

        cmd_tx
            .send(HandlerCommand::RemoveBarType { key })
            .map_err(|e| anyhow::anyhow!("Failed to send RemoveBarType command: {e}"))?;

        self.send_unsubscription(&cmd_tx, subscription)?;
        Ok(())
    }

    /// Unsubscribe from funding rate updates for an instrument.
    pub async fn unsubscribe_funding_rates(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        self.unsubscribe_asset_context_data(instrument_id, AssetContextDataType::FundingRate)
            .await
    }

    /// Unsubscribe from open interest updates for an instrument.
    pub async fn unsubscribe_open_interest(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        self.unsubscribe_asset_context_data(instrument_id, AssetContextDataType::OpenInterest)
            .await
    }

    /// Cache the ordered instrument IDs required to normalize `allDexsAssetCtxs`.
    ///
    /// Entries merge by dex: each dex in `mapping` replaces its cached entry and
    /// dexes absent from `mapping` keep theirs. A mapping built from the
    /// standard `meta` fallback covers only the standard dex, and replacing the
    /// whole cache with it would drop every HIP-3 context until a later complete
    /// build. A stale entry for a dex the venue no longer lists is harmless
    /// because no contexts arrive for it.
    pub fn cache_all_dex_asset_ctxs_instrument_ids(
        &self,
        mapping: AHashMap<Ustr, Vec<Option<InstrumentId>>>,
    ) {
        let cmd_tx = self.cache_tx.lock();
        self.all_dex_asset_ctxs_instrument_ids.rcu(|cached| {
            cached.extend(mapping.iter().map(|(dex, ids)| (*dex, ids.clone())));
        });

        if let Err(e) = cmd_tx.send(HandlerCommand::CacheAllDexAssetCtxsInstrumentIds(mapping)) {
            log::debug!(
                "Failed to send CacheAllDexAssetCtxsInstrumentIds command (handler may not be connected yet): {e}"
            );
        }
    }

    pub(crate) fn exclude_all_dex_asset_ctxs_instruments(&self, excluded: &AHashSet<InstrumentId>) {
        let cached = self.all_dex_asset_ctxs_instrument_ids.load();
        let mut updates = AHashMap::new();

        for (dex, ids) in cached.iter() {
            if ids.iter().flatten().any(|id| excluded.contains(id)) {
                let ids = ids
                    .iter()
                    .map(|id| id.filter(|id| !excluded.contains(id)))
                    .collect();
                updates.insert(*dex, ids);
            }
        }

        if !updates.is_empty() {
            self.cache_all_dex_asset_ctxs_instrument_ids(updates);
        }
    }

    async fn subscribe_asset_context_data(
        &self,
        instrument_id: InstrumentId,
        data_type: AssetContextDataType,
    ) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();

        let mut entry = self.asset_context_subs.entry(coin).or_default();
        let is_first_subscription = entry.is_empty();
        entry.insert(data_type);
        let data_types = entry.clone();
        drop(entry);

        let cmd_tx = self.cmd_tx.read().await;

        cmd_tx
            .send(HandlerCommand::UpdateAssetContextSubs { coin, data_types })
            .map_err(|e| anyhow::anyhow!("Failed to send UpdateAssetContextSubs command: {e}"))?;

        if is_first_subscription {
            log::debug!(
                "First asset context subscription for coin '{coin}', subscribing to ActiveAssetCtx"
            );
            let subscription = SubscriptionRequest::ActiveAssetCtx { coin };

            cmd_tx
                .send(HandlerCommand::UpdateInstrument(instrument.clone()))
                .map_err(|e| anyhow::anyhow!("Failed to send UpdateInstrument command: {e}"))?;

            if let Err(e) = self.send_subscription(&cmd_tx, subscription) {
                if let Some(mut entry) = self.asset_context_subs.get_mut(&coin) {
                    entry.remove(&data_type);
                    let rollback = entry.clone();
                    let remove_entry = entry.is_empty();
                    drop(entry);

                    if remove_entry {
                        self.asset_context_subs.remove(&coin);
                    }
                    let _ = cmd_tx.send(HandlerCommand::UpdateAssetContextSubs {
                        coin,
                        data_types: rollback,
                    });
                }
                return Err(e);
            }
        } else {
            log::debug!(
                "Already subscribed to ActiveAssetCtx for coin '{coin}', adding {data_type:?} to tracked types"
            );
        }

        Ok(())
    }

    async fn unsubscribe_asset_context_data(
        &self,
        instrument_id: InstrumentId,
        data_type: AssetContextDataType,
    ) -> anyhow::Result<()> {
        let instrument = self
            .get_instrument(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let coin = instrument.raw_symbol().inner();

        if let Some(mut entry) = self.asset_context_subs.get_mut(&coin) {
            entry.remove(&data_type);
            let should_unsubscribe = entry.is_empty();
            let data_types = entry.clone();
            drop(entry);

            let cmd_tx = self.cmd_tx.read().await;

            if should_unsubscribe {
                self.asset_context_subs.remove(&coin);

                log::debug!(
                    "Last asset context subscription removed for coin '{coin}', unsubscribing from ActiveAssetCtx"
                );
                let subscription = SubscriptionRequest::ActiveAssetCtx { coin };

                cmd_tx
                    .send(HandlerCommand::UpdateAssetContextSubs {
                        coin,
                        data_types: AHashSet::new(),
                    })
                    .map_err(|e| {
                        anyhow::anyhow!("Failed to send UpdateAssetContextSubs command: {e}")
                    })?;

                self.send_unsubscription(&cmd_tx, subscription)?;
            } else {
                log::debug!(
                    "Removed {data_type:?} from tracked types for coin '{coin}', but keeping ActiveAssetCtx subscription"
                );

                cmd_tx
                    .send(HandlerCommand::UpdateAssetContextSubs { coin, data_types })
                    .map_err(|e| {
                        anyhow::anyhow!("Failed to send UpdateAssetContextSubs command: {e}")
                    })?;
            }
        }

        Ok(())
    }

    fn send_subscription(
        &self,
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        subscription: SubscriptionRequest,
    ) -> anyhow::Result<()> {
        self.send_reserved_command(subscription, |subscription| {
            cmd_tx
                .send(HandlerCommand::Subscribe {
                    subscriptions: vec![subscription],
                })
                .map_err(|_| tokio::sync::mpsc::error::SendError(()))
        })
    }

    fn send_reserved_command(
        &self,
        subscription: SubscriptionRequest,
        send: impl FnOnce(SubscriptionRequest) -> Result<(), tokio::sync::mpsc::error::SendError<()>>,
    ) -> anyhow::Result<()> {
        let key = crate::websocket::handler::subscription_to_key(&subscription);

        // Queued first, so a release cannot free the slot once it is found reserved
        self.rate_limits.queue_subscription(self.client_id, &key);
        let reserved = self
            .rate_limits
            .reserve_subscription(self.client_id, &subscription)
            .inspect_err(|_| self.rate_limits.dequeue_subscription(self.client_id, &key))
            .map_err(anyhow::Error::msg)?;

        if let Err(e) = send(subscription) {
            self.rate_limits.dequeue_subscription(self.client_id, &key);
            if reserved {
                self.rate_limits.release_subscription(self.client_id, &key);
            }
            anyhow::bail!("Failed to send subscribe command: {e}");
        }
        Ok(())
    }

    fn send_unsubscription(
        &self,
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        subscription: SubscriptionRequest,
    ) -> anyhow::Result<()> {
        cmd_tx
            .send(HandlerCommand::Unsubscribe {
                subscriptions: vec![subscription],
            })
            .map_err(|e| anyhow::anyhow!("Failed to send unsubscribe command: {e}"))
    }

    /// Receives the next message from the WebSocket handler.
    ///
    /// Returns `None` if the handler has disconnected or the receiver was already taken.
    pub async fn next_event(&mut self) -> Option<NautilusWsMessage> {
        let (mut message, _) = self.next_event_with_reconnect_epoch().await?;
        if let NautilusWsMessage::ExecutionReports(reports) = &mut message {
            for report in reports {
                if let ExecutionReport::Order(order) = report {
                    clear_invalid_trigger_price(order);
                }
            }
        }

        Some(message)
    }

    pub(crate) async fn next_event_with_reconnect_epoch(
        &mut self,
    ) -> Option<(NautilusWsMessage, Option<u64>)> {
        self.out_rx.as_mut()?.recv().await
    }

    pub(crate) fn queued_events(&self) -> usize {
        self.out_rx.as_ref().map_or(0, |receiver| receiver.len())
    }

    fn release_limit_reservations(&self) {
        self.rate_limits.release_client(self.client_id);
        self.connection_permit.lock().take();
    }
}

impl Drop for HyperliquidWebSocketClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self.task_handle) == 1 {
            self.advance_socket_sink_generation();
            self.release_limit_reservations();

            if self.task_handle.is_empty() {
                return;
            }

            self.signal.store(true, Ordering::Relaxed);
            self.task_handle.abort();

            if let Some(control) = &self.socket_control {
                control.deregister();
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum PostRequestError {
    BeforeDispatch(HyperliquidError),
    AfterDispatch(HyperliquidError),
    Rejected {
        error: HyperliquidError,
        reason: String,
    },
}

impl PostRequestError {
    fn into_error(self) -> HyperliquidError {
        match self {
            Self::BeforeDispatch(error)
            | Self::AfterDispatch(error)
            | Self::Rejected { error, .. } => error,
        }
    }
}

fn cancel_errors_for_requests(
    errors: Vec<Option<String>>,
    request_count: usize,
) -> HyperliquidResult<Vec<Option<String>>> {
    if errors.is_empty() {
        return Ok(vec![None; request_count]);
    }

    if errors.len() != request_count {
        return Err(HyperliquidError::exchange(format!(
            "Cancel orders returned {} statuses for {request_count} cancels",
            errors.len()
        )));
    }

    Ok(errors)
}

fn map_post_payload_error(payload: String, weight: u32) -> HyperliquidError {
    let lower = payload.to_ascii_lowercase();
    let message = format!("WebSocket post error: {payload}");

    if starts_with_status(&lower, &["429"])
        || lower.contains("too many requests")
        || lower.contains("rate limit")
    {
        HyperliquidError::rate_limit("exchange", weight, None)
    } else if starts_with_status(&lower, &["401", "403"])
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("authentication")
        || lower.contains("authorization")
        || lower.contains("invalid signature")
        || contains_word(&lower, "auth")
    {
        HyperliquidError::auth(message)
    } else if starts_with_status(&lower, &["400"]) || lower.contains("bad request") {
        HyperliquidError::bad_request(message)
    } else if starts_with_status(&lower, &["500", "502", "503", "504"]) {
        HyperliquidError::exchange(message)
    } else {
        HyperliquidError::exchange(payload)
    }
}

fn hyperliquid_order_kind(
    order_type: OrderType,
    time_in_force: TimeInForce,
    post_only: bool,
    trigger_price: Option<Price>,
    normalize_prices_enabled: bool,
    price_precision: Option<u8>,
) -> HyperliquidResult<HyperliquidExchangeOrderKind> {
    validate_order_type_instructions(order_type, time_in_force, post_only)
        .map_err(|e| HyperliquidError::bad_request(e.to_string()))?;

    match order_type {
        OrderType::Market => Ok(HyperliquidExchangeOrderKind::Limit {
            limit: HyperliquidExchangeLimitParams {
                tif: HyperliquidExchangeTif::Ioc,
            },
        }),
        OrderType::Limit => {
            let tif = time_in_force_to_hyperliquid_tif(time_in_force, post_only)
                .map_err(|e| HyperliquidError::bad_request(format!("{e}")))?;
            Ok(HyperliquidExchangeOrderKind::Limit {
                limit: HyperliquidExchangeLimitParams { tif },
            })
        }
        OrderType::StopMarket
        | OrderType::StopLimit
        | OrderType::MarketIfTouched
        | OrderType::LimitIfTouched => {
            let trigger_price = trigger_price.ok_or_else(|| {
                HyperliquidError::bad_request("Trigger orders require a trigger price")
            })?;
            let trigger_px = normalize_or_validate_wire_price(
                trigger_price.as_decimal(),
                "Trigger price",
                price_precision,
                normalize_prices_enabled,
            )
            .map_err(|e| HyperliquidError::bad_request(format!("{e}")))?;
            let tpsl = match order_type {
                OrderType::StopMarket | OrderType::StopLimit => HyperliquidExchangeTpSl::Sl,
                OrderType::MarketIfTouched | OrderType::LimitIfTouched => {
                    HyperliquidExchangeTpSl::Tp
                }
                _ => unreachable!(),
            };
            let is_market = matches!(
                order_type,
                OrderType::StopMarket | OrderType::MarketIfTouched
            );

            Ok(HyperliquidExchangeOrderKind::Trigger {
                trigger: HyperliquidExchangeTriggerParams {
                    is_market,
                    trigger_px,
                    tpsl,
                },
            })
        }
        _ => Err(HyperliquidError::bad_request(format!(
            "Order type {order_type:?} not supported"
        ))),
    }
}

fn ensure_ws_action_accepted(
    response: &HyperliquidExchangeResponse,
    action_name: &str,
) -> HyperliquidResult<()> {
    if response.is_ok() {
        if let Some(error_msg) = extract_inner_errors(response).into_iter().flatten().next() {
            return Err(HyperliquidError::bad_request(format!(
                "{action_name} rejected: {error_msg}"
            )));
        }

        if let Some(error_msg) = extract_inner_error(response) {
            return Err(HyperliquidError::bad_request(format!(
                "{action_name} rejected: {error_msg}"
            )));
        }

        return Ok(());
    }

    Err(HyperliquidError::bad_request(format!(
        "{action_name} failed: {}",
        extract_error_message(response)
    )))
}

fn starts_with_status(payload: &str, statuses: &[&str]) -> bool {
    let trimmed = payload.trim_start();
    statuses
        .iter()
        .any(|status| starts_with_status_token(trimmed, status))
        || trimmed.strip_prefix("http").is_some_and(|rest| {
            let rest = rest
                .trim_start_matches(|c: char| c.is_ascii_whitespace() || matches!(c, ':' | '/'));
            statuses
                .iter()
                .any(|status| starts_with_status_token(rest, status))
        })
}

fn starts_with_status_token(payload: &str, status: &str) -> bool {
    payload.strip_prefix(status).is_some_and(|rest| {
        rest.chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric())
    })
}

fn contains_word(payload: &str, word: &str) -> bool {
    payload
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part == word)
}

// Uses split_once/rsplit_once because coin names can contain colons
// (e.g., vault tokens `vntls:vCURSOR`)
fn subscription_from_topic(topic: &str) -> anyhow::Result<SubscriptionRequest> {
    let (kind, rest) = topic
        .split_once(':')
        .map_or((topic, None), |(k, r)| (k, Some(r)));

    let channel = HyperliquidWsChannel::from_wire_str(kind)
        .ok_or_else(|| anyhow::anyhow!("Unknown subscription channel: {kind}"))?;

    match channel {
        HyperliquidWsChannel::AllMids => Ok(SubscriptionRequest::AllMids {
            dex: rest.map(|s| s.to_string()),
        }),
        HyperliquidWsChannel::AllDexsAssetCtxs => Ok(SubscriptionRequest::AllDexsAssetCtxs),
        HyperliquidWsChannel::Notification => Ok(SubscriptionRequest::Notification {
            user: rest.context("Missing user")?.to_string(),
        }),
        HyperliquidWsChannel::WebData2 => Ok(SubscriptionRequest::WebData2 {
            user: rest.context("Missing user")?.to_string(),
        }),
        HyperliquidWsChannel::ClearinghouseState => Ok(SubscriptionRequest::ClearinghouseState {
            user: rest.context("Missing user")?.to_string(),
        }),
        HyperliquidWsChannel::SpotState => {
            let (user, is_portfolio_margin) = rest
                .context("Missing spot state params")?
                .rsplit_once(':')
                .context("Missing portfolio margin flag")?;
            Ok(SubscriptionRequest::SpotState {
                user: user.to_string(),
                is_portfolio_margin: is_portfolio_margin.parse()?,
            })
        }
        HyperliquidWsChannel::Candle => {
            // Format: candle:{coin}:{interval} - interval is last segment
            let rest = rest.context("Missing candle params")?;
            let (coin, interval_str) = rest.rsplit_once(':').context("Missing interval")?;
            let interval = HyperliquidBarInterval::from_str(interval_str)?;
            Ok(SubscriptionRequest::Candle {
                coin: Ustr::from(coin),
                interval,
            })
        }
        HyperliquidWsChannel::L2 => Ok(SubscriptionRequest::L2 {
            coin: Ustr::from(rest.context("Missing coin")?),
            mantissa: None,
            n_sig_figs: None,
        }),
        HyperliquidWsChannel::L2Book => Ok(SubscriptionRequest::L2Book {
            coin: Ustr::from(rest.context("Missing coin")?),
            mantissa: None,
            n_sig_figs: None,
        }),
        HyperliquidWsChannel::Trades => Ok(SubscriptionRequest::Trades {
            coin: Ustr::from(rest.context("Missing coin")?),
        }),
        HyperliquidWsChannel::OrderUpdates => Ok(SubscriptionRequest::OrderUpdates {
            user: rest.context("Missing user")?.to_string(),
        }),
        HyperliquidWsChannel::UserEvents => Ok(SubscriptionRequest::UserEvents {
            user: rest.context("Missing user")?.to_string(),
        }),
        HyperliquidWsChannel::UserFills => Ok(SubscriptionRequest::UserFills {
            user: rest.context("Missing user")?.to_string(),
            aggregate_by_time: None,
        }),
        HyperliquidWsChannel::UserFundings => Ok(SubscriptionRequest::UserFundings {
            user: rest.context("Missing user")?.to_string(),
        }),
        HyperliquidWsChannel::UserNonFundingLedgerUpdates => {
            Ok(SubscriptionRequest::UserNonFundingLedgerUpdates {
                user: rest.context("Missing user")?.to_string(),
            })
        }
        HyperliquidWsChannel::ActiveAssetCtx => Ok(SubscriptionRequest::ActiveAssetCtx {
            coin: Ustr::from(rest.context("Missing coin")?),
        }),
        HyperliquidWsChannel::ActiveSpotAssetCtx => Ok(SubscriptionRequest::ActiveSpotAssetCtx {
            coin: Ustr::from(rest.context("Missing coin")?),
        }),
        HyperliquidWsChannel::ActiveAssetData => {
            // Format: activeAssetData:{user}:{coin} - user is eth addr (no colons)
            let rest = rest.context("Missing params")?;
            let (user, coin) = rest.split_once(':').context("Missing coin")?;
            Ok(SubscriptionRequest::ActiveAssetData {
                user: user.to_string(),
                coin: coin.to_string(),
            })
        }
        HyperliquidWsChannel::UserTwapSliceFills => Ok(SubscriptionRequest::UserTwapSliceFills {
            user: rest.context("Missing user")?.to_string(),
        }),
        HyperliquidWsChannel::UserTwapHistory => Ok(SubscriptionRequest::UserTwapHistory {
            user: rest.context("Missing user")?.to_string(),
        }),
        HyperliquidWsChannel::Bbo => Ok(SubscriptionRequest::Bbo {
            coin: Ustr::from(rest.context("Missing coin")?),
        }),

        // Response-only channels are not valid subscription topics
        HyperliquidWsChannel::SubscriptionResponse
        | HyperliquidWsChannel::User
        | HyperliquidWsChannel::Post
        | HyperliquidWsChannel::Pong
        | HyperliquidWsChannel::Error => {
            anyhow::bail!("Not a subscription channel: {kind}")
        }
    }
}

fn subscription_coin(subscription: &SubscriptionRequest) -> Option<&str> {
    match subscription {
        SubscriptionRequest::L2Book { coin, .. }
        | SubscriptionRequest::L2 { coin, .. }
        | SubscriptionRequest::Trades { coin }
        | SubscriptionRequest::Bbo { coin }
        | SubscriptionRequest::Candle { coin, .. }
        | SubscriptionRequest::ActiveAssetCtx { coin }
        | SubscriptionRequest::ActiveSpotAssetCtx { coin } => Some(coin.as_str()),
        SubscriptionRequest::ActiveAssetData { coin, .. } => Some(coin.as_str()),
        SubscriptionRequest::AllMids { .. }
        | SubscriptionRequest::AllDexsAssetCtxs
        | SubscriptionRequest::Notification { .. }
        | SubscriptionRequest::WebData2 { .. }
        | SubscriptionRequest::ClearinghouseState { .. }
        | SubscriptionRequest::SpotState { .. }
        | SubscriptionRequest::OrderUpdates { .. }
        | SubscriptionRequest::UserEvents { .. }
        | SubscriptionRequest::UserFills { .. }
        | SubscriptionRequest::UserFundings { .. }
        | SubscriptionRequest::UserNonFundingLedgerUpdates { .. }
        | SubscriptionRequest::UserTwapSliceFills { .. }
        | SubscriptionRequest::UserTwapHistory { .. } => None,
    }
}

fn is_expired_outcome_subscription(
    subscription: &SubscriptionRequest,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    now_ns: UnixNanos,
) -> bool {
    let Some(coin) = subscription_coin(subscription) else {
        return false;
    };

    if parse_outcome_symbol(coin).is_err() {
        return false;
    }

    let Some(instrument) = instruments.get(&Ustr::from(coin)) else {
        return false;
    };

    let Some(expiration_ns) = instrument.expiration_ns() else {
        return false;
    };

    expiration_ns.as_u64() > 0 && expiration_ns <= now_ns
}

#[cfg(test)]
pub(crate) mod tests {
    use futures_util::{SinkExt, StreamExt};
    use nautilus_core::nanos::UnixNanos;
    use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
    use nautilus_model::{
        enums::{AssetClass, OrderStatus},
        identifiers::{ClientId, Symbol},
        instruments::{BinaryOption, stubs::crypto_perpetual_ethusdt},
        types::Currency,
    };
    use nautilus_network::{SocketState, mode::ReconnectRequestOutcome, ratelimiter::quota::Quota};
    use nautilus_testkit::connection::race_command_with_publication;
    use rstest::rstest;
    use serde_json::{Value, json};
    use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::{
            consts::{
                HYPERLIQUID_WS_POST_INFLIGHT_MAX, HYPERLIQUID_WS_SUBSCRIPTION_USERS_MAX,
                HYPERLIQUID_WS_SUBSCRIPTIONS_MAX,
            },
            enums::HyperliquidBarInterval,
            parse::millis_to_nanos,
        },
        websocket::handler::subscription_to_key,
    };

    const BOOK_TEST_INSTRUMENT: &str = "BTC-USD-PERP.HYPERLIQUID";

    pub(crate) async fn end_transport(client: &HyperliquidWebSocketClient, timeout: Duration) {
        client
            .connection_mode
            .load()
            .store(ConnectionMode::Closed.as_u8(), Ordering::Release);
        nautilus_common::testing::wait_until_async(
            || async { client.task_handle.is_finished() },
            timeout,
        )
        .await;
    }

    #[rstest]
    #[case::zero("0.0", None)]
    #[case::positive("1557.6", Some(Price::from("1557.6")))]
    #[tokio::test]
    async fn test_next_event_trigger_price(#[case] trigger: &str, #[case] expected: Option<Price>) {
        let mut client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.out_rx = Some(rx);
        let report = OrderStatusReport::new(
            AccountId::from("HYPERLIQUID-001"),
            InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"),
            Some(ClientOrderId::from("O-STOP")),
            VenueOrderId::from("12346"),
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("1.0"),
            Quantity::from("0"),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
        .with_trigger_price(Price::from(trigger));
        tx.send((
            NautilusWsMessage::ExecutionReports(vec![ExecutionReport::Order(report)]),
            None,
        ))
        .unwrap();
        drop(tx);

        let Some(NautilusWsMessage::ExecutionReports(reports)) = client.next_event().await else {
            panic!("expected execution reports");
        };

        let [ExecutionReport::Order(report)] = reports.as_slice() else {
            panic!("expected a single order report");
        };

        assert_eq!(report.trigger_price, expected);
    }

    async fn test_reconnect_handle() -> WebSocketReconnectHandle {
        get_runtime()
            .spawn(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let accept = tokio::spawn(async move {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                    let _ = ws.next().await;
                });
                let (handler, _rx) = channel_epoch_message_handler();
                let config = WebSocketConfig::builder()
                    .url(format!("ws://{addr}"))
                    .build()
                    .unwrap();
                let transport = WebSocketClient::epoch_builder()
                    .config(config)
                    .epoch_handler(handler)
                    .connect()
                    .await
                    .unwrap();
                let handle = transport.reconnect_handle();
                transport.disconnect().await;
                accept.await.unwrap();
                handle
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn initialization_waits_for_acknowledgement() {
        let mut ws_client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let observer = ws_client.clone();
        let mode = Arc::new(AtomicU8::new(ConnectionMode::Active as u8));
        let reconnect_handle = test_reconnect_handle().await;
        let (initialized_tx, initialized_rx) = tokio::sync::oneshot::channel();
        let mut initialization = Box::pin(ws_client.wait_for_initialization(
            initialized_rx,
            Arc::clone(&mode),
            reconnect_handle,
        ));

        let polled =
            std::future::poll_fn(|cx| std::task::Poll::Ready(initialization.as_mut().poll(cx)))
                .await;
        assert!(polled.is_pending());
        assert!(!observer.is_active());
        assert!(observer.reconnect_handle.load().is_none());

        initialized_tx.send(()).unwrap();
        initialization.await.unwrap();

        assert!(observer.is_active());
        assert!(observer.reconnect_handle.load().is_some());
        assert!(Arc::ptr_eq(&observer.connection_mode.load_full(), &mode));
    }

    pub(crate) fn command_sender_lock(
        client: &HyperliquidWebSocketClient,
    ) -> &tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<HandlerCommand>> {
        &client.cmd_tx
    }

    #[rstest]
    #[case::closed(false)]
    #[case::timeout(true)]
    #[tokio::test(start_paused = true)]
    async fn initialization_failure_releases_runtime(#[case] timeout: bool) {
        let reconnect_handle = test_reconnect_handle().await;

        let mut ws_client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        ws_client.rate_limits = Arc::new(WebSocketRateLimits::new());
        let available = ws_client.rate_limits.connection_slots.available_permits();
        *ws_client.connection_permit.lock() = Some(
            Arc::clone(&ws_client.rate_limits.connection_slots)
                .try_acquire_owned()
                .unwrap(),
        );

        let (_out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
        ws_client.out_rx = Some(out_rx);
        let (initialized_tx, initialized_rx) = tokio::sync::oneshot::channel();
        let initialized_tx = timeout.then_some(initialized_tx);
        let mode = Arc::new(AtomicU8::new(ConnectionMode::Active as u8));
        let started = tokio::time::Instant::now();

        let error = ws_client
            .wait_for_initialization(initialized_rx, mode, reconnect_handle)
            .await
            .unwrap_err();
        drop(initialized_tx);

        let expected = if timeout {
            "Hyperliquid WebSocket handler initialization timed out"
        } else {
            "Hyperliquid WebSocket handler stopped before initialization"
        };

        assert_eq!(error.to_string(), expected);
        assert_eq!(
            tokio::time::Instant::now() - started,
            if timeout {
                HTTP_TIMEOUT
            } else {
                Duration::ZERO
            },
        );
        assert!(!ws_client.is_active());
        assert!(ws_client.reconnect_handle.load().is_none());
        assert!(ws_client.out_rx.is_none());
        assert!(ws_client.task_handle.is_empty());
        assert!(ws_client.connection_permit.lock().is_none());
        assert_eq!(
            ws_client.rate_limits.connection_slots.available_permits(),
            available,
        );
    }

    #[tokio::test]
    async fn cancelled_initialization_rejects_stale_acknowledgement() {
        let mut ws_client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        ws_client.rate_limits = Arc::new(WebSocketRateLimits::new());
        let available = ws_client.rate_limits.connection_slots.available_permits();
        *ws_client.connection_permit.lock() = Some(
            Arc::clone(&ws_client.rate_limits.connection_slots)
                .try_acquire_owned()
                .unwrap(),
        );

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel::<()>();
        ws_client
            .task_handle
            .spawn(async move {
                let _stopped_tx = stopped_tx;
                started_tx.send(()).unwrap();
                std::future::pending::<()>().await;
            })
            .unwrap();

        started_rx.await.unwrap();
        let observer = ws_client.clone();
        let old_mode = Arc::new(AtomicU8::new(ConnectionMode::Active as u8));
        let old_handle = test_reconnect_handle().await;
        let (old_tx, old_rx) = tokio::sync::oneshot::channel();
        let mut initialization =
            Box::pin(ws_client.wait_for_initialization(old_rx, Arc::clone(&old_mode), old_handle));
        let polled =
            std::future::poll_fn(|cx| std::task::Poll::Ready(initialization.as_mut().poll(cx)))
                .await;
        assert!(polled.is_pending());
        drop(initialization);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), stopped_rx)
                .await
                .unwrap()
                .is_err(),
        );
        assert!(ws_client.connection_permit.lock().is_none());
        assert!(observer.reconnect_handle.load().is_none());
        ws_client.disconnect_locked().await.unwrap();

        assert!(ws_client.task_handle.is_empty());
        assert_eq!(
            ws_client.rate_limits.connection_slots.available_permits(),
            available,
        );

        let new_mode = Arc::new(AtomicU8::new(ConnectionMode::Active as u8));
        let new_handle = test_reconnect_handle().await;
        let (new_tx, new_rx) = tokio::sync::oneshot::channel();
        let mut initialization =
            Box::pin(ws_client.wait_for_initialization(new_rx, Arc::clone(&new_mode), new_handle));
        let polled =
            std::future::poll_fn(|cx| std::task::Poll::Ready(initialization.as_mut().poll(cx)))
                .await;
        assert!(polled.is_pending());

        assert_eq!(old_tx.send(()), Err(()));
        assert!(!observer.is_active());
        assert!(observer.reconnect_handle.load().is_none());
        new_tx.send(()).unwrap();
        initialization.await.unwrap();

        assert!(observer.is_active());
        assert!(observer.reconnect_handle.load().is_some());
        assert!(Arc::ptr_eq(
            &observer.connection_mode.load_full(),
            &new_mode
        ));
        assert!(!Arc::ptr_eq(
            &observer.connection_mode.load_full(),
            &old_mode
        ));
    }

    #[rstest]
    fn cache_sender_reset_isolates_connection_generation() {
        let mut ws_client = HyperliquidWebSocketClient::new(
            Some("wss://test".to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *ws_client.cache_tx.lock() = cmd_tx;
        let old = ws_client.clone();
        ws_client.reset_runtime_state();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

        old.cache_instrument(instrument.clone());
        ws_client.cache_instrument(instrument.clone());

        assert!(!Arc::ptr_eq(&ws_client.cache_tx, &old.cache_tx));
        assert!(!Arc::ptr_eq(
            &ws_client.reconnect_handle,
            &old.reconnect_handle
        ));
        assert!(ws_client.cache_tx.lock().is_closed());
        assert!(!old.cache_tx.lock().is_closed());

        match cmd_rx.try_recv().unwrap() {
            HandlerCommand::UpdateInstrument(updated) => assert_eq!(updated, instrument),
            command => panic!("unexpected instrument command: {command:?}"),
        }

        assert!(cmd_rx.try_recv().is_err());
    }

    #[rstest]
    fn batch_cache_merges_disjoint_updates_and_preserves_commands() {
        let ws_client = HyperliquidWebSocketClient::new(
            Some("wss://test".to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        *ws_client.cache_tx.lock() = sender;
        let mut first = crypto_perpetual_ethusdt();
        first.raw_symbol = "FIRST".into();
        first.ts_event = 17.into();
        let mut second = first.clone();
        second.id = "BTCUSDT.HYPERLIQUID".into();
        second.raw_symbol = "SECOND".into();
        second.ts_event = 29.into();
        let batches = [
            vec![InstrumentAny::CryptoPerpetual(first)],
            vec![InstrumentAny::CryptoPerpetual(second)],
        ];
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for batch in &batches {
                let client = &ws_client;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    client.merge_instruments(batch);
                });
            }
        });

        assert_eq!(ws_client.instruments.len(), 2);
        let mut received = AHashMap::new();

        for _ in 0..2 {
            let HandlerCommand::UpdateInstrument(instrument) = receiver.try_recv().unwrap() else {
                panic!("expected UpdateInstrument");
            };

            received.insert(instrument.raw_symbol().inner(), instrument);
        }

        for instrument in batches.iter().flatten() {
            let key = instrument.raw_symbol().inner();
            let expected = serde_json::to_value(instrument).unwrap();
            assert_eq!(
                serde_json::to_value(ws_client.instruments.get_cloned(&key).unwrap()).unwrap(),
                expected
            );
            assert_eq!(serde_json::to_value(&received[&key]).unwrap(), expected);
        }

        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn cache_updates_reach_handler_while_recovery_holds_sender() {
        let ws_client = HyperliquidWebSocketClient::new(
            Some("wss://test".to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *ws_client.cmd_tx.write().await = cmd_tx.clone();
        *ws_client.cache_tx.lock() = cmd_tx;
        ws_client
            .connection_mode
            .store(Arc::new(AtomicU8::new(ConnectionMode::Active as u8)));
        let writer = ws_client.cmd_tx.write().await;
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let mapping =
            AHashMap::from_iter([(Ustr::from("test-dex"), vec![None, Some(instrument_id)])]);

        ws_client.cache_instrument(instrument.clone());
        ws_client.cache_all_dex_asset_ctxs_instrument_ids(mapping.clone());
        drop(writer);

        assert_eq!(
            ws_client
                .instruments
                .get_cloned(&instrument.raw_symbol().inner()),
            Some(instrument.clone())
        );
        assert_eq!(
            ws_client.all_dex_asset_ctxs_instrument_ids.load().as_ref(),
            &mapping
        );

        match cmd_rx.try_recv().unwrap() {
            HandlerCommand::UpdateInstrument(updated) => assert_eq!(updated, instrument),
            command => panic!("unexpected instrument command: {command:?}"),
        }

        match cmd_rx.try_recv().unwrap() {
            HandlerCommand::CacheAllDexAssetCtxsInstrumentIds(updated) => {
                assert_eq!(updated, mapping);
            }
            command => panic!("unexpected context command: {command:?}"),
        }

        assert!(cmd_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::publication(false)]
    #[case::readiness(true)]
    #[tokio::test]
    async fn command_at_publication_or_readiness_reaches_handler(#[case] readiness: bool) {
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

        let mut ws_client = HyperliquidWebSocketClient::new(
            Some(url),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let observer = ws_client.clone();

        let command = HandlerCommand::Subscribe {
            subscriptions: vec![SubscriptionRequest::Trades {
                coin: Ustr::from("BTC"),
            }],
        };

        if readiness {
            let mut connect = Box::pin(ws_client.connect());
            let mut command = Some(command);

            let result = tokio::time::timeout(
                Duration::from_secs(5),
                std::future::poll_fn(|cx| {
                    let polled = connect.as_mut().poll(cx);

                    if observer.is_active()
                        && let Some(command) = command.take()
                    {
                        assert!(polled.is_ready(), "readiness must follow initialization");
                        observer.cmd_tx.try_read().unwrap().send(command).unwrap();
                    }

                    polled
                }),
            )
            .await
            .expect("connect must publish readiness");

            result.expect("connect failed");
            assert!(command.is_none(), "command must be sent at first readiness");
        } else {
            let publication_observer = observer.clone();
            race_command_with_publication(
                Arc::clone(&ws_client.cmd_tx),
                ws_client.connect(),
                move || {
                    assert!(!publication_observer.is_active());
                    command
                },
                || observer.is_active(),
            )
            .await
            .expect("connect failed");
        }

        let command_sender = ws_client.cmd_tx.read().await.clone();
        assert!(ws_client.cache_tx.lock().same_channel(&command_sender));
        let received = tokio::time::timeout(Duration::from_secs(2), received_rx.recv()).await;
        ws_client.disconnect().await.expect("disconnect failed");
        server.abort();

        let payload = received
            .expect("startup command must reach server")
            .unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "method": "subscribe",
                "subscription": {
                    "type": "trades",
                    "coin": "BTC"
                }
            })
        );
    }

    #[tokio::test]
    async fn reconnect_replays_before_queued_commands() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Some(format!("ws://{}", listener.local_addr().unwrap()));
        let env = HyperliquidEnvironment::Testnet;

        let mut client =
            HyperliquidWebSocketClient::new(url, env, None, TransportBackend::default(), None);
        let old = crypto_perpetual_ethusdt();
        let mut new = old.clone();
        (new.id, new.raw_symbol) = ("BTCUSDT.HYPERLIQUID".into(), "BTC".into());
        let mut early = old.clone();
        (early.id, early.raw_symbol) = ("SOLUSDT.HYPERLIQUID".into(), "SOL".into());
        let (old_id, new_id, early_id) = (old.id, new.id, early.id);
        client.cache_instruments(
            [old, new, early]
                .map(InstrumentAny::CryptoPerpetual)
                .to_vec(),
        );

        let accept = async || {
            let (socket, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(socket).await.unwrap()
        };

        let ((), mut socket) = tokio::join!(async { client.connect().await.unwrap() }, accept());
        client.subscribe_trades(old_id).await.unwrap();
        client.subscribe_mark_prices(old_id).await.unwrap();
        client.subscribe_book(old_id).await.unwrap();
        client.subscribe_quotes(old_id).await.unwrap();
        assert_eq!(socket.by_ref().take(4).count().await, 4);

        // A slow quota leaves replay partway through when its socket drops
        let route = Arc::clone(&client.rate_limits);
        let client_id = client.client_id;
        let quota = Quota::with_period(Duration::from_secs(5)).unwrap();
        route.messages.add_quota_for_key(route.message_key(), quota);
        assert!(client.request_reconnect());

        // This write misses its socket, so it completes once a whole replay has gone out
        let (cancel, gate) = (CancellationToken::new(), SnapshotGate::default());
        gate.lock().close();
        let ws_client = client.clone();
        let replace = || ws_client.resubscribe_book_gated(old_id, cancel.clone(), gate.clone());
        let mut replayed = Box::pin(replace());
        assert!(futures_util::poll!(replayed.as_mut()).is_pending());
        socket = accept().await;
        socket.next().await.unwrap().unwrap();
        assert!(matches!(
            client.next_event_with_reconnect_epoch().await,
            Some((NautilusWsMessage::Reconnected, Some(1)))
        ));
        assert!(client.request_reconnect());

        // No socket comes up before the next `accept`, so none of these may wait for one
        assert!(futures_util::FutureExt::now_or_never(replace()).is_none());
        client.unsubscribe_trades(old_id).await.unwrap();
        client.unsubscribe_mark_prices(old_id).await.unwrap();
        let settled = || async { client.subscriptions.pending_unsubscribe_topics().len() == 2 };
        nautilus_common::testing::wait_until_async(settled, Duration::from_secs(5)).await;

        assert_eq!(client.queued_events(), 0);

        // Both first subscriptions mark their intent before the replacement socket is observed
        client.subscribe_trades(early_id).await.unwrap();
        let early_gate = SnapshotGate::default();
        early_gate.lock().close();
        let early_book = ws_client.subscribe_book_gated(
            early_id,
            None,
            None,
            cancel.clone(),
            early_gate.clone(),
        );
        let mut early_written = Box::pin(early_book);
        assert!(futures_util::poll!(early_written.as_mut()).is_pending());
        let admitted = || async {
            let topics = client.subscriptions.pending_subscribe_topics();
            topics.iter().any(|topic| topic == "trades:SOL")
                && topics.iter().any(|topic| topic == "l2Book:SOL")
        };
        nautilus_common::testing::wait_until_async(admitted, Duration::from_secs(5)).await;

        let (stream, _) = listener.accept().await.unwrap();
        let slow = Quota::with_period(Duration::from_secs(2)).unwrap();
        route.messages.add_quota_for_key(route.message_key(), slow);
        socket = tokio_tungstenite::accept_async(stream).await.unwrap();

        let notice = tokio::time::timeout(
            Duration::from_secs(5),
            client.next_event_with_reconnect_epoch(),
        )
        .await
        .unwrap();
        assert!(matches!(
            notice,
            Some((NautilusWsMessage::Reconnected, Some(2)))
        ));
        assert!(early_gate.lock().is_closed());

        // The first frame marks replay entry and consumes the token for the remaining topics
        let first = socket.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(
            first.as_str(),
            r#"{"method":"subscribe","subscription":{"type":"bbo","coin":"ETHUSDT"}}"#
        );
        assert!(early_gate.lock().is_closed());

        assert!(futures_util::FutureExt::now_or_never(replace()).is_none());
        client.unsubscribe_book(old_id).await.unwrap();
        client.subscribe_trades(old_id).await.unwrap();
        client.subscribe_trades(new_id).await.unwrap();
        let new_gate = SnapshotGate::default();
        new_gate.lock().close();
        let book =
            ws_client.subscribe_book_gated(new_id, None, None, cancel.clone(), new_gate.clone());
        let mut written = Box::pin(book);
        assert!(futures_util::poll!(written.as_mut()).is_pending());
        assert!(futures_util::poll!(replayed.as_mut()).is_pending());
        assert_eq!(client.queued_events(), 0);

        // A release must leave a slot alone while a subscribe for it is queued
        let frees_slot = |topic| {
            route.release_subscription(client_id, topic);
            let subscription = subscription_from_topic(topic).unwrap();
            route.reserve_subscription(client_id, &subscription) == Ok(true)
        };

        assert!(!frees_slot("trades:ETHUSDT"));

        let fast = Quota::with_period(Duration::from_millis(1)).unwrap();
        route.messages.add_quota_for_key(route.message_key(), fast);

        replayed.await.unwrap();
        assert!(!gate.lock().is_closed());

        early_written.await.unwrap();
        written.await.unwrap();
        assert!(!early_gate.lock().is_closed());
        assert!(!new_gate.lock().is_closed());
        assert_eq!(client.queued_events(), 0);
        assert!(frees_slot("trades:ETHUSDT"));
        assert!(frees_slot("l2Book:BTC"));

        // Any repeated subscribe is already queued ahead of this one
        client.subscribe_quotes(new_id).await.unwrap();
        let frames: Vec<_> = socket
            .map(|frame| frame.unwrap().into_text().unwrap().to_string())
            .take_while(|frame| std::future::ready(!frame.contains("bbo")))
            .collect()
            .await;

        let expected = [
            r#"{"method":"subscribe","subscription":{"type":"l2Book","coin":"ETHUSDT"}}"#,
            r#"{"method":"subscribe","subscription":{"type":"l2Book","coin":"SOL"}}"#,
            r#"{"method":"subscribe","subscription":{"type":"trades","coin":"SOL"}}"#,
            r#"{"method":"unsubscribe","subscription":{"type":"l2Book","coin":"ETHUSDT"}}"#,
            r#"{"method":"subscribe","subscription":{"type":"l2Book","coin":"ETHUSDT"}}"#,
            r#"{"method":"unsubscribe","subscription":{"type":"l2Book","coin":"ETHUSDT"}}"#,
            r#"{"method":"subscribe","subscription":{"type":"trades","coin":"ETHUSDT"}}"#,
            r#"{"method":"subscribe","subscription":{"type":"trades","coin":"BTC"}}"#,
            r#"{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}"#,
        ];

        assert_eq!(frames, expected);
    }

    #[tokio::test]
    #[ignore = "connects to Hyperliquid mainnet public market data"]
    async fn mainnet_initialization_routes_subscription() {
        let http_client =
            HyperliquidHttpClient::new(HyperliquidEnvironment::Mainnet, 15, None).unwrap();
        let instruments = http_client.request_instruments().await.unwrap();
        let instrument = instruments
            .into_iter()
            .find(|instrument| instrument.raw_symbol().as_str() == "BTC")
            .expect("BTC perpetual must exist");
        let instrument_id = instrument.id();

        let mut ws_client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Mainnet,
            None,
            TransportBackend::default(),
            None,
        );
        ws_client.cache_instrument(instrument);

        ws_client.connect().await.unwrap();
        assert!(ws_client.is_active());
        ws_client.subscribe_trades(instrument_id).await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(15), ws_client.next_event()).await;
        ws_client.disconnect().await.unwrap();

        let Some(NautilusWsMessage::Trades(trades)) = received.unwrap() else {
            panic!("expected BTC trades after immediate subscription");
        };

        assert!(!trades.is_empty());
        assert!(
            trades
                .iter()
                .all(|trade| trade.instrument_id == instrument_id)
        );
        assert!(!ws_client.is_active());
    }

    #[rstest]
    #[case::public(None)]
    #[case::execution(Some(AccountId::from("HYPERLIQUID-001")))]
    fn test_default_connection_timeout(#[case] account_id: Option<AccountId>) {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            account_id,
            TransportBackend::default(),
            None,
        );

        assert_eq!(client.connection_config().connect_timeout_ms, Some(15_000));
    }

    #[rstest]
    #[case("wss://stream.example.com/feed", "wss://stream.example.com")]
    #[case(
        "wss://SYN-user:SYN-password@stream.example.com:9443/SYN-path?token=SYN-query#SYN-fragment",
        "wss://stream.example.com:9443"
    )]
    fn test_debug_preserves_url_origin(#[case] url: &str, #[case] origin: &str) {
        let client = HyperliquidWebSocketClient::new(
            Some(url.to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let debug = format!("{client:?}");
        assert!(debug.contains(&format!("url: {origin:?}")));
        assert!(!debug.contains("SYN-"));
        assert_eq!(client.url.expose(), url);
    }

    #[rstest]
    fn test_debug_redacts_proxy_url() {
        let proxy_url = "http://user:password@proxy.example:8080";
        let client = HyperliquidWebSocketClient::new(
            Some("wss://test".to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            Some(proxy_url.to_string()),
        );

        let debug = format!("{client:?}");

        assert!(debug.contains(REDACTED));
        assert!(!debug.contains(proxy_url));
    }

    #[rstest]
    fn test_cache_all_dex_asset_ctxs_instrument_ids_keeps_dexes_absent_from_update() {
        let client = HyperliquidWebSocketClient::new(
            Some("wss://test".to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let btc = Some(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"));
        let eth = Some(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"));
        let tsla = Some(InstrumentId::from("xyz:TSLA-USD-PERP.HYPERLIQUID"));

        client.cache_all_dex_asset_ctxs_instrument_ids(AHashMap::from_iter([
            (Ustr::from(""), vec![btc]),
            (Ustr::from("xyz"), vec![tsla]),
        ]));
        // a `meta` fallback build covers only the default dex
        client.cache_all_dex_asset_ctxs_instrument_ids(AHashMap::from_iter([(
            Ustr::from(""),
            vec![btc, eth],
        )]));

        let cached = client.all_dex_asset_ctxs_instrument_ids.load();
        assert_eq!(cached.len(), 2);
        assert_eq!(cached.get(&Ustr::from("")), Some(&vec![btc, eth]));
        assert_eq!(cached.get(&Ustr::from("xyz")), Some(&vec![tsla]));
    }

    #[tokio::test]
    async fn test_drop_clone_does_not_stop_handler() {
        let client = HyperliquidWebSocketClient::new(
            Some("wss://test".to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        client
            .task_handle
            .insert(get_runtime().spawn(std::future::pending()));
        let clone = client.clone();

        drop(clone);

        assert!(!client.signal.load(Ordering::Acquire));
        assert!(!client.task_handle.is_empty());
    }

    /// Generates a unique topic key for a subscription request.
    fn subscription_topic(sub: &SubscriptionRequest) -> String {
        subscription_to_key(sub)
    }

    #[rstest]
    #[case(SubscriptionRequest::Trades { coin: "BTC".into() }, "trades:BTC")]
    #[case(SubscriptionRequest::Bbo { coin: "BTC".into() }, "bbo:BTC")]
    #[case(SubscriptionRequest::OrderUpdates { user: "0x123".to_string() }, "orderUpdates:0x123")]
    #[case(SubscriptionRequest::UserEvents { user: "0xabc".to_string() }, "userEvents:0xabc")]
    #[case(SubscriptionRequest::ClearinghouseState { user: "0xabc".to_string() }, "clearinghouseState:0xabc")]
    #[case(SubscriptionRequest::SpotState { user: "0xabc".to_string(), is_portfolio_margin: false }, "spotState:0xabc:false")]
    #[case(SubscriptionRequest::SpotState { user: "0xabc".to_string(), is_portfolio_margin: true }, "spotState:0xabc:true")]
    fn test_subscription_topic_generation(
        #[case] subscription: SubscriptionRequest,
        #[case] expected_topic: &str,
    ) {
        assert_eq!(subscription_topic(&subscription), expected_topic);
    }

    #[rstest]
    fn test_subscription_topics_unique() {
        let sub1 = SubscriptionRequest::Trades { coin: "BTC".into() };
        let sub2 = SubscriptionRequest::Bbo { coin: "BTC".into() };

        let topic1 = subscription_topic(&sub1);
        let topic2 = subscription_topic(&sub2);

        assert_ne!(topic1, topic2);
    }

    #[rstest]
    #[case(SubscriptionRequest::Trades { coin: "BTC".into() })]
    #[case(SubscriptionRequest::Bbo { coin: "ETH".into() })]
    #[case(SubscriptionRequest::Candle { coin: "SOL".into(), interval: HyperliquidBarInterval::OneHour })]
    #[case(SubscriptionRequest::OrderUpdates { user: "0x123".to_string() })]
    #[case(SubscriptionRequest::ClearinghouseState { user: "0x123".to_string() })]
    #[case(SubscriptionRequest::SpotState { user: "0x123".to_string(), is_portfolio_margin: false })]
    #[case(SubscriptionRequest::SpotState { user: "0x123".to_string(), is_portfolio_margin: true })]
    #[case(SubscriptionRequest::Trades { coin: "vntls:vCURSOR".into() })]
    #[case(SubscriptionRequest::L2Book { coin: "vntls:vCURSOR".into(), mantissa: None, n_sig_figs: None })]
    #[case(SubscriptionRequest::L2 { coin: "BTC".into(), mantissa: None, n_sig_figs: None })]
    #[case(SubscriptionRequest::L2 { coin: "xyz:NVDA".into(), mantissa: None, n_sig_figs: None })]
    #[case(SubscriptionRequest::Candle { coin: "vntls:vCURSOR".into(), interval: HyperliquidBarInterval::OneHour })]
    fn test_subscription_reconstruction(#[case] subscription: SubscriptionRequest) {
        let topic = subscription_topic(&subscription);
        let reconstructed = subscription_from_topic(&topic).expect("Failed to reconstruct");
        assert_eq!(subscription_topic(&reconstructed), topic);
    }

    #[rstest]
    fn malformed_post_payload_errors_omit_private_data() {
        let ws_client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Mainnet,
            None,
            TransportBackend::default(),
            None,
        );
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/ws_malformed_private_frames.json"
        ))
        .unwrap();

        for payload in fixtures["post_valid_payloads"].as_array().unwrap() {
            let parsed = ws_client.parse_post_action_payload(payload).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), *payload);
        }

        let payload = &fixtures["post_payload"];
        let e = ws_client.parse_post_action_payload(payload).unwrap_err();
        let diagnostic = e.to_string();
        let unexpected =
            HyperliquidError::decode(ws_client.post_decode_context(payload, "unexpected_info"))
                .to_string();

        assert!(matches!(e, HyperliquidError::Serde(_)));
        assert_eq!(
            diagnostic,
            format!(
                "serde error: Invalid WebSocket post response: class=action, client_id={}, payload_bytes={}, category=Data",
                ws_client.client_id,
                payload.to_string().len()
            )
        );
        assert_eq!(
            unexpected,
            format!(
                "decode error: Invalid WebSocket post response: class=action, client_id={}, payload_bytes={}, category=unexpected_info",
                ws_client.client_id,
                payload.to_string().len()
            )
        );

        for secret in fixtures["secrets"].as_array().unwrap() {
            let secret = secret.as_str().unwrap();
            assert!(!diagnostic.contains(secret));
            assert!(!unexpected.contains(secret));
        }
    }

    #[rstest]
    #[case("post_unexpected_status", "post_unexpected_status_bytes")]
    #[case("post_unexpected_status_string", "post_unexpected_status_string_bytes")]
    fn unknown_post_status_omits_private_data(#[case] payload_key: &str, #[case] bytes_key: &str) {
        let ws_client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Mainnet,
            None,
            TransportBackend::default(),
            None,
        );
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/ws_malformed_private_frames.json"
        ))
        .unwrap();
        let parsed = ws_client
            .parse_post_action_payload(&fixtures[payload_key])
            .unwrap();
        let cancel_errors = ws_client.cancel_response_errors(&parsed, 2);
        let failure = ws_client.check_post_action_response(parsed).unwrap_err();

        let PostRequestError::AfterDispatch(e) = failure else {
            panic!("unknown status must remain an ambiguous dispatched result");
        };

        let diagnostic = e.to_string();
        let debug = format!("{e:?}");
        let success = ws_client
            .parse_post_action_payload(&fixtures["post_valid_payloads"][0])
            .unwrap();
        let success = ws_client.check_post_action_response(success).unwrap();
        let rejected = ws_client
            .parse_post_action_payload(&fixtures["post_business_rejection"])
            .unwrap();
        let cancel_rejections = ws_client.cancel_response_errors(&rejected, 3);
        let rejected = ws_client.check_post_action_response(rejected).unwrap_err();

        let PostRequestError::Rejected { error, reason } = rejected else {
            panic!("known rejection must remain rejected");
        };

        assert!(matches!(&e, HyperliquidError::BadRequest(_)));
        assert_eq!(
            cancel_errors,
            vec![Some(format!("Cancel orders failed: {diagnostic}")); 2]
        );
        assert_eq!(
            cancel_rejections,
            vec![Some("Cancel orders failed: Known venue rejection".to_string()); 3]
        );
        assert_eq!(
            diagnostic,
            format!(
                "bad request: Invalid WebSocket post response: class=action, client_id={}, payload_bytes={}, category=unexpected_status",
                ws_client.client_id,
                fixtures[bytes_key].as_u64().unwrap(),
            )
        );
        assert_eq!(
            serde_json::to_value(success).unwrap(),
            fixtures["post_valid_payloads"][0]
        );
        assert!(matches!(&error, HyperliquidError::BadRequest(_)));
        assert_eq!(
            error.to_string(),
            "bad request: API error: Known venue rejection"
        );
        assert_eq!(reason, "Known venue rejection");

        for secret in fixtures["secrets"].as_array().unwrap() {
            let secret = secret.as_str().unwrap();
            assert!(!diagnostic.contains(secret));
            assert!(!debug.contains(secret));
            assert!(
                cancel_errors
                    .iter()
                    .all(|reason| !reason.as_ref().unwrap().contains(secret))
            );
        }
    }

    #[tokio::test]
    async fn malformed_submit_report_logs_omit_private_data() {
        let _capture = crate::websocket::handler::tests::capture_logs().await;

        let ws_client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Mainnet,
            None,
            TransportBackend::default(),
            None,
        );
        let signer = HyperliquidHttpClient::new(HyperliquidEnvironment::Mainnet, 10, None).unwrap();
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/ws_malformed_private_frames.json"
        ))
        .unwrap();
        let mut expected = Vec::new();

        for (payload, expected_bytes) in fixtures["post_report_payloads"]
            .as_array()
            .unwrap()
            .iter()
            .zip(fixtures["post_report_payload_bytes"].as_array().unwrap())
        {
            let response: HyperliquidExchangeResponse =
                serde_json::from_value(payload.clone()).unwrap();
            ensure_ws_action_accepted(&response, "Order submission").unwrap();
            let payload_bytes = HyperliquidWebSocketClient::response_bytes(&response);
            assert_eq!(payload_bytes as u64, expected_bytes.as_u64().unwrap());
            let single = signer.build_submit_order_report(
                InstrumentId::from("BTC-PERP.HYPERLIQUID"),
                ClientOrderId::from("PRIVATE_ORDER_SENTINEL"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("1"),
                TimeInForce::Gtc,
                Some(Price::from("12345")),
                None,
                response.clone(),
            );
            let batch =
                signer.build_submit_orders_reports(&[], HyperliquidExchangeGrouping::Na, response);

            for e in [single.as_ref().unwrap_err(), batch.as_ref().unwrap_err()] {
                assert!(
                    fixtures["secrets"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|secret| e.to_string().contains(secret.as_str().unwrap()))
                );
                expected.push(format!(
                    "Failed to build WebSocket submit report: class=order_status, client_id={}, payload_bytes={payload_bytes}, category=conversion; awaiting WS reconciliation",
                    ws_client.client_id,
                ));
            }

            let single = ws_client.resolve_submit_report(single, payload_bytes);
            let batch = ws_client.resolve_submit_report(batch, payload_bytes);
            assert!(single.is_none());
            assert_eq!(batch.len(), 0);
        }

        let success = ws_client.resolve_submit_report(Ok(Some(42_u64)), 123);
        assert_eq!(success, Some(42));
        let messages = crate::websocket::handler::tests::captured_logs();

        let diagnostics: Vec<_> = messages
            .iter()
            .filter(|message| {
                message.starts_with("Failed to build WebSocket submit report:")
                    && message.contains(&format!("client_id={},", ws_client.client_id))
            })
            .cloned()
            .collect();

        assert_eq!(diagnostics, expected);

        for secret in fixtures["secrets"].as_array().unwrap() {
            assert!(
                messages
                    .iter()
                    .all(|message| !message.contains(secret.as_str().unwrap()))
            );
        }
    }

    #[rstest]
    fn test_subscription_topic_candle() {
        let sub = SubscriptionRequest::Candle {
            coin: "BTC".into(),
            interval: HyperliquidBarInterval::OneHour,
        };

        let topic = subscription_topic(&sub);
        assert_eq!(topic, "candle:BTC:1h");
    }

    #[rstest]
    fn with_state_sink_survives_clone() {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        )
        .with_state_sink(SocketStateSink::new(|_| {}));

        let cloned = client.clone();
        assert!(client.socket_sink.is_some());
        assert!(cloned.socket_sink.is_some());
    }

    #[rstest]
    #[tokio::test]
    async fn standalone_state_sink_filters_stale_reconnect_notifications() {
        async fn connect_stale(
            client: &HyperliquidWebSocketClient,
            states: &Mutex<Vec<SocketState>>,
        ) -> WebSocketClient {
            states.lock().clear();
            let mut config = client.connection_config();
            config.reconnect_max_attempts = Some(0);
            let (handler, _rx) = channel_epoch_message_handler();
            let transport = client
                .connect_transport(config, handler, client.transport_state_sink())
                .await
                .unwrap();
            assert_eq!(*states.lock(), vec![SocketState::Connected]);
            transport
        }

        async fn assert_stale_suppressed(
            transport: WebSocketClient,
            states: &Mutex<Vec<SocketState>>,
            expected: &[SocketState],
        ) {
            assert_eq!(
                transport.reconnect_handle().request_reconnect(),
                ReconnectRequestOutcome::Accepted
            );
            assert_eq!(*states.lock(), expected);
            transport.disconnect().await;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await {
                        while ws.next().await.is_some() {}
                    }
                });
            }
        });

        let states = Arc::new(Mutex::new(Vec::new()));
        let sink_states = Arc::clone(&states);
        let connected = Arc::new(tokio::sync::Notify::new());
        let sink_connected = Arc::clone(&connected);
        let reentrant_client = Arc::new(Mutex::new(None::<HyperliquidWebSocketClient>));
        let callback_client = Arc::clone(&reentrant_client);
        let reentrant_results = Arc::new(Mutex::new(Vec::new()));
        let callback_results = Arc::clone(&reentrant_results);
        let sink = SocketStateSink::new(move |state| {
            sink_states.lock().push(state);
            if state == SocketState::Connected {
                sink_connected.notify_one();
            } else if let Some(client) = callback_client.lock().clone() {
                callback_results.lock().push(client.request_reconnect());
            }
        });

        let mut client = HyperliquidWebSocketClient::new(
            Some(format!("ws://{addr}")),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        )
        .with_state_sink(sink);
        let mut peer = client.clone();

        let stale = connect_stale(&client, &states).await;
        peer.connect().await.unwrap();
        assert_stale_suppressed(
            stale,
            &states,
            &[SocketState::Connected, SocketState::Connected],
        )
        .await;

        {
            let clear_reentrant = Arc::clone(&reentrant_client);
            let _reentrant_guard = TaskGroupGuard::new(&[], move || {
                clear_reentrant.lock().take();
            });
            *reentrant_client.lock() = Some(peer.clone());
            assert!(client.request_reconnect());
        }
        assert_eq!(*reentrant_results.lock(), vec![false]);
        assert_eq!(
            states.lock().get(..3),
            Some(
                &[
                    SocketState::Connected,
                    SocketState::Connected,
                    SocketState::Disconnected,
                ][..]
            )
        );
        // Stop the active reconnect loop before clearing `states` for subsequent checks.
        peer.disconnect().await.unwrap();

        let before_disconnect = connect_stale(&client, &states).await;
        peer.disconnect().await.unwrap();
        assert_stale_suppressed(before_disconnect, &states, &[SocketState::Connected]).await;

        let before_reset = connect_stale(&client, &states).await;
        client.reset_runtime_state();
        assert_stale_suppressed(before_reset, &states, &[SocketState::Connected]).await;

        let before_cancel = connect_stale(&client, &states).await;
        let (_init_tx, init_rx) = tokio::sync::oneshot::channel();
        let mode = Arc::new(AtomicU8::new(ConnectionMode::Active as u8));
        let mut init = Box::pin(client.wait_for_initialization(
            init_rx,
            mode,
            before_cancel.reconnect_handle(),
        ));
        let polled =
            std::future::poll_fn(|cx| std::task::Poll::Ready(init.as_mut().poll(cx))).await;
        assert!(polled.is_pending());
        drop(init);
        assert_stale_suppressed(before_cancel, &states, &[SocketState::Connected]).await;

        // Cancelling connect() while parked on cmd_tx.write() triggers sink_guard.
        let sink_counter = client.socket_sink_generation.counter();
        let gen_before = sink_counter.load(Ordering::Acquire);
        let cmd_guard = client.cmd_tx.read().await;
        states.lock().clear();
        {
            let mut pending_connect = Box::pin(peer.connect());
            tokio::select! {
                res = &mut pending_connect => panic!("connect should park on cmd_tx: {res:?}"),
                () = async {
                    while states.lock().is_empty() {
                        connected.notified().await;
                    }
                } => {}
            }
        }
        drop(cmd_guard);
        assert_eq!(sink_counter.load(Ordering::Acquire), gen_before + 2);

        // Hold an extra task_handle Arc so HyperliquidWebSocketClient::drop skips its
        // strong_count == 1 fast path, verifying SocketSinkGeneration::drop independently.
        let before_drop = connect_stale(&client, &states).await;
        let active_gen = sink_counter.load(Ordering::Acquire);
        let _hold_task_handle = Arc::clone(&client.task_handle);
        drop(peer);
        assert_eq!(sink_counter.load(Ordering::Acquire), active_gen);
        drop(client);
        assert_stale_suppressed(before_drop, &states, &[SocketState::Connected]).await;

        server.abort();
    }

    #[rstest]
    fn clone_can_own_socket_registration() {
        let registry = SocketReconnectRegistry::default();
        let endpoint = Ustr::from("hyperliquid-data-streams");
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        )
        .with_socket_control(SocketControl::with_registry(
            ClientId::from("HYPERLIQUID"),
            None,
            endpoint,
            &registry,
        ));
        let cloned = client.clone();
        let _sink = cloned.socket_control.as_ref().unwrap().sink();
        cloned
            .socket_control
            .as_ref()
            .unwrap()
            .register(|| ReconnectRequestOutcome::Accepted);

        assert!(cloned.socket_control.is_some());
        assert!(cloned.socket_sink.is_none());
        assert!(
            registry
                .handle(ClientId::from("HYPERLIQUID"), endpoint)
                .is_some()
        );

        client.socket_control.as_ref().unwrap().deregister();
        assert!(
            registry
                .handle(ClientId::from("HYPERLIQUID"), endpoint)
                .is_some()
        );

        let handle = registry
            .handle(ClientId::from("HYPERLIQUID"), endpoint)
            .unwrap();
        assert_eq!(
            handle.request_reconnect(),
            SocketReconnectRequestOutcome::Accepted
        );
        drop(cloned);
        assert!(
            registry
                .handle(ClientId::from("HYPERLIQUID"), endpoint)
                .is_none()
        );
    }

    #[rstest]
    fn set_post_timeout_updates_client_and_clone() {
        let mut client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let timeout = std::time::Duration::from_secs(7);

        client.set_post_timeout(timeout);

        assert_eq!(client.post_timeout, timeout);
        assert_eq!(client.clone().post_timeout, timeout);
    }

    #[rstest]
    #[tokio::test]
    async fn post_action_command_without_credentials_is_not_sent() {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let signer = HyperliquidHttpClient::new(HyperliquidEnvironment::Testnet, 10, None).unwrap();
        let action = HyperliquidExchangeAction::Cancel {
            cancels: Vec::new(),
            fast: None,
        };
        let result = client.post_action_command(&signer, &action).await;
        let PostRequestError::BeforeDispatch(error) = result.unwrap_err() else {
            panic!("Expected failure before dispatch");
        };
        assert_eq!(
            error.to_string(),
            "auth error: credentials required for exchange operations"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn wait_for_subscriptions_confirmed_waits_for_pending_topics() {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let topic = "orderUpdates:0xabc";
        client.subscriptions.mark_subscribe(topic);

        let pending = client
            .wait_for_subscriptions_confirmed(Duration::from_millis(30))
            .await;
        client.subscriptions.confirm_subscribe(topic);
        let confirmed = client
            .wait_for_subscriptions_confirmed(Duration::from_millis(30))
            .await;

        assert_eq!(
            pending.unwrap_err().to_string(),
            r#"Subscriptions still pending after 30ms: ["orderUpdates:0xabc"]"#,
        );
        assert!(confirmed.is_ok());
    }

    #[tokio::test]
    async fn failed_connect_releases_connection_slot() {
        let mut client = HyperliquidWebSocketClient::new(
            Some("invalid-websocket-url".to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let available_before = client.rate_limits.connection_slots.available_permits();

        client
            .connect()
            .await
            .expect_err("invalid URL should fail the connection attempt");

        assert!(client.connection_permit.lock().is_none());
        assert_eq!(
            client.rate_limits.connection_slots.available_permits(),
            available_before
        );
    }

    #[rstest]
    fn reconciliation_slots_follow_the_last_transport_state_sink() {
        let mut client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );

        client.rate_limits = Arc::new(WebSocketRateLimits::new());
        let limits = &client.rate_limits;
        let user = "0x000000000000000000000000000000000000000a";
        let dexes = [None, Some(Ustr::from("xyz"))];
        let subscriptions = ReconciliationSubscriptions::new(user, &dexes);
        let sink = client
            .reserve_reconciliation_socket(&subscriptions)
            .unwrap();
        let reader = sink.clone();
        let writer = sink.clone();
        drop((sink, reader));

        for index in 0..HYPERLIQUID_WS_SUBSCRIPTION_USERS_MAX - 1 {
            limits
                .reserve_subscription_key(0, format!("other:{index}"), Some(&index.to_string()))
                .unwrap();
        }

        let slots_while_writer_alive = limits.connection_slots.available_permits();
        let limited_while_writer_alive =
            limits.reserve_subscription_key(0, "next".to_string(), Some("next"));
        drop(writer);
        let slots_after_writer_exit = limits.connection_slots.available_permits();
        let reserved_after_writer_exit = limits
            .reserve_subscription_key(0, "next".to_string(), Some("next"))
            .unwrap();

        assert_eq!(slots_while_writer_alive, HYPERLIQUID_WS_CONNECTIONS_MAX - 1);
        assert_eq!(
            limited_while_writer_alive.unwrap_err(),
            format!(
                "Hyperliquid allows at most {HYPERLIQUID_WS_SUBSCRIPTION_USERS_MAX} unique users in WebSocket subscriptions per route"
            )
        );
        assert_eq!(slots_after_writer_exit, HYPERLIQUID_WS_CONNECTIONS_MAX);
        assert!(reserved_after_writer_exit);
    }

    #[tokio::test]
    async fn cancelled_reconciliation_snapshot_retains_slots_until_transport_closes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (subscribed, subscription) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            subscribed
                .send(socket.next().await.unwrap().unwrap())
                .unwrap();

            while let Some(Ok(message)) = socket.next().await {
                if message.is_close() {
                    return true;
                }
            }

            false
        });

        let client = HyperliquidWebSocketClient::new(
            Some(format!("ws://{addr}")),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );

        let limits = &client.rate_limits;
        let _other_connections = Arc::clone(&limits.connection_slots)
            .try_acquire_many_owned(u32::try_from(HYPERLIQUID_WS_CONNECTIONS_MAX - 1).unwrap())
            .unwrap();

        for index in 0..HYPERLIQUID_WS_SUBSCRIPTION_USERS_MAX - 1 {
            limits
                .reserve_subscription_key(0, format!("other:{index}"), Some(&index.to_string()))
                .unwrap();
        }

        let user = "0x000000000000000000000000000000000000000a";
        let dexes = [None, Some(Ustr::from("xyz"))];
        let mut snapshot = Box::pin(client.request_reconciliation_snapshot(user, &dexes));
        let request = tokio::select! {
            result = &mut snapshot => panic!("snapshot ended before cancellation: {result:?}"),
            request = tokio::time::timeout(Duration::from_secs(2), subscription) => request.unwrap().unwrap(),
        };
        drop(snapshot);
        let connection_limited = client.reserve_connection().unwrap_err();
        let subscription_limited = limits
            .reserve_subscription_key(0, "next".to_string(), Some("next"))
            .unwrap_err();

        let server_closed = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        let available =
            tokio::time::timeout(Duration::from_secs(2), limits.connection_slots.acquire()).await;
        let subscription_released = limits
            .reserve_subscription_key(0, "next".to_string(), Some("next"))
            .unwrap();

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(request.to_text().unwrap()).unwrap(),
            serde_json::json!({
                "method": "subscribe",
                "subscription": {"type": "openOrders", "user": user, "dex": "xyz"},
            })
        );
        assert_eq!(
            connection_limited.to_string(),
            format!(
                "Hyperliquid allows at most {HYPERLIQUID_WS_CONNECTIONS_MAX} WebSocket connections per route"
            )
        );
        assert_eq!(
            subscription_limited,
            format!(
                "Hyperliquid allows at most {HYPERLIQUID_WS_SUBSCRIPTION_USERS_MAX} unique users in WebSocket subscriptions per route"
            )
        );
        assert!(server_closed);
        assert!(available.unwrap().is_ok());
        assert!(subscription_released);
    }

    #[rstest]
    #[case::before_dispatch(false)]
    #[case::after_dispatch(true)]
    #[tokio::test(start_paused = true)]
    async fn post_request_timeout_preserves_dispatch_evidence(#[case] dispatched: bool) {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write().await = tx;
        let timeout = if dispatched {
            Duration::from_millis(100)
        } else {
            Duration::ZERO
        };
        let started = tokio::time::Instant::now();
        let failure = client
            .send_post_request_result(
                PostRequest::Info {
                    payload: serde_json::json!({"type": "meta"}),
                },
                timeout,
            )
            .await
            .unwrap_err();

        assert_eq!(tokio::time::Instant::now() - started, timeout);

        if dispatched {
            assert!(matches!(
                failure,
                PostRequestError::AfterDispatch(HyperliquidError::Timeout)
            ));
            let HandlerCommand::Post {
                id,
                request,
                deadline,
                cancellation_token,
            } = rx.try_recv().unwrap()
            else {
                panic!("Expected post command");
            };
            assert_eq!(id, 1);
            assert_eq!(
                serde_json::to_value(request).unwrap(),
                serde_json::json!({"type": "info", "payload": {"type": "meta"}})
            );
            assert_eq!(deadline, started + timeout);
            assert!(cancellation_token.is_cancelled());
        } else {
            assert!(matches!(
                failure,
                PostRequestError::BeforeDispatch(HyperliquidError::Timeout)
            ));
        }
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn send_post_request_times_out_while_waiting_for_inflight_slot() {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let mut receivers = Vec::with_capacity(HYPERLIQUID_WS_POST_INFLIGHT_MAX);
        for offset in 0..HYPERLIQUID_WS_POST_INFLIGHT_MAX {
            receivers.push(
                client
                    .post_router
                    .register(10_000 + offset as u64)
                    .await
                    .unwrap(),
            );
        }

        let err = client
            .send_post_request(
                PostRequest::Info {
                    payload: serde_json::json!({"type": "clearinghouseState", "user": "0x0"}),
                },
                std::time::Duration::from_millis(25),
            )
            .await
            .expect_err("request should timeout before acquiring an inflight slot");

        assert!(matches!(err, HyperliquidError::Timeout));
        assert_eq!(receivers.len(), HYPERLIQUID_WS_POST_INFLIGHT_MAX);
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn send_post_request_shares_inflight_limit_across_clients() {
        let url = Some("wss://shared-post-limit.test/ws".to_string());
        let first = HyperliquidWebSocketClient::new(
            url.clone(),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let second = HyperliquidWebSocketClient::new(
            url,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let mut receivers = Vec::with_capacity(HYPERLIQUID_WS_POST_INFLIGHT_MAX);

        for offset in 0..HYPERLIQUID_WS_POST_INFLIGHT_MAX / 2 {
            receivers.push(first.post_router.register(offset as u64).await.unwrap());
            receivers.push(
                second
                    .post_router
                    .register(10_000 + offset as u64)
                    .await
                    .unwrap(),
            );
        }

        let error = second
            .send_post_request(
                PostRequest::Info {
                    payload: serde_json::json!({"type": "meta"}),
                },
                Duration::from_millis(25),
            )
            .await
            .expect_err("shared in-flight limit should block the next post");

        assert!(matches!(error, HyperliquidError::Timeout));
        assert_eq!(receivers.len(), HYPERLIQUID_WS_POST_INFLIGHT_MAX);
    }

    #[rstest]
    fn subscription_limit_is_rejected_before_queueing_across_clients() {
        let url = Some("wss://shared-subscription-limit.test/ws".to_string());
        let first = HyperliquidWebSocketClient::new(
            url.clone(),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let second = HyperliquidWebSocketClient::new(
            url,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();

        for index in 0..HYPERLIQUID_WS_SUBSCRIPTIONS_MAX {
            let subscription = SubscriptionRequest::Trades {
                coin: Ustr::from(&format!("COIN-{index}")),
            };
            let client = if index % 2 == 0 { &first } else { &second };
            client.send_subscription(&cmd_tx, subscription).unwrap();
        }

        let error = first
            .send_subscription(
                &cmd_tx,
                SubscriptionRequest::Trades {
                    coin: Ustr::from("OVER-LIMIT"),
                },
            )
            .expect_err("shared subscription limit should reject the next subscription");

        assert!(error.to_string().contains("at most 1000"));
        assert_eq!(cmd_rx.len(), HYPERLIQUID_WS_SUBSCRIPTIONS_MAX);
    }

    #[rstest]
    #[case::snapshot(HyperliquidBookFeed::L2Book)]
    #[case::compact(HyperliquidBookFeed::L2)]
    #[tokio::test]
    async fn subscribe_book_gated_at_subscription_limit_releases_book_stream(
        #[case] book_feed: HyperliquidBookFeed,
    ) {
        let client = HyperliquidWebSocketClient::new_with_book_feed(
            Some(format!("wss://gated-book-limit-{book_feed:?}.test/ws")),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
            book_feed,
        );
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let coin = instrument.raw_symbol().inner();
        client.cache_instrument(instrument.clone());
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write().await = cmd_tx.clone();

        for index in 0..HYPERLIQUID_WS_SUBSCRIPTIONS_MAX {
            let subscription = SubscriptionRequest::Trades {
                coin: Ustr::from(&format!("COIN-{index}")),
            };

            client.send_subscription(&cmd_tx, subscription).unwrap();
        }

        let error = match book_feed {
            HyperliquidBookFeed::L2Book => client
                .subscribe_book_gated(
                    instrument.id(),
                    None,
                    None,
                    CancellationToken::new(),
                    SnapshotGate::default(),
                )
                .await
                .expect_err("subscription limit should reject the book stream")
                .to_string(),
            HyperliquidBookFeed::L2 => client
                .subscribe_compact_book(
                    instrument.id(),
                    BookStreamUse::Depth,
                    BookStreamOptions::default(),
                    CancellationToken::new(),
                    &BookSyncTracker::default(),
                )
                .await
                .expect_err("subscription limit should reject the book stream")
                .to_string(),
        };
        assert!(error.contains("at most 1000"));
        assert_eq!(client.book_streams.options(&coin), None);
    }

    #[rstest]
    #[tokio::test]
    async fn concurrent_book_commands_preserve_the_surviving_use(
        #[values(HyperliquidBookFeed::L2Book, HyperliquidBookFeed::L2)] feed: HyperliquidBookFeed,
        #[values(false, true)] initial_depth: bool,
        #[values(false, true)] unsubscribe_first: bool,
    ) {
        let (mut client, listener, mut socket) = connect_book_test_client(feed).await;
        let instrument_id = InstrumentId::from(BOOK_TEST_INSTRUMENT);

        let subscribe = async |client: &HyperliquidWebSocketClient, depth, n_sig_figs, mantissa| {
            if depth {
                client
                    .subscribe_book_depth_with_options(instrument_id, n_sig_figs, mantissa)
                    .await
            } else {
                client
                    .subscribe_book_with_options(instrument_id, n_sig_figs, mantissa)
                    .await
            }
        };

        subscribe(&client, initial_depth, Some(4), None)
            .await
            .unwrap();
        let initial = book_test_subscription(feed, 4, None);
        let request = next_book_test_request(&mut socket).await;
        assert_eq!(
            request,
            json!({"method": "subscribe", "subscription": initial})
        );
        acknowledge_book_test_request(&mut socket, request).await;
        assert_book_test_publication(&mut client, &mut socket, feed, initial_depth, true).await;

        let surviving_depth = !initial_depth;
        let releasing_client = client.clone();
        let subscribing_client = client.clone();
        let commands = client.cmd_tx.read().await;

        let mut unsubscribe = Box::pin(async {
            if initial_depth {
                releasing_client.unsubscribe_book_depth(instrument_id).await
            } else {
                releasing_client.unsubscribe_book(instrument_id).await
            }
        });

        let mut subscribe = Box::pin(subscribe(
            &subscribing_client,
            surviving_depth,
            Some(5),
            Some(2),
        ));

        // Queue both operations before either can change the registry
        if unsubscribe_first {
            assert!(futures_util::poll!(unsubscribe.as_mut()).is_pending());
            assert!(futures_util::poll!(subscribe.as_mut()).is_pending());
        } else {
            assert!(futures_util::poll!(subscribe.as_mut()).is_pending());
            assert!(futures_util::poll!(unsubscribe.as_mut()).is_pending());
        }

        drop(commands);
        tokio::try_join!(unsubscribe, subscribe).unwrap();

        let surviving = if unsubscribe_first {
            let replacement = book_test_subscription(feed, 5, Some(2));
            let unsubscribe = next_book_test_request(&mut socket).await;
            let subscribe = next_book_test_request(&mut socket).await;
            assert_eq!(
                unsubscribe,
                json!({"method": "unsubscribe", "subscription": initial})
            );
            assert_eq!(
                subscribe,
                json!({"method": "subscribe", "subscription": replacement})
            );
            acknowledge_book_test_request(&mut socket, unsubscribe).await;
            acknowledge_book_test_request(&mut socket, subscribe).await;
            replacement
        } else {
            // A following quote command reaches the wire without reopening the shared book
            client.subscribe_quotes(instrument_id).await.unwrap();
            client.unsubscribe_quotes(instrument_id).await.unwrap();

            for method in ["subscribe", "unsubscribe"] {
                let request = next_book_test_request(&mut socket).await;
                let expected =
                    json!({"method": method, "subscription": {"type": "bbo", "coin": "BTC"}});
                assert_eq!(request, expected);
                acknowledge_book_test_request(&mut socket, request).await;
            }

            initial
        };

        assert_book_test_publication(
            &mut client,
            &mut socket,
            feed,
            surviving_depth,
            unsubscribe_first,
        )
        .await;

        assert!(client.request_reconnect());
        let mut socket = accept_book_test_socket(&listener).await;
        assert!(matches!(
            next_book_test_event(&mut client).await,
            NautilusWsMessage::Reconnected
        ));
        let replay = next_book_test_request(&mut socket).await;
        assert_eq!(
            replay,
            json!({"method": "subscribe", "subscription": surviving})
        );
        acknowledge_book_test_request(&mut socket, replay).await;
        assert_book_test_publication(&mut client, &mut socket, feed, surviving_depth, true).await;
        client.disconnect().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn rejected_book_depth_does_not_leak_to_deltas(
        #[values(HyperliquidBookFeed::L2Book, HyperliquidBookFeed::L2)] feed: HyperliquidBookFeed,
    ) {
        let (mut client, _, mut socket) = connect_book_test_client(feed).await;
        let instrument_id = InstrumentId::from(BOOK_TEST_INSTRUMENT);

        for index in 0..HYPERLIQUID_WS_SUBSCRIPTIONS_MAX {
            let key = format!("trades:fill-capacity-{index}");
            assert_eq!(
                client
                    .rate_limits
                    .reserve_subscription_key(client.client_id, key, None),
                Ok(true)
            );
        }

        let error = client
            .subscribe_book_depth_with_options(instrument_id, Some(4), None)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Hyperliquid allows at most {HYPERLIQUID_WS_SUBSCRIPTIONS_MAX} WebSocket subscriptions per route"
            )
        );
        assert_eq!(client.book_streams.options(&Ustr::from("BTC")), None);

        client
            .rate_limits
            .release_subscription(client.client_id, "trades:fill-capacity-0");
        client
            .subscribe_book_with_options(instrument_id, Some(5), Some(2))
            .await
            .unwrap();
        let request = next_book_test_request(&mut socket).await;
        assert_eq!(
            request,
            json!({"method": "subscribe", "subscription": book_test_subscription(feed, 5, Some(2))})
        );
        acknowledge_book_test_request(&mut socket, request).await;
        assert_book_test_publication(&mut client, &mut socket, feed, false, true).await;
        assert_book_test_publication(&mut client, &mut socket, feed, false, false).await;
        client.disconnect().await.unwrap();
    }

    async fn connect_book_test_client(
        feed: HyperliquidBookFeed,
    ) -> (
        HyperliquidWebSocketClient,
        tokio::net::TcpListener,
        WebSocketStream<tokio::net::TcpStream>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = HyperliquidWebSocketClient::new_with_book_feed(
            Some(format!("ws://{}", listener.local_addr().unwrap())),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
            feed,
        );
        let mut instrument = crypto_perpetual_ethusdt();
        let instrument_id = InstrumentId::from(BOOK_TEST_INSTRUMENT);
        (instrument.id, instrument.raw_symbol) = (instrument_id, Symbol::from("BTC"));
        client.cache_instrument(InstrumentAny::CryptoPerpetual(instrument));
        let (result, socket) = tokio::join!(client.connect(), accept_book_test_socket(&listener));
        result.unwrap();
        (client, listener, socket)
    }

    async fn accept_book_test_socket(
        listener: &tokio::net::TcpListener,
    ) -> WebSocketStream<tokio::net::TcpStream> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        })
        .await
        .expect("book test socket must connect")
    }

    fn book_test_subscription(
        feed: HyperliquidBookFeed,
        figures: u32,
        mantissa: Option<u32>,
    ) -> Value {
        let (mut subscription, mantissa_key) = match feed {
            HyperliquidBookFeed::L2Book => (
                json!({"type": "l2Book", "coin": "BTC", "nSigFigs": figures}),
                "mantissa",
            ),
            HyperliquidBookFeed::L2 => (json!({"type": "l2", "c": "BTC", "s": figures}), "m"),
        };

        if let Some(mantissa) = mantissa {
            subscription[mantissa_key] = json!(mantissa);
        }

        subscription
    }

    async fn next_book_test_request(socket: &mut WebSocketStream<tokio::net::TcpStream>) -> Value {
        let request = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("book test request must reach the socket")
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        serde_json::from_str(request.as_str()).unwrap()
    }

    async fn acknowledge_book_test_request(
        socket: &mut WebSocketStream<tokio::net::TcpStream>,
        request: Value,
    ) {
        let ack = json!({"channel": "subscriptionResponse", "data": request});
        socket
            .send(Message::Text(ack.to_string().into()))
            .await
            .unwrap();
    }

    async fn next_book_test_event(client: &mut HyperliquidWebSocketClient) -> NautilusWsMessage {
        tokio::time::timeout(Duration::from_secs(5), client.next_event())
            .await
            .expect("book test event must reach the client")
            .unwrap()
    }

    async fn assert_book_test_publication(
        client: &mut HyperliquidWebSocketClient,
        socket: &mut WebSocketStream<tokio::net::TcpStream>,
        feed: HyperliquidBookFeed,
        expected_depth: bool,
        initial: bool,
    ) {
        let instrument_id = InstrumentId::from(BOOK_TEST_INSTRUMENT);
        let capture: Value =
            serde_json::from_str(include_str!("../../test_data/ws_l2_capture.json")).unwrap();
        let snapshot = &capture["snapshot"];

        let (frame, time) = match (feed, initial) {
            (HyperliquidBookFeed::L2Book, true) => {
                let first: Value =
                    serde_json::from_str(include_str!("../../test_data/ws_book_data.json"))
                        .unwrap();

                (
                    json!({"channel": "l2Book", "data": first}),
                    1_703_875_200_000,
                )
            }
            (HyperliquidBookFeed::L2Book, false) => (
                json!({"channel": "l2Book", "data": snapshot["data"]["s"]}),
                1_793_945_698_191,
            ),
            (HyperliquidBookFeed::L2, true) => (snapshot.clone(), 1_793_945_698_191),
            (HyperliquidBookFeed::L2, false) => (capture["update"].clone(), 1_793_945_698_742),
        };

        let ts_event = millis_to_nanos(time).unwrap();
        socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        let expected = (instrument_id, ts_event);

        match (feed, next_book_test_event(client).await) {
            (
                HyperliquidBookFeed::L2,
                NautilusWsMessage::CompactBook {
                    deltas,
                    depth,
                    is_snapshot,
                    ..
                },
            ) => {
                assert_eq!((deltas.instrument_id, deltas.ts_event), expected);
                assert_eq!(is_snapshot, initial);
                assert_eq!(
                    depth.map(|depth| (depth.instrument_id, depth.ts_event)),
                    expected_depth.then_some(expected)
                );
            }
            (HyperliquidBookFeed::L2Book, NautilusWsMessage::Deltas(deltas)) => {
                assert_eq!((deltas.instrument_id, deltas.ts_event), expected);

                if expected_depth {
                    let NautilusWsMessage::Depth(depth) = next_book_test_event(client).await else {
                        panic!("Expected native depth immediately after deltas");
                    };

                    assert_eq!((depth.instrument_id, depth.ts_event), expected);
                }
            }
            (_, event) => panic!("Unexpected book event: {event:?}"),
        }
    }

    #[rstest]
    fn stream_resubscribe_queues_one_atomic_command() {
        let client = HyperliquidWebSocketClient::new(
            Some("wss://atomic-resubscribe.test/ws".to_string()),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let subscription = SubscriptionRequest::Bbo {
            coin: Ustr::from("BTC"),
        };

        client
            .send_stream_resubscribe(&cmd_tx, subscription)
            .unwrap();

        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(HandlerCommand::Resubscribe { subscription })
                if subscription_to_key(&subscription) == "bbo:BTC"
        ));
        assert!(matches!(
            cmd_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn send_post_request_uses_deadline_while_waiting_for_command_channel() {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let _cmd_tx = client.cmd_tx.write().await;
        let timeout = Duration::from_millis(100);
        let started = tokio::time::Instant::now();

        let error = client
            .send_post_request(
                PostRequest::Info {
                    payload: serde_json::json!({"type": "clearinghouseState", "user": "0x0"}),
                },
                timeout,
            )
            .await
            .unwrap_err();

        assert!(matches!(error, HyperliquidError::Timeout));
        assert_eq!(tokio::time::Instant::now() - started, timeout);
        client
            .post_router
            .register(1)
            .await
            .expect("post ID should be reusable when timeout returns");
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn post_response_ready_before_deadline_wins_deadline_race() {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let id = 1;
        let cancellation_token = CancellationToken::new();
        let rx = client
            .post_router
            .register_with_cancellation(id, &cancellation_token)
            .await
            .unwrap();
        let payload = serde_json::json!({"type": "meta", "data": {"universe": []}});
        client
            .post_router
            .complete(PostResponse {
                id,
                response: PostResponsePayload::Info {
                    payload: payload.clone(),
                },
            })
            .await;

        let response = client
            .await_post_response(id, rx, tokio::time::Instant::now(), &cancellation_token)
            .await
            .expect("ready response should win");

        assert_eq!(response.id, id);
        let PostResponsePayload::Info {
            payload: response_payload,
        } = response.response
        else {
            panic!("expected info response");
        };
        assert_eq!(response_payload, payload);
    }

    #[rstest]
    #[tokio::test]
    async fn dropping_post_request_cancels_work_and_releases_registration() {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write().await = cmd_tx;
        let request_client = client.clone();
        let task = tokio::spawn(async move {
            request_client
                .send_post_request(
                    PostRequest::Info {
                        payload: serde_json::json!({"type": "userRateLimit", "user": "0x123"}),
                    },
                    Duration::from_secs(60),
                )
                .await
        });
        let command = cmd_rx.recv().await.expect("post command should be queued");
        let HandlerCommand::Post {
            id,
            cancellation_token,
            ..
        } = command
        else {
            panic!("expected post command");
        };

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(cancellation_token.is_cancelled());

        let reused = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match client.post_router.register(id).await {
                    Ok(rx) => break Ok(rx),
                    Err(e) if e.to_string().contains("already registered") => {
                        tokio::task::yield_now().await;
                    }
                    Err(e) => break Err(e),
                }
            }
        })
        .await
        .expect("post ID should be reusable after cancellation")
        .expect("post ID reuse should succeed");
        client
            .post_router
            .cancel_registration(id, &cancellation_token)
            .await;
        client
            .post_router
            .register(id)
            .await
            .expect_err("stale cancellation must not remove the reused registration");

        let mut receivers = vec![reused];
        tokio::time::timeout(Duration::from_secs(1), async {
            for offset in 1..HYPERLIQUID_WS_POST_INFLIGHT_MAX {
                receivers.push(
                    client
                        .post_router
                        .register(10_000 + offset as u64)
                        .await
                        .unwrap(),
                );
            }
        })
        .await
        .expect("cancellation should release the inflight permit");

        assert_eq!(receivers.len(), HYPERLIQUID_WS_POST_INFLIGHT_MAX);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn post_timeout_after_queueing_preserves_unknown_outcome_and_releases_registration() {
        let client = HyperliquidWebSocketClient::new(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *client.cmd_tx.write().await = cmd_tx;
        let request_client = client.clone();
        let task = tokio::spawn(async move {
            request_client
                .send_post_request(
                    PostRequest::Info {
                        payload: serde_json::json!({"type": "userRateLimit", "user": "0x123"}),
                    },
                    Duration::from_millis(100),
                )
                .await
        });
        let command = cmd_rx.recv().await.expect("post command should be queued");
        let HandlerCommand::Post {
            id,
            cancellation_token,
            ..
        } = command
        else {
            panic!("expected post command");
        };

        let error = task.await.unwrap().unwrap_err();

        assert!(matches!(&error, HyperliquidError::Timeout));
        assert!(error.is_transport_error());
        assert!(cancellation_token.is_cancelled());
        client
            .post_router
            .register(id)
            .await
            .expect("post ID should be reusable when timeout returns");
    }

    #[rstest]
    fn cancel_errors_for_requests_accepts_empty_as_success() {
        let errors = cancel_errors_for_requests(Vec::new(), 2).unwrap();

        assert_eq!(errors, vec![None, None]);
    }

    #[rstest]
    fn cancel_errors_for_requests_rejects_status_count_mismatch() {
        let err = cancel_errors_for_requests(vec![None], 2).expect_err("mismatch should fail");

        assert!(
            err.to_string()
                .contains("returned 1 statuses for 2 cancels")
        );
    }

    #[rstest]
    fn test_post_payload_error_maps_rate_limit() {
        let err = map_post_payload_error("429 Too Many Requests".to_string(), 3);

        assert!(matches!(
            err,
            HyperliquidError::RateLimit {
                scope: "exchange",
                weight: 3,
                retry_after_ms: None,
            }
        ));
    }

    #[rstest]
    #[case("401 Unauthorized")]
    #[case("HTTP 403: forbidden")]
    #[case("invalid signature")]
    #[case("authentication failed")]
    fn test_post_payload_error_maps_auth(#[case] payload: &str) {
        let err = map_post_payload_error(payload.to_string(), 1);

        assert!(matches!(err, HyperliquidError::Auth(_)));
    }

    #[rstest]
    #[case("400 Bad Request")]
    #[case("HTTP 400: malformed payload")]
    #[case("bad request: missing action")]
    fn test_post_payload_error_maps_bad_request(#[case] payload: &str) {
        let err = map_post_payload_error(payload.to_string(), 1);

        assert!(matches!(err, HyperliquidError::BadRequest(_)));
    }

    #[rstest]
    #[case("500 Internal Server Error")]
    #[case("HTTP 503: service unavailable")]
    fn test_post_payload_error_maps_exchange_status(#[case] payload: &str) {
        let err = map_post_payload_error(payload.to_string(), 1);

        assert!(matches!(err, HyperliquidError::Exchange(_)));
    }

    #[rstest]
    #[case("order 429001 rejected")]
    #[case("asset 5001 is not tradable")]
    #[case("authoritative nonce window exceeded")]
    fn test_post_payload_error_does_not_match_embedded_codes_or_words(#[case] payload: &str) {
        let err = map_post_payload_error(payload.to_string(), 1);

        assert!(matches!(err, HyperliquidError::Exchange(_)));
    }

    fn outcome_instrument(raw_symbol: &str, symbol: &str, expiration_ns: u64) -> InstrumentAny {
        let instrument_id = InstrumentId::from(format!("{symbol}.HYPERLIQUID").as_str());
        let outcome = BinaryOption::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::from(raw_symbol))
            .asset_class(AssetClass::Alternative)
            .currency(Currency::USDC())
            .activation_ns(UnixNanos::from(1_000_000_000))
            .expiration_ns(UnixNanos::from(expiration_ns))
            .price_precision(5)
            .size_precision(0)
            .price_increment(Price::from("0.00001"))
            .size_increment(Quantity::from("1"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();

        InstrumentAny::BinaryOption(outcome)
    }

    #[rstest]
    fn test_is_expired_outcome_subscription_filters_only_expired_outcomes() {
        let mut instruments = AHashMap::new();
        instruments.insert(
            Ustr::from("#663100"),
            outcome_instrument("#663100", "66310-YES-OUTCOME", 1_700_000_000_000_000_000),
        );
        instruments.insert(
            Ustr::from("#716910"),
            outcome_instrument("#716910", "71691-YES-OUTCOME", 1_900_000_000_000_000_000),
        );
        instruments.insert(
            Ustr::from("#716920"),
            outcome_instrument("#716920", "71692-YES-OUTCOME", 0),
        );

        let now_ns = UnixNanos::from(1_800_000_000_000_000_000);

        let expired_book = SubscriptionRequest::L2Book {
            coin: Ustr::from("#663100"),
            mantissa: None,
            n_sig_figs: None,
        };

        let active_book = SubscriptionRequest::L2Book {
            coin: Ustr::from("#716910"),
            mantissa: None,
            n_sig_figs: None,
        };

        let unset_expiry_trades = SubscriptionRequest::Trades {
            coin: Ustr::from("#716920"),
        };

        let non_outcome_book = SubscriptionRequest::L2Book {
            coin: Ustr::from("BTC"),
            mantissa: None,
            n_sig_figs: None,
        };

        assert!(is_expired_outcome_subscription(
            &expired_book,
            &instruments,
            now_ns,
        ));
        assert!(!is_expired_outcome_subscription(
            &active_book,
            &instruments,
            now_ns,
        ));
        assert!(!is_expired_outcome_subscription(
            &unset_expiry_trades,
            &instruments,
            now_ns,
        ));
        assert!(!is_expired_outcome_subscription(
            &non_outcome_book,
            &instruments,
            now_ns,
        ));
    }

    #[rstest]
    #[case::l2_book(HyperliquidBookFeed::L2Book)]
    #[case::l2(HyperliquidBookFeed::L2)]
    fn registered_streams_are_not_skipped_expired(#[case] book_feed: HyperliquidBookFeed) {
        let client = HyperliquidWebSocketClient::new_with_book_feed(
            None,
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
            book_feed,
        );
        let instrument =
            outcome_instrument("#663100", "66310-YES-OUTCOME", 1_700_000_000_000_000_000);
        let instrument_id = instrument.id();
        let coin = instrument.raw_symbol().inner();
        client.cache_instrument(instrument);

        for subscription in [
            client.book_subscription(coin, BookStreamOptions::default()),
            SubscriptionRequest::Bbo { coin },
        ] {
            let topic = subscription_to_key(&subscription);
            client.skipped_expired_topics.insert(topic, ());
        }

        let skipped = (
            client.is_skipped_expired_book(&instrument_id),
            client.is_skipped_expired_quote(&instrument_id),
        );

        client.register_book_stream(coin, BookStreamUse::Deltas, None, None);
        client.quote_streams.insert(coin, ());

        let registered = (
            client.is_skipped_expired_book(&instrument_id),
            client.is_skipped_expired_quote(&instrument_id),
        );

        assert_eq!(skipped, (true, true));
        assert_eq!(registered, (false, false));
    }

    #[tokio::test]
    async fn reconnect_skips_expired_hip4_outcome_book_deltas_and_cleans_state() {
        let expired_coin = Ustr::from("#663100");
        let active_coin = Ustr::from("#716910");
        let expired_instrument =
            outcome_instrument("#663100", "66310-YES-OUTCOME", 1_700_000_000_000_000_000);
        let active_instrument =
            outcome_instrument("#716910", "71691-YES-OUTCOME", 4_102_444_800_000_000_000);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (first_conn_tx, mut first_conn_rx) = tokio::sync::mpsc::unbounded_channel();
        let (drop_first_tx, drop_first_rx) = tokio::sync::oneshot::channel::<()>();
        let (second_conn_tx, mut second_conn_rx) = tokio::sync::mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            // Connection 1: accept, acknowledge initial subscriptions, then close on signal
            let (socket1, _) = listener.accept().await.unwrap();
            let mut ws1 = tokio_tungstenite::accept_async(socket1).await.unwrap();
            let mut drop_first_rx = std::pin::pin!(drop_first_rx);

            loop {
                tokio::select! {
                    _ = &mut drop_first_rx => {
                        let _ = ws1.send(Message::Close(None)).await;
                        drop(ws1);
                        break;
                    }
                    msg = ws1.next() => {
                        let Some(Ok(Message::Text(text))) = msg else { break };
                        let payload: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                        if payload.get("method").and_then(|v| v.as_str()) == Some("subscribe") {
                            let ack = serde_json::json!({
                                "channel": "subscriptionResponse",
                                "data": payload,
                            });
                            ws1.send(Message::Text(ack.to_string().into())).await.unwrap();
                            let _ = first_conn_tx.send(payload);
                        }
                    }
                }
            }

            // Connection 2: capture resubscriptions after reconnect
            let (socket2, _) = listener.accept().await.unwrap();
            let mut ws2 = tokio_tungstenite::accept_async(socket2).await.unwrap();
            while let Some(Ok(msg)) = ws2.next().await {
                if let Message::Text(text) = msg {
                    let payload: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                    if payload.get("method").and_then(|v| v.as_str()) == Some("subscribe") {
                        let ack = serde_json::json!({
                            "channel": "subscriptionResponse",
                            "data": payload,
                        });
                        let _ = ws2.send(Message::Text(ack.to_string().into())).await;
                        let _ = second_conn_tx.send(payload);
                    }
                }
            }
        });

        let mut ws_client = HyperliquidWebSocketClient::new(
            Some(format!("ws://{addr}")),
            HyperliquidEnvironment::Testnet,
            None,
            TransportBackend::default(),
            None,
        );

        ws_client.cache_instrument(expired_instrument.clone());
        ws_client.cache_instrument(active_instrument.clone());
        ws_client.connect().await.expect("connect failed");

        ws_client
            .subscribe_book(expired_instrument.id())
            .await
            .expect("subscribe expired outcome failed");
        ws_client
            .subscribe_book(active_instrument.id())
            .await
            .expect("subscribe active outcome failed");

        ws_client
            .subscribe_quotes(expired_instrument.id())
            .await
            .expect("subscribe expired quotes failed");

        let mut initial_coins = Vec::new();

        for _ in 0..3 {
            let payload = tokio::time::timeout(Duration::from_secs(3), first_conn_rx.recv())
                .await
                .expect("timed out waiting for initial subscribe")
                .expect("initial channel closed");
            initial_coins.push(
                payload["subscription"]["coin"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }

        initial_coins.sort();
        assert_eq!(initial_coins, vec!["#663100", "#663100", "#716910"]);
        assert!(ws_client.book_streams.options(&expired_coin).is_some());
        assert!(ws_client.book_streams.options(&active_coin).is_some());

        // Another quote subscribe waits in the command queue when the socket drops
        let quote_topic = subscription_to_key(&SubscriptionRequest::Bbo { coin: expired_coin });
        ws_client
            .rate_limits
            .queue_subscription(ws_client.client_id, &quote_topic);

        // Trigger server-side disconnect to force reconnection
        drop_first_tx.send(()).unwrap();

        let replayed = tokio::time::timeout(Duration::from_secs(5), second_conn_rx.recv())
            .await
            .expect("timed out waiting for post-reconnect subscribe")
            .expect("second connection channel closed");
        assert_eq!(replayed["subscription"]["coin"], "#716910");

        // Ensure no second subscribe message is sent for the expired outcome
        let extra = tokio::time::timeout(Duration::from_millis(250), second_conn_rx.recv()).await;
        assert!(
            extra.is_err(),
            "expired outcome must not be resubscribed after reconnect: {extra:?}"
        );

        assert_eq!(ws_client.book_streams.options(&expired_coin), None);
        assert!(ws_client.book_streams.options(&active_coin).is_some());
        assert!(ws_client.skipped_expired_topics.contains_key(&quote_topic));
        assert!(ws_client.quote_streams.contains_key(&expired_coin));

        // Strategy later unsubscribing the expired outcome should succeed cleanly
        ws_client
            .unsubscribe_book(expired_instrument.id())
            .await
            .expect("unsubscribe expired outcome should succeed");

        ws_client.disconnect().await.expect("disconnect failed");
        server.abort();
    }
}
