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

//! Inner WebSocket feed handler running on a dedicated tokio task.

use std::{
    collections::VecDeque,
    fmt::Debug,
    future::Future,
    ops::ControlFlow,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use dashmap::DashMap;
use futures_util::{StreamExt, stream::FuturesUnordered};
use nautilus_common::live::dst::time;
use nautilus_core::{
    AtomicTime,
    nanos::UnixNanos,
    string::secret::{REDACTED, SecretString},
    time::get_atomic_clock_realtime,
};
use nautilus_live::book::{
    BookSequenceOutcome,
    recovery::{BookRecoveryOutcome, BookRecoveryState},
    snapshot::{PendingSnapshot, SnapshotGate},
};
use nautilus_model::{
    identifiers::AccountId, instruments::InstrumentAny, reports::PositionStatusReport,
    types::Currency,
};
use nautilus_network::{
    RECONNECTED,
    error::SendError,
    websocket::{SubscriptionState, WebSocketClient},
};
use rust_decimal::Decimal;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;
use zeroize::Zeroize;

use super::{
    account_state::LighterAccountStateReconciler,
    error::LighterWsError,
    messages::{
        AccountStream, ExecutionReport, LighterAsset, LighterBinaryOptionMarketStatsFrame,
        LighterBinaryOptionMarketStatsPayload, LighterPosition, LighterUserStats, LighterWsCandle,
        LighterWsChannel, LighterWsChannelKind, LighterWsFrame, LighterWsOrderBook,
        LighterWsRequest, LighterWsTx, NautilusWsMessage, SendTxRejectionSource,
        SendTxResponseMetadata, TX_BATCH_ID_PREFIX, TX_ID_PREFIX,
    },
    parse::{
        parse_ws_bar, parse_ws_binary_option_position_status_report, parse_ws_funding_rate_update,
        parse_ws_index_price_update, parse_ws_mark_price_update, parse_ws_position_status_report,
        parse_ws_quote_tick, parse_ws_spot_index_price_update, parse_ws_trade_tick,
    },
};
use crate::{
    book::{
        recovery::{self, BookWorkResult, BookWrite},
        sync::BookSyncTracker,
    },
    common::{
        consts::{
            LIGHTER_ERROR_CODE_ALREADY_SUBSCRIBED, LIGHTER_ERROR_CODE_INTEGRATOR_NOT_APPROVED,
            LIGHTER_ERROR_CODE_NOT_SUBSCRIBED, LIGHTER_ERROR_CODE_TX_RANGE,
            LIGHTER_ERROR_CODE_WS_INVALID_CHANNEL, LIGHTER_ERROR_CODE_WS_RATE_LIMITED,
            LIGHTER_ERROR_CODE_WS_SUBSCRIBE_FAILED, LIGHTER_ERROR_CODE_WS_TOO_MANY_INFLIGHT,
            LIGHTER_ERROR_CODE_WS_TOO_MANY_SUBSCRIPTIONS, LIGHTER_INTEGRATOR_APPROVAL_DOCS_URL,
            SUBSCRIBE_INFLIGHT_MAX, SUBSCRIBE_RETRY_BASE_BACKOFF, SUBSCRIBE_RETRY_MAX,
        },
        enums::{LighterCandleResolution, LighterTradeType},
        parse::parse_millis_to_nanos,
        rate_limit::LIGHTER_WS_MESSAGE_RATE_LIMIT_KEY,
    },
    http::models::{
        LighterBinaryOptionPosition, LighterBinaryOptionPositions, LighterOrder, LighterTrade,
    },
};

// Lighter control-frame `type` field values that fall outside the typed
// `LighterWsFrame` variants. These are protocol-level frames the handler
// inspects via the typed-frame parse fallback in `handle_control_value`.
const CTRL_TYPE_CONNECTED: &str = "connected";
const CTRL_TYPE_SUBSCRIBED: &str = "subscribed";
const CTRL_TYPE_UNSUBSCRIBED: &str = "unsubscribed";
const CTRL_TYPE_PING: &str = "ping";
const CTRL_TYPE_PONG: &str = "pong";
const CTRL_TYPE_ERROR: &str = "error";
const CTRL_TYPE_SEND_TX: &str = "jsonapi/sendtx";
const CTRL_TYPE_SEND_TX_BATCH: &str = "jsonapi/sendtxbatch";

const CONNECTION_CHECK_INTERVAL: Duration = Duration::from_millis(10);

#[derive(serde::Deserialize)]
struct LighterWsFrameHeader<'a> {
    #[serde(rename = "type", borrow)]
    kind: &'a str,
    #[serde(borrow)]
    channel: Option<&'a str>,
}

/// Commands sent from the outer client to the inner feed handler.
#[expect(
    clippy::large_enum_variant,
    reason = "commands are ephemeral and immediately consumed"
)]
pub enum HandlerCommand {
    /// Hand the live `WebSocketClient` to the handler after the outer client
    /// completes the network connect.
    SetClient(WebSocketClient),
    /// Drain the queue and shut the handler down.
    Disconnect,
    /// Subscribe to a channel. `auth` carries an optional auth token for the
    /// account-scoped channels.
    Subscribe {
        channel: LighterWsChannel,
        auth: Option<SecretString>,
        response_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    },
    /// Unsubscribe from a channel.
    Unsubscribe { channel: LighterWsChannel },
    /// Replace a book subscription for the current recovery owner.
    RecoverBook {
        market_index: i64,
        cancel: CancellationToken,
        gate: SnapshotGate,
        completion: tokio::sync::oneshot::Sender<Result<(), LighterWsError>>,
    },
    /// Replace the handler's instrument cache (used on initial connect).
    InitializeInstruments(Vec<(i64, InstrumentAny)>),
    /// Insert or replace a single instrument by `market_index`.
    UpdateInstrument {
        market_index: i64,
        instrument: InstrumentAny,
    },
    /// Toggle whether `update/order_book` frames for `market_index` should
    /// be emitted as [`NautilusWsMessage::Deltas`].
    SetBookDeltasSub { market_index: i64, subscribed: bool },
    /// Toggle whether `update/order_book` frames for `market_index` should
    /// also be emitted as a [`NautilusWsMessage::Depth`] snapshot.
    SetDepthSub { market_index: i64, subscribed: bool },
    /// Provide the execution context (`AccountId` and venue `account_index`)
    /// the handler stamps onto reports parsed from `account_*` frames.
    /// Without this context the handler cannot construct typed reports and
    /// account frames are forwarded as raw JSON instead.
    SetExecutionContext {
        account_id: AccountId,
        account_index: i64,
    },
    /// Dispatch a signed L2 transaction over the WebSocket.
    ///
    /// The handler serializes a [`LighterWsRequest::SendTx`] frame; the venue
    /// confirms acceptance via the `account_*` streams (and reports any
    /// rejection via a control-plane `error` frame, which echoes `id`).
    SendTx {
        id: Option<String>,
        tx_type: u8,
        tx_info: Box<serde_json::value::RawValue>,
        connection_epoch: u64,
        response_tx: tokio::sync::oneshot::Sender<Result<(), LighterWsError>>,
    },
    SendTxBatch {
        data: super::messages::LighterWsSendTxBatch,
        connection_epoch: u64,
        response_tx: tokio::sync::oneshot::Sender<Result<(), LighterWsError>>,
    },
}

impl Debug for HandlerCommand {
    /// Custom `Debug` that redacts the `auth` field of `Subscribe`. The
    /// command is routed in-process via mpsc and may be printed by error
    /// paths or trace logging; deriving `Debug` would otherwise leak the
    /// venue bearer token verbatim.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SetClient(_) => f.write_str("SetClient(<WebSocketClient>)"),
            Self::Disconnect => f.write_str("Disconnect"),
            Self::Subscribe { channel, auth, .. } => f
                .debug_struct(stringify!(Subscribe))
                .field("channel", channel)
                .field("auth", auth)
                .finish(),
            Self::Unsubscribe { channel } => f
                .debug_struct(stringify!(Unsubscribe))
                .field("channel", channel)
                .finish(),
            Self::RecoverBook { market_index, .. } => f
                .debug_struct(stringify!(RecoverBook))
                .field("market_index", market_index)
                .finish(),
            Self::InitializeInstruments(instruments) => f
                .debug_tuple(stringify!(InitializeInstruments))
                .field(&instruments.len())
                .finish(),
            Self::UpdateInstrument { market_index, .. } => f
                .debug_struct(stringify!(UpdateInstrument))
                .field("market_index", market_index)
                .finish(),
            Self::SetBookDeltasSub {
                market_index,
                subscribed,
            } => f
                .debug_struct(stringify!(SetBookDeltasSub))
                .field("market_index", market_index)
                .field("subscribed", subscribed)
                .finish(),
            Self::SetDepthSub {
                market_index,
                subscribed,
            } => f
                .debug_struct(stringify!(SetDepthSub))
                .field("market_index", market_index)
                .field("subscribed", subscribed)
                .finish(),
            Self::SetExecutionContext {
                account_id,
                account_index,
            } => f
                .debug_struct(stringify!(SetExecutionContext))
                .field("account_id", account_id)
                .field("account_index", account_index)
                .finish(),
            Self::SendTxBatch { .. } => f.write_str("SendTxBatch(<redacted>)"),
            Self::SendTx { tx_type, .. } => f
                .debug_struct(stringify!(SendTx))
                .field("tx_type", tx_type)
                .field("tx_info", &REDACTED)
                .finish(),
        }
    }
}

/// Inner feed handler. Owns the [`WebSocketClient`] exclusively and routes
/// raw frames into the venue-message channel.
///
/// Subscribe dispatch is gated by a closed-loop inflight count: the venue caps
/// unacknowledged client messages per connection, and acknowledgement latency
/// is multi-second, so queued subscribes are held back until acks free a slot.
///
/// Subscription-limit and invalid-channel rejections name no channel and can arrive
/// before the acks for earlier requests. Each request gets one answer, so the rejected
/// subscribes are the ones left once the rejections match the count of subscribes that
/// were inflight at the last rejection and still are. A subscribe that is unsubscribed
/// while inflight keeps its slot until the venue answers, so its rejection cannot count
/// against another subscribe.
pub(super) struct FeedHandler {
    clock: &'static AtomicTime,
    signal: Arc<AtomicBool>,
    inner: Option<Arc<WebSocketClient>>,
    observed_epoch: u64,
    cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
    cmd_tx: Option<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>,
    raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
    out_tx: tokio::sync::mpsc::UnboundedSender<NautilusWsMessage>,
    subscriptions: SubscriptionState,
    pending_messages: VecDeque<NautilusWsMessage>,
    pending_subs: VecDeque<(Ustr, u64)>,
    inflight_subs: AHashMap<Ustr, u64>,
    rejected_subs: usize,
    invalid_subs: usize,
    rejection_candidates: AHashMap<Ustr, u64>,
    subscription_attempts: AHashMap<Ustr, SubscriptionAttempt>,
    subscription_retries: FuturesUnordered<SubscriptionRetry>,
    ignored_completions: AHashMap<Ustr, CompletionKind>,
    next_subscription_generation: u64,
    instruments: Arc<DashMap<i64, InstrumentAny>>,
    book: BookSyncTracker,
    book_snapshot_timeout: Duration,
    last_candles: AHashMap<(i64, LighterCandleResolution), LighterWsCandle>,
    exec_account: Option<(AccountId, i64)>,
    account_state_reconciler: LighterAccountStateReconciler,
}

type SubscriptionRetry = Pin<Box<dyn Future<Output = (Ustr, u64)> + Send + Sync + 'static>>;

struct SubscriptionAttempt {
    channel: LighterWsChannel,
    auth: Option<SecretString>,
    pending_auth: Option<SecretString>,
    generation: u64,
    retries: u8,
    response_txs: Vec<tokio::sync::oneshot::Sender<Result<(), String>>>,
    pending_response_txs: Vec<tokio::sync::oneshot::Sender<Result<(), String>>>,
}

impl SubscriptionAttempt {
    fn has_waiters(&self) -> bool {
        !self.response_txs.is_empty() || !self.pending_response_txs.is_empty()
    }

    fn update_auth(
        &mut self,
        auth: Option<SecretString>,
        response_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
        inflight: bool,
    ) {
        let effective_auth = self
            .pending_auth
            .as_ref()
            .or(self.auth.as_ref())
            .map(SecretString::expose_secret);
        let auth_changed = auth
            .as_ref()
            .map(SecretString::expose_secret)
            .is_some_and(|auth| Some(auth) != effective_auth);

        let wait_for_pending = match (auth_changed, inflight) {
            (true, true) => {
                self.pending_auth = auth;
                true
            }
            (true, false) => {
                debug_assert!(self.pending_auth.is_none());
                debug_assert!(self.pending_response_txs.is_empty());
                self.auth = auth;
                false
            }
            (false, _) => auth.is_some() && self.pending_auth.is_some(),
        };

        if wait_for_pending {
            self.pending_response_txs.extend(response_tx);
        } else {
            self.response_txs.extend(response_tx);
        }
    }

    fn fold_pending_auth(&mut self) {
        if let Some(auth) = self.pending_auth.take() {
            self.auth = Some(auth);
            self.response_txs.append(&mut self.pending_response_txs);
        } else {
            debug_assert!(self.pending_response_txs.is_empty());
        }
    }
}

/// Which venue frame produced a subscription completion.
///
/// The venue answers a subscribe with a generic control ack followed by a
/// typed `subscribed/<channel>` snapshot, and both complete by topic. The kind
/// lets `complete_subscription` swallow the predecessor's trailing frame so a
/// same-topic generation dispatched between the two cannot be completed by a
/// response that belongs to the earlier request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompletionKind {
    ControlAck,
    Typed,
    AlreadySubscribed,
}

impl FeedHandler {
    pub(super) fn new_with_settlement_currency(
        signal: Arc<AtomicBool>,
        cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
        raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
        out_tx: tokio::sync::mpsc::UnboundedSender<NautilusWsMessage>,
        subscriptions: SubscriptionState,
        settlement_currency: Currency,
        book_snapshot_timeout: Duration,
    ) -> Self {
        Self {
            clock: get_atomic_clock_realtime(),
            signal,
            inner: None,
            observed_epoch: 0,
            cmd_rx,
            cmd_tx: None,
            raw_rx,
            out_tx,
            subscriptions,
            pending_messages: VecDeque::new(),
            pending_subs: VecDeque::new(),
            inflight_subs: AHashMap::new(),
            rejected_subs: 0,
            invalid_subs: 0,
            rejection_candidates: AHashMap::new(),
            subscription_attempts: AHashMap::new(),
            subscription_retries: FuturesUnordered::new(),
            ignored_completions: AHashMap::new(),
            next_subscription_generation: 1,
            instruments: Arc::default(),
            book: BookSyncTracker::default(),
            book_snapshot_timeout,
            last_candles: AHashMap::new(),
            exec_account: None,
            account_state_reconciler: LighterAccountStateReconciler::new_with_settlement_currency(
                settlement_currency,
            ),
        }
    }

    pub(super) fn with_instruments(
        mut self,
        instruments: Arc<DashMap<i64, InstrumentAny>>,
    ) -> Self {
        self.instruments = instruments;
        self
    }

    pub(super) fn send(&self, msg: NautilusWsMessage) -> Result<(), String> {
        self.out_tx
            .send(msg)
            .map_err(|e| format!("Failed to send message: {e}"))
    }

    pub(super) fn set_command_sender(
        &mut self,
        cmd_tx: tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
    ) {
        self.cmd_tx = Some(cmd_tx);
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.signal.load(Ordering::Relaxed)
    }

    async fn send_on_observed_connection(
        &self,
        payload: SecretString,
    ) -> Result<(), LighterWsError> {
        if let Some(client) = &self.inner {
            send_on_connection(client, payload, self.observed_epoch).await
        } else {
            Err(LighterWsError::Client(
                "no active WebSocket client".to_string(),
            ))
        }
    }

    // Single-shot: sendTx payloads carry a signed nonce; transport-layer
    // retry could double-submit if the original landed and only the ack was lost.
    async fn send_once(
        &self,
        payload: String,
        connection_epoch: u64,
    ) -> Result<(), LighterWsError> {
        if let Some(client) = &self.inner {
            match client
                .send_text_on_connection(payload, None, connection_epoch)
                .await
            {
                Err(SendError::BrokenPipe(message)) => {
                    Err(LighterWsError::SendTxOutcomeUnknown(message))
                }
                result => result.map_err(LighterWsError::Transport),
            }
        } else {
            Err(LighterWsError::Client(
                "no active WebSocket client".to_string(),
            ))
        }
    }

