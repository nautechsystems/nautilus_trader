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

//! WebSocket message handler for Hyperliquid.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry},
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use dashmap::DashMap;
use nautilus_common::cache::fifo::FifoCache;
use nautilus_core::{AtomicTime, Params, nanos::UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::book::snapshot::SnapshotGate;
use nautilus_model::{
    data::{Bar, BarType, CustomData, Data, DataType},
    identifiers::{AccountId, InstrumentId},
    instruments::{Instrument, InstrumentAny},
    types::Price,
};
use nautilus_network::{
    RECONNECTED,
    error::SendError,
    retry::{RetryError, RetryManager, create_websocket_retry_manager},
    websocket::{SubscriptionState, WebSocketClient},
};
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    client::{AssetContextDataType, CloidCache},
    enums::HyperliquidWsChannel,
    error::HyperliquidWsError,
    l2::CompactBook,
    messages::{
        CandleData, ExecutionReport, HyperliquidWsMessage, HyperliquidWsRequest, NautilusWsMessage,
        PostRequest, SubscriptionRequest, WsActiveAssetCtxData, WsAllDexsAssetCtxsData,
        WsCompactBookData, WsMessageHeader, WsUserEventData,
    },
    parse::{
        parse_order_update, parse_ws_asset_context, parse_ws_candle, parse_ws_fill_report,
        parse_ws_open_interest, parse_ws_order_book_deltas, parse_ws_order_book_depth,
        parse_ws_public_trade, parse_ws_quote_tick, parse_ws_trade_tick, parse_ws_twap_history_row,
        parse_ws_twap_slice_fill,
    },
    post::PostRouter,
    rate_limits::WebSocketRateLimits,
    trades::TradeStreamUses,
};
use crate::{
    common::{consts::HEARTBEAT_INTERVAL, enums::HyperliquidFillDirection, parse::millis_to_nanos},
    data_types::{
        HyperliquidAllDexsAssetCtxs, HyperliquidAllMids, HyperliquidDexAssetCtx,
        HyperliquidImpactPrices,
    },
};

const MESSAGE_QUOTA_TIMEOUT_MS: u64 = 120_000;
const HEARTBEAT_MESSAGE: &str = r#"{"method":"ping"}"#;
const CANDLE_COMPLETION_GRACE_MS: u64 = 2_000;

/// Commands sent from the outer client to the inner message handler.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Commands are ephemeral and immediately consumed"
)]
#[allow(private_interfaces)]
pub enum HandlerCommand {
    /// Installs the WebSocket client and acknowledges initialization.
    SetClient {
        client: WebSocketClient,
        initialized: tokio::sync::oneshot::Sender<()>,
    },
    /// Disconnect the WebSocket connection.
    Disconnect,
    /// Subscribe to the given subscriptions.
    Subscribe {
        subscriptions: Vec<SubscriptionRequest>,
    },
    /// Unsubscribe from the given subscriptions.
    Unsubscribe {
        subscriptions: Vec<SubscriptionRequest>,
    },
    /// Resubscribes without interleaving handler input between the two sends.
    Resubscribe { subscription: SubscriptionRequest },
    /// Writes a book subscription on the current connection, opening `gate` once written.
    ///
    /// A write lost with that connection completes once reconnect replay has sent the book.
    /// With `replace`, sends the unsubscribe first so the venue restarts the stream with a
    /// snapshot. The write always runs, since the stream registry already counts it; `cancel`
    /// only keeps the gate closed.
    WriteBook {
        subscription: SubscriptionRequest,
        replace: bool,
        cancel: CancellationToken,
        gate: SnapshotGate,
        completion: tokio::sync::oneshot::Sender<Result<(), HyperliquidWsError>>,
    },
    /// Send a WebSocket post request.
    Post {
        id: u64,
        request: PostRequest,
        deadline: tokio::time::Instant,
        cancellation_token: CancellationToken,
    },
    /// Initialize the instruments cache with the given instruments.
    InitializeInstruments(Vec<InstrumentAny>),
    /// Update a single instrument in the cache.
    UpdateInstrument(InstrumentAny),
    /// Add a bar type mapping for candle parsing.
    AddBarType { key: String, bar_type: BarType },
    /// Remove a bar type mapping.
    RemoveBarType { key: String },
    /// Update asset context subscriptions for a coin.
    UpdateAssetContextSubs {
        coin: Ustr,
        data_types: AHashSet<AssetContextDataType>,
    },
    /// Update the logical consumers of a `trades` stream for a coin.
    UpdateTradeSubs { coin: Ustr, uses: TradeStreamUses },
    /// Cache the ordered instrument IDs needed to normalize `allDexsAssetCtxs`.
    CacheAllDexAssetCtxsInstrumentIds(AHashMap<Ustr, Vec<Option<InstrumentId>>>),
    /// Cache spot fill coin mappings for instrument lookup.
    CacheSpotFillCoins(AHashMap<Ustr, Ustr>),
    /// Flag whether the book stream for `coin` should also publish native depth snapshots.
    SetDepthSub { coin: Ustr, subscribed: bool },
}

#[derive(Default)]
struct AssetContextCaches {
    mark_price: AHashMap<Ustr, Decimal>,
    index_price: AHashMap<Ustr, Decimal>,
    funding_rate: AHashMap<Ustr, Decimal>,
    open_interest: AHashMap<Ustr, Decimal>,
}

impl AssetContextCaches {
    fn clear(&mut self, coin: Ustr, data_type: AssetContextDataType) {
        match data_type {
            AssetContextDataType::MarkPrice => {
                self.mark_price.remove(&coin);
            }
            AssetContextDataType::IndexPrice => {
                self.index_price.remove(&coin);
            }
            AssetContextDataType::FundingRate => {
                self.funding_rate.remove(&coin);
            }
            AssetContextDataType::OpenInterest => {
                self.open_interest.remove(&coin);
            }
        }
    }

    fn clear_removed(
        &mut self,
        coin: Ustr,
        previous_data_types: Option<&AHashSet<AssetContextDataType>>,
        next_data_types: &AHashSet<AssetContextDataType>,
    ) {
        let Some(previous_data_types) = previous_data_types else {
            return;
        };

        for data_type in previous_data_types {
            if !next_data_types.contains(data_type) {
                self.clear(coin, *data_type);
            }
        }
    }
}

#[derive(Debug)]
struct AllMidsDataTypeCache {
    dexes: BTreeSet<Option<String>>,
    projected: Vec<DataType>,
}

impl Default for AllMidsDataTypeCache {
    fn default() -> Self {
        let mut cache = Self {
            dexes: BTreeSet::new(),
            projected: Vec::new(),
        };
        cache.rebuild();
        cache
    }
}

impl AllMidsDataTypeCache {
    fn apply(&mut self, subscription: &SubscriptionRequest, subscribed: bool) {
        let SubscriptionRequest::AllMids { dex } = subscription else {
            return;
        };
        let changed = if subscribed {
            self.dexes.insert(dex.clone())
        } else {
            self.dexes.remove(dex)
        };

        if changed {
            self.rebuild();
        }
    }

    fn as_slice(&self) -> &[DataType] {
        &self.projected
    }

    fn rebuild(&mut self) {
        self.projected.clear();
        if self.dexes.is_empty() {
            self.projected
                .push(DataType::new("HyperliquidAllMids", None, None));
            return;
        }

        self.projected.extend(self.dexes.iter().map(|dex| {
            let metadata = dex.as_ref().map(|dex| {
                Params::new([("dex".to_owned(), serde_json::Value::String(dex.clone()))].into())
            });
            DataType::new("HyperliquidAllMids", metadata, None)
        }));
    }
}

type BookCompletion = tokio::sync::oneshot::Sender<Result<(), HyperliquidWsError>>;
type PublicTradeReplayCache = FifoCache<(u64, Ustr, u64), 10_000>;

pub(super) struct FeedHandler {
    clock: &'static AtomicTime,
    signal: Arc<AtomicBool>,
    client: Option<WebSocketClient>,
    cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
    raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
    cmd_closed: bool,
    raw_closed: bool,
    reconnect_epoch: Option<u64>,
    observed_epoch: u64,
    observed_socket_dropped: bool,
    out_tx: tokio::sync::mpsc::UnboundedSender<(NautilusWsMessage, Option<u64>)>,
    account_id: Option<AccountId>,
    subscriptions: SubscriptionState,
    sent: AHashMap<String, SubscriptionRequest>,
    lost_books: VecDeque<(String, CancellationToken, SnapshotGate, BookCompletion)>,
    all_mids_data_types: AllMidsDataTypeCache,
    post_router: Arc<PostRouter>,
    rate_limits: Arc<WebSocketRateLimits>,
    skipped_expired_topics: Arc<DashMap<String, ()>>,
    client_id: u64,
    heartbeat: tokio::time::Interval,
    retry_manager_post: RetryManager<PostSendError>,
    message_buffer: VecDeque<NautilusWsMessage>,
    instruments: AHashMap<Ustr, InstrumentAny>,
    cloid_cache: CloidCache,
    candles: CandleStreams,
    candle_expiry: Option<CandleExpiry>,
    asset_context_subs: AHashMap<Ustr, AHashSet<AssetContextDataType>>,
    trade_subs: AHashMap<Ustr, TradeStreamUses>,
    all_dex_asset_ctxs_instrument_ids: AHashMap<Ustr, Vec<Option<InstrumentId>>>,
    depth_subs: AHashSet<Ustr>,
    compact_books: AHashMap<Ustr, CompactBookStream>,
    processed_trade_ids: FifoCache<u64, 10_000>,
    processed_public_trade_ids: PublicTradeReplayCache,
    asset_context_caches: AssetContextCaches,
}