    async fn dispatch_subscribe(
        &self,
        channel: LighterWsChannel,
        auth: Option<SecretString>,
    ) -> Result<(), String> {
        let topic = channel.topic_key();

        let authed = auth.is_some();

        let mut request = match auth {
            Some(token) => LighterWsRequest::subscribe_auth(
                channel.subscription_channel(),
                token.expose_secret(),
            ),
            None => LighterWsRequest::subscribe(channel.subscription_channel()),
        };

        let payload = serde_json::to_string(&request);
        request.zeroize();

        match payload {
            Ok(payload) => {
                // Avoid logging the serialized payload for authenticated channels;
                // it embeds a live Lighter L2 bearer token.
                log::debug!("Sending Lighter subscribe: topic={topic} authed={authed}");

                match self
                    .send_on_observed_connection(SecretString::from(payload))
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(e) if is_socket_drop_error(&e) => {
                        log::debug!("Subscribe to {topic} waits for the reconnect: {e}");
                        Ok(())
                    }
                    Err(e) => {
                        log::error!("Error subscribing to {topic}: {e}");
                        Err(e.to_string())
                    }
                }
            }
            Err(e) => {
                log::error!("Error serializing subscription for {topic}: {e}");
                Err(format!("failed to serialize subscription for {topic}: {e}"))
            }
        }
    }

    async fn dispatch_send_tx(
        &self,
        id: Option<String>,
        tx_type: u8,
        tx_info: Box<serde_json::value::RawValue>,
        connection_epoch: u64,
    ) -> Result<(), LighterWsError> {
        let request = LighterWsRequest::SendTx {
            data: super::messages::LighterWsSendTx {
                id,
                tx_type,
                tx_info,
            },
        };

        match serde_json::to_string(&request) {
            Ok(payload) => {
                log::debug!(
                    "Sending Lighter sendTx: tx_type={tx_type} ({} bytes)",
                    payload.len(),
                );

                match self.send_once(payload, connection_epoch).await {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        log::debug!("Error dispatching Lighter sendTx (tx_type={tx_type}): {e}");
                        Err(e)
                    }
                }
            }
            Err(e) => {
                log::error!("Error serializing Lighter sendTx (tx_type={tx_type}): {e}");
                Err(LighterWsError::Client(format!(
                    "failed to serialize Lighter sendTx: {e}"
                )))
            }
        }
    }

    async fn dispatch_unsubscribe(&self, channel: LighterWsChannel) -> bool {
        let topic = channel.topic_key();
        self.subscriptions.mark_unsubscribe(&topic);

        let request = LighterWsRequest::unsubscribe(channel.subscription_channel());
        match serde_json::to_string(&request) {
            Ok(payload) => {
                log::debug!("Sending Lighter unsubscribe ({} bytes)", payload.len());

                match self
                    .send_on_observed_connection(SecretString::from(payload))
                    .await
                {
                    Ok(()) => true,
                    Err(e) if is_socket_drop_error(&e) => {
                        log::debug!("Reconnect ends the subscription to {topic}: {e}");
                        // The slot and any counted rejection stay until the reconnect clears both
                        self.subscriptions.confirm_unsubscribe(&topic);
                        true
                    }
                    Err(e) => {
                        log::error!("Error unsubscribing from {topic}: {e}");
                        false
                    }
                }
            }
            Err(e) => {
                log::error!("Error serializing unsubscription for {topic}: {e}");
                false
            }
        }
    }

    pub(super) async fn next(&mut self) -> Option<NautilusWsMessage> {
        loop {
            if let Some(msg) = self.pending_messages.pop_front() {
                return Some(msg);
            }

            self.fail_rejected_subscriptions();

            // Pump each iteration: the select below drains acks that free slots
            self.pump_pending_subscribes().await;

            tokio::select! {
                biased;
                Some(work) = self.book.work.next(), if !self.book.work.is_empty() => {
                    match work {
                        BookWorkResult::Sent { market_index, generation, cancel, write, result } => {
                            self.complete_book_send(market_index, generation, cancel, write, result);
                        }
                        BookWorkResult::Initial { market_index, cancel } => {
                            if !cancel.is_cancelled() {
                                self.start_book_recovery(market_index);
                            }
                        }
                        // Recovery ends once a snapshot is accepted or the episode is cancelled
                        BookWorkResult::Recovery => {}
                    }
                }
                Some(cmd) = self.cmd_rx.recv() => {
                    match self.handle_command(cmd).await {
                        ControlFlow::Break(()) => return None,
                        ControlFlow::Continue(Some(msg)) => return Some(msg),
                        ControlFlow::Continue(None) => {}
                    }
                }
                Some((topic, generation)) = self.subscription_retries.next(),
                    if !self.subscription_retries.is_empty() =>
                {
                    self.queue_subscription_retry(topic, generation);
                }
                Some((connection_epoch, raw_msg)) = self.raw_rx.recv() => {
                    match raw_msg {
                        Message::Text(text) => {
                            if let Some(msg) = self.handle_text_message(connection_epoch, &text) {
                                return Some(msg);
                            }
                        }
                        Message::Ping(data) => {
                            if let Some(ref client) = self.inner
                                && let Err(e) = client.send_pong(data.to_vec()).await {
                                log::error!("Error sending Lighter pong: {e}");
                            }
                        }
                        Message::Close(frame) => {
                            log::debug!("Received Lighter WebSocket close frame: {frame:?}");
                            return None;
                        }
                        _ => {}
                    }
                }
                else => {
                    log::debug!("Lighter handler shutting down: stream ended or command channel closed");
                    return None;
                }
            }
        }
    }

    async fn unsubscribe(&mut self, channel: LighterWsChannel) {
        // Drop a queued-but-unsent subscribe for this channel so a freed
        // slot cannot resubscribe after the caller unsubscribed.
        let topic = Ustr::from(channel.topic_key().as_str());

        self.cancel_subscription_attempt(
            &topic,
            "subscription cancelled before venue acknowledgement",
        );

        if let LighterWsChannel::OrderBook(market_index) = &channel {
            self.book.cancel(*market_index);
            self.book.clear_cached_order_book(*market_index);
        }

        // The venue answers a sent unsubscribe, which frees the slot
        if !self.dispatch_unsubscribe(channel).await {
            self.release_inflight_subscription(topic);
        }
    }

    fn dispatch_results(
        &mut self,
        mut messages: Vec<NautilusWsMessage>,
    ) -> Option<NautilusWsMessage> {
        if messages.is_empty() {
            return None;
        }

        let first = messages.remove(0);

        for extra in messages {
            self.pending_messages.push_back(extra);
        }

        Some(first)
    }

    // Non-blocking count check, not a permit await: this task also drains the
    // acks that free slots, so awaiting a permit here would deadlock.
    async fn pump_pending_subscribes(&mut self) {
        while self.inflight_subs.len() < SUBSCRIBE_INFLIGHT_MAX
            && self.is_observed_connection_current()
        {
            // An unsubscribed predecessor holds its slot until the venue answers it
            let next = self
                .pending_subs
                .iter()
                .position(|(topic, _)| !self.inflight_subs.contains_key(topic))
                .and_then(|index| self.pending_subs.remove(index));

            let Some((topic, generation)) = next else {
                break;
            };

            let Some(attempt) = self.subscription_attempts.get(&topic) else {
                continue;
            };

            if attempt.generation != generation {
                continue;
            }

            let channel = attempt.channel.clone();
            let auth = attempt.auth.clone();
            self.inflight_subs.insert(topic, generation);

            if let LighterWsChannel::OrderBook(market_index) = channel {
                self.send_book_subscribe(market_index, generation);
            } else if let Err(message) = self.dispatch_subscribe(channel, auth).await {
                self.schedule_subscription_retry(topic, generation, &message);
            }
        }
    }

    // A replaced connection makes the handler queue every subscribe again. Until then it must not
    // send one, which the venue would answer twice, or fail one for a rejection on the old connection.
    fn is_observed_connection_current(&self) -> bool {
        self.inner
            .as_ref()
            .is_none_or(|client| !is_connection_dropped(client, self.observed_epoch))
    }

    fn queue_subscribe(
        &mut self,
        channel: LighterWsChannel,
        auth: Option<SecretString>,
        response_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) {
        let topic = Ustr::from(channel.topic_key().as_str());

        if let LighterWsChannel::OrderBook(market_index) = channel
            && !self.book.writes.contains_key(&market_index)
            && self
                .book
                .recovery
                .get(&market_index)
                .and_then(BookRecoveryState::current)
                .is_some_and(|recovery| !recovery.is_accepted())
        {
            return;
        }

        if let Some(attempt) = self.subscription_attempts.get_mut(&topic) {
            attempt.channel = channel;

            if matches!(attempt.channel, LighterWsChannel::OrderBook(_))
                && !self.inflight_subs.contains_key(&topic)
                && !self
                    .pending_subs
                    .iter()
                    .any(|(pending, _)| *pending == topic)
            {
                self.pending_subs.push_back((topic, attempt.generation));
            }

            let inflight = self.inflight_subs.get(&topic) == Some(&attempt.generation);
            attempt.update_auth(auth, response_tx, inflight);

            return;
        }

        let newly_pending = self.subscriptions.try_mark_subscribe(topic.as_str());
        if !newly_pending
            && auth.is_none()
            && !self
                .subscriptions
                .pending_subscribe_topics()
                .iter()
                .any(|pending| pending == topic.as_str())
        {
            if let Some(response_tx) = response_tx {
                let _ = response_tx.send(Ok(()));
            }

            return;
        }

        let generation = self.take_subscription_generation();
        self.subscription_attempts.insert(
            topic,
            SubscriptionAttempt {
                channel,
                auth,
                pending_auth: None,
                generation,
                retries: 0,
                response_txs: response_tx.into_iter().collect(),
                pending_response_txs: Vec::new(),
            },
        );

        self.pending_subs.push_back((topic, generation));
    }

    fn queue_subscription_retry(&mut self, topic: Ustr, generation: u64) {
        if self
            .subscription_attempts
            .get(&topic)
            .is_some_and(|attempt| attempt.generation == generation)
            && self.inflight_subs.get(&topic) != Some(&generation)
            && !self
                .pending_subs
                .iter()
                .any(|pending| *pending == (topic, generation))
        {
            self.pending_subs.push_back((topic, generation));
        }
    }

    fn complete_subscription(&mut self, topic: &str, kind: CompletionKind) -> bool {
        let topic = Ustr::from(topic);

        // Swallow the predecessor's trailing frame before the inflight guard,
        // so it cannot complete a same-topic generation dispatched between the
        // venue's control ack and its typed snapshot - whether that generation
        // is a serialized successor, a fresh attempt, queued, or in backoff.
        if self.ignored_completions.get(&topic) == Some(&kind) {
            self.ignored_completions.remove(&topic);
            return false;
        }

        let Some(generation) = self.inflight_subs.get(&topic).copied() else {
            return false;
        };

        if self.release_unsubscribed_slot(topic) {
            return false;
        }

        if let Some(market_index) = order_book_market_index_from_topic(topic.as_str())
            && !self
                .book
                .expected
                .get(&market_index)
                .is_some_and(|expected| expected.0 == generation)
        {
            return false;
        }

        self.inflight_subs.remove(&topic);
        self.subscriptions.confirm_subscribe(topic.as_str());

        // The venue contract is control ack first, typed snapshot second, so a
        // control-ack completion owes one trailing typed frame. Typed and
        // already-subscribed completions have no established trailing frame.
        if kind == CompletionKind::ControlAck {
            if let Some(market_index) = order_book_market_index_from_topic(topic.as_str())
                && let Some(expected) = self.book.expected.get(&market_index)
                && expected.0 == generation
            {
                self.book.trailing.entry(market_index).or_insert(*expected);
            }

            self.ignored_completions
                .insert(topic, CompletionKind::Typed);
        }

        let mut attempt = self
            .subscription_attempts
            .remove(&topic)
            .expect("matching subscription attempt disappeared");

        for response_tx in std::mem::take(&mut attempt.response_txs) {
            let _ = response_tx.send(Ok(()));
        }

        if let Some(auth) = attempt.pending_auth.take() {
            let generation = self.take_subscription_generation();
            attempt.auth = Some(auth);
            attempt.generation = generation;
            attempt.retries = 0;
            attempt.response_txs = std::mem::take(&mut attempt.pending_response_txs);
            self.subscription_attempts.insert(topic, attempt);
            self.pending_subs.push_back((topic, generation));
        } else {
            debug_assert!(attempt.pending_response_txs.is_empty());
        }

        true
    }

    fn sorted_inflight_subscriptions(&self) -> Vec<(Ustr, u64)> {
        let mut inflight: Vec<(Ustr, u64)> = self
            .inflight_subs
            .iter()
            .map(|(topic, generation)| (*topic, *generation))
            .collect();
        inflight.sort_unstable_by_key(|(topic, _)| *topic);
        inflight
    }

    fn retry_inflight_subscriptions(&mut self, message: &str) {
        self.clear_rejections();

        for (topic, generation) in self.sorted_inflight_subscriptions() {
            // The rejected message can be the unsubscribe, which then gets no answer
            if !self.release_unsubscribed_slot(topic) {
                self.schedule_subscription_retry(topic, generation, message);
            }
        }
    }

    fn mark_rejection_candidates(&mut self) {
        self.rejection_candidates.extend(
            self.inflight_subs
                .iter()
                .map(|(topic, generation)| (*topic, *generation)),
        );
    }

    fn take_rejection_candidates(&mut self) -> Vec<(Ustr, u64)> {
        let mut candidates: Vec<(Ustr, u64)> = self.rejection_candidates.drain().collect();
        candidates.sort_unstable_by_key(|(topic, _)| *topic);
        self.clear_rejections();
        candidates
    }

    fn clear_rejections(&mut self) {
        self.rejected_subs = 0;
        self.invalid_subs = 0;
        self.rejection_candidates.clear();
    }

    fn fail_rejected_subscriptions(&mut self) {
        let rejections = self.rejected_subs + self.invalid_subs;
        if rejections == 0 {
            self.rejection_candidates.clear();
            return;
        }

        self.rejection_candidates
            .retain(|topic, generation| self.inflight_subs.get(topic) == Some(generation));

        if self.rejection_candidates.len() > rejections
            || self.book_write_is_pending()
            || !self.is_observed_connection_current()
        {
            return;
        }

        let reason = match (self.rejected_subs, self.invalid_subs) {
            (_, 0) => {
                format!(
                    "code {LIGHTER_ERROR_CODE_WS_TOO_MANY_SUBSCRIPTIONS}: too many subscriptions"
                )
            }
            (0, _) => format!("code {LIGHTER_ERROR_CODE_WS_INVALID_CHANNEL}: invalid channel"),
            _ => format!(
                "code {LIGHTER_ERROR_CODE_WS_TOO_MANY_SUBSCRIPTIONS} or \
                 {LIGHTER_ERROR_CODE_WS_INVALID_CHANNEL}: too many subscriptions or invalid channel",
            ),
        };

        let mut rejected = self.take_rejection_candidates();
        rejected.retain(|(topic, _)| !self.release_unsubscribed_slot(*topic));

        if rejected.is_empty() {
            return;
        }

        log::warn!(
            "Lighter rejected WebSocket subscribes with {reason}, rejected={}",
            rejected.len(),
        );

        let message = format!("venue rejected the WebSocket subscribe with {reason}");
        for (topic, generation) in rejected {
            self.fail_inflight_subscription(topic, generation, &message);
        }
    }

    // A book attempt can only be rejected once its write completion records the generation
    fn book_write_is_pending(&self) -> bool {
        self.rejection_candidates.iter().any(|(topic, generation)| {
            !self.slot_is_unsubscribed(topic)
                && order_book_market_index_from_topic(topic.as_str()).is_some_and(|market_index| {
                    self.book
                        .expected
                        .get(&market_index)
                        .is_none_or(|expected| expected.0 != *generation)
                })
        })
    }

    // An unsubscribe removes the attempt, but the slot stays until the venue answers
    fn slot_is_unsubscribed(&self, topic: &Ustr) -> bool {
        self.inflight_subs.get(topic).is_some_and(|generation| {
            self.subscription_attempts
                .get(topic)
                .is_none_or(|attempt| attempt.generation != *generation)
        })
    }

    fn release_unsubscribed_slot(&mut self, topic: Ustr) -> bool {
        let unsubscribed = self.slot_is_unsubscribed(&topic);
        if unsubscribed {
            self.inflight_subs.remove(&topic);
        }

        unsubscribed
    }

    fn fail_inflight_subscription(&mut self, topic: Ustr, generation: u64, message: &str) {
        if let Some(market_index) = order_book_market_index_from_topic(topic.as_str()) {
            self.reject_book_subscription(
                market_index,
                generation,
                LighterWsError::Client(message.into()),
            );
        } else {
            self.fail_subscription_attempt(topic, message);
        }
    }

    fn schedule_subscription_retry(&mut self, topic: Ustr, generation: u64, message: &str) {
        if self.inflight_subs.get(&topic) != Some(&generation)
            || self.slot_is_unsubscribed(&topic)
            || !self.is_observed_connection_current()
        {
            return;
        }

        if let Some(market_index) = order_book_market_index_from_topic(topic.as_str()) {
            self.reject_book_subscription(
                market_index,
                generation,
                LighterWsError::Network(message.into()),
            );
            return;
        }

        self.inflight_subs.remove(&topic);
        self.subscriptions.mark_failure(topic.as_str());

        let Some(attempt) = self.subscription_attempts.get_mut(&topic) else {
            return;
        };

        if attempt.generation != generation {
            return;
        }

        attempt.fold_pending_auth();

        if attempt.retries >= SUBSCRIBE_RETRY_MAX {
            self.fail_subscription_attempt(topic, message);
            return;
        }

        attempt.retries += 1;
        let retry = attempt.retries;
        let next_generation = self.take_subscription_generation();
        let attempt = self
            .subscription_attempts
            .get_mut(&topic)
            .expect("subscription attempt disappeared before retry");
        attempt.generation = next_generation;

        let delay = SUBSCRIBE_RETRY_BASE_BACKOFF.saturating_mul(1_u32 << (retry - 1));
        self.subscription_retries.push(Box::pin(async move {
            time::sleep(delay).await;
            (topic, next_generation)
        }));
    }

    fn fail_subscription_attempt(&mut self, topic: Ustr, message: &str) {
        self.inflight_subs.remove(&topic);
        self.pending_subs.retain(|(pending, _)| *pending != topic);
        self.subscriptions.mark_unsubscribe(topic.as_str());
        self.subscriptions.confirm_unsubscribe(topic.as_str());

        if let Some(attempt) = self.subscription_attempts.remove(&topic) {
            let attempts = attempt.retries + 1;
            let had_waiters = attempt.has_waiters();
            if !had_waiters {
                log::warn!(
                    "Lighter subscribe error: {topic} failed after {attempts} attempts: {message}"
                );
            }

            for response_tx in attempt
                .response_txs
                .into_iter()
                .chain(attempt.pending_response_txs)
            {
                let _ = response_tx.send(Err(format!(
                    "subscription {topic} failed after {attempts} attempts: {message}",
                )));
            }

            if !had_waiters
                && let Some(market_id) = binary_option_market_stats_id_from_topic(topic.as_str())
            {
                self.pending_messages.push_back(
                    NautilusWsMessage::BinaryOptionMarketStatsSubscriptionFailed { market_id },
                );
            }
        }
    }

    fn cancel_subscription_attempt(&mut self, topic: &str, message: &str) {
        let topic = Ustr::from(topic);
        self.pending_subs.retain(|(pending, _)| *pending != topic);

        if let Some(attempt) = self.subscription_attempts.remove(&topic) {
            for response_tx in attempt
                .response_txs
                .into_iter()
                .chain(attempt.pending_response_txs)
            {
                let _ = response_tx.send(Err(format!("{message}: {topic}")));
            }
        }
    }

    fn reset_subscription_attempts_after_reconnect(&mut self) {
        for topic in self.subscriptions.all_topics() {
            self.subscriptions.mark_failure(&topic);
        }

        self.pending_subs.clear();
        self.inflight_subs.clear();
        self.clear_rejections();
        // Completion frames from the old connection must not be applied to -
        // or swallowed from - the new connection.
        self.ignored_completions.clear();

        let mut topics: Vec<Ustr> = self.subscription_attempts.keys().copied().collect();
        topics.sort_unstable();

        for topic in topics {
            let generation = self.take_subscription_generation();
            let attempt = self
                .subscription_attempts
                .get_mut(&topic)
                .expect("subscription attempt disappeared during reconnect");
            attempt.fold_pending_auth();
            attempt.generation = generation;
            attempt.retries = 0;

            if order_book_market_index_from_topic(topic.as_str()).is_none() {
                self.pending_subs.push_back((topic, generation));
            }
        }
    }

    fn take_subscription_generation(&mut self) -> u64 {
        let generation = self.next_subscription_generation;
        self.next_subscription_generation =
            self.next_subscription_generation.wrapping_add(1).max(1);
        generation
    }

    /// Returns `(matched, msg)` where `matched=true` means the frame's
    /// `type` was recognized as a known control type (whether or not a
    /// message is emitted); `matched=false` lets the caller surface the
    /// raw frame so venue errors with unknown shapes aren't lost.
    fn handle_control_value(
        &mut self,
        value: &serde_json::Value,
    ) -> (bool, Option<NautilusWsMessage>) {
        if let Some(answer) = parse_transaction_answer(value) {
            return answer;
        }

        if let Some(error) = already_subscribed_error(value) {
            self.confirm_already_subscribed(error);
            return (true, None);
        }

        let kind = control_type(value);
        match (kind, subscription_error_code(value)) {
            (CTRL_TYPE_SEND_TX, Some(LIGHTER_ERROR_CODE_WS_TOO_MANY_INFLIGHT)) => {
                return (true, parse_send_tx_response(value));
            }
            (
                _,
                Some(
                    code @ (LIGHTER_ERROR_CODE_WS_RATE_LIMITED
                    | LIGHTER_ERROR_CODE_WS_TOO_MANY_INFLIGHT),
                ),
            ) => {
                if code == LIGHTER_ERROR_CODE_WS_TOO_MANY_INFLIGHT {
                    log::warn!("Lighter WebSocket in-flight limit reached (code={code})");
                }

                self.retry_inflight_subscriptions(&format!(
                    "venue rejected the WebSocket subscribe with code {code}",
                ));
                return (true, None);
            }
            (_, Some(LIGHTER_ERROR_CODE_WS_TOO_MANY_SUBSCRIPTIONS)) => {
                self.rejected_subs += 1;
                self.mark_rejection_candidates();
                return (true, None);
            }
            (_, Some(LIGHTER_ERROR_CODE_WS_INVALID_CHANNEL)) if !self.inflight_subs.is_empty() => {
                self.invalid_subs += 1;
                self.mark_rejection_candidates();
                return (true, None);
            }
            (_, Some(LIGHTER_ERROR_CODE_NOT_SUBSCRIBED)) => {
                self.confirm_not_subscribed(value);
            }
            (_, Some(LIGHTER_ERROR_CODE_WS_SUBSCRIBE_FAILED)) => {
                self.handle_subscribe_failure(value);
                return (true, None);
            }
            _ => {}
        }

        match kind {
            CTRL_TYPE_SUBSCRIBED => {
                if let Some(topic) = value.get("channel").and_then(|v| v.as_str()) {
                    self.complete_subscription(topic, CompletionKind::ControlAck);
                }

                (true, None)
            }
            CTRL_TYPE_UNSUBSCRIBED => {
                if let Some(topic) = value.get("channel").and_then(|v| v.as_str()) {
                    self.confirm_unsubscribed(topic);
                }

                (true, None)
            }
            _ => parse_control_value(value),
        }
    }

    fn confirm_unsubscribed(&mut self, topic: &str) {
        // An accepted subscribe can go unanswered when its unsubscribe overtakes it
        self.release_unsubscribed_slot(Ustr::from(topic));

        let was_pending_unsubscribe = self
            .subscriptions
            .pending_unsubscribe_topics()
            .iter()
            .any(|pending| pending == topic);
        self.subscriptions.confirm_unsubscribe(topic);

        if !was_pending_unsubscribe {
            return;
        }

        // Only matched unsubscribe ACKs should reset stream state
        if let Some(market_index) = order_book_market_index_from_topic(topic) {
            self.book.clear_cached_order_book(market_index);
        }

        if let Some(key) = candle_market_and_resolution_from_topic(topic) {
            self.last_candles.remove(&key);
        }
    }

    // The answer names the topic, but a counted rejection can still belong to another subscribe
    fn confirm_not_subscribed(&mut self, value: &serde_json::Value) {
        let Some(topic) = not_subscribed_topic(value).map(Ustr::from) else {
            return;
        };

        if self.slot_is_unsubscribed(&topic) {
            self.release_inflight_subscription(topic);
        }
    }

    fn handle_subscribe_failure(&mut self, value: &serde_json::Value) {
        let message = format!(
            "venue rejected the WebSocket subscribe with code \
             {LIGHTER_ERROR_CODE_WS_SUBSCRIBE_FAILED}",
        );

        let channel = value
            .get("channel")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                value
                    .get("error")
                    .and_then(|e| e.get("channel"))
                    .and_then(serde_json::Value::as_str)
            })
            .filter(|channel| !channel.is_empty());

        let Some(channel) = channel else {
            log::warn!(
                "Lighter subscribe error code={LIGHTER_ERROR_CODE_WS_SUBSCRIBE_FAILED} channel=none: retrying inflight subscriptions"
            );
            self.retry_inflight_subscriptions(&message);
            return;
        };

        let topic = Ustr::from(channel.replace('/', ":").as_str());
        if self.release_unsubscribed_slot(topic) {
            return;
        }

        let Some(generation) = self.inflight_subs.get(&topic).copied() else {
            log::warn!(
                "Lighter subscribe error code={LIGHTER_ERROR_CODE_WS_SUBSCRIBE_FAILED} channel={channel}: no matching inflight subscription"
            );
            return;
        };

        self.fail_inflight_subscription(topic, generation, &message);
    }

    fn confirm_already_subscribed(&mut self, error: &serde_json::Value) {
        let Some(topic) = error
            .get("message")
            .and_then(|value| value.as_str())
            .and_then(|message| message.strip_prefix("Already Subscribed to : "))
        else {
            log::debug!(
                "Lighter WebSocket subscription response: code={LIGHTER_ERROR_CODE_ALREADY_SUBSCRIBED}",
            );
            return;
        };

        if !self.complete_subscription(topic, CompletionKind::AlreadySubscribed) {
            log::debug!(
                "Lighter WebSocket subscription response: code={LIGHTER_ERROR_CODE_ALREADY_SUBSCRIBED}",
            );
            return;
        }

        log::debug!(
            "Lighter WebSocket subscription response: code={LIGHTER_ERROR_CODE_ALREADY_SUBSCRIBED}, topic={topic}",
        );
    }

    fn route_frame(
        &mut self,
        frame: LighterWsFrame,
        text: &str,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        if self.forwards_raw(&frame) {
            return raw_message(text);
        }

        self.handle_frame(frame, ts_init)
    }

    // Account execution streams produce reports only with an execution context
    fn forwards_raw(&self, frame: &LighterWsFrame) -> bool {
        match frame {
            LighterWsFrame::Height { .. }
            | LighterWsFrame::AccountAllSnapshot { .. }
            | LighterWsFrame::AccountAll { .. }
            | LighterWsFrame::AccountMarketSnapshot { .. }
            | LighterWsFrame::AccountMarket { .. } => true,
            LighterWsFrame::AccountOrders { .. }
            | LighterWsFrame::AccountAllOrdersSnapshot { .. }
            | LighterWsFrame::AccountAllOrders { .. }
            | LighterWsFrame::AccountTx { .. }
            | LighterWsFrame::AccountAllTradesSnapshot { .. }
            | LighterWsFrame::AccountAllTrades { .. }
            | LighterWsFrame::AccountAllPositionsSnapshot { .. }
            | LighterWsFrame::AccountAllPositions { .. }
            | LighterWsFrame::AccountAllAssets { .. }
            | LighterWsFrame::UserStats { .. } => self.exec_account.is_none(),
            _ => false,
        }
    }

    fn handle_frame(
        &mut self,
        frame: LighterWsFrame,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        match frame {
            LighterWsFrame::OrderBookSnapshot {
                channel,
                order_book,
                timestamp,
                ..
            } => self.handle_order_book(channel, &order_book, timestamp, true, ts_init),
            LighterWsFrame::OrderBook {
                channel,
                order_book,
                timestamp,
                ..
            } => self.handle_order_book(channel, &order_book, timestamp, false, ts_init),
            LighterWsFrame::TickerSnapshot {
                channel,
                ticker,
                timestamp,
                ..
            }
            | LighterWsFrame::Ticker {
                channel,
                ticker,
                timestamp,
                ..
            } => self.handle_ticker(channel, &ticker, timestamp, ts_init),
            LighterWsFrame::TradeSnapshot {
                trades,
                liquidation_trades,
                ..
            }
            | LighterWsFrame::Trade {
                trades,
                liquidation_trades,
                ..
            } => self.handle_trades(&trades, &liquidation_trades, ts_init),
            LighterWsFrame::AccountTxSubscribed { .. } => Vec::new(),
            LighterWsFrame::AccountTx { channel, txs } => self.handle_account_tx(channel, txs),
            LighterWsFrame::AccountAllOrdersSnapshot { ref orders, .. } => {
                let mut msgs = self.handle_account_orders_snapshot(orders);
                msgs.push(NautilusWsMessage::AccountStreamFirstFrame(
                    AccountStream::Orders,
                ));
                msgs
            }
            LighterWsFrame::AccountOrders { ref orders, .. }
            | LighterWsFrame::AccountAllOrders { ref orders, .. } => {
                let mut msgs = self.handle_account_orders(orders);
                msgs.push(NautilusWsMessage::AccountStreamFirstFrame(
                    AccountStream::Orders,
                ));
                msgs
            }
            // Lighter publishes the historical fill replay as `subscribed/`
            // rather than `update/`. When typed execution routing is active
            // we drop the snapshot to avoid re-emitting prior executions as
            // fresh fill reports on every reconnect (HTTP reconciliation
            // owns historical state recovery).
            LighterWsFrame::AccountAllTradesSnapshot { ref trades, .. } => {
                log::debug!(
                    "Skipping regular fills in Lighter account_all_trades snapshot; \
                     reconcile historical fills via HTTP",
                );
                let mut msgs = self.handle_account_trades_snapshot(trades.iter());
                msgs.push(NautilusWsMessage::AccountStreamFirstFrame(
                    AccountStream::Trades,
                ));
                msgs
            }
            LighterWsFrame::AccountAllTrades { ref trades, .. } => {
                let mut msgs = self
                    .handle_account_trades(ordered_markets(trades).flat_map(|(_, trades)| trades));
                msgs.push(NautilusWsMessage::AccountStreamFirstFrame(
                    AccountStream::Trades,
                ));
                msgs
            }
            LighterWsFrame::AccountAllPositionsSnapshot {
                ref positions,
                ref bo_positions,
                ..
            } => {
                let mut msgs =
                    self.handle_account_positions(positions, ts_init, PositionFrameType::Snapshot);

                if let Some(msg) = self.handle_account_bo_positions(
                    bo_positions.as_ref(),
                    ts_init,
                    PositionFrameType::Snapshot,
                ) {
                    msgs.push(msg);
                }

                msgs.push(NautilusWsMessage::AccountStreamFirstFrame(
                    AccountStream::Positions,
                ));
                msgs
            }
            LighterWsFrame::AccountAllPositions {
                ref positions,
                ref bo_positions,
                ..
            } => {
                let mut msgs =
                    self.handle_account_positions(positions, ts_init, PositionFrameType::Update);

                if let Some(msg) = self.handle_account_bo_positions(
                    bo_positions.as_ref(),
                    ts_init,
                    PositionFrameType::Update,
                ) {
                    msgs.push(msg);
                }

                msgs
            }
            LighterWsFrame::AccountAllAssets {
                ref assets,
                timestamp,
                ..
            } => {
                let mut msgs = self.handle_account_assets(assets, timestamp, ts_init);
                msgs.push(NautilusWsMessage::AccountStreamFirstFrame(
                    AccountStream::Assets,
                ));
                msgs
            }
            LighterWsFrame::UserStats {
                ref stats,
                timestamp,
                ..
            } => {
                let mut msgs = self.handle_user_stats(stats, timestamp, ts_init);
                msgs.push(NautilusWsMessage::AccountStreamFirstFrame(
                    AccountStream::UserStats,
                ));
                msgs
            }
            LighterWsFrame::MarketStats {
                ref market_stats,
                timestamp,
                ..
            } => self.handle_market_stats(market_stats, timestamp, ts_init),
            LighterWsFrame::SpotMarketStats {
                ref spot_market_stats,
                timestamp,
                ..
            } => self.handle_spot_market_stats(spot_market_stats, timestamp, ts_init),
            LighterWsFrame::CandleSnapshot {
                channel,
                ref candles,
                ..
            }
            | LighterWsFrame::Candle {
                channel,
                ref candles,
                ..
            } => self.handle_candles(channel, candles, ts_init),
            LighterWsFrame::Shutdown { .. }
            | LighterWsFrame::Height { .. }
            | LighterWsFrame::AccountAllSnapshot { .. }
            | LighterWsFrame::AccountAll { .. }
            | LighterWsFrame::AccountMarketSnapshot { .. }
            | LighterWsFrame::AccountMarket { .. } => Vec::new(),
        }
    }

    fn handle_account_tx(&self, channel: Ustr, txs: Vec<LighterWsTx>) -> Vec<NautilusWsMessage> {
        let Some((_, account_index)) = self.exec_account else {
            return Vec::new();
        };

        let expected = LighterWsChannel::AccountTx(account_index).topic_key();
        if channel != expected {
            log::warn!("Ignoring Lighter transaction update for unexpected channel {channel}");
            return Vec::new();
        }

        vec![NautilusWsMessage::AccountTx {
            connection_epoch: 0,
            txs,
        }]
    }

    fn handle_order_book(
        &mut self,
        channel: Ustr,
        book: &LighterWsOrderBook,
        timestamp: u64,
        is_snapshot: bool,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        let Some(market_index) = market_index_from_topic(channel.as_str()) else {
            log::debug!("Lighter order_book frame missing market index in channel '{channel}'");
            return Vec::new();
        };

        let Some(instrument) = self.instruments.get(&market_index) else {
            log::debug!("No instrument cached for Lighter market_index={market_index}");
            return Vec::new();
        };

        match self.book.validate_sequence(market_index, book, is_snapshot) {
            BookSequenceOutcome::Accept => self.book.apply(
                market_index,
                instrument.value(),
                book,
                timestamp,
                is_snapshot,
                ts_init,
            ),
            BookSequenceOutcome::Suppress => Vec::new(),
            BookSequenceOutcome::Recover => {
                drop(instrument);
                self.start_book_recovery(market_index);
                Vec::new()
            }
        }
    }

    fn queue_book_replacement(&mut self, market_index: i64, write: BookWrite) {
        if write.cancel.is_cancelled() || !self.order_book_stream_is_referenced(market_index) {
            return;
        }

        self.book.clear_cached_order_book(market_index);
        self.book.expected.remove(&market_index);
        let topic = LighterWsChannel::OrderBook(market_index).topic_key();
        self.retire_book_attempt(&topic);
        self.subscriptions.mark_failure(&topic);
        self.book.writes.insert(market_index, write);
        self.queue_subscribe(LighterWsChannel::OrderBook(market_index), None, None);
    }

    fn retire_book_attempt(&mut self, topic: &str) {
        let topic = Ustr::from(topic);
        self.release_inflight_subscription(topic);
        self.pending_subs.retain(|(pending, _)| *pending != topic);

        if self.subscription_attempts.contains_key(&topic) {
            // Keep callers waiting for the eventual replacement acknowledgement.
            let generation = self.take_subscription_generation();
            if let Some(attempt) = self.subscription_attempts.get_mut(&topic) {
                attempt.generation = generation;
                self.pending_subs.push_back((topic, generation));
            }
        }
    }

    fn reject_book_subscription(
        &mut self,
        market_index: i64,
        generation: u64,
        error: LighterWsError,
    ) {
        if !self
            .book
            .expected
            .get(&market_index)
            .is_some_and(|expected| expected.0 == generation)
            || self
                .book
                .recovery
                .get(&market_index)
                .and_then(BookRecoveryState::current)
                .is_some_and(|recovery| recovery.gate.lock().is_closed())
        {
            return;
        }

        self.reject_book(market_index, error);
    }

    fn reject_book(&mut self, market_index: i64, error: LighterWsError) {
        self.book.expected.remove(&market_index);
        self.book.clear_cached_order_book(market_index);
        let topic = Ustr::from(
            LighterWsChannel::OrderBook(market_index)
                .topic_key()
                .as_str(),
        );

        let waiting = matches!(error, LighterWsError::Client(_))
            && self
                .subscription_attempts
                .get(&topic)
                .is_some_and(SubscriptionAttempt::has_waiters);

        if waiting {
            // The waiting subscriber owns the failure and releases its stream reference; an expired
            // initial wait must not start recovery before that release.
            self.book.initial.remove(&market_index);
            self.inflight_subs.remove(&topic);
            self.cancel_subscription_attempt(&topic, &error.to_string());
            log::error!(
                "Lighter book subscription rejected for market_index={market_index}: {error}"
            );
        }

        if let Some(recovery) = self
            .book
            .recovery
            .get(&market_index)
            .and_then(BookRecoveryState::current)
            && !recovery.is_accepted()
        {
            // Frees the slot during backoff; the next replacement takes a new generation
            self.inflight_subs.remove(&topic);
            recovery.gate.lock().close();
            recovery
                .outcome
                .send_replace(BookRecoveryOutcome::Rejected(error));
        } else if !waiting {
            self.start_book_recovery(market_index);
        }
    }

    fn start_book_recovery(&mut self, market_index: i64) {
        if !self.order_book_stream_is_referenced(market_index) {
            return;
        }

        let Some(cmd_tx) = self.cmd_tx.clone() else {
            return;
        };

        let Some(recovery) = self.book.recovery.entry(market_index).or_default().claim() else {
            return;
        };

        recovery.gate.lock().close();
        self.book.initial.remove(&market_index);
        self.book.expected.remove(&market_index);
        self.book.clear_cached_order_book(market_index);
        let topic = LighterWsChannel::OrderBook(market_index).topic_key();
        self.release_inflight_subscription(Ustr::from(topic.as_str()));
        self.pending_subs
            .retain(|(pending, _)| pending.as_str() != topic);
        self.book.work.push(recovery::recover(
            market_index,
            recovery,
            cmd_tx,
            self.book_snapshot_timeout,
        ));
    }

    // A counted rejection can belong to this subscribe or to another one. Resending the others
    // makes the venue confirm or reject each one again.
    fn release_inflight_subscription(&mut self, topic: Ustr) {
        let released = self.inflight_subs.remove(&topic);
        if released.is_none() || self.rejection_candidates.get(&topic) != released.as_ref() {
            return;
        }

        for (topic, generation) in self.take_rejection_candidates() {
            self.schedule_subscription_retry(
                topic,
                generation,
                "a subscribe ended before a venue rejection was resolved",
            );
        }
    }

    // A rejected subscriber releases its stream reference without an unsubscribe, so the last
    // consumer's release must end the recovery.
    fn cancel_orphaned_book_recovery(&mut self, market_index: i64) {
        if !self.order_book_stream_is_referenced(market_index) {
            self.book.recovery.remove(&market_index);
        }
    }

    fn complete_typed_subscription(&mut self, topic: &str, epoch: u64) -> bool {
        if epoch < self.observed_epoch {
            return false;
        }

        if let Some(market_index) = order_book_market_index_from_topic(topic)
            && self
                .book
                .expected
                .get(&market_index)
                .is_some_and(|expected| expected.1 != epoch)
        {
            return false;
        }

        let topic_ustr = Ustr::from(topic);
        if !self.book_snapshot_matches(topic, topic_ustr, epoch) {
            if self.ignored_completions.get(&topic_ustr) == Some(&CompletionKind::Typed) {
                self.ignored_completions.remove(&topic_ustr);
            }

            self.release_unsubscribed_slot(topic_ustr);
            return false;
        }

        self.complete_subscription(topic, CompletionKind::Typed);
        true
    }

    fn book_snapshot_matches(&mut self, topic: &str, topic_ustr: Ustr, epoch: u64) -> bool {
        let Some(market_index) = order_book_market_index_from_topic(topic) else {
            return true;
        };

        let source = if self.ignored_completions.get(&topic_ustr) == Some(&CompletionKind::Typed) {
            self.book.trailing.remove(&market_index)
        } else {
            self.inflight_subs
                .get(&topic_ustr)
                .map(|generation| (*generation, epoch))
        };

        source.is_some_and(|source| {
            source.1 == epoch && Some(source) == self.book.expected.get(&market_index).copied()
        })
    }

    fn send_book_subscribe(&mut self, market_index: i64, generation: u64) {
        let write = self.book.writes.remove(&market_index);
        let cancel = write
            .as_ref()
            .map_or_else(CancellationToken::new, |write| write.cancel.clone());

        if write.is_none() {
            self.book.initial.insert(
                market_index,
                PendingSnapshot {
                    deadline: None,
                    cancel: cancel.clone(),
                    gate: SnapshotGate::default(),
                },
            );
        }

        let client = self.inner.clone();
        let connection_epoch = self.observed_epoch;
        let subscriptions = self.subscriptions.clone();
        let book_snapshot_timeout = self.book_snapshot_timeout;
        self.book.work.push(recovery::subscribe(
            market_index,
            generation,
            cancel,
            write,
            client,
            connection_epoch,
            subscriptions,
            book_snapshot_timeout,
        ));
    }

    fn complete_book_send(
        &mut self,
        market_index: i64,
        generation: u64,
        cancel: CancellationToken,
        write: Option<BookWrite>,
        result: Result<u64, LighterWsError>,
    ) {
        let topic = Ustr::from(
            LighterWsChannel::OrderBook(market_index)
                .topic_key()
                .as_str(),
        );

        if self.inflight_subs.get(&topic) != Some(&generation) {
            return;
        }

        if cancel.is_cancelled() || !self.order_book_stream_is_referenced(market_index) {
            // A canceled write can still reach the venue, which then answers it
            if !self.slot_is_unsubscribed(&topic) {
                self.release_inflight_subscription(topic);
            }

            return;
        }

        match result {
            Ok(epoch) => {
                self.book.expected.insert(market_index, (generation, epoch));

                if let Some(write) = write {
                    write.gate.open();
                    let _ = write.completion.send(Ok(()));
                } else {
                    self.book.work.push(recovery::wait_for_snapshot(
                        market_index,
                        cancel,
                        self.book_snapshot_timeout,
                    ));
                }
            }
            Err(e) if is_socket_drop_error(&e) => {
                log::debug!("Subscribe to {topic} waits for the reconnect: {e}");

                // Failing the attempt now would let its recovery spend another before the reconnect
                if let Some(write) = write {
                    self.book.writes.insert(market_index, write);
                }
            }
            Err(e) => {
                if let Some(write) = write {
                    // Frees the slot during backoff; the next replacement takes a new generation
                    self.inflight_subs.remove(&topic);
                    let _ = write.completion.send(Err(e));
                } else {
                    self.reject_book(market_index, e);
                }
            }
        }
    }

    fn book_subscribe_has_started(&self, market_index: i64) -> bool {
        let topic = LighterWsChannel::OrderBook(market_index).topic_key();
        self.book.expected.contains_key(&market_index)
            || self
                .subscription_attempts
                .contains_key(&Ustr::from(topic.as_str()))
    }

    fn order_book_stream_is_referenced(&self, market_index: i64) -> bool {
        let channel = LighterWsChannel::OrderBook(market_index);
        self.subscriptions.get_reference_count(&channel.topic_key()) > 0
            && (self.book.delta_subs.contains(&market_index)
                || self.book.depth_subs.contains(&market_index))
    }

    fn handle_ticker(
        &self,
        channel: Ustr,
        ticker: &super::messages::LighterTicker,
        timestamp: u64,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        // Resolve the instrument from the channel's `ticker:N` market index,
        // not the ticker payload's `s` symbol. Lighter sends the unsuffixed
        // venue symbol (e.g. "ETH"), while cached `raw_symbol` carries the
        // -PERP / -SPOT suffix, so a symbol-name match never resolves and
        // would conflate spot vs perp listings of the same asset.
        let Some(market_index) = market_index_from_topic(channel.as_str()) else {
            log::debug!("Lighter ticker frame missing market index in channel '{channel}'");
            return Vec::new();
        };

        let Some(instrument) = self.instruments.get(&market_index) else {
            log::debug!("No instrument cached for Lighter ticker market_index={market_index}");
            return Vec::new();
        };

        match parse_ws_quote_tick(ticker, instrument.value(), timestamp, ts_init) {
            Ok(Some(quote)) => vec![NautilusWsMessage::Quote(quote)],
            Ok(None) => {
                log::debug!(
                    "Skipping Lighter ticker for market_index={market_index}: one-sided book",
                );
                Vec::new()
            }
            Err(e) => {
                log::error!("Error parsing Lighter ticker frame: {e}");
                Vec::new()
            }
        }
    }

    fn handle_trades(
        &self,
        trades: &[crate::http::models::LighterTrade],
        liquidation_trades: &[crate::http::models::LighterTrade],
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        // Lighter splits trade prints across `trades` and `liquidation_trades`
        // on the same `update/trade` frame; both share the LighterTrade model
        // and are public executions, so emit them together.
        let Some(market_index) = trades
            .first()
            .or_else(|| liquidation_trades.first())
            .map(|t| t.market_id)
        else {
            return Vec::new();
        };

        let Some(instrument) = self.instruments.get(&market_index) else {
            log::debug!("No instrument cached for Lighter trade market_index={market_index}");
            return Vec::new();
        };

        let mut ticks = Vec::with_capacity(trades.len() + liquidation_trades.len());

        for trade in trades.iter().chain(liquidation_trades.iter()) {
            if trade.trade_type == LighterTradeType::MarketSettlement {
                continue;
            }

            match parse_ws_trade_tick(trade, instrument.value(), ts_init) {
                Ok(tick) => ticks.push(tick),
                Err(e) => log::error!("Error parsing Lighter trade tick: {e}"),
            }
        }

        if ticks.is_empty() {
            Vec::new()
        } else {
            vec![NautilusWsMessage::Trades(ticks)]
        }
    }

    fn handle_market_stats(
        &self,
        payload: &super::messages::LighterMarketStatsPayload,
        timestamp: u64,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        match payload {
            super::messages::LighterMarketStatsPayload::All(stats) => ordered_markets(stats)
                .flat_map(|(_, stats)| self.handle_one_market_stats(stats, timestamp, ts_init))
                .collect(),
            super::messages::LighterMarketStatsPayload::One(stats) => {
                self.handle_one_market_stats(stats, timestamp, ts_init)
            }
        }
    }

    fn handle_one_market_stats(
        &self,
        stats: &super::messages::LighterMarketStats,
        timestamp: u64,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        let Some(instrument) = self.instruments.get(&stats.market_id) else {
            log::debug!(
                "No instrument cached for Lighter market_stats market_id={}",
                stats.market_id,
            );
            return Vec::new();
        };

        let mut messages = Vec::with_capacity(3);
        match parse_ws_mark_price_update(stats, instrument.value(), timestamp, ts_init) {
            Ok(mark_price) => messages.push(NautilusWsMessage::MarkPrice(mark_price)),
            Err(e) => log::error!("Error parsing Lighter mark price: {e}"),
        }

        match parse_ws_index_price_update(stats, instrument.value(), timestamp, ts_init) {
            Ok(index_price) => messages.push(NautilusWsMessage::IndexPrice(index_price)),
            Err(e) => log::error!("Error parsing Lighter index price: {e}"),
        }

        match parse_ws_funding_rate_update(stats, instrument.value(), timestamp, ts_init) {
            Ok(funding_rate) => messages.push(NautilusWsMessage::FundingRate(funding_rate)),
            Err(e) => log::error!("Error parsing Lighter funding rate: {e}"),
        }

        messages
    }

    fn handle_spot_market_stats(
        &self,
        payload: &super::messages::LighterSpotMarketStatsPayload,
        timestamp: u64,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        match payload {
            super::messages::LighterSpotMarketStatsPayload::All(stats) => ordered_markets(stats)
                .filter_map(|(_, stats)| {
                    self.handle_one_spot_market_stats(stats, timestamp, ts_init)
                })
                .collect(),
            super::messages::LighterSpotMarketStatsPayload::One(stats) => self
                .handle_one_spot_market_stats(stats, timestamp, ts_init)
                .into_iter()
                .collect(),
        }
    }

    fn handle_one_spot_market_stats(
        &self,
        stats: &super::messages::LighterSpotMarketStats,
        timestamp: u64,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let Some(instrument) = self.instruments.get(&stats.market_id) else {
            log::debug!(
                "No instrument cached for Lighter spot_market_stats market_id={}",
                stats.market_id,
            );
            return None;
        };

        match parse_ws_spot_index_price_update(stats, instrument.value(), timestamp, ts_init) {
            Ok(index_price) => Some(NautilusWsMessage::IndexPrice(index_price)),
            Err(e) => {
                log::error!("Error parsing Lighter spot index price: {e}");
                None
            }
        }
    }

    fn handle_binary_option_market_stats(
        &self,
        payload: &LighterBinaryOptionMarketStatsPayload,
        timestamp_ms: u64,
    ) -> Vec<NautilusWsMessage> {
        match payload {
            LighterBinaryOptionMarketStatsPayload::All(stats) => ordered_markets(stats)
                .map(|(_, stats)| NautilusWsMessage::BinaryOptionMarketStats {
                    stats: Box::new(stats.clone()),
                    timestamp_ms,
                })
                .collect(),
            LighterBinaryOptionMarketStatsPayload::One(stats) => {
                vec![NautilusWsMessage::BinaryOptionMarketStats {
                    stats: stats.clone(),
                    timestamp_ms,
                }]
            }
        }
    }

    fn handle_candles(
        &mut self,
        channel: Ustr,
        candles: &[LighterWsCandle],
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        let Some((market_index, resolution)) =
            candle_market_and_resolution_from_topic(channel.as_str())
        else {
            log::warn!("Lighter candle frame with unparsable channel `{channel}`");
            return Vec::new();
        };

        let Some(instrument) = self.instruments.get(&market_index) else {
            log::debug!("No instrument cached for Lighter candle market_index={market_index}");
            return Vec::new();
        };

        if matches!(instrument.value(), InstrumentAny::BinaryOption(_)) {
            log::debug!(
                "Skipping Lighter candle frame for binary option market_index={market_index}",
            );
            return Vec::new();
        }

        let key = (market_index, resolution);
        let mut emitted = Vec::new();

        for candle in candles {
            let previous = self.last_candles.get(&key).cloned();
            match previous {
                None => {}
                Some(prev) if candle.t > prev.t => {
                    // `t` advanced; previous candle is closed.
                    match parse_ws_bar(instrument.value(), &prev, resolution, ts_init) {
                        Ok(bar) => emitted.push(NautilusWsMessage::Bar(bar)),
                        Err(e) => log::error!("Error parsing Lighter candle bar: {e}"),
                    }
                }
                Some(prev) if candle.t < prev.t => continue,
                Some(_) => {}
            }

            self.last_candles.insert(key, candle.clone());
        }

        emitted
    }

    fn collect_account_orders(
        &self,
        orders_by_market: &AHashMap<Ustr, Vec<LighterOrder>>,
    ) -> Vec<LighterOrder> {
        let mut collected = Vec::new();

        for (_, orders) in ordered_markets(orders_by_market) {
            for order in orders {
                let is_bo_order = is_bo_market_kind(order.market_kind.as_deref());
                if !self.instruments.contains_key(&order.market_index) && !is_bo_order {
                    log::debug!(
                        "No instrument cached for Lighter order market_index={}",
                        order.market_index,
                    );
                    continue;
                }

                collected.push(order.clone());
            }
        }

        collected
    }

    fn handle_account_orders_snapshot(
        &self,
        orders_by_market: &AHashMap<Ustr, Vec<LighterOrder>>,
    ) -> Vec<NautilusWsMessage> {
        if self.exec_account.is_none() {
            log::debug!("Lighter account_orders snapshot skipped: no execution context set");
            return Vec::new();
        }

        let orders = self.collect_account_orders(orders_by_market);
        vec![NautilusWsMessage::AccountOrdersSnapshot(orders)]
    }

    fn handle_account_orders(
        &self,
        orders_by_market: &AHashMap<Ustr, Vec<LighterOrder>>,
    ) -> Vec<NautilusWsMessage> {
        if self.exec_account.is_none() {
            log::debug!("Lighter account_orders frame skipped: no execution context set");
            return Vec::new();
        }

        let reports: Vec<ExecutionReport> = self
            .collect_account_orders(orders_by_market)
            .into_iter()
            .map(ExecutionReport::Order)
            .collect();

        if reports.is_empty() {
            Vec::new()
        } else {
            vec![NautilusWsMessage::ExecutionReports(reports)]
        }
    }

    fn handle_account_trades_snapshot<'a>(
        &self,
        trades: impl IntoIterator<Item = &'a LighterTrade>,
    ) -> Vec<NautilusWsMessage> {
        let Some((_account_id, account_index)) = self.exec_account else {
            return Vec::new();
        };

        let reports: Vec<ExecutionReport> = trades
            .into_iter()
            .filter(|trade| {
                (trade.bid_account_id == account_index || trade.ask_account_id == account_index)
                    && trade.trade_type == LighterTradeType::MarketSettlement
                    && self.is_binary_option_trade_row(trade)
            })
            .cloned()
            .map(ExecutionReport::Settlement)
            .collect();

        if reports.is_empty() {
            Vec::new()
        } else {
            vec![NautilusWsMessage::ExecutionReports(reports)]
        }
    }

    fn is_binary_option_trade_row(&self, trade: &LighterTrade) -> bool {
        is_bo_market_kind(trade.market_kind.as_deref())
            || self
                .instruments
                .get(&trade.market_id)
                .as_deref()
                .is_some_and(|inst| matches!(inst, InstrumentAny::BinaryOption(_)))
    }

    fn handle_account_trades<'a>(
        &self,
        trades: impl IntoIterator<Item = &'a LighterTrade>,
    ) -> Vec<NautilusWsMessage> {
        let Some((_account_id, account_index)) = self.exec_account else {
            log::debug!("Lighter account_trades frame skipped: no execution context set");
            return Vec::new();
        };

        let mut reports = Vec::new();

        for trade in trades {
            // The venue shares the channel with crossed pairs the account is
            // not part of; gate the cheap account check at the handler so
            // unrelated traffic never reaches the execution consumer.
            if trade.bid_account_id != account_index && trade.ask_account_id != account_index {
                continue;
            }

            let is_bo_trade = is_bo_market_kind(trade.market_kind.as_deref());
            let cached_instrument = self.instruments.get(&trade.market_id);
            let is_bo_instrument = cached_instrument
                .as_deref()
                .is_some_and(|inst| matches!(inst, InstrumentAny::BinaryOption(_)));

            if trade.trade_type == LighterTradeType::MarketSettlement
                && (is_bo_trade || is_bo_instrument)
            {
                reports.push(ExecutionReport::Settlement(trade.clone()));
                continue;
            }

            if cached_instrument.is_none() {
                log::debug!(
                    "No instrument cached for Lighter account trade market_id={}",
                    trade.market_id,
                );
                continue;
            }

            reports.push(ExecutionReport::Fill(trade.clone()));
        }

        if reports.is_empty() {
            Vec::new()
        } else {
            vec![NautilusWsMessage::ExecutionReports(reports)]
        }
    }

    fn handle_account_positions(
        &self,
        positions: &AHashMap<Ustr, LighterPosition>,
        ts_init: UnixNanos,
        frame_type: PositionFrameType,
    ) -> Vec<NautilusWsMessage> {
        let Some((account_id, _)) = self.exec_account else {
            log::debug!("Lighter account_positions frame skipped: no execution context set");
            return Vec::new();
        };

        // Account transaction times stay on raw frames; reports use arrival time
        let ts_event = ts_init;

        let mut reports = Vec::new();
        let mut skipped_market_ids = Vec::new();
        let mut closed_market_ids = Vec::new();

        for (_, position) in ordered_markets(positions) {
            if position.position.is_zero() {
                if matches!(frame_type, PositionFrameType::Update) {
                    closed_market_ids.push(position.market_id);
                }

                continue;
            }

            let Some(instrument) = self.instruments.get(&position.market_id) else {
                log::debug!(
                    "No instrument cached for Lighter position market_id={}",
                    position.market_id,
                );

                skipped_market_ids.push(position.market_id);
                continue;
            };

            match parse_ws_position_status_report(
                position,
                instrument.value(),
                account_id,
                ts_event,
                ts_init,
            ) {
                Ok(report) => reports.push(report),
                Err(e) => {
                    skipped_market_ids.push(position.market_id);
                    log::error!("Error parsing Lighter position status report: {e}");
                }
            }
        }

        match frame_type {
            PositionFrameType::Snapshot => {
                // Emit even when empty: signals the last position closed.
                vec![NautilusWsMessage::PositionSnapshot {
                    reports,
                    skipped_market_ids,
                }]
            }
            PositionFrameType::Update => vec![NautilusWsMessage::PositionUpdate {
                reports,
                closed_market_ids,
                skipped_market_ids,
            }],
        }
    }

    fn handle_account_bo_positions(
        &self,
        bo_positions: Option<
            &LighterBinaryOptionPositions<AHashMap<Ustr, LighterBinaryOptionPosition>>,
        >,
        ts_init: UnixNanos,
        frame_type: PositionFrameType,
    ) -> Option<NautilusWsMessage> {
        let (account_id, _) = self.exec_account?;
        let is_snapshot = matches!(frame_type, PositionFrameType::Snapshot);

        let map = match bo_positions? {
            LighterBinaryOptionPositions::Positions(map) => map,
            LighterBinaryOptionPositions::Malformed(_) => {
                log::warn!(
                    "Lighter account_all_positions returned malformed bo_positions; invalidating cached binary option position state",
                );
                return Some(NautilusWsMessage::BinaryOptionPositionMalformed { is_snapshot });
            }
        };

        if !is_snapshot && map.is_empty() {
            return None;
        }

        let mut batch = BoPositionBatch::with_capacity(map.len());
        for (key, position) in ordered_markets(map) {
            if !self.process_bo_position_entry(key, position, account_id, ts_init, &mut batch) {
                return Some(NautilusWsMessage::BinaryOptionPositionMalformed { is_snapshot });
            }
        }

        Some(batch.into_message(is_snapshot))
    }

    fn process_bo_position_entry(
        &self,
        key: &Ustr,
        position: &LighterBinaryOptionPosition,
        account_id: AccountId,
        ts_init: UnixNanos,
        batch: &mut BoPositionBatch,
    ) -> bool {
        let key_market_id = key.as_str().parse::<i64>().ok();
        if position.market_id <= 0 || key_market_id != Some(position.market_id) {
            log::warn!(
                "Lighter account_all_positions returned mismatched binary option key `{key}` for market_id={}",
                position.market_id,
            );
            return false;
        }

        if position.size < Decimal::ZERO || position.entry_quote < Decimal::ZERO {
            log::error!(
                "Invalid Lighter binary option position values for market_id={}: size={}, entry_quote={}",
                position.market_id,
                position.size,
                position.entry_quote,
            );
            batch.skipped_market_ids.push(position.market_id);
            return true;
        }

        if position.size.is_zero() {
            if let Some(instrument) = self.instruments.get(&position.market_id)
                && !matches!(instrument.value(), InstrumentAny::BinaryOption(_))
            {
                log::error!(
                    "Ignoring zero binary option position for non-binary-option instrument (market_id={})",
                    position.market_id,
                );
                batch.skipped_market_ids.push(position.market_id);
                return true;
            }

            batch.positions.push(position.clone());
            batch.closed_market_ids.push(position.market_id);
            return true;
        }

        let Some(instrument) = self.instruments.get(&position.market_id) else {
            log::debug!(
                "No instrument cached for Lighter binary option position market_id={}",
                position.market_id,
            );
            batch.skipped_market_ids.push(position.market_id);
            batch.positions.push(position.clone());
            return true;
        };

        match parse_ws_binary_option_position_status_report(
            position,
            instrument.value(),
            account_id,
            ts_init,
            ts_init,
        ) {
            Ok(report) => {
                batch.reports.push(report);
                batch.positions.push(position.clone());
            }
            Err(e) => {
                batch.skipped_market_ids.push(position.market_id);
                log::error!("Error parsing Lighter binary option position status report: {e}");
            }
        }

        true
    }

    fn handle_account_assets(
        &mut self,
        assets: &AHashMap<Ustr, LighterAsset>,
        timestamp_ms: u64,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        self.reconcile_account_state("account_assets", timestamp_ms, ts_init, |reconciler| {
            reconciler.update_assets(assets);
        })
    }

    fn handle_user_stats(
        &mut self,
        stats: &LighterUserStats,
        timestamp_ms: u64,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        self.reconcile_account_state("user_stats", timestamp_ms, ts_init, |reconciler| {
            reconciler.update_user_stats(stats);
        })
    }

    fn reconcile_account_state(
        &mut self,
        stream: &str,
        timestamp_ms: u64,
        ts_init: UnixNanos,
        update: impl FnOnce(&mut LighterAccountStateReconciler),
    ) -> Vec<NautilusWsMessage> {
        let Some((account_id, _)) = self.exec_account else {
            log::debug!("Lighter {stream} frame skipped: no execution context set");
            return Vec::new();
        };

        let ts_event = match parse_millis_to_nanos(timestamp_ms) {
            Ok(ts) => ts,
            Err(e) => {
                log::error!("Invalid Lighter {stream} timestamp {timestamp_ms}: {e}");
                return Vec::new();
            }
        };

        update(&mut self.account_state_reconciler);
        self.emit_unified_account_state(account_id, ts_event, ts_init)
    }

    async fn handle_command(
        &mut self,
        cmd: HandlerCommand,
    ) -> ControlFlow<(), Option<NautilusWsMessage>> {
        match cmd {
            HandlerCommand::SetClient(client) => {
                log::debug!("Setting WebSocket client in Lighter handler");
                self.inner = Some(Arc::new(client));
            }
            HandlerCommand::Disconnect => {
                log::debug!("Lighter handler received disconnect");

                if let Some(ref client) = self.inner {
                    client.disconnect().await;
                }

                self.signal.store(true, Ordering::SeqCst);
                return ControlFlow::Break(());
            }
            HandlerCommand::Subscribe {
                channel,
                auth,
                response_tx,
            } => {
                // A subscribe without a waiter can arrive after the last book consumer leaves
                let orphaned_book = match channel {
                    LighterWsChannel::OrderBook(market_index)
                        if response_tx.is_none()
                            && !self.order_book_stream_is_referenced(market_index) =>
                    {
                        Some(market_index)
                    }
                    _ => None,
                };

                match orphaned_book {
                    Some(market_index) if self.book_subscribe_has_started(market_index) => {
                        self.unsubscribe(channel).await;
                    }
                    Some(_) => {}
                    None => self.queue_subscribe(channel, auth, response_tx),
                }
            }
            HandlerCommand::Unsubscribe { channel } => self.unsubscribe(channel).await,
            HandlerCommand::RecoverBook {
                market_index,
                cancel,
                gate,
                completion,
            } => {
                self.queue_book_replacement(
                    market_index,
                    BookWrite {
                        cancel,
                        gate,
                        completion,
                    },
                );
            }
            HandlerCommand::InitializeInstruments(instruments) => {
                self.instruments.clear();

                for (market_index, inst) in instruments {
                    self.instruments.insert(market_index, inst);
                }
            }
            HandlerCommand::UpdateInstrument {
                market_index,
                instrument,
            } => {
                self.instruments.insert(market_index, instrument);
            }
            HandlerCommand::SetBookDeltasSub {
                market_index,
                subscribed,
            } => {
                return ControlFlow::Continue(self.update_book_subscription(
                    market_index,
                    subscribed,
                    false,
                ));
            }
            HandlerCommand::SetDepthSub {
                market_index,
                subscribed,
            } => {
                return ControlFlow::Continue(self.update_book_subscription(
                    market_index,
                    subscribed,
                    true,
                ));
            }
            HandlerCommand::SetExecutionContext {
                account_id,
                account_index,
            } => {
                self.exec_account = Some((account_id, account_index));
            }
            HandlerCommand::SendTxBatch {
                data,
                connection_epoch,
                response_tx,
            } => {
                let result = match serde_json::to_string(&LighterWsRequest::SendTxBatch { data }) {
                    Ok(payload) => self.send_once(payload, connection_epoch).await,
                    Err(e) => Err(LighterWsError::Client(format!(
                        "failed to serialize Lighter sendTxBatch: {e}"
                    ))),
                };

                let _ = response_tx.send(result);
            }
            HandlerCommand::SendTx {
                id,
                tx_type,
                tx_info,
                connection_epoch,
                response_tx,
            } => {
                let result = self
                    .dispatch_send_tx(id, tx_type, tx_info, connection_epoch)
                    .await;

                if response_tx.send(result).is_err() {
                    log::debug!("Lighter sendTx result receiver dropped");
                }
            }
        }

        ControlFlow::Continue(None)
    }

    fn update_book_subscription(
        &mut self,
        market_index: i64,
        subscribed: bool,
        is_depth: bool,
    ) -> Option<NautilusWsMessage> {
        let subs = if is_depth {
            &mut self.book.depth_subs
        } else {
            &mut self.book.delta_subs
        };

        if !subscribed {
            subs.remove(&market_index);
            self.cancel_orphaned_book_recovery(market_index);
            return None;
        }

        if !subs.insert(market_index) {
            return None;
        }

        let instrument = self.instruments.get(&market_index)?;
        let ts_init = self.clock.get_time_ns();

        if is_depth {
            self.book.emit_cached_order_book_depth_snapshot(
                market_index,
                instrument.value(),
                ts_init,
            )
        } else {
            self.book.emit_cached_order_book_deltas_snapshot(
                market_index,
                instrument.value(),
                ts_init,
            )
        }
    }

    fn handle_text_message(
        &mut self,
        connection_epoch: u64,
        text: &str,
    ) -> Option<NautilusWsMessage> {
        if text == RECONNECTED {
            return Some(self.handle_reconnected_sentinel(connection_epoch));
        }

        let ts_init = self.clock.get_time_ns();
        let header = serde_json::from_str::<LighterWsFrameHeader<'_>>(text).ok();
        let subscribed_topic = header
            .as_ref()
            .and_then(|h| h.kind.starts_with("subscribed/").then_some(h.channel?));

        if header.as_ref().is_some_and(|h| {
            matches!(
                h.kind,
                "subscribed/bo_market_stats" | "update/bo_market_stats"
            )
        }) && let Ok(frame) = serde_json::from_str::<LighterBinaryOptionMarketStatsFrame>(text)
        {
            return self.handle_bo_market_stats_frame(&frame, subscribed_topic, connection_epoch);
        }

        if let Ok(frame) = serde_json::from_str::<LighterWsFrame>(text) {
            return self.handle_typed_frame(
                frame,
                text,
                subscribed_topic,
                connection_epoch,
                ts_init,
            );
        }

        self.handle_untyped_text(text, subscribed_topic, connection_epoch)
    }

    fn handle_reconnected_sentinel(&mut self, connection_epoch: u64) -> NautilusWsMessage {
        log::debug!("Received Lighter WebSocket RECONNECTED sentinel");
        self.observed_epoch = connection_epoch;
        self.book.reset_on_reconnect();
        // Resubscribe replays a fresh `subscribed/candle`; pre-disconnect cache is stale.
        self.last_candles.clear();
        // The new socket starts with zero inflight and restore_subscriptions
        // re-queues every topic. Retire stale generations before accepting
        // replay commands so late work cannot complete a replacement attempt.
        self.reset_subscription_attempts_after_reconnect();
        self.account_state_reconciler.reset();
        NautilusWsMessage::Reconnected { connection_epoch }
    }

    fn handle_bo_market_stats_frame(
        &mut self,
        frame: &LighterBinaryOptionMarketStatsFrame,
        subscribed_topic: Option<&str>,
        connection_epoch: u64,
    ) -> Option<NautilusWsMessage> {
        if let Some(topic) = subscribed_topic
            && !self.complete_typed_subscription(topic, connection_epoch)
        {
            return None;
        }

        let messages =
            self.handle_binary_option_market_stats(&frame.bo_market_stats, frame.timestamp);
        self.dispatch_results(messages)
    }

    fn handle_typed_frame(
        &mut self,
        frame: LighterWsFrame,
        text: &str,
        subscribed_topic: Option<&str>,
        connection_epoch: u64,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        if let LighterWsFrame::Shutdown { close_in_ms } = frame {
            if let Some(ws_client) = &self.inner
                && ws_client.connection_epoch() == connection_epoch
                && ws_client.request_reconnect()
            {
                log::info!("Lighter server shutdown in {close_in_ms} ms, reconnect requested");
            }

            return None;
        }

        if let Some(topic) = subscribed_topic
            && !self.complete_typed_subscription(topic, connection_epoch)
        {
            return None;
        }

        let messages = self
            .route_frame(frame, text, ts_init)
            .into_iter()
            .map(|msg| msg.with_connection_epoch(connection_epoch))
            .collect();
        self.dispatch_results(messages)
    }

    fn handle_untyped_text(
        &mut self,
        text: &str,
        subscribed_topic: Option<&str>,
        connection_epoch: u64,
    ) -> Option<NautilusWsMessage> {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            log::warn!("Lighter WS non-JSON text: {text}");
            return None;
        };

        // The venue acknowledged the subscription even though the snapshot body is unparsable.
        // Complete from the header so subscribers never hang on a malformed confirmation frame.
        if let Some(topic) = subscribed_topic {
            self.complete_typed_subscription(topic, connection_epoch);
        }

        let (matched, msg) = if connection_epoch < self.observed_epoch {
            parse_replaced_connection_value(&value)
        } else {
            self.handle_control_value(&value)
        };

        if let Some(first) = msg {
            return Some(first.with_connection_epoch(connection_epoch));
        }

        if !matched {
            // Neither a typed frame nor a recognized control type. Surface raw so venue
            // errors (bad signature, margin rejection, ...) don't drop silently.
            log::warn!("Lighter WS unparsed frame: {value}");
            return Some(NautilusWsMessage::Raw(value));
        }

        None
    }

    /// Asks the reconciler for a merged [`AccountState`] and wraps it as a
    /// `NautilusWsMessage`. Returns an empty vec when the second stream
    /// hasn't arrived yet; the `AccountStreamFirstFrame` marker still gets
    /// pushed by the caller so the startup gate progresses.
    fn emit_unified_account_state(
        &self,
        account_id: AccountId,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Vec<NautilusWsMessage> {
        match self
            .account_state_reconciler
            .build_state(account_id, ts_event, ts_init)
        {
            Some(Ok(state)) => vec![NautilusWsMessage::AccountState(Box::new(state))],
            Some(Err(e)) => {
                log::error!("Error building unified Lighter account state: {e}");
                Vec::new()
            }
            None => Vec::new(),
        }
    }
}