impl FeedHandler {
    /// Creates a new [`FeedHandler`] instance.
    #[allow(
        clippy::too_many_arguments,
        reason = "constructs the handler from independent runtime channels and caches"
    )]
    pub(super) fn new(
        signal: Arc<AtomicBool>,
        cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
        raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
        out_tx: tokio::sync::mpsc::UnboundedSender<(NautilusWsMessage, Option<u64>)>,
        account_id: Option<AccountId>,
        subscriptions: SubscriptionState,
        cloid_cache: CloidCache,
        post_router: Arc<PostRouter>,
        rate_limits: Arc<WebSocketRateLimits>,
        client_id: u64,
        skipped_expired_topics: Arc<DashMap<String, ()>>,
    ) -> Self {
        let heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
            HEARTBEAT_INTERVAL,
        );
        Self {
            clock: get_atomic_clock_realtime(),
            signal,
            client: None,
            cmd_rx,
            raw_rx,
            cmd_closed: false,
            raw_closed: false,
            reconnect_epoch: None,
            observed_epoch: 0,
            observed_socket_dropped: false,
            out_tx,
            account_id,
            subscriptions,
            sent: AHashMap::new(),
            lost_books: VecDeque::new(),
            all_mids_data_types: AllMidsDataTypeCache::default(),
            post_router,
            rate_limits,
            client_id,
            skipped_expired_topics,
            heartbeat,
            retry_manager_post: create_websocket_retry_manager(),
            message_buffer: VecDeque::new(),
            instruments: AHashMap::new(),
            cloid_cache,
            candles: CandleStreams::default(),
            candle_expiry: None,
            asset_context_subs: AHashMap::new(),
            trade_subs: AHashMap::new(),
            all_dex_asset_ctxs_instrument_ids: AHashMap::new(),
            depth_subs: AHashSet::new(),
            compact_books: AHashMap::new(),
            processed_trade_ids: FifoCache::new(),
            processed_public_trade_ids: FifoCache::new(),
            asset_context_caches: AssetContextCaches::default(),
        }
    }

    /// Send a message to the output channel.
    pub(super) fn send(&mut self, msg: NautilusWsMessage) -> Result<(), String> {
        self.out_tx
            .send((msg, self.reconnect_epoch.take()))
            .map_err(|e| format!("Failed to send message: {e}"))
    }

    /// Check if the handler has received a stop signal.
    pub(super) fn is_stopped(&self) -> bool {
        self.signal.load(Ordering::Relaxed)
    }

    pub(super) fn is_observed_socket_live(&self) -> bool {
        !self.observed_socket_dropped
            && self.client.as_ref().is_some_and(|client| {
                client.is_active() && client.connection_epoch() == self.observed_epoch
            })
    }

    async fn send_on_observed_socket(&mut self, payload: String) -> Result<(), HyperliquidWsError> {
        if self.observed_socket_dropped {
            return Err(SendError::ConnectionChanged.into());
        }

        let client = self.client.as_ref().ok_or_else(|| {
            HyperliquidWsError::ClientError("No WebSocket client available".to_string())
        })?;

        let epoch = self.observed_epoch;
        let result = tokio::select! {
            biased;
            () = async {
                while !client.is_reconnecting() && client.connection_epoch() == epoch {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => Err(SendError::ConnectionChanged.into()),
            result = async {
                // The writer can still send after the caller stops waiting for its reply
                tokio::time::timeout(
                    Duration::from_millis(MESSAGE_QUOTA_TIMEOUT_MS),
                    self.rate_limits.acquire_message(),
                )
                    .await
                    .map_err(|_| HyperliquidWsError::OperationTimeout {
                        timeout_ms: MESSAGE_QUOTA_TIMEOUT_MS,
                    })?;
                client.send_text_on_connection(payload, None, epoch).await.map_err(Into::into)
            } => result,
        };

        if result.as_ref().is_err_and(is_socket_drop_error) {
            self.observed_socket_dropped = true;
        }

        result
    }

    pub(super) async fn next(&mut self) -> Option<NautilusWsMessage> {
        if let Some(msg) = self.message_buffer.pop_front() {
            return Some(msg);
        }

        loop {
            if self.raw_closed && self.cmd_rx.is_empty() {
                log::debug!("Handler shutting down: input stream closed");
                return None;
            }

            if let Some(message) = self.emit_expired_candles() {
                return Some(message);
            }

            let candle_deadline = self
                .candles
                .deadline()
                .filter(|_| self.candle_expiry.is_none());

            tokio::select! {
                cmd = self.cmd_rx.recv(), if !self.cmd_closed => {
                    let Some(cmd) = cmd else {
                        self.cmd_closed = true;
                        continue;
                    };

                    match cmd {
                        HandlerCommand::SetClient { client, initialized } => {
                            log::debug!("Setting WebSocket client in handler");
                            self.client = Some(client);
                            let _ = initialized.send(());
                        }
                        HandlerCommand::Disconnect => {
                            log::debug!("Handler received disconnect command");

                            if let Some(ref client) = self.client {
                                self.rate_limits.acquire_message().await;
                                client.disconnect().await;
                            }
                            self.signal.store(true, Ordering::SeqCst);
                            return None;
                        }
                        HandlerCommand::Subscribe { subscriptions } => {
                            for key in subscriptions.iter().map(subscription_to_key) {
                                self.rate_limits.dequeue_subscription(self.client_id, &key);
                            }

                            self.subscribe(subscriptions).await;
                        }
                        HandlerCommand::Unsubscribe { mut subscriptions } => {
                            // Replay left these topics off the socket, so nothing needs tearing down
                            subscriptions.retain(|sub| !self.is_skipped_expired(sub));
                            self.unsubscribe(subscriptions).await;
                        }
                        HandlerCommand::Resubscribe { subscription } => {
                            if self.is_skipped_expired(&subscription) {
                                continue;
                            }

                            self.unsubscribe(vec![subscription.clone()]).await;
                            self.subscribe(vec![subscription]).await;
                        }
                        HandlerCommand::WriteBook {
                            subscription,
                            replace,
                            cancel,
                            gate,
                            completion,
                        } => {
                            if replace && self.is_skipped_expired(&subscription) {
                                let key = subscription_to_key(&subscription);
                                let message = format!("Skipped expired HIP-4 outcome: {key}");
                                let _ = completion.send(Err(HyperliquidWsError::ClientError(message)));
                                continue;
                            }

                            // The registry already counts the stream, so skipping or interrupting
                            // the write could leave a stream that depth shares unsubscribed; a
                            // later queued unsubscribe settles the final state instead.
                            let result = self.write_book(&subscription, replace).await;

                            if result.as_ref().is_err_and(is_socket_drop_error) {
                                let key = subscription_to_key(&subscription);
                                self.lost_books.push_back((key, cancel, gate, completion));
                                continue;
                            }

                            if result.is_ok() && !cancel.is_cancelled() {
                                gate.open();
                            }
                            let _ = completion.send(result);
                        }
                        HandlerCommand::Post {
                            id,
                            request,
                            deadline,
                            cancellation_token,
                        } => {
                            if cancellation_token.is_cancelled()
                                || tokio::time::Instant::now() >= deadline
                            {
                                self.post_router
                                    .cancel_registration(id, &cancellation_token)
                                    .await;
                                continue;
                            }

                            let request = HyperliquidWsRequest::Post { id, request };
                            match serde_json::to_string(&request) {
                                Ok(payload) => {
                                    log::debug!("Sending post payload: id={id}");
                                    let result = if let Some(client) = &self.client {
                                        let rate_key = self.rate_limits.message_key();
                                        send_post_with_retry(
                                            &self.retry_manager_post,
                                            deadline,
                                            &cancellation_token,
                                            || {
                                                let payload = payload.clone();
                                                async move {
                                                    let connection_epoch =
                                                        client.connection_epoch();
                                                    client
                                                        .send_text_on_connection(
                                                            payload,
                                                            Some(std::slice::from_ref(&rate_key)),
                                                            connection_epoch,
                                                        )
                                                        .await
                                                        .map_err(PostSendError::Transport)
                                                }
                                            },
                                        )
                                        .await
                                        .map_err(|e| anyhow::anyhow!("{e}"))
                                    } else {
                                        Err(anyhow::anyhow!("No WebSocket client available"))
                                    };

                                    if let Err(e) = result {
                                        log::warn!("Error sending post request id={id}: {e}");
                                        self.post_router
                                            .cancel_registration(id, &cancellation_token)
                                            .await;
                                    }
                                }
                                Err(e) => {
                                    log::error!("Error serializing post request id={id}: {e}");
                                    self.post_router
                                        .cancel_registration(id, &cancellation_token)
                                        .await;
                                }
                            }
                        }
                        HandlerCommand::InitializeInstruments(instruments) => {
                            for inst in instruments {
                                let coin = inst.raw_symbol().inner();
                                self.instruments.insert(coin, inst);
                            }
                        }
                        HandlerCommand::UpdateInstrument(inst) => {
                            let coin = inst.raw_symbol().inner();
                            self.instruments.insert(coin, inst);
                        }
                        HandlerCommand::AddBarType { key, bar_type } => {
                            self.candles.register(key, bar_type);
                        }
                        HandlerCommand::RemoveBarType { key } => {
                            self.candles.unregister(&key);
                        }
                        HandlerCommand::UpdateAssetContextSubs { coin, data_types } => {
                            self.update_asset_context_subs(coin, data_types);
                        }
                        HandlerCommand::UpdateTradeSubs { coin, uses } => {
                            if uses.is_empty() {
                                self.trade_subs.remove(&coin);
                            } else {
                                self.trade_subs.insert(coin, uses);
                            }
                        }
                        HandlerCommand::CacheAllDexAssetCtxsInstrumentIds(mappings) => {
                            // merge by dex to match the client cache, so a partial
                            // mapping keeps the entries of dexes it did not cover
                            self.all_dex_asset_ctxs_instrument_ids.extend(mappings);
                        }
                        HandlerCommand::CacheSpotFillCoins(_) => {
                            // No longer needed - raw_symbol now contains the proper format
                        }
                        HandlerCommand::SetDepthSub { coin, subscribed } => {
                            if subscribed {
                                self.depth_subs.insert(coin);
                            } else {
                                self.depth_subs.remove(&coin);
                            }
                        }
                    }
                }

                raw_msg = self.raw_rx.recv(), if !self.raw_closed => {
                    let Some((epoch, raw_msg)) = raw_msg else {
                        self.raw_closed = true;
                        continue;
                    };
                    if let Some(expiry) = &mut self.candle_expiry {
                        expiry.frames_remaining -= 1;
                    }

                    match raw_msg {
                        Message::Text(text) => {
                            if text == RECONNECTED {
                                self.compact_books.clear();
                                self.sent.clear();
                                self.observed_socket_dropped = false;
                                self.reconnect_epoch = Some(epoch);
                                self.observed_epoch = epoch;
                                log::info!("Received RECONNECTED sentinel");
                                return Some(NautilusWsMessage::Reconnected);
                            }

                            let context = FrameContext {
                                client_id: self.client_id,
                                payload_bytes: text.len(),
                            };

                            match super::messages::decode_ws_message(&text) {
                                Ok(msg) => {
                                    if let HyperliquidWsMessage::Post { data } = msg {
                                        self.post_router.complete(data).await;
                                        continue;
                                    }

                                    if let HyperliquidWsMessage::SubscriptionResponse { data } = &msg {
                                        if epoch != self.observed_epoch
                                            && matches!(data.subscription, SubscriptionRequest::L2 { .. })
                                        {
                                            continue;
                                        }

                                        match data.method.as_str() {
                                            "subscribe" => {
                                                self.confirm_compact_request(&data.subscription, "subscribe");
                                                let key = subscription_response_key(&data.subscription, &self.subscriptions);
                                                self.subscriptions.confirm_subscribe(&key);
                                            }
                                            "unsubscribe" => self.confirm_unsubscribe(&data.subscription),
                                            _ => {
                                                context.log_conversion_error("subscription_response", log::Level::Warn);
                                            }
                                        }
                                        continue;
                                    }

                                    let ts_init = self.clock.get_time_ns();

                                    if let HyperliquidWsMessage::Candle { data } = msg {
                                        if let Some(bar) = self.candles.observe(data, &self.instruments, ts_init) {
                                            return Some(NautilusWsMessage::Candle(bar));
                                        }
                                        continue;
                                    }

                                    if let HyperliquidWsMessage::L2 { data } = msg {
                                        if epoch == self.observed_epoch
                                            && let Some(message) = self.handle_compact_book(data, ts_init)
                                        {
                                            return Some(message);
                                        }
                                        continue;
                                    }

                                    if epoch == self.observed_epoch
                                        && let HyperliquidWsMessage::Error { data } = &msg
                                    {
                                        self.handle_ws_error(data);
                                    }

                                    let nautilus_msgs = Self::parse_to_nautilus_messages(
                                        msg,
                                        context,
                                        &self.instruments,
                                        &self.cloid_cache,
                                        self.account_id,
                                        ts_init,
                                        &self.asset_context_subs,
                                        &self.trade_subs,
                                        &self.depth_subs,
                                        &mut self.processed_trade_ids,
                                        &mut self.processed_public_trade_ids,
                                        &mut self.asset_context_caches,
                                        &self.all_dex_asset_ctxs_instrument_ids,
                                        self.all_mids_data_types.as_slice(),
                                    );

                                    if !nautilus_msgs.is_empty() {
                                        let mut iter = nautilus_msgs.into_iter();
                                        let first = iter.next().unwrap();
                                        self.message_buffer.extend(iter);
                                        return Some(first);
                                    }
                                }
                                Err(e) => {
                                    context.log_decode_error(&text, &e);
                                    if epoch == self.observed_epoch
                                        && serde_json::from_str::<WsMessageHeader<'_>>(&text)
                                        .is_ok_and(|header| header.channel == "l2")
                                    {
                                        self.invalidate_compact_books();
                                    }
                                }
                            }
                        }
                        Message::Ping(data) => {
                            if let Some(ref client) = self.client {
                                self.rate_limits.acquire_message().await;

                                if let Err(e) = client.send_pong(data.to_vec()).await {
                                    log::error!("Error sending pong: {e}");
                                }
                            }
                        }
                        Message::Close(_) => {
                            log::debug!("Received WebSocket close frame");
                            return None;
                        }
                        _ => {}
                    }
                }

                through = wait_for_candle_deadline(self.clock, candle_deadline), if candle_deadline.is_some() => {
                    // Drain only the frames already queued so an active feed cannot defer expiry indefinitely
                    self.candle_expiry = Some(CandleExpiry {
                        through,
                        frames_remaining: self.raw_rx.len(),
                    });
                }

                _ = self.heartbeat.tick() => {
                    if self.client.as_ref().is_some_and(WebSocketClient::is_active)
                        && let Err(e) = self.send_on_observed_socket(
                            HEARTBEAT_MESSAGE.to_string(),
                        ).await
                        && !is_socket_drop_error(&e)
                    {
                        log::error!("Error sending WebSocket heartbeat: {e}");
                    }
                }

            }
        }
    }

    fn emit_expired_candles(&mut self) -> Option<NautilusWsMessage> {
        let CandleExpiry {
            through,
            frames_remaining: 0,
        } = self.candle_expiry?
        else {
            return None;
        };

        self.candle_expiry = None;
        let ts_init = self.clock.get_time_ns();
        self.candles.expire(
            through,
            &self.instruments,
            ts_init,
            &mut self.message_buffer,
        );
        self.message_buffer.pop_front()
    }

    fn prepare_compact_request(&mut self, request: &HyperliquidWsRequest) -> Option<Ustr> {
        let (subscription, subscribe) = match request {
            HyperliquidWsRequest::Subscribe { subscription } => (subscription, true),
            HyperliquidWsRequest::Unsubscribe { subscription } => (subscription, false),
            _ => return None,
        };
        let SubscriptionRequest::L2 { coin, .. } = subscription else {
            return None;
        };
        let stream = self.compact_books.entry(*coin).or_default();
        // Retire outputs already queued before this physical stream is replaced or removed
        stream.output_gate.lock().close();
        stream.output_gate = SnapshotGate::default();
        stream.book = None;
        stream.confirmed = false;
        stream.desired = subscribe;

        if subscribe {
            stream.generation = stream.generation.wrapping_add(1);
        }

        stream.pending.push_back((subscribe, stream.generation));
        Some(*coin)
    }

    fn compact_write_failed(&mut self, coin: Option<Ustr>) {
        if let Some(coin) = coin
            && let Some(stream) = self.compact_books.get_mut(&coin)
        {
            stream.pending.pop_back();
        }
    }

    fn confirm_compact_request(
        &mut self,
        subscription: &SubscriptionRequest,
        method: &str,
    ) -> CompactRequestConfirmation {
        let SubscriptionRequest::L2 { coin, .. } = subscription else {
            return CompactRequestConfirmation::Unmatched;
        };

        if self.client.is_some() && !self.is_observed_socket_live() {
            return CompactRequestConfirmation::Unmatched;
        }

        let Some(stream) = self.compact_books.get_mut(coin) else {
            return CompactRequestConfirmation::Unmatched;
        };
        let subscribe = match method {
            "subscribe" => true,
            "unsubscribe" => false,
            _ => return CompactRequestConfirmation::Unmatched,
        };
        let Some(&(expected, generation)) = stream.pending.front() else {
            return CompactRequestConfirmation::Unmatched;
        };

        if subscribe != expected {
            self.invalidate_compact_books();
            return CompactRequestConfirmation::Unmatched;
        }

        stream.pending.pop_front();

        // Old ACKs cannot admit frames into a replacement subscription's baseline
        if subscribe && generation == stream.generation && stream.desired {
            stream.confirmed = self.subscriptions.is_subscribed(&Ustr::from("l2"), coin);
        }

        if !stream.desired && stream.pending.is_empty() {
            self.compact_books.remove(coin);
            return CompactRequestConfirmation::StreamRemoved;
        }

        CompactRequestConfirmation::StreamRetained
    }

    fn confirm_unsubscribe(&mut self, subscription: &SubscriptionRequest) {
        let key = subscription_response_key(subscription, &self.subscriptions);
        if let SubscriptionRequest::L2 { .. } = subscription {
            match self.confirm_compact_request(subscription, "unsubscribe") {
                CompactRequestConfirmation::Unmatched
                | CompactRequestConfirmation::StreamRetained => return,
                CompactRequestConfirmation::StreamRemoved => {
                    self.sent.remove(&key);
                }
            }
        }

        if self.is_pending_unsubscribe(&key) {
            self.subscriptions.confirm_unsubscribe(&key);
            self.rate_limits.release_subscription(self.client_id, &key);
        }
    }

    /// Leaves an expired outcome's topic off the replacement socket.
    ///
    /// Queued recovery writes and unsubscribes for the topic are dropped until a new
    /// subscription reopens it.
    pub(super) fn skip_expired(&self, topic: &str) {
        self.skipped_expired_topics.insert(topic.to_string(), ());
        self.subscriptions.mark_unsubscribe(topic);
        self.subscriptions.confirm_unsubscribe(topic);
        self.rate_limits.release_subscription(self.client_id, topic);
    }

    /// Stops publishing every use of a skipped topic's stream.
    pub(super) fn clear_stream_uses(&mut self, subscription: &SubscriptionRequest) {
        match subscription {
            SubscriptionRequest::L2Book { coin, .. } | SubscriptionRequest::L2 { coin, .. } => {
                self.depth_subs.remove(coin);
            }
            SubscriptionRequest::Trades { coin } => {
                self.trade_subs.remove(coin);
            }
            SubscriptionRequest::ActiveAssetCtx { coin } => {
                self.update_asset_context_subs(*coin, AHashSet::new());
            }
            _ => {}
        }
    }

    fn update_asset_context_subs(
        &mut self,
        coin: Ustr,
        data_types: AHashSet<AssetContextDataType>,
    ) {
        let previous_data_types = self.asset_context_subs.get(&coin).cloned();
        self.asset_context_caches
            .clear_removed(coin, previous_data_types.as_ref(), &data_types);
        if data_types.is_empty() {
            self.asset_context_subs.remove(&coin);
        } else {
            self.asset_context_subs.insert(coin, data_types);
        }
    }

    fn is_skipped_expired(&self, subscription: &SubscriptionRequest) -> bool {
        let key = subscription_to_key(subscription);
        self.skipped_expired_topics.contains_key(&key)
    }

    fn is_pending_unsubscribe(&self, key: &str) -> bool {
        self.subscriptions
            .pending_unsubscribe_topics()
            .iter()
            .any(|topic| topic == key)
    }

    fn handle_ws_error(&mut self, data: &str) {
        let subscription = data.find('{').and_then(|start| {
            let mut de = serde_json::Deserializer::from_str(&data[start..]);
            SubscriptionRequest::deserialize(&mut de).ok()
        });

        if data.starts_with("Already unsubscribed")
            && let Some(sub @ SubscriptionRequest::L2 { .. }) = &subscription
        {
            self.confirm_unsubscribe(sub);
            return;
        }

        let invalidate = match subscription {
            Some(SubscriptionRequest::L2 { coin, .. }) => self
                .compact_books
                .get(&coin)
                .is_some_and(|stream| !stream.pending.is_empty()),
            Some(_) => false,
            None => self.compact_books.values().any(|s| !s.pending.is_empty()),
        };

        if invalidate {
            // Reconnect when an error leaves pending compact operations unretired
            self.invalidate_compact_books();
        }
    }

    fn invalidate_compact_books(&mut self) {
        self.compact_books.clear();

        if self.is_observed_socket_live()
            && let Some(client) = &self.client
        {
            let _ = client.request_reconnect();
        }
    }

    fn handle_compact_book(
        &mut self,
        data: WsCompactBookData,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let (coin, is_snapshot) = match &data {
            WsCompactBookData::Snapshot(book) => (book.coin, true),
            WsCompactBookData::Update(update) => (update.coin, false),
        };
        let stream = self.compact_books.get_mut(&coin)?;

        if !stream.confirmed || !stream.desired {
            return None;
        }

        let instrument = self.instruments.get(&coin)?;

        let result = (|| -> anyhow::Result<Option<NautilusWsMessage>> {
            match data {
                WsCompactBookData::Snapshot(book) => stream.book = Some(CompactBook::new(book)),
                WsCompactBookData::Update(update) => {
                    let Some(book) = &mut stream.book else {
                        return Ok(None);
                    };
                    book.apply(update)?;
                }
            }

            let Some(book) = &stream.book else {
                return Ok(None);
            };
            let deltas = parse_ws_order_book_deltas(&book.data, instrument, ts_init)?;
            let depth = self
                .depth_subs
                .contains(&coin)
                .then(|| parse_ws_order_book_depth(&book.data, instrument, ts_init))
                .transpose()?
                .map(Box::new);
            Ok(Some(NautilusWsMessage::CompactBook {
                deltas,
                depth,
                is_snapshot,
                output_gate: stream.output_gate.clone(),
            }))
        })();

        match result {
            Ok(message) => message,
            Err(e) => {
                stream.book = None;
                stream.confirmed = false;
                log::warn!("Invalid compact book for {}: {e}", instrument.id());
                Some(NautilusWsMessage::BookInvalid {
                    instrument_id: instrument.id(),
                    output_gate: Some(stream.output_gate.clone()),
                })
            }
        }
    }

    async fn subscribe(&mut self, subscriptions: Vec<SubscriptionRequest>) {
        for subscription in subscriptions {
            let key = subscription_to_key(&subscription);
            self.subscriptions.mark_subscribe(&key);
            self.skipped_expired_topics.remove(&key);

            if let Err(e) = self
                .rate_limits
                .reserve_subscription(self.client_id, &subscription)
            {
                log::error!("Cannot subscribe to {key}: {e}");
                self.subscriptions.mark_unsubscribe(&key);
                self.subscriptions.confirm_unsubscribe(&key);
                continue;
            }

            self.all_mids_data_types.apply(&subscription, true);

            let request = HyperliquidWsRequest::Subscribe {
                subscription: subscription.clone(),
            };

            if let Err(e) = self.send_subscription_request(&request).await {
                if !is_socket_drop_error(&e) {
                    log::error!("Error subscribing to {key}: {e}");
                }

                self.subscriptions.mark_failure(&key);
            } else {
                self.sent.insert(key, subscription);
            }
        }
    }

    pub(super) async fn replay_subscription(&mut self, subscription: SubscriptionRequest) -> bool {
        if !self.is_observed_socket_live() {
            return false;
        }

        let key = subscription_to_key(&subscription);
        self.subscribe(vec![subscription]).await;

        if self.sent.contains_key(&key) {
            return true;
        }

        if self.is_observed_socket_live()
            && let Some(client) = &self.client
            && client.request_reconnect()
        {
            log::warn!("Requested WebSocket reconnect after replay failed for {key}");
        }

        false
    }

    async fn send_subscription_request(
        &mut self,
        request: &HyperliquidWsRequest,
    ) -> Result<(), HyperliquidWsError> {
        let payload = serialize_request(request)?;
        let len = payload.len();

        match request {
            HyperliquidWsRequest::Subscribe { .. } => {
                log::debug!("Sending subscribe payload ({len} bytes)");
            }
            HyperliquidWsRequest::Unsubscribe { .. } => {
                log::debug!("Sending unsubscribe payload ({len} bytes)");
            }
            _ => {}
        }

        let compact = self.prepare_compact_request(request);
        let result = self.send_on_observed_socket(payload).await;
        if result.is_err() {
            self.compact_write_failed(compact);
        }
        result
    }

    async fn write_book(
        &mut self,
        subscription: &SubscriptionRequest,
        replace: bool,
    ) -> Result<(), HyperliquidWsError> {
        let key = subscription_to_key(subscription);
        if !replace && self.sent.contains_key(&key) && self.is_pending_unsubscribe(&key) {
            self.sent.remove(&key);
        }

        let subscription = self.sent.get(&key).unwrap_or(subscription).clone();

        if replace {
            // Keeps the stream desired for reconnect replay; its unsubscribe ack is then stale
            self.subscriptions.mark_failure(&key);

            let request = HyperliquidWsRequest::Unsubscribe {
                subscription: subscription.clone(),
            };

            self.send_subscription_request(&request).await?;
        } else {
            self.rate_limits.dequeue_subscription(self.client_id, &key);
            self.subscriptions.mark_subscribe(&key);
            self.skipped_expired_topics.remove(&key);
            if let Err(e) = self
                .rate_limits
                .reserve_subscription(self.client_id, &subscription)
            {
                self.subscriptions.mark_unsubscribe(&key);
                self.subscriptions.confirm_unsubscribe(&key);
                return Err(HyperliquidWsError::ClientError(e));
            }
        }

        let request = HyperliquidWsRequest::Subscribe { subscription };
        if let Err(e) = self.send_subscription_request(&request).await {
            self.subscriptions.mark_failure(&key);
            return Err(e);
        }

        Ok(())
    }

    pub(super) fn complete_replay(&mut self) {
        while self.is_observed_socket_live()
            && let Some((key, cancel, gate, completion)) = self.lost_books.pop_front()
        {
            let result = if cancel.is_cancelled() {
                Ok(())
            } else if self.sent.contains_key(&key) {
                gate.open();
                if !self.is_observed_socket_live() {
                    gate.lock().close();
                    self.lost_books.push_front((key, cancel, gate, completion));
                    return;
                }
                Ok(())
            } else {
                let message = format!("Reconnect replay did not send book {key}");
                Err(HyperliquidWsError::Connection(message))
            };

            let _ = completion.send(result);
        }
    }

    async fn unsubscribe(&mut self, subscriptions: Vec<SubscriptionRequest>) {
        for subscription in subscriptions {
            let key = subscription_to_key(&subscription);
            self.subscriptions.mark_unsubscribe(&key);
            self.all_mids_data_types.apply(&subscription, false);

            // Replay can reopen a book with other options, and the venue matches the full payload
            let subscription = match subscription {
                SubscriptionRequest::L2 { .. } => self.sent.get(&key).cloned(),
                _ => self.sent.remove(&key),
            }
            .unwrap_or(subscription);

            let request = HyperliquidWsRequest::Unsubscribe { subscription };
            if let Err(e) = self.send_subscription_request(&request).await
                && !is_socket_drop_error(&e)
            {
                log::error!("Error unsubscribing from {key}: {e}");
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn parse_to_nautilus_messages(
        msg: HyperliquidWsMessage,
        context: FrameContext,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        cloid_cache: &CloidCache,
        account_id: Option<AccountId>,
        ts_init: UnixNanos,
        asset_context_subs: &AHashMap<Ustr, AHashSet<AssetContextDataType>>,
        trade_subs: &AHashMap<Ustr, TradeStreamUses>,
        depth_subs: &AHashSet<Ustr>,
        processed_trade_ids: &mut FifoCache<u64, 10_000>,
        processed_public_trade_ids: &mut PublicTradeReplayCache,
        asset_context_caches: &mut AssetContextCaches,
        all_dex_asset_ctxs_instrument_ids: &AHashMap<Ustr, Vec<Option<InstrumentId>>>,
        all_mids_data_types: &[DataType],
    ) -> Vec<NautilusWsMessage> {
        let mut result = Vec::new();

        match msg {
            HyperliquidWsMessage::ClearinghouseState { data } => {
                result.push(NautilusWsMessage::ClearinghouseState(
                    data.clearinghouse_state,
                ));
            }
            HyperliquidWsMessage::SpotState { data } => {
                result.push(NautilusWsMessage::SpotState(data.spot_state));
            }
            HyperliquidWsMessage::OrderUpdates { data } => {
                if let Some(account_id) = account_id
                    && let Some(msg) = Self::handle_order_updates(
                        data,
                        context,
                        instruments,
                        cloid_cache,
                        account_id,
                        ts_init,
                    )
                {
                    result.push(msg);
                }
            }
            HyperliquidWsMessage::UserEvents { data } | HyperliquidWsMessage::User { data } => {
                // Process fills from userEvents channel (userFills channel is redundant)
                match data {
                    WsUserEventData::Fills { fills } => {
                        log::debug!("Received {} fill(s) from userEvents channel", fills.len());

                        if let Some(account_id) = account_id {
                            if let Some(msg) = Self::handle_user_fills(
                                &fills,
                                context,
                                instruments,
                                cloid_cache,
                                account_id,
                                ts_init,
                                processed_trade_ids,
                            ) {
                                log::debug!("Successfully created fill message");
                                result.push(msg);
                            } else {
                                log::debug!("handle_user_fills returned None (no new fills)");
                            }
                        } else {
                            log::warn!("Cannot process fills: account_id is None");
                        }
                    }
                    WsUserEventData::Liquidation { liquidation } => {
                        log::warn!(
                            "Liquidation event: lid={}, liquidator={}, liquidated_user={}, ntl_pos={}, account_value={}",
                            liquidation.lid,
                            liquidation.liquidator,
                            liquidation.liquidated_user,
                            liquidation.liquidated_ntl_pos,
                            liquidation.liquidated_account_value,
                        );
                    }
                    _ => {
                        log::debug!("Received non-fill user event: {data:?}");
                    }
                }
            }
            HyperliquidWsMessage::UserFills { data } => {
                // UserFills channel is redundant with userEvents, but handle it for
                // backwards compatibility if explicitly subscribed
                if let Some(account_id) = account_id
                    && let Some(msg) = Self::handle_user_fills(
                        &data.fills,
                        context,
                        instruments,
                        cloid_cache,
                        account_id,
                        ts_init,
                        processed_trade_ids,
                    )
                {
                    result.push(msg);
                }
            }
            HyperliquidWsMessage::Trades { data } => {
                result.extend(Self::handle_trades(
                    &data,
                    instruments,
                    trade_subs,
                    processed_public_trade_ids,
                    ts_init,
                ));
            }
            HyperliquidWsMessage::AllMids { data } => {
                let mut mids = std::collections::HashMap::with_capacity(
                    data.mids.len().min(instruments.len()),
                );

                for (coin, mid_str) in &data.mids {
                    if let Some(instrument) = instruments.get(coin) {
                        match mid_str.parse::<Price>() {
                            Ok(price) => {
                                mids.insert(instrument.id(), price);
                            }
                            Err(e) => {
                                log::warn!("Failed to parse mid price for {coin}: {e}");
                            }
                        }
                    } else {
                        log::debug!("No instrument found for coin: {coin}");
                    }
                }

                if !mids.is_empty() {
                    // Take instead of clone on the last subscriber
                    let last_idx = all_mids_data_types.len().saturating_sub(1);
                    for (i, data_type) in all_mids_data_types.iter().enumerate() {
                        let mids_for_this = if i == last_idx {
                            std::mem::take(&mut mids)
                        } else {
                            mids.clone()
                        };
                        let all_mids = HyperliquidAllMids::new(mids_for_this, ts_init, ts_init);
                        result.push(NautilusWsMessage::CustomData(Data::Custom(
                            CustomData::new(Arc::new(all_mids), data_type.clone()),
                        )));
                    }
                }
            }
            HyperliquidWsMessage::AllDexsAssetCtxs { data } => {
                if let Some(msg) = Self::handle_all_dexs_asset_ctxs(
                    data,
                    all_dex_asset_ctxs_instrument_ids,
                    ts_init,
                ) {
                    result.push(msg);
                }
            }
            HyperliquidWsMessage::Bbo { data } => {
                if let Some(msg) = Self::handle_bbo(&data, instruments, ts_init) {
                    result.push(msg);
                }
            }
            HyperliquidWsMessage::L2Book { data } => {
                result.extend(Self::handle_l2_book(
                    &data,
                    instruments,
                    depth_subs,
                    ts_init,
                ));
            }
            HyperliquidWsMessage::ActiveAssetCtx { data }
            | HyperliquidWsMessage::ActiveSpotAssetCtx { data } => {
                result.extend(Self::handle_asset_context(
                    &data,
                    instruments,
                    asset_context_subs,
                    asset_context_caches,
                    ts_init,
                ));
            }
            HyperliquidWsMessage::UserTwapHistory { data } => {
                result.extend(Self::handle_user_twap_history(
                    &data,
                    context,
                    instruments,
                    ts_init,
                ));
            }
            HyperliquidWsMessage::UserTwapSliceFills { data } => {
                result.extend(Self::handle_user_twap_slice_fills(
                    &data,
                    context,
                    instruments,
                    ts_init,
                ));
            }
            HyperliquidWsMessage::Error { data } => {
                log::warn!("Received error from Hyperliquid WebSocket: {data}");
            }
            // Ignore other message types (subscription confirmations, etc)
            _ => {}
        }

        result
    }

    fn handle_order_updates(
        data: Vec<super::messages::WsOrderData>,
        context: FrameContext,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        cloid_cache: &CloidCache,
        account_id: AccountId,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let mut exec_reports = Vec::new();

        for mut order_update in data {
            let Some(instrument) = instruments.get(&order_update.order.coin) else {
                context.log_conversion_error("order_instrument", log::Level::Debug);
                continue;
            };

            let mapping = order_update
                .order
                .cloid
                .as_deref()
                .and_then(|cloid| cloid_cache.lock().get(&Ustr::from(cloid)).copied());

            if let Some(mapping) = mapping {
                order_update.order.reduce_only =
                    order_update.order.reduce_only.or(mapping.reduce_only);
            }

            let Ok(mut report) = parse_order_update(
                &order_update,
                instrument,
                account_id,
                ts_init,
                mapping.is_some(),
            ) else {
                context.log_conversion_error("order_update", log::Level::Error);
                continue;
            };

            if let Some(mapping) = mapping {
                report.client_order_id = Some(mapping.client_order_id);
            }

            exec_reports.push(ExecutionReport::Order(report));
        }

        if exec_reports.is_empty() {
            None
        } else {
            Some(NautilusWsMessage::ExecutionReports(exec_reports))
        }
    }

    fn handle_user_fills(
        fills: &[super::messages::WsFillData],
        context: FrameContext,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        cloid_cache: &CloidCache,
        account_id: AccountId,
        ts_init: UnixNanos,
        processed_trade_ids: &mut FifoCache<u64, 10_000>,
    ) -> Option<NautilusWsMessage> {
        let mut exec_reports = Vec::new();

        for fill in fills {
            let is_settlement = matches!(fill.dir, HyperliquidFillDirection::Settlement);
            if !is_settlement && processed_trade_ids.contains(&fill.tid) {
                log::debug!("Skipping duplicate fill: tid={}", fill.tid);
                continue;
            }

            let Some(instrument) = instruments.get(&fill.coin) else {
                context.log_conversion_error("fill_instrument", log::Level::Warn);
                continue;
            };

            let Ok(mut report) = parse_ws_fill_report(fill, instrument, account_id, ts_init) else {
                context.log_conversion_error("fill", log::Level::Error);
                continue;
            };

            // The engine deduplicates settlements after applying them
            if !is_settlement {
                processed_trade_ids.add(fill.tid);

                if let Some(cloid) = &fill.cloid
                    && let Some(client_order_id) = {
                        let cloid_ustr = Ustr::from(cloid.as_str());
                        cloid_cache
                            .lock()
                            .get(&cloid_ustr)
                            .map(|entry| entry.client_order_id)
                    }
                {
                    log::debug!("Resolved fill cloid {cloid} -> {client_order_id}");
                    report.client_order_id = Some(client_order_id);
                }
            }

            log::debug!(
                "Parsed fill report: venue_order_id={:?}, trade_id={:?}",
                report.venue_order_id,
                report.trade_id,
            );
            exec_reports.push(ExecutionReport::Fill(report));
        }

        if exec_reports.is_empty() {
            None
        } else {
            Some(NautilusWsMessage::ExecutionReports(exec_reports))
        }
    }

    fn handle_trades(
        data: &[super::messages::WsTradeData],
        instruments: &AHashMap<Ustr, InstrumentAny>,
        trade_subs: &AHashMap<Ustr, TradeStreamUses>,
        processed_public_trade_ids: &mut PublicTradeReplayCache,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        let mut trade_ticks = Vec::new();
        let mut public_trades = Vec::new();

        for trade in data {
            if let Some(instrument) = instruments.get(&trade.coin) {
                let uses = trade_subs.get(&trade.coin).copied().unwrap_or_default();

                if uses.ticks {
                    match parse_ws_trade_tick(trade, instrument, ts_init) {
                        Ok(tick) => trade_ticks.push(tick),
                        Err(e) => {
                            log::error!("Error parsing trade tick: {e}");
                        }
                    }
                }

                if uses.public_trades {
                    // Hyperliquid trade IDs can recur across blocks
                    let trade_key = (trade.time, trade.coin, trade.tid);
                    if processed_public_trade_ids.contains(&trade_key) {
                        log::debug!(
                            "Skipping replayed public trade: time={}, coin={}, tid={}",
                            trade.time,
                            trade.coin,
                            trade.tid
                        );
                        continue;
                    }

                    match parse_ws_public_trade(trade, instrument, ts_init) {
                        Ok(trade) => {
                            processed_public_trade_ids.add(trade_key);
                            public_trades.push(trade);
                        }
                        Err(e) => {
                            log::error!("Error parsing public trade: {e}");
                        }
                    }
                }
            } else {
                log::debug!("No instrument found for coin: {}", trade.coin);
            }
        }

        let mut result = Vec::with_capacity(1 + public_trades.len());
        if !trade_ticks.is_empty() {
            result.push(NautilusWsMessage::Trades(trade_ticks));
        }
        result.extend(public_trades.into_iter().map(|trade| {
            let instrument_id = trade.instrument_id;
            NautilusWsMessage::CustomData(Data::Custom(CustomData::new(
                Arc::new(trade),
                Self::public_trade_data_type(instrument_id),
            )))
        }));
        result
    }

    fn handle_bbo(
        data: &super::messages::WsBboData,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        if let Some(instrument) = instruments.get(&data.coin) {
            match parse_ws_quote_tick(data, instrument, ts_init) {
                Ok(quote_tick) => Some(NautilusWsMessage::Quote(quote_tick)),
                Err(e) => {
                    log::error!("Error parsing quote tick: {e}");
                    None
                }
            }
        } else {
            log::debug!("No instrument found for coin: {}", data.coin);
            None
        }
    }

    fn handle_l2_book(
        data: &super::messages::WsBookData,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        depth_subs: &AHashSet<Ustr>,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        let mut out = Vec::new();

        let Some(instrument) = instruments.get(&data.coin) else {
            log::debug!("No instrument found for coin: {}", data.coin);
            return out;
        };

        match parse_ws_order_book_deltas(data, instrument, ts_init) {
            Ok(deltas) => out.push(NautilusWsMessage::Deltas(deltas)),
            Err(e) => {
                log::error!("Error parsing order book deltas: {e}");
                out.push(NautilusWsMessage::BookInvalid {
                    instrument_id: instrument.id(),
                    output_gate: None,
                });
            }
        }

        if depth_subs.contains(&data.coin) {
            match parse_ws_order_book_depth(data, instrument, ts_init) {
                Ok(depth) => out.push(NautilusWsMessage::Depth(Box::new(depth))),
                Err(e) => log::error!("Error parsing order book depth: {e}"),
            }
        }

        out
    }

    fn handle_asset_context(
        data: &WsActiveAssetCtxData,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        asset_context_subs: &AHashMap<Ustr, AHashSet<AssetContextDataType>>,
        asset_context_caches: &mut AssetContextCaches,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        let mut result = Vec::new();

        let coin = match data {
            WsActiveAssetCtxData::Perp { coin, .. } => coin,
            WsActiveAssetCtxData::Spot { coin, .. } => coin,
        };

        if let Some(instrument) = instruments.get(coin) {
            let (mark_px, oracle_px, funding, open_interest) = match data {
                WsActiveAssetCtxData::Perp { ctx, .. } => (
                    &ctx.shared.mark_px,
                    Some(&ctx.oracle_px),
                    Some(&ctx.funding),
                    Some(&ctx.open_interest),
                ),
                WsActiveAssetCtxData::Spot { ctx, .. } => (&ctx.shared.mark_px, None, None, None),
            };

            let mark_changed = asset_context_caches.mark_price.get(coin) != Some(mark_px);
            let index_changed =
                oracle_px.is_some_and(|px| asset_context_caches.index_price.get(coin) != Some(px));
            let funding_changed = funding
                .is_some_and(|rate| asset_context_caches.funding_rate.get(coin) != Some(rate));
            let open_interest_changed = open_interest
                .is_some_and(|value| asset_context_caches.open_interest.get(coin) != Some(value));

            let subscribed_types = asset_context_subs.get(coin);

            if mark_changed || index_changed || funding_changed {
                match parse_ws_asset_context(data, instrument, ts_init) {
                    Ok((mark_price, index_price, funding_rate)) => {
                        if mark_changed
                            && subscribed_types
                                .is_some_and(|s| s.contains(&AssetContextDataType::MarkPrice))
                        {
                            asset_context_caches.mark_price.insert(*coin, *mark_px);
                            result.push(NautilusWsMessage::MarkPrice(mark_price));
                        }

                        if index_changed
                            && subscribed_types
                                .is_some_and(|s| s.contains(&AssetContextDataType::IndexPrice))
                        {
                            if let Some(px) = oracle_px {
                                asset_context_caches.index_price.insert(*coin, *px);
                            }

                            if let Some(index) = index_price {
                                result.push(NautilusWsMessage::IndexPrice(index));
                            }
                        }

                        if funding_changed
                            && subscribed_types
                                .is_some_and(|s| s.contains(&AssetContextDataType::FundingRate))
                        {
                            if let Some(rate) = funding {
                                asset_context_caches.funding_rate.insert(*coin, *rate);
                            }

                            if let Some(funding) = funding_rate {
                                result.push(NautilusWsMessage::FundingRate(funding));
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("Error parsing asset context: {e}");
                    }
                }
            }

            if let Some(value) = open_interest
                && open_interest_changed
                && subscribed_types.is_some_and(|s| s.contains(&AssetContextDataType::OpenInterest))
            {
                match parse_ws_open_interest(*value, instrument, ts_init) {
                    Ok(open_interest_data) => {
                        asset_context_caches.open_interest.insert(*coin, *value);

                        let data_type =
                            Self::open_interest_data_type(open_interest_data.instrument_id);
                        result.push(NautilusWsMessage::CustomData(Data::Custom(
                            CustomData::new(Arc::new(open_interest_data), data_type),
                        )));
                    }
                    Err(e) => {
                        log::error!("Error parsing open interest: {e}");
                    }
                }
            }
        } else {
            log::debug!("No instrument found for coin: {coin}");
        }

        result
    }

    fn handle_all_dexs_asset_ctxs(
        data: WsAllDexsAssetCtxsData,
        all_dex_asset_ctxs_instrument_ids: &AHashMap<Ustr, Vec<Option<InstrumentId>>>,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let mut entries = Vec::new();

        for (dex, ctxs) in data.ctxs {
            let dex_key = Ustr::from(dex.as_str());
            let Some(instrument_ids) = all_dex_asset_ctxs_instrument_ids.get(&dex_key) else {
                log::warn!("Missing Hyperliquid allDexsAssetCtxs mapping for dex='{dex}'");
                continue;
            };

            if ctxs.len() != instrument_ids.len() {
                // Mapping is rebuilt on each instrument refresh, instrument request, and data
                // client connect, so a count change means the universe drifted since the last
                // build and positional alignment can no longer be trusted until the next one.
                log::warn!(
                    "Hyperliquid allDexsAssetCtxs count mismatch for dex='{dex}': received {} contexts but cached {} instrument IDs (the next instrument refresh, instrument request, or data client connect rebuilds the mapping)",
                    ctxs.len(),
                    instrument_ids.len()
                );
            }

            for (index, ctx) in ctxs.into_iter().enumerate() {
                let instrument_id = match instrument_ids.get(index).copied() {
                    Some(Some(instrument_id)) => instrument_id,
                    Some(None) => continue,
                    None => {
                        log::warn!(
                            "Missing Hyperliquid allDexsAssetCtxs instrument mapping for dex='{dex}' index={index}"
                        );
                        continue;
                    }
                };

                match Self::normalize_all_dex_asset_ctx_entry(&dex, instrument_id, ctx) {
                    Ok(entry) => entries.push(entry),
                    Err(e) => {
                        log::warn!(
                            "Failed to normalize Hyperliquid allDexsAssetCtxs entry dex='{dex}' index={index}: {e}"
                        );
                    }
                }
            }
        }

        if entries.is_empty() {
            return None;
        }

        let payload = HyperliquidAllDexsAssetCtxs::new(entries, ts_init, ts_init);
        let data_type = DataType::new("HyperliquidAllDexsAssetCtxs", None, None);
        Some(NautilusWsMessage::CustomData(Data::Custom(
            CustomData::new(Arc::new(payload), data_type),
        )))
    }

    fn normalize_all_dex_asset_ctx_entry(
        dex: &str,
        instrument_id: InstrumentId,
        ctx: super::messages::PerpsAssetCtx,
    ) -> anyhow::Result<HyperliquidDexAssetCtx> {
        let mark_price = Price::from_decimal(ctx.shared.mark_px).map_err(anyhow::Error::msg)?;
        let oracle_price = Price::from_decimal(ctx.oracle_px).map_err(anyhow::Error::msg)?;
        let prev_day_price =
            Price::from_decimal(ctx.shared.prev_day_px).map_err(anyhow::Error::msg)?;
        let mid_price = ctx
            .shared
            .mid_px
            .map(|value| Price::from_decimal(value).map_err(anyhow::Error::msg))
            .transpose()?;
        let funding_rate = ctx.funding;
        let open_interest = ctx.open_interest;
        let premium = ctx.premium;
        let day_ntl_volume = ctx.shared.day_ntl_vlm;
        let day_base_volume = ctx
            .shared
            .day_base_vlm
            .ok_or_else(|| anyhow::anyhow!("missing dayBaseVlm"))?;
        let impact_prices = match ctx.shared.impact_pxs {
            Some(values) => match values.as_slice() {
                [bid, ask] => Some(HyperliquidImpactPrices {
                    bid: Price::from_decimal(*bid).map_err(anyhow::Error::msg)?,
                    ask: Price::from_decimal(*ask).map_err(anyhow::Error::msg)?,
                }),
                other => {
                    anyhow::bail!("expected 2 impact prices, received {}", other.len());
                }
            },
            None => None,
        };

        Ok(HyperliquidDexAssetCtx {
            dex: dex.to_string(),
            instrument_id,
            mark_price,
            oracle_price,
            prev_day_price,
            mid_price,
            impact_prices,
            funding_rate,
            open_interest,
            premium,
            day_ntl_volume,
            day_base_volume,
        })
    }

    fn open_interest_data_type(instrument_id: InstrumentId) -> DataType {
        let metadata = Params::new(
            [(
                "instrument_id".to_string(),
                serde_json::Value::String(instrument_id.to_string()),
            )]
            .into(),
        );
        DataType::new(
            "HyperliquidOpenInterest",
            Some(metadata),
            Some(instrument_id.to_string()),
        )
    }

    fn public_trade_data_type(instrument_id: InstrumentId) -> DataType {
        let metadata = Params::new(
            [(
                "instrument_id".to_string(),
                serde_json::Value::String(instrument_id.to_string()),
            )]
            .into(),
        );
        DataType::new(
            "HyperliquidPublicTrade",
            Some(metadata),
            Some(instrument_id.to_string()),
        )
    }

    fn handle_user_twap_history(
        data: &super::messages::WsUserTwapHistoryData,
        context: FrameContext,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        let is_snapshot = data.is_snapshot.unwrap_or(false);
        let mut result = Vec::with_capacity(data.history.len());

        for row in &data.history {
            let instrument = instruments.get(&row.state.coin);
            match parse_ws_twap_history_row(row, &data.user, is_snapshot, instrument, ts_init) {
                Ok(payload) => {
                    let user = payload.user.clone();
                    result.push(NautilusWsMessage::CustomData(Data::Custom(
                        CustomData::new(Arc::new(payload), Self::twap_history_data_type(&user)),
                    )));
                }
                Err(_) => {
                    context.log_conversion_error("twap_history", log::Level::Error);
                }
            }
        }

        result
    }

    fn handle_user_twap_slice_fills(
        data: &super::messages::WsUserTwapSliceFillsData,
        context: FrameContext,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        let is_snapshot = data.is_snapshot.unwrap_or(false);
        let mut result = Vec::with_capacity(data.twap_slice_fills.len());

        for item in &data.twap_slice_fills {
            let instrument = instruments.get(&item.fill.coin);
            match parse_ws_twap_slice_fill(item, &data.user, is_snapshot, instrument, ts_init) {
                Ok(payload) => {
                    let user = payload.user.clone();
                    result.push(NautilusWsMessage::CustomData(Data::Custom(
                        CustomData::new(Arc::new(payload), Self::twap_slice_fill_data_type(&user)),
                    )));
                }
                Err(_) => {
                    context.log_conversion_error("twap_slice_fill", log::Level::Error);
                }
            }
        }

        result
    }

    fn twap_history_data_type(user: &str) -> DataType {
        let metadata = Params::new(
            [(
                "user".to_string(),
                serde_json::Value::String(user.to_string()),
            )]
            .into(),
        );
        DataType::new(
            "HyperliquidTwapHistory",
            Some(metadata),
            Some(user.to_string()),
        )
    }

    fn twap_slice_fill_data_type(user: &str) -> DataType {
        let metadata = Params::new(
            [(
                "user".to_string(),
                serde_json::Value::String(user.to_string()),
            )]
            .into(),
        );
        DataType::new(
            "HyperliquidTwapSliceFill",
            Some(metadata),
            Some(user.to_string()),
        )
    }
}

#[derive(Clone, Copy)]
struct CandleExpiry {
    through: UnixNanos,
    frames_remaining: usize,
}

#[derive(Default)]
struct CandleStreams {
    streams: AHashMap<String, CandleStream>,
    deadlines: BTreeMap<UnixNanos, AHashSet<String>>,
}

impl CandleStreams {
    fn register(&mut self, key: String, bar_type: BarType) {
        self.streams
            .entry(key)
            .and_modify(|stream| stream.bar_type = bar_type)
            .or_insert(CandleStream {
                bar_type,
                pending: None,
                last_emitted: None,
            });
    }

    fn unregister(&mut self, key: &str) {
        if let Some(stream) = self.streams.remove(key)
            && let Some(pending) = stream.pending
        {
            Self::remove_deadline(&mut self.deadlines, key, pending.deadline);
        }
    }

    fn deadline(&self) -> Option<UnixNanos> {
        self.deadlines
            .first_key_value()
            .map(|(&deadline, _)| deadline)
    }

    fn observe(
        &mut self,
        data: CandleData,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        ts_init: UnixNanos,
    ) -> Option<Bar> {
        let key = format!("candle:{}:{}", data.s, data.i);
        let stream = self.streams.get_mut(&key)?;
        let instrument = instruments.get(&data.s)?;

        if stream
            .last_emitted
            .is_some_and(|close| data.close_time <= close)
        {
            return None;
        }

        if let Some(pending) = &mut stream.pending {
            match data.close_time.cmp(&pending.data.close_time) {
                std::cmp::Ordering::Less => return None,
                std::cmp::Ordering::Equal => {
                    pending.data = data;
                    return None;
                }
                std::cmp::Ordering::Greater => {}
            }
        }

        // Hyperliquid reports the interval's last millisecond inclusively
        let Some(deadline) = data
            .close_time
            .checked_add(1 + CANDLE_COMPLETION_GRACE_MS)
            .and_then(|millis| millis_to_nanos(millis).ok())
        else {
            log::warn!(
                "Candle deadline is out of range for {key}: {}",
                data.close_time
            );
            return None;
        };

        let previous = stream.pending.replace(PendingCandle { data, deadline });
        if let Some(previous) = &previous {
            Self::remove_deadline(&mut self.deadlines, &key, previous.deadline);
        }

        self.deadlines.entry(deadline).or_default().insert(key);

        previous.and_then(|pending| stream.emit(&pending.data, instrument, ts_init))
    }

    fn expire(
        &mut self,
        through: UnixNanos,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        ts_init: UnixNanos,
        output: &mut VecDeque<NautilusWsMessage>,
    ) {
        while let Some(entry) = self.deadlines.first_entry()
            && *entry.key() <= through
        {
            for key in entry.remove() {
                if let Some(stream) = self.streams.get_mut(&key)
                    && let Some(pending) = stream.pending.take()
                    && let Some(instrument) = instruments.get(&pending.data.s)
                    && let Some(bar) = stream.emit(&pending.data, instrument, ts_init)
                {
                    output.push_back(NautilusWsMessage::Candle(bar));
                }
            }
        }
    }

    fn remove_deadline(
        deadlines: &mut BTreeMap<UnixNanos, AHashSet<String>>,
        key: &str,
        deadline: UnixNanos,
    ) {
        if let Entry::Occupied(mut entry) = deadlines.entry(deadline) {
            entry.get_mut().remove(key);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }
}

struct CandleStream {
    bar_type: BarType,
    pending: Option<PendingCandle>,
    last_emitted: Option<u64>,
}

impl CandleStream {
    fn emit(
        &mut self,
        data: &CandleData,
        instrument: &InstrumentAny,
        ts_init: UnixNanos,
    ) -> Option<Bar> {
        match parse_ws_candle(data, instrument, &self.bar_type, ts_init) {
            Ok(bar) => {
                self.last_emitted = Some(data.close_time);
                Some(bar)
            }
            Err(e) => {
                log::error!("Error parsing closed candle: {e}");
                None
            }
        }
    }
}

struct PendingCandle {
    data: CandleData,
    deadline: UnixNanos,
}

async fn wait_for_candle_deadline(clock: &AtomicTime, deadline: Option<UnixNanos>) -> UnixNanos {
    let Some(deadline) = deadline else {
        return std::future::pending().await;
    };

    loop {
        let now = clock.get_time_ns();
        match deadline.duration_since(&now) {
            Some(delay) if !delay.is_zero() => tokio::time::sleep(delay.into()).await,
            _ => return now,
        }
    }
}

#[derive(PartialEq, Eq)]
enum CompactRequestConfirmation {
    Unmatched,
    StreamRetained,
    StreamRemoved,
}

#[derive(Debug, Default)]
struct CompactBookStream {
    book: Option<CompactBook>,
    desired: bool,
    confirmed: bool,
    generation: u64,
    pending: VecDeque<(bool, u64)>,
    output_gate: SnapshotGate,
}

impl Drop for CompactBookStream {
    fn drop(&mut self) {
        self.output_gate.lock().close();
    }
}

#[derive(Clone, Copy)]
struct FrameContext {
    client_id: u64,
    payload_bytes: usize,
}

impl FrameContext {
    fn log_decode_error(self, text: &str, e: &serde_json::Error) {
        // Error Display can echo private values, including unknown tags and invalid fields
        let channel = serde_json::from_str::<FrameHeader>(text)
            .map_or("unknown", |header| header.channel.as_str());

        log::error!(
            "Error parsing WebSocket message: channel={channel}, client_id={}, payload_bytes={}, category={:?}, line={}, column={}",
            self.client_id,
            self.payload_bytes,
            e.classify(),
            e.line(),
            e.column(),
        );
    }

    fn log_conversion_error(self, class: &'static str, level: log::Level) {
        log::log!(
            level,
            "Error parsing WebSocket message: class={class}, client_id={}, payload_bytes={}, category=conversion",
            self.client_id,
            self.payload_bytes,
        );
    }
}

#[derive(Deserialize)]
struct FrameHeader {
    channel: HyperliquidWsChannel,
}

#[derive(Debug, thiserror::Error)]
enum PostSendError {
    #[error(transparent)]
    Transport(SendError),
    #[error(transparent)]
    Retry(RetryError),
    #[error("Post deadline expired")]
    Deadline,
}

async fn send_post_with_retry<F, Fut>(
    retry_manager: &RetryManager<PostSendError>,
    deadline: tokio::time::Instant,
    cancellation_token: &CancellationToken,
    send: F,
) -> Result<(), PostSendError>
where
    F: Fn() -> Fut + Clone,
    Fut: Future<Output = Result<(), PostSendError>>,
{
    let invocation = retry_manager
        .invocation(
            "websocket_post_send",
            || {
                let send = send.clone();
                async move { send_post_before_deadline(deadline, cancellation_token, send).await }
            },
            should_retry_post_send,
            PostSendError::Retry,
        )
        .cancellation_token(cancellation_token)
        .execute();
    tokio::pin!(invocation);

    tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline) => {
            Err(PostSendError::Deadline)
        }
        result = &mut invocation => result,
    }
}

async fn send_post_before_deadline<F, Fut>(
    deadline: tokio::time::Instant,
    cancellation_token: &CancellationToken,
    send: F,
) -> Result<(), PostSendError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), PostSendError>>,
{
    if cancellation_token.is_cancelled() {
        return Err(PostSendError::Retry(RetryError::Canceled));
    }

    if tokio::time::Instant::now() >= deadline {
        return Err(PostSendError::Deadline);
    }

    send().await
}

// A reconnect follows each of these, so replay restores desired subscriptions
fn is_socket_drop_error(error: &HyperliquidWsError) -> bool {
    matches!(
        error,
        HyperliquidWsError::TransportSend(
            SendError::ConnectionChanged | SendError::BrokenPipe(_) | SendError::WriteTimeout
        )
    )
}

fn should_retry_post_send(error: &PostSendError) -> bool {
    matches!(
        error,
        PostSendError::Transport(SendError::Timeout | SendError::ConnectionChanged)
    )
}

fn subscription_response_key(
    sub: &SubscriptionRequest,
    subscriptions: &SubscriptionState,
) -> String {
    let key = subscription_to_key(sub);

    let SubscriptionRequest::SpotState { user, .. } = sub else {
        return key;
    };

    // Spot acknowledgements omit isPortfolioMargin; retain the tracked request's flag
    let prefix = format!("{}:{user}:", HyperliquidWsChannel::SpotState.as_str());
    subscriptions
        .all_topics()
        .into_iter()
        .find(|topic| topic.starts_with(&prefix))
        .unwrap_or(key)
}

pub(super) fn subscription_to_key(sub: &SubscriptionRequest) -> String {
    match sub {
        SubscriptionRequest::AllMids { dex } => {
            if let Some(dex_name) = dex {
                format!("{}:{dex_name}", HyperliquidWsChannel::AllMids.as_str())
            } else {
                HyperliquidWsChannel::AllMids.as_str().to_string()
            }
        }
        SubscriptionRequest::AllDexsAssetCtxs => {
            HyperliquidWsChannel::AllDexsAssetCtxs.as_str().to_string()
        }
        SubscriptionRequest::Notification { user } => {
            format!("{}:{user}", HyperliquidWsChannel::Notification.as_str())
        }
        SubscriptionRequest::WebData2 { user } => {
            format!("{}:{user}", HyperliquidWsChannel::WebData2.as_str())
        }
        SubscriptionRequest::ClearinghouseState { user } => {
            format!(
                "{}:{user}",
                HyperliquidWsChannel::ClearinghouseState.as_str()
            )
        }
        SubscriptionRequest::SpotState {
            user,
            is_portfolio_margin,
        } => {
            format!(
                "{}:{user}:{is_portfolio_margin}",
                HyperliquidWsChannel::SpotState.as_str()
            )
        }
        SubscriptionRequest::Candle { coin, interval } => {
            format!(
                "{}:{coin}:{}",
                HyperliquidWsChannel::Candle.as_str(),
                interval.as_str()
            )
        }
        SubscriptionRequest::L2Book { coin, .. } => {
            format!("{}:{coin}", HyperliquidWsChannel::L2Book.as_str())
        }
        SubscriptionRequest::L2 { coin, .. } => {
            format!("{}:{coin}", HyperliquidWsChannel::L2.as_str())
        }
        SubscriptionRequest::Trades { coin } => {
            format!("{}:{coin}", HyperliquidWsChannel::Trades.as_str())
        }
        SubscriptionRequest::OrderUpdates { user } => {
            format!("{}:{user}", HyperliquidWsChannel::OrderUpdates.as_str())
        }
        SubscriptionRequest::UserEvents { user } => {
            format!("{}:{user}", HyperliquidWsChannel::UserEvents.as_str())
        }
        SubscriptionRequest::UserFills { user, .. } => {
            format!("{}:{user}", HyperliquidWsChannel::UserFills.as_str())
        }
        SubscriptionRequest::UserFundings { user } => {
            format!("{}:{user}", HyperliquidWsChannel::UserFundings.as_str())
        }
        SubscriptionRequest::UserNonFundingLedgerUpdates { user } => {
            format!(
                "{}:{user}",
                HyperliquidWsChannel::UserNonFundingLedgerUpdates.as_str()
            )
        }
        SubscriptionRequest::ActiveAssetCtx { coin } => {
            format!("{}:{coin}", HyperliquidWsChannel::ActiveAssetCtx.as_str())
        }
        SubscriptionRequest::ActiveSpotAssetCtx { coin } => {
            format!(
                "{}:{coin}",
                HyperliquidWsChannel::ActiveSpotAssetCtx.as_str()
            )
        }
        SubscriptionRequest::ActiveAssetData { user, coin } => {
            format!(
                "{}:{user}:{coin}",
                HyperliquidWsChannel::ActiveAssetData.as_str()
            )
        }
        SubscriptionRequest::UserTwapSliceFills { user } => {
            format!(
                "{}:{user}",
                HyperliquidWsChannel::UserTwapSliceFills.as_str()
            )
        }
        SubscriptionRequest::UserTwapHistory { user } => {
            format!("{}:{user}", HyperliquidWsChannel::UserTwapHistory.as_str())
        }
        SubscriptionRequest::Bbo { coin } => {
            format!("{}:{coin}", HyperliquidWsChannel::Bbo.as_str())
        }
    }
}

fn serialize_request(request: &HyperliquidWsRequest) -> Result<String, HyperliquidWsError> {
    serde_json::to_string(request)
        .map_err(|e| HyperliquidWsError::MessageSerialization(e.to_string()))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, LazyLock, Once,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use ahash::{AHashMap, AHashSet};
    use futures_util::StreamExt;
    use log::{Level, LevelFilter, Log, Metadata, Record};
    use nautilus_common::cache::fifo::{FifoCache, FifoCacheMap};
    use nautilus_core::{AtomicTime, nanos::UnixNanos};
    use nautilus_live::book::snapshot::SnapshotGate;
    use nautilus_model::{
        data::{Bar, BarType, Data, TradeTick},
        enums::{AggressorSide, OrderStatus},
        identifiers::{AccountId, ClientOrderId, InstrumentId, Symbol, TradeId},
        instruments::{CryptoPerpetual, Instrument, InstrumentAny},
        types::{Currency, Price, Quantity},
    };
    use nautilus_network::{
        RECONNECTED,
        error::SendError,
        mode::ConnectionMode,
        ratelimiter::quota::Quota,
        retry::{RetryConfig, RetryError, RetryManager},
        websocket::{SubscriptionState, WebSocketConfig, channel_epoch_message_handler},
    };
    use parking_lot::Mutex;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_util::sync::CancellationToken;
    use ustr::Ustr;

    use super::{
        super::{
            client::{AssetContextDataType, CloidCache, CloidMapping},
            error::HyperliquidWsError,
            messages::{
                CandleData, ExecutionReport, HyperliquidWsMessage, HyperliquidWsRequest,
                NautilusWsMessage, PerpsAssetCtx, PostRequest, SharedAssetCtx, SpotAssetCtx,
                SubscriptionRequest, WsActiveAssetCtxData, WsAllDexsAssetCtxsData, WsBookData,
                WsFillData, WsLevelData, WsTradeData,
            },
            post::PostRouter,
            rate_limits::WebSocketRateLimits,
            trades::TradeStreamUses,
        },
        AllMidsDataTypeCache, AssetContextCaches, CandleExpiry, CandleStreams, FeedHandler,
        FrameContext, HandlerCommand, PostSendError, send_post_before_deadline,
        send_post_with_retry, should_retry_post_send, subscription_to_key,
    };
    use crate::{
        common::{
            consts::{
                HYPERLIQUID_VENUE, HYPERLIQUID_WS_MESSAGES_PER_MINUTE,
                HYPERLIQUID_WS_SUBSCRIPTIONS_MAX,
            },
            enums::{HyperliquidFillDirection, HyperliquidSide},
        },
        data_types::{
            HyperliquidAllDexsAssetCtxs, HyperliquidOpenInterest, HyperliquidPublicTrade,
        },
        http::parse::{create_instrument_from_def, parse_outcome_instruments},
        websocket::book::BookStreamOptions,
    };

    const SECRET_MARKER: &str = "OUTBOUND_SECRET_MARKER";
    // Hyperliquid mainnet candleSnapshot data wrapped in the WebSocket candle envelope
    const CANDLE_FRAME: &str = include_str!("../../test_data/ws_candle.json");
    const CANDLE_KEY: &str = "candle:BTC:1m";
    const CANDLE_DEADLINE_NS: u64 = 1_795_656_902_000_000_000;

    // Captured from api.hyperliquid.xyz/ws on 2026-12-18 for an inactive BTC compact stream
    const COMPACT_UNSUBSCRIBED_FRAME: &str =
        include_str!("../../test_data/ws_l2_already_unsubscribed.json");
    const COMPACT_SUBSCRIBE_ACK: &str = r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2","c":"BTC"}}}"#;
    const COMPACT_UNSUBSCRIBE_ACK: &str = r#"{"channel":"subscriptionResponse","data":{"method":"unsubscribe","subscription":{"type":"l2","c":"BTC"}}}"#;

    static CANDLE_EXPIRED_CLOCK: LazyLock<AtomicTime> =
        LazyLock::new(|| AtomicTime::new(false, UnixNanos::from(CANDLE_DEADLINE_NS + 1)));

    struct LogCapture {
        messages: Mutex<Vec<String>>,
    }

    static LOG_CAPTURE: LogCapture = LogCapture {
        messages: Mutex::new(Vec::new()),
    };

    static LOG_INSTALL: Once = Once::new();
    static LOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    impl LogCapture {
        fn clear(&self) {
            self.messages.lock().clear();
        }

        fn messages(&self) -> Vec<String> {
            self.messages.lock().clone()
        }
    }

    impl Log for LogCapture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.level() <= Level::Debug
                && metadata.target().starts_with("nautilus_hyperliquid::")
        }

        fn log(&self, record: &Record<'_>) {
            if self.enabled(record.metadata()) {
                let message = record.args().to_string();
                self.messages.lock().push(message);
            }
        }

        fn flush(&self) {}
    }

    #[rstest]
    #[case::reduce_only(Some(true), "0.000")]
    #[case::ordinary(Some(false), "0.008")]
    #[case::external(None, "0.000")]
    fn test_order_update_without_reduce_only_flag(
        #[case] reduce_only: Option<bool>,
        #[case] expected_filled: &str,
    ) {
        let cloid = Ustr::from("0x00000000000000000000000000000001");
        let client_order_id = ClientOrderId::new("O-TRACKED");
        let cloid_cache: CloidCache = Arc::new(Mutex::new(FifoCacheMap::new()));
        if reduce_only.is_some() {
            cloid_cache.lock().insert(
                cloid,
                CloidMapping {
                    client_order_id,
                    reduce_only,
                },
            );
        }

        let updates = serde_json::from_value(json!([{
            "order": {
                "coin": "BTC", "side": "A", "limitPx": "60000", "sz": "0.002",
                "oid": 123, "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.01", "cloid": cloid.as_str(),
            },
            "status": "canceled", "statusTimestamp": 1_700_000_001_000_u64,
        }]))
        .unwrap();
        let instrument = btc_perp();

        let message = FeedHandler::handle_order_updates(
            updates,
            FrameContext {
                client_id: 0,
                payload_bytes: 0,
            },
            &AHashMap::from([(Ustr::from("BTC"), instrument)]),
            &cloid_cache,
            AccountId::new("HYPERLIQUID-001"),
            UnixNanos::default(),
        )
        .unwrap();

        let NautilusWsMessage::ExecutionReports(reports) = message else {
            panic!("expected execution reports");
        };

        let [ExecutionReport::Order(report)] = reports.as_slice() else {
            panic!("expected one order status report");
        };

        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.quantity, Quantity::from("0.01000"));
        assert_eq!(report.filled_qty, Quantity::from(expected_filled));
        assert_eq!(report.reduce_only, reduce_only == Some(true));
        assert_eq!(
            report.client_order_id,
            Some(
                reduce_only.map_or_else(|| ClientOrderId::new(cloid.as_str()), |_| client_order_id)
            ),
        );
    }

    #[rstest]
    #[case::order("Close Long", false)]
    #[case::settlement("Settlement", true)]
    fn test_user_fill_redelivery(
        #[case] direction: HyperliquidFillDirection,
        #[case] settlement: bool,
    ) {
        let meta =
            serde_json::from_str(include_str!("../../test_data/http_outcome_meta.json")).unwrap();
        let definitions = parse_outcome_instruments(&meta).unwrap();
        let instrument = create_instrument_from_def(&definitions[0], UnixNanos::default()).unwrap();
        let account_id = AccountId::from("HYPERLIQUID-001");

        let fill = WsFillData {
            coin: Ustr::from("#10"),
            px: dec!(1),
            sz: dec!(7),
            side: HyperliquidSide::Sell,
            time: 1_700_000_000_000,
            start_position: dec!(7),
            dir: direction,
            closed_pnl: Decimal::ZERO,
            hash: "0x0".to_string(),
            oid: 123,
            crossed: false,
            fee: Decimal::ZERO,
            tid: 456,
            liquidation: None,
            fee_token: Ustr::from("USDC"),
            builder_fee: None,
            cloid: None,
            twap_id: None,
        };

        let instruments = AHashMap::from([(fill.coin, instrument)]);
        let cloid_cache = Arc::new(Mutex::new(FifoCacheMap::new()));
        let mut processed = FifoCache::new();

        let context = FrameContext {
            client_id: 0,
            payload_bytes: 0,
        };

        let mut dispatch = || {
            FeedHandler::handle_user_fills(
                std::slice::from_ref(&fill),
                context,
                &instruments,
                &cloid_cache,
                account_id,
                UnixNanos::default(),
                &mut processed,
            )
        };

        let Some(NautilusWsMessage::ExecutionReports(first)) = dispatch() else {
            panic!("Expected a fill report");
        };

        let [ExecutionReport::Fill(first)] = first.as_slice() else {
            panic!("Expected one fill report");
        };

        assert_eq!(first.is_settlement, settlement);

        let duplicate = dispatch();
        if settlement {
            let Some(NautilusWsMessage::ExecutionReports(repeated)) = duplicate else {
                panic!("Expected the settlement to be redelivered");
            };

            let [ExecutionReport::Fill(report)] = repeated.as_slice() else {
                panic!("Expected one settlement report");
            };

            assert!(report.is_settlement);
            assert_eq!(report.trade_id, first.trade_id);
        } else {
            assert!(duplicate.is_none());
        }
    }

    #[rstest]
    #[case::exact_replay("BTC", 0, 0, 1)]
    #[case::different_time("BTC", 1, 0, 2)]
    #[case::different_tid("BTC", 0, 1, 2)]
    #[case::different_coin("ETH", 0, 0, 2)]
    fn test_public_trade_replay_identity(
        #[case] second_coin: &str,
        #[case] time_offset_ms: u64,
        #[case] tid_offset: u64,
        #[case] public_trade_count: usize,
    ) {
        let mut trades: Vec<WsTradeData> =
            serde_json::from_str(include_str!("../../test_data/http_recent_trades_btc.json"))
                .unwrap();
        let first = trades.swap_remove(0);
        let mut second = first.clone();
        second.coin = Ustr::from(second_coin);
        second.time += time_offset_ms;
        second.tid += tid_offset;

        let instruments = AHashMap::from([
            (Ustr::from("BTC"), btc_perp()),
            (Ustr::from("ETH"), usdc_perp(Currency::from("ETH"))),
        ]);
        let first_id = instruments[&first.coin].id();
        let second_id = instruments[&second.coin].id();

        let uses = TradeStreamUses {
            ticks: true,
            public_trades: true,
        };

        let subscriptions = AHashMap::from_iter(instruments.keys().map(|coin| (*coin, uses)));
        let ts_init = UnixNanos::from(1_769_916_003_000_000_000);
        let messages = FeedHandler::handle_trades(
            &[first, second],
            &instruments,
            &subscriptions,
            &mut FifoCache::new(),
            ts_init,
        );

        let [NautilusWsMessage::Trades(ticks), public_trades @ ..] = messages.as_slice() else {
            panic!("Expected trade ticks followed by custom public trades");
        };

        let first_tick = TradeTick::new(
            first_id,
            Price::from("104320.00"),
            Quantity::from("0.015"),
            AggressorSide::Sell,
            TradeId::new("300003"),
            UnixNanos::from(1_769_916_002_000_000_000),
            ts_init,
        );

        let second_tick = TradeTick {
            instrument_id: second_id,
            trade_id: TradeId::new((300_003 + tid_offset).to_string()),
            ts_event: UnixNanos::from(1_769_916_002_000_000_000 + time_offset_ms * 1_000_000),
            ..first_tick
        };

        let expected_ticks = [first_tick, second_tick];
        assert_eq!(ticks, &expected_ticks);
        assert_eq!(public_trades.len(), public_trade_count);

        for (message, tick) in public_trades.iter().zip(expected_ticks) {
            let NautilusWsMessage::CustomData(Data::Custom(custom)) = message else {
                panic!("Expected custom public trade");
            };

            let trade = custom
                .data
                .as_any()
                .downcast_ref::<HyperliquidPublicTrade>()
                .expect("expected HyperliquidPublicTrade");
            assert_eq!(
                *trade,
                HyperliquidPublicTrade::new(
                    tick.instrument_id,
                    tick.price,
                    tick.size,
                    tick.aggressor_side,
                    tick.trade_id.to_string(),
                    "0xbuyer3".to_owned(),
                    "0xseller3".to_owned(),
                    "0x0000000000000000000000000000000000000000000000000000000000000003".to_owned(),
                    tick.ts_event,
                    tick.ts_init,
                ),
            );
            assert_eq!(custom.data_type.type_name(), "HyperliquidPublicTrade");
            assert_eq!(
                custom
                    .data_type
                    .metadata()
                    .unwrap()
                    .get_str("instrument_id"),
                Some(tick.instrument_id.to_string().as_str()),
            );
        }
    }

    #[rstest]
    fn all_mids_cache_projects_subscriptions_without_scanning_every_websocket_message() {
        let mut cache = AllMidsDataTypeCache::default();

        assert_eq!(cache.as_slice().len(), 1);
        assert!(cache.as_slice()[0].metadata().is_none());

        cache.apply(
            &SubscriptionRequest::AllMids {
                dex: Some("xyz".to_owned()),
            },
            true,
        );
        assert_eq!(cache.as_slice().len(), 1);
        assert_eq!(
            cache.as_slice()[0]
                .metadata()
                .and_then(|metadata| metadata.get_str("dex")),
            Some("xyz"),
        );

        cache.apply(&SubscriptionRequest::AllMids { dex: None }, true);
        assert_eq!(cache.as_slice().len(), 2);

        cache.apply(
            &SubscriptionRequest::AllMids {
                dex: Some("xyz".to_owned()),
            },
            false,
        );
        assert_eq!(cache.as_slice().len(), 1);
        assert_eq!(cache.as_slice()[0].type_name(), "HyperliquidAllMids");
        assert!(cache.as_slice()[0].metadata().is_none());

        cache.apply(&SubscriptionRequest::AllMids { dex: None }, false);
        assert_eq!(cache.as_slice().len(), 1);
        assert_eq!(cache.as_slice()[0].type_name(), "HyperliquidAllMids");
        assert!(cache.as_slice()[0].metadata().is_none());
    }

    fn btc_perp() -> InstrumentAny {
        usdc_perp(Currency::from("BTC"))
    }

    fn usdc_perp(base_currency: Currency) -> InstrumentAny {
        let symbol = Symbol::new(format!("{base_currency}-PERP"));

        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(InstrumentId::new(symbol, *HYPERLIQUID_VENUE))
                .raw_symbol(symbol)
                .base_currency(base_currency)
                .quote_currency(Currency::from("USDC"))
                .settlement_currency(Currency::from("USDC"))
                .is_inverse(false)
                .price_precision(2)
                .size_precision(3)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn one_level_book() -> WsBookData {
        WsBookData {
            coin: Ustr::from("BTC"),
            levels: [
                vec![WsLevelData {
                    px: dec!(100.00),
                    sz: dec!(1.0),
                    n: 1,
                }],
                vec![WsLevelData {
                    px: dec!(100.01),
                    sz: dec!(1.0),
                    n: 1,
                }],
            ],
            time: 1_700_000_000_000,
        }
    }

    fn compact_handler() -> FeedHandler {
        let (_, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            SubscriptionState::new(':'),
            Arc::new(Mutex::new(FifoCacheMap::new())),
            PostRouter::new(),
            Arc::new(WebSocketRateLimits::new()),
            1,
            Arc::new(dashmap::DashMap::new()),
        );
        handler.instruments.insert(Ustr::from("BTC"), btc_perp());
        handler
    }

    #[rstest]
    fn candle_expiry_publishes_latest_revision_once_at_deadline() {
        let (mut candles, instruments, first) = candle_stream();

        let latest = CandleData {
            c: dec!(60704.0),
            v: dec!(11.456),
            ..first
        };

        let before = UnixNanos::from(CANDLE_DEADLINE_NS - 1);
        let deadline = UnixNanos::from(CANDLE_DEADLINE_NS);
        let emitted_at = UnixNanos::from(CANDLE_DEADLINE_NS + 10);
        let mut output = VecDeque::new();

        assert!(candles.observe(first, &instruments, before).is_none());
        assert!(
            candles
                .observe(latest.clone(), &instruments, before)
                .is_none()
        );
        assert_eq!(candles.deadline(), Some(deadline));
        candles.expire(before, &instruments, before, &mut output);
        assert!(output.is_empty());

        candles.expire(deadline, &instruments, emitted_at, &mut output);

        let Some(NautilusWsMessage::Candle(bar)) = output.pop_front() else {
            panic!("expected a candle at its deadline");
        };

        assert_eq!(bar, expected_candle("60704.0", "11.456", emitted_at));

        assert!(candles.observe(latest, &instruments, emitted_at).is_none());
        assert_eq!(candles.deadline(), None);
        candles.expire(emitted_at, &instruments, emitted_at, &mut output);
        assert!(output.is_empty());
    }

    #[rstest]
    fn candle_rollover_ignores_older_updates_and_disarms_previous_deadline() {
        let (mut candles, instruments, first) = candle_stream();

        let older = CandleData {
            t: first.t - 60_000,
            close_time: first.close_time - 60_000,
            ..first
        };

        let next = CandleData {
            t: first.t + 60_000,
            close_time: first.close_time + 60_000,
            ..first
        };

        let rollover_at = UnixNanos::from(1_795_656_900_500_000_000);
        let mut output = VecDeque::new();

        assert!(
            candles
                .observe(first.clone(), &instruments, rollover_at)
                .is_none()
        );
        assert!(candles.observe(older, &instruments, rollover_at).is_none());

        let bar = candles.observe(next, &instruments, rollover_at).unwrap();
        assert_eq!(bar, expected_candle("60702.0", "23.642", rollover_at));
        assert!(candles.observe(first, &instruments, rollover_at).is_none());
        let first_deadline = UnixNanos::from(CANDLE_DEADLINE_NS);
        candles.expire(first_deadline, &instruments, first_deadline, &mut output);
        assert!(output.is_empty());
        assert_eq!(
            candles.deadline(),
            Some(UnixNanos::from(1_795_656_962_000_000_000))
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn candle_expiry_consumes_failed_conversion(#[case] missing_instrument: bool) {
        let (mut candles, mut instruments, mut candle) = candle_stream();
        if !missing_instrument {
            candle.t = u64::MAX;
        }

        let deadline = UnixNanos::from(CANDLE_DEADLINE_NS);
        assert!(candles.observe(candle, &instruments, deadline).is_none());

        if missing_instrument {
            instruments.clear();
        }

        let mut output = VecDeque::new();

        candles.expire(deadline, &instruments, deadline, &mut output);

        assert_eq!(candles.deadline(), None);
        assert!(output.is_empty());
        assert!(candles.streams[CANDLE_KEY].pending.is_none());
    }

    #[rstest]
    fn candle_expiry_discards_invalid_ohlc_and_accepts_a_later_revision() {
        let (mut candles, instruments, valid) = candle_stream();

        let invalid = CandleData {
            c: dec!(60730.0),
            ..valid
        };

        let deadline = UnixNanos::from(CANDLE_DEADLINE_NS);
        let mut output = VecDeque::new();

        assert!(candles.observe(invalid, &instruments, deadline).is_none());
        candles.expire(deadline, &instruments, deadline, &mut output);
        assert!(output.is_empty());
        assert_eq!(candles.deadline(), None);

        assert!(candles.observe(valid, &instruments, deadline).is_none());
        candles.expire(deadline, &instruments, deadline, &mut output);

        let Some(NautilusWsMessage::Candle(bar)) = output.pop_front() else {
            panic!("expected a valid revision to publish after the malformed candle");
        };

        assert_eq!(bar, expected_candle("60702.0", "23.642", deadline));
        assert!(output.is_empty());
    }

    #[rstest]
    fn candle_unsubscribe_clears_pending_and_emitted_state() {
        let (mut candles, instruments, first) = candle_stream();

        let next = CandleData {
            t: first.t + 60_000,
            close_time: first.close_time + 60_000,
            ..first
        };

        let now = UnixNanos::from(CANDLE_DEADLINE_NS);
        assert!(candles.observe(first.clone(), &instruments, now).is_none());
        assert!(candles.observe(next.clone(), &instruments, now).is_some());

        candles.unregister(CANDLE_KEY);
        assert!(candles.observe(next, &instruments, now).is_none());
        assert_eq!(candles.deadline(), None);

        candles.register(CANDLE_KEY.to_string(), candle_bar_type());
        assert!(candles.observe(first, &instruments, now).is_none());
        assert_eq!(candles.deadline(), Some(now));
    }

    #[rstest]
    fn candle_expiry_publishes_all_intervals_at_shared_deadline() {
        let (mut candles, instruments, minute) = candle_stream();
        let five_min_type = BarType::from("BTC-PERP.HYPERLIQUID-5-MINUTE-LAST-EXTERNAL");
        candles.register("candle:BTC:5m".to_string(), five_min_type);

        let five_min = CandleData {
            t: minute.t - 240_000,
            i: Ustr::from("5m"),
            ..minute
        };

        let deadline = UnixNanos::from(CANDLE_DEADLINE_NS);
        let mut output = VecDeque::new();

        assert!(candles.observe(minute, &instruments, deadline).is_none());
        assert!(candles.observe(five_min, &instruments, deadline).is_none());
        candles.expire(deadline, &instruments, deadline, &mut output);

        let mut bars: Vec<_> = output
            .into_iter()
            .map(|message| {
                let NautilusWsMessage::Candle(bar) = message else {
                    panic!("expected a candle");
                };

                bar
            })
            .collect();

        bars.sort_by_key(|bar| bar.ts_event);
        let one_min_bar = expected_candle("60702.0", "23.642", deadline);

        let five_min_bar = Bar {
            bar_type: five_min_type,
            ts_event: UnixNanos::from(1_795_656_600_000_000_000),
            ..one_min_bar
        };

        assert_eq!(bars, [five_min_bar, one_min_bar]);
        assert_eq!(candles.deadline(), None);
    }

    #[rstest]
    #[case(u64::MAX)]
    #[case(u64::MAX / 1_000_000)]
    fn candle_deadline_rejects_overflow(#[case] close_time: u64) {
        let (mut candles, instruments, mut candle) = candle_stream();
        candle.close_time = close_time;
        let now = UnixNanos::from(CANDLE_DEADLINE_NS);

        assert!(candles.observe(candle, &instruments, now).is_none());
        assert_eq!(candles.deadline(), None);
    }

    #[rstest]
    #[tokio::test]
    async fn candle_handler_expires_after_queued_revisions_and_deduplicates_after_reconnect() {
        let mut handler = compact_handler();
        handler.clock = &CANDLE_EXPIRED_CLOCK;
        handler
            .candles
            .register(CANDLE_KEY.to_string(), candle_bar_type());
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        let mut revision: serde_json::Value = serde_json::from_str(CANDLE_FRAME).unwrap();
        revision["data"]["c"] = json!("60704.0");
        revision["data"]["v"] = json!("11.456");
        raw_tx
            .send((0, Message::Text(CANDLE_FRAME.into())))
            .unwrap();
        raw_tx
            .send((0, Message::Text(revision.to_string().into())))
            .unwrap();

        let message = tokio::time::timeout(Duration::from_secs(1), handler.next())
            .await
            .unwrap();

        let Some(NautilusWsMessage::Candle(bar)) = message else {
            panic!("expected latest candle without a next-interval frame");
        };

        assert_eq!(
            bar,
            expected_candle("60704.0", "11.456", CANDLE_EXPIRED_CLOCK.get_time_ns())
        );

        for frame in [RECONNECTED, CANDLE_FRAME, RECONNECTED] {
            raw_tx.send((0, Message::Text(frame.into()))).unwrap();
        }

        for _ in 0..2 {
            let message = tokio::time::timeout(Duration::from_secs(1), handler.next())
                .await
                .unwrap();
            assert!(matches!(message, Some(NautilusWsMessage::Reconnected)));
        }

        assert_eq!(handler.candles.deadline(), None);
    }

    #[rstest]
    #[tokio::test]
    async fn candle_handler_expires_before_processing_frames_beyond_the_snapshot() {
        let mut handler = compact_handler();
        handler.clock = &CANDLE_EXPIRED_CLOCK;
        let (candles, _, first) = candle_stream();
        handler.candles = candles;
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        let deadline = UnixNanos::from(CANDLE_DEADLINE_NS);
        assert!(
            handler
                .candles
                .observe(first, &handler.instruments, deadline)
                .is_none()
        );

        let mut revision: serde_json::Value = serde_json::from_str(CANDLE_FRAME).unwrap();
        revision["data"]["c"] = json!("60704.0");
        raw_tx
            .send((0, Message::Text(revision.to_string().into())))
            .unwrap();
        handler.candle_expiry = Some(CandleExpiry {
            through: deadline,
            frames_remaining: handler.raw_rx.len(),
        });

        revision["data"]["c"] = json!("60706.0");
        raw_tx
            .send((0, Message::Text(revision.to_string().into())))
            .unwrap();

        let message = tokio::time::timeout(Duration::from_secs(1), handler.next())
            .await
            .unwrap();

        let Some(NautilusWsMessage::Candle(bar)) = message else {
            panic!("expected a candle after the frames pending at the deadline");
        };

        assert_eq!(
            bar,
            expected_candle("60704.0", "23.642", CANDLE_EXPIRED_CLOCK.get_time_ns())
        );
        assert_eq!(handler.raw_rx.len(), 1);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn candle_handler_wakes_at_a_future_deadline_with_no_further_frames() {
        static CLOCK: LazyLock<AtomicTime> = LazyLock::new(|| {
            AtomicTime::new(false, UnixNanos::from(CANDLE_DEADLINE_NS - 2_000_000_000))
        });

        let mut handler = compact_handler();
        handler.clock = &CLOCK;
        handler
            .candles
            .register(CANDLE_KEY.to_string(), candle_bar_type());
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        raw_tx
            .send((0, Message::Text(CANDLE_FRAME.into())))
            .unwrap();

        let wake_at = tokio::time::Instant::now() + Duration::from_secs(2);

        let message = {
            let next = handler.next();
            tokio::pin!(next);
            assert!(futures_util::poll!(next.as_mut()).is_pending());

            CLOCK.set_time(UnixNanos::from(CANDLE_DEADLINE_NS - 1_000_000));
            tokio::time::advance(Duration::from_millis(1_999)).await;
            assert!(futures_util::poll!(next.as_mut()).is_pending());

            CLOCK.set_time(UnixNanos::from(CANDLE_DEADLINE_NS));
            tokio::time::advance(Duration::from_millis(1)).await;
            tokio::time::timeout(Duration::from_secs(1), next)
                .await
                .unwrap()
        };

        let timer_tick = Duration::from_millis(1);
        assert!((wake_at..=wake_at + timer_tick).contains(&tokio::time::Instant::now()));

        let Some(NautilusWsMessage::Candle(bar)) = message else {
            panic!("expected the timer to publish a candle from the idle feed");
        };

        assert_eq!(
            bar,
            expected_candle("60702.0", "23.642", UnixNanos::from(CANDLE_DEADLINE_NS))
        );

        let next = handler.next();
        tokio::pin!(next);
        assert!(futures_util::poll!(next.as_mut()).is_pending());
    }

    fn candle_stream() -> (CandleStreams, AHashMap<Ustr, InstrumentAny>, CandleData) {
        let HyperliquidWsMessage::Candle { data } = serde_json::from_str(CANDLE_FRAME).unwrap()
        else {
            panic!("expected candle fixture");
        };

        let mut candles = CandleStreams::default();
        candles.register(CANDLE_KEY.to_string(), candle_bar_type());
        let instruments = AHashMap::from([(Ustr::from("BTC"), btc_perp())]);
        (candles, instruments, data)
    }

    fn candle_bar_type() -> BarType {
        BarType::from("BTC-PERP.HYPERLIQUID-1-MINUTE-LAST-EXTERNAL")
    }

    fn expected_candle(close: &str, volume: &str, ts_init: UnixNanos) -> Bar {
        Bar::new(
            candle_bar_type(),
            Price::from("60705.0"),
            Price::from("60728.0"),
            Price::from("60663.0"),
            Price::from(close),
            Quantity::from(volume),
            UnixNanos::from(1_795_656_840_000_000_000),
            ts_init,
        )
    }

    #[rstest]
    #[tokio::test]
    async fn compact_replacement_waits_for_current_ack_and_new_baseline() {
        use super::super::messages::{WsCompactBookData, WsCompactBookUpdate};

        let mut handler = compact_handler();
        let sub = SubscriptionRequest::L2 {
            coin: "BTC".into(),
            n_sig_figs: Some(5),
            mantissa: Some(2),
        };
        let subscribe = HyperliquidWsRequest::Subscribe {
            subscription: sub.clone(),
        };
        let unsubscribe = HyperliquidWsRequest::Unsubscribe {
            subscription: sub.clone(),
        };
        handler.subscriptions.mark_subscribe("l2:BTC");
        handler.prepare_compact_request(&subscribe);
        handler.prepare_compact_request(&unsubscribe);
        handler.prepare_compact_request(&subscribe);

        // The first subscribe ACK belongs to the stream replaced before confirmation
        handler.confirm_compact_request(&sub, "subscribe");
        assert!(
            handler
                .handle_compact_book(
                    WsCompactBookData::Snapshot(one_level_book()),
                    UnixNanos::default()
                )
                .is_none()
        );
        handler.confirm_compact_request(&sub, "unsubscribe");
        handler.confirm_compact_request(&sub, "subscribe");
        let update: WsCompactBookUpdate = serde_json::from_value(json!({
            "c":"BTC","t":1_700_000_000_000_u64,"r":[[],[]],
            "l":[[{"p":"100","s":"2"}],[]],
        }))
        .unwrap();
        assert!(
            handler
                .handle_compact_book(
                    WsCompactBookData::Update(update.clone()),
                    UnixNanos::default()
                )
                .is_none()
        );
        let snapshot = handler.handle_compact_book(
            WsCompactBookData::Snapshot(one_level_book()),
            UnixNanos::default(),
        );
        assert!(
            matches!(&snapshot, Some(NautilusWsMessage::CompactBook { is_snapshot: true, deltas, .. }) if deltas.deltas.len() == 3)
        );
        let updated =
            handler.handle_compact_book(WsCompactBookData::Update(update), UnixNanos::default());
        assert!(
            matches!(&updated, Some(NautilusWsMessage::CompactBook { is_snapshot: false, deltas, .. }) if deltas.deltas[1].order.size == Quantity::from("2"))
        );

        handler.prepare_compact_request(&unsubscribe);
        assert!(
            handler
                .handle_compact_book(
                    WsCompactBookData::Snapshot(one_level_book()),
                    UnixNanos::default()
                )
                .is_none()
        );
        handler.confirm_compact_request(&sub, "unsubscribe");
        assert!(!handler.compact_books.contains_key(&Ustr::from("BTC")));
    }

    #[rstest]
    #[case::acked(true)]
    #[case::missing_ack(false)]
    #[tokio::test]
    async fn compact_already_unsubscribed_recovery(#[case] acked: bool) {
        let mut handler = compact_handler();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;

        let btc = SubscriptionRequest::L2 {
            coin: "BTC".into(),
            n_sig_figs: None,
            mantissa: None,
        };

        let legacy_book = SubscriptionRequest::L2Book {
            coin: "BTC".into(),
            n_sig_figs: None,
            mantissa: None,
        };

        let sub = HyperliquidWsRequest::Subscribe {
            subscription: btc.clone(),
        };

        let unsub = HyperliquidWsRequest::Unsubscribe {
            subscription: btc.clone(),
        };

        let eth = Ustr::from("ETH");
        let cid = handler.client_id;
        let subs = handler.subscriptions.clone();
        let limits = Arc::clone(&handler.rate_limits);
        let reserve = |s: &_| limits.reserve_subscription(cid, s).unwrap();

        handler.compact_books.entry(eth).or_default();
        assert!(reserve(&btc) && reserve(&legacy_book));
        subs.mark_subscribe("l2:BTC");
        subs.mark_unsubscribe("l2Book:BTC");

        // Initial subscribe, then write_book(replace=true) when the server rejects the unsubscribe
        handler.prepare_compact_request(&sub);
        if acked {
            handler.confirm_compact_request(&btc, "subscribe");
            subs.confirm_subscribe("l2:BTC");
        }

        subs.mark_failure("l2:BTC");
        handler.prepare_compact_request(&unsub);
        handler.prepare_compact_request(&sub);

        for frame in [
            r#"{"channel":"error","data":"Invalid subscription: {\"type\":\"trades\",\"coin\":\"BTC\"}"}"#,
            r#"{"channel":"error","data":"Already unsubscribed: {\"type\":\"l2Book\",\"coin\":\"BTC\"}"}"#,
            COMPACT_UNSUBSCRIBED_FRAME,
            COMPACT_SUBSCRIBE_ACK,
            r#"{"channel":"l2","data":{"s":{"coin":"BTC","time":100,"levels":[[{"px":"100","sz":"1","n":1}],[]]}}}"#,
        ] {
            raw_tx.send((0, Message::Text(frame.into()))).unwrap();
        }

        // Drop the sender when !acked so handler.next() drains and returns None
        let raw_tx = acked.then_some(raw_tx);

        let next = tokio::time::timeout(Duration::from_secs(1), handler.next())
            .await
            .unwrap();

        if acked {
            assert!(matches!(
                next,
                Some(NautilusWsMessage::CompactBook {
                    is_snapshot: true,
                    ..
                })
            ));
            assert!(handler.compact_books.contains_key(&eth));
        } else {
            assert!(next.is_none());
            assert!(handler.compact_books.is_empty());
        }

        assert!(subs.is_subscribed(&Ustr::from("l2"), &Ustr::from("BTC")));
        assert_eq!(subs.pending_unsubscribe_topics(), ["l2Book:BTC"]);
        assert!(!reserve(&legacy_book));
        assert!(!reserve(&btc));

        let Some(raw_tx) = raw_tx else {
            return;
        };

        // Plain compact unsubscribe receiving Already unsubscribed cleans up state and slot
        subs.mark_unsubscribe("l2:BTC");
        handler.prepare_compact_request(&unsub);
        raw_tx
            .send((0, Message::Text(COMPACT_UNSUBSCRIBED_FRAME.into())))
            .unwrap();
        drop(raw_tx);

        assert!(handler.next().await.is_none());
        assert!(!handler.compact_books.contains_key(&Ustr::from("BTC")));
        assert!(handler.compact_books.contains_key(&eth));
        assert_eq!(subs.pending_unsubscribe_topics(), ["l2Book:BTC"]);
        assert!(reserve(&btc));
    }

    #[rstest]
    #[case::ack(COMPACT_UNSUBSCRIBE_ACK, true, false)]
    #[case::already_unsubscribed(COMPACT_UNSUBSCRIBED_FRAME, true, false)]
    #[case::missing_subscribe_ack(COMPACT_UNSUBSCRIBE_ACK, false, true)]
    #[case::missing_recovery_ack(COMPACT_SUBSCRIBE_ACK, true, true)]
    #[tokio::test]
    async fn compact_unsubscribe_keeps_reservation_until_final_reply(
        #[case] reply: &str,
        #[case] acked: bool,
        #[case] reconnects: bool,
    ) {
        let mut handler = compact_handler();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        let send = |frame: &str| raw_tx.send((0, Message::Text(frame.into()))).unwrap();

        let subscription = SubscriptionRequest::L2 {
            coin: "BTC".into(),
            n_sig_figs: None,
            mantissa: None,
        };

        let subscribe = HyperliquidWsRequest::Subscribe {
            subscription: subscription.clone(),
        };

        let unsubscribe = HyperliquidWsRequest::Unsubscribe {
            subscription: subscription.clone(),
        };

        let subscriptions = handler.subscriptions.clone();
        let rate_limits = Arc::clone(&handler.rate_limits);
        let client_id = handler.client_id;
        let reserve = || rate_limits.reserve_subscription(client_id, &subscription);
        let key = "l2:BTC";

        assert_eq!(reserve(), Ok(true));
        handler.sent.insert(key.to_string(), subscription.clone());
        subscriptions.mark_subscribe(key);
        handler.prepare_compact_request(&subscribe);
        if acked {
            handler.confirm_compact_request(&subscription, "subscribe");
            subscriptions.confirm_subscribe(key);
        }

        subscriptions.mark_failure(key);
        handler.prepare_compact_request(&unsubscribe);
        handler.prepare_compact_request(&subscribe);
        subscriptions.mark_unsubscribe(key);
        handler.prepare_compact_request(&unsubscribe);

        send(reply);
        send(BBO_FRAME);
        let next = tokio::time::timeout(Duration::from_secs(1), handler.next())
            .await
            .unwrap();
        assert!(matches!(next, Some(NautilusWsMessage::Quote(_))));
        assert_eq!(handler.compact_books.is_empty(), reconnects);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), vec![key]);
        assert_eq!(reserve(), Ok(false));

        if !reconnects {
            send(COMPACT_SUBSCRIBE_ACK);
        }

        send(COMPACT_UNSUBSCRIBE_ACK);
        drop(raw_tx);
        let next = tokio::time::timeout(Duration::from_secs(1), handler.next())
            .await
            .unwrap();
        assert!(next.is_none());
        assert_eq!(
            subscriptions.pending_unsubscribe_topics().is_empty(),
            !reconnects
        );
        assert!(handler.compact_books.is_empty());
        assert_eq!(handler.sent.contains_key(key), reconnects);
        assert_eq!(reserve(), Ok(!reconnects));
    }

    #[rstest]
    #[case::old_epoch(0, 0, false, COMPACT_UNSUBSCRIBE_ACK)]
    #[case::failed_write(1, 1, true, COMPACT_UNSUBSCRIBED_FRAME)]
    #[case::late_ack(1, 0, false, COMPACT_SUBSCRIBE_ACK)]
    #[case::late_error(1, 0, false, COMPACT_UNSUBSCRIBED_FRAME)]
    #[tokio::test]
    async fn compact_reply_from_retiring_socket_keeps_reservation(
        #[case] observed_epoch: u64,
        #[case] frame_epoch: u64,
        #[case] socket_dropped: bool,
        #[case] reply: &str,
    ) {
        let (client, _socket) = connected_ws_client(1).await;
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = compact_handler();
        handler.raw_rx = raw_rx;
        handler.client = Some(client);
        handler.observed_epoch = observed_epoch;
        handler.observed_socket_dropped = socket_dropped;

        let subscription = SubscriptionRequest::L2 {
            coin: "BTC".into(),
            n_sig_figs: None,
            mantissa: None,
        };

        let request = if socket_dropped {
            HyperliquidWsRequest::Unsubscribe {
                subscription: subscription.clone(),
            }
        } else {
            HyperliquidWsRequest::Subscribe {
                subscription: subscription.clone(),
            }
        };

        let rate_limits = Arc::clone(&handler.rate_limits);
        let client_id = handler.client_id;
        let reserve = || rate_limits.reserve_subscription(client_id, &subscription);

        assert_eq!(reserve(), Ok(true));
        handler.prepare_compact_request(&request);
        handler.subscriptions.mark_unsubscribe("l2:BTC");
        raw_tx
            .send((frame_epoch, Message::Text(reply.into())))
            .unwrap();
        raw_tx
            .send((observed_epoch, Message::Text(BBO_FRAME.into())))
            .unwrap();

        let next = tokio::time::timeout(Duration::from_secs(1), handler.next())
            .await
            .unwrap();
        assert!(matches!(next, Some(NautilusWsMessage::Quote(_))));
        assert_eq!(
            handler.subscriptions.pending_unsubscribe_topics(),
            ["l2:BTC"]
        );
        assert_eq!(reserve(), Ok(false));
        assert!(handler.client.as_ref().unwrap().is_active());
        assert_eq!(handler.compact_books[&Ustr::from("BTC")].pending.len(), 1);
    }

    #[rstest]
    #[case::failed_unsubscribe_retry(false, true)]
    #[case::unacknowledged_unsubscribe_retry(false, false)]
    #[case::fresh_subscribe(true, true)]
    #[tokio::test]
    async fn compact_book_options_during_pending_unsubscribe(
        #[case] fresh: bool,
        #[case] fail_write: bool,
    ) {
        let (client, mut socket) = connected_ws_client(0).await;
        let mut handler = compact_handler();
        handler.client = Some(client);

        let original = SubscriptionRequest::L2 {
            coin: "BTC".into(),
            n_sig_figs: Some(5),
            mantissa: Some(2),
        };

        let retry = SubscriptionRequest::L2 {
            coin: "BTC".into(),
            n_sig_figs: None,
            mantissa: None,
        };

        handler.subscribe(vec![original.clone()]).await;
        let client = fail_write.then(|| handler.client.take().unwrap());
        handler.unsubscribe(vec![original]).await;
        if let Some(client) = client {
            handler.client = Some(client);
        }

        let mut expected =
            vec![r#"{"method":"subscribe","subscription":{"type":"l2","c":"BTC","s":5,"m":2}}"#];
        let unsubscribe_precise =
            r#"{"method":"unsubscribe","subscription":{"type":"l2","c":"BTC","s":5,"m":2}}"#;

        if !fail_write {
            expected.push(unsubscribe_precise);
        }

        if fresh {
            handler.write_book(&retry, false).await.unwrap();
            expected.push(r#"{"method":"subscribe","subscription":{"type":"l2","c":"BTC"}}"#);
        } else {
            handler.unsubscribe(vec![retry]).await;
            expected.push(unsubscribe_precise);
        }

        let frames: Vec<_> = tokio::time::timeout(Duration::from_secs(1), async {
            socket
                .by_ref()
                .take(expected.len())
                .map(|frame| frame.unwrap().into_text().unwrap().to_string())
                .collect()
                .await
        })
        .await
        .unwrap();

        assert_eq!(frames, expected);
    }

    #[rstest]
    #[tokio::test]
    async fn noncompact_failed_unsubscribe_discards_last_sent_options() {
        let mut handler = compact_handler();

        let subscription = SubscriptionRequest::L2Book {
            coin: "BTC".into(),
            n_sig_figs: Some(5),
            mantissa: Some(2),
        };

        let key = subscription_to_key(&subscription);
        handler.sent.insert(key.clone(), subscription.clone());

        handler.unsubscribe(vec![subscription.clone()]).await;
        assert_eq!(
            handler.subscriptions.pending_unsubscribe_topics(),
            [key.as_str()]
        );

        handler.confirm_unsubscribe(&subscription);
        assert!(
            handler
                .subscriptions
                .pending_unsubscribe_topics()
                .is_empty()
        );
        assert!(!handler.sent.contains_key(&key));
    }

    #[rstest]
    #[case(r#"Already subscribed: {"type":"l2","c":"BTC"}"#, true, true)]
    #[case(r#"Already subscribed: {"type":"l2","c":"BTC"}"#, false, false)]
    #[case(r#"Already unsubscribed: {"type":"l2","c":"BTC"}"#, true, true)]
    #[case(r#"Already unsubscribed: {"type":"l2","c":"BTC"}"#, false, false)]
    #[case(r#"Invalid subscription: {"type":"l2","c":"SOL"}"#, true, false)]
    #[case(r#"Error: {"type":"trades","coin":"BTC"}: bad"#, true, false)]
    #[case("Too many subscriptions", true, true)]
    #[case("Too many subscriptions", false, false)]
    #[tokio::test]
    async fn compact_error_invalidation_scope(
        #[case] error: &str,
        #[case] pending: bool,
        #[case] expected: bool,
    ) {
        let mut handler = compact_handler();
        let stream = handler.compact_books.entry("BTC".into()).or_default();
        if pending {
            stream.pending.push_back((true, 1));
        }

        handler.handle_ws_error(error);
        assert_eq!(handler.compact_books.is_empty(), expected);
    }

    #[rstest]
    #[case::replacement(false)]
    #[case::reconnect(true)]
    #[tokio::test]
    async fn compact_replacement_retires_already_queued_snapshot(#[case] reconnect: bool) {
        use nautilus_common::live::dst::time::Instant;

        use super::super::messages::WsCompactBookData;
        use crate::book::sync::BookSyncTracker;

        let mut handler = compact_handler();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        handler.out_tx = tx;
        let sub = SubscriptionRequest::L2 {
            coin: "BTC".into(),
            n_sig_figs: None,
            mantissa: None,
        };
        let subscribe = HyperliquidWsRequest::Subscribe {
            subscription: sub.clone(),
        };
        handler.subscriptions.mark_subscribe("l2:BTC");
        handler.prepare_compact_request(&subscribe);
        handler.confirm_compact_request(&sub, "subscribe");
        let old = handler
            .handle_compact_book(
                WsCompactBookData::Snapshot(one_level_book()),
                UnixNanos::default(),
            )
            .unwrap();
        handler.send(old).unwrap();
        let invalid = serde_json::from_value(json!({
            "c":"BTC","t":1_700_000_000_001_u64,"r":[[9],[]],"l":[[],[]],
        }))
        .unwrap();
        let error = handler
            .handle_compact_book(WsCompactBookData::Update(invalid), UnixNanos::default())
            .unwrap();
        handler.send(error).unwrap();

        // A delta subscription replaces an existing depth stream before the old output is read
        let tracker = BookSyncTracker::default();
        let id = btc_perp().id();
        let stream_use = crate::websocket::book::BookStreamUse::Deltas;
        let registration = crate::websocket::book::BookStreamRegistry::default().register(
            "BTC".into(),
            stream_use,
            BookStreamOptions::default(),
        );
        let (cancel, gate) = tracker
            .register_compact(
                id,
                stream_use,
                registration,
                CancellationToken::new(),
                Instant::now(),
                |cancel, gate| Ok((cancel, gate)),
            )
            .unwrap()
            .unwrap();

        if reconnect {
            handler.compact_books.clear();
        } else {
            handler.prepare_compact_request(&HyperliquidWsRequest::Unsubscribe {
                subscription: sub.clone(),
            });
        }

        handler.prepare_compact_request(&subscribe);
        gate.open();
        let NautilusWsMessage::CompactBook { output_gate, .. } = rx.recv().await.unwrap().0 else {
            panic!("expected compact book");
        };
        assert!(output_gate.lock().is_closed());
        let NautilusWsMessage::BookInvalid {
            output_gate: Some(error_gate),
            ..
        } = rx.recv().await.unwrap().0
        else {
            panic!("expected compact conversion error");
        };
        assert!(error_gate.lock().is_closed());
        assert!(!cancel.is_cancelled());

        if !reconnect {
            handler.confirm_compact_request(&sub, "unsubscribe");
        }

        handler.confirm_compact_request(&sub, "subscribe");
        let fresh = handler
            .handle_compact_book(
                WsCompactBookData::Snapshot(one_level_book()),
                UnixNanos::default(),
            )
            .unwrap();
        let NautilusWsMessage::CompactBook {
            is_snapshot,
            output_gate,
            ..
        } = fresh
        else {
            panic!("expected replacement snapshot");
        };
        assert!(!output_gate.lock().is_closed());
        let mut published = false;
        tracker.record_compact(id, is_snapshot, Instant::now(), |deltas, _| {
            published = deltas;
        });
        assert!(published);
        assert!(cancel.is_cancelled());
    }

    fn btc_active_spot_asset_ctx() -> WsActiveAssetCtxData {
        WsActiveAssetCtxData::Spot {
            coin: Ustr::from("BTC"),
            ctx: SpotAssetCtx {
                shared: SharedAssetCtx {
                    day_ntl_vlm: dec!(1000000.0),
                    prev_day_px: dec!(49000.0),
                    mark_px: dec!(50000.0),
                    mid_px: Some(dec!(50001.0)),
                    impact_pxs: None,
                    day_base_vlm: Some(dec!(100.0)),
                },
                circulating_supply: dec!(19000000.0),
            },
        }
    }

    fn btc_active_asset_ctx(open_interest: Decimal) -> WsActiveAssetCtxData {
        WsActiveAssetCtxData::Perp {
            coin: Ustr::from("BTC"),
            ctx: PerpsAssetCtx {
                shared: SharedAssetCtx {
                    day_ntl_vlm: dec!(1000000.0),
                    prev_day_px: dec!(49000.0),
                    mark_px: dec!(50000.0),
                    mid_px: Some(dec!(50001.0)),
                    impact_pxs: Some(vec![dec!(50000.0), dec!(50002.0)]),
                    day_base_vlm: Some(dec!(100.0)),
                },
                funding: dec!(0.0001),
                open_interest,
                oracle_px: dec!(50005.0),
                premium: Some(dec!(-0.0001)),
            },
        }
    }

    fn sample_all_dexs_asset_ctxs() -> WsAllDexsAssetCtxsData {
        let raw = include_str!("../../test_data/ws_all_dexs_asset_ctxs.json");
        let msg: super::super::messages::HyperliquidWsMessage =
            serde_json::from_str(raw).expect("expected valid allDexsAssetCtxs fixture");

        let super::super::messages::HyperliquidWsMessage::AllDexsAssetCtxs { data } = msg else {
            panic!("expected allDexsAssetCtxs fixture message");
        };

        let default_entry = data
            .ctxs
            .iter()
            .find(|(dex, _)| dex.is_empty())
            .and_then(|(dex, ctxs)| ctxs.first().cloned().map(|ctx| (dex.clone(), vec![ctx])))
            .expect("expected default dex sample");
        let xyz_entry = data
            .ctxs
            .iter()
            .find(|(dex, _)| dex == "xyz")
            .and_then(|(dex, ctxs)| ctxs.first().cloned().map(|ctx| (dex.clone(), vec![ctx])))
            .expect("expected xyz dex sample");

        WsAllDexsAssetCtxsData {
            ctxs: vec![default_entry, xyz_entry],
        }
    }

    #[tokio::test]
    async fn post_send_failure_cancels_router_waiter() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let post_router = PostRouter::new();
        let cloid_cache: CloidCache = Arc::new(Mutex::new(FifoCacheMap::new()));

        let mut handler = FeedHandler::new(
            signal,
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            SubscriptionState::new(':'),
            cloid_cache,
            Arc::clone(&post_router),
            Arc::new(WebSocketRateLimits::new()),
            1,
            Arc::new(dashmap::DashMap::new()),
        );

        let id = 99;
        let cancellation_token = CancellationToken::new();
        let rx = post_router
            .register_with_cancellation(id, &cancellation_token)
            .await
            .unwrap();

        let task = tokio::spawn(async move { handler.next().await });

        cmd_tx
            .send(HandlerCommand::Post {
                id,
                request: PostRequest::Info {
                    payload: json!({"type": "userRateLimit", "user": "0x123"}),
                },
                deadline: tokio::time::Instant::now() + Duration::from_secs(1),
                cancellation_token,
            })
            .unwrap();
        drop(cmd_tx);
        drop(raw_tx);

        let closed = tokio::time::timeout(Duration::from_millis(100), rx)
            .await
            .expect("post waiter should close without waiting for post timeout");
        assert!(closed.is_err(), "post router cancel must close the waiter");
        let _rx = post_router
            .register(id)
            .await
            .expect("post id should be reusable after cancellation");
        assert!(task.await.unwrap().is_none());
    }

    #[rstest]
    #[tokio::test]
    async fn write_book_opens_gate_only_after_completed_write() {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();

        let cloid_cache: CloidCache = Arc::new(Mutex::new(FifoCacheMap::new()));

        let mut handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            SubscriptionState::new(':'),
            cloid_cache,
            PostRouter::new(),
            Arc::new(WebSocketRateLimits::new()),
            1,
            Arc::new(dashmap::DashMap::new()),
        );

        let subscription = || SubscriptionRequest::L2Book {
            coin: Ustr::from("BTC"),
            n_sig_figs: None,
            mantissa: None,
        };

        let failed_gate = SnapshotGate::default();
        failed_gate.lock().close();
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
        let cancelled_gate = SnapshotGate::default();
        cancelled_gate.lock().close();
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();

        // No client is set, so the write fails before any send
        cmd_tx
            .send(HandlerCommand::WriteBook {
                subscription: subscription(),
                replace: false,
                cancel: CancellationToken::new(),
                gate: failed_gate.clone(),
                completion: failed_tx,
            })
            .unwrap();

        cmd_tx
            .send(HandlerCommand::WriteBook {
                subscription: subscription(),
                replace: true,
                cancel: cancelled,
                gate: cancelled_gate.clone(),
                completion: cancelled_tx,
            })
            .unwrap();

        drop(cmd_tx);
        drop(raw_tx);

        let next = handler.next().await;
        let failed = failed_rx.await.unwrap();
        let attempted = cancelled_rx.await.unwrap();

        assert!(next.is_none());
        assert!(matches!(
            failed,
            Err(HyperliquidWsError::ClientError(message))
                if message == "No WebSocket client available"
        ));
        assert!(failed_gate.lock().is_closed());
        assert!(
            matches!(
                attempted,
                Err(HyperliquidWsError::ClientError(message))
                    if message == "No WebSocket client available"
            ),
            "a cancelled write still runs",
        );
        assert!(cancelled_gate.lock().is_closed());
    }

    const BBO_FRAME: &str = r#"{"channel":"bbo","data":{"coin":"BTC","time":1700000000000,"bbo":[{"px":"98450.5","sz":"1.0","n":1},{"px":"98451.0","sz":"1.0","n":1}]}}"#;

    async fn connected_ws_client(
        reconnects: u64,
    ) -> (
        super::WebSocketClient,
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let accept = async || {
            let (socket, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(socket).await.unwrap()
        };

        let connect = super::WebSocketClient::epoch_builder()
            .config(WebSocketConfig::builder().url(url).build().unwrap())
            .epoch_handler(channel_epoch_message_handler().0)
            .connect();
        let (client, mut socket) = tokio::join!(connect, accept());
        let client = client.unwrap();

        for epoch in 1..=reconnects {
            assert!(client.request_reconnect());
            socket = accept().await;
            let replaced = || async { client.is_active() && client.connection_epoch() == epoch };
            nautilus_common::testing::wait_until_async(replaced, Duration::from_secs(5)).await;
        }

        (client, socket)
    }

    #[tokio::test]
    async fn book_write_before_reconnect_notice_is_left_to_replay() {
        let (client, _socket) = connected_ws_client(1).await;

        // The new socket is live, but the handler has not seen its reconnect notice
        let mut handler = compact_handler();
        handler.client = Some(client);

        let book = SubscriptionRequest::L2Book {
            coin: Ustr::from("BTC"),
            n_sig_figs: None,
            mantissa: None,
        };

        let result = handler.write_book(&book, true).await;
        assert!(result.as_ref().is_err_and(super::is_socket_drop_error));
    }

    #[rstest]
    #[case::l2_book(SubscriptionRequest::L2Book {
        coin: Ustr::from("BTC"),
        n_sig_figs: None,
        mantissa: None,
    })]
    #[case::l2(SubscriptionRequest::L2 {
        coin: Ustr::from("BTC"),
        n_sig_figs: None,
        mantissa: None,
    })]
    #[tokio::test]
    async fn queued_commands_for_skipped_topics_send_no_frame(#[case] book: SubscriptionRequest) {
        let (client, mut socket) = connected_ws_client(0).await;
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = compact_handler();
        handler.client = Some(client);
        handler.cmd_rx = cmd_rx;

        let quote = SubscriptionRequest::Bbo {
            coin: Ustr::from("BTC"),
        };

        let live = SubscriptionRequest::Bbo {
            coin: Ustr::from("ETH"),
        };

        let (completion, completed) = tokio::sync::oneshot::channel();

        for subscription in [&book, &quote] {
            let topic = subscription_to_key(subscription);
            handler.skip_expired(&topic);
        }

        for command in [
            HandlerCommand::Resubscribe {
                subscription: quote.clone(),
            },
            HandlerCommand::WriteBook {
                subscription: book.clone(),
                replace: true,
                cancel: CancellationToken::new(),
                gate: SnapshotGate::default(),
                completion,
            },
            HandlerCommand::Unsubscribe {
                subscriptions: vec![book, quote],
            },
            HandlerCommand::Subscribe {
                subscriptions: vec![live],
            },
        ] {
            cmd_tx.send(command).unwrap();
        }

        drop(cmd_tx);

        let next = handler.next().await;
        let write = completed.await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let first: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();

        assert!(next.is_none());
        assert!(matches!(
            write,
            Err(HyperliquidWsError::ClientError(message))
                if message.starts_with("Skipped expired HIP-4 outcome")
        ));
        assert_eq!(
            first,
            json!({"method": "subscribe", "subscription": {"type": "bbo", "coin": "ETH"}})
        );
    }

    #[tokio::test]
    async fn ordinary_subscribe_waits_for_late_quota() {
        let (client, mut socket) = connected_ws_client(0).await;
        let mut handler = compact_handler();
        handler.client = Some(client);

        tokio::time::pause();
        let limits = &handler.rate_limits;
        let key = limits.message_key();
        let quota = Quota::with_period(Duration::from_secs(60)).unwrap();
        limits.messages.add_quota_for_key(key, quota);
        assert!(limits.messages.check_key(&key).is_ok());

        let subscription = SubscriptionRequest::Trades {
            coin: Ustr::from("BTC"),
        };

        handler.subscribe(vec![subscription]).await;

        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        assert_eq!(
            frame.as_str(),
            r#"{"method":"subscribe","subscription":{"type":"trades","coin":"BTC"}}"#
        );
    }

    #[tokio::test]
    async fn replay_quota_timeout_reconnects_with_topic_pending() {
        let (client, _socket) = connected_ws_client(0).await;
        let mut handler = compact_handler();
        handler.client = Some(client);

        tokio::time::pause();
        let limits = &handler.rate_limits;
        let key = limits.message_key();
        let quota = Quota::with_period(Duration::from_secs(180)).unwrap();
        limits.messages.add_quota_for_key(key, quota);
        assert!(limits.messages.check_key(&key).is_ok());

        let subscription = SubscriptionRequest::Trades {
            coin: Ustr::from("BTC"),
        };

        assert!(!handler.replay_subscription(subscription).await);
        assert!(handler.client.as_ref().unwrap().is_reconnecting());
        assert_eq!(
            handler.subscriptions.pending_subscribe_topics(),
            ["trades:BTC"]
        );
        assert!(handler.sent.is_empty());
    }

    #[tokio::test]
    async fn aborted_replay_preserves_frames_and_waits_to_complete_books() {
        let (client, _socket) = connected_ws_client(2).await;

        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = compact_handler();
        handler.client = Some(client);
        handler.raw_rx = raw_rx;
        handler.out_tx = out_tx;

        let (completion_tx, mut completion_rx) = tokio::sync::oneshot::channel();
        let gate = SnapshotGate::default();
        gate.lock().close();
        handler.lost_books.push_back((
            "l2Book:BTC".to_string(),
            CancellationToken::new(),
            gate.clone(),
            completion_tx,
        ));
        let (missing_tx, mut missing_rx) = tokio::sync::oneshot::channel();
        let missing_gate = SnapshotGate::default();
        missing_gate.lock().close();
        let missing_key = "l2Book:ETH".to_string();
        handler.lost_books.push_back((
            missing_key.clone(),
            CancellationToken::new(),
            missing_gate.clone(),
            missing_tx,
        ));

        raw_tx.send((1, Message::Text(RECONNECTED.into()))).unwrap();
        raw_tx.send((1, Message::Text(BBO_FRAME.into()))).unwrap();
        raw_tx.send((2, Message::Text(RECONNECTED.into()))).unwrap();

        let notice = handler.next().await.unwrap();
        assert!(matches!(notice, NautilusWsMessage::Reconnected));
        handler.send(notice).unwrap();
        assert!(matches!(
            out_rx.try_recv(),
            Ok((NautilusWsMessage::Reconnected, Some(1)))
        ));

        // Epoch 1 is superseded. Its received frames remain valid, but its book writes cannot settle
        handler.complete_replay();
        assert!(matches!(
            handler.next().await,
            Some(NautilusWsMessage::Quote(_))
        ));
        assert!(gate.lock().is_closed());
        assert!(completion_rx.try_recv().is_err());
        assert!(missing_rx.try_recv().is_err());

        assert!(matches!(
            handler.next().await,
            Some(NautilusWsMessage::Reconnected)
        ));
        handler.observed_socket_dropped = true;
        assert!(!handler.is_observed_socket_live());
        handler.complete_replay();
        assert!(gate.lock().is_closed());
        handler.sent.insert(
            missing_key,
            SubscriptionRequest::L2Book {
                coin: Ustr::from("ETH"),
                n_sig_figs: None,
                mantissa: None,
            },
        );

        raw_tx.send((2, Message::Text(RECONNECTED.into()))).unwrap();
        raw_tx.send((2, Message::Text(BBO_FRAME.into()))).unwrap();
        assert!(matches!(
            handler.next().await,
            Some(NautilusWsMessage::Reconnected)
        ));
        assert!(handler.is_observed_socket_live());

        let book = SubscriptionRequest::L2Book {
            coin: Ustr::from("BTC"),
            n_sig_figs: None,
            mantissa: None,
        };

        handler.subscribe(vec![book]).await;
        handler.complete_replay();
        assert!(!gate.lock().is_closed());
        assert!(completion_rx.await.unwrap().is_ok());
        assert!(missing_gate.lock().is_closed());
        assert!(matches!(
            missing_rx.await.unwrap(),
            Err(HyperliquidWsError::Connection(message))
                if message == "Reconnect replay did not send book l2Book:ETH"
        ));

        handler.send(NautilusWsMessage::Reconnected).unwrap();
        assert!(matches!(
            out_rx.try_recv(),
            Ok((NautilusWsMessage::Reconnected, Some(2)))
        ));

        let live = handler.next().await.unwrap();
        assert!(matches!(live, NautilusWsMessage::Quote(_)));
        handler.send(live).unwrap();
        assert!(matches!(
            out_rx.try_recv(),
            Ok((NautilusWsMessage::Quote(_), None))
        ));
    }

    #[tokio::test]
    async fn reconnect_during_book_completion_leaves_later_write_pending() {
        let (client, _socket) = connected_ws_client(0).await;
        let mode = client.connection_mode_atomic();
        let mut handler = compact_handler();
        handler.client = Some(client);

        let [(first_gate, first), (second_gate, mut second)] = ["BTC", "ETH"].map(|coin| {
            let book = SubscriptionRequest::L2Book {
                coin: Ustr::from(coin),
                n_sig_figs: None,
                mantissa: None,
            };
            let key = subscription_to_key(&book);
            handler.sent.insert(key.clone(), book);
            let gate = SnapshotGate::default();
            gate.lock().close();
            let (completion, receiver) = tokio::sync::oneshot::channel();
            handler
                .lost_books
                .push_back((key, CancellationToken::new(), gate.clone(), completion));
            (gate, receiver)
        });
        let blocked_gate = second_gate.clone();
        let runtime = tokio::runtime::Handle::current();

        let (handler, first, reconnected) = tokio::task::spawn_blocking(move || {
            let blocked = blocked_gate.lock();

            let settle = std::thread::spawn(move || {
                handler.complete_replay();
                handler
            });
            let first = runtime
                .block_on(async { tokio::time::timeout(Duration::from_secs(5), first).await });
            let reconnected = ConnectionMode::request_reconnect(&mode);
            drop(blocked);
            (settle.join().unwrap(), first, reconnected)
        })
        .await
        .unwrap();

        assert!(first.unwrap().unwrap().is_ok());
        assert!(reconnected);
        assert!(!first_gate.lock().is_closed());
        assert!(second_gate.lock().is_closed());
        assert!(matches!(
            second.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(handler.lost_books.front().unwrap().0, "l2Book:ETH");
    }

    #[tokio::test]
    async fn unsent_compact_request_after_socket_drop_does_not_invalidate_replacement_socket() {
        let (client, _socket) = connected_ws_client(1).await;
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = compact_handler();
        handler.client = Some(client);
        handler.raw_rx = raw_rx;

        let compact_book = SubscriptionRequest::L2 {
            coin: Ustr::from("BTC"),
            n_sig_figs: None,
            mantissa: None,
        };

        // Both compact commands abort on the superseded epoch and must clear pending
        handler.subscribe(vec![compact_book.clone()]).await;
        handler.unsubscribe(vec![compact_book]).await;
        assert!(
            handler
                .compact_books
                .get(&Ustr::from("BTC"))
                .is_some_and(|stream| stream.pending.is_empty())
        );

        raw_tx
            .send((
                0,
                Message::Text(r#"{"channel":"error","data":"unrelated error"}"#.into()),
            ))
            .unwrap();
        raw_tx.send((0, Message::Text(BBO_FRAME.into()))).unwrap();
        raw_tx.send((1, Message::Text(RECONNECTED.into()))).unwrap();

        // The old-epoch error frame must not clear compact_books or reconnect epoch 1
        assert!(matches!(
            handler.next().await,
            Some(NautilusWsMessage::Quote(_))
        ));
        assert!(
            handler
                .compact_books
                .get(&Ustr::from("BTC"))
                .is_some_and(|stream| stream.pending.is_empty())
        );
        assert!(matches!(
            handler.next().await,
            Some(NautilusWsMessage::Reconnected)
        ));
        assert!(handler.is_observed_socket_live());
    }

    #[tokio::test]
    async fn book_replace_and_unsubscribe_match_last_sent_options() {
        let (client, socket) = connected_ws_client(0).await;
        let mut handler = compact_handler();
        handler.client = Some(client);

        let replayed = SubscriptionRequest::L2Book {
            coin: Ustr::from("BTC"),
            n_sig_figs: None,
            mantissa: None,
        };

        let original = SubscriptionRequest::L2Book {
            coin: Ustr::from("BTC"),
            n_sig_figs: Some(5),
            mantissa: Some(2),
        };

        handler.subscribe(vec![replayed]).await;
        handler.write_book(&original, true).await.unwrap();
        handler.unsubscribe(vec![original]).await;
        handler
            .subscribe(vec![SubscriptionRequest::Bbo {
                coin: Ustr::from("BTC"),
            }])
            .await;

        let frames: Vec<_> = socket
            .map(|frame| frame.unwrap().into_text().unwrap().to_string())
            .take_while(|frame| std::future::ready(!frame.contains("bbo")))
            .collect()
            .await;
        assert_eq!(
            frames,
            [
                r#"{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}"#,
                r#"{"method":"unsubscribe","subscription":{"type":"l2Book","coin":"BTC"}}"#,
                r#"{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}"#,
                r#"{"method":"unsubscribe","subscription":{"type":"l2Book","coin":"BTC"}}"#,
            ]
        );
    }

    fn retry_manager_with_backoff() -> RetryManager<PostSendError> {
        RetryManager::new(RetryConfig {
            max_retries: 1,
            initial_delay_ms: 1_000,
            max_delay_ms: 1_000,
            backoff_factor: 1.0,
            jitter_ms: 0,
            operation_timeout_ms: None,
            immediate_first: false,
            max_elapsed_ms: None,
        })
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn expired_post_deadline_prevents_first_send() {
        let cancellation_token = CancellationToken::new();
        let sends = Arc::new(AtomicUsize::new(0));
        let send_count = Arc::clone(&sends);

        let error = send_post_before_deadline(
            tokio::time::Instant::now(),
            &cancellation_token,
            move || {
                let send_count = Arc::clone(&send_count);
                async move {
                    send_count.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(error, PostSendError::Deadline));
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn post_deadline_while_waiting_for_message_quota_prevents_send() {
        let manager = retry_manager_with_backoff();
        let cancellation_token = CancellationToken::new();
        let limits = Arc::new(WebSocketRateLimits::new());
        let rate_key = limits.message_key();
        for _ in 0..HYPERLIQUID_WS_MESSAGES_PER_MINUTE {
            assert!(limits.messages.check_key(&rate_key).is_ok());
        }
        let sends = Arc::new(AtomicUsize::new(0));
        let send_count = Arc::clone(&sends);
        let send_limits = Arc::clone(&limits);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(10);

        let error = send_post_with_retry(&manager, deadline, &cancellation_token, move || {
            let send_count = Arc::clone(&send_count);
            let send_limits = Arc::clone(&send_limits);
            async move {
                send_limits.acquire_message().await;
                send_count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap_err();

        assert!(matches!(error, PostSendError::Deadline));
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn post_deadline_during_backoff_prevents_retry() {
        let manager = retry_manager_with_backoff();
        let cancellation_token = CancellationToken::new();
        let sends = Arc::new(AtomicUsize::new(0));
        let send_count = Arc::clone(&sends);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);

        let error = send_post_with_retry(&manager, deadline, &cancellation_token, move || {
            let send_count = Arc::clone(&send_count);
            async move {
                send_count.fetch_add(1, Ordering::SeqCst);
                Err(PostSendError::Transport(SendError::Timeout))
            }
        })
        .await
        .unwrap_err();

        assert!(matches!(error, PostSendError::Deadline));
        assert_eq!(sends.load(Ordering::SeqCst), 1);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn post_deadline_after_send_starts_preserves_unknown_outcome() {
        let manager = retry_manager_with_backoff();
        let cancellation_token = CancellationToken::new();
        let sends = Arc::new(AtomicUsize::new(0));
        let send_count = Arc::clone(&sends);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);

        let error = send_post_with_retry(&manager, deadline, &cancellation_token, move || {
            let send_count = Arc::clone(&send_count);
            async move {
                send_count.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<Result<(), PostSendError>>().await
            }
        })
        .await
        .unwrap_err();

        assert!(matches!(error, PostSendError::Deadline));
        assert_eq!(sends.load(Ordering::SeqCst), 1);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn post_cancellation_stops_started_send() {
        let manager = retry_manager_with_backoff();
        let cancellation_token = CancellationToken::new();
        let task_cancellation_token = cancellation_token.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let task_started = Arc::clone(&started);
        let sends = Arc::new(AtomicUsize::new(0));
        let task_sends = Arc::clone(&sends);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let task = tokio::spawn(async move {
            send_post_with_retry(&manager, deadline, &task_cancellation_token, move || {
                let task_started = Arc::clone(&task_started);
                let task_sends = Arc::clone(&task_sends);
                async move {
                    task_sends.fetch_add(1, Ordering::SeqCst);
                    task_started.notify_one();
                    std::future::pending::<Result<(), PostSendError>>().await
                }
            })
            .await
        });

        started.notified().await;
        cancellation_token.cancel();
        let error = task.await.unwrap().unwrap_err();

        assert!(matches!(error, PostSendError::Retry(RetryError::Canceled)));
        assert_eq!(sends.load(Ordering::SeqCst), 1);
    }

    #[rstest]
    #[case(SendError::Timeout, true)]
    #[case(SendError::ConnectionChanged, true)]
    #[case(SendError::WriteTimeout, false)]
    #[case(SendError::BrokenPipe("transport failed".to_string()), false)]
    #[case(SendError::Closed, false)]
    #[case(SendError::InvalidInput("invalid payload".to_string()), false)]
    fn post_send_retries_only_before_writing(#[case] error: SendError, #[case] expected: bool) {
        assert_eq!(
            should_retry_post_send(&PostSendError::Transport(error)),
            expected
        );
    }

    #[rstest]
    #[case(SendError::ConnectionChanged, true)]
    #[case(SendError::BrokenPipe("transport failed".to_string()), true)]
    #[case(SendError::BrokenPipe("connection reset by peer".to_string()), true)]
    #[case(SendError::WriteTimeout, true)]
    #[case(SendError::Closed, false)]
    #[case(SendError::Timeout, false)]
    #[case(SendError::BufferFull, false)]
    fn lost_book_write_is_left_to_replay(#[case] error: SendError, #[case] expected: bool) {
        assert_eq!(super::is_socket_drop_error(&error.into()), expected);
    }

    #[tokio::test]
    async fn malformed_private_frame_logs_omit_payloads() {
        let _capture = capture_logs().await;

        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/ws_malformed_private_frames.json"
        ))
        .unwrap();
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let cloid_cache: CloidCache = Arc::new(Mutex::new(FifoCacheMap::new()));

        let mut handler = FeedHandler::new(
            signal,
            cmd_rx,
            raw_rx,
            out_tx,
            Some("HYPERLIQUID-PRIVATE_ACCOUNT_SENTINEL".into()),
            SubscriptionState::new(':'),
            cloid_cache,
            PostRouter::new(),
            Arc::new(WebSocketRateLimits::new()),
            937,
            Arc::new(dashmap::DashMap::new()),
        );
        let instrument = btc_perp();
        handler.instruments.insert(Ustr::from("BTC"), instrument);
        let mut expected = Vec::new();

        for case in fixtures["decode"].as_array().unwrap() {
            let text = case["text"].as_str().unwrap();
            let e = super::super::messages::decode_ws_message(text).unwrap_err();
            let channel = case["channel"].as_str().unwrap();
            expected.push(format!(
                "Error parsing WebSocket message: channel={channel}, client_id=937, payload_bytes={}, category={:?}, line={}, column={}",
                text.len(), e.classify(), e.line(), e.column(),
            ));
            raw_tx
                .send((0, Message::Text(text.to_owned().into())))
                .unwrap();
        }

        for case in fixtures["conversion"].as_array().unwrap() {
            let text = case["message"].to_string();
            super::super::messages::decode_ws_message(&text).unwrap();
            let class = case["class"].as_str().unwrap();
            expected.push(format!(
                "Error parsing WebSocket message: class={class}, client_id=937, payload_bytes={}, category=conversion",
                text.len(),
            ));
            raw_tx.send((0, Message::Text(text.into()))).unwrap();
        }

        raw_tx
            .send((0, Message::Text(nautilus_network::RECONNECTED.into())))
            .unwrap();
        drop(raw_tx);
        drop(cmd_tx);

        let next = tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap();
        let messages = LOG_CAPTURE.messages();

        let errors: Vec<_> = messages
            .iter()
            .filter(|message| {
                message.starts_with("Error parsing WebSocket message:")
                    && message.contains("client_id=937,")
            })
            .cloned()
            .collect();

        assert!(matches!(next, Some(NautilusWsMessage::Reconnected)));
        assert_eq!(errors, expected);

        for secret in fixtures["secrets"].as_array().unwrap() {
            let secret = secret.as_str().unwrap();
            assert!(
                messages.iter().all(|message| !message.contains(secret)),
                "private value leaked: {secret}"
            );
        }

        assert!(errors.iter().all(|message| message.len() < 240));
    }

    #[rstest]
    #[tokio::test]
    async fn outbound_subscription_logs_omit_payload_bodies() {
        let _capture = capture_logs().await;

        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let post_router = PostRouter::new();
        let cloid_cache: CloidCache = Arc::new(Mutex::new(FifoCacheMap::new()));

        let mut handler = FeedHandler::new(
            signal,
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            SubscriptionState::new(':'),
            cloid_cache,
            post_router,
            Arc::new(WebSocketRateLimits::new()),
            1,
            Arc::new(dashmap::DashMap::new()),
        );
        let subscription = SubscriptionRequest::Notification {
            user: SECRET_MARKER.to_string(),
        };
        let subscribe_len = serde_json::to_string(&HyperliquidWsRequest::Subscribe {
            subscription: subscription.clone(),
        })
        .unwrap()
        .len();
        let unsubscribe_len = serde_json::to_string(&HyperliquidWsRequest::Unsubscribe {
            subscription: subscription.clone(),
        })
        .unwrap()
        .len();

        LOG_CAPTURE.clear();

        cmd_tx
            .send(HandlerCommand::Subscribe {
                subscriptions: vec![subscription.clone()],
            })
            .unwrap();
        cmd_tx
            .send(HandlerCommand::Unsubscribe {
                subscriptions: vec![subscription],
            })
            .unwrap();
        drop(cmd_tx);
        drop(raw_tx);

        assert!(handler.next().await.is_none());

        let messages: Vec<_> = LOG_CAPTURE
            .messages()
            .into_iter()
            .filter(|message| message.starts_with("Sending "))
            .collect();

        assert!(
            messages
                .iter()
                .all(|message| !message.contains(SECRET_MARKER)),
            "outbound logs exposed the secret marker: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message
                    == &format!("Sending subscribe payload ({subscribe_len} bytes)")),
            "subscribe metadata missing or inaccurate: {messages:?}"
        );
        assert!(
            messages.iter().any(|message| {
                message == &format!("Sending unsubscribe payload ({unsubscribe_len} bytes)")
            }),
            "unsubscribe metadata missing or inaccurate: {messages:?}"
        );
    }

    pub(crate) async fn capture_logs() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = LOG_LOCK.lock().await;
        LOG_INSTALL.call_once(|| {
            log::set_logger(&LOG_CAPTURE).expect("test logger already installed");
            log::set_max_level(LevelFilter::Debug);
        });

        LOG_CAPTURE.clear();
        guard
    }

    pub(crate) fn captured_logs() -> Vec<String> {
        LOG_CAPTURE.messages()
    }

    #[tokio::test]
    async fn unsubscribe_confirmation_releases_shared_reservation() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let subscriptions = SubscriptionState::new(':');
        let limits = Arc::new(WebSocketRateLimits::new());
        let released = SubscriptionRequest::Trades {
            coin: Ustr::from("RELEASED"),
        };
        let released_key = super::subscription_to_key(&released);
        subscriptions.mark_subscribe(&released_key);
        subscriptions.confirm_subscribe(&released_key);
        subscriptions.mark_unsubscribe(&released_key);
        assert!(limits.reserve_subscription(1, &released).unwrap());

        for index in 1..HYPERLIQUID_WS_SUBSCRIPTIONS_MAX {
            assert!(
                limits
                    .reserve_subscription(
                        1,
                        &SubscriptionRequest::Trades {
                            coin: Ustr::from(&format!("COIN-{index}")),
                        },
                    )
                    .unwrap()
            );
        }
        assert!(
            limits
                .reserve_subscription(
                    2,
                    &SubscriptionRequest::Trades {
                        coin: Ustr::from("BEFORE-ACK"),
                    },
                )
                .is_err()
        );

        let cloid_cache: CloidCache = Arc::new(Mutex::new(FifoCacheMap::new()));

        let mut handler = FeedHandler::new(
            signal,
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            subscriptions,
            cloid_cache,
            PostRouter::new(),
            Arc::clone(&limits),
            1,
            Arc::new(dashmap::DashMap::new()),
        );
        raw_tx
            .send((
                0,
                Message::Text(
                    json!({
                        "channel": "subscriptionResponse",
                        "data": {
                            "method": "unsubscribe",
                            "subscription": {
                                "type": "trades",
                                "coin": "RELEASED",
                            },
                        },
                    })
                    .to_string()
                    .into(),
                ),
            ))
            .unwrap();
        drop(raw_tx);
        drop(cmd_tx);

        assert!(handler.next().await.is_none());
        assert!(
            limits
                .reserve_subscription(
                    2,
                    &SubscriptionRequest::Trades {
                        coin: Ustr::from("AFTER-ACK"),
                    },
                )
                .unwrap()
        );
    }

    #[rstest]
    fn handle_l2_book_emits_deltas_only_when_not_in_depth_subs() {
        let mut instruments = AHashMap::new();
        instruments.insert(Ustr::from("BTC"), btc_perp());
        let depth_subs = AHashSet::<Ustr>::new();

        let msgs = FeedHandler::handle_l2_book(
            &one_level_book(),
            &instruments,
            &depth_subs,
            UnixNanos::default(),
        );

        assert_eq!(msgs.len(), 1);
        assert!(matches!(msgs[0], NautilusWsMessage::Deltas(_)));
    }

    #[rstest]
    fn handle_l2_book_emits_deltas_and_depth_when_coin_in_subs() {
        let mut instruments = AHashMap::new();
        instruments.insert(Ustr::from("BTC"), btc_perp());
        let mut depth_subs = AHashSet::<Ustr>::new();
        depth_subs.insert(Ustr::from("BTC"));

        let msgs = FeedHandler::handle_l2_book(
            &one_level_book(),
            &instruments,
            &depth_subs,
            UnixNanos::default(),
        );

        assert_eq!(msgs.len(), 2);
        assert!(matches!(msgs[0], NautilusWsMessage::Deltas(_)));
        assert!(matches!(msgs[1], NautilusWsMessage::Depth(_)));
    }

    #[rstest]
    fn handle_l2_book_reports_unparsable_frame_as_invalid_book() {
        let instrument = btc_perp();
        let instrument_id = instrument.id();
        let mut instruments = AHashMap::new();
        instruments.insert(Ustr::from("BTC"), instrument);
        let mut book = one_level_book();
        book.time = u64::MAX;

        let msgs = FeedHandler::handle_l2_book(
            &book,
            &instruments,
            &AHashSet::<Ustr>::new(),
            UnixNanos::default(),
        );

        assert_eq!(msgs.len(), 1);
        assert!(matches!(
            msgs[0],
            NautilusWsMessage::BookInvalid { instrument_id: id, .. } if id == instrument_id
        ));
    }

    #[rstest]
    fn handle_l2_book_returns_empty_when_instrument_unknown() {
        let instruments = AHashMap::<Ustr, InstrumentAny>::new();
        let depth_subs = AHashSet::<Ustr>::new();

        let msgs = FeedHandler::handle_l2_book(
            &one_level_book(),
            &instruments,
            &depth_subs,
            UnixNanos::default(),
        );

        assert!(msgs.is_empty());
    }

    #[rstest]
    fn handle_asset_context_emits_open_interest_custom_data_when_subscribed() {
        let instrument = btc_perp();
        let instrument_id = instrument.id();
        let mut instruments = AHashMap::new();
        instruments.insert(Ustr::from("BTC"), instrument);

        let mut asset_context_subs = AHashMap::new();
        asset_context_subs.insert(
            Ustr::from("BTC"),
            AHashSet::from_iter([AssetContextDataType::OpenInterest]),
        );

        let mut asset_context_caches = AssetContextCaches::default();

        let msgs = FeedHandler::handle_asset_context(
            &btc_active_asset_ctx(dec!(100000.0)),
            &instruments,
            &asset_context_subs,
            &mut asset_context_caches,
            UnixNanos::default(),
        );

        assert_eq!(msgs.len(), 1);

        match &msgs[0] {
            NautilusWsMessage::CustomData(Data::Custom(custom)) => {
                let open_interest = custom
                    .data
                    .as_any()
                    .downcast_ref::<HyperliquidOpenInterest>()
                    .expect("expected HyperliquidOpenInterest");
                assert_eq!(open_interest.instrument_id, instrument_id);
                assert_eq!(open_interest.open_interest.to_string(), "100000.0");
                assert_eq!(
                    custom
                        .data_type
                        .metadata()
                        .and_then(|metadata| metadata.get_str("instrument_id"))
                        .map(ToString::to_string),
                    Some(instrument_id.to_string()),
                );
            }
            other => panic!("unexpected message type: {other:?}"),
        }
    }

    #[rstest]
    fn handle_all_dexs_asset_ctxs_emits_normalized_custom_data() {
        let mapping = AHashMap::from_iter([
            (
                Ustr::from(""),
                vec![Some(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))],
            ),
            (
                Ustr::from("xyz"),
                vec![Some(InstrumentId::from("xyz:XYZ100-USD-PERP.HYPERLIQUID"))],
            ),
        ]);

        let msg = FeedHandler::handle_all_dexs_asset_ctxs(
            sample_all_dexs_asset_ctxs(),
            &mapping,
            UnixNanos::default(),
        )
        .expect("expected custom data");

        match msg {
            NautilusWsMessage::CustomData(Data::Custom(custom)) => {
                let payload = custom
                    .data
                    .as_any()
                    .downcast_ref::<HyperliquidAllDexsAssetCtxs>()
                    .expect("expected HyperliquidAllDexsAssetCtxs");
                let btc_impact_prices = payload.entries[0].impact_prices.as_ref().unwrap();
                let xyz_impact_prices = payload.entries[1].impact_prices.as_ref().unwrap();

                assert_eq!(payload.entries.len(), 2);
                assert_eq!(
                    payload.entries[0].instrument_id,
                    InstrumentId::from("BTC-USD-PERP.HYPERLIQUID")
                );
                assert_eq!(payload.entries[1].dex, "xyz");
                assert_eq!(
                    payload.entries[1].instrument_id,
                    InstrumentId::from("xyz:XYZ100-USD-PERP.HYPERLIQUID")
                );
                assert_eq!(payload.entries[0].mark_price.to_string(), "77562.0");
                assert_eq!(payload.entries[1].day_base_volume.to_string(), "5135.2458");
                assert_eq!(btc_impact_prices.bid.as_decimal(), dec!(77558.0));
                assert_eq!(btc_impact_prices.ask.as_decimal(), dec!(77559.0));
                assert_eq!(xyz_impact_prices.bid.as_decimal(), dec!(29854.0));
                assert_eq!(xyz_impact_prices.ask.as_decimal(), dec!(29855.0));
            }
            other => panic!("expected custom data, found {other:?}"),
        }
    }

    #[rstest]
    fn handle_all_dexs_asset_ctxs_preserves_index_alignment_when_mappings_are_missing() {
        let data = WsAllDexsAssetCtxsData {
            ctxs: vec![(
                String::new(),
                vec![
                    PerpsAssetCtx {
                        shared: SharedAssetCtx {
                            day_ntl_vlm: dec!(1516669192.1953897476),
                            prev_day_px: dec!(76317.0),
                            mark_px: dec!(77562.0),
                            mid_px: Some(dec!(77558.5)),
                            impact_pxs: Some(vec![dec!(77558.0), dec!(77559.0)]),
                            day_base_vlm: Some(dec!(19707.77457)),
                        },
                        funding: dec!(-0.0000015186),
                        open_interest: dec!(27353.17682),
                        oracle_px: dec!(77605.0),
                        premium: Some(dec!(-0.0005927453)),
                    },
                    PerpsAssetCtx {
                        shared: SharedAssetCtx {
                            day_ntl_vlm: dec!(591989409.9392402172),
                            prev_day_px: dec!(2094.6),
                            mark_px: dec!(2123.7),
                            mid_px: Some(dec!(2123.95)),
                            impact_pxs: Some(vec![dec!(2123.65), dec!(2124.0)]),
                            day_base_vlm: Some(dec!(281686.8234999999)),
                        },
                        funding: dec!(0.0000125),
                        open_interest: dec!(605822.2557999999),
                        oracle_px: dec!(2124.6),
                        premium: Some(dec!(-0.0002824061)),
                    },
                ],
            )],
        };

        let mapping = AHashMap::from_iter([(
            Ustr::from(""),
            vec![None, Some(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))],
        )]);

        let msg = FeedHandler::handle_all_dexs_asset_ctxs(data, &mapping, UnixNanos::default())
            .expect("expected custom data");

        match msg {
            NautilusWsMessage::CustomData(Data::Custom(custom)) => {
                let payload = custom
                    .data
                    .as_any()
                    .downcast_ref::<HyperliquidAllDexsAssetCtxs>()
                    .expect("expected HyperliquidAllDexsAssetCtxs");
                assert_eq!(payload.entries.len(), 1);
                assert_eq!(
                    payload.entries[0].instrument_id,
                    InstrumentId::from("ETH-USD-PERP.HYPERLIQUID")
                );
                assert_eq!(payload.entries[0].mark_price.to_string(), "2123.7");
            }
            other => panic!("expected custom data, found {other:?}"),
        }
    }

    #[rstest]
    fn handle_asset_context_skips_open_interest_for_spot_payload() {
        let instrument = btc_perp();
        let mut instruments = AHashMap::new();
        instruments.insert(Ustr::from("BTC"), instrument);

        let mut asset_context_subs = AHashMap::new();
        asset_context_subs.insert(
            Ustr::from("BTC"),
            AHashSet::from_iter([AssetContextDataType::OpenInterest]),
        );

        let mut asset_context_caches = AssetContextCaches::default();

        let msgs = FeedHandler::handle_asset_context(
            &btc_active_spot_asset_ctx(),
            &instruments,
            &asset_context_subs,
            &mut asset_context_caches,
            UnixNanos::default(),
        );

        assert!(msgs.is_empty());
        assert!(asset_context_caches.open_interest.is_empty());
    }

    #[rstest]
    fn handle_asset_context_suppresses_unchanged_open_interest() {
        let instrument = btc_perp();
        let mut instruments = AHashMap::new();
        instruments.insert(Ustr::from("BTC"), instrument);

        let mut asset_context_subs = AHashMap::new();
        asset_context_subs.insert(
            Ustr::from("BTC"),
            AHashSet::from_iter([AssetContextDataType::OpenInterest]),
        );

        let mut asset_context_caches = AssetContextCaches::default();

        let first = FeedHandler::handle_asset_context(
            &btc_active_asset_ctx(dec!(100000.0)),
            &instruments,
            &asset_context_subs,
            &mut asset_context_caches,
            UnixNanos::default(),
        );
        let second = FeedHandler::handle_asset_context(
            &btc_active_asset_ctx(dec!(100000.0)),
            &instruments,
            &asset_context_subs,
            &mut asset_context_caches,
            UnixNanos::default(),
        );

        assert_eq!(first.len(), 1);
        assert!(second.is_empty());
    }

    #[rstest]
    fn asset_context_caches_clear_removed_data_types() {
        let coin = Ustr::from("BTC");
        let mut caches = AssetContextCaches::default();
        caches.mark_price.insert(coin, dec!(98455.5));
        caches.index_price.insert(coin, dec!(98460.0));
        caches.funding_rate.insert(coin, dec!(0.0001));
        caches.open_interest.insert(coin, dec!(1500.0));

        let previous_data_types = AHashSet::from_iter([
            AssetContextDataType::MarkPrice,
            AssetContextDataType::IndexPrice,
            AssetContextDataType::FundingRate,
            AssetContextDataType::OpenInterest,
        ]);
        let next_data_types = AHashSet::from_iter([
            AssetContextDataType::MarkPrice,
            AssetContextDataType::FundingRate,
        ]);

        caches.clear_removed(coin, Some(&previous_data_types), &next_data_types);

        assert_eq!(caches.mark_price.get(&coin).copied(), Some(dec!(98455.5)));
        assert!(caches.index_price.get(&coin).is_none());
        assert_eq!(caches.funding_rate.get(&coin).copied(), Some(dec!(0.0001)));
        assert!(caches.open_interest.get(&coin).is_none());
    }
}