struct BoPositionBatch {
    reports: Vec<PositionStatusReport>,
    positions: Vec<LighterBinaryOptionPosition>,
    closed_market_ids: Vec<i64>,
    skipped_market_ids: Vec<i64>,
}

impl BoPositionBatch {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            reports: Vec::with_capacity(capacity),
            positions: Vec::with_capacity(capacity),
            closed_market_ids: Vec::new(),
            skipped_market_ids: Vec::new(),
        }
    }

    fn into_message(self, is_snapshot: bool) -> NautilusWsMessage {
        if is_snapshot {
            NautilusWsMessage::BinaryOptionPositionSnapshot {
                reports: self.reports,
                positions: self.positions,
                closed_market_ids: self.closed_market_ids,
                skipped_market_ids: self.skipped_market_ids,
            }
        } else {
            NautilusWsMessage::BinaryOptionPositionUpdate {
                reports: self.reports,
                positions: self.positions,
                closed_market_ids: self.closed_market_ids,
                skipped_market_ids: self.skipped_market_ids,
            }
        }
    }
}

#[derive(Clone, Copy)]
enum PositionFrameType {
    Snapshot,
    Update,
}

fn ordered_markets<T>(markets: &AHashMap<Ustr, T>) -> impl Iterator<Item = (&Ustr, &T)> {
    let mut entries: Vec<_> = markets.iter().collect();
    entries.sort_unstable_by_key(|(key, _)| **key);
    entries.into_iter()
}

fn raw_message(text: &str) -> Vec<NautilusWsMessage> {
    match serde_json::from_str(text) {
        Ok(value) => vec![NautilusWsMessage::Raw(value)],
        Err(e) => {
            log::error!("Failed to forward raw Lighter WS frame: {e}");
            Vec::new()
        }
    }
}

// Codes outside the transaction range (e.g. 30003 "Already Subscribed")
// would falsely reject a live order; see `LIGHTER_ERROR_CODE_TX_RANGE`.
fn is_sendtx_error_code(code: Option<u64>) -> bool {
    code.is_some_and(|c| LIGHTER_ERROR_CODE_TX_RANGE.contains(&c))
}

fn already_subscribed_error(value: &serde_json::Value) -> Option<&serde_json::Value> {
    if value.get("code").and_then(|code| code.as_u64())
        == Some(LIGHTER_ERROR_CODE_ALREADY_SUBSCRIBED)
    {
        Some(value)
    } else {
        value.get("error").filter(|e| {
            e.get("code").and_then(|code| code.as_u64())
                == Some(LIGHTER_ERROR_CODE_ALREADY_SUBSCRIBED)
        })
    }
}

fn not_subscribed_topic(value: &serde_json::Value) -> Option<&str> {
    value
        .get("error")
        .unwrap_or(value)
        .get("message")
        .and_then(serde_json::Value::as_str)
        .and_then(|message| message.strip_prefix("Not Subscribed to : "))
}

fn subscription_error_code(value: &serde_json::Value) -> Option<u64> {
    value
        .get("code")
        .and_then(|code| code.as_u64())
        .or_else(|| {
            value
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(|code| code.as_u64())
        })
}

// Takes no handler, so that a late answer cannot change a subscription on the current connection
fn parse_replaced_connection_value(value: &serde_json::Value) -> (bool, Option<NautilusWsMessage>) {
    if let Some(answer) = parse_transaction_answer(value) {
        return answer;
    }

    // Logs the code alone, because an answer to an authenticated subscribe can echo its token
    if control_type(value) != CTRL_TYPE_SEND_TX
        && let Some(code) = subscription_error_code(value)
        && !is_sendtx_error_code(Some(code))
    {
        log::warn!("Ignoring Lighter error from a replaced connection (code={code})");
        return (true, None);
    }

    parse_control_value(value)
}

fn control_type(value: &serde_json::Value) -> &str {
    value.get("type").and_then(|v| v.as_str()).unwrap_or("")
}

// Returns `None` unless the frame names a transaction or batch that this client sent
fn parse_transaction_answer(
    value: &serde_json::Value,
) -> Option<(bool, Option<NautilusWsMessage>)> {
    let kind = control_type(value);
    let id = value.get("id").and_then(|v| v.as_str());
    if kind == CTRL_TYPE_SEND_TX_BATCH || id.is_some_and(|id| id.starts_with(TX_BATCH_ID_PREFIX)) {
        return Some((true, parse_send_tx_batch_response(value, id)));
    }

    // A rejection that echoes a sendTx request ID names the signed transaction.
    // A nested error must carry a failure code: successful ACKs can include `error: null`.
    // Resolve either error shape before applying the subscription and bare-error filters.
    let is_failure = |body: &serde_json::Value| {
        body.get("code")
            .and_then(serde_json::Value::as_i64)
            .is_some_and(|code| code != 200)
    };

    let named_error = value
        .get("error")
        .filter(|body| is_failure(body))
        .or_else(|| (kind == CTRL_TYPE_ERROR && is_failure(value)).then_some(value));

    if let Some(error) = named_error
        && let Some(tx_hash) = request_tx_hash(value)
    {
        if error.get("code").and_then(|v| v.as_u64())
            == Some(LIGHTER_ERROR_CODE_INTEGRATOR_NOT_APPROVED)
        {
            log_integrator_not_approved();
        }

        return Some((
            true,
            Some(send_tx_rejected_from_error_body(
                error,
                SendTxRejectionSource::Ack,
                Some(tx_hash),
            )),
        ));
    }

    None
}

fn parse_control_value(value: &serde_json::Value) -> (bool, Option<NautilusWsMessage>) {
    let kind = control_type(value);
    match kind {
        CTRL_TYPE_CONNECTED => {
            log::debug!("Lighter WebSocket handshake complete");
            (true, None)
        }
        CTRL_TYPE_PING | CTRL_TYPE_PONG | CTRL_TYPE_SUBSCRIBED | CTRL_TYPE_UNSUBSCRIBED => {
            (true, None)
        }
        CTRL_TYPE_SEND_TX => (true, parse_send_tx_response(value)),
        _ => handle_bare_control_error(kind, value),
    }
}

fn parse_send_tx_batch_response(
    value: &serde_json::Value,
    id: Option<&str>,
) -> Option<NautilusWsMessage> {
    let body = value.get("error").unwrap_or(value);
    let code = body.get("code").and_then(|v| v.as_i64());

    let (Some(id), Some(code)) = (id, code) else {
        log::warn!("Ignoring malformed Lighter sendTxBatch response");
        return None;
    };

    Some(NautilusWsMessage::SendTxBatchResult {
        connection_epoch: 0,
        id: id.to_string(),
        code,
        message: body
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("batch rejected")
            .to_string(),
        tx_hashes: value
            .get("tx_hash")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        metadata: SendTxResponseMetadata::from_json(value),
    })
}

fn parse_send_tx_response(value: &serde_json::Value) -> Option<NautilusWsMessage> {
    let code = value.get("code").and_then(|v| v.as_u64());
    match code {
        Some(200) => {
            log::debug!("Lighter WebSocket sendTx ack: {value}");

            Some(NautilusWsMessage::SendTxAck {
                connection_epoch: 0,
                tx_hash: response_tx_hash(value),
                code: 200,
                metadata: SendTxResponseMetadata::from_json(value),
            })
        }
        Some(code) => {
            if code == LIGHTER_ERROR_CODE_INTEGRATOR_NOT_APPROVED {
                log_integrator_not_approved();
            }

            Some(send_tx_rejected_from_error_body(
                value,
                SendTxRejectionSource::Ack,
                response_tx_hash(value),
            ))
        }
        None => {
            log::warn!("Ignoring malformed Lighter sendTx response without numeric code: {value}",);
            None
        }
    }
}

fn handle_bare_control_error(
    kind: &str,
    value: &serde_json::Value,
) -> (bool, Option<NautilusWsMessage>) {
    let top_level = kind == CTRL_TYPE_ERROR;
    let error = if top_level {
        Some(value)
    } else {
        value.get("error")
    };

    let Some(error) = error else {
        return (false, None);
    };

    let code = error.get("code").and_then(|v| v.as_u64());
    if code == Some(LIGHTER_ERROR_CODE_INTEGRATOR_NOT_APPROVED) {
        log_integrator_not_approved();
    } else {
        log::warn!("Lighter WebSocket error frame: {value}");
    }

    let rejected = is_sendtx_error_code(code).then(|| {
        let tx_hash = if top_level {
            response_tx_hash(value)
        } else {
            None
        };

        send_tx_rejected_from_error_body(error, SendTxRejectionSource::BareError, tx_hash)
    });

    (true, rejected)
}

fn send_tx_rejected_from_error_body(
    error: &serde_json::Value,
    source: SendTxRejectionSource,
    tx_hash: Option<String>,
) -> NautilusWsMessage {
    let code = error.get("code").and_then(|v| v.as_i64());
    let message = error
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    NautilusWsMessage::SendTxRejected {
        connection_epoch: 0,
        source,
        code,
        message,
        tx_hash,
    }
}

// The transaction hash a sendTx response names: its `tx_hash`, or the hash in
// our request ID, which the venue echoes in every response to the request.
fn response_tx_hash(value: &serde_json::Value) -> Option<String> {
    value
        .get("tx_hash")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| request_tx_hash(value))
}

fn request_tx_hash(value: &serde_json::Value) -> Option<String> {
    value
        .get("id")
        .and_then(|v| v.as_str())
        .and_then(|id| id.strip_prefix(TX_ID_PREFIX))
        .map(str::to_string)
}

fn log_integrator_not_approved() {
    log::error!(
        "Lighter venue rejected with code {LIGHTER_ERROR_CODE_INTEGRATOR_NOT_APPROVED} \
         'integrator is not approved'.\n\
         Tagged orders require Nautilus integrator approval. \
         See: {LIGHTER_INTEGRATOR_APPROVAL_DOCS_URL}",
    );
}

fn market_index_from_topic(topic: &str) -> Option<i64> {
    let (_, rest) = topic.split_once(':')?;
    rest.parse::<i64>().ok()
}

fn candle_market_and_resolution_from_topic(topic: &str) -> Option<(i64, LighterCandleResolution)> {
    let (channel, rest) = topic.split_once(':')?;
    if LighterWsChannelKind::from_wire_str(channel) != Some(LighterWsChannelKind::Candle) {
        return None;
    }

    let (market, res) = rest.split_once(':')?;
    let market_index = market.parse::<i64>().ok()?;
    let resolution = res.parse::<LighterCandleResolution>().ok()?;
    Some((market_index, resolution))
}

fn is_bo_market_kind(market_kind: Option<&str>) -> bool {
    market_kind.is_some_and(|kind| kind.eq_ignore_ascii_case("bo"))
}

fn topic_id_for_channel(topic: &str, expected: LighterWsChannelKind) -> Option<i64> {
    let (channel, rest) = topic.split_once(':')?;
    if LighterWsChannelKind::from_wire_str(channel) != Some(expected) {
        return None;
    }

    rest.parse::<i64>().ok()
}

fn order_book_market_index_from_topic(topic: &str) -> Option<i64> {
    topic_id_for_channel(topic, LighterWsChannelKind::OrderBook)
}

fn binary_option_market_stats_id_from_topic(topic: &str) -> Option<i64> {
    topic_id_for_channel(topic, LighterWsChannelKind::BinaryOptionMarketStats)
}

// Sends once, because the writer can still send a payload after the caller stops waiting for it
pub(crate) async fn send_on_connection(
    client: &WebSocketClient,
    payload: SecretString,
    observed_epoch: u64,
) -> Result<(), LighterWsError> {
    let dropped = async {
        while !is_connection_dropped(client, observed_epoch) {
            time::sleep(CONNECTION_CHECK_INTERVAL).await;
        }
    };

    let send = async {
        client
            .send_text_on_connection(
                payload.expose_secret().to_owned(),
                Some(LIGHTER_WS_MESSAGE_RATE_LIMIT_KEY.as_slice()),
                observed_epoch,
            )
            .await
    };

    tokio::select! {
        biased;
        () = dropped => Err(LighterWsError::Transport(SendError::ConnectionChanged)),
        result = send => result.map_err(LighterWsError::Transport),
    }
}

fn is_connection_dropped(client: &WebSocketClient, observed_epoch: u64) -> bool {
    client.is_reconnecting() || client.connection_epoch() != observed_epoch
}

// A reconnect follows each of these and sends every current subscribe again
fn is_socket_drop_error(error: &LighterWsError) -> bool {
    matches!(
        error,
        LighterWsError::Transport(
            SendError::ConnectionChanged | SendError::BrokenPipe(_) | SendError::WriteTimeout
        )
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::{FutureExt, SinkExt};
    use log::{Level, LevelFilter, Log, Metadata, Record};
    use nautilus_common::testing::wait_until_async;
    use nautilus_live::book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS;
    use nautilus_model::{
        enums::{AccountType, AssetClass, BookAction, RecordFlag},
        identifiers::{InstrumentId, Symbol, Venue},
        instruments::{BinaryOption, CryptoPerpetual, CurrencyPair},
        types::{Currency, Money, Price, Quantity},
    };
    use nautilus_network::{
        ratelimiter::quota::Quota,
        websocket::{WebSocketConfig, channel_epoch_message_handler},
    };
    use parking_lot::Mutex;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde_json::json;

    use super::*;
    use crate::{
        common::enums::{LighterCandleResolution, LighterTxStatus, LighterTxType},
        websocket::messages::{LighterMarketSelection, LighterWsCandle, LighterWsChannel},
    };

    impl FeedHandler {
        fn new(
            signal: Arc<AtomicBool>,
            cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
            raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
            out_tx: tokio::sync::mpsc::UnboundedSender<NautilusWsMessage>,
            subscriptions: SubscriptionState,
        ) -> Self {
            Self::new_with_settlement_currency(
                signal,
                cmd_rx,
                raw_rx,
                out_tx,
                subscriptions,
                Currency::get_or_create_crypto("USDC"),
                Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
            )
        }
    }

    const SECRET_MARKER: &str = "426426426";

    struct OutboundLogCapture {
        messages: Mutex<Vec<String>>,
    }

    static OUTBOUND_LOG_CAPTURE: OutboundLogCapture = OutboundLogCapture {
        messages: Mutex::new(Vec::new()),
    };

    impl OutboundLogCapture {
        fn clear(&self) {
            self.messages.lock().clear();
        }

        fn messages(&self) -> Vec<String> {
            self.messages.lock().clone()
        }
    }

    impl Log for OutboundLogCapture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            matches!(metadata.level(), Level::Debug | Level::Warn)
                && metadata.target() == "nautilus_lighter::websocket::handler"
        }

        fn log(&self, record: &Record<'_>) {
            if self.enabled(record.metadata()) {
                let message = record.args().to_string();
                if (record.level() == Level::Debug
                    && message.starts_with("Sending Lighter unsubscribe"))
                    || (record.level() == Level::Warn
                        && (message.starts_with("Lighter subscribe error")
                            || message.starts_with("Lighter WebSocket error frame")
                            || message.starts_with("Lighter WebSocket in-flight limit")
                            || message.starts_with("Ignoring Lighter error")))
                {
                    self.messages.lock().push(message);
                }
            }
        }

        fn flush(&self) {}
    }

    const WS_ACCOUNT_ORDERS_UPDATE: &str =
        include_str!("../../test_data/ws_account_orders_update.json");
    const WS_ACCOUNT_ALL_TRADES_UPDATE: &str =
        include_str!("../../test_data/ws_account_all_trades_update.json");
    const WS_ACCOUNT_ALL_POSITIONS_UPDATE: &str =
        include_str!("../../test_data/ws_account_all_positions_update.json");
    const WS_ACCOUNT_ALL_ASSETS_UPDATE: &str =
        include_str!("../../test_data/ws_account_all_assets_update.json");
    const WS_USER_STATS_UPDATE: &str = include_str!("../../test_data/ws_user_stats_update.json");
    const WS_ACCOUNT_ALL_ASSETS_WITH_POSITION: &str =
        include_str!("../../test_data/ws_account_all_assets_with_position.json");
    const WS_USER_STATS_WITH_POSITION: &str =
        include_str!("../../test_data/ws_user_stats_with_position.json");
    const WS_MARKET_STATS_UPDATE_SINGLE: &str =
        include_str!("../../test_data/ws_market_stats_update_single.json");
    const WS_MARKET_STATS_UPDATE_ALL: &str =
        include_str!("../../test_data/ws_market_stats_update_all.json");
    const WS_SPOT_MARKET_STATS_UPDATE_SINGLE: &str =
        include_str!("../../test_data/ws_spot_market_stats_update_single.json");
    const WS_SPOT_MARKET_STATS_UPDATE_ALL: &str =
        include_str!("../../test_data/ws_spot_market_stats_update_all.json");
    const WS_CANDLE_SUBSCRIBED: &str = include_str!("../../test_data/ws_candle_subscribed.json");
    const WS_SPOT_STATS_SUBSCRIBED_BAD_BODY: &str =
        include_str!("../../test_data/ws_spot_market_stats_subscribed_single_bad_body.json");
    const WS_BOOK_SUBSCRIBED_BAD_BODY: &str =
        include_str!("../../test_data/ws_order_book_subscribed_bad_body.json");
    const WS_SUBSCRIBE_FAILED: &str =
        include_str!("../../test_data/ws_order_book_subscribe_failed.json");
    const BOOK_SUBSCRIBE_REJECTION: &str =
        "client error: venue rejected the WebSocket subscribe with code 30012: order_book:0";

    fn handle_control_text(
        handler: &mut FeedHandler,
        text: &str,
    ) -> (bool, Option<NautilusWsMessage>) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return (false, None);
        };

        handler.handle_control_value(&value)
    }

    fn stub_eth_perp_instrument() -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new("ETH-PERP"), Venue::new("LIGHTER"));
        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("ETH-PERP"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(Currency::from("USDC"))
                .settlement_currency(Currency::from("USDC"))
                .is_inverse(false)
                .price_precision(2)
                .size_precision(4)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.0001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn stub_eth_spot_instrument() -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new("ETH-SPOT"), Venue::new("LIGHTER"));
        InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("ETH-SPOT"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(Currency::from("USDC"))
                .price_precision(2)
                .size_precision(4)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.0001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn make_handler_with_account() -> FeedHandler {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        handler.instruments.insert(0, stub_eth_perp_instrument());
        handler.exec_account = Some((AccountId::from("LIGHTER-1234"), 1234));
        handler
    }

    // A recovery past its retry budget keeps running, so a late snapshot still restores the book
    #[rstest]
    fn book_late_snapshot_completes_running_recovery() {
        let mut handler = make_handler_with_account();
        handler.book.delta_subs.insert(0);
        let frame: LighterWsFrame = serde_json::from_str(include_str!(
            "../../test_data/ws_order_book_subscribed.json"
        ))
        .unwrap();
        let recovery = handler.book.recovery.entry(0).or_default().claim().unwrap();
        handler.subscriptions.add_reference("order_book:0");
        assert!(recovery.begin_replacement());

        let during_write = handler.handle_frame(frame.clone(), UnixNanos::from(1));
        recovery.gate.open();
        let after_write = handler.handle_frame(frame, UnixNanos::from(2));

        assert!(during_write.is_empty());
        assert_eq!(after_write.len(), 1);
        assert!(recovery.is_accepted());
        assert!(handler.book.snapshots_seen.contains(&0));
    }

    #[rstest]
    #[case::unconfirmed_permanent(false, false, false)]
    #[case::closed_gate_permanent(true, false, false)]
    #[case::confirmed_permanent(true, true, false)]
    #[case::unconfirmed_retry(false, false, true)]
    #[case::closed_gate_retry(true, false, true)]
    #[case::confirmed_retry(true, true, true)]
    fn book_venue_rejection_requires_confirmed_write(
        #[case] confirmed: bool,
        #[case] gate_open: bool,
        #[case] retry: bool,
    ) {
        let mut handler = make_handler_with_account();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(0), None);
        let recovery = handler.book.recovery.entry(0).or_default().claim().unwrap();
        assert!(recovery.begin_replacement());

        if gate_open {
            recovery.gate.open();
        }

        if !confirmed {
            handler.book.expected.remove(&0);
        }

        if retry {
            handler.retry_inflight_subscriptions("venue rejection");
        } else {
            let value = serde_json::json!({"code": 30012, "channel": "order_book:0"});
            handler.handle_control_value(&value);
        }

        let rejected = confirmed && gate_open;
        assert_eq!(
            handler.inflight_subs.get(&topic),
            (!rejected).then_some(&generation)
        );
        assert!(!recovery.cancellation.is_cancelled());
        assert!(recovery.gate.lock().is_closed());

        match &*recovery.outcome.borrow() {
            BookRecoveryOutcome::Pending => assert!(!confirmed || !gate_open),
            BookRecoveryOutcome::Rejected(LighterWsError::Network(message)) => {
                assert!(confirmed && gate_open && retry);
                assert_eq!(message, "venue rejection");
            }
            BookRecoveryOutcome::Rejected(LighterWsError::Client(message)) => {
                assert!(confirmed && gate_open && !retry);
                assert_eq!(
                    message,
                    "venue rejected the WebSocket subscribe with code 30012"
                );
            }
            outcome => panic!("unexpected recovery outcome: {outcome:?}"),
        }
    }

    // A waiting subscriber owns a rejection and releases the stream; a replayed subscription
    // recovers instead of failing the book.
    #[rstest]
    #[case::waiting_subscriber(true)]
    #[case::replayed(false)]
    fn book_client_rejection_recovers_only_without_waiting_subscriber(#[case] waiting: bool) {
        let mut handler = make_handler_with_account();
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.cmd_tx = Some(cmd_tx);
        handler.book.delta_subs.insert(0);
        handler.subscriptions.add_reference("order_book:0");
        let (response, mut result) = tokio::sync::oneshot::channel();
        let (topic, generation) = mark_subscription_inflight(
            &mut handler,
            LighterWsChannel::OrderBook(0),
            waiting.then_some(response),
        );
        let initial = CancellationToken::new();
        handler.book.initial.insert(
            0,
            PendingSnapshot {
                deadline: None,
                cancel: initial.clone(),
                gate: SnapshotGate::default(),
            },
        );

        handler.reject_book_subscription(
            0,
            generation,
            LighterWsError::Client("invalid market".into()),
        );

        let recovering = handler
            .book
            .recovery
            .get(&0)
            .is_some_and(BookRecoveryState::is_running);

        if waiting {
            assert!(
                matches!(result.try_recv(), Ok(Err(message)) if message.contains("invalid market"))
            );
        } else {
            assert_eq!(
                result.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            );
        }

        assert_eq!(recovering, !waiting);
        assert_eq!(handler.book.work.len(), usize::from(!waiting));
        assert_eq!(handler.subscription_attempts.contains_key(&topic), !waiting);
        assert!(!handler.inflight_subs.contains_key(&topic));
        assert!(!handler.book.initial.contains_key(&0));
        assert!(initial.is_cancelled());
    }

    // A rejected replacement answers the subscriber still waiting on the initial subscribe, and
    // the recovery keeps its gate closed until the subscriber releases the book.
    #[rstest]
    #[case::response_txs(false)]
    #[case::pending_response_txs(true)]
    #[tokio::test]
    async fn book_client_rejection_during_recovery_answers_waiting_subscriber(
        #[case] pending: bool,
    ) {
        let (mut handler, _cmd_tx, mut result) =
            recovering_book_with_waiting_subscriber(false).await;
        let topic = Ustr::from("order_book:0");

        if pending {
            // Book subscribes carry no auth, so seed a waiter behind a pending auth change directly
            let attempt = handler.subscription_attempts.get_mut(&topic).unwrap();
            attempt.pending_auth = Some(SecretString::from("token"));
            attempt.pending_response_txs = std::mem::take(&mut attempt.response_txs);
        }

        let recovery = Arc::clone(handler.book.recovery[&0].current().unwrap());
        let gate_opened = !recovery.gate.lock().is_closed();
        let pending = result.try_recv();

        handle_control_text(&mut handler, WS_SUBSCRIBE_FAILED);

        assert!(gate_opened);
        assert_eq!(
            pending,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(
            result.try_recv(),
            Ok(Err(BOOK_SUBSCRIBE_REJECTION.to_string()))
        );
        assert!(!handler.subscription_attempts.contains_key(&topic));
        assert!(!handler.inflight_subs.contains_key(&topic));
        assert!(!handler.book.expected.contains_key(&0));
        assert!(recovery.is_running());
        assert!(recovery.gate.lock().is_closed());
        assert!(matches!(
            &*recovery.outcome.borrow(),
            BookRecoveryOutcome::Rejected(LighterWsError::Client(message))
                if message == "venue rejected the WebSocket subscribe with code 30012"
        ));
    }

    // The rejected subscriber's release ends the recovery unless another consumer still references
    // the book, whose next replacement then queues a fresh attempt; either way a late snapshot
    // cannot reopen the book.
    #[rstest]
    #[case::deltas_last_reference(false, false)]
    #[case::deltas_other_consumer(false, true)]
    #[case::depth_last_reference(true, false)]
    #[case::depth_other_consumer(true, true)]
    #[tokio::test]
    async fn book_rejected_subscriber_release_cancels_orphaned_recovery(
        #[case] depth: bool,
        #[case] other_consumer: bool,
    ) {
        let (mut handler, cmd_tx, mut result) =
            recovering_book_with_waiting_subscriber(depth).await;
        let topic = Ustr::from("order_book:0");

        if other_consumer {
            let other = if depth {
                &mut handler.book.delta_subs
            } else {
                &mut handler.book.depth_subs
            };

            other.insert(0);
            assert!(!handler.subscriptions.add_reference("order_book:0"));
        }

        let recovery = Arc::clone(handler.book.recovery[&0].current().unwrap());
        handle_control_text(&mut handler, WS_SUBSCRIBE_FAILED);
        let answer = result.try_recv();

        // Release as the rejected client does: drop the reference, then clear the consumer flag
        let released = handler.subscriptions.remove_reference("order_book:0");

        let release = if depth {
            HandlerCommand::SetDepthSub {
                market_index: 0,
                subscribed: false,
            }
        } else {
            HandlerCommand::SetBookDeltasSub {
                market_index: 0,
                subscribed: false,
            }
        };

        cmd_tx.send(release).unwrap();
        cmd_tx.send(HandlerCommand::Disconnect).unwrap();
        assert!(handler.next().await.is_none());

        let frame: LighterWsFrame = serde_json::from_str(include_str!(
            "../../test_data/ws_order_book_subscribed.json"
        ))
        .unwrap();
        let late = handler.handle_frame(frame, UnixNanos::from(1));
        let (completion, _completed) = tokio::sync::oneshot::channel();
        handler.queue_book_replacement(
            0,
            BookWrite {
                cancel: recovery.cancellation.child_token(),
                gate: recovery.gate.clone(),
                completion,
            },
        );

        let replacement = handler.subscription_attempts.get(&topic).map(|attempt| {
            (
                attempt.response_txs.len(),
                handler.pending_subs.contains(&(topic, attempt.generation)),
            )
        });

        assert_eq!(answer, Ok(Err(BOOK_SUBSCRIBE_REJECTION.to_string())));
        assert_eq!(released, !other_consumer);
        assert_eq!(recovery.is_running(), other_consumer);
        assert_eq!(handler.book.recovery.contains_key(&0), other_consumer);
        assert_eq!(handler.book.work.len(), usize::from(other_consumer));
        assert!(!recovery.is_accepted());
        assert!(recovery.gate.lock().is_closed());
        assert!(late.is_empty());
        assert!(!handler.book.snapshots_seen.contains(&0));
        assert_eq!(handler.book.writes.contains_key(&0), other_consumer);
        assert_eq!(replacement, other_consumer.then_some((0, true)));
    }

    // Rate limits the initial book subscribe, which starts a recovery, then confirms the
    // recovery's replacement write while the initial subscriber still waits.
    async fn recovering_book_with_waiting_subscriber(
        depth: bool,
    ) -> (
        FeedHandler,
        tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        tokio::sync::oneshot::Receiver<Result<(), String>>,
    ) {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        handler.set_command_sender(cmd_tx.clone());
        handler.instruments.insert(0, stub_eth_perp_instrument());

        if depth {
            handler.book.depth_subs.insert(0);
        } else {
            handler.book.delta_subs.insert(0);
        }

        handler.subscriptions.add_reference("order_book:0");
        let (response, result) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(0), Some(response));
        handle_control_text(
            &mut handler,
            r#"{"type":"error","code":30009,"message":"rate limit exceeded"}"#,
        );

        // The first attempt requests its replacement on the first poll
        assert!(handler.book.work.next().now_or_never().is_none());

        let Ok(HandlerCommand::RecoverBook {
            market_index,
            cancel,
            gate,
            completion,
        }) = handler.cmd_rx.try_recv()
        else {
            panic!("expected book replacement request");
        };

        handler.queue_book_replacement(
            market_index,
            BookWrite {
                cancel,
                gate,
                completion,
            },
        );

        handler.pump_pending_subscribes().await;

        // The send fails without a socket, so confirm the write as the connection would
        let Some(BookWorkResult::Sent {
            market_index,
            generation,
            cancel,
            write,
            ..
        }) = handler.book.work.next().await
        else {
            panic!("expected replacement send");
        };

        handler.complete_book_send(market_index, generation, cancel, write, Ok(0));

        (handler, cmd_tx, result)
    }

    // A failed replacement frees its slot during backoff so other subscriptions can proceed
    #[rstest]
    #[case::rejected(true)]
    #[case::send_failed(false)]
    #[tokio::test]
    async fn book_failed_replacement_releases_subscription_slot(#[case] rejected: bool) {
        let mut handler = make_handler_with_account();
        handler.book.delta_subs.insert(0);
        handler.subscriptions.add_reference("order_book:0");
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(0), None);

        for i in 0..SUBSCRIBE_INFLIGHT_MAX - 1 {
            handler
                .inflight_subs
                .insert(Ustr::from(format!("dummy:{i}").as_str()), i as u64 + 1);
        }

        handler.queue_subscribe(LighterWsChannel::OrderBook(1), None, None);
        let other = Ustr::from("order_book:1");
        handler.pump_pending_subscribes().await;
        let blocked = !handler.inflight_subs.contains_key(&other);
        let recovery = handler.book.recovery.entry(0).or_default().claim().unwrap();
        assert!(recovery.begin_replacement());
        recovery.gate.open();
        let (completion, completed) = tokio::sync::oneshot::channel();

        if rejected {
            handler.reject_book_subscription(
                0,
                generation,
                LighterWsError::Client("venue rejection".into()),
            );
        } else {
            handler.complete_book_send(
                0,
                generation,
                recovery.cancellation.child_token(),
                Some(BookWrite {
                    cancel: recovery.cancellation.child_token(),
                    gate: recovery.gate.clone(),
                    completion,
                }),
                Err(LighterWsError::Network("send failed".into())),
            );
        }

        handler.pump_pending_subscribes().await;

        assert!(blocked);
        assert!(!handler.inflight_subs.contains_key(&topic));
        assert!(handler.inflight_subs.contains_key(&other));
        assert_eq!(handler.inflight_subs.len(), SUBSCRIBE_INFLIGHT_MAX);
        assert!(recovery.is_running());

        if rejected {
            assert!(matches!(
                &*recovery.outcome.borrow(),
                BookRecoveryOutcome::Rejected(LighterWsError::Client(message))
                    if message == "venue rejection"
            ));
        } else {
            assert!(
                matches!(completed.await, Ok(Err(LighterWsError::Network(message))) if message == "send failed")
            );
        }
    }

    #[tokio::test]
    async fn book_queued_write_skips_after_last_reference_disappears() {
        let mut handler = make_handler_with_account();
        handler.book.delta_subs.insert(0);
        let channel = LighterWsChannel::OrderBook(0);
        handler.subscriptions.add_reference(&channel.topic_key());
        let (_, generation) = mark_subscription_inflight(&mut handler, channel.clone(), None);
        handler.send_book_subscribe(0, generation);
        assert!(handler.subscriptions.remove_reference(&channel.topic_key()));

        let BookWorkResult::Sent { result, .. } = handler.book.work.next().await.unwrap() else {
            panic!("expected send completion");
        };

        assert_eq!(
            result.unwrap_err().to_string(),
            "client error: book subscription cancelled"
        );
        assert!(handler.inner.is_none());
    }

    #[rstest]
    fn book_wrong_epoch_snapshot_preserves_current_completion() {
        let mut handler = make_handler_with_account();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(0), Some(tx));
        handler.book.expected.insert(0, (generation, 12));

        assert!(!handler.complete_typed_subscription(topic.as_str(), 11));
        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert!(handler.complete_typed_subscription(topic.as_str(), 12));
        assert_eq!(rx.try_recv(), Ok(Ok(())));
        assert!(!handler.inflight_subs.contains_key(&topic));
    }

    #[rstest]
    fn book_control_ack_preserves_snapshot_but_not_successor_completion() {
        let mut handler = make_handler_with_account();
        let (topic, old_generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(0), None);
        assert!(handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));
        assert!(handler.complete_typed_subscription(topic.as_str(), 0));
        assert_eq!(handler.book.expected[&0], (old_generation, 0));

        handler.subscriptions.mark_failure(topic.as_str());
        let (_, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(0), None);
        assert!(handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));
        handler.subscriptions.mark_failure(topic.as_str());
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let (_, successor) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(0), Some(tx));

        assert_ne!(generation, successor);
        assert!(!handler.complete_typed_subscription(topic.as_str(), 0));
        assert_eq!(handler.inflight_subs.get(&topic), Some(&successor));
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert!(handler.complete_typed_subscription(topic.as_str(), 0));
        assert_eq!(rx.try_recv(), Ok(Ok(())));
    }

    #[rstest]
    fn book_old_epoch_does_not_consume_current_trailing_snapshot() {
        let mut handler = make_handler_with_account();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(0), None);
        handler.book.expected.insert(0, (generation, 12));
        assert!(handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));

        assert!(!handler.complete_typed_subscription(topic.as_str(), 11));
        assert_eq!(handler.book.trailing.get(&0), Some(&(generation, 12)));
        assert_eq!(
            handler.ignored_completions.get(&topic),
            Some(&CompletionKind::Typed)
        );
        assert!(handler.complete_typed_subscription(topic.as_str(), 12));
        assert!(!handler.book.trailing.contains_key(&0));
        assert!(!handler.ignored_completions.contains_key(&topic));
    }

    #[rstest]
    fn book_ack_before_write_cannot_complete_subscription() {
        let mut handler = make_handler_with_account();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(0), None);
        handler.book.expected.clear();

        assert!(!handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));
        assert!(!handler.complete_typed_subscription(topic.as_str(), 0));
        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
    }

    #[rstest]
    fn book_empty_snapshot_replaces_cached_levels_for_both_consumers() {
        let mut handler = make_handler_with_account();
        handler.book.delta_subs.insert(0);
        handler.book.depth_subs.insert(0);
        let frame: LighterWsFrame = serde_json::from_str(include_str!(
            "../../test_data/ws_order_book_subscribed.json"
        ))
        .unwrap();
        assert_eq!(
            handler
                .handle_frame(frame.clone(), UnixNanos::from(1))
                .len(),
            2
        );

        let LighterWsFrame::OrderBookSnapshot { order_book, .. } = &frame else {
            panic!("expected book snapshot");
        };

        let mut empty = order_book.clone();
        empty.bids.clear();
        empty.asks.clear();
        empty.nonce += 1;
        let messages = handler.handle_order_book(
            Ustr::from("order_book:0"),
            &empty,
            123,
            true,
            UnixNanos::from(2),
        );

        assert_eq!(messages.len(), 2);

        let NautilusWsMessage::Deltas(deltas) = &messages[0] else {
            panic!("expected deltas");
        };

        assert_eq!(deltas.deltas.len(), 1);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert_eq!(deltas.deltas[0].sequence, empty.nonce as u64);
        assert_eq!(
            deltas.deltas[0].flags,
            RecordFlag::F_LAST as u8 | RecordFlag::F_SNAPSHOT as u8
        );

        let NautilusWsMessage::Depth(depth) = &messages[1] else {
            panic!("expected depth");
        };

        assert!(depth.bids.is_empty());
        assert!(depth.asks.is_empty());
        assert!(depth.bid_counts.is_empty());
        assert!(depth.ask_counts.is_empty());
        assert!(handler.book.states[&0].book.bids.is_empty());
        assert!(handler.book.states[&0].book.asks.is_empty());
    }

    #[tokio::test]
    async fn book_initial_deadline_is_cancelled_by_replacement_or_unsubscribe() {
        let mut handler = make_handler_with_account();
        handler.book.delta_subs.insert(0);
        let channel = LighterWsChannel::OrderBook(0);
        handler.subscriptions.add_reference(&channel.topic_key());
        let (_, generation) = mark_subscription_inflight(&mut handler, channel, None);
        let cancel = CancellationToken::new();
        handler.book.initial.insert(
            0,
            PendingSnapshot {
                deadline: None,
                cancel: cancel.clone(),
                gate: SnapshotGate::default(),
            },
        );

        handler.complete_book_send(0, generation, cancel.clone(), None, Ok(7));
        handler.book.cancel(0);

        let BookWorkResult::Initial {
            cancel: completed,
            market_index,
        } = handler.book.work.next().await.unwrap()
        else {
            panic!("expected deadline completion");
        };

        assert_eq!(market_index, 0);
        assert!(completed.is_cancelled());
        assert!(cancel.is_cancelled());
        assert!(handler.book.recovery.is_empty());
        assert!(handler.book.expected.is_empty());
    }

    #[tokio::test]
    async fn book_initial_deadline_expires_without_cancellation() {
        let mut handler = make_handler_with_account();
        handler.book_snapshot_timeout = Duration::from_millis(50);
        handler.book.delta_subs.insert(0);
        let channel = LighterWsChannel::OrderBook(0);
        handler.subscriptions.add_reference(&channel.topic_key());
        let (_, generation) = mark_subscription_inflight(&mut handler, channel, None);
        let cancel = CancellationToken::new();
        handler.book.initial.insert(
            0,
            PendingSnapshot {
                deadline: None,
                cancel: cancel.clone(),
                gate: SnapshotGate::default(),
            },
        );

        handler.complete_book_send(0, generation, cancel.clone(), None, Ok(7));

        let BookWorkResult::Initial {
            market_index,
            cancel: completed,
        } = handler.book.work.next().await.unwrap()
        else {
            panic!("expected deadline completion");
        };

        assert_eq!(market_index, 0);
        assert!(!completed.is_cancelled());
        assert!(!cancel.is_cancelled());
    }

    #[tokio::test]
    async fn book_reconnect_retains_recovery_owner_and_retires_old_writes() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        let recovery = handler.book.recovery.entry(0).or_default().claim().unwrap();
        handler.book.expected.insert(0, (3, 9));
        handler.book.initial.insert(
            1,
            PendingSnapshot {
                deadline: None,
                cancel: CancellationToken::new(),
                gate: SnapshotGate::default(),
            },
        );

        let (completion, mut completed) = tokio::sync::oneshot::channel();
        handler.book.writes.insert(
            2,
            BookWrite {
                cancel: CancellationToken::new(),
                gate: SnapshotGate::default(),
                completion,
            },
        );

        raw_tx
            .send((10, Message::Text(RECONNECTED.into())))
            .unwrap();
        assert!(matches!(
            handler.next().await,
            Some(NautilusWsMessage::Reconnected {
                connection_epoch: 10
            })
        ));

        assert!(Arc::ptr_eq(
            handler.book.recovery[&0].current().unwrap(),
            &recovery
        ));
        assert!(!recovery.cancellation.is_cancelled());
        assert!(recovery.gate.lock().is_closed());
        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Rejected(LighterWsError::Network(_))
        ));
        assert!(handler.book.expected.is_empty());
        assert!(handler.book.initial.is_empty());
        assert_eq!(
            completed.try_recv().unwrap_err(),
            tokio::sync::oneshot::error::TryRecvError::Closed
        );
    }

    #[rstest]
    fn book_recovery_is_scoped_to_handler_and_market() {
        let mut first = make_handler_with_account();
        let mut second = make_handler_with_account();
        let recovery = first.book.recovery.entry(0).or_default().claim().unwrap();
        let other_market = first.book.recovery.entry(1).or_default().claim().unwrap();
        let other_socket = second.book.recovery.entry(0).or_default().claim().unwrap();
        first.book.cancel(0);

        assert!(recovery.cancellation.is_cancelled());
        assert!(!other_market.cancellation.is_cancelled());
        assert!(!other_socket.cancellation.is_cancelled());
    }

    #[rstest]
    #[tokio::test]
    async fn test_subscription_logs_omit_payload_body() {
        log::set_logger(&OUTBOUND_LOG_CAPTURE).expect("test logger already installed");
        log::set_max_level(LevelFilter::Debug);

        let mut handler = make_handler_with_account();
        let account_index = SECRET_MARKER.parse::<i64>().unwrap();
        let channel = LighterWsChannel::AccountAll(account_index);
        let payload_len = serde_json::to_string(&LighterWsRequest::unsubscribe(
            channel.subscription_channel(),
        ))
        .unwrap()
        .len();
        OUTBOUND_LOG_CAPTURE.clear();

        handler.dispatch_unsubscribe(channel).await;
        handler.handle_control_value(&json!({"code": 30012, "auth": SECRET_MARKER}));
        handler.handle_control_value(&json!({
            "code": 30012, "channel": "trade/999", "auth": SECRET_MARKER,
        }));
        handler.handle_control_value(&json!({"error": {"code": 30010, "message": SECRET_MARKER}}));
        assert!(OUTBOUND_LOG_CAPTURE.messages().iter().any(|message| {
            message == "Lighter WebSocket in-flight limit reached (code=30010)"
        }));

        let (topic, _) = mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), None);
        handler
            .subscription_attempts
            .get_mut(&topic)
            .unwrap()
            .retries = SUBSCRIBE_RETRY_MAX;
        handler.handle_control_value(&json!({"error": {"code": 30010, "message": SECRET_MARKER}}));

        for late in [
            json!({"code": 30012, "auth": SECRET_MARKER}),
            json!({"type": "error", "code": 30012, "auth": SECRET_MARKER}),
            json!({"error": {"code": 30010, "message": SECRET_MARKER}}),
        ] {
            let (matched, message) = parse_replaced_connection_value(&late);
            assert!(matched && message.is_none(), "{message:?}");
        }

        let messages = OUTBOUND_LOG_CAPTURE.messages();

        assert!(
            messages
                .iter()
                .all(|message| !message.contains(SECRET_MARKER)),
            "outbound logs exposed the secret marker: {messages:?}"
        );
        assert!(
            messages.iter().any(|message| {
                message == &format!("Sending Lighter unsubscribe ({payload_len} bytes)")
            }),
            "unsubscribe metadata missing or inaccurate: {messages:?}"
        );
        assert!(messages.iter().any(|message| {
            message == "Lighter subscribe error code=30012 channel=none: retrying inflight subscriptions"
        }));
        assert!(messages.iter().any(|message| {
            message == "Ignoring Lighter error from a replaced connection (code=30012)"
        }));
        assert!(messages.iter().any(|message| {
            message == "Lighter subscribe error code=30012 channel=trade/999: no matching inflight subscription"
        }));
        assert!(messages.iter().any(|message| {
            message
                == "Lighter subscribe error: trade:7 failed after 6 attempts: \
                        venue rejected the WebSocket subscribe with code 30010"
        }));
    }

    fn mark_subscription_inflight(
        handler: &mut FeedHandler,
        channel: LighterWsChannel,
        response_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> (Ustr, u64) {
        handler.queue_subscribe(channel, None, response_tx);
        let (topic, generation) = handler
            .pending_subs
            .pop_front()
            .expect("subscription was not queued");
        handler.inflight_subs.insert(topic, generation);

        if let Some(market_index) = order_book_market_index_from_topic(topic.as_str()) {
            handler.book.expected.insert(market_index, (generation, 0));
        }

        (topic, generation)
    }

    fn saturate_subscription_gate(handler: &mut FeedHandler) {
        for i in 0..SUBSCRIBE_INFLIGHT_MAX {
            handler
                .inflight_subs
                .insert(Ustr::from(format!("dummy:{i}").as_str()), i as u64 + 1);
        }
    }

    /// Strip the trailing `AccountStreamFirstFrame` marker from a handler
    /// emission so account-stream tests can assert on the typed payload
    /// alone. The marker contract is pinned in
    /// `handle_frame_emits_account_stream_first_frame_marker_per_variant`.
    fn strip_account_marker(mut msgs: Vec<NautilusWsMessage>) -> Vec<NautilusWsMessage> {
        if matches!(
            msgs.last(),
            Some(NautilusWsMessage::AccountStreamFirstFrame(_)),
        ) {
            msgs.pop();
        }

        msgs
    }

    #[rstest]
    #[case::execution_context(true)]
    #[case::raw_without_context(false)]
    fn account_tx_routes_execution_results(#[case] execution_context: bool) {
        let mut handler = make_handler_with_account();
        if !execution_context {
            handler.exec_account = None;
        }

        let text = include_str!("../../test_data/ws_account_tx_update.json");
        let frame: LighterWsFrame = serde_json::from_str(text).unwrap();
        let messages = handler.route_frame(frame, text, UnixNanos::from(11));
        assert_eq!(messages.len(), 1);
        let message = messages
            .into_iter()
            .next()
            .unwrap()
            .with_connection_epoch(7);

        if execution_context {
            let NautilusWsMessage::AccountTx {
                connection_epoch,
                txs,
            } = message
            else {
                panic!("expected account transaction results");
            };

            assert_eq!(connection_epoch, 7);
            assert_eq!(
                txs,
                vec![LighterWsTx {
                    hash: "abc123".to_string(),
                    status: LighterTxStatus::Executed,
                    event_info: "{\"ae\":\"\"}".to_string(),
                    tx_type: None,
                    account_index: None,
                    api_key_index: None,
                    nonce: None,
                    info: None,
                    transaction_index: None,
                    l1_address: None,
                    expire_at: None,
                    block_height: None,
                    queued_at: None,
                    executed_at: None,
                    sequence_index: None,
                    parent_hash: None,
                    transaction_time: None,
                }]
            );
        } else {
            let NautilusWsMessage::Raw(value) = message else {
                panic!("expected raw transaction update");
            };

            assert_eq!(
                value,
                serde_json::from_str::<serde_json::Value>(text).unwrap()
            );
        }
    }

    #[rstest]
    #[case::other_account("account_tx:1235")]
    #[case::leading_zero("account_tx:01234")]
    #[case::leading_plus("account_tx:+1234")]
    fn account_tx_rejects_wrong_account_channel(#[case] bad_channel: &str) {
        let mut handler = make_handler_with_account();
        let mut frame: LighterWsFrame =
            serde_json::from_str(include_str!("../../test_data/ws_account_tx_update.json"))
                .unwrap();

        let LighterWsFrame::AccountTx { channel, .. } = &mut frame else {
            unreachable!()
        };

        *channel = Ustr::from(bad_channel);
        assert!(handler.handle_frame(frame, UnixNanos::from(11)).is_empty());
    }

    #[rstest]
    fn handle_frame_routes_account_orders_to_execution_reports() {
        let mut handler = make_handler_with_account();
        let frame: super::LighterWsFrame = serde_json::from_str(WS_ACCOUNT_ORDERS_UPDATE).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::ExecutionReports(reports) => {
                assert_eq!(reports.len(), 1);

                match &reports[0] {
                    super::ExecutionReport::Order(order) => {
                        assert_eq!(order.order_id, "281476929510110");
                        assert_eq!(order.client_order_id, "42");
                    }
                    other => panic!("expected order report, was {other:?}"),
                }
            }
            other => panic!("expected execution reports, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_routes_account_trades_to_execution_reports() {
        let mut handler = make_handler_with_account();
        let frame: super::LighterWsFrame =
            serde_json::from_str(WS_ACCOUNT_ALL_TRADES_UPDATE).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::ExecutionReports(reports) => {
                assert_eq!(reports.len(), 1);

                match &reports[0] {
                    super::ExecutionReport::Fill(fill) => {
                        // Bid side is the user's account in this fixture
                        // (see handle_frame_routes_account_trades_to_execution_reports
                        // fixture: bid_account_id == 1234). The raw payload
                        // carries the bid order id as the venue id; the
                        // execution loop derives `venue_order_id` from it.
                        assert_eq!(fill.bid_id_str.as_deref(), Some("562947905631053"),);
                    }
                    other => panic!("expected fill report, was {other:?}"),
                }
            }
            other => panic!("expected execution reports, was {other:?}"),
        }
    }

    #[rstest]
    #[case::positions(include_str!("../../test_data/ws_account_all_positions_transaction_time.json"), true)]
    #[case::assets(include_str!("../../test_data/ws_account_all_assets_transaction_time.json"), false)]
    fn account_transaction_time_preserves_raw_frames_and_receive_order(
        #[case] fixture: &str,
        #[case] positions: bool,
    ) {
        let mut handler = make_handler_with_account();
        let mut raw_handler = make_handler_with_account();
        raw_handler.exec_account = None;
        let stats: LighterWsFrame = serde_json::from_str(WS_USER_STATS_UPDATE).unwrap();
        handler.handle_frame(stats, UnixNanos::from(10));

        for (index, (transaction_time, amount)) in [
            (200, "1.5000"),
            (200, "2.5000"),
            (100, "3.5000"),
            (100, "3.5000"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut value: serde_json::Value = serde_json::from_str(fixture).unwrap();
            value["transaction_time"] = json!(transaction_time);

            if positions {
                value["positions"]["0"]["position"] = json!(amount);
            } else {
                value["assets"]["3"]["balance"] = json!(amount);
            }

            let frame: LighterWsFrame = serde_json::from_value(value.clone()).unwrap();
            let ts_init = UnixNanos::from(11 + index as u64);
            let raw = raw_handler.route_frame(frame.clone(), &value.to_string(), ts_init);
            let messages = strip_account_marker(handler.handle_frame(frame, ts_init));

            assert_eq!(raw.len(), 1);

            let NautilusWsMessage::Raw(raw_value) = &raw[0] else {
                panic!("expected raw account frame");
            };

            assert_eq!(raw_value, &value);
            assert_eq!(messages.len(), 1);

            match &messages[0] {
                NautilusWsMessage::PositionUpdate {
                    reports,
                    closed_market_ids,
                    skipped_market_ids,
                } => {
                    assert!(positions);
                    assert_eq!(reports.len(), 1);
                    assert_eq!(reports[0].quantity, Quantity::from(amount));
                    assert_eq!(reports[0].ts_last, ts_init);
                    assert_eq!(reports[0].ts_init, ts_init);
                    assert!(closed_market_ids.is_empty());
                    assert!(skipped_market_ids.is_empty());
                }
                NautilusWsMessage::AccountState(state) => {
                    assert!(!positions);
                    assert_eq!(state.balances.len(), 1);
                    assert_eq!(
                        state.balances[0].total.as_decimal(),
                        Decimal::from_str_exact(amount).unwrap() + Decimal::from(40),
                    );
                    assert_eq!(state.ts_event, UnixNanos::from(1_781_161_199_648_000_000));
                    assert_eq!(state.ts_init, ts_init);
                    assert_eq!(state.info, None);
                }
                other => panic!("expected account state or position update, was {other:?}"),
            }
        }
    }

    #[rstest]
    fn handle_frame_routes_account_positions_to_update_without_readiness_marker() {
        let mut handler = make_handler_with_account();
        let frame: super::LighterWsFrame =
            serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();

        let messages = handler.handle_frame(frame, UnixNanos::from(11));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::PositionUpdate {
                reports,
                closed_market_ids,
                skipped_market_ids,
            } => {
                assert!(closed_market_ids.is_empty());
                assert!(skipped_market_ids.is_empty());
                assert_eq!(reports.len(), 1);
                assert_eq!(reports[0].quantity, Quantity::from("1.5000"));
            }
            other => panic!("expected position update, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_tolerates_unknown_position_margin_mode() {
        let mut handler = make_handler_with_account();
        let mut frame_json: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
        frame_json["positions"]["0"]["margin_mode"] = json!(99);
        let frame: super::LighterWsFrame = serde_json::from_value(frame_json).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::PositionUpdate {
                reports,
                closed_market_ids,
                skipped_market_ids,
            } => {
                assert!(closed_market_ids.is_empty());
                assert!(skipped_market_ids.is_empty());
                assert_eq!(reports.len(), 1);
            }
            other => panic!("expected position update, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_routes_empty_account_positions_to_empty_update() {
        let mut handler = make_handler_with_account();
        let frame_json = serde_json::json!({
            "type": "update/account_all_positions",
            "channel": "account_all_positions:1234",
            "positions": {},
            "shares": [],
            "last_funding_round": null,
            "last_funding_discount": null,
        });
        let frame: super::LighterWsFrame = serde_json::from_value(frame_json).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::PositionUpdate {
                reports,
                closed_market_ids,
                skipped_market_ids,
            } => {
                assert!(closed_market_ids.is_empty());
                assert!(skipped_market_ids.is_empty());
                assert!(reports.is_empty());
            }
            other => panic!("expected empty position update, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_routes_zero_account_position_to_closed_update() {
        let mut handler = make_handler_with_account();
        let mut frame_json: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
        frame_json["positions"]["0"]["position"] = json!("0.0000");
        let frame: super::LighterWsFrame = serde_json::from_value(frame_json).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::PositionUpdate {
                reports,
                closed_market_ids,
                skipped_market_ids,
            } => {
                assert!(reports.is_empty());
                assert!(skipped_market_ids.is_empty());
                assert_eq!(closed_market_ids, &[0]);
            }
            other => panic!("expected closed position update, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_marks_account_positions_incomplete_when_position_instrument_uncached() {
        let mut handler = make_handler_with_account();
        let mut frame_json: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
        frame_json["type"] = json!("subscribed/account_all_positions");
        frame_json["positions"]["0"]["market_id"] = json!(999);
        let frame: super::LighterWsFrame = serde_json::from_value(frame_json).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::PositionSnapshot {
                reports,
                skipped_market_ids,
            } => {
                assert_eq!(skipped_market_ids, &[999]);
                assert!(reports.is_empty());
            }
            other => panic!("expected incomplete position snapshot, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_marks_account_positions_incomplete_when_position_parse_fails() {
        let mut handler = make_handler_with_account();
        let mut frame_json: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
        frame_json["type"] = json!("subscribed/account_all_positions");
        frame_json["positions"]["0"]["position"] = json!("-1.5000");
        let frame: super::LighterWsFrame = serde_json::from_value(frame_json).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::PositionSnapshot {
                reports,
                skipped_market_ids,
            } => {
                assert_eq!(skipped_market_ids, &[0]);
                assert!(reports.is_empty());
            }
            other => panic!("expected incomplete position snapshot, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_marks_position_update_incomplete_when_position_parse_fails() {
        let mut handler = make_handler_with_account();
        let mut frame_json: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
        frame_json["positions"]["0"]["position"] = json!("-1.5000");
        let frame: super::LighterWsFrame = serde_json::from_value(frame_json).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::PositionUpdate {
                reports,
                closed_market_ids,
                skipped_market_ids,
            } => {
                assert!(reports.is_empty());
                assert!(closed_market_ids.is_empty());
                assert_eq!(skipped_market_ids, &[0]);
            }
            other => panic!("expected incomplete position update, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_routes_subscribed_account_all_positions_snapshot() {
        let mut handler = make_handler_with_account();
        let frame_json = serde_json::json!({
            "type": "subscribed/account_all_positions",
            "channel": "account_all_positions:1234",
            "positions": {
                "0": {
                    "allocated_margin": "0.000000",
                    "avg_entry_price": "0.111230",
                    "initial_margin_fraction": "10.00",
                    "liquidation_price": "0.100598",
                    "margin_mode": 0,
                    "market_id": 0,
                    "open_order_count": 0,
                    "pending_order_count": 0,
                    "position": "100",
                    "position_tied_order_count": 0,
                    "position_value": "11.123000",
                    "realized_pnl": "0.000000",
                    "sign": 1,
                    "symbol": "ETH",
                    "total_discount": "0.000000",
                    "total_funding_paid_out": "0.000000",
                    "unrealized_pnl": "0.000000"
                }
            },
        });
        let frame: super::LighterWsFrame = serde_json::from_value(frame_json).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::PositionSnapshot {
                reports,
                skipped_market_ids,
            } => {
                assert!(skipped_market_ids.is_empty());
                assert_eq!(reports.len(), 1);
                assert_eq!(reports[0].quantity, Quantity::from("100"));
            }
            other => panic!("expected position snapshot, was {other:?}"),
        }
    }

    #[rstest]
    #[case::connected(serde_json::json!({"type": "connected", "session_id": "x"}), true, false)]
    #[case::ping(serde_json::json!({"type": "ping"}), true, false)]
    #[case::pong(serde_json::json!({"type": "pong"}), true, false)]
    #[case::send_tx_ack(
        serde_json::json!({"type": "jsonapi/sendtx", "code": 200, "tx_hash": "abc"}),
        true,
        true,
    )]
    #[case::send_tx_without_code(
        serde_json::json!({"type": "jsonapi/sendtx", "tx_hash": "abc"}),
        true,
        false,
    )]
    #[case::send_tx_with_nonnumeric_code(
        serde_json::json!({"type": "jsonapi/sendtx", "code": "200", "tx_hash": "abc"}),
        true,
        false,
    )]
    #[case::error_frame(
        serde_json::json!({"type": "error", "code": 21727, "message": "invalid client order index"}),
        true,
        true,
    )]
    #[case::error_frame_integrator_not_approved(
        serde_json::json!({"type": "error", "code": 21149, "message": "integrator is not approved"}),
        true,
        true,
    )]
    #[case::send_tx_ack_integrator_not_approved(
        serde_json::json!({"type": "jsonapi/sendtx", "code": 21149, "message": "integrator is not approved"}),
        true,
        true,
    )]
    #[case::wrapped_error_integrator_not_approved(
        serde_json::json!({"error": {"code": 21149, "message": "integrator is not approved"}}),
        true,
        true,
    )]
    #[case::subscription_error_frame(
        serde_json::json!({"type": "error", "code": 30003, "message": "Already Subscribed to : ticker:3"}),
        true,
        false,
    )]
    #[case::wrapped_subscription_error(
        serde_json::json!({"error": {"code": 30003, "message": "Already Subscribed to : ticker:3"}}),
        true,
        false,
    )]
    #[case::codeless_error_frame(
        serde_json::json!({"type": "error", "message": "unclassifiable"}),
        true,
        false,
    )]
    #[case::unknown_type(
        serde_json::json!({"type": "something_unexpected", "payload": "x"}),
        false,
        false,
    )]
    #[case::no_type_field(
        serde_json::json!({"error": {"code": 21702, "message": "invalid price"}}),
        true,
        true,
    )]
    fn handle_control_text_tri_state(
        #[case] payload: serde_json::Value,
        #[case] expected_matched: bool,
        #[case] expected_has_msg: bool,
    ) {
        // Pins the (matched, msg) contract that lets the WS receive loop
        // distinguish "known control type, consume silently" from
        // "surface a typed/Raw message to the consumer". sendTx success ACKs
        // and venue-error frames now produce typed SendTxAck/SendTxRejected
        // variants instead of Raw, so the execution loop can correlate them
        // back to in-flight cloids.
        let mut handler = make_handler_with_account();
        let text = payload.to_string();
        let (matched, msg) = handle_control_text(&mut handler, &text);
        assert_eq!(matched, expected_matched, "matched flag");
        assert_eq!(msg.is_some(), expected_has_msg, "msg presence");
    }

    #[rstest]
    #[case::ack(
        serde_json::json!({
            "type": "jsonapi/sendtxbatch",
            "id": "tx-batch:abc",
            "code": 200,
            "tx_hash": ["abc", "def"],
            "predicted_execution_time_ms": 1_751_465_475_i64,
            "volume_quota_remaining": 122,
            "remaining_send_tx": 9,
        }),
        200,
        "batch rejected",
        vec!["abc", "def"],
        SendTxResponseMetadata {
            predicted_execution_time_ms: Some(1_751_465_475),
            volume_quota_remaining: Some(122),
            remaining_send_tx: Some(9),
        },
    )]
    #[case::error(
        serde_json::json!({"id":"tx-batch:abc","error":{"code":21104,"message":"invalid nonce"}}),
        21104,
        "invalid nonce",
        vec![],
        SendTxResponseMetadata::default(),
    )]
    fn batch_response_preserves_correlation_and_epoch(
        #[case] value: serde_json::Value,
        #[case] expected_code: i64,
        #[case] expected_message: &str,
        #[case] expected_hashes: Vec<&str>,
        #[case] expected_metadata: SendTxResponseMetadata,
    ) {
        let mut handler = make_handler_with_account();
        let (matched, message) = handler.handle_control_value(&value);
        assert!(matched);

        match message.unwrap().with_connection_epoch(7) {
            NautilusWsMessage::SendTxBatchResult {
                connection_epoch,
                id,
                code,
                message,
                tx_hashes,
                metadata,
            } => {
                assert_eq!(connection_epoch, 7);
                assert_eq!(id, "tx-batch:abc");
                assert_eq!(code, expected_code);
                assert_eq!(message, expected_message);
                assert_eq!(tx_hashes, expected_hashes);
                assert_eq!(metadata, expected_metadata);
            }
            message => panic!("expected batch response, was {message:?}"),
        }
    }

    #[rstest]
    #[case::complete(
        serde_json::json!(1_751_465_474_i64),
        serde_json::json!(123),
        SendTxResponseMetadata {
            predicted_execution_time_ms: Some(1_751_465_474),
            volume_quota_remaining: Some(123),
            remaining_send_tx: Some(0),
        },
    )]
    #[case::malformed_optional_fields(
        serde_json::json!("1751465474"),
        serde_json::Value::Null,
        SendTxResponseMetadata {
            remaining_send_tx: Some(0),
            ..Default::default()
        },
    )]
    fn handle_control_text_sendtx_success_emits_typed_ack(
        #[case] execution_time: serde_json::Value,
        #[case] volume_quota: serde_json::Value,
        #[case] expected_metadata: SendTxResponseMetadata,
    ) {
        let mut handler = make_handler_with_account();
        let payload = serde_json::json!({
            "type": "jsonapi/sendtx",
            "code": 200,
            "tx_hash": "0000abcd",
            "predicted_execution_time_ms": execution_time,
            "volume_quota_remaining": volume_quota,
            "remaining_send_tx": 0,
        })
        .to_string();

        let (_, msg) = handle_control_text(&mut handler, &payload);
        match msg.expect("SendTxAck emitted").with_connection_epoch(7) {
            NautilusWsMessage::SendTxAck {
                connection_epoch,
                tx_hash,
                code,
                metadata,
            } => {
                assert_eq!(connection_epoch, 7);
                assert_eq!(code, 200);
                assert_eq!(tx_hash.as_deref(), Some("0000abcd"));
                assert_eq!(metadata, expected_metadata);
            }
            other => panic!("expected SendTxAck, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_control_text_sendtx_failure_emits_ack_sourced_rejection() {
        let mut handler = make_handler_with_account();
        let payload = serde_json::json!({
            "type": "jsonapi/sendtx",
            "code": 21727,
            "message": "invalid client order index",
        })
        .to_string();

        let (_, msg) = handle_control_text(&mut handler, &payload);
        match msg.expect("SendTxRejected emitted") {
            NautilusWsMessage::SendTxRejected {
                source,
                code,
                message,
                tx_hash,
                ..
            } => {
                assert_eq!(source, SendTxRejectionSource::Ack);
                assert_eq!(code, Some(21727));
                assert_eq!(message, "invalid client order index");
                assert_eq!(tx_hash, None);
            }
            other => panic!("expected SendTxRejected, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_control_text_sendtx_failure_carries_echoed_tx_hash() {
        let mut handler = make_handler_with_account();
        let payload = serde_json::json!({
            "type": "jsonapi/sendtx",
            "code": 21727,
            "message": "invalid client order index",
            "tx_hash": "0000abcd",
        })
        .to_string();

        let (_, msg) = handle_control_text(&mut handler, &payload);
        match msg.expect("SendTxRejected emitted") {
            NautilusWsMessage::SendTxRejected { tx_hash, .. } => {
                assert_eq!(tx_hash.as_deref(), Some("0000abcd"));
            }
            other => panic!("expected SendTxRejected, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_control_text_sendtx_inflight_limit_preserves_subscription() {
        let mut handler = make_handler_with_account();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), None);
        let payload = serde_json::json!({
            "type": "jsonapi/sendtx",
            "id": "tx:0000abcd",
            "code": 30010,
            "message": "Too many in-flight messages",
        })
        .to_string();

        let (matched, msg) = handle_control_text(&mut handler, &payload);

        assert!(matched);
        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
        assert_eq!(handler.subscription_attempts[&topic].generation, generation);
        assert!(handler.subscription_retries.is_empty());

        match msg.expect("SendTxRejected emitted") {
            NautilusWsMessage::SendTxRejected {
                connection_epoch,
                source,
                code,
                message,
                tx_hash,
            } => {
                assert_eq!(connection_epoch, 0);
                assert_eq!(source, SendTxRejectionSource::Ack);
                assert_eq!(code, Some(30010));
                assert_eq!(message, "Too many in-flight messages");
                assert_eq!(tx_hash.as_deref(), Some("0000abcd"));
            }
            other => panic!("expected SendTxRejected, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_control_text_bare_error_frame_emits_bare_error_rejection() {
        let mut handler = make_handler_with_account();
        let payload = serde_json::json!({
            "type": "error",
            "code": 21702,
            "message": "invalid price",
        })
        .to_string();

        let (_, msg) = handle_control_text(&mut handler, &payload);
        match msg.expect("SendTxRejected emitted") {
            NautilusWsMessage::SendTxRejected {
                source,
                code,
                message,
                tx_hash,
                ..
            } => {
                assert_eq!(source, SendTxRejectionSource::BareError);
                assert_eq!(code, Some(21702));
                assert_eq!(message, "invalid price");
                assert_eq!(tx_hash, None);
            }
            other => panic!("expected SendTxRejected, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_control_text_wrapped_error_emits_bare_error_rejection() {
        // No top-level `type` field; the rejection sits under `error.{code,message}`.
        let mut handler = make_handler_with_account();
        let payload = serde_json::json!({
            "error": {"code": 21149, "message": "integrator is not approved"},
            "tx_hash": "0000abcd",
        })
        .to_string();

        let (_, msg) = handle_control_text(&mut handler, &payload);
        match msg.expect("SendTxRejected emitted") {
            NautilusWsMessage::SendTxRejected {
                source,
                code,
                message,
                tx_hash,
                ..
            } => {
                assert_eq!(source, SendTxRejectionSource::BareError);
                assert_eq!(code, Some(21149));
                assert_eq!(message, "integrator is not approved");
                assert_eq!(tx_hash, None);
            }
            other => panic!("expected SendTxRejected, was {other:?}"),
        }
    }

    // Venue rejections of a sendTx carry no `tx_hash`; with a request ID they
    // echo it, so the hash in our ID names the transaction whatever the code.
    #[rstest]
    #[case::rate_limited(
        23000,
        "Too Many Requests!: L1Address ratelimit reached 0x0000000000000000000000000000000000000000. 40 requests per 60 second is allowed"
    )]
    #[case::invalid_nonce(21104, "invalid nonce")]
    #[case::integrator_not_approved(21149, "integrator is not approved")]
    fn handle_control_text_error_echoing_send_tx_id_rejects_its_transaction(
        #[case] code: i64,
        #[case] message: &str,
        #[values(false, true)] flat: bool,
    ) {
        let mut handler = make_handler_with_account();

        let payload = if flat {
            serde_json::json!({
                "type": "error",
                "code": code,
                "message": message,
                "id": "tx:0000abcd",
                "error": null,
            })
        } else {
            serde_json::json!({
                "error": {"code": code, "message": message},
                "id": "tx:0000abcd",
            })
        }
        .to_string();

        let (matched, msg) = handle_control_text(&mut handler, &payload);

        assert!(matched);

        match msg.expect("SendTxRejected emitted") {
            NautilusWsMessage::SendTxRejected {
                source,
                code: rejected_code,
                message: rejected_message,
                tx_hash,
                ..
            } => {
                assert_eq!(source, SendTxRejectionSource::Ack);
                assert_eq!(rejected_code, Some(code));
                assert_eq!(rejected_message, message);
                assert_eq!(tx_hash.as_deref(), Some("0000abcd"));
            }
            other => panic!("expected SendTxRejected, was {other:?}"),
        }
    }

    #[rstest]
    #[case::foreign_id(serde_json::json!({
        "error": {"code": 23000, "message": "Too Many Requests!"},
        "id": "client-request-1",
    }))]
    #[case::other_prefix(serde_json::json!({
        "error": {"code": 23000, "message": "Too Many Requests!"},
        "id": "tx-other",
    }))]
    fn handle_control_text_error_without_send_tx_id_rejects_nothing(
        #[case] value: serde_json::Value,
    ) {
        let mut handler = make_handler_with_account();

        let (matched, msg) = handle_control_text(&mut handler, &value.to_string());

        assert!(matched);
        assert!(msg.is_none(), "expected no rejection, was {msg:?}");
    }

    #[rstest]
    #[case::without_error(serde_json::json!({
        "type": "jsonapi/sendtx", "code": 200, "id": "tx:0000abcd",
    }))]
    #[case::null_error(serde_json::json!({
        "type": "jsonapi/sendtx", "code": 200, "id": "tx:0000abcd", "error": null,
    }))]
    #[case::empty_error(serde_json::json!({
        "type": "jsonapi/sendtx", "code": 200, "id": "tx:0000abcd", "error": {},
    }))]
    fn handle_control_text_sendtx_ack_without_hash_uses_request_id(
        #[case] payload: serde_json::Value,
    ) {
        let mut handler = make_handler_with_account();

        let (matched, msg) = handle_control_text(&mut handler, &payload.to_string());

        assert!(matched);

        match msg.expect("SendTxAck emitted") {
            NautilusWsMessage::SendTxAck {
                tx_hash,
                code,
                metadata,
                ..
            } => {
                assert_eq!(code, 200);
                assert_eq!(tx_hash.as_deref(), Some("0000abcd"));
                assert_eq!(metadata, SendTxResponseMetadata::default());
            }
            other => panic!("expected SendTxAck, was {other:?}"),
        }
    }

    #[rstest]
    #[case::with_id(Some("tx:0000abcd".to_string()), r#"{"type":"jsonapi/sendtx","data":{"id":"tx:0000abcd","tx_type":14,"tx_info":{"Nonce":42}}}"#)]
    #[case::without_id(
        None,
        r#"{"type":"jsonapi/sendtx","data":{"tx_type":14,"tx_info":{"Nonce":42}}}"#
    )]
    fn send_tx_request_serializes_optional_id(#[case] id: Option<String>, #[case] expected: &str) {
        let request = LighterWsRequest::SendTx {
            data: crate::websocket::messages::LighterWsSendTx {
                id,
                tx_type: LighterTxType::CreateOrder as u8,
                tx_info: serde_json::value::RawValue::from_string(r#"{"Nonce":42}"#.to_string())
                    .unwrap(),
            },
        };

        assert_eq!(serde_json::to_string(&request).unwrap(), expected);
    }

    #[rstest]
    fn handle_frame_emits_no_account_state_until_both_streams_seen() {
        // Reconciler refuses to emit until both `account_all_assets` and
        // `user_stats` have delivered. An assets frame alone produces only
        // the AccountStreamFirstFrame marker, no AccountState payload.
        let mut handler = make_handler_with_account();
        let assets_only: super::LighterWsFrame =
            serde_json::from_str(WS_ACCOUNT_ALL_ASSETS_UPDATE).unwrap();

        let messages = strip_account_marker(handler.handle_frame(assets_only, UnixNanos::from(11)));

        assert!(
            messages.is_empty(),
            "expected no AccountState before user_stats arrives, received {messages:?}"
        );
    }

    #[rstest]
    fn handle_frame_routes_account_assets_and_user_stats_to_unified_state() {
        // The snapshot holds 50 USDC in total and reports 40 USDC available
        let mut handler = make_handler_with_account();
        let assets_frame: super::LighterWsFrame =
            serde_json::from_str(WS_ACCOUNT_ALL_ASSETS_UPDATE).unwrap();
        let user_stats_frame: super::LighterWsFrame =
            serde_json::from_str(WS_USER_STATS_UPDATE).unwrap();

        let _ = handler.handle_frame(assets_frame, UnixNanos::from(11));
        let messages =
            strip_account_marker(handler.handle_frame(user_stats_frame, UnixNanos::from(12)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::AccountState(state) => {
                let usdc = Currency::get_or_create_crypto("USDC");
                assert_eq!(state.account_type, AccountType::Margin);
                assert_eq!(state.base_currency, None);
                assert_eq!(state.balances.len(), 1);
                assert_eq!(state.balances[0].currency, usdc);
                assert_eq!(state.balances[0].total, Money::from("50.000000 USDC"));
                assert_eq!(state.balances[0].locked, Money::from("10 USDC"));
                assert_eq!(state.balances[0].free, Money::from("40.000000 USDC"));
                assert_eq!(state.margins.len(), 1);
                assert_eq!(state.margins[0].currency, usdc);
                assert_eq!(state.margins[0].initial, Money::from("0 USDC"));
                assert_eq!(state.margins[0].maintenance, Money::from("0 USDC"));
                assert!(state.margins[0].instrument_id.is_none());
                assert!(state.is_reported);
            }
            other => panic!("expected account state, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_unified_state_reflects_open_position() {
        // Fixture pair captured live with one open ETH-LONG position:
        //   account_all_assets[USDC] = {balance:10, locked:0, margin_balance:39.995369556}
        //   user_stats              = {collateral:39.995369, available:39.168314, margin_usage:2.07}
        //
        // The 5 mUSDC haircut on margin_balance is the entry fee. The
        // 0.827055 USDC gap between collateral and available_balance is
        // the initial margin pledged to the open position. AccountBalance
        // also includes funds outside the venue's reported availability.
        // Maintenance is zero because user_stats does not publish it.
        let mut handler = make_handler_with_account();
        let assets_frame: super::LighterWsFrame =
            serde_json::from_str(WS_ACCOUNT_ALL_ASSETS_WITH_POSITION).unwrap();
        let user_stats_frame: super::LighterWsFrame =
            serde_json::from_str(WS_USER_STATS_WITH_POSITION).unwrap();

        let _ = handler.handle_frame(assets_frame, UnixNanos::from(11));
        let messages =
            strip_account_marker(handler.handle_frame(user_stats_frame, UnixNanos::from(12)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::AccountState(state) => {
                assert_eq!(state.account_type, AccountType::Margin);
                assert_eq!(state.base_currency, None);
                assert_eq!(state.balances.len(), 1);
                // total = 10 + 39.995369556 = 49.99536956 (Money truncates
                // the trailing digit to 8 decimals, matching the
                // production log).
                assert_eq!(state.balances[0].total, Money::from("49.99536956 USDC"));
                assert_eq!(state.balances[0].locked, Money::from("10.82705556 USDC"));
                assert_eq!(state.balances[0].free, Money::from("39.16831400 USDC"));
                assert_eq!(state.margins.len(), 1);
                // initial = collateral 39.995369 - available 39.168314 = 0.827055
                assert_eq!(state.margins[0].initial, Money::from("0.82705500 USDC"));
                assert_eq!(state.margins[0].maintenance, Money::from("0 USDC"));
                assert!(state.margins[0].instrument_id.is_none());
            }
            other => panic!("expected account state, was {other:?}"),
        }
    }

    #[rstest]
    fn handle_frame_emits_account_stream_first_frame_marker_per_variant() {
        // Pins the strict-await wiring: the handler appends an
        // `AccountStreamFirstFrame` marker after any typed reports so the
        // execution consumption loop can mark readiness only after the
        // accompanying state has been applied. The marker fires even for
        // empty content frames that produce no typed reports.
        let mut handler = make_handler_with_account();
        let orders_frame: super::LighterWsFrame =
            serde_json::from_str(WS_ACCOUNT_ORDERS_UPDATE).unwrap();
        let trades_frame: super::LighterWsFrame =
            serde_json::from_str(WS_ACCOUNT_ALL_TRADES_UPDATE).unwrap();

        let positions_frame: super::LighterWsFrame = serde_json::from_value({
            let mut value: serde_json::Value =
                serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
            value["type"] = json!("subscribed/account_all_positions");
            value
        })
        .unwrap();

        let assets_frame: super::LighterWsFrame =
            serde_json::from_str(WS_ACCOUNT_ALL_ASSETS_UPDATE).unwrap();
        let user_stats_frame: super::LighterWsFrame =
            serde_json::from_str(WS_USER_STATS_UPDATE).unwrap();

        let cases = [
            (orders_frame, AccountStream::Orders),
            (trades_frame, AccountStream::Trades),
            (positions_frame, AccountStream::Positions),
            (assets_frame, AccountStream::Assets),
            (user_stats_frame, AccountStream::UserStats),
        ];

        for (frame, expected) in cases {
            let msgs = handler.handle_frame(frame, UnixNanos::from(11));
            let marker = msgs
                .iter()
                .find(|m| matches!(m, NautilusWsMessage::AccountStreamFirstFrame(_)))
                .unwrap_or_else(|| panic!("missing marker for {expected:?}"));

            match marker {
                NautilusWsMessage::AccountStreamFirstFrame(stream) => {
                    assert_eq!(*stream, expected);
                }
                other => panic!("expected AccountStreamFirstFrame, was {other:?}"),
            }

            // The marker must trail any typed reports the handler emitted
            // so the consumption loop applies state first.
            assert!(
                matches!(
                    msgs.last(),
                    Some(NautilusWsMessage::AccountStreamFirstFrame(_)),
                ),
                "marker must trail typed reports for {expected:?}",
            );
        }
    }

    #[rstest]
    #[case::account_orders_update(WS_ACCOUNT_ORDERS_UPDATE, "update/account_orders")]
    #[case::account_orders_snapshot(WS_ACCOUNT_ORDERS_UPDATE, "subscribed/account_orders")]
    #[case::account_all_trades_update(WS_ACCOUNT_ALL_TRADES_UPDATE, "update/account_all_trades")]
    #[case::account_all_trades_snapshot(
        snapshot_trade_frame_json(),
        "subscribed/account_all_trades"
    )]
    #[case::account_all_positions_update(
        WS_ACCOUNT_ALL_POSITIONS_UPDATE,
        "update/account_all_positions"
    )]
    #[case::account_all_positions_snapshot(
        WS_ACCOUNT_ALL_POSITIONS_UPDATE,
        "subscribed/account_all_positions"
    )]
    #[case::account_all_assets_update(WS_ACCOUNT_ALL_ASSETS_UPDATE, "update/account_all_assets")]
    #[case::account_all_assets_snapshot(
        WS_ACCOUNT_ALL_ASSETS_UPDATE,
        "subscribed/account_all_assets"
    )]
    #[case::user_stats_update(WS_USER_STATS_UPDATE, "update/user_stats")]
    #[case::user_stats_snapshot(WS_USER_STATS_UPDATE, "subscribed/user_stats")]
    #[case::account_tx_update(
        include_str!("../../test_data/ws_account_tx_update.json"),
        "update/account_tx"
    )]
    #[case::height_update(include_str!("../../test_data/ws_height_update.json"), "update/height")]
    #[case::height_snapshot(
        include_str!("../../test_data/ws_height_update.json"),
        "subscribed/height"
    )]
    fn route_frame_without_context_forwards_original_frame(
        #[case] fixture: &str,
        #[case] frame_type: &str,
    ) {
        let mut handler = make_handler_with_account();
        handler.exec_account = None;
        let mut original: serde_json::Value = serde_json::from_str(fixture).unwrap();
        original["type"] = json!(frame_type);
        original["unmodeled_sentinel"] = json!({"kept": [1, "two"]});
        let text = original.to_string();
        let frame: LighterWsFrame = serde_json::from_str(&text).unwrap();

        let messages = handler.route_frame(frame, &text, UnixNanos::from(11));

        assert_eq!(messages.len(), 1);

        let NautilusWsMessage::Raw(value) = &messages[0] else {
            panic!("expected raw frame, was {:?}", messages[0]);
        };

        assert_eq!(value, &original);
    }

    #[rstest]
    #[case::account_all(
        r#"{"type":"update/account_all","channel":"account_all:7","bo_positions":{},"account":7}"#
    )]
    #[case::account_market_snapshot(r#"{"type":"subscribed/account_market","channel":"account_market:4206:7","bo_position":null,"account":7}"#)]
    #[case::account_market(r#"{"type":"update/account_market","channel":"account_market:4206:7","bo_position":null,"account":7}"#)]
    fn test_binary_option_wire_frames_forward_original_payload(#[case] text: &str) {
        let mut handler = make_handler_with_account();
        let frame: LighterWsFrame = serde_json::from_str(text).unwrap();
        let original: serde_json::Value = serde_json::from_str(text).unwrap();

        let messages = handler.route_frame(frame, text, UnixNanos::from(11));

        let [NautilusWsMessage::Raw(value)] = messages.as_slice() else {
            panic!("expected a single raw frame");
        };

        assert_eq!(value, &original);
    }

    #[rstest]
    #[case::account_orders_snapshot(WS_ACCOUNT_ORDERS_UPDATE, "subscribed/account_orders", 0)]
    #[case::account_all_trades_update(WS_ACCOUNT_ALL_TRADES_UPDATE, "update/account_all_trades", 1)]
    #[case::account_all_trades_snapshot(
        snapshot_trade_frame_json(),
        "subscribed/account_all_trades",
        0
    )]
    #[case::account_all_assets_snapshot(
        WS_ACCOUNT_ALL_ASSETS_UPDATE,
        "subscribed/account_all_assets",
        0
    )]
    #[case::user_stats_snapshot(WS_USER_STATS_UPDATE, "subscribed/user_stats", 0)]
    fn route_frame_with_context_keeps_typed_routing(
        #[case] fixture: &str,
        #[case] frame_type: &str,
        #[case] expected_fills: usize,
    ) {
        let mut handler = make_handler_with_account();
        let mut typed_handler = make_handler_with_account();
        let mut original: serde_json::Value = serde_json::from_str(fixture).unwrap();
        original["type"] = json!(frame_type);
        original["unmodeled_sentinel"] = json!("ignored");
        let text = original.to_string();
        let frame: LighterWsFrame = serde_json::from_str(&text).unwrap();

        let routed = handler.route_frame(frame.clone(), &text, UnixNanos::from(11));
        let typed = typed_handler.handle_frame(frame, UnixNanos::from(11));

        let fills = routed
            .iter()
            .filter_map(|msg| match msg {
                NautilusWsMessage::ExecutionReports(reports) => Some(reports),
                _ => None,
            })
            .flatten()
            .filter(|report| matches!(report, super::ExecutionReport::Fill(_)))
            .count();

        assert_eq!(
            routed
                .iter()
                .map(std::mem::discriminant)
                .collect::<Vec<_>>(),
            typed.iter().map(std::mem::discriminant).collect::<Vec<_>>(),
        );
        assert_eq!(fills, expected_fills);
        assert_eq!(
            routed
                .iter()
                .filter(|msg| matches!(msg, NautilusWsMessage::AccountStreamFirstFrame(_)))
                .count(),
            1,
        );
        assert!(
            !routed
                .iter()
                .any(|msg| matches!(msg, NautilusWsMessage::Raw(_)))
        );
    }

    #[rstest]
    fn handle_frame_account_orders_skips_unknown_market() {
        // Build a handler with the execution context but no instrument
        // cached for the order's market_index; the handler should log and
        // emit no execution reports (the trailing readiness marker still
        // fires so `connect()` does not stall when the venue resubscribes
        // before instrument bootstrap completes).
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        handler.exec_account = Some((AccountId::from("LIGHTER-1234"), 1234));
        // No instrument inserted for market_index=0.

        let frame: super::LighterWsFrame = serde_json::from_str(WS_ACCOUNT_ORDERS_UPDATE).unwrap();
        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert!(messages.is_empty());
    }

    #[rstest]
    fn handle_frame_account_assets_invalid_timestamp_returns_empty() {
        let mut handler = make_handler_with_account();
        // u64::MAX millis overflows the seconds-to-nanos conversion in
        // `parse_millis_to_nanos`; the handler must log and emit no typed
        // account state rather than surface a partially constructed one.
        // The trailing readiness marker is still emitted so `connect()`
        // does not stall if the venue ever sends a malformed timestamp on
        // the initial frame.
        let frame_json = r#"{
            "type": "update/account_all_assets",
            "channel": "account_all_assets:1234",
            "timestamp": 18446744073709551615,
            "assets": {
                "0": {
                    "symbol": "USDC",
                    "asset_id": 0,
                    "balance": "100.000000",
                    "locked_balance": "1.000000"
                }
            }
        }"#;
        let frame: super::LighterWsFrame = serde_json::from_str(frame_json).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert!(messages.is_empty());
    }

    #[rstest]
    fn handle_frame_account_all_orders_routes_to_execution_reports() {
        // The `update/account_all_orders` variant lacks the per-account
        // top-level `account` and `nonce` fields that `account_orders`
        // carries, but the handler should treat them identically.
        let mut handler = make_handler_with_account();
        let frame_json = r#"{
            "type": "update/account_all_orders",
            "channel": "account_all_orders:1234",
            "orders": {
                "0": [{
                    "order_index": 281476929510110,
                    "client_order_index": 42,
                    "order_id": "281476929510110",
                    "client_order_id": "42",
                    "market_index": 0,
                    "owner_account_index": 1234,
                    "initial_base_amount": "0.0050",
                    "price": "2352.74",
                    "nonce": 9182390020,
                    "remaining_base_amount": "0.0050",
                    "is_ask": true,
                    "base_size": 50,
                    "base_price": 235274,
                    "filled_base_amount": "0.0000",
                    "filled_quote_amount": "0.000000",
                    "side": "sell",
                    "type": "limit",
                    "time_in_force": "good-till-time",
                    "reduce_only": false,
                    "trigger_price": "0.00",
                    "order_expiry": 1780360584479,
                    "status": "open",
                    "trigger_status": "na",
                    "trigger_time": 0,
                    "parent_order_index": 0,
                    "parent_order_id": "0",
                    "to_trigger_order_id_0": "0",
                    "to_trigger_order_id_1": "0",
                    "to_cancel_order_id_0": "0",
                    "integrator_fee_collector_index": "0",
                    "integrator_taker_fee": "0",
                    "integrator_maker_fee": "0",
                    "block_height": 227535532,
                    "timestamp": 1777941383576,
                    "created_at": 1777941383576,
                    "updated_at": 1777941383576,
                    "transaction_time": 1777941383576735
                }]
            }
        }"#;
        let frame: super::LighterWsFrame = serde_json::from_str(frame_json).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::ExecutionReports(reports) => {
                assert_eq!(reports.len(), 1);

                match &reports[0] {
                    super::ExecutionReport::Order(order) => {
                        assert_eq!(order.order_id, "281476929510110");
                    }
                    other => panic!("expected order report, was {other:?}"),
                }
            }
            other => panic!("expected execution reports, was {other:?}"),
        }
    }

    fn snapshot_trade_frame_json() -> &'static str {
        r#"{
            "type": "subscribed/account_all_trades",
            "channel": "account_all_trades:1234",
            "trades": [{
                "trade_id": 19209006902,
                "trade_id_str": "19209006902",
                "tx_hash": "000000128b1ee814",
                "type": "trade",
                "market_id": 0,
                "size": "0.1336",
                "price": "2352.73",
                "usd_amount": "314.324728",
                "ask_id": 281476929510102,
                "bid_id": 562947905631053,
                "ask_client_id": 0,
                "bid_client_id": 7001011966,
                "ask_account_id": 91249,
                "bid_account_id": 1234,
                "is_maker_ask": true,
                "block_height": 227535535,
                "timestamp": 1777941384181,
                "transaction_time": 1777941384181586
            }],
            "total_volume": "100.0",
            "monthly_volume": "100.0",
            "weekly_volume": "100.0",
            "daily_volume": "100.0"
        }"#
    }

    #[rstest]
    fn handle_frame_account_all_trades_snapshot_is_dropped_with_context() {
        let mut handler = make_handler_with_account();
        // With execution context active the snapshot must be dropped to
        // avoid replaying historical fills as live FillReports on reconnect.
        // The trailing readiness marker is still emitted so `connect()`
        // observes the trades stream as having delivered.
        let frame: super::LighterWsFrame =
            serde_json::from_str(snapshot_trade_frame_json()).unwrap();

        let messages = strip_account_marker(handler.handle_frame(frame, UnixNanos::from(11)));

        assert!(messages.is_empty());
    }

    #[rstest]
    fn handle_frame_market_stats_emits_mark_index_and_funding_updates() {
        let mut handler = make_handler_with_account();
        let frame: super::LighterWsFrame =
            serde_json::from_str(WS_MARKET_STATS_UPDATE_SINGLE).unwrap();

        let messages = handler.handle_frame(frame, UnixNanos::from(11));

        assert_eq!(messages.len(), 3);

        match &messages[0] {
            NautilusWsMessage::MarkPrice(update) => {
                assert_eq!(update.instrument_id.to_string(), "ETH-PERP.LIGHTER");
                assert_eq!(update.value, Price::from("2064.47"));
                assert_eq!(update.ts_event, UnixNanos::from(1_774_883_844_933_000_000));
            }
            event => panic!("expected mark price update, was {event:?}"),
        }

        match &messages[1] {
            NautilusWsMessage::IndexPrice(update) => {
                assert_eq!(update.instrument_id.to_string(), "ETH-PERP.LIGHTER");
                assert_eq!(update.value, Price::from("2064.48"));
            }
            event => panic!("expected index price update, was {event:?}"),
        }

        match &messages[2] {
            NautilusWsMessage::FundingRate(update) => {
                assert_eq!(update.instrument_id.to_string(), "ETH-PERP.LIGHTER");
                assert_eq!(update.rate, Decimal::new(1, 8));
                assert_eq!(update.next_funding_ns, None);
            }
            event => panic!("expected funding rate update, was {event:?}"),
        }
    }

    #[rstest]
    fn handle_frame_market_stats_all_emits_mark_index_and_funding_updates() {
        let mut handler = make_handler_with_account();
        let frame: super::LighterWsFrame =
            serde_json::from_str(WS_MARKET_STATS_UPDATE_ALL).unwrap();

        let messages = handler.handle_frame(frame, UnixNanos::from(11));

        assert_eq!(messages.len(), 3);
        assert!(matches!(&messages[0], NautilusWsMessage::MarkPrice(_)));
        assert!(matches!(&messages[1], NautilusWsMessage::IndexPrice(_)));
        assert!(matches!(&messages[2], NautilusWsMessage::FundingRate(_)));

        match &messages[0] {
            NautilusWsMessage::MarkPrice(update) => {
                assert_eq!(update.instrument_id.to_string(), "ETH-PERP.LIGHTER");
                assert_eq!(update.value, Price::from("2064.47"));
            }
            event => panic!("expected mark price update, was {event:?}"),
        }

        match &messages[2] {
            NautilusWsMessage::FundingRate(update) => {
                assert_eq!(update.rate, Decimal::new(1, 8));
                assert_eq!(update.next_funding_ns, None);
            }
            event => panic!("expected funding rate update, was {event:?}"),
        }
    }

    #[rstest]
    fn handle_frame_spot_market_stats_emits_index_update() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        handler.instruments.insert(2048, stub_eth_spot_instrument());
        let frame: super::LighterWsFrame =
            serde_json::from_str(WS_SPOT_MARKET_STATS_UPDATE_SINGLE).unwrap();

        let messages = handler.handle_frame(frame, UnixNanos::from(11));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::IndexPrice(update) => {
                assert_eq!(update.instrument_id.to_string(), "ETH-SPOT.LIGHTER");
                assert_eq!(update.value, Price::from("1.00"));
            }
            event => panic!("expected spot index price update, was {event:?}"),
        }
    }

    #[rstest]
    fn handle_frame_spot_market_stats_all_emits_index_update() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        handler.instruments.insert(2048, stub_eth_spot_instrument());
        let frame: super::LighterWsFrame =
            serde_json::from_str(WS_SPOT_MARKET_STATS_UPDATE_ALL).unwrap();

        let messages = handler.handle_frame(frame, UnixNanos::from(11));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::IndexPrice(update) => {
                assert_eq!(update.instrument_id.to_string(), "ETH-SPOT.LIGHTER");
                assert_eq!(update.value, Price::from("1.00"));
            }
            event => panic!("expected spot index price update, was {event:?}"),
        }
    }

    #[rstest]
    #[case(LighterWsChannel::OrderBook(0), "order_book:0", "order_book/0")]
    #[case(LighterWsChannel::Trade(7), "trade:7", "trade/7")]
    #[case(LighterWsChannel::Ticker(2), "ticker:2", "ticker/2")]
    #[case(LighterWsChannel::Height, "height", "height")]
    #[case(
        LighterWsChannel::MarketStats(LighterMarketSelection::All),
        "market_stats:all",
        "market_stats/all"
    )]
    #[case(
        LighterWsChannel::SpotMarketStats(LighterMarketSelection::Market(2048)),
        "spot_market_stats:2048",
        "spot_market_stats/2048"
    )]
    #[case(
        LighterWsChannel::OrderBook(4095),
        "order_book:4095",
        "order_book/4095"
    )]
    #[case(
        LighterWsChannel::SpotMarketStats(LighterMarketSelection::Market(50_000)),
        "spot_market_stats:50000",
        "spot_market_stats/50000"
    )]
    #[case(
        LighterWsChannel::Candle {
            market_index: 40_000,
            resolution: LighterCandleResolution::OneHour,
        },
        "candle:40000:1h",
        "candle/40000/1h"
    )]
    #[case(
        LighterWsChannel::AccountOrders { market_index: 0, account_index: 1234 },
        "account_orders:0:1234",
        "account_orders/0/1234",
    )]
    fn topic_and_subscription_round_trip(
        #[case] channel: LighterWsChannel,
        #[case] expected_topic: &str,
        #[case] expected_subscription: &str,
    ) {
        assert_eq!(channel.topic_key(), expected_topic);
        assert_eq!(channel.subscription_channel(), expected_subscription);
    }

    #[rstest]
    #[case("order_book:0", Some(0))]
    #[case("trade:42", Some(42))]
    #[case("order_book:4095", Some(4095))]
    #[case("trade:40000", Some(40_000))]
    #[case("market_stats:50000", Some(50_000))]
    #[case("height", None)]
    #[case("malformed", None)]
    fn market_index_extraction(#[case] topic: &str, #[case] expected: Option<i64>) {
        assert_eq!(market_index_from_topic(topic), expected);
    }

    #[rstest]
    #[case("order_book:0", Some(0))]
    #[case("order_book:42", Some(42))]
    #[case("order_book:40000", Some(40_000))]
    #[case("trade:42", None)]
    #[case("ticker:2", None)]
    #[case("market_stats:0", None)]
    #[case("height", None)]
    #[case("order_book:not-an-int", None)]
    fn order_book_market_index_only_matches_order_book_channel(
        #[case] topic: &str,
        #[case] expected: Option<i64>,
    ) {
        assert_eq!(order_book_market_index_from_topic(topic), expected);
    }

    #[rstest]
    #[case(LighterWsChannel::AccountAll(1234), true)]
    #[case(LighterWsChannel::OrderBook(0), false)]
    #[case(LighterWsChannel::AccountAllPositions(1), true)]
    #[case(LighterWsChannel::Trade(0), false)]
    fn requires_auth_classification(#[case] channel: LighterWsChannel, #[case] expected: bool) {
        assert_eq!(channel.requires_auth(), expected);
    }

    #[rstest]
    fn handler_command_subscribe_debug_redacts_auth_token() {
        let token = "schnorr-signature-bytes-do-not-leak";

        let cmd = HandlerCommand::Subscribe {
            channel: LighterWsChannel::AccountAll(1234),
            auth: Some(SecretString::from(token)),
            response_tx: None,
        };

        let dbg = format!("{cmd:?}");

        assert!(
            !dbg.contains(token),
            "Debug output must not contain the auth token, found: {dbg}",
        );
        assert!(dbg.contains(REDACTED));
    }

    #[tokio::test]
    async fn send_tx_command_returns_handler_send_error_without_active_client() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();

        cmd_tx
            .send(HandlerCommand::SendTx {
                id: None,
                tx_type: LighterTxType::CreateOrder as u8,
                tx_info: serde_json::value::RawValue::from_string(
                    r#"{"AccountIndex":12345,"Nonce":42}"#.to_string(),
                )
                .unwrap(),
                connection_epoch: 0,
                response_tx,
            })
            .unwrap();

        drop(cmd_tx);
        drop(raw_tx);

        let next = tokio::time::timeout(Duration::from_secs(2), handler.next())
            .await
            .expect("timed out waiting for handler to drain command");
        let result = response_rx.await.expect("sendTx response channel closed");

        assert!(next.is_none());

        let Err(LighterWsError::Client(message)) = result else {
            panic!("expected client send error, was {result:?}");
        };

        assert!(message.contains("no active WebSocket client"));
    }

    #[tokio::test]
    async fn resubscribe_order_book_command_skips_when_reference_removed() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let subscriptions = SubscriptionState::new(':');
        let topic = LighterWsChannel::OrderBook(0).topic_key();
        assert!(subscriptions.add_reference(&topic));
        assert!(subscriptions.remove_reference(&topic));

        let mut handler = FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, subscriptions.clone());
        handler.book.delta_subs.insert(0);

        let (completion, result) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(HandlerCommand::RecoverBook {
                market_index: 0,
                cancel: CancellationToken::new(),
                gate: SnapshotGate::default(),
                completion,
            })
            .expect("queue resync");

        drop(cmd_tx);
        drop(raw_tx);

        let next = tokio::time::timeout(Duration::from_secs(2), handler.next())
            .await
            .expect("timed out waiting for handler to drain command");

        assert!(next.is_none());
        assert!(subscriptions.pending_subscribe_topics().is_empty());
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert!(result.await.is_err());
    }

    #[tokio::test]
    async fn resubscribe_order_book_queues_when_inflight_is_at_cap() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let subscriptions = SubscriptionState::new(':');
        let topic = LighterWsChannel::OrderBook(0).topic_key();
        assert!(subscriptions.add_reference(&topic));

        let mut handler = FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, subscriptions);
        handler.book.delta_subs.insert(0);
        saturate_subscription_gate(&mut handler);

        let (completion, _rx) = tokio::sync::oneshot::channel();
        handler.queue_book_replacement(
            0,
            BookWrite {
                cancel: CancellationToken::new(),
                gate: SnapshotGate::default(),
                completion,
            },
        );

        handler.pump_pending_subscribes().await;

        assert_eq!(handler.inflight_subs.len(), SUBSCRIBE_INFLIGHT_MAX);
        assert!(
            handler
                .pending_subs
                .iter()
                .any(|(topic, _)| *topic == Ustr::from("order_book:0")),
        );
    }

    fn stub_candle(
        t: i64,
        open: i64,
        high: i64,
        low: i64,
        close: i64,
        volume_ticks: i64,
    ) -> LighterWsCandle {
        LighterWsCandle {
            t,
            o: Decimal::new(open, 2),
            h: Decimal::new(high, 2),
            l: Decimal::new(low, 2),
            c: Decimal::new(close, 2),
            v: Decimal::new(volume_ticks, 4),
            quote_volume: Decimal::ZERO,
            i: 0,
        }
    }

    fn candle_frame(channel: &str, candle: LighterWsCandle, is_snapshot: bool) -> LighterWsFrame {
        if is_snapshot {
            LighterWsFrame::CandleSnapshot {
                channel: Ustr::from(channel),
                candles: vec![candle],
                timestamp: 0,
            }
        } else {
            LighterWsFrame::Candle {
                channel: Ustr::from(channel),
                candles: vec![candle],
                timestamp: 0,
            }
        }
    }

    #[rstest]
    fn handle_candles_first_observation_caches_without_emit() {
        let mut handler = make_handler_with_account();
        let frame = candle_frame(
            "candle:0:1m",
            stub_candle(1_000_000, 10_000, 10_000, 10_000, 10_000, 10_000),
            true,
        );

        let messages = handler.handle_frame(frame, UnixNanos::from(99));

        assert!(messages.is_empty(), "first observation must not emit");
        let key = (0_i64, LighterCandleResolution::OneMinute);
        assert_eq!(handler.last_candles.get(&key).map(|c| c.t), Some(1_000_000));
    }

    #[rstest]
    fn handle_candles_t_advance_emits_bar_for_previous_candle() {
        let mut handler = make_handler_with_account();
        let prev = stub_candle(1_000_000, 10_000, 11_000, 9_900, 10_500, 10_000);
        let next = stub_candle(1_060_000, 10_500, 10_600, 10_450, 10_550, 20_000);
        let next_t = next.t;
        handler.handle_frame(candle_frame("candle:0:1m", prev, true), UnixNanos::from(1));

        let messages =
            handler.handle_frame(candle_frame("candle:0:1m", next, false), UnixNanos::from(2));

        assert_eq!(messages.len(), 1);

        match &messages[0] {
            NautilusWsMessage::Bar(bar) => {
                // The emitted bar reflects the previous (closed) candle, not the new one.
                assert_eq!(bar.open, Price::from("100.00"));
                assert_eq!(bar.high, Price::from("110.00"));
                assert_eq!(bar.low, Price::from("99.00"));
                assert_eq!(bar.close, Price::from("105.00"));
                assert_eq!(bar.volume, Quantity::from("1.0000"));
                assert_eq!(bar.ts_event, UnixNanos::from(1_000_000 * 1_000_000));
            }
            other => panic!("expected Bar message, was {other:?}"),
        }

        let cached = handler
            .last_candles
            .get(&(0_i64, LighterCandleResolution::OneMinute))
            .expect("cache populated");
        assert_eq!(cached.t, next_t);
    }

    #[rstest]
    fn handle_candles_same_t_updates_cache_without_emit() {
        let mut handler = make_handler_with_account();
        let initial = stub_candle(1_000_000, 10_000, 10_050, 9_950, 10_025, 5_000);
        let same_t_updated = stub_candle(1_000_000, 10_000, 10_100, 9_950, 10_075, 7_500);
        let same_t_h = same_t_updated.h;
        let same_t_c = same_t_updated.c;
        handler.handle_frame(
            candle_frame("candle:0:1m", initial, true),
            UnixNanos::from(1),
        );

        let messages = handler.handle_frame(
            candle_frame("candle:0:1m", same_t_updated, false),
            UnixNanos::from(2),
        );

        assert!(messages.is_empty(), "same-`t` update must not emit");
        let cached = handler
            .last_candles
            .get(&(0_i64, LighterCandleResolution::OneMinute))
            .expect("cache populated");
        assert_eq!(cached.h, same_t_h);
        assert_eq!(cached.c, same_t_c);
    }

    #[rstest]
    fn handle_candles_regressed_t_is_skipped() {
        let mut handler = make_handler_with_account();
        let initial = stub_candle(2_000_000, 10_000, 10_000, 10_000, 10_000, 5_000);
        let regressed = stub_candle(1_000_000, 9_000, 9_000, 9_000, 9_000, 5_000);
        let initial_t = initial.t;
        handler.handle_frame(
            candle_frame("candle:0:1m", initial, true),
            UnixNanos::from(1),
        );

        let messages = handler.handle_frame(
            candle_frame("candle:0:1m", regressed, false),
            UnixNanos::from(2),
        );

        assert!(messages.is_empty(), "regressed `t` must not emit");
        let cached = handler
            .last_candles
            .get(&(0_i64, LighterCandleResolution::OneMinute))
            .expect("cache populated");
        // Regressed frame is skipped entirely; cache stays on the original entry.
        assert_eq!(cached.t, initial_t);
    }

    #[rstest]
    fn handle_candles_unknown_market_returns_empty() {
        let mut handler = make_handler_with_account();
        let frame = candle_frame(
            "candle:99:1m",
            stub_candle(1_000_000, 10_000, 10_000, 10_000, 10_000, 5_000),
            true,
        );

        let messages = handler.handle_frame(frame, UnixNanos::from(1));

        assert!(messages.is_empty());
    }

    #[rstest]
    fn handle_unsubscribe_ack_clears_only_matching_candle_key() {
        let mut handler = make_handler_with_account();
        handler.last_candles.insert(
            (0, LighterCandleResolution::OneMinute),
            stub_candle(1, 0, 0, 0, 0, 0),
        );
        handler.last_candles.insert(
            (0, LighterCandleResolution::FiveMinute),
            stub_candle(2, 0, 0, 0, 0, 0),
        );
        handler.subscriptions.mark_unsubscribe("candle:0:1m");

        let payload = json!({"type": "unsubscribed", "channel": "candle:0:1m"});
        let (matched, _) = handle_control_text(&mut handler, &payload.to_string());

        assert!(matched);
        assert!(
            handler
                .last_candles
                .get(&(0, LighterCandleResolution::OneMinute))
                .is_none(),
        );
        assert!(
            handler
                .last_candles
                .get(&(0, LighterCandleResolution::FiveMinute))
                .is_some(),
        );
    }

    #[rstest]
    #[case::well_formed("candle:0:1m", Some((0, LighterCandleResolution::OneMinute)))]
    #[case::weekly("candle:3:1w", Some((3, LighterCandleResolution::OneWeek)))]
    #[case::widened_id("candle:40000:1h", Some((40_000, LighterCandleResolution::OneHour)))]
    #[case::other_kind("order_book:0", None)]
    #[case::missing_resolution("candle:0", None)]
    #[case::bad_market("candle:notanint:1m", None)]
    #[case::bad_resolution("candle:0:bogus", None)]
    fn test_candle_market_and_resolution_from_topic(
        #[case] topic: &str,
        #[case] expected: Option<(i64, LighterCandleResolution)>,
    ) {
        assert_eq!(candle_market_and_resolution_from_topic(topic), expected);
    }

    // Pins the `#[from] SendError` derive that `.map_err(LighterWsError::Transport)` relies on.
    #[rstest]
    #[case::closed(SendError::Closed)]
    #[case::invalid_input(SendError::InvalidInput("pong payload too large".into()))]
    #[case::timeout(SendError::Timeout)]
    #[case::write_timeout(SendError::WriteTimeout)]
    #[case::connection_changed(SendError::ConnectionChanged)]
    #[case::broken_pipe(SendError::BrokenPipe("writer dropped".into()))]
    fn send_error_converts_into_transport_variant(#[case] send_error: SendError) {
        let err: LighterWsError = send_error.into();
        assert!(
            matches!(err, LighterWsError::Transport(_)),
            "expected Transport variant, was {err:?}",
        );
    }

    #[tokio::test]
    async fn subscribe_command_parks_in_pending_subs_when_inflight_at_cap() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));

        // Saturate the gate so the pump cannot dispatch the queued subscribe
        saturate_subscription_gate(&mut handler);

        cmd_tx
            .send(HandlerCommand::Subscribe {
                channel: LighterWsChannel::Candle {
                    market_index: 0,
                    resolution: LighterCandleResolution::OneMinute,
                },
                auth: None,
                response_tx: None,
            })
            .expect("queue subscribe");

        drop(cmd_tx);
        drop(raw_tx);

        let next = tokio::time::timeout(Duration::from_secs(2), handler.next())
            .await
            .expect("timed out waiting for handler to drain command");

        assert!(next.is_none());
        assert_eq!(handler.inflight_subs.len(), SUBSCRIBE_INFLIGHT_MAX);
        assert_eq!(handler.pending_subs.len(), 1);
        assert_eq!(handler.subscription_attempts.len(), 1);
        assert_eq!(handler.pending_subs[0].0, Ustr::from("candle:0:1m"));
    }

    #[tokio::test]
    async fn unsubscribe_drops_queued_subscribe_while_gate_full() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));

        // Saturate the gate so the queued subscribe cannot dispatch before the unsubscribe
        saturate_subscription_gate(&mut handler);

        cmd_tx
            .send(HandlerCommand::Subscribe {
                channel: LighterWsChannel::Trade(0),
                auth: None,
                response_tx: None,
            })
            .expect("queue subscribe");

        cmd_tx
            .send(HandlerCommand::Unsubscribe {
                channel: LighterWsChannel::Trade(0),
            })
            .expect("queue unsubscribe");

        drop(cmd_tx);
        drop(raw_tx);

        let next = tokio::time::timeout(Duration::from_secs(2), handler.next())
            .await
            .expect("timed out waiting for handler to drain commands");

        assert!(next.is_none());
        assert!(handler.pending_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
    }

    #[tokio::test]
    async fn rejected_book_stays_unsubscribed_when_other_consumer_leaves_first() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));

        let channel = LighterWsChannel::OrderBook(0);
        let topic = channel.topic_key();
        handler.book.delta_subs.insert(0);
        handler.book.depth_subs.insert(0);
        handler.subscriptions.add_reference(&topic);
        handler.subscriptions.add_reference(&topic);
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, channel.clone(), Some(response_tx));
        handler
            .handle_control_value(&serde_json::json!({"code": 30012, "channel": "order_book:0"}));
        let rejection = response_rx.try_recv();

        // The other consumer leaves while the rejected one still holds its reference
        cmd_tx
            .send(HandlerCommand::SetDepthSub {
                market_index: 0,
                subscribed: false,
            })
            .unwrap();

        assert!(futures_util::poll!(Box::pin(handler.next())).is_pending());
        handler.subscriptions.remove_reference(&topic);
        handler.subscriptions.remove_reference(&topic);

        cmd_tx
            .send(HandlerCommand::SetBookDeltasSub {
                market_index: 0,
                subscribed: false,
            })
            .unwrap();

        cmd_tx
            .send(HandlerCommand::Subscribe {
                channel,
                auth: None,
                response_tx: None,
            })
            .unwrap();

        assert!(futures_util::poll!(Box::pin(handler.next())).is_pending());

        assert!(matches!(rejection, Ok(Err(_))), "{rejection:?}");
        assert!(handler.book.delta_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert!(handler.inflight_subs.is_empty());
    }

    #[rstest]
    #[case::waiting(false)]
    #[case::accepted(true)]
    #[tokio::test]
    async fn book_resubscribe_is_canceled_when_last_rejected_consumer_leaves(
        #[case] accepted: bool,
    ) {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));

        let channel = LighterWsChannel::OrderBook(0);
        handler.subscriptions.add_reference(&channel.topic_key());
        handler.book.depth_subs.insert(0);
        let topic = channel.topic_key();
        mark_subscription_inflight(&mut handler, channel.clone(), None);

        if accepted {
            handler.inflight_subs.clear();
            handler.subscription_attempts.clear();
            handler.subscriptions.confirm_subscribe(&topic);
        }

        handler.subscriptions.remove_reference(&topic);
        cmd_tx
            .send(HandlerCommand::SetDepthSub {
                market_index: 0,
                subscribed: false,
            })
            .unwrap();

        cmd_tx
            .send(HandlerCommand::Subscribe {
                channel,
                auth: None,
                response_tx: None,
            })
            .unwrap();

        assert!(futures_util::poll!(Box::pin(handler.next())).is_pending());

        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert!(handler.book.expected.is_empty());
        assert_eq!(handler.subscriptions.pending_unsubscribe_topics(), [topic]);
    }

    #[tokio::test]
    async fn reconnect_requeues_attempt_with_new_generation() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));

        saturate_subscription_gate(&mut handler);
        handler.queue_subscribe(LighterWsChannel::Trade(0), None, None);
        let old_generation = handler.pending_subs[0].1;

        raw_tx
            .send((7, Message::Text(RECONNECTED.to_string().into())))
            .expect("queue reconnect sentinel");

        let next = tokio::time::timeout(Duration::from_secs(2), handler.next())
            .await
            .expect("timed out waiting for reconnect");

        assert!(matches!(next, Some(NautilusWsMessage::Reconnected { .. })));
        assert!(handler.inflight_subs.is_empty());
        assert_eq!(handler.pending_subs.len(), 1);
        assert_eq!(handler.pending_subs[0].0, Ustr::from("trade:0"));
        assert_ne!(handler.pending_subs[0].1, old_generation);
        assert_eq!(
            handler.subscription_attempts[&Ustr::from("trade:0")].generation,
            handler.pending_subs[0].1,
        );
    }

    #[rstest]
    #[tokio::test]
    async fn pump_releases_inflight_slot_and_schedules_send_failure_retry() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));

        // No active client, so every dispatch fails; the gate must not leak slots
        for market_index in 0..3 {
            handler.queue_subscribe(LighterWsChannel::Trade(market_index), None, None);
        }

        handler.pump_pending_subscribes().await;

        assert!(handler.pending_subs.is_empty());
        assert!(handler.inflight_subs.is_empty());
        assert_eq!(handler.subscription_attempts.len(), 3);
        assert!(
            handler
                .subscription_attempts
                .values()
                .all(|attempt| attempt.retries == 1),
        );
        assert_eq!(handler.subscription_retries.len(), 3);
    }

    #[rstest]
    fn subscribed_control_frame_releases_inflight_slot() {
        let mut handler = make_handler_with_account();
        mark_subscription_inflight(
            &mut handler,
            LighterWsChannel::Candle {
                market_index: 0,
                resolution: LighterCandleResolution::OneMinute,
            },
            None,
        );

        let (matched, msg) = handle_control_text(
            &mut handler,
            r#"{"type":"subscribed","channel":"candle:0:1m"}"#,
        );

        assert!(matched);
        assert!(msg.is_none());
        assert!(
            !handler
                .inflight_subs
                .contains_key(&Ustr::from("candle:0:1m"))
        );
        assert!(handler.subscription_attempts.is_empty());
    }

    #[rstest]
    #[case::top_level(
        r#"{"type":"error","code":30003,"message":"Already Subscribed to : account_all_orders:12345"}"#
    )]
    #[case::nested(
        r#"{"error":{"code":30003,"message":"Already Subscribed to : account_all_orders:12345"}}"#
    )]
    #[case::nested_typed(
        r#"{"type":"error","error":{"code":30003,"message":"Already Subscribed to : account_all_orders:12345"}}"#
    )]
    fn already_subscribed_confirms_matching_inflight_topic(#[case] payload: &str) {
        let mut handler = make_handler_with_account();
        mark_subscription_inflight(
            &mut handler,
            LighterWsChannel::AccountAllOrders(12345),
            None,
        );

        let (matched, msg) = handle_control_text(&mut handler, payload);

        assert!(matched);
        assert!(msg.is_none());
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscriptions.pending_subscribe_topics().is_empty());
        assert_eq!(handler.subscriptions.len(), 1);
    }

    #[rstest]
    fn already_subscribed_does_not_confirm_unmatched_topic() {
        let mut handler = make_handler_with_account();
        let inflight = "account_all_orders:12345";
        mark_subscription_inflight(
            &mut handler,
            LighterWsChannel::AccountAllOrders(12345),
            None,
        );

        let (matched, msg) = handle_control_text(
            &mut handler,
            r#"{"type":"error","code":30003,"message":"Already Subscribed to : account_all_trades:12345"}"#,
        );

        assert!(matched);
        assert!(msg.is_none());
        assert!(handler.inflight_subs.contains_key(&Ustr::from(inflight)));
        assert_eq!(
            handler.subscriptions.pending_subscribe_topics(),
            vec![inflight]
        );
        assert_eq!(handler.subscriptions.len(), 0);
    }

    #[tokio::test]
    async fn duplicate_queued_and_inflight_topics_share_one_generation() {
        let mut handler = make_handler_with_account();
        let (response_tx_1, mut response_rx_1) = tokio::sync::oneshot::channel();
        let (response_tx_2, mut response_rx_2) = tokio::sync::oneshot::channel();
        let (response_tx_3, mut response_rx_3) = tokio::sync::oneshot::channel();
        let channel = LighterWsChannel::Trade(7);

        handler.queue_subscribe(channel.clone(), None, Some(response_tx_1));
        let generation = handler.pending_subs[0].1;
        handler.queue_subscribe(channel.clone(), None, Some(response_tx_2));

        assert_eq!(handler.pending_subs.len(), 1);
        assert_eq!(handler.subscription_attempts.len(), 1);
        assert_eq!(
            handler.subscription_attempts[&Ustr::from("trade:7")]
                .response_txs
                .len(),
            2,
        );

        let (topic, queued_generation) = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(topic, queued_generation);
        handler.queue_subscribe(channel, None, Some(response_tx_3));

        assert_eq!(queued_generation, generation);
        assert!(handler.pending_subs.is_empty());
        assert_eq!(handler.inflight_subs.len(), 1);
        assert_eq!(
            handler.subscription_attempts[&Ustr::from("trade:7")]
                .response_txs
                .len(),
            3,
        );
        assert!(matches!(
            response_rx_1.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));
        assert!(matches!(
            response_rx_2.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));
        assert!(matches!(
            response_rx_3.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));

        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);

        assert_eq!(response_rx_1.await.unwrap(), Ok(()));
        assert_eq!(response_rx_2.await.unwrap(), Ok(()));
        assert_eq!(response_rx_3.await.unwrap(), Ok(()));
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
    }

    #[tokio::test]
    async fn changed_inflight_auth_waits_for_serialized_successor() {
        let mut handler = make_handler_with_account();
        let channel = LighterWsChannel::AccountAllOrders(12345);
        let topic = Ustr::from(channel.topic_key().as_str());
        let (old_tx, old_rx) = tokio::sync::oneshot::channel();
        let (fresh_tx, mut fresh_rx) = tokio::sync::oneshot::channel();

        handler.queue_subscribe(
            channel.clone(),
            Some(SecretString::from("old-token")),
            Some(old_tx),
        );
        let (queued_topic, old_generation) = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(queued_topic, old_generation);
        handler.queue_subscribe(
            channel,
            Some(SecretString::from("fresh-token")),
            Some(fresh_tx),
        );

        let attempt = &handler.subscription_attempts[&topic];
        assert_eq!(
            attempt.auth.as_ref().map(SecretString::expose_secret),
            Some("old-token")
        );
        assert_eq!(
            attempt
                .pending_auth
                .as_ref()
                .map(SecretString::expose_secret),
            Some("fresh-token")
        );
        assert_eq!(attempt.response_txs.len(), 1);
        assert_eq!(attempt.pending_response_txs.len(), 1);

        assert!(handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));
        assert_eq!(old_rx.await.unwrap(), Ok(()));
        assert!(matches!(
            fresh_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));
        let attempt = &handler.subscription_attempts[&topic];
        assert_ne!(attempt.generation, old_generation);
        assert_eq!(
            attempt.auth.as_ref().map(SecretString::expose_secret),
            Some("fresh-token")
        );
        assert!(attempt.pending_auth.is_none());
        assert_eq!(
            handler.pending_subs.front(),
            Some(&(topic, attempt.generation)),
        );

        let (_, fresh_generation) = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(topic, fresh_generation);

        // The predecessor's trailing typed snapshot must not complete the
        // dispatched successor.
        assert!(!handler.complete_subscription(topic.as_str(), CompletionKind::Typed));
        assert!(matches!(
            fresh_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));
        assert_eq!(
            handler.subscription_attempts[&topic].generation,
            fresh_generation,
        );

        assert!(handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));
        assert_eq!(fresh_rx.await.unwrap(), Ok(()));
        assert!(handler.subscription_attempts.is_empty());
    }

    #[tokio::test]
    async fn stale_typed_frame_does_not_complete_fresh_attempt_after_predecessor_removed() {
        let mut handler = make_handler_with_account();
        let channel = LighterWsChannel::AccountAllOrders(12345);
        let topic = Ustr::from(channel.topic_key().as_str());
        let (old_tx, old_rx) = tokio::sync::oneshot::channel();
        let (fresh_tx, mut fresh_rx) = tokio::sync::oneshot::channel();

        // Predecessor completes on its control ack and is removed before any
        // pending auth exists.
        handler.queue_subscribe(
            channel.clone(),
            Some(SecretString::from("old-token")),
            Some(old_tx),
        );
        let (queued_topic, old_generation) = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(queued_topic, old_generation);
        assert!(handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));
        assert_eq!(old_rx.await.unwrap(), Ok(()));
        assert!(handler.subscription_attempts.is_empty());

        // The fresh command then creates and dispatches a brand-new attempt.
        handler.queue_subscribe(
            channel,
            Some(SecretString::from("fresh-token")),
            Some(fresh_tx),
        );
        let (_, fresh_generation) = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(topic, fresh_generation);

        // The predecessor's trailing typed snapshot must not complete it.
        assert!(!handler.complete_subscription(topic.as_str(), CompletionKind::Typed));
        assert!(matches!(
            fresh_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));
        assert_eq!(
            handler.subscription_attempts[&topic].generation,
            fresh_generation,
        );

        assert!(handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));
        assert_eq!(fresh_rx.await.unwrap(), Ok(()));
        assert!(handler.subscription_attempts.is_empty());
    }

    #[tokio::test]
    async fn changed_queued_auth_updates_existing_generation_before_dispatch() {
        let mut handler = make_handler_with_account();
        let channel = LighterWsChannel::AccountAllOrders(12345);
        let topic = Ustr::from(channel.topic_key().as_str());
        let (old_tx, old_rx) = tokio::sync::oneshot::channel();
        let (fresh_tx, fresh_rx) = tokio::sync::oneshot::channel();

        handler.queue_subscribe(
            channel.clone(),
            Some(SecretString::from("old-token")),
            Some(old_tx),
        );
        let generation = handler.pending_subs[0].1;
        handler.queue_subscribe(
            channel,
            Some(SecretString::from("fresh-token")),
            Some(fresh_tx),
        );

        assert_eq!(handler.pending_subs.len(), 1);
        assert_eq!(handler.pending_subs[0], (topic, generation));
        let attempt = &handler.subscription_attempts[&topic];
        assert_eq!(attempt.generation, generation);
        assert_eq!(
            attempt.auth.as_ref().map(SecretString::expose_secret),
            Some("fresh-token")
        );
        assert!(attempt.pending_auth.is_none());
        assert_eq!(attempt.response_txs.len(), 2);
        assert!(attempt.pending_response_txs.is_empty());

        handler.pending_subs.pop_front();
        handler.inflight_subs.insert(topic, generation);
        assert!(handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));
        assert_eq!(old_rx.await.unwrap(), Ok(()));
        assert_eq!(fresh_rx.await.unwrap(), Ok(()));
    }

    #[rstest]
    fn second_reconnect_folds_pending_auth_into_requeued_generation() {
        let mut handler = make_handler_with_account();
        let channel = LighterWsChannel::AccountAllOrders(12345);
        let topic = Ustr::from(channel.topic_key().as_str());
        let (old_tx, mut old_rx) = tokio::sync::oneshot::channel();
        let (fresh_tx, mut fresh_rx) = tokio::sync::oneshot::channel();

        handler.queue_subscribe(
            channel.clone(),
            Some(SecretString::from("old-token")),
            Some(old_tx),
        );
        handler.reset_subscription_attempts_after_reconnect();
        let (_, replay_generation) = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(topic, replay_generation);
        handler.queue_subscribe(
            channel,
            Some(SecretString::from("fresh-token")),
            Some(fresh_tx),
        );

        let attempt = &handler.subscription_attempts[&topic];
        assert_eq!(
            attempt.auth.as_ref().map(SecretString::expose_secret),
            Some("old-token")
        );
        assert_eq!(
            attempt
                .pending_auth
                .as_ref()
                .map(SecretString::expose_secret),
            Some("fresh-token")
        );
        assert_eq!(attempt.response_txs.len(), 1);
        assert_eq!(attempt.pending_response_txs.len(), 1);

        handler.reset_subscription_attempts_after_reconnect();

        let attempt = &handler.subscription_attempts[&topic];
        assert_ne!(attempt.generation, replay_generation);
        assert_eq!(
            attempt.auth.as_ref().map(SecretString::expose_secret),
            Some("fresh-token")
        );
        assert!(attempt.pending_auth.is_none());
        assert_eq!(attempt.response_txs.len(), 2);
        assert!(attempt.pending_response_txs.is_empty());
        assert_eq!(handler.pending_subs.len(), 1);
        assert_eq!(handler.pending_subs[0], (topic, attempt.generation));
        assert!(handler.inflight_subs.is_empty());
        assert!(matches!(
            old_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));
        assert!(matches!(
            fresh_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));

        let (_, generation) = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(topic, generation);
        assert!(handler.complete_subscription(topic.as_str(), CompletionKind::ControlAck));

        assert_eq!(old_rx.try_recv(), Ok(Ok(())));
        assert_eq!(fresh_rx.try_recv(), Ok(Ok(())));
        assert!(handler.subscription_attempts.is_empty());
    }

    #[tokio::test]
    async fn retry_folds_pending_auth_without_resetting_retry_budget() {
        let mut handler = make_handler_with_account();
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.set_command_sender(cmd_tx);
        let channel = LighterWsChannel::AccountAllOrders(12345);
        let topic = Ustr::from(channel.topic_key().as_str());
        let (old_tx, mut old_rx) = tokio::sync::oneshot::channel();
        let (fresh_tx, mut fresh_rx) = tokio::sync::oneshot::channel();

        handler.queue_subscribe(
            channel.clone(),
            Some(SecretString::from("old-token")),
            Some(old_tx),
        );
        let (_, generation) = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(topic, generation);
        handler
            .subscription_attempts
            .get_mut(&topic)
            .unwrap()
            .retries = 2;
        handler.queue_subscribe(
            channel,
            Some(SecretString::from("fresh-token")),
            Some(fresh_tx),
        );

        handler.schedule_subscription_retry(topic, generation, "retry");

        let attempt = &handler.subscription_attempts[&topic];
        assert_eq!(attempt.retries, 3);
        assert_ne!(attempt.generation, generation);
        assert_eq!(
            attempt.auth.as_ref().map(SecretString::expose_secret),
            Some("fresh-token")
        );
        assert!(attempt.pending_auth.is_none());
        assert_eq!(attempt.response_txs.len(), 2);
        assert!(attempt.pending_response_txs.is_empty());
        assert!(handler.pending_subs.is_empty());
        assert!(handler.inflight_subs.is_empty());
        assert_eq!(handler.subscription_retries.len(), 1);
        assert!(matches!(
            old_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));
        assert!(matches!(
            fresh_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));
    }

    #[tokio::test]
    async fn confirmed_authenticated_topic_opens_new_generation() {
        let mut handler = make_handler_with_account();
        let channel = LighterWsChannel::AccountAllOrders(12345);
        let topic = channel.topic_key();
        handler.subscriptions.mark_subscribe(&topic);
        handler.subscriptions.confirm_subscribe(&topic);
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();

        handler.queue_subscribe(
            channel,
            Some(SecretString::from("rotated-auth-token")),
            Some(response_tx),
        );

        assert_eq!(handler.pending_subs.len(), 1);
        assert_eq!(handler.subscription_attempts.len(), 1);
        assert_eq!(handler.subscriptions.len(), 1);
        assert!(handler.subscriptions.pending_subscribe_topics().is_empty());

        let (topic, generation) = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(topic, generation);
        handle_control_text(
            &mut handler,
            r#"{"type":"subscribed","channel":"account_all_orders:12345"}"#,
        );

        assert_eq!(response_rx.await.unwrap(), Ok(()));
        assert!(handler.subscription_attempts.is_empty());
        assert_eq!(handler.subscriptions.len(), 1);
    }

    #[tokio::test]
    async fn typed_update_before_ack_does_not_complete_subscription_generation() {
        let mut handler = make_handler_with_account();
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();

        let (topic, generation) = mark_subscription_inflight(
            &mut handler,
            LighterWsChannel::Candle {
                market_index: 0,
                resolution: LighterCandleResolution::OneMinute,
            },
            Some(response_tx),
        );

        handler.handle_frame(
            candle_frame(
                "candle:0:1m",
                stub_candle(1_000_000, 10_000, 10_000, 10_000, 10_000, 10_000),
                false,
            ),
            UnixNanos::from(1),
        );

        assert_eq!(
            handler
                .last_candles
                .get(&(0, LighterCandleResolution::OneMinute))
                .map(|candle| candle.t),
            Some(1_000_000),
        );
        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
        assert_eq!(
            handler.subscriptions.pending_subscribe_topics(),
            vec!["candle:0:1m"],
        );
        assert_eq!(handler.subscriptions.len(), 0);
        assert!(matches!(
            response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));

        handle_control_text(
            &mut handler,
            r#"{"type":"subscribed","channel":"candle:0:1m"}"#,
        );

        assert_eq!(response_rx.await.unwrap(), Ok(()));
        assert_eq!(handler.subscriptions.len(), 1);
    }

    #[tokio::test]
    async fn typed_subscribed_frame_completes_subscription_generation() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        handler.instruments.insert(0, stub_eth_perp_instrument());
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(
            &mut handler,
            LighterWsChannel::Candle {
                market_index: 0,
                resolution: LighterCandleResolution::OneMinute,
            },
            Some(response_tx),
        );

        raw_tx
            .send((7, Message::Text(WS_CANDLE_SUBSCRIBED.into())))
            .expect("typed subscribed frame");
        drop(raw_tx);
        drop(cmd_tx);

        let next = tokio::time::timeout(Duration::from_secs(2), handler.next())
            .await
            .expect("handler did not process typed subscribed frame");

        assert!(next.is_none());
        assert_eq!(response_rx.await.unwrap(), Ok(()));
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert_eq!(handler.subscriptions.len(), 1);
    }

    #[tokio::test]
    async fn unparsable_subscribed_frame_still_completes_subscription() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(
            &mut handler,
            LighterWsChannel::SpotMarketStats(LighterMarketSelection::Market(4098)),
            Some(response_tx),
        );

        raw_tx
            .send((7, Message::Text(WS_SPOT_STATS_SUBSCRIBED_BAD_BODY.into())))
            .expect("unparsable subscribed frame");
        drop(raw_tx);
        drop(cmd_tx);

        let next = tokio::time::timeout(Duration::from_secs(2), handler.next())
            .await
            .expect("handler did not process unparsable subscribed frame");

        assert!(matches!(next, Some(NautilusWsMessage::Raw(_))));
        let response = tokio::time::timeout(Duration::from_secs(2), response_rx)
            .await
            .expect("subscription was not completed");
        assert_eq!(response.unwrap(), Ok(()));
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert_eq!(handler.subscriptions.len(), 1);
    }

    #[tokio::test]
    async fn unparsable_book_subscribed_frame_still_completes_subscription() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(
            &mut handler,
            LighterWsChannel::OrderBook(4095),
            Some(response_tx),
        );

        // Epoch 0 matches the generation entry seeded by the helper, so the
        // book-specific snapshot matching accepts this confirmation.
        raw_tx
            .send((0, Message::Text(WS_BOOK_SUBSCRIBED_BAD_BODY.into())))
            .expect("unparsable book subscribed frame");
        drop(raw_tx);
        drop(cmd_tx);

        let next = tokio::time::timeout(Duration::from_secs(2), handler.next())
            .await
            .expect("handler did not process unparsable book subscribed frame");

        assert!(matches!(next, Some(NautilusWsMessage::Raw(_))));
        let response = tokio::time::timeout(Duration::from_secs(2), response_rx)
            .await
            .expect("book subscription was not completed");
        assert_eq!(response.unwrap(), Ok(()));
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert_eq!(handler.subscriptions.len(), 1);
    }

    #[rstest]
    #[case::nonbook_top_level(false, false, "market_stats:0")]
    #[case::nonbook_wrapped(false, true, "market_stats/0")]
    #[case::book_top_level(true, false, "order_book/0")]
    #[case::book_wrapped(true, true, "order_book:0")]
    #[tokio::test]
    async fn subscribe_failure_preserves_distinct_inflight_subscription(
        #[case] book: bool,
        #[case] wrapped: bool,
        #[case] channel: &str,
    ) {
        let mut handler = make_handler_with_account();
        let (failed_tx, mut failed_rx) = tokio::sync::oneshot::channel();
        let (valid_tx, mut valid_rx) = tokio::sync::oneshot::channel();

        let failed_channel = if book {
            LighterWsChannel::OrderBook(0)
        } else {
            LighterWsChannel::MarketStats(LighterMarketSelection::Market(0))
        };

        let (failed_topic, _) =
            mark_subscription_inflight(&mut handler, failed_channel, Some(failed_tx));
        let (valid_topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(valid_tx));
        let error = serde_json::json!({"code": 30012, "channel": channel});

        let value = if wrapped {
            serde_json::json!({"error": error})
        } else {
            error
        };

        let (matched, message) = handler.handle_control_value(&value);
        let pending = valid_rx.try_recv();
        let inflight = handler.inflight_subs.get(&valid_topic).copied();
        let retries = handler.subscription_attempts[&valid_topic].retries;
        let rejected = failed_rx.try_recv();
        let failure_retained = handler.subscription_attempts.contains_key(&failed_topic);
        handler.handle_control_value(&serde_json::json!({
            "type": "subscribed", "channel": "trade:7"
        }));

        let expected_error = if book {
            BOOK_SUBSCRIBE_REJECTION.to_string()
        } else {
            "subscription market_stats:0 failed after 1 attempts: venue rejected the WebSocket \
             subscribe with code 30012"
                .to_string()
        };

        assert!(matched);
        assert!(message.is_none());
        assert_eq!(
            pending,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(inflight, Some(generation));
        assert_eq!(retries, 0);
        assert_eq!(rejected, Ok(Err(expected_error)));
        assert!(!failure_retained);
        assert_eq!(valid_rx.try_recv(), Ok(Ok(())));
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert_eq!(handler.subscriptions.len(), 1);
    }

    #[rstest]
    #[case::unknown("trade:999")]
    #[case::confirmed("trade:7")]
    #[case::queued("market_stats:0")]
    #[tokio::test]
    async fn subscribe_failure_ignores_channel_without_inflight_attempt(#[case] channel: &str) {
        let mut handler = make_handler_with_account();
        let (response, mut result) = tokio::sync::oneshot::channel();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(3), Some(response));
        handler.subscriptions.mark_subscribe("trade:7");
        handler.subscriptions.confirm_subscribe("trade:7");
        handler.queue_subscribe(
            LighterWsChannel::MarketStats(LighterMarketSelection::Market(0)),
            None,
            None,
        );
        let (queued_topic, queued_generation) = *handler.pending_subs.front().unwrap();

        handler.handle_control_value(&serde_json::json!({"code": 30012, "channel": channel}));

        assert_eq!(
            result.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
        assert_eq!(
            handler.subscription_attempts[&queued_topic].generation,
            queued_generation
        );
        assert_eq!(handler.subscription_attempts[&queued_topic].retries, 0);
        assert_eq!(
            handler.pending_subs.iter().copied().collect::<Vec<_>>(),
            [(queued_topic, queued_generation)]
        );
        assert!(handler.subscription_retries.is_empty());
        assert_eq!(handler.subscriptions.len(), 1);
    }

    #[tokio::test]
    async fn failed_subscribe_error_fails_every_waiter_for_the_generation() {
        let mut handler = make_handler_with_account();
        let (response_tx_1, response_rx_1) = tokio::sync::oneshot::channel();
        let (response_tx_2, response_rx_2) = tokio::sync::oneshot::channel();
        let channel = LighterWsChannel::MarketStats(LighterMarketSelection::Market(0));
        mark_subscription_inflight(&mut handler, channel.clone(), Some(response_tx_1));
        handler.queue_subscribe(channel, None, Some(response_tx_2));

        let (matched, msg) = handle_control_text(
            &mut handler,
            &serde_json::json!({
                "type": "error", "code": 30012, "channel": "market_stats:0"
            })
            .to_string(),
        );

        assert!(matched);
        assert!(msg.is_none());
        let error_1 = response_rx_1.await.unwrap().unwrap_err();
        let error_2 = response_rx_2.await.unwrap().unwrap_err();
        assert!(error_1.contains("market_stats:0"));
        assert!(error_1.contains("30012"));
        assert_eq!(error_1, error_2);
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert!(handler.subscriptions.is_empty());
    }

    #[rstest]
    #[case::rate_limit(30009)]
    #[case::inflight_limit(30010)]
    #[case::unattributed_failure(30012)]
    #[tokio::test]
    async fn subscription_retry_exhaustion_fails_waiter_and_clears_intent(#[case] code: u64) {
        let mut handler = make_handler_with_account();
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let (topic, _) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(response_tx));
        handler
            .subscription_attempts
            .get_mut(&topic)
            .expect("subscription attempt")
            .retries = SUBSCRIBE_RETRY_MAX;

        let (matched, msg) =
            handle_control_text(&mut handler, &serde_json::json!({"code": code}).to_string());

        assert!(matched);
        assert!(msg.is_none());
        assert_eq!(
            response_rx.await.unwrap(),
            Err(format!(
                "subscription trade:7 failed after 6 attempts: venue rejected the WebSocket \
                 subscribe with code {code}"
            )),
        );
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert!(handler.subscriptions.is_empty());
    }

    #[rstest]
    #[case::rate_limit(serde_json::json!({"code": 30009}))]
    #[case::inflight_limit(serde_json::json!({"code": 30010}))]
    #[case::wrapped_inflight_limit(serde_json::json!({"error": {"code": 30010}}))]
    #[case::unattributed_failure(serde_json::json!({"code": 30012}))]
    #[case::wrapped_failure(serde_json::json!({"error": {"code": 30012}}))]
    #[case::invalid_channel(serde_json::json!({"code": 30012, "channel": 7}))]
    #[case::empty_channel(serde_json::json!({"code": 30012, "channel": ""}))]
    #[tokio::test]
    async fn subscription_error_retries_each_inflight_topic_with_new_generation(
        #[case] value: serde_json::Value,
    ) {
        let mut handler = make_handler_with_account();
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.set_command_sender(cmd_tx);
        let (trade_tx, mut trade_rx) = tokio::sync::oneshot::channel();
        let (candle_tx, mut candle_rx) = tokio::sync::oneshot::channel();
        let (trade_topic, trade_generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(trade_tx));

        let (candle_topic, candle_generation) = mark_subscription_inflight(
            &mut handler,
            LighterWsChannel::Candle {
                market_index: 0,
                resolution: LighterCandleResolution::OneMinute,
            },
            Some(candle_tx),
        );

        let (matched, msg) = handler.handle_control_value(&value);

        assert!(matched);
        assert!(msg.is_none());
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.pending_subs.is_empty());
        let trade_retry = &handler.subscription_attempts[&trade_topic];
        let candle_retry = &handler.subscription_attempts[&candle_topic];
        assert_eq!(trade_retry.retries, 1);
        assert_eq!(candle_retry.retries, 1);
        assert_ne!(trade_retry.generation, trade_generation);
        assert_ne!(candle_retry.generation, candle_generation);
        assert_eq!(handler.subscription_retries.len(), 2);
        assert!(matches!(
            trade_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));
        assert!(matches!(
            candle_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        ));

        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);
        assert_eq!(handler.subscription_attempts.len(), 2);
        assert_eq!(handler.subscriptions.len(), 0);

        let retry_generations = [
            (
                trade_topic,
                handler.subscription_attempts[&trade_topic].generation,
            ),
            (
                candle_topic,
                handler.subscription_attempts[&candle_topic].generation,
            ),
        ];

        for (topic, generation) in retry_generations {
            handler.queue_subscription_retry(topic, generation);
            let queued = handler.pending_subs.pop_front().unwrap();
            assert_eq!(queued, (topic, generation));
            handler.inflight_subs.insert(topic, generation);
        }

        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);
        handle_control_text(
            &mut handler,
            r#"{"type":"subscribed","channel":"candle:0:1m"}"#,
        );

        assert_eq!(trade_rx.await.unwrap(), Ok(()));
        assert_eq!(candle_rx.await.unwrap(), Ok(()));
        assert!(handler.subscription_attempts.is_empty());
        assert_eq!(handler.subscriptions.len(), 2);
    }

    #[rstest]
    #[case::trade(
        LighterWsChannel::Trade(8),
        serde_json::json!({"code": 23001}),
        "subscription ",
        "code 23001: too many subscriptions"
    )]
    #[case::wrapped(
        LighterWsChannel::Trade(8),
        serde_json::json!({"error": {"code": 23001, "message": "Too Many Subscriptions!"}}),
        "subscription ",
        "code 23001: too many subscriptions"
    )]
    #[case::book(
        LighterWsChannel::OrderBook(8),
        serde_json::json!({"code": 23001}),
        "client error: ",
        "code 23001: too many subscriptions"
    )]
    #[case::invalid_public(
        LighterWsChannel::Ticker(8),
        invalid_channel_error(),
        "subscription ",
        "code 30005: invalid channel"
    )]
    #[case::invalid_book(
        LighterWsChannel::OrderBook(8),
        invalid_channel_error(),
        "client error: ",
        "code 30005: invalid channel"
    )]
    #[case::invalid_private(
        LighterWsChannel::AccountAllOrders(12_345),
        serde_json::json!({"type": "error", "code": 30005, "message": "Invalid Channel"}),
        "subscription ",
        "code 30005: invalid channel"
    )]
    #[tokio::test]
    async fn unnamed_rejections_fail_only_the_rejected_subscribes(
        #[case] rejected: LighterWsChannel,
        #[case] value: serde_json::Value,
        #[case] error_prefix: &str,
        #[case] reason: &str,
    ) {
        let mut handler = make_handler_with_account();
        let rejected_topic = rejected.topic_key();
        let (accepted_tx, mut accepted_rx) = tokio::sync::oneshot::channel();
        let (rejected_tx, mut rejected_rx) = tokio::sync::oneshot::channel();
        let (other_tx, mut other_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(accepted_tx));
        mark_subscription_inflight(&mut handler, rejected, Some(rejected_tx));
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(9), Some(other_tx));

        let (matched, msg) = handler.handle_control_value(&value);
        handler.handle_control_value(&value);
        handler.fail_rejected_subscriptions();
        let inflight_before_ack = handler.inflight_subs.len();
        let rejected_before_ack = rejected_rx.try_recv();
        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);
        handler.fail_rejected_subscriptions();

        assert!(matched);
        assert!(msg.is_none());
        assert_eq!(inflight_before_ack, 3);
        assert_eq!(
            rejected_before_ack,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(accepted_rx.try_recv(), Ok(Ok(())));
        let error = rejected_rx.try_recv().unwrap().unwrap_err();
        assert!(error.starts_with(error_prefix), "{error}");
        assert!(error.contains(&rejected_topic), "{error}");
        assert!(
            error.contains(&format!(
                "venue rejected the WebSocket subscribe with {reason}"
            )),
            "{error}"
        );
        assert!(matches!(other_rx.try_recv(), Ok(Err(_))));
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert!(handler.subscription_retries.is_empty());
        assert_eq!(handler.rejected_subs, 0);
        assert_eq!(handler.invalid_subs, 0);
    }

    #[rstest]
    #[case::accepted(
        serde_json::json!({"code": 30003, "message": "Already Subscribed to : trade:7"}),
        true
    )]
    #[case::rejected(serde_json::json!({"code": 23001}), false)]
    #[tokio::test(start_paused = true)]
    async fn subscription_limit_outlasting_book_deadline_resends_other_subscribe(
        #[case] response: serde_json::Value,
        #[case] accepted: bool,
        #[values(false, true)] replacement: bool,
    ) {
        let mut handler = make_handler_with_account();
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.set_command_sender(cmd_tx);
        handler.book.delta_subs.insert(8);
        let book = LighterWsChannel::OrderBook(8);
        handler.subscriptions.add_reference(&book.topic_key());
        let (trade_tx, mut trade_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(trade_tx));
        mark_subscription_inflight(&mut handler, book, None);
        handler.handle_control_value(&serde_json::json!({"code": 23001}));

        if replacement {
            let (completion, _replaced) = tokio::sync::oneshot::channel();
            handler.queue_book_replacement(
                8,
                BookWrite {
                    cancel: CancellationToken::new(),
                    gate: SnapshotGate::default(),
                    completion,
                },
            );
        } else {
            handler.start_book_recovery(8);
        }

        handler.fail_rejected_subscriptions();
        let before_resend = trade_rx.try_recv();
        let (topic, generation) = handler.subscription_retries.next().await.unwrap();
        handler.inflight_subs.insert(topic, generation);
        handler.handle_control_value(&response);
        handler.fail_rejected_subscriptions();

        assert_eq!(
            before_resend,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(trade_rx.try_recv().unwrap().is_ok(), accepted);
        assert!(handler.inflight_subs.is_empty());
        assert_eq!(handler.rejected_subs, 0);
    }

    #[rstest]
    #[case::limit(serde_json::json!({"code": 23001}), "code 23001")]
    #[case::invalid(invalid_channel_error(), "code 30005")]
    #[tokio::test]
    async fn rejection_before_book_write_completion_fails_book_after_it(
        #[case] rejection: serde_json::Value,
        #[case] code: &str,
    ) {
        let mut handler = make_handler_with_account();
        handler.book.delta_subs.insert(8);
        let book = LighterWsChannel::OrderBook(8);
        handler.subscriptions.add_reference(&book.topic_key());
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        let (_, generation) = mark_subscription_inflight(&mut handler, book, Some(response_tx));
        handler.book.expected.clear();

        handler.handle_control_value(&rejection);
        handler.fail_rejected_subscriptions();
        let before_completion = response_rx.try_recv();
        handler.complete_book_send(8, generation, CancellationToken::new(), None, Ok(0));
        handler.fail_rejected_subscriptions();

        assert_eq!(
            before_completion,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        let error = response_rx.try_recv().unwrap().unwrap_err();
        assert!(error.contains(code), "{error}");
        assert!(handler.inflight_subs.is_empty());
        assert_eq!(handler.rejected_subs + handler.invalid_subs, 0);
    }

    #[rstest]
    #[case::canceled(true, true)]
    #[case::unreferenced(false, false)]
    #[tokio::test]
    async fn abandoned_book_write_does_not_block_later_subscription_limit(
        #[case] referenced: bool,
        #[case] canceled: bool,
    ) {
        let mut handler = make_handler_with_account();
        let book = LighterWsChannel::OrderBook(8);
        handler.subscriptions.add_reference(&book.topic_key());

        if referenced {
            handler.book.delta_subs.insert(8);
        }

        let (_, generation) = mark_subscription_inflight(&mut handler, book, None);
        handler.book.expected.clear();
        let cancel = CancellationToken::new();
        if canceled {
            cancel.cancel();
        }

        handler.complete_book_send(8, generation, cancel, None, Ok(0));

        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(response_tx));
        handler.handle_control_value(&serde_json::json!({"code": 23001}));
        handler.fail_rejected_subscriptions();

        let error = response_rx.try_recv().unwrap().unwrap_err();
        assert!(error.contains("code 23001"), "{error}");
        assert!(handler.inflight_subs.is_empty());
        assert_eq!(handler.rejected_subs, 0);
    }

    #[tokio::test]
    async fn stale_book_write_completion_keeps_active_attempt_inflight() {
        let mut handler = make_handler_with_account();
        handler.book.delta_subs.insert(8);
        let book = LighterWsChannel::OrderBook(8);
        handler.subscriptions.add_reference(&book.topic_key());
        let (topic, generation) = mark_subscription_inflight(&mut handler, book, None);
        let cancel = CancellationToken::new();
        cancel.cancel();

        handler.complete_book_send(8, generation + 1, cancel, None, Ok(0));

        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
    }

    #[tokio::test]
    async fn unsubscribe_with_unresolved_subscription_limit_resends_other_subscribe() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HandlerCommand>();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Message)>();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel::<NautilusWsMessage>();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));

        let (other_tx, mut other_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(other_tx));
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(8), None);
        handler.handle_control_value(&serde_json::json!({"code": 23001}));

        cmd_tx
            .send(HandlerCommand::Unsubscribe {
                channel: LighterWsChannel::Trade(8),
            })
            .unwrap();

        assert!(futures_util::poll!(Box::pin(handler.next())).is_pending());

        assert_eq!(
            other_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(handler.subscription_retries.len(), 1);
        assert_eq!(handler.rejected_subs, 0);
        let topics: Vec<_> = handler.subscription_attempts.keys().copied().collect();
        assert_eq!(topics, [Ustr::from("trade:7")]);
    }

    fn invalid_channel_error() -> serde_json::Value {
        serde_json::json!({"error": {"code": 30005, "message": "Invalid Channel:  (marketId)"}})
    }

    // Leaves the state of an unsubscribe that was sent before the venue answered the subscribe
    fn mark_unsubscribed_inflight(handler: &mut FeedHandler, channel: LighterWsChannel) -> Ustr {
        let (topic, _) = mark_subscription_inflight(handler, channel, None);
        handler.cancel_subscription_attempt(topic.as_str(), "canceled");

        if let Some(market_index) = order_book_market_index_from_topic(topic.as_str()) {
            handler.book.cancel(market_index);
        }

        topic
    }

    #[tokio::test]
    async fn invalid_channel_after_confirmations_fails_only_the_unanswered_subscribe() {
        let mut handler = make_handler_with_account();
        let (accepted_tx, mut accepted_rx) = tokio::sync::oneshot::channel();
        let (rejected_tx, mut rejected_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(accepted_tx));
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(8), Some(rejected_tx));

        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);
        handler.handle_control_value(&invalid_channel_error());
        handler.fail_rejected_subscriptions();

        assert_eq!(accepted_rx.try_recv(), Ok(Ok(())));
        assert_eq!(
            rejected_rx.try_recv(),
            Ok(Err(
                "subscription trade:8 failed after 1 attempts: venue rejected the WebSocket \
                 subscribe with code 30005: invalid channel"
                    .to_string()
            ))
        );
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscriptions.pending_subscribe_topics().is_empty());
    }

    #[tokio::test]
    async fn invalid_channels_at_inflight_limit_free_every_slot() {
        let mut handler = make_handler_with_account();
        let mut responses = Vec::new();

        for market_index in 0..SUBSCRIBE_INFLIGHT_MAX {
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            let channel = LighterWsChannel::Trade(i64::try_from(market_index).unwrap());
            mark_subscription_inflight(&mut handler, channel, Some(response_tx));
            responses.push(response_rx);
        }

        for _ in 0..SUBSCRIBE_INFLIGHT_MAX {
            handler.handle_control_value(&invalid_channel_error());
            handler.fail_rejected_subscriptions();
        }

        for (market_index, response) in responses.iter_mut().enumerate() {
            let error = response.try_recv().unwrap().unwrap_err();
            assert!(error.contains(&format!("trade:{market_index} ")), "{error}");
        }

        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
    }

    #[tokio::test]
    async fn later_subscribes_do_not_delay_an_invalid_channel() {
        let mut handler = make_handler_with_account();
        let (slow_tx, mut slow_rx) = tokio::sync::oneshot::channel();
        let (rejected_tx, mut rejected_rx) = tokio::sync::oneshot::channel();
        let (later_tx, mut later_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(slow_tx));
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(8), Some(rejected_tx));
        handler.handle_control_value(&invalid_channel_error());
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(9), Some(later_tx));
        handler.fail_rejected_subscriptions();
        let before_confirmation = rejected_rx.try_recv();

        // A book subscribed later has not completed its write
        handler.book.expected.clear();
        let (book_topic, _) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::OrderBook(10), None);
        handler.book.expected.clear();
        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);
        handler.fail_rejected_subscriptions();

        assert_eq!(
            before_confirmation,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(slow_rx.try_recv(), Ok(Ok(())));
        assert!(matches!(rejected_rx.try_recv(), Ok(Err(_))));
        assert_eq!(
            later_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        let mut inflight: Vec<_> = handler.inflight_subs.keys().copied().collect();
        inflight.sort_unstable();
        assert_eq!(inflight, [book_topic, Ustr::from("trade:9")]);
    }

    #[tokio::test]
    async fn mixed_unnamed_rejections_name_both_codes() {
        let mut handler = make_handler_with_account();
        let (first_tx, mut first_rx) = tokio::sync::oneshot::channel();
        let (second_tx, mut second_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(first_tx));
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(8), Some(second_tx));

        handler.handle_control_value(&serde_json::json!({"code": 23001}));
        handler.fail_rejected_subscriptions();
        let after_one = first_rx.try_recv();
        handler.handle_control_value(&invalid_channel_error());
        handler.fail_rejected_subscriptions();

        assert_eq!(
            after_one,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );

        for (topic, response) in [("trade:7", &mut first_rx), ("trade:8", &mut second_rx)] {
            assert_eq!(
                response.try_recv(),
                Ok(Err(format!(
                    "subscription {topic} failed after 1 attempts: venue rejected the WebSocket \
                     subscribe with code 23001 or 30005: too many subscriptions or invalid channel"
                )))
            );
        }

        assert!(handler.inflight_subs.is_empty());
        assert_eq!((handler.rejected_subs, handler.invalid_subs), (0, 0));
    }

    #[rstest]
    #[case::binary_option_stats(
        LighterWsChannel::BinaryOptionMarketStats(LighterMarketSelection::Market(8)),
        Some(8)
    )]
    #[case::trade(LighterWsChannel::Trade(8), None)]
    #[tokio::test]
    async fn invalid_channel_on_replay_fails_without_a_waiter(
        #[case] channel: LighterWsChannel,
        #[case] reported_market: Option<i64>,
    ) {
        let mut handler = make_handler_with_account();
        let topic = channel.topic_key();
        handler.subscriptions.mark_subscribe(&topic);
        handler.subscriptions.confirm_subscribe(&topic);
        handler.subscriptions.mark_subscribe("trade:7");
        handler.subscriptions.confirm_subscribe("trade:7");
        handler.reset_subscription_attempts_after_reconnect();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), None);
        mark_subscription_inflight(&mut handler, channel, None);

        handler.handle_control_value(&invalid_channel_error());
        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);
        handler.fail_rejected_subscriptions();

        let reported = match handler.pending_messages.pop_front() {
            Some(NautilusWsMessage::BinaryOptionMarketStatsSubscriptionFailed { market_id }) => {
                Some(market_id)
            }
            None => None,
            Some(message) => panic!("unexpected message: {message:?}"),
        };

        assert_eq!(reported, reported_market);
        assert_eq!(handler.subscriptions.all_topics(), ["trade:7"]);
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert!(handler.subscription_retries.is_empty());
    }

    #[rstest]
    fn invalid_channel_without_inflight_subscribe_is_not_counted() {
        let mut handler = make_handler_with_account();

        let (matched, msg) = handler.handle_control_value(&invalid_channel_error());

        assert!(matched);
        assert!(msg.is_none());
        assert_eq!(handler.invalid_subs, 0);
    }

    #[rstest]
    #[case::invalid(LighterWsChannel::Trade(8), 30005)]
    #[case::invalid_book(LighterWsChannel::OrderBook(8), 30005)]
    #[case::limit(LighterWsChannel::Trade(8), 23001)]
    #[tokio::test]
    async fn rejection_of_unsubscribed_topic_does_not_fail_a_slow_subscribe(
        #[case] unsubscribed: LighterWsChannel,
        #[case] code: u64,
        #[values(true, false)] accepted: bool,
    ) {
        let mut handler = make_handler_with_account();
        let (slow_tx, mut slow_rx) = tokio::sync::oneshot::channel();
        let (slow_topic, _) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(slow_tx));
        let topic = mark_unsubscribed_inflight(&mut handler, unsubscribed);
        let rejection = serde_json::json!({"code": code});

        handler.handle_control_value(&rejection);
        handler.fail_rejected_subscriptions();
        let held = handler.inflight_subs.contains_key(&topic);
        handler.handle_control_value(&serde_json::json!({
            "error": {"code": 30002, "message": format!("Not Subscribed to : {topic}")}
        }));
        handler.fail_rejected_subscriptions();
        let freed = !handler.inflight_subs.contains_key(&topic);
        let (retried, generation) = handler.subscription_retries.next().await.unwrap();
        handler.queue_subscription_retry(retried, generation);
        let resent: Vec<_> = handler.pending_subs.drain(..).collect();
        handler.inflight_subs.insert(retried, generation);
        let unanswered = slow_rx.try_recv();

        if accepted {
            handle_control_text(
                &mut handler,
                r#"{"error":{"code":30003,"message":"Already Subscribed to : trade:7"}}"#,
            );
        } else {
            handler.handle_control_value(&rejection);
            handler.fail_rejected_subscriptions();
        }

        assert!(held);
        assert!(freed);
        assert_eq!(resent, [(slow_topic, generation)]);
        assert_eq!(
            unanswered,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(slow_rx.try_recv().unwrap().is_ok(), accepted);
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_retries.is_empty());
        assert_eq!((handler.rejected_subs, handler.invalid_subs), (0, 0));
    }

    #[tokio::test]
    async fn unsubscribed_slot_resolves_with_the_last_rejection() {
        let mut handler = make_handler_with_account();
        let (rejected_tx, mut rejected_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(rejected_tx));
        let topic = mark_unsubscribed_inflight(&mut handler, LighterWsChannel::Trade(8));
        let (resubscribed_tx, mut resubscribed_rx) = tokio::sync::oneshot::channel();
        handler.queue_subscribe(LighterWsChannel::Trade(8), None, Some(resubscribed_tx));

        handler.handle_control_value(&invalid_channel_error());
        handler.fail_rejected_subscriptions();
        let after_one = rejected_rx.try_recv();
        handler.handle_control_value(&invalid_channel_error());
        handler.fail_rejected_subscriptions();

        assert_eq!(
            after_one,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert!(matches!(rejected_rx.try_recv(), Ok(Err(_))));
        assert_eq!(
            resubscribed_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(handler.pending_subs.len(), 1);
        assert_eq!(handler.pending_subs[0].0, topic);
        assert!(handler.inflight_subs.is_empty());
    }

    #[rstest]
    #[case::unsent_book(LighterWsChannel::OrderBook(8), &["order_book:8"])]
    #[case::stale_unsubscribe(LighterWsChannel::Trade(8), &["trade:8", "trade:8"])]
    #[tokio::test]
    async fn unsubscribe_answer_does_not_consume_another_rejection(
        #[case] canceled: LighterWsChannel,
        #[case] answers: &[&str],
        #[values(23001, 30005)] code: u64,
    ) {
        let mut handler = make_handler_with_account();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), None);
        mark_unsubscribed_inflight(&mut handler, canceled);
        handler.handle_control_value(&serde_json::json!({"code": code}));
        for topic in answers {
            handler.handle_control_value(&serde_json::json!({
                "error": {"code": 30002, "message": format!("Not Subscribed to : {topic}")}
            }));
            handler.fail_rejected_subscriptions();
        }

        let (topic, _) =
            tokio::time::timeout(Duration::from_secs(10), handler.subscription_retries.next())
                .await
                .expect("the other subscribe must be sent again")
                .expect("the other subscribe must be sent again");
        assert_eq!(topic, Ustr::from("trade:7"));
        assert!(handler.inflight_subs.is_empty());
        assert_eq!((handler.rejected_subs, handler.invalid_subs), (0, 0));
    }

    #[tokio::test]
    async fn reconnect_replays_only_the_resubscribe_of_an_unsubscribed_slot() {
        let mut handler = make_handler_with_account();
        let topic = mark_unsubscribed_inflight(&mut handler, LighterWsChannel::Trade(8));
        mark_unsubscribed_inflight(&mut handler, LighterWsChannel::Trade(9));
        handler.queue_subscribe(LighterWsChannel::Trade(8), None, None);
        handler.handle_control_value(&invalid_channel_error());

        handler.reset_subscription_attempts_after_reconnect();

        let replayed: Vec<_> = handler
            .pending_subs
            .iter()
            .map(|(topic, _)| *topic)
            .collect();
        assert_eq!(replayed, [topic]);
        assert!(handler.inflight_subs.is_empty());
        assert_eq!(handler.invalid_subs, 0);
        assert!(handler.rejection_candidates.is_empty());
    }

    #[tokio::test]
    async fn confirmation_during_retry_backoff_completes_the_subscribe_once() {
        let mut handler = make_handler_with_account();
        let (slow_tx, mut slow_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(slow_tx));
        mark_unsubscribed_inflight(&mut handler, LighterWsChannel::Trade(8));
        handler.handle_control_value(&invalid_channel_error());
        handler.handle_control_value(
            &serde_json::json!({"error": {"code": 30002, "message": "Not Subscribed to : trade:8"}}),
        );

        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);
        let during_backoff = slow_rx.try_recv();
        let (topic, generation) = handler.subscription_retries.next().await.unwrap();
        handler.inflight_subs.insert(topic, generation);
        handle_control_text(
            &mut handler,
            r#"{"error":{"code":30003,"message":"Already Subscribed to : trade:7"}}"#,
        );

        assert_eq!(
            during_backoff,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(slow_rx.try_recv(), Ok(Ok(())));
        assert!(handler.subscription_attempts.is_empty());
        assert!(handler.subscription_retries.is_empty());
        assert_eq!(handler.subscriptions.len(), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn canceled_book_does_not_delay_a_resolved_rejection(#[values(23001, 30005)] code: u64) {
        let mut handler = make_handler_with_account();
        let (rejected_tx, mut rejected_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(rejected_tx));
        mark_unsubscribed_inflight(&mut handler, LighterWsChannel::OrderBook(8));

        handler.handle_control_value(&serde_json::json!({"code": code}));
        handler.handle_control_value(&serde_json::json!({"code": code}));
        handler.fail_rejected_subscriptions();

        let error = rejected_rx.try_recv().unwrap().unwrap_err();
        assert!(error.contains(&format!("code {code}")), "{error}");
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_retries.is_empty());
    }

    #[tokio::test]
    async fn unsent_canceled_book_keeps_a_valid_subscribe_pending() {
        let mut handler = make_handler_with_account();
        let (valid_tx, mut valid_rx) = tokio::sync::oneshot::channel();
        let (refused_tx, mut refused_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(valid_tx));
        mark_unsubscribed_inflight(&mut handler, LighterWsChannel::OrderBook(8));
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(9), Some(refused_tx));

        handler.handle_control_value(&invalid_channel_error());
        handler.fail_rejected_subscriptions();
        let valid = valid_rx.try_recv();
        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);
        handler.fail_rejected_subscriptions();
        let refused = refused_rx.try_recv();
        handler.handle_control_value(&serde_json::json!({
            "error": {"code": 30002, "message": "Not Subscribed to : order_book:8"}
        }));
        let (resent, _) = handler.subscription_retries.next().await.unwrap();

        assert_eq!(valid, Err(tokio::sync::oneshot::error::TryRecvError::Empty));
        assert_eq!(
            refused,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(valid_rx.try_recv(), Ok(Ok(())));
        assert_eq!(resent, Ustr::from("trade:9"));
        assert!(handler.inflight_subs.is_empty());
    }

    #[tokio::test]
    async fn late_unsubscribe_answer_keeps_the_next_rejection() {
        let mut handler = make_handler_with_account();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), None);
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(8), None);
        handler.handle_control_value(&invalid_channel_error());
        let (rejected_tx, mut rejected_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(9), Some(rejected_tx));
        handler.cancel_subscription_attempt("trade:8", "canceled");
        handle_control_text(&mut handler, r#"{"type":"subscribed","channel":"trade:7"}"#);
        handler.fail_rejected_subscriptions();

        handler.handle_control_value(&invalid_channel_error());
        handler.handle_control_value(
            &serde_json::json!({"error": {"code": 30002, "message": "Not Subscribed to : trade:8"}}),
        );
        handler.fail_rejected_subscriptions();

        assert!(matches!(rejected_rx.try_recv(), Ok(Err(_))));
        assert!(handler.inflight_subs.is_empty());
    }

    #[tokio::test]
    async fn not_subscribed_answer_without_a_counted_rejection_frees_only_its_slot() {
        let mut handler = make_handler_with_account();
        let (rejected_tx, mut rejected_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(rejected_tx));
        handler.handle_control_value(&invalid_channel_error());
        let topic = mark_unsubscribed_inflight(&mut handler, LighterWsChannel::Trade(8));

        handler.handle_control_value(
            &serde_json::json!({"error": {"code": 30002, "message": "Not Subscribed to : trade:8"}}),
        );
        let held = handler.inflight_subs.contains_key(&topic);
        handler.fail_rejected_subscriptions();

        assert!(!held);
        assert!(matches!(rejected_rx.try_recv(), Ok(Err(_))));
        assert!(handler.inflight_subs.is_empty());
    }

    #[rstest]
    #[case::unsubscribed(
        LighterWsChannel::Trade(8),
        r#"{"type":"unsubscribed","channel":"trade:8"}"#
    )]
    #[case::subscribed(
        LighterWsChannel::Trade(8),
        r#"{"type":"subscribed","channel":"trade:8"}"#
    )]
    #[case::already_subscribed(
        LighterWsChannel::Trade(8),
        r#"{"error":{"code":30003,"message":"Already Subscribed to : trade:8"}}"#
    )]
    #[case::book_unsubscribed(
        LighterWsChannel::OrderBook(8),
        r#"{"type":"unsubscribed","channel":"order_book:8"}"#
    )]
    #[tokio::test]
    async fn accepted_unsubscribed_slot_keeps_a_counted_rejection(
        #[case] unsubscribed: LighterWsChannel,
        #[case] answer: &str,
    ) {
        let mut handler = make_handler_with_account();
        let (rejected_tx, mut rejected_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(rejected_tx));
        let topic = mark_unsubscribed_inflight(&mut handler, unsubscribed);
        handler.handle_control_value(&invalid_channel_error());
        handler.fail_rejected_subscriptions();
        let held = handler.inflight_subs.contains_key(&topic);

        handle_control_text(&mut handler, answer);
        handler.fail_rejected_subscriptions();

        assert!(held);
        assert!(matches!(rejected_rx.try_recv(), Ok(Err(_))));
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.subscription_retries.is_empty());
    }

    #[tokio::test]
    async fn typed_book_snapshot_frees_its_unsubscribed_slot() {
        let mut handler = make_handler_with_account();
        let topic = mark_unsubscribed_inflight(&mut handler, LighterWsChannel::OrderBook(8));

        let accepted = handler.complete_typed_subscription(topic.as_str(), 0);

        assert!(!accepted);
        assert!(handler.inflight_subs.is_empty());
    }

    #[tokio::test]
    async fn resubscribe_waits_for_the_unsubscribed_slot() {
        let mut handler = make_handler_with_account();
        let topic = mark_unsubscribed_inflight(&mut handler, LighterWsChannel::Trade(8));
        let held = handler.inflight_subs[&topic];
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        handler.queue_subscribe(LighterWsChannel::Trade(8), None, Some(response_tx));
        handler.queue_subscribe(LighterWsChannel::Trade(9), None, None);

        // The fixture has no socket, so a dispatched subscribe moves to its retry backoff
        handler.pump_pending_subscribes().await;
        let waiting: Vec<_> = handler
            .pending_subs
            .iter()
            .map(|(topic, _)| *topic)
            .collect();
        let dispatched = handler.subscription_retries.len();
        let slot = handler.inflight_subs.get(&topic).copied();
        handler.handle_control_value(
            &serde_json::json!({"error": {"code": 30002, "message": "Not Subscribed to : trade:8"}}),
        );
        handler.pump_pending_subscribes().await;

        assert_eq!(waiting, [topic]);
        assert_eq!(dispatched, 1);
        assert_eq!(slot, Some(held));
        assert!(handler.pending_subs.is_empty());
        assert_eq!(handler.subscription_retries.len(), 2);
        assert_eq!(
            response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
    }

    #[tokio::test]
    async fn not_subscribed_answer_does_not_answer_an_active_subscribe() {
        let mut handler = make_handler_with_account();
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(8), Some(response_tx));

        handler.handle_control_value(
            &serde_json::json!({"error": {"code": 30002, "message": "Not Subscribed to : trade:8"}}),
        );
        handle_control_text(
            &mut handler,
            r#"{"type":"unsubscribed","channel":"trade:8"}"#,
        );

        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
        assert_eq!(
            response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
    }

    #[rstest]
    #[case::trade(LighterWsChannel::Trade(8), true)]
    #[case::book(LighterWsChannel::OrderBook(8), true)]
    #[case::book_write_pending(LighterWsChannel::OrderBook(8), false)]
    #[tokio::test]
    async fn sent_unsubscribe_keeps_the_slot(
        #[case] channel: LighterWsChannel,
        #[case] write_completed: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            socket.next().await.unwrap().unwrap().into_text().unwrap()
        });

        let config = WebSocketConfig::builder()
            .url(format!("ws://{addr}"))
            .build()
            .unwrap();
        let (message_handler, _raw_rx) = channel_epoch_message_handler();
        let ws_client = WebSocketClient::epoch_builder()
            .config(config)
            .epoch_handler(message_handler)
            .connect()
            .await
            .unwrap();
        let mut handler = make_handler_with_account();
        handler.inner = Some(Arc::new(ws_client));
        let (topic, generation) = mark_subscription_inflight(&mut handler, channel.clone(), None);

        if !write_completed {
            handler.book.expected.clear();
        }

        handler.unsubscribe(channel).await;

        if !write_completed {
            let cancel = CancellationToken::new();
            cancel.cancel();
            let e = LighterWsError::Client("book send cancelled".into());
            handler.complete_book_send(8, generation, cancel, None, Err(e));
        }

        let request: serde_json::Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(request["type"], "unsubscribe");
        assert!(handler.inflight_subs.contains_key(&topic));
    }

    #[rstest]
    #[case::connection_changed(SendError::ConnectionChanged)]
    #[case::broken_pipe(SendError::BrokenPipe("closed".to_string()))]
    #[case::write_timeout(SendError::WriteTimeout)]
    #[tokio::test]
    async fn dropped_book_subscribe_waits_for_the_reconnect(
        #[case] error: SendError,
        #[values(false, true)] replacement: bool,
    ) {
        let mut handler = make_handler_with_account();
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.set_command_sender(cmd_tx);
        let channel = LighterWsChannel::OrderBook(8);
        handler.subscriptions.add_reference(&channel.topic_key());
        handler.book.delta_subs.insert(8);
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, channel, Some(response_tx));
        handler.book.expected.clear();
        let cancel = CancellationToken::new();
        let (completion, mut completion_rx) = tokio::sync::oneshot::channel();

        let write = replacement.then(|| BookWrite {
            cancel: cancel.clone(),
            gate: SnapshotGate::default(),
            completion,
        });

        handler.complete_book_send(
            8,
            generation,
            cancel,
            write,
            Err(LighterWsError::Transport(error)),
        );

        assert_eq!(
            response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(
            matches!(
                completion_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            replacement
        );
        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
        assert!(handler.book.recovery.is_empty());
        assert!(handler.book.expected.is_empty());
    }

    async fn connect_to(
        addr: std::net::SocketAddr,
        quotas: Vec<(String, Quota)>,
    ) -> (
        WebSocketClient,
        tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
    ) {
        let config = WebSocketConfig::builder()
            .url(format!("ws://{addr}"))
            .reconnect_delay_initial_ms(1)
            .build()
            .unwrap();
        let (message_handler, raw_rx) = channel_epoch_message_handler();
        let ws_client = WebSocketClient::epoch_builder()
            .config(config)
            .epoch_handler(message_handler)
            .keyed_quotas(quotas)
            .connect()
            .await
            .unwrap();
        (ws_client, raw_rx)
    }

    // The handler has not read the reconnect, which is still in progress unless `replaced`
    async fn make_reconnecting_handler(replaced: bool) -> FeedHandler {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let first = tokio_tungstenite::accept_async(socket).await.unwrap();
            if replaced {
                drop(first);
                let (socket, _) = listener.accept().await.unwrap();
                let mut second = tokio_tungstenite::accept_async(socket).await.unwrap();
                while second.next().await.is_some() {}
            } else {
                drop(listener);
            }
        });

        let (ws_client, _raw_rx) = connect_to(addr, Vec::new()).await;
        wait_until_async(
            || async {
                if replaced {
                    ws_client.is_active() && ws_client.connection_epoch() == 1
                } else {
                    ws_client.is_reconnecting()
                }
            },
            Duration::from_secs(10),
        )
        .await;

        let mut handler = make_handler_with_account();
        handler.inner = Some(Arc::new(ws_client));
        handler
    }

    #[rstest]
    #[case::snapshot(serde_json::from_str(include_str!("../../test_data/ws_trade_subscribed.json")).unwrap())]
    #[case::subscribed(serde_json::json!({"type": "subscribed", "channel": "trade:0"}))]
    #[case::unsubscribed(serde_json::json!({"type": "unsubscribed", "channel": "trade:8"}))]
    #[case::already_subscribed(serde_json::json!({"error": {"code": 30003, "message": "Already Subscribed to : trade:0"}}))]
    #[case::not_subscribed(serde_json::json!({"error": {"code": 30002, "message": "Not Subscribed to : trade:8"}}))]
    #[case::rate_limit(serde_json::json!({"error": {"code": 30009}}))]
    #[case::inflight_limit(serde_json::json!({"error": {"code": 30010}}))]
    #[case::subscription_limit(serde_json::json!({"error": {"code": 23001}}))]
    #[case::invalid_channel(invalid_channel_error())]
    #[case::subscribe_failed(serde_json::json!({"error": {"code": 30012, "channel": "trade:0"}}))]
    #[case::null_id(serde_json::json!({"id": null, "error": {"code": 30009}}))]
    #[case::foreign_id(serde_json::json!({"id": "client-request-1", "error": {"code": 23001}}))]
    #[tokio::test]
    async fn late_answer_from_a_replaced_connection_is_ignored(#[case] answer: serde_json::Value) {
        let mut handler = make_handler_with_account();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        handler.observed_epoch = 2;
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(0), Some(response_tx));
        let unsubscribed = mark_unsubscribed_inflight(&mut handler, LighterWsChannel::Trade(8));
        let send_tx = serde_json::json!({"type": "jsonapi/sendtx", "code": 30010, "message": "x"});
        for value in [answer, send_tx] {
            raw_tx
                .send((1, Message::Text(value.to_string().into())))
                .unwrap();
        }

        drop(raw_tx);
        let message = handler.next().await;

        // A transaction answer from the replaced connection still counts
        assert!(
            matches!(
                message,
                Some(NautilusWsMessage::SendTxRejected {
                    code: Some(30010),
                    ..
                })
            ),
            "{message:?}"
        );
        assert_eq!(
            response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
        assert!(handler.inflight_subs.contains_key(&unsubscribed));
        assert!(handler.subscription_retries.is_empty());
        assert_eq!((handler.rejected_subs, handler.invalid_subs), (0, 0));
    }

    #[rstest]
    #[case::untagged(serde_json::json!({"type": "jsonapi/sendtx", "code": 30009}), 30009)]
    #[case::tagged(serde_json::json!({"type": "jsonapi/sendtx", "id": "tx:0a", "code": 30009}), 30009)]
    #[case::tagged_error(serde_json::json!({"id": "tx:0a", "error": {"code": 30010}}), 30010)]
    #[case::batch(serde_json::json!({"id": "tx-batch:7", "error": {"code": 23001}}), 23001)]
    #[tokio::test]
    async fn late_transaction_answer_leaves_subscriptions_unchanged(
        #[case] answer: serde_json::Value,
        #[case] expected: i64,
    ) {
        let mut handler = make_handler_with_account();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        handler.observed_epoch = 2;
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(0), None);
        raw_tx
            .send((1, Message::Text(answer.to_string().into())))
            .unwrap();
        drop(raw_tx);

        let message = handler.next().await;
        let (epoch, code) = match message {
            Some(
                NautilusWsMessage::SendTxRejected {
                    connection_epoch,
                    code: Some(code),
                    ..
                }
                | NautilusWsMessage::SendTxBatchResult {
                    connection_epoch,
                    code,
                    ..
                },
            ) => (connection_epoch, code),
            other => panic!("expected a transaction answer, was {other:?}"),
        };

        assert_eq!((epoch, code), (1, expected));
        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
        assert!(handler.subscription_retries.is_empty());
        assert_eq!((handler.rejected_subs, handler.invalid_subs), (0, 0));
    }

    #[rstest]
    #[case::reconnecting(false)]
    #[case::replaced(true)]
    #[tokio::test]
    async fn unread_reconnect_holds_queued_subscribes(#[case] replaced: bool) {
        let mut handler = make_reconnecting_handler(replaced).await;
        handler.queue_subscribe(LighterWsChannel::Trade(8), None, None);
        handler.queue_subscribe(LighterWsChannel::OrderBook(8), None, None);
        let queued = handler.pending_subs.clone();

        handler.pump_pending_subscribes().await;

        assert_eq!(queued.len(), 2);
        assert_eq!(handler.pending_subs, queued);
        assert!(handler.inflight_subs.is_empty());
        assert!(handler.book.work.is_empty());
    }

    #[tokio::test]
    async fn subscribe_send_ended_by_a_drop_is_not_an_error() {
        let handler = make_reconnecting_handler(false).await;

        let result = handler
            .dispatch_subscribe(LighterWsChannel::Trade(8), None)
            .await;

        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn pending_send_ends_when_the_connection_drops() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let _socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            drop_rx.await.unwrap();
        });

        // One message an hour, so the second send waits for the rate limit
        let quota = Quota::with_period(Duration::from_hours(1)).unwrap();
        let key = LIGHTER_WS_MESSAGE_RATE_LIMIT_KEY[0].to_string();
        let (ws_client, _raw_rx) = connect_to(addr, vec![(key, quota)]).await;
        send_on_connection(&ws_client, SecretString::from("first".to_owned()), 0)
            .await
            .unwrap();
        let mut second = Box::pin(send_on_connection(
            &ws_client,
            SecretString::from("second".to_owned()),
            0,
        ));
        assert!(second.as_mut().now_or_never().is_none());

        drop_tx.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), second)
            .await
            .expect("the send still waits after the drop");

        assert!(
            matches!(
                result,
                Err(LighterWsError::Transport(SendError::ConnectionChanged))
            ),
            "{result:?}"
        );
    }

    #[rstest]
    #[case::counted_before(true)]
    #[case::counted_after(false)]
    #[tokio::test]
    async fn unsubscribe_while_reconnecting_leaves_a_rejection_to_the_reconnect(
        #[case] counted_before: bool,
        #[values(false, true)] replaced: bool,
    ) {
        let mut handler = make_reconnecting_handler(replaced).await;
        let channel = LighterWsChannel::Trade(8);
        let (valid_tx, mut valid_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, channel.clone(), None);
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(valid_tx));

        if counted_before {
            handler.handle_control_value(&invalid_channel_error());
        }

        handler.unsubscribe(channel).await;

        if !counted_before {
            handler.handle_control_value(&invalid_channel_error());
        }

        handler.fail_rejected_subscriptions();

        assert_eq!(
            valid_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert!(handler.subscription_retries.is_empty());
        assert!(
            handler
                .subscriptions
                .pending_unsubscribe_topics()
                .is_empty()
        );

        handler.reset_subscription_attempts_after_reconnect();

        assert!(handler.inflight_subs.is_empty());
        assert_eq!(handler.invalid_subs, 0);
        assert_eq!(
            handler
                .pending_subs
                .iter()
                .map(|(topic, _)| topic.as_str())
                .collect::<Vec<_>>(),
            ["trade:7"]
        );
    }

    #[rstest]
    #[case::counted_before(true)]
    #[case::counted_after(false)]
    #[tokio::test]
    async fn book_replacement_while_reconnecting_leaves_a_rejection_to_the_reconnect(
        #[case] counted_before: bool,
    ) {
        let mut handler = make_reconnecting_handler(false).await;
        let channel = LighterWsChannel::OrderBook(8);
        handler.subscriptions.add_reference(&channel.topic_key());
        handler.book.delta_subs.insert(8);
        let (valid_tx, mut valid_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, channel, None);
        let (valid_topic, valid_generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(valid_tx));
        handler
            .subscription_attempts
            .get_mut(&valid_topic)
            .unwrap()
            .retries = SUBSCRIBE_RETRY_MAX;
        let (completion, _completion_rx) = tokio::sync::oneshot::channel();

        if counted_before {
            handler.handle_control_value(&invalid_channel_error());
        }

        let write = BookWrite {
            cancel: CancellationToken::new(),
            gate: SnapshotGate::default(),
            completion,
        };

        handler.queue_book_replacement(8, write);

        if !counted_before {
            handler.handle_control_value(&invalid_channel_error());
        }

        handler.fail_rejected_subscriptions();

        assert_eq!(
            valid_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(
            handler.inflight_subs.get(&valid_topic),
            Some(&valid_generation)
        );
        assert!(handler.subscription_retries.is_empty());
    }

    #[rstest]
    #[case::initial(false, &["subscribe"])]
    #[case::replacement(true, &["unsubscribe", "subscribe"])]
    #[tokio::test]
    async fn queued_book_write_is_sent_only_after_the_reconnect(
        #[case] replacement: bool,
        #[case] expected: &[&str],
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut first = tokio_tungstenite::accept_async(socket).await.unwrap();
            drop_rx.await.unwrap();
            let on_first = first.next().now_or_never();
            drop(first);
            let (socket, _) = listener.accept().await.unwrap();
            let mut second = tokio_tungstenite::accept_async(socket).await.unwrap();
            let mut requests = Vec::new();

            while let Some(Ok(message)) = second.next().await {
                let Message::Text(text) = message else {
                    continue;
                };

                let request: serde_json::Value = serde_json::from_str(&text).unwrap();
                if request["type"] == "subscribe" {
                    let snapshot = include_str!("../../test_data/ws_order_book_subscribed.json");
                    second.send(Message::Text(snapshot.into())).await.unwrap();
                }

                requests.push(request);
            }

            (on_first.is_none(), requests)
        });

        let (ws_client, raw_rx) = connect_to(addr, Vec::new()).await;
        let ws_client = Arc::new(ws_client);
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = make_handler_with_account();
        handler.inner = Some(ws_client.clone());
        handler.raw_rx = raw_rx;
        handler.cmd_rx = cmd_rx;
        handler.set_command_sender(cmd_tx.clone());
        handler.subscriptions.add_reference("order_book:0");
        handler.book.delta_subs.insert(0);

        if replacement {
            handler.start_book_recovery(0);
            assert!(handler.book.work.next().now_or_never().is_none());

            let Some(HandlerCommand::RecoverBook {
                market_index,
                cancel,
                gate,
                completion,
            }) = handler.cmd_rx.recv().await
            else {
                panic!("expected a book replacement command");
            };

            let write = BookWrite {
                cancel,
                gate,
                completion,
            };

            handler.queue_book_replacement(market_index, write);
        } else {
            handler.queue_subscribe(LighterWsChannel::OrderBook(0), None, None);
        }

        // Queues the write for the first connection; it starts only when polled after the swap
        handler.pump_pending_subscribes().await;
        assert!(
            handler
                .inflight_subs
                .contains_key(&Ustr::from("order_book:0"))
        );
        drop_tx.send(()).unwrap();
        wait_until_async(
            || async { ws_client.is_active() && ws_client.connection_epoch() == 1 },
            Duration::from_secs(10),
        )
        .await;

        let deltas = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match handler.next().await.unwrap() {
                    NautilusWsMessage::Reconnected { .. } => cmd_tx
                        .send(HandlerCommand::Subscribe {
                            channel: LighterWsChannel::OrderBook(0),
                            auth: None,
                            response_tx: None,
                        })
                        .unwrap(),
                    NautilusWsMessage::Deltas(deltas) => return deltas,
                    message => panic!("unexpected message: {message:?}"),
                }
            }
        })
        .await
        .expect("the replacement connection must deliver a snapshot");

        ws_client.disconnect().await;
        let (first_is_silent, requests) = server.await.unwrap();

        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert!(handler.book.snapshots_seen.contains(&0));
        assert!(first_is_silent);
        assert_eq!(
            requests,
            expected
                .iter()
                .map(|kind| json!({"type": kind, "channel": "order_book/0"}))
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn failed_unsubscribe_send_frees_the_slot() {
        let mut handler = make_handler_with_account();
        let channel = LighterWsChannel::Trade(8);
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, channel.clone(), Some(response_tx));
        let (rejected_tx, mut rejected_rx) = tokio::sync::oneshot::channel();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), Some(rejected_tx));
        let held_topic = mark_unsubscribed_inflight(&mut handler, LighterWsChannel::Trade(9));
        handler.handle_control_value(&invalid_channel_error());

        handler.unsubscribe(channel).await;

        assert_eq!(
            response_rx.try_recv(),
            Ok(Err(
                "subscription cancelled before venue acknowledgement: trade:8".to_string()
            ))
        );
        assert_eq!(
            handler.inflight_subs.keys().copied().collect::<Vec<_>>(),
            [held_topic]
        );
        assert_eq!(handler.invalid_subs, 0);
        assert_eq!(
            rejected_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        let (topic, _) = handler.subscription_retries.next().await.unwrap();
        assert_eq!(topic, Ustr::from("trade:7"));
        assert!(handler.subscription_retries.is_empty());
    }

    #[rstest]
    #[case::rate_limit(30009)]
    #[case::inflight_limit(30010)]
    #[case::unnamed_failure(30012)]
    #[tokio::test]
    async fn retry_frees_an_unsubscribed_book(#[case] code: u64) {
        let mut handler = make_handler_with_account();
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.set_command_sender(cmd_tx);
        // The depth consumer is still registered when the stream reference is gone
        handler.book.depth_subs.insert(8);
        mark_unsubscribed_inflight(&mut handler, LighterWsChannel::OrderBook(8));

        handler.handle_control_value(&serde_json::json!({"code": code}));

        assert!(handler.inflight_subs.is_empty());
        assert!(handler.pending_subs.is_empty());
        assert!(handler.subscription_retries.is_empty());
        assert!(handler.subscription_attempts.is_empty());
        assert!(handler.book.recovery.is_empty());
        assert!(handler.book.work.is_empty());
        assert!(cmd_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::trade(LighterWsChannel::Trade(8))]
    #[case::book(LighterWsChannel::OrderBook(8))]
    #[tokio::test]
    async fn named_failure_of_unsubscribed_slot_spares_the_resubscribe(
        #[case] channel: LighterWsChannel,
    ) {
        let mut handler = make_handler_with_account();
        let topic = mark_unsubscribed_inflight(&mut handler, channel.clone());
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        handler.queue_subscribe(channel, None, Some(response_tx));

        handler.handle_control_value(&serde_json::json!({"code": 30012, "channel": topic}));

        assert!(handler.inflight_subs.is_empty());
        assert_eq!(handler.pending_subs.len(), 1);
        assert_eq!(
            response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
    }

    #[tokio::test]
    async fn released_candidate_does_not_retry_later_subscribes() {
        let mut handler = make_handler_with_account();
        let (released, _) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), None);
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(8), None);
        handler.handle_control_value(&invalid_channel_error());
        let (later, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(9), None);

        handler.release_inflight_subscription(released);

        assert_eq!(
            handler
                .inflight_subs
                .clone()
                .into_iter()
                .collect::<Vec<_>>(),
            [(later, generation)]
        );
        assert_eq!(handler.subscription_retries.len(), 1);
    }

    #[rstest]
    #[case::reconnect(|handler: &mut FeedHandler| {
        handler.reset_subscription_attempts_after_reconnect();
        handler.pending_subs.clear();
    })]
    #[case::inflight_retry(|handler: &mut FeedHandler| {
        handler.handle_control_value(&serde_json::json!({"code": 30010}));
    })]
    #[case::canceled(|handler: &mut FeedHandler| {
        handler.cancel_subscription_attempt("trade:7", "canceled");
        handler.cancel_subscription_attempt("trade:8", "canceled");
        handler.fail_rejected_subscriptions();
    })]
    #[tokio::test]
    async fn rejection_count_clears_with_inflight_subscribes(
        #[case] clear_inflight: fn(&mut FeedHandler),
        #[values(23001, 30005)] code: u64,
    ) {
        let mut handler = make_handler_with_account();
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(7), None);
        mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(8), None);
        handler.handle_control_value(&serde_json::json!({"code": code}));
        let counted = handler.rejected_subs + handler.invalid_subs;

        clear_inflight(&mut handler);

        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        let (topic, generation) =
            mark_subscription_inflight(&mut handler, LighterWsChannel::Trade(9), Some(response_tx));
        handler.fail_rejected_subscriptions();

        assert_eq!(counted, 1);
        assert_eq!(handler.inflight_subs.get(&topic), Some(&generation));
        assert_eq!(
            response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
    }

    #[tokio::test]
    async fn test_binary_option_market_stats_single_and_all_dispatch_and_complete_typed_sub() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let subscriptions = SubscriptionState::new(':');
        let mut handler = FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, subscriptions);

        let topic = Ustr::from("bo_market_stats:19109");
        let (sub_tx, sub_rx) = tokio::sync::oneshot::channel();
        handler.queue_subscribe(
            LighterWsChannel::BinaryOptionMarketStats(LighterMarketSelection::Market(19_109)),
            None,
            Some(sub_tx),
        );
        let queued = handler.pending_subs.pop_front().unwrap();
        handler.inflight_subs.insert(queued.0, queued.1);

        // Unavailable quotes ("") stay None while explicit zero ("0.00") stays Some(0).
        let subscribed_frame = json!({
            "type": "subscribed/bo_market_stats",
            "channel": topic.as_str(),
            "bo_market_stats": {
                "symbol": "ETH-UPDOWN-5M-1797643500",
                "market_id": 19_109,
                "mid_price": "",
                "best_ask_price": "",
                "best_bid_price": "0",
                "last_trade_price": "0.00",
                "daily_base_token_volume": 0,
                "daily_quote_token_volume": 0,
                "daily_price_low": 0,
                "daily_price_high": 0,
                "daily_price_change": 0,
                "lifetime_quote_token_volume": 0,
                "open_interest": "0.0000",
                "status": "active",
                "outcome": 0
            },
            "timestamp": 1_797_643_200_123_u64
        });

        raw_tx
            .send((1, Message::Text(subscribed_frame.to_string().into())))
            .unwrap();
        let first = handler.next().await.expect("bo_market_stats snapshot");
        assert_eq!(sub_rx.await.unwrap(), Ok(()));

        let NautilusWsMessage::BinaryOptionMarketStats {
            stats,
            timestamp_ms,
        } = first
        else {
            panic!("expected BinaryOptionMarketStats, was {first:?}");
        };

        assert_eq!(timestamp_ms, 1_797_643_200_123);
        assert_eq!(stats.market_id, 19_109);
        assert_eq!(stats.mid_price, None);
        assert_eq!(stats.best_ask_price, None);
        assert_eq!(stats.best_bid_price, Some(Decimal::ZERO));
        assert_eq!(stats.last_trade_price, Decimal::ZERO);
        assert_eq!(
            stats.status,
            crate::common::enums::LighterMarketStatus::Active
        );

        // Stale-epoch subscribed/bo_market_stats must be dropped without resolving a newer waiter.
        handler.observed_epoch = 2;
        let (waiter_tx, mut waiter_rx) = tokio::sync::oneshot::channel();
        handler.queue_subscribe(
            LighterWsChannel::BinaryOptionMarketStats(LighterMarketSelection::Market(19_110)),
            None,
            Some(waiter_tx),
        );
        let queued_epoch_2 = handler.pending_subs.pop_front().unwrap();
        handler
            .inflight_subs
            .insert(queued_epoch_2.0, queued_epoch_2.1);
        let stale_frame = json!({
            "type": "subscribed/bo_market_stats",
            "channel": "bo_market_stats:19110",
            "bo_market_stats": {
                "symbol": "ETH-UPDOWN-5M-1797643500",
                "market_id": 19_110,
                "mid_price": "",
                "best_ask_price": "",
                "best_bid_price": "0",
                "last_trade_price": "0.00",
                "daily_base_token_volume": 0,
                "daily_quote_token_volume": 0,
                "daily_price_low": 0,
                "daily_price_high": 0,
                "daily_price_change": 0,
                "lifetime_quote_token_volume": 0,
                "open_interest": "0.0000",
                "status": "active",
                "outcome": 0
            },
            "timestamp": 1_797_643_200_123_u64
        });
        assert!(
            handler
                .handle_text_message(1, &stale_frame.to_string())
                .is_none()
        );
        assert_eq!(
            waiter_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        );

        let update_all = json!({
            "type": "update/bo_market_stats",
            "channel": "bo_market_stats:all",
            "bo_market_stats": {
                "19109": {
                    "symbol": "ETH-UPDOWN-5M-1797643500",
                    "market_id": 19_109,
                    "mid_price": "0.550",
                    "best_ask_price": "0.560",
                    "best_bid_price": "0.540",
                    "last_trade_price": "0.550",
                    "daily_base_token_volume": 10.5,
                    "daily_quote_token_volume": 5.775,
                    "daily_price_low": 0.45,
                    "daily_price_high": 0.60,
                    "daily_price_change": 0.1,
                    "lifetime_quote_token_volume": 5.775,
                    "open_interest": "12.0000",
                    "status": "waiting-for-settlement",
                    "outcome": 1
                }
            },
            "timestamp": 1_797_643_500_456_u64
        });
        raw_tx
            .send((1, Message::Text(update_all.to_string().into())))
            .unwrap();
        let second = handler.next().await.expect("bo_market_stats update");

        let NautilusWsMessage::BinaryOptionMarketStats {
            stats,
            timestamp_ms,
        } = second
        else {
            panic!("expected BinaryOptionMarketStats update, was {second:?}");
        };

        assert_eq!(timestamp_ms, 1_797_643_500_456);
        assert_eq!(stats.best_bid_price, Some(Decimal::new(540, 3)));
        assert_eq!(stats.best_ask_price, Some(Decimal::new(560, 3)));
        assert_eq!(
            stats.status,
            crate::common::enums::LighterMarketStatus::WaitingForSettlement
        );
        assert_eq!(stats.outcome, 1);

        drop(cmd_tx);
    }

    #[rstest]
    fn test_handle_trades_excludes_market_settlement_rows() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));

        let bo = InstrumentAny::BinaryOption(
            BinaryOption::builder()
                .instrument_id(InstrumentId::from("BTC-UPDOWN-1H-18954-BO.LIGHTER"))
                .raw_symbol(Symbol::new("BTC-UPDOWN-1H"))
                .asset_class(AssetClass::Alternative)
                .currency(Currency::USDC())
                .activation_ns(UnixNanos::from(1_000_000_000))
                .expiration_ns(UnixNanos::from(2_000_000_000))
                .price_precision(3)
                .size_precision(3)
                .price_increment(Price::from("0.001"))
                .size_increment(Quantity::from("0.001"))
                .ts_event(UnixNanos::from(1))
                .ts_init(UnixNanos::from(1))
                .build()
                .unwrap(),
        );
        handler.instruments.insert(18_954, bo);

        let execution: LighterTrade = serde_json::from_value(json!({
            "trade_id": 1001,
            "tx_hash": "abc",
            "type": "trade",
            "market_id": 18_954,
            "size": "2.500",
            "price": "0.520",
            "usd_amount": "1.300",
            "ask_id": 10,
            "bid_id": 11,
            "ask_client_id": 0,
            "bid_client_id": 0,
            "ask_account_id": 1,
            "bid_account_id": 2,
            "is_maker_ask": true,
            "block_height": 100,
            "timestamp": 1_797_643_210_000_i64,
            "transaction_time": 1_797_643_210_000_000_i64
        }))
        .unwrap();
        let mut settlement = execution.clone();
        settlement.trade_id = 1002;
        settlement.trade_type = LighterTradeType::MarketSettlement;
        settlement.price = Decimal::new(393, 3);

        let messages =
            handler.handle_trades(&[execution, settlement.clone()], &[], UnixNanos::from(5));
        assert_eq!(messages.len(), 1);

        let NautilusWsMessage::Trades(ticks) = &messages[0] else {
            panic!("expected Trades");
        };

        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks[0].trade_id.as_str(), "1001");
        assert_eq!(ticks[0].price.as_decimal(), Decimal::new(520, 3));

        // Settlement-only frame emits no ticks at all.
        let settlement_only = handler.handle_trades(&[settlement], &[], UnixNanos::from(6));
        assert!(settlement_only.is_empty());

        // Candles on binary option instruments are skipped to keep underlying oracle candles separate.
        let candles = vec![
            LighterWsCandle {
                t: 1_797_643_200_000,
                o: Decimal::new(50, 2),
                h: Decimal::new(55, 2),
                l: Decimal::new(48, 2),
                c: Decimal::new(52, 2),
                v: Decimal::new(10, 0),
                quote_volume: Decimal::new(5, 0),
                i: 1,
            },
            LighterWsCandle {
                t: 1_797_643_260_000,
                o: Decimal::new(52, 2),
                h: Decimal::new(58, 2),
                l: Decimal::new(51, 2),
                c: Decimal::new(57, 2),
                v: Decimal::new(12, 0),
                quote_volume: Decimal::new(6, 0),
                i: 2,
            },
        ];
        let bars =
            handler.handle_candles(Ustr::from("candle:18954:1m"), &candles, UnixNanos::from(7));
        assert!(bars.is_empty());
    }

    #[rstest]
    fn handle_frame_forwards_binary_option_positions_and_skips_malformed() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        handler.exec_account = Some((AccountId::from("LIGHTER-001"), 7));

        let snapshot_json = json!({
            "type": "subscribed/account_all_positions",
            "channel": "account_all_positions:7",
            "positions": {},
            "bo_positions": {
                "4206": {
                    "market_id": 4206,
                    "sign": 1,
                    "size": "100.0000",
                    "entry_quote": "65.000000",
                    "avg_entry_price": "0.65"
                }
            }
        });
        let snapshot_frame: LighterWsFrame = serde_json::from_value(snapshot_json).unwrap();
        let snapshot_msgs = handler.handle_frame(snapshot_frame, UnixNanos::from(10));

        let bo_snapshot = snapshot_msgs.iter().find_map(|msg| match msg {
            NautilusWsMessage::BinaryOptionPositionSnapshot {
                positions,
                skipped_market_ids,
                ..
            } => Some((positions.clone(), skipped_market_ids.clone())),
            _ => None,
        });

        let (positions, skipped_market_ids) =
            bo_snapshot.expect("expected BinaryOptionPositionSnapshot");
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].market_id, 4206);
        assert_eq!(positions[0].sign, 1);
        assert_eq!(positions[0].size, Decimal::new(100, 0));
        assert_eq!(skipped_market_ids, vec![4206]);

        // Incremental update clearing position (size = 0)
        let update_json = json!({
            "type": "update/account_all_positions",
            "channel": "account_all_positions:7",
            "positions": {},
            "bo_positions": {
                "4206": {
                    "market_id": 4206,
                    "sign": 1,
                    "size": "0.0000",
                    "entry_quote": "0.000000",
                    "avg_entry_price": "0.00"
                }
            }
        });
        let update_frame: LighterWsFrame = serde_json::from_value(update_json).unwrap();
        let update_msgs = handler.handle_frame(update_frame, UnixNanos::from(11));

        let bo_update = update_msgs.iter().find_map(|msg| match msg {
            NautilusWsMessage::BinaryOptionPositionUpdate {
                positions,
                closed_market_ids,
                ..
            } => Some((positions.clone(), closed_market_ids.clone())),
            _ => None,
        });

        let (positions, closed_market_ids) =
            bo_update.expect("expected incremental BinaryOptionPositionUpdate");
        assert_eq!(positions.len(), 1);
        assert!(positions[0].size.is_zero());
        assert_eq!(closed_market_ids, vec![4206]);

        // Malformed incremental bo_positions emits invalidation
        let malformed_json = json!({
            "type": "update/account_all_positions",
            "channel": "account_all_positions:7",
            "positions": {},
            "bo_positions": {"4206": {"market_id": 4206, "sign": 0, "size": "1"}}
        });
        let malformed_frame: LighterWsFrame = serde_json::from_value(malformed_json).unwrap();
        let malformed_msgs = handler.handle_frame(malformed_frame, UnixNanos::from(12));
        assert!(malformed_msgs.iter().any(|msg| matches!(
            msg,
            NautilusWsMessage::BinaryOptionPositionMalformed { is_snapshot: false }
        )));

        // Malformed snapshot bo_positions emits invalidation while preserving shared Positions stream sync
        let malformed_snapshot_json = json!({
            "type": "subscribed/account_all_positions",
            "channel": "account_all_positions:7",
            "positions": {},
            "bo_positions": {"4206": {"market_id": 4206, "sign": 0, "size": "1"}}
        });
        let malformed_snapshot_frame: LighterWsFrame =
            serde_json::from_value(malformed_snapshot_json).unwrap();
        let malformed_snapshot_msgs =
            handler.handle_frame(malformed_snapshot_frame, UnixNanos::from(13));
        assert!(malformed_snapshot_msgs.iter().any(|msg| matches!(
            msg,
            NautilusWsMessage::BinaryOptionPositionMalformed { is_snapshot: true }
        )));

        // Explicit zero BO row in a snapshot populates closed_market_ids, while a zero BO row
        // naming a cached perpetual is skipped rather than emitted as a closure.
        handler.instruments.insert(1, stub_eth_perp_instrument());
        let zero_snapshot_json = json!({
            "type": "subscribed/account_all_positions",
            "channel": "account_all_positions:7",
            "positions": {},
            "bo_positions": {
                "4206": {
                    "market_id": 4206,
                    "sign": 1,
                    "size": "0.0000",
                    "entry_quote": "0.000000",
                    "avg_entry_price": "0.00"
                },
                "1": {
                    "market_id": 1,
                    "sign": 1,
                    "size": "0.0000",
                    "entry_quote": "0.000000",
                    "avg_entry_price": "0.00"
                }
            }
        });
        let zero_snapshot_frame: LighterWsFrame =
            serde_json::from_value(zero_snapshot_json).unwrap();
        let zero_snapshot_msgs = handler.handle_frame(zero_snapshot_frame, UnixNanos::from(14));

        let (closed_ids, skipped_ids, pos_ids) = zero_snapshot_msgs
            .iter()
            .find_map(|msg| match msg {
                NautilusWsMessage::BinaryOptionPositionSnapshot {
                    positions,
                    closed_market_ids,
                    skipped_market_ids,
                    ..
                } => Some((
                    closed_market_ids.clone(),
                    skipped_market_ids.clone(),
                    positions.iter().map(|p| p.market_id).collect::<Vec<_>>(),
                )),
                _ => None,
            })
            .expect("expected BinaryOptionPositionSnapshot with explicit zero");

        assert_eq!(closed_ids, vec![4206]);
        assert_eq!(skipped_ids, vec![1]);
        assert_eq!(pos_ids, vec![4206]);
        assert!(malformed_snapshot_msgs.iter().any(|msg| matches!(
            msg,
            NautilusWsMessage::AccountStreamFirstFrame(AccountStream::Positions)
        )));
    }

    #[rstest]
    fn handle_frame_splits_orders_snapshot_and_routes_bo_settlement_separately() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        handler.exec_account = Some((AccountId::from("LIGHTER-001"), 10));

        // Empty subscribed/account_all_orders emits AccountOrdersSnapshot(vec![]) + FirstFrame.
        let snapshot_frame: LighterWsFrame = serde_json::from_value(json!({
            "type": "subscribed/account_all_orders",
            "channel": "account_all_orders:10",
            "orders": {},
        }))
        .unwrap();
        let msgs = handler.handle_frame(snapshot_frame, UnixNanos::from(1));
        assert!(msgs.iter().any(|m| matches!(
            m,
            NautilusWsMessage::AccountOrdersSnapshot(orders) if orders.is_empty()
        )));
        assert!(msgs.iter().any(|m| matches!(
            m,
            NautilusWsMessage::AccountStreamFirstFrame(AccountStream::Orders)
        )));

        // account_all_trades routes BO market-settlement to ExecutionReport::Settlement
        // (even uncached) while keeping perpetual market-settlement on ExecutionReport::Fill.
        handler.instruments.insert(0, stub_eth_perp_instrument());
        let trades_fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/http_binary_option_trades.json"
        ))
        .unwrap();
        let bo_settlement = trades_fixture["trades"][1].clone();
        let mut perp_settlement = bo_settlement.clone();
        perp_settlement["trade_id"] = json!(555_001);
        perp_settlement["trade_id_str"] = json!("555001");
        perp_settlement["market_id"] = json!(0);
        perp_settlement["market_symbol"] = json!("ETH");
        perp_settlement["market_kind"] = json!("perp");
        perp_settlement["bid_account_id"] = json!(10);
        perp_settlement["ask_account_id"] = json!(999);

        let trades_frame: LighterWsFrame = serde_json::from_value(json!({
            "type": "update/account_all_trades",
            "channel": "account_all_trades:10",
            "trades": {
                "0": [perp_settlement],
                "17840": [bo_settlement],
            },
        }))
        .unwrap();
        let trade_msgs = handler.handle_frame(trades_frame, UnixNanos::from(2));

        let reports = trade_msgs.iter().find_map(|m| match m {
            NautilusWsMessage::ExecutionReports(reports) => Some(reports),
            _ => None,
        });

        let reports = reports.expect("expected ExecutionReports containing Fill and Settlement");
        assert_eq!(reports.len(), 2);
        assert!(reports.iter().any(|r| matches!(
            r,
            ExecutionReport::Settlement(trade) if trade.market_id == 17_840
        )));
        assert!(reports.iter().any(|r| matches!(
            r,
            ExecutionReport::Fill(trade) if trade.market_id == 0 && trade.trade_id == 555_001
        )));

        // subscribed/account_all_trades replays owned BO market-settlement receipts while skipping regular fills.
        let regular_bo = trades_fixture["trades"][0].clone();
        let trades_snapshot_frame: LighterWsFrame = serde_json::from_value(json!({
            "type": "subscribed/account_all_trades",
            "channel": "account_all_trades:10",
            "trades": [regular_bo, bo_settlement],
            "total_volume": "0",
            "monthly_volume": "0",
            "weekly_volume": "0",
            "daily_volume": "0",
        }))
        .unwrap();
        let snap_msgs = handler.handle_frame(trades_snapshot_frame, UnixNanos::from(3));

        let snap_reports = snap_msgs
            .iter()
            .find_map(|m| match m {
                NautilusWsMessage::ExecutionReports(reports) => Some(reports),
                _ => None,
            })
            .expect("expected ExecutionReports containing BO Settlement from trades snapshot");

        assert_eq!(snap_reports.len(), 1);
        assert!(matches!(
            &snap_reports[0],
            ExecutionReport::Settlement(trade) if trade.market_id == 17_840
        ));
    }

    #[rstest]
    fn handle_account_orders_forwards_uncached_bo_orders_but_drops_uncached_non_bo() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler =
            FeedHandler::new(signal, cmd_rx, raw_rx, out_tx, SubscriptionState::new(':'));
        handler.exec_account = Some((AccountId::from("LIGHTER-001"), 7));

        let bo_order = json!({
            "order_index": 8801,
            "client_order_index": 101,
            "order_id": "8801",
            "client_order_id": "101",
            "market_index": 19_999,
            "market_kind": "bo",
            "owner_account_index": 7,
            "initial_base_amount": "50.0000",
            "price": "0.60",
            "nonce": 1,
            "remaining_base_amount": "50.0000",
            "is_ask": false,
            "base_size": 500_000,
            "base_price": 60,
            "filled_base_amount": "0.0000",
            "filled_quote_amount": "0.000000",
            "side": "",
            "type": "limit",
            "time_in_force": "good-till-time",
            "reduce_only": false,
            "trigger_price": "0.00",
            "order_expiry": 1_800_000_000_000_i64,
            "status": "open",
            "trigger_status": "na",
            "trigger_time": 0,
            "parent_order_index": 0,
            "parent_order_id": "0",
            "to_trigger_order_id_0": "0",
            "to_trigger_order_id_1": "0",
            "to_cancel_order_id_0": "0",
            "block_height": 1,
            "timestamp": 1_797_490_000,
            "created_at": 1_797_490_000,
            "updated_at": 1_797_490_000,
            "transaction_time": 1_797_490_000_000_000_i64,
            "integrator_fee_collector_index": "0",
            "integrator_taker_fee": "0",
            "integrator_maker_fee": "0"
        });
        let mut perp_order = bo_order.clone();
        perp_order["order_index"] = json!(8802);
        perp_order["order_id"] = json!("8802");
        perp_order["market_index"] = json!(99);
        perp_order["market_kind"] = json!("perp");

        let frame: LighterWsFrame = serde_json::from_value(json!({
            "type": "update/account_all_orders",
            "channel": "account_all_orders:7",
            "orders": {
                "19999": [bo_order],
                "99": [perp_order],
            }
        }))
        .unwrap();

        let msgs = handler.handle_frame(frame, UnixNanos::from(15));

        let forwarded: Vec<i64> = msgs
            .iter()
            .filter_map(|msg| match msg {
                NautilusWsMessage::ExecutionReports(reports) => Some(reports),
                _ => None,
            })
            .flatten()
            .filter_map(|rep| match rep {
                ExecutionReport::Order(order) => Some(order.market_index),
                _ => None,
            })
            .collect();

        assert_eq!(forwarded, vec![19_999]);
    }
}
