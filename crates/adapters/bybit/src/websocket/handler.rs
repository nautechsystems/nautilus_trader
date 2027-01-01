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

//! WebSocket message handler for Bybit.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use dashmap::DashMap;
use futures_util::future::OptionFuture;
use nautilus_core::{
    AtomicMap,
    string::secret::{REDACTED, SecretString},
};
use nautilus_live::book::snapshot::SnapshotGate;
use nautilus_model::{identifiers::InstrumentId, instruments::InstrumentAny};
use nautilus_network::{
    error::SendError,
    retry::{RetryManager, create_websocket_retry_manager},
    websocket::{AuthTracker, SubscriptionState, WebSocketClient, split_topic},
};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    enums::{BybitWsOperation, BybitWsPublicChannel},
    error::{BybitWsError, BybitWsResult, create_bybit_timeout_error, should_retry_bybit_error},
    messages::{
        BybitSubscription, BybitWebSocketError, BybitWsFrame, BybitWsMessage, BybitWsResponse,
        BybitWsSubscriptionMsg,
    },
    option_subscriptions::{OptionSubscriptionSession, OptionSubscriptions},
    parse::parse_bybit_ws_frame,
};
use crate::common::{
    enums::{BybitProductType, BybitWsOrderRequestOp},
    instruments::{cash_order_price, validate_option_price_in_cache},
    parse::parse_price,
    rate_limit::{
        BYBIT_RATE_LIMIT_HEADER, BYBIT_RATE_LIMIT_RESET_HEADER, BYBIT_RATE_LIMIT_STATUS_HEADER,
        BybitRateLimiter,
    },
};

/// Semantic order command whose time-sensitive header is built at send time.
#[derive(Debug)]
pub struct BybitWsOrderCommand {
    pub(crate) req_id: String,
    pub(crate) op: BybitWsOrderRequestOp,
    pub(crate) category: BybitProductType,
    pub(crate) weight: u32,
    pub(crate) referer: Option<String>,
    pub(crate) args: Vec<Value>,
    pub(crate) option_price_instrument: Option<InstrumentId>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BybitWsSignedOrderRequest {
    req_id: String,
    op: BybitWsOrderRequestOp,
    header: BybitWsSignedOrderHeader,
    args: Vec<Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "SCREAMING-KEBAB-CASE")]
struct BybitWsSignedOrderHeader {
    x_bapi_timestamp: String,
    x_bapi_recv_window: String,
    #[serde(rename = "Referer", skip_serializing_if = "Option::is_none")]
    referer: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct PendingRate {
    endpoint: &'static str,
    category: BybitProductType,
}

#[derive(Debug)]
enum OrderSendFailure {
    NotSent(BybitWsError),
    Ambiguous(BybitWsError),
}

/// Commands sent from the outer client to the inner message handler.
#[derive(Debug)]
pub enum HandlerCommand {
    SetClient(WebSocketClient),
    Disconnect,
    Authenticate {
        payload: SecretString,
    },
    Subscribe {
        topics: Vec<String>,
    },
    /// Subscribes to a book topic, opening `gate` once the connection confirms the write.
    ///
    /// A queued write always runs, since another subscription can hold the same topic.
    SubscribeBook {
        payload: String,
        gate: SnapshotGate,
        completion: tokio::sync::oneshot::Sender<BybitWsResult<()>>,
    },
    Unsubscribe {
        topics: Vec<String>,
    },
    /// Sends the next queued operation for each listed option topic with no request in flight.
    SendOptionSubscriptions {
        topics: Vec<String>,
    },
    /// Replaces a book subscription on the current connection, opening `gate` once both writes
    /// complete.
    ResubscribeBook {
        topic: String,
        cancel: CancellationToken,
        gate: SnapshotGate,
        completion: tokio::sync::oneshot::Sender<BybitWsResult<()>>,
    },
    SendOrder {
        command: BybitWsOrderCommand,
    },
    SendOrders {
        commands: Vec<BybitWsOrderCommand>,
    },
}

type SubscriptionSend =
    Pin<Box<dyn Future<Output = (u64, std::vec::IntoIter<String>)> + Send + Sync>>;

pub(super) struct BybitWsFeedHandler {
    cancellation_token: CancellationToken,
    inner: Option<Arc<WebSocketClient>>,
    cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
    raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
    out_tx: tokio::sync::mpsc::UnboundedSender<BybitWsMessage>,
    auth_tracker: AuthTracker,
    auth_timeout: Duration,
    auth_deadline: Option<tokio::time::Instant>,
    subscriptions: SubscriptionState,
    public_epoch: Option<u64>,
    queued_at_handoff: VecDeque<HandlerCommand>,
    sending: Option<SubscriptionSend>,
    option_session: Option<OptionSubscriptionSession>,
    order_instruments: Arc<AtomicMap<Ustr, InstrumentAny>>,
    rate_limiter: BybitRateLimiter,
    recv_window_ms: Arc<AtomicU64>,
    pending_rates: DashMap<String, PendingRate>,
    pending_orders: VecDeque<BybitWsOrderCommand>,
    retry_manager: RetryManager<BybitWsError>,
}

impl BybitWsFeedHandler {
    /// Creates a new [`BybitWsFeedHandler`] instance.
    #[expect(
        clippy::too_many_arguments,
        reason = "handler owns the channels and shared session state"
    )]
    pub(super) fn new(
        cancellation_token: CancellationToken,
        cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
        raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
        out_tx: tokio::sync::mpsc::UnboundedSender<BybitWsMessage>,
        auth_tracker: AuthTracker,
        auth_timeout: Duration,
        subscriptions: SubscriptionState,
        requires_auth: bool,
        option_subscriptions: Option<Arc<Mutex<OptionSubscriptions>>>,
        order_instruments: Arc<AtomicMap<Ustr, InstrumentAny>>,
        rate_limiter: BybitRateLimiter,
        recv_window_ms: Arc<AtomicU64>,
    ) -> Self {
        let option_session = option_subscriptions
            .map(|requests| OptionSubscriptionSession::new(requests, subscriptions.clone()));

        Self {
            cancellation_token,
            inner: None,
            cmd_rx,
            raw_rx,
            out_tx,
            auth_tracker,
            auth_timeout,
            auth_deadline: None,
            subscriptions,
            public_epoch: (!requires_auth && option_session.is_none()).then_some(0),
            queued_at_handoff: VecDeque::new(),
            sending: None,
            option_session,
            order_instruments,
            rate_limiter,
            recv_window_ms,
            pending_rates: DashMap::new(),
            pending_orders: VecDeque::new(),
            retry_manager: create_websocket_retry_manager(),
        }
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.cancellation_token.is_cancelled()
    }

    pub(super) fn capture_public_commands(&mut self) {
        // An unrelated sender can reserve a slot before publishing its command.
        // Capture actual commands so a count cannot swallow a later replay.
        for _ in 0..self.cmd_rx.len() {
            let Ok(command) = self.cmd_rx.try_recv() else {
                break;
            };

            self.queued_at_handoff.push_back(command);
        }
    }

    fn is_replayed_topic(&self, payload: &str) -> bool {
        let Ok(request) = serde_json::from_str::<BybitSubscription>(payload) else {
            return false;
        };

        let [topic] = request.args.as_slice() else {
            return false;
        };

        let (channel, Some(_)) = split_topic(topic, self.subscriptions.delimiter()) else {
            return false;
        };

        matches!(
            channel.parse(),
            Ok(BybitWsPublicChannel::PublicTrade
                | BybitWsPublicChannel::Kline
                | BybitWsPublicChannel::Tickers)
        )
    }

    async fn send_subscriptions(&mut self, mut topics: std::vec::IntoIter<String>, queued: bool) {
        while let Some(payload) = topics.next() {
            log::debug!("Processing subscription command: topic={payload}");

            if let Some(epoch) = self.public_epoch
                && self.is_replayed_topic(&payload)
            {
                if queued {
                    continue;
                }

                if let Some(client) = &self.inner {
                    self.sending = Some(Self::subscription_send(
                        Arc::clone(client),
                        epoch,
                        payload,
                        topics,
                    ));
                    return;
                }

                log::error!("Cannot send subscription without a WebSocket client");
                return;
            }

            if let Err(e) = self
                .send_secret_with_retry(payload.clone().into(), None)
                .await
            {
                log::error!("Failed to send subscription command: topic={payload}, error={e}");
            }
        }
    }

    fn subscription_send(
        client: Arc<WebSocketClient>,
        epoch: u64,
        payload: String,
        remaining: std::vec::IntoIter<String>,
    ) -> SubscriptionSend {
        Box::pin(async move {
            while client.connection_epoch() == epoch && client.is_active() {
                match client
                    .send_text_on_connection(payload.clone(), None, epoch)
                    .await
                {
                    Ok(()) | Err(SendError::ConnectionChanged) => break,
                    // A full control allowance rejects the request before enqueue
                    Err(SendError::BufferFull) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(e) => {
                        log::error!(
                            "Failed to send subscription command: topic={payload}, error={e}"
                        );
                        break;
                    }
                }
            }

            (epoch, remaining)
        })
    }

    async fn send_secret_with_retry(
        &self,
        payload: SecretString,
        connection_epoch: Option<u64>,
    ) -> Result<(), BybitWsError> {
        if let Some(client) = &self.inner {
            self.retry_manager
                .invocation(
                    "websocket_send",
                    || {
                        let payload = payload.clone();
                        async move {
                            let payload = payload.expose_secret().to_owned();

                            let result = match connection_epoch {
                                Some(epoch) => {
                                    client.send_text_on_connection(payload, None, epoch).await
                                }
                                None => client.send_text(payload, None).await,
                            };

                            result.map_err(|e| match e {
                                SendError::ConnectionChanged => BybitWsError::Authentication(
                                    "Connection changed before authentication".to_string(),
                                ),
                                e => BybitWsError::Transport(format!("Send failed: {e}")),
                            })
                        }
                    },
                    should_retry_bybit_error,
                    |e| create_bybit_timeout_error(e.to_string()),
                )
                .execute()
                .await
        } else {
            Err(BybitWsError::ClientError(
                "No active WebSocket client".to_string(),
            ))
        }
    }

    // Confirms the write on the current connection; a failed write is not replayed on the next
    async fn write_book_subscription(&self, payload: String) -> BybitWsResult<()> {
        let client = self.inner.as_ref().ok_or(BybitWsError::NotConnected)?;
        let epoch = client.connection_epoch();

        client
            .send_text_on_connection(payload, None, epoch)
            .await
            .map_err(|e| BybitWsError::Transport(e.to_string()))
    }

    // Writes both requests on one connection so the venue replaces the subscription it serves,
    // and never stops between them, since a depth-1 topic can also carry quotes
    async fn resubscribe_book(&self, topic: &str) -> BybitWsResult<()> {
        let client = self.inner.as_ref().ok_or(BybitWsError::NotConnected)?;
        let epoch = client.connection_epoch();

        // Keeps the topic replayed on reconnect until the venue confirms the new subscription
        self.subscriptions.mark_failure(topic);

        let topic = topic.to_string();

        for op in [BybitWsOperation::Unsubscribe, BybitWsOperation::Subscribe] {
            let request = BybitSubscription {
                op,
                args: vec![topic.clone()],
                req_id: Some(topic.clone()),
            };

            let payload = serde_json::to_string(&request)?;
            client.send_text_on_connection(payload, None, epoch).await?;
        }

        Ok(())
    }

    async fn send_order(&self, command: &BybitWsOrderCommand) -> Result<bool, OrderSendFailure> {
        if !self.auth_tracker.is_authenticated() {
            return Ok(false);
        }

        let client = self.inner.as_ref().ok_or_else(|| {
            OrderSendFailure::NotSent(BybitWsError::ClientError(
                "No active WebSocket client".to_string(),
            ))
        })?;
        let (endpoint, _) = order_operation(command.op);

        tokio::select! {
            biased;
            () = self.cancellation_token.cancelled() => return Ok(false),
            result = self.rate_limiter.acquire_ws_order(endpoint, command.category, command.weight) => {
                result.map_err(|e| OrderSendFailure::NotSent(BybitWsError::ClientError(e)))?;
            }
        }

        if !self.auth_tracker.is_authenticated() {
            return Ok(false);
        }

        self.validate_option_prices(command)
            .map_err(|e| OrderSendFailure::NotSent(BybitWsError::ClientError(format!("{e:#}"))))?;

        let connection_epoch = client.connection_epoch();
        let recv_window_ms = self.recv_window_ms.load(Ordering::Acquire);
        let request = BybitWsSignedOrderRequest {
            req_id: command.req_id.clone(),
            op: command.op,
            header: BybitWsSignedOrderHeader {
                x_bapi_timestamp: nautilus_core::time::get_atomic_clock_realtime()
                    .get_time_ms()
                    .to_string(),
                x_bapi_recv_window: recv_window_ms.to_string(),
                referer: command.referer.clone(),
            },
            args: command.args.clone(),
        };
        let payload = serde_json::to_string(&request)
            .map_err(|e| OrderSendFailure::NotSent(BybitWsError::Json(e.to_string())))?;

        self.write_order(
            &command.req_id,
            PendingRate {
                endpoint,
                category: command.category,
            },
            client.send_text_on_connection(payload, None, connection_epoch),
        )
        .await
    }

    fn validate_option_prices(&self, command: &BybitWsOrderCommand) -> anyhow::Result<()> {
        let Some(instrument_id) = command.option_price_instrument else {
            return Ok(());
        };

        let args = command
            .args
            .first()
            .context("missing Bybit option order args")?;

        let orders: &[Value] = if matches!(
            command.op,
            BybitWsOrderRequestOp::CreateBatch | BybitWsOrderRequestOp::AmendBatch
        ) {
            args["request"]
                .as_array()
                .context("missing Bybit option order batch")?
        } else {
            std::slice::from_ref(args)
        };

        let is_create = matches!(
            command.op,
            BybitWsOrderRequestOp::Create | BybitWsOrderRequestOp::CreateBatch
        );
        let mut instruments = None;

        for order in orders {
            let order_iv = if is_create {
                order["orderIv"].as_str()
            } else {
                None
            };

            if let Some(price) = cash_order_price(order.get("price"), order_iv) {
                let price = price.as_str().context("invalid Bybit option order price")?;
                let price = parse_price(price, "price")?;
                let cache = instruments.get_or_insert_with(|| self.order_instruments.load());
                validate_option_price_in_cache(cache, instrument_id, price)?;
            }
        }

        Ok(())
    }

    async fn write_order(
        &self,
        req_id: &str,
        rate: PendingRate,
        write: impl Future<Output = Result<(), SendError>>,
    ) -> Result<bool, OrderSendFailure> {
        let result = tokio::select! {
            biased;
            () = self.cancellation_token.cancelled() => {
                if self.pending_rates.contains_key(req_id) {
                    return Err(OrderSendFailure::Ambiguous(BybitWsError::ClientError(
                        "WebSocket handler stopped during write".to_string(),
                    )));
                }
                return Err(OrderSendFailure::NotSent(BybitWsError::ClientError(
                    "WebSocket handler stopped before write".to_string(),
                )));
            }
            result = async {
                self.pending_rates.insert(req_id.to_string(), rate);
                write.await
            } => result,
        };

        match result {
            Ok(()) => Ok(true),
            Err(e) => self.classify_order_send_error(req_id, e),
        }
    }

    fn classify_order_send_error(
        &self,
        req_id: &str,
        error: SendError,
    ) -> Result<bool, OrderSendFailure> {
        match error {
            SendError::ConnectionChanged => {
                self.pending_rates.remove(req_id);
                self.auth_tracker.invalidate();
                Ok(false)
            }
            SendError::Timeout => {
                self.pending_rates.remove(req_id);
                self.auth_tracker.invalidate();
                Err(OrderSendFailure::NotSent(BybitWsError::ClientError(
                    "Order command was not written".to_string(),
                )))
            }
            SendError::InvalidInput(_) | SendError::BufferFull | SendError::Closed => {
                self.pending_rates.remove(req_id);
                Err(OrderSendFailure::NotSent(BybitWsError::ClientError(
                    "Order command was not written".to_string(),
                )))
            }
            error => Err(OrderSendFailure::Ambiguous(BybitWsError::Send(
                error.to_string(),
            ))),
        }
    }

    pub(super) async fn next(&mut self) -> Option<BybitWsMessage> {
        loop {
            if !self.is_stopped()
                && self.auth_tracker.is_authenticated()
                && let Some(command) = self.pending_orders.front()
            {
                let message = match self.send_order(command).await {
                    Ok(true) => None,
                    Ok(false) => continue,
                    Err(OrderSendFailure::NotSent(error)) => {
                        Some(order_not_sent_message(command, &error))
                    }
                    Err(OrderSendFailure::Ambiguous(error)) => {
                        log::warn!(
                            "Ambiguous order send failure: req_id={}, error={error}",
                            command.req_id
                        );
                        None
                    }
                };

                self.pending_orders.pop_front();

                if message.is_some() {
                    return message;
                }
                continue;
            }

            let option_ack_deadline = self
                .option_session
                .as_ref()
                .and_then(OptionSubscriptionSession::ack_deadline);
            tokio::select! {
                Some((epoch, topics)) = OptionFuture::from(self.sending.as_mut()), if self.sending.is_some() => {
                    self.sending = None;
                    self.send_subscriptions(topics, Some(epoch) != self.public_epoch).await;
                }
                Some((cmd, queued)) = async {
                    match self.queued_at_handoff.pop_front() {
                        Some(cmd) => Some((cmd, true)),
                        None => self.cmd_rx.recv().await.map(|cmd| (cmd, false)),
                    }
                }, if self.sending.is_none() => {
                    match cmd {
                        HandlerCommand::SetClient(client) => {
                            log::debug!("WebSocketClient received by handler");
                            self.inner = Some(Arc::new(client));
                        }
                        HandlerCommand::Disconnect => {
                            log::debug!("Disconnect command received");

                            if let Some(client) = self.inner.take() {
                                client.disconnect().await;
                            }
                        }
                        HandlerCommand::Authenticate { payload } => {
                            log::debug!("Authenticate command received");

                            let epoch = self.inner.as_deref().map(WebSocketClient::connection_epoch);
                            if let Err(e) = self.send_secret_with_retry(payload, epoch).await {
                                log::error!("Failed to send authentication after retries: {e}");
                            }
                            self.auth_deadline = Some(tokio::time::Instant::now() + self.auth_timeout);
                        }
                        HandlerCommand::Subscribe { topics } | HandlerCommand::Unsubscribe { topics } => {
                            self.send_subscriptions(topics.into_iter(), queued).await;
                        }
                        HandlerCommand::SubscribeBook { payload, gate, completion } => {
                            let result = self.write_book_subscription(payload).await;

                            if result.is_ok() {
                                gate.open();
                            }
                            let _ = completion.send(result);
                        }
                        HandlerCommand::SendOptionSubscriptions { topics } => {
                            if let Some((session, ws_client)) = self.option_session() {
                                for topic in topics {
                                    session.send_queued(ws_client, &topic).await;
                                }
                            }
                        }
                        HandlerCommand::ResubscribeBook { topic, cancel, gate, completion } => {
                            if cancel.is_cancelled() {
                                continue;
                            }

                            let result = self.resubscribe_book(&topic).await;

                            if result.is_ok() {
                                gate.open();
                            }
                            let _ = completion.send(result);
                        }
                        HandlerCommand::SendOrder { command } => {
                            self.pending_orders.push_back(command);
                        }
                        HandlerCommand::SendOrders { commands } => {
                            self.pending_orders.extend(commands);
                        }
                    }
                }

                // An unresolved attempt would hold authentication-gated replay indefinitely
                () = tokio::time::sleep_until(
                    self.auth_deadline.unwrap_or_else(tokio::time::Instant::now),
                ), if self.auth_deadline.is_some() => {
                    self.auth_deadline = None;
                    log::error!(
                        "WebSocket authentication timed out: timeout={:?}",
                        self.auth_timeout
                    );
                    self.auth_tracker.fail("Authentication timed out");
                }

                () = async {
                    if let Some(deadline) = option_ack_deadline {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if option_ack_deadline.is_some() => {
                    if let Some((session, ws_client)) = self.option_session() {
                        session.check_ack_deadline(ws_client);
                    }
                }

                () = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                    if self.is_stopped() {
                        log::debug!("Stop signal received during idle period");
                        return None;
                    }
                }

                msg = self.raw_rx.recv() => {
                    let (epoch, msg) = match msg {
                        Some(frame) => frame,
                        None => {
                            log::debug!("WebSocket stream closed");
                            return None;
                        }
                    };

                    if let Message::Ping(data) = &msg {
                        log::trace!("Received ping frame with {} bytes", data.len());

                        if let Some(client) = &self.inner
                            && let Err(e) = client.send_pong(data.to_vec()).await
                        {
                            log::warn!("Failed to send pong frame: error={e}");
                        }
                        continue;
                    }

                    let (frame, reply_topic) = match Self::parse_raw_frame(msg, self.option_session.is_some()) {
                        Some(frame) => frame,
                        None => continue,
                    };

                    if self.is_stopped() {
                        log::debug!("Stop signal received");
                        return None;
                    }

                    match frame {
                        BybitWsFrame::Subscription(ref sub_msg) => {
                            if let Some((session, ws_client)) = self.option_session() {
                                session.handle_legacy_ack(
                                    ws_client, epoch,
                                    &sub_msg.op,
                                    sub_msg.req_id.as_deref(),
                                    reply_topic.as_deref(),
                                    sub_msg.success,
                                ).await;
                            } else if self.option_session.is_none() {
                                self.handle_subscription_ack(sub_msg);
                            }
                        }
                        BybitWsFrame::SubscriptionOption(response) => {
                            if let Some((session, ws_client)) = self.option_session() {
                                session.handle_ack(ws_client, epoch, &response).await;
                            }
                        }
                        BybitWsFrame::Auth(auth_response) => {
                            self.auth_deadline = None;
                            let is_success = auth_response.success.unwrap_or(false)
                                || (auth_response.ret_code == Some(0));

                            if is_success {
                                self.auth_tracker.succeed();
                                log::debug!("WebSocket authenticated");
                            } else {
                                let error_msg = auth_failure_text(auth_response.ret_msg.as_deref());
                                self.auth_tracker.fail(error_msg.as_str());
                                log::error!("WebSocket authentication failed: error={error_msg}");
                            }
                            return Some(BybitWsMessage::Auth(auth_response));
                        }
                        BybitWsFrame::ErrorResponse(ref resp) => {
                            // Failed subscription/unsubscription ACKs arrive as
                            // ErrorResponse when success=false. Route them through
                            // the subscription state machine when the op field is
                            // present, otherwise forward as a generic error.
                            // A rejected authentication also arrives as ErrorResponse.
                            if resp.op == Some(BybitWsOperation::Auth) {
                                self.auth_deadline = None;
                                let error_msg = auth_failure_text(resp.ret_msg.as_deref());
                                self.auth_tracker.fail(error_msg.as_str());
                                log::error!("WebSocket authentication failed: error={error_msg}");
                                let mut sanitized = resp.clone();
                                sanitized.ret_msg = Some(error_msg);
                                let error = BybitWebSocketError::from_response(&sanitized);
                                return Some(BybitWsMessage::Error(error));
                            }

                            if let Some(op) = &resp.op {
                                if *op == BybitWsOperation::Subscribe
                                    || *op == BybitWsOperation::Unsubscribe
                                {
                                    if let Some((session, ws_client)) = self.option_session() {
                                        let ret_msg = resp.ret_msg.as_deref().unwrap_or_default();
                                        let success = *op == BybitWsOperation::Subscribe
                                            && is_already_subscribed_error(ret_msg);
                                        session.handle_legacy_ack(
                                            ws_client, epoch, op, resp.req_id.as_deref(),
                                            reply_topic.as_deref(), success,
                                        ).await;
                                    } else if self.option_session.is_none() {
                                        self.handle_subscription_error(resp);
                                    }
                                } else {
                                    let error = BybitWebSocketError::from_response(resp);
                                    return Some(BybitWsMessage::Error(error));
                                }
                            } else {
                                let error = BybitWebSocketError::from_response(resp);
                                return Some(BybitWsMessage::Error(error));
                            }
                        }
                        BybitWsFrame::OrderResponse(resp) => {
                            self.observe_order_rate_limit(&resp);
                            return Some(BybitWsMessage::OrderResponse(resp));
                        }
                        BybitWsFrame::Orderbook(msg) => {
                            return Some(BybitWsMessage::Orderbook(msg));
                        }
                        BybitWsFrame::Trade(msg) => {
                            return Some(BybitWsMessage::Trade(msg));
                        }
                        BybitWsFrame::Liquidation(msg) => {
                            return Some(BybitWsMessage::Liquidation(msg));
                        }
                        BybitWsFrame::Kline(msg) => {
                            return Some(BybitWsMessage::Kline(msg));
                        }
                        BybitWsFrame::TickerLinear(msg) => {
                            return Some(BybitWsMessage::TickerLinear(msg));
                        }
                        BybitWsFrame::TickerOption(msg) => {
                            return Some(BybitWsMessage::TickerOption(msg));
                        }
                        BybitWsFrame::AccountOrder(msg) => {
                            return Some(BybitWsMessage::AccountOrder(msg));
                        }
                        BybitWsFrame::AccountExecution(msg) => {
                            return Some(BybitWsMessage::AccountExecution(msg));
                        }
                        BybitWsFrame::AccountExecutionFast(msg) => {
                            return Some(BybitWsMessage::AccountExecutionFast(msg));
                        }
                        BybitWsFrame::AccountWallet(msg) => {
                            return Some(BybitWsMessage::AccountWallet(msg));
                        }
                        BybitWsFrame::AccountPosition(msg) => {
                            return Some(BybitWsMessage::AccountPosition(msg));
                        }
                        BybitWsFrame::Reconnected => {
                            if let Some(current) = &mut self.public_epoch {
                                // A later writer can already be active while book frames still
                                // need the reset that precedes them in the receive queue.
                                if epoch <= *current || self.inner.as_ref().is_some_and(|client| client.connection_epoch() < epoch) {
                                    continue;
                                }
                                *current = epoch;
                            }
                            if let Some(session) = &mut self.option_session
                                && (self.inner.as_ref().is_some_and(|client| client.connection_epoch() != epoch)
                                    || !session.advance_epoch(epoch))
                            {
                                continue;
                            }
                            self.auth_deadline = None;
                            self.auth_tracker.invalidate();
                            return Some(BybitWsMessage::Reconnected);
                        }
                        BybitWsFrame::Unknown(value) => {
                            log::debug!(
                                "Unknown WebSocket frame: {}",
                                unknown_frame_summary(&value)
                            );
                        }
                    }
                }
            }
        }
    }

    fn observe_order_rate_limit(&self, response: &super::messages::BybitWsOrderResponse) {
        let Some(req_id) = response.req_id.as_deref() else {
            return;
        };
        let Some((_, pending)) = self.pending_rates.remove(req_id) else {
            return;
        };
        let Some(header) = response.header.as_ref() else {
            return;
        };
        let parse_u32 = |key: &str| {
            header.get(key).and_then(|value| {
                value
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .or_else(|| value.as_str()?.parse::<u32>().ok())
            })
        };
        let Some(limit) = parse_u32(BYBIT_RATE_LIMIT_HEADER) else {
            return;
        };
        let Some(remaining) = parse_u32(BYBIT_RATE_LIMIT_STATUS_HEADER) else {
            return;
        };
        let reset_timestamp_ms = header.get(BYBIT_RATE_LIMIT_RESET_HEADER).and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str()?.parse::<i64>().ok())
        });
        self.rate_limiter.observe_account(
            pending.endpoint,
            Some(pending.category),
            limit,
            remaining,
            reset_timestamp_ms,
        );
    }

    fn option_session(&mut self) -> Option<(&mut OptionSubscriptionSession, &WebSocketClient)> {
        self.option_session.as_mut().zip(self.inner.as_deref())
    }

    fn handle_subscription_ack(&self, sub_msg: &BybitWsSubscriptionMsg) {
        match sub_msg.op {
            BybitWsOperation::Subscribe => {
                if sub_msg.success {
                    if let Some(topic) = &sub_msg.req_id {
                        self.subscriptions.confirm_subscribe(topic);
                        log::debug!("Subscription confirmed: topic={topic}");
                    } else {
                        // No req_id, fall back to confirming all pending
                        for topic in self.subscriptions.pending_subscribe_topics() {
                            self.subscriptions.confirm_subscribe(&topic);
                            log::debug!("Subscription confirmed (bulk): topic={topic}");
                        }
                    }
                } else if let Some(topic) = &sub_msg.req_id {
                    self.subscriptions.mark_failure(topic);
                    log::warn!(
                        "Subscription failed: topic={topic}, error={:?}",
                        sub_msg.ret_msg
                    );
                } else {
                    for topic in self.subscriptions.pending_subscribe_topics() {
                        self.subscriptions.mark_failure(&topic);
                        log::warn!(
                            "Subscription failed (bulk): topic={topic}, error={:?}",
                            sub_msg.ret_msg
                        );
                    }
                }
            }
            BybitWsOperation::Unsubscribe => {
                if sub_msg.success {
                    if let Some(topic) = &sub_msg.req_id {
                        self.subscriptions.confirm_unsubscribe(topic);
                        log::debug!("Unsubscription confirmed: topic={topic}");
                    } else {
                        for topic in self.subscriptions.pending_unsubscribe_topics() {
                            self.subscriptions.confirm_unsubscribe(&topic);
                            log::debug!("Unsubscription confirmed (bulk): topic={topic}");
                        }
                    }
                } else {
                    let topic_desc = sub_msg.req_id.as_deref().unwrap_or("unknown");
                    log::warn!(
                        "Unsubscription failed: topic={topic_desc}, error={:?}",
                        sub_msg.ret_msg
                    );
                }
            }
            _ => {}
        }
    }

    fn handle_subscription_error(&self, resp: &BybitWsResponse) {
        let topic = resp.req_id.as_deref().unwrap_or("unknown");
        let error_msg = resp.ret_msg.as_deref().unwrap_or("unknown error");

        match resp.op {
            Some(BybitWsOperation::Subscribe) => {
                // Duplicate subscribe is harmless: the topic is active on the
                // venue, so confirm it instead of looping retries every reconnect.
                if is_already_subscribed_error(error_msg)
                    && let Some(ref req_id) = resp.req_id
                {
                    self.subscriptions.confirm_subscribe(req_id);
                    log::debug!("Subscription duplicate ignored: topic={topic}, error={error_msg}");
                    return;
                }

                if let Some(ref req_id) = resp.req_id {
                    self.subscriptions.mark_failure(req_id);
                } else {
                    for t in self.subscriptions.pending_subscribe_topics() {
                        self.subscriptions.mark_failure(&t);
                    }
                }
                log::warn!("Subscription error: topic={topic}, error={error_msg}");
            }
            Some(BybitWsOperation::Unsubscribe) => {
                log::warn!("Unsubscription error: topic={topic}, error={error_msg}");
            }
            _ => {}
        }
    }

    fn parse_raw_frame(
        msg: Message,
        option_session: bool,
    ) -> Option<(BybitWsFrame, Option<String>)> {
        match msg {
            Message::Text(text) => {
                if text == nautilus_network::RECONNECTED {
                    log::debug!("Received WebSocket reconnected signal");
                    return Some((BybitWsFrame::Reconnected, None));
                }

                if text.trim().eq_ignore_ascii_case("pong") {
                    return None;
                }

                log::trace!("Raw websocket message: {} bytes", text.len());

                let value: serde_json::Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(e) => {
                        log::error!("{}", malformed_frame_message(&e, &text));
                        return None;
                    }
                };

                let op = value.get("op").and_then(Value::as_str);
                if op == Some(BybitWsOperation::Pong.as_ref()) {
                    return None;
                }

                let Ok(reply_topic) = option_reply_topic(&value, op, option_session) else {
                    return Some((BybitWsFrame::Unknown(value), None));
                };

                Some((parse_bybit_ws_frame(value), reply_topic))
            }
            Message::Binary(msg) => {
                log::debug!("Raw binary frame ({} bytes)", msg.len());
                None
            }
            Message::Close(_) => {
                log::debug!("Received close message, waiting for reconnection");
                None
            }
            _ => None,
        }
    }
}

impl Drop for BybitWsFeedHandler {
    fn drop(&mut self) {
        self.cmd_rx.close();

        while let Ok(command) = self.cmd_rx.try_recv() {
            match command {
                HandlerCommand::SendOrder { command } => self.pending_orders.push_back(command),
                HandlerCommand::SendOrders { commands } => self.pending_orders.extend(commands),
                _ => {}
            }
        }

        let error = BybitWsError::ClientError("WebSocket handler stopped before write".to_string());

        for command in &self.pending_orders {
            // Cancellation during the transport write leaves the result ambiguous.
            if !self.pending_rates.contains_key(&command.req_id) {
                let _ = self.out_tx.send(order_not_sent_message(command, &error));
            }
        }
    }
}

fn option_reply_topic(
    value: &Value,
    op: Option<&str>,
    option_session: bool,
) -> Result<Option<String>, ()> {
    if !option_session || !matches!(op, Some("subscribe" | "unsubscribe")) {
        return Ok(None);
    }

    match value.get("topic") {
        Some(Value::String(topic)) => Ok(Some(topic.clone())),
        None | Some(Value::Null) => Ok(None),
        Some(_) => Err(()),
    }
}

fn order_operation(op: BybitWsOrderRequestOp) -> (&'static str, &'static str) {
    match op {
        BybitWsOrderRequestOp::Create => ("/v5/order/create", "order.create"),
        BybitWsOrderRequestOp::Amend => ("/v5/order/amend", "order.amend"),
        BybitWsOrderRequestOp::Cancel => ("/v5/order/cancel", "order.cancel"),
        BybitWsOrderRequestOp::CreateBatch => ("/v5/order/create-batch", "order.create-batch"),
        BybitWsOrderRequestOp::AmendBatch => ("/v5/order/amend-batch", "order.amend-batch"),
        BybitWsOrderRequestOp::CancelBatch => ("/v5/order/cancel-batch", "order.cancel-batch"),
    }
}

fn order_not_sent_message(command: &BybitWsOrderCommand, error: &BybitWsError) -> BybitWsMessage {
    BybitWsMessage::OrderNotSent {
        request_id: command.req_id.clone(),
        reason: error.to_string(),
    }
}

fn is_already_subscribed_error(error_msg: &str) -> bool {
    error_msg
        .to_ascii_lowercase()
        .contains("already subscribed")
}

fn auth_failure_text(ret_msg: Option<&str>) -> String {
    ret_msg
        .map(sanitized_log_text)
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "Authentication rejected".to_string())
}

fn malformed_frame_message(error: &serde_json::Error, text: &str) -> String {
    let len = text.len();
    if frame_carries_auth(text) {
        return format!("Failed to parse WebSocket authentication message: {error} ({len} bytes)");
    }

    match sanitized_excerpt(text) {
        Some(excerpt) => format!("Failed to parse WebSocket message: {error}: {excerpt}"),
        None => format!("Failed to parse WebSocket message: {error} ({len} bytes)"),
    }
}

fn unknown_frame_summary(value: &serde_json::Value) -> String {
    let Some(object) = value.as_object() else {
        return "non-object".to_string();
    };

    let mut keys = Vec::new();

    for key in object.keys() {
        if key.len() >= 16 {
            keys.push(REDACTED.to_string());
        } else {
            keys.push(key.clone());
        }
    }

    keys.sort();
    format!("keys={keys:?}")
}

fn frame_carries_auth(text: &str) -> bool {
    let mut scan = AuthScan::default();
    for ch in text.chars() {
        scan.push(ch);
    }

    scan.finish()
}

#[derive(Default)]
struct AuthScan {
    depth: i32,
    in_string: bool,
    escape: bool,
    expect_key: bool,
    collecting_key: bool,
    collecting_op: bool,
    last_key_is_op: bool,
    buffer: String,
    last_op: Option<String>,
    incomplete_op: Option<String>,
}

impl AuthScan {
    fn push(&mut self, ch: char) {
        if self.in_string {
            self.push_string(ch);
            return;
        }

        self.push_structural(ch);
    }

    fn push_string(&mut self, ch: char) {
        if self.escape {
            self.escape = false;

            if self.collecting_key || self.collecting_op {
                self.buffer.push(ch);
            }

            return;
        }

        if ch == '\\' {
            self.escape = true;
            return;
        }

        if ch == '"' {
            self.close_string();
            return;
        }

        if self.collecting_key || self.collecting_op {
            self.buffer.push(ch);
        }
    }

    fn close_string(&mut self) {
        self.in_string = false;

        if self.collecting_op {
            self.last_op = Some(std::mem::take(&mut self.buffer));
            self.incomplete_op = None;
            self.collecting_op = false;
            return;
        }

        if self.collecting_key {
            self.last_key_is_op = self.buffer.eq_ignore_ascii_case("op");
            self.buffer.clear();
            self.collecting_key = false;
            return;
        }

        self.buffer.clear();
    }

    fn push_structural(&mut self, ch: char) {
        match ch {
            '"' => self.open_string(),
            '{' => self.open_container(true),
            '[' => self.open_container(false),
            '}' | ']' => self.close_container(),
            ',' if self.depth == 1 => {
                self.expect_key = true;
                self.last_key_is_op = false;
            }
            _ => {}
        }
    }

    fn open_string(&mut self) {
        self.in_string = true;
        self.buffer.clear();

        if self.depth == 1 && self.expect_key {
            self.collecting_key = true;
            self.expect_key = false;
            return;
        }

        if self.depth == 1 && self.last_key_is_op {
            self.collecting_op = true;
            self.last_key_is_op = false;
        }
    }

    fn open_container(&mut self, object: bool) {
        self.depth += 1;

        if object && self.depth == 1 {
            self.expect_key = true;
        }

        self.last_key_is_op = false;
    }

    fn close_container(&mut self) {
        self.depth -= 1;
        self.expect_key = false;
        self.last_key_is_op = false;
    }

    fn finish(mut self) -> bool {
        if self.collecting_op {
            self.incomplete_op = Some(self.buffer);
        }

        self.last_op
            .is_some_and(|op| op.eq_ignore_ascii_case("auth"))
            || self
                .incomplete_op
                .is_some_and(|op| "auth".starts_with(&op.to_ascii_lowercase()))
    }
}

fn sanitized_excerpt(text: &str) -> Option<String> {
    let mut excerpt = ExcerptScan::default();
    for ch in text.chars() {
        excerpt.push(ch);
    }

    excerpt.finish()
}

#[derive(Default)]
struct ExcerptScan {
    output: String,
    unquoted: String,
    in_string: bool,
    escape: bool,
    unsafe_unquoted: bool,
}

impl ExcerptScan {
    fn push(&mut self, ch: char) {
        if self.in_string {
            self.push_string(ch);
            return;
        }

        self.push_outside(ch);
    }

    fn push_string(&mut self, ch: char) {
        if self.escape {
            self.escape = false;
            return;
        }

        if ch == '\\' {
            self.escape = true;
            return;
        }

        if ch == '"' {
            self.in_string = false;
            self.output.push('"');
        }
    }

    fn push_outside(&mut self, ch: char) {
        if ch == '"' {
            self.flush_unquoted();
            self.in_string = true;
            self.output.push('"');
            return;
        }

        if is_log_control(ch) {
            self.flush_unquoted();
            self.output.push('?');
            return;
        }

        if ch.is_ascii_alphanumeric() {
            self.unquoted.push(ch);
            return;
        }

        self.flush_unquoted();
        self.output.push(ch);
    }

    fn flush_unquoted(&mut self) {
        flush_unquoted_token(
            &mut self.output,
            &mut self.unquoted,
            &mut self.unsafe_unquoted,
        );
    }

    fn finish(mut self) -> Option<String> {
        if self.in_string {
            self.output.push('"');
        }

        self.flush_unquoted();

        if self.unsafe_unquoted {
            return None;
        }

        let mut excerpt: String = self.output.chars().take(96).collect();
        if self.output.chars().count() > 96 {
            excerpt.push_str("...");
        }

        Some(excerpt)
    }
}

fn flush_unquoted_token(output: &mut String, token: &mut String, unsafe_unquoted: &mut bool) {
    if !token.is_empty() {
        *unsafe_unquoted = true;
    }

    output.push_str(token);
    token.clear();
}

fn sanitized_log_text(text: &str) -> String {
    let mut output = String::new();
    let mut token = String::new();

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            token.push(ch);
            continue;
        }

        flush_redacted_token(&mut output, &mut token);
        if is_log_control(ch) {
            output.push('?');
        } else {
            output.push(ch);
        }
    }

    flush_redacted_token(&mut output, &mut token);
    let mut bounded: String = output.chars().take(80).collect();
    if output.chars().count() > 80 {
        bounded.push_str("...");
    }

    bounded
}

fn flush_redacted_token(output: &mut String, token: &mut String) {
    if token.len() >= 12 {
        output.push_str(REDACTED);
    } else {
        output.push_str(token);
    }

    token.clear();
}

fn is_log_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{200B}'..='\u{200D}'
                | '\u{2060}'
                | '\u{2066}'..='\u{2069}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{FEFF}'
        )
}

#[cfg(test)]
pub(super) mod tests {
    use futures_util::{SinkExt, StreamExt};
    use nautilus_common::testing::wait_until_async;
    use nautilus_core::string::secret::REDACTED;
    use nautilus_model::instruments::Instrument;
    use nautilus_network::{
        mode::ConnectionMode,
        websocket::{WebSocketConfig, auth::AuthState, channel_epoch_message_handler},
    };
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::{
            consts::BYBIT_WS_TOPIC_DELIMITER,
            enums::{BybitCancelType, BybitOrderStatus},
            parse::parse_option_instrument,
            rate_limit::BybitRateLimiter,
            testing::{eth_option_definition, eth_option_instrument, load_test_json},
        },
        websocket::{
            client::tests::accept_option_socket, option_subscriptions::OptionSubscription,
        },
    };

    pub(crate) fn create_test_handler() -> BybitWsFeedHandler {
        let cancellation_token = CancellationToken::new();
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let auth_tracker = AuthTracker::new();
        let subscriptions = SubscriptionState::new(BYBIT_WS_TOPIC_DELIMITER);

        BybitWsFeedHandler::new(
            cancellation_token,
            cmd_rx,
            raw_rx,
            tokio::sync::mpsc::unbounded_channel().0,
            auth_tracker,
            Duration::from_secs(5),
            subscriptions,
            true,
            None,
            Arc::new(AtomicMap::new()),
            BybitRateLimiter::for_websocket(
                "wss://bybit-handler-test.invalid",
                Some("test-key"),
                None,
            ),
            Arc::new(AtomicU64::new(5_000)),
        )
    }

    #[tokio::test]
    async fn test_authentication_with_full_replay_buffer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (replayed_tx, replayed_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let _first = tokio_tungstenite::accept_async(first).await.unwrap();
            let (replacement, _) = listener.accept().await.unwrap();
            let mut replacement = tokio_tungstenite::accept_async(replacement).await.unwrap();
            assert_eq!(
                replacement.next().await.unwrap().unwrap(),
                Message::text("authenticate")
            );
            replacement
                .send(Message::text(load_test_json("ws_auth_success.json")))
                .await
                .unwrap();
            assert_eq!(
                replacement.next().await.unwrap().unwrap(),
                Message::text("held")
            );
            replayed_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });

        let mut handler = create_test_handler();
        let tracker = handler.auth_tracker.clone();
        let (message_handler, raw_rx) = channel_epoch_message_handler();
        handler.raw_rx = raw_rx;
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.cmd_rx = cmd_rx;
        let config = WebSocketConfig::builder()
            .url(format!("ws://{address}"))
            .writer_capacity(1)
            .reconnect_delay_initial_ms(1)
            .reconnect_delay_max_ms(1)
            .reconnect_jitter_ms(0)
            .build()
            .unwrap();
        let client = WebSocketClient::epoch_builder()
            .config(config)
            .epoch_handler(message_handler)
            .connect()
            .await
            .unwrap();
        client.set_auth_tracker(tracker.clone(), true);

        // Enqueue and request reconnect without yielding so the writer retains this message
        client.send_text("held".to_string(), None).await.unwrap();
        assert!(client.request_reconnect());
        wait_until_async(
            || async { client.is_active() && client.connection_epoch() == 1 },
            Duration::from_secs(5),
        )
        .await;
        assert!(matches!(
            client.send_text("overflow".to_string(), None).await,
            Err(SendError::BufferFull)
        ));
        handler.inner = Some(Arc::new(client));
        let stale = tokio::time::timeout(
            Duration::from_secs(5),
            handler.send_secret_with_retry(SecretString::from("stale-auth".to_string()), Some(0)),
        )
        .await
        .unwrap();
        assert!(
            matches!(stale, Err(BybitWsError::Authentication(message)) if message == "Connection changed before authentication")
        );
        cmd_tx
            .send(HandlerCommand::Authenticate {
                payload: SecretString::from("authenticate".to_string()),
            })
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(BybitWsMessage::Auth(response)) = handler.next().await {
                    assert_eq!(response.success, Some(true));
                    break;
                }
            }
        })
        .await
        .unwrap();

        assert!(tracker.is_authenticated());
        tokio::time::timeout(Duration::from_secs(5), replayed_rx)
            .await
            .unwrap()
            .unwrap();
        handler.inner.as_ref().unwrap().disconnect().await;
        server.abort();
    }

    #[tokio::test]
    async fn test_authentication_timeout_discards_replay_buffer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (received_tx, received_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let _first = tokio_tungstenite::accept_async(first).await.unwrap();
            let (replacement, _) = listener.accept().await.unwrap();
            let mut replacement = tokio_tungstenite::accept_async(replacement).await.unwrap();
            assert_eq!(
                replacement.next().await.unwrap().unwrap(),
                Message::text("authenticate")
            );
            // The venue never replies to authentication
            received_tx
                .send(replacement.next().await.unwrap().unwrap())
                .unwrap();
            std::future::pending::<()>().await;
        });

        let auth_timeout = Duration::from_millis(200);
        let mut handler = create_test_handler();
        handler.auth_timeout = auth_timeout;
        let tracker = handler.auth_tracker.clone();
        let (message_handler, raw_rx) = channel_epoch_message_handler();
        handler.raw_rx = raw_rx;
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.cmd_rx = cmd_rx;
        let config = WebSocketConfig::builder()
            .url(format!("ws://{address}"))
            .writer_capacity(1)
            .reconnect_delay_initial_ms(1)
            .reconnect_delay_max_ms(1)
            .reconnect_jitter_ms(0)
            .build()
            .unwrap();
        let client = WebSocketClient::epoch_builder()
            .config(config)
            .epoch_handler(message_handler)
            .connect()
            .await
            .unwrap();
        client.set_auth_tracker(tracker.clone(), true);

        // Enqueue and request reconnect without yielding so the writer retains this message
        client.send_text("held".to_string(), None).await.unwrap();
        assert!(client.request_reconnect());
        wait_until_async(
            || async { client.is_active() && client.connection_epoch() == 1 },
            Duration::from_secs(5),
        )
        .await;
        handler.inner = Some(Arc::new(client));
        // Consume the reconnect notification first, as it cancels a started timeout
        handler.next().await;
        let pending = tracker.begin();
        cmd_tx
            .send(HandlerCommand::Authenticate {
                payload: SecretString::from("authenticate".to_string()),
            })
            .unwrap();

        let started = tokio::time::Instant::now();
        tokio::select! {
            message = handler.next() => panic!("unexpected handler message: {message:?}"),
            () = wait_until_async(
                || async { tracker.auth_state() == AuthState::Failed },
                Duration::from_secs(5),
            ) => {}
        }
        let elapsed = started.elapsed();
        let client = handler.inner.as_ref().unwrap();
        // The discarded message released the only writer permit
        wait_until_async(
            || async { client.send_text("released".to_string(), None).await.is_ok() },
            Duration::from_secs(5),
        )
        .await;
        let received = tokio::time::timeout(Duration::from_secs(5), received_rx)
            .await
            .unwrap()
            .unwrap();

        assert!(elapsed >= auth_timeout);
        assert_eq!(
            pending.await,
            Ok(Err("Authentication timed out".to_string()))
        );
        assert_eq!(received, Message::text("released"));
        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[case::auth_reply(
        load_test_json("ws_auth_success.json"),
        AuthState::Authenticated,
        Ok(Ok(()))
    )]
    #[case::auth_rejection(
        load_test_json("ws_auth_failure.json"),
        AuthState::Failed,
        Ok(Err("API key is invalid.".to_string()))
    )]
    #[case::reconnected(
        nautilus_network::RECONNECTED.to_string(),
        AuthState::Unauthenticated,
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    )]
    #[tokio::test(start_paused = true)]
    async fn test_authentication_timeout_cancelled(
        #[case] frame: String,
        #[case] expected_state: AuthState,
        #[case] expected_result: Result<
            Result<(), String>,
            tokio::sync::oneshot::error::TryRecvError,
        >,
    ) {
        let mut handler = create_test_handler();
        let tracker = handler.auth_tracker.clone();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.cmd_rx = cmd_rx;
        let mut pending = tracker.begin();
        cmd_tx
            .send(HandlerCommand::Authenticate {
                payload: SecretString::from("authenticate".to_string()),
            })
            .unwrap();

        // Process the command before the frame so the frame cancels a started timeout
        let started = tokio::time::timeout(handler.auth_timeout / 2, handler.next()).await;
        raw_tx.send((0, Message::Text(frame.into()))).unwrap();
        handler.next().await;
        let idle = tokio::time::timeout(handler.auth_timeout * 2, handler.next()).await;

        assert!(started.is_err());
        assert!(idle.is_err());
        assert_eq!(tracker.auth_state(), expected_state);
        assert_eq!(pending.try_recv(), expected_result);
    }

    async fn connect_book_handler() -> (
        BybitWsFeedHandler,
        tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        tokio::sync::mpsc::UnboundedReceiver<Value>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (requests_tx, requests_rx) = tokio::sync::mpsc::unbounded_channel();

        // Forwards each request as it arrives, since a completed write may still be queued
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();

            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let request = serde_json::from_str::<Value>(&text).unwrap();

                if requests_tx.send(request).is_err() {
                    break;
                }
            }
        });

        let mut handler = create_test_handler();
        let (message_handler, raw_rx) = channel_epoch_message_handler();
        handler.raw_rx = raw_rx;
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.cmd_rx = cmd_rx;
        let config = WebSocketConfig::builder()
            .url(format!("ws://{address}"))
            .build()
            .unwrap();
        let client = WebSocketClient::epoch_builder()
            .config(config)
            .epoch_handler(message_handler)
            .connect()
            .await
            .unwrap();
        handler.inner = Some(Arc::new(client));

        (handler, cmd_tx, requests_rx)
    }

    async fn complete_book_command(
        handler: &mut BybitWsFeedHandler,
        receiver: tokio::sync::oneshot::Receiver<BybitWsResult<()>>,
    ) -> Result<BybitWsResult<()>, tokio::sync::oneshot::error::RecvError> {
        let drive = async {
            loop {
                handler.next().await;
            }
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = receiver => result,
                () = drive => unreachable!("handler loop never ends"),
            }
        })
        .await
        .unwrap()
    }

    async fn next_request(requests: &mut tokio::sync::mpsc::UnboundedReceiver<Value>) -> Value {
        tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn subscription_request(op: &str, topic: &str) -> Value {
        serde_json::json!({"op": op, "args": [topic], "req_id": topic})
    }

    #[tokio::test]
    async fn test_public_replay_dispatches_frames_during_subscription_write() {
        let (mut handler, sender, mut requests) = connect_book_handler().await;
        handler.public_epoch = Some(0);
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        let request = subscription_request("subscribe", "publicTrade.BTCUSDT");
        sender
            .send(HandlerCommand::Subscribe {
                topics: vec![request.to_string()],
            })
            .unwrap();

        // Keep the writer from running between the command and the incoming frame
        let mut next = Box::pin(handler.next());
        assert!(futures_util::poll!(&mut next).is_pending());
        let barrier = serde_json::json!({"success": false, "ret_msg": "write checkpoint"});
        raw_tx
            .send((0, Message::text(barrier.to_string())))
            .unwrap();
        assert!(matches!(
            futures_util::poll!(&mut next),
            std::task::Poll::Ready(Some(BybitWsMessage::Error(e))) if e.message == "write checkpoint"
        ));
        drop(next);
        assert_eq!(next_request(&mut requests).await, request);
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[case::active(false)]
    #[case::successive_reconnects(true)]
    #[tokio::test]
    async fn test_public_replay_retries_full_writer_before_remaining_topics(
        #[case] reconnect: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (message_handler, raw_rx) = channel_epoch_message_handler();
        let (received, mut epochs) = tokio::sync::mpsc::unbounded_channel();
        let config = WebSocketConfig::builder()
            .url(format!("ws://{address}"))
            .writer_capacity(1)
            .build()
            .unwrap();

        let connect = WebSocketClient::epoch_builder()
            .config(config)
            .epoch_handler(Arc::new(move |epoch, message| {
                message_handler(epoch, message);
                received.send(epoch).unwrap();
            }))
            .connect();

        let (transport, mut socket) = tokio::join!(connect, accept_option_socket(&listener));
        let transport = transport.unwrap();
        let mut handler = create_test_handler();
        let (sender, commands) = tokio::sync::mpsc::unbounded_channel();
        handler.cmd_rx = commands;
        handler.raw_rx = raw_rx;
        handler.public_epoch = Some(0);

        let requests = [
            "publicTrade.BTCUSDT",
            "orderbook.1.BTCUSDT",
            "tickers.BTCUSDT",
        ]
        .map(|topic| subscription_request("subscribe", topic));
        transport.send_pong(vec![1]).await.unwrap();
        assert!(matches!(
            transport.send_pong(vec![2]).await,
            Err(SendError::BufferFull)
        ));
        sender.send(HandlerCommand::SetClient(transport)).unwrap();
        sender
            .send(HandlerCommand::Subscribe {
                topics: requests.iter().map(ToString::to_string).collect(),
            })
            .unwrap();

        let mut next = Box::pin(handler.next());
        assert!(futures_util::poll!(&mut next).is_pending());

        drop(next);

        let expected = if reconnect {
            // Deliver both reconnect markers before resuming the in-flight batch
            let pending = handler.sending.take().unwrap();
            let (release, wait) = tokio::sync::oneshot::channel();
            handler.sending = Some(Box::pin(async move {
                wait.await.unwrap();
                pending.await
            }));

            let [trade, book, _retired] = requests;

            let replace = async {
                assert!(handler.inner.as_ref().unwrap().request_reconnect());
                let mut middle = accept_option_socket(&listener).await;
                assert_eq!(epochs.recv().await, Some(1));
                let snapshot = load_test_json("ws_orderbook_snapshot.json");
                middle.send(Message::text(snapshot)).await.unwrap();
                assert_eq!(epochs.recv().await, Some(1));

                assert!(handler.inner.as_ref().unwrap().request_reconnect());
                let active = accept_option_socket(&listener).await;
                assert_eq!(epochs.recv().await, Some(2));

                for epoch in [1, 2] {
                    assert!(matches!(
                        handler.next().await,
                        Some(BybitWsMessage::Reconnected)
                    ));
                    handler.capture_public_commands();
                    sender
                        .send(HandlerCommand::Subscribe {
                            topics: vec![trade.to_string()],
                        })
                        .unwrap();

                    if epoch == 1 {
                        let frame = handler.next().await;
                        assert!(
                            matches!(frame, Some(BybitWsMessage::Orderbook(msg)) if msg.data.u == 123_456_789)
                        );
                    }
                }

                active
            };

            socket = tokio::time::timeout(Duration::from_secs(10), replace)
                .await
                .unwrap();
            release.send(()).unwrap();
            let control = subscription_request("subscribe", "tickers.ETHUSDT");
            sender
                .send(HandlerCommand::Subscribe {
                    topics: vec![control.to_string()],
                })
                .unwrap();

            [book, trade, control]
        } else {
            requests
        };

        let receive = async {
            if !reconnect {
                assert_eq!(
                    socket.next().await.unwrap().unwrap(),
                    Message::Pong(vec![1].into())
                );
            }

            for request in expected {
                let frame = socket.next().await.unwrap().unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap(),
                    request
                );
            }
        };

        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(5), receive) => result.unwrap(),
            event = handler.next() => panic!("Unexpected message: {event:?}"),
        }
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    #[tokio::test]
    async fn test_public_replay_ignores_duplicate_and_future_epochs() {
        let (mut handler, _sender, _requests) = connect_book_handler().await;
        handler.public_epoch = Some(0);
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;

        for epoch in [0, 1] {
            raw_tx
                .send((epoch, Message::text(nautilus_network::RECONNECTED)))
                .unwrap();
        }

        let barrier = serde_json::json!({"success": false, "ret_msg": "epoch checkpoint"});
        raw_tx
            .send((0, Message::text(barrier.to_string())))
            .unwrap();
        let message = tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap();
        assert!(
            matches!(message, Some(BybitWsMessage::Error(e)) if e.message == "epoch checkpoint")
        );
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    #[tokio::test]
    async fn test_public_replay_keeps_unrelated_payloads_across_handoffs() {
        let (mut handler, sender, mut requests) = connect_book_handler().await;
        handler.public_epoch = Some(0);
        let book = "orderbook.1.BTCUSDT";
        let trade = "publicTrade.BTCUSDT";
        let ticker = "tickers.BTCUSDT";
        let bar = "kline.1.BTCUSDT";

        let topics =
            [trade, book, ticker].map(|topic| subscription_request("subscribe", topic).to_string());
        sender
            .send(HandlerCommand::Subscribe {
                topics: topics.into(),
            })
            .unwrap();

        handler.capture_public_commands();

        let topics =
            [book, bar].map(|topic| subscription_request("unsubscribe", topic).to_string());
        sender
            .send(HandlerCommand::Unsubscribe {
                topics: topics.into(),
            })
            .unwrap();

        handler.capture_public_commands();

        let topics = vec![subscription_request("subscribe", bar).to_string()];
        sender.send(HandlerCommand::Subscribe { topics }).unwrap();

        let receive = async {
            for (op, topic) in [
                ("subscribe", book),
                ("unsubscribe", book),
                ("subscribe", bar),
            ] {
                assert_eq!(
                    next_request(&mut requests).await,
                    subscription_request(op, topic)
                );
            }
        };

        tokio::select! {
            () = receive => {}
            event = handler.next() => panic!("Unexpected message: {event:?}"),
        }
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    fn subscribe_book_command(
        topic: &str,
        gate: SnapshotGate,
    ) -> (
        HandlerCommand,
        tokio::sync::oneshot::Receiver<BybitWsResult<()>>,
    ) {
        let payload = subscription_request("subscribe", topic).to_string();
        let (completion, receiver) = tokio::sync::oneshot::channel();

        let command = HandlerCommand::SubscribeBook {
            payload,
            gate,
            completion,
        };

        (command, receiver)
    }

    #[tokio::test]
    async fn test_subscribe_book_opens_gate_after_write() {
        let (mut handler, cmd_tx, mut requests) = connect_book_handler().await;
        let topic = "orderbook.50.BTCUSDT";
        let gate = SnapshotGate::default();
        gate.lock().close();
        let (command, receiver) = subscribe_book_command(topic, gate.clone());

        cmd_tx.send(command).unwrap();
        let result = complete_book_command(&mut handler, receiver).await;
        let request = next_request(&mut requests).await;

        assert!(matches!(result, Ok(Ok(()))));
        assert!(!gate.lock().is_closed());
        assert_eq!(request, subscription_request("subscribe", topic));
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    #[tokio::test]
    async fn option_subscription_ack_from_another_epoch_cannot_consume_current_write() {
        let (mut handler, cmd_tx, mut requests) = connect_book_handler().await;
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        let state = handler.subscriptions.clone();
        let options = Arc::new(Mutex::new(OptionSubscriptions::default()));
        let session = OptionSubscriptionSession::new(Arc::clone(&options), state.clone());
        let epoch = handler.inner.as_ref().unwrap().connection_epoch();
        handler.option_session = Some(session);
        let topic = "tickers.BTC-26MAR27-45000-C-USDT";
        state.mark_subscribe(topic);
        options
            .lock()
            .enqueue(topic, OptionSubscription::Subscribe(None));
        cmd_tx
            .send(HandlerCommand::SendOptionSubscriptions {
                topics: vec![topic.to_string()],
            })
            .unwrap();

        let ack = serde_json::json!({
            "type": "COMMAND_RESP", "success": true,
            "data": {"successTopics": [topic], "failTopics": []},
        });
        let barrier = serde_json::json!({"success": false, "ret_msg": "epoch checkpoint"});

        let stale_reply = async {
            let request = next_request(&mut requests).await;
            assert_eq!(request["op"], "subscribe");
            assert_eq!(request["args"], serde_json::json!([topic]));
            raw_tx
                .send((epoch + 1, Message::text(ack.to_string())))
                .unwrap();
            raw_tx
                .send((epoch, Message::text(nautilus_network::RECONNECTED)))
                .unwrap();
            raw_tx
                .send((epoch, Message::text(barrier.to_string())))
                .unwrap();
        };

        let (message, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), handler.next()),
            stale_reply,
        );
        let message = message.unwrap();
        assert!(
            matches!(message, Some(BybitWsMessage::Error(e)) if e.message == "epoch checkpoint")
        );
        assert_eq!(state.len(), 0);
        assert_eq!(state.pending_subscribe_topics(), [topic]);

        raw_tx
            .send((epoch, Message::text(ack.to_string())))
            .unwrap();
        raw_tx
            .send((epoch, Message::text(barrier.to_string())))
            .unwrap();
        let message = tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap();
        assert!(
            matches!(message, Some(BybitWsMessage::Error(e)) if e.message == "epoch checkpoint")
        );
        assert_eq!(state.len(), 1);
        assert!(state.pending_subscribe_topics().is_empty());
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    #[tokio::test]
    async fn option_subscription_ack_before_client_publication_cannot_use_legacy_fallback() {
        let mut handler = create_test_handler();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.raw_rx = raw_rx;
        let state = handler.subscriptions.clone();
        let options = Arc::new(Mutex::new(OptionSubscriptions::default()));
        let topic = "tickers.BTC-26MAR27-45000-C-USDT";
        state.mark_subscribe(topic);
        handler.option_session = Some(OptionSubscriptionSession::new(options, state.clone()));

        let ack = serde_json::json!({"success": true, "op": "subscribe"});
        raw_tx.send((0, Message::text(ack.to_string()))).unwrap();
        let marker = serde_json::json!({"success": false, "ret_msg": "publication checkpoint"});
        raw_tx.send((0, Message::text(marker.to_string()))).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap();

        assert!(
            matches!(event, Some(BybitWsMessage::Error(e)) if e.message == "publication checkpoint")
        );
        assert_eq!(state.len(), 0);
        assert_eq!(state.pending_subscribe_topics(), [topic]);
    }

    #[tokio::test]
    async fn option_subscription_ack_timeout_requests_reconnect() {
        let (mut handler, cmd_tx, mut requests) = connect_book_handler().await;
        let ws_client = handler.inner.as_ref().unwrap();
        let connection_mode = ws_client.connection_mode_atomic();
        let state = handler.subscriptions.clone();
        let options = Arc::new(Mutex::new(OptionSubscriptions::default()));
        let topic = "tickers.BTC-26MAR27-45000-C-USDT";
        state.mark_subscribe(topic);
        options
            .lock()
            .enqueue(topic, OptionSubscription::Subscribe(None));
        handler.option_session = Some(OptionSubscriptionSession::new(options, state.clone()));
        cmd_tx
            .send(HandlerCommand::SendOptionSubscriptions {
                topics: vec![topic.to_string()],
            })
            .unwrap();

        let mut next = Box::pin(handler.next());
        tokio::select! {
            request = next_request(&mut requests) => assert_eq!(request["args"], serde_json::json!([topic])),
            event = &mut next => panic!("Unexpected handler output: {event:?}"),
        }
        assert_eq!(
            ConnectionMode::from_atomic(&connection_mode),
            ConnectionMode::Active
        );

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(futures_util::poll!(&mut next).is_pending());
        let mode = ConnectionMode::from_atomic(&connection_mode);
        tokio::time::resume();
        drop(next);

        assert_eq!(mode, ConnectionMode::Reconnect);
        assert_eq!(state.pending_subscribe_topics(), [topic]);
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    #[tokio::test]
    async fn test_resubscribe_book_replaces_subscription_and_opens_gate() {
        let (mut handler, cmd_tx, mut requests) = connect_book_handler().await;
        let topic = "orderbook.50.BTCUSDT";
        handler.subscriptions.mark_subscribe(topic);
        handler.subscriptions.confirm_subscribe(topic);
        let gate = SnapshotGate::default();
        gate.lock().close();
        let (completion, receiver) = tokio::sync::oneshot::channel();

        cmd_tx
            .send(HandlerCommand::ResubscribeBook {
                topic: topic.to_string(),
                cancel: CancellationToken::new(),
                gate: gate.clone(),
                completion,
            })
            .unwrap();

        let result = complete_book_command(&mut handler, receiver).await;
        let pending = handler.subscriptions.pending_subscribe_topics();
        let unsubscribe = next_request(&mut requests).await;
        let subscribe = next_request(&mut requests).await;

        assert!(matches!(result, Ok(Ok(()))));
        assert!(!gate.lock().is_closed());
        assert_eq!(pending, [topic]);
        assert_eq!(unsubscribe, subscription_request("unsubscribe", topic));
        assert_eq!(subscribe, subscription_request("subscribe", topic));
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    #[tokio::test]
    async fn test_subscribe_book_write_failure_keeps_gate_closed() {
        let (mut handler, cmd_tx, _requests) = connect_book_handler().await;
        handler.inner.as_ref().unwrap().disconnect().await;
        let gate = SnapshotGate::default();
        gate.lock().close();
        let (command, receiver) = subscribe_book_command("orderbook.50.BTCUSDT", gate.clone());

        cmd_tx.send(command).unwrap();
        let result = complete_book_command(&mut handler, receiver).await;

        assert!(matches!(result, Ok(Err(BybitWsError::Transport(_)))));
        assert!(gate.lock().is_closed());
    }

    // A later subscribe arrives first; any replacement write would complete before its completion
    #[tokio::test]
    async fn test_resubscribe_book_cancelled_before_write_sends_nothing() {
        let (mut handler, cmd_tx, mut requests) = connect_book_handler().await;
        let topic = "orderbook.50.BTCUSDT";
        handler.subscriptions.mark_subscribe(topic);
        handler.subscriptions.confirm_subscribe(topic);
        let gate = SnapshotGate::default();
        gate.lock().close();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (completion, receiver) = tokio::sync::oneshot::channel();
        let sentinel = "orderbook.50.ETHUSDT";
        let (sentinel_command, sentinel_receiver) =
            subscribe_book_command(sentinel, SnapshotGate::default());

        cmd_tx
            .send(HandlerCommand::ResubscribeBook {
                topic: topic.to_string(),
                cancel,
                gate: gate.clone(),
                completion,
            })
            .unwrap();

        let result = complete_book_command(&mut handler, receiver).await;
        cmd_tx.send(sentinel_command).unwrap();
        let sentinel_result = complete_book_command(&mut handler, sentinel_receiver).await;
        let pending = handler.subscriptions.pending_subscribe_topics();
        let request = next_request(&mut requests).await;

        assert!(result.is_err());
        assert!(matches!(sentinel_result, Ok(Ok(()))));
        assert!(gate.lock().is_closed());
        assert!(pending.is_empty());
        assert_eq!(request, subscription_request("subscribe", sentinel));
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[case(
        r#"{"op":"auth","args":["SECRETKEY12345678","signature-secret"]}"#,
        true
    )]
    #[case(
        r#"{"note":"\"op\":\"subscribe\"","op":"auth","args":["SECRETKEY12345678"]}"#,
        true
    )]
    #[case(r#"{"op":"subscribe","op":"AUTH","args":["SECRETKEY12345678"]}"#, true)]
    #[case(r#"{"args":["SECRETKEY12345678"],"op":"au"#, true)]
    #[case(r#"{"topic":"publicTrade.BTCUSDT","data":{"p":"1"}}"#, false)]
    fn frame_auth_classification_uses_last_top_level_op(#[case] text: &str, #[case] auth: bool) {
        assert_eq!(frame_carries_auth(text), auth, "{text}");
    }

    #[rstest]
    fn malformed_auth_frame_log_omits_payload() {
        let text = r#"{"args":["SECRETKEY12345678","signature-secret"],"op":"au"#;
        let error = serde_json::from_str::<serde_json::Value>(text).unwrap_err();
        let message = malformed_frame_message(&error, text);

        assert!(message.contains("authentication message"), "{message}");
        assert!(!message.contains("SECRETKEY12345678"), "{message}");
        assert!(!message.contains("signature-secret"), "{message}");
    }

    #[rstest]
    fn malformed_non_auth_frame_uses_bounded_excerpt_without_string_contents() {
        let text = format!(
            "{{\"topic\":\"publicTrade.BTCUSDT\",\"note\":\"{}\"}}",
            "x".repeat(200)
        );
        let error =
            serde_json::from_str::<serde_json::Value>(&format!("{text} trailing")).unwrap_err();
        let message = malformed_frame_message(&error, &text);

        assert!(message.contains('{'), "{message}");
        assert!(!message.contains(&"x".repeat(12)), "{message}");
        assert!(message.chars().count() < 220, "{message}");
    }

    #[rstest]
    fn test_authenticate_command_debug_redacts_payload() {
        let payload = "authentication-secret";
        let command = HandlerCommand::Authenticate {
            payload: SecretString::from(payload.to_string()),
        };

        let debug = format!("{command:?}");

        assert!(debug.contains(REDACTED));
        assert!(!debug.contains(payload));
    }

    fn load_value(fixture: &str) -> serde_json::Value {
        let json = load_test_json(fixture);
        serde_json::from_str(&json).unwrap()
    }

    #[rstest]
    fn test_handler_initializes() {
        let _handler = create_test_handler();
    }

    #[tokio::test]
    async fn order_without_writer_produces_correlated_terminal_response() {
        let handler = create_test_handler();
        handler.auth_tracker.succeed();
        let command = BybitWsOrderCommand {
            req_id: "not-sent-request".to_string(),
            op: BybitWsOrderRequestOp::Create,
            category: BybitProductType::Linear,
            weight: 1,
            referer: None,
            args: vec![serde_json::json!({"category": "linear"})],
            option_price_instrument: None,
        };

        let failure = handler.send_order(&command).await.unwrap_err();
        let OrderSendFailure::NotSent(error) = failure else {
            panic!("Expected definitive not-sent failure, was {failure:?}");
        };

        let BybitWsMessage::OrderNotSent { request_id, reason } =
            order_not_sent_message(&command, &error)
        else {
            panic!("Expected order response");
        };

        assert_eq!(request_id, "not-sent-request");
        assert_eq!(reason, "Client error: No active WebSocket client");
    }

    #[rstest]
    #[case::create(BybitWsOrderRequestOp::Create, false)]
    #[case::create_batch(BybitWsOrderRequestOp::CreateBatch, true)]
    #[case::amend(BybitWsOrderRequestOp::Amend, false)]
    #[case::amend_batch(BybitWsOrderRequestOp::AmendBatch, true)]
    #[tokio::test]
    async fn queued_option_price_is_checked_after_waiting_for_quota(
        #[case] op: BybitWsOrderRequestOp,
        #[case] batch: bool,
    ) {
        let (mut handler, cmd_tx, mut requests) = connect_book_handler().await;
        let product = BybitProductType::Option;
        let (endpoint, _) = order_operation(op);
        handler.auth_tracker.succeed();
        handler.rate_limiter = BybitRateLimiter::for_websocket(
            "wss://bybit-option-band-test.invalid",
            Some(endpoint),
            None,
        );
        let instrument = eth_option_instrument(1.into());
        let instrument_id = instrument.id();
        let symbol = instrument.raw_symbol();
        let cache = Arc::clone(&handler.order_instruments);
        cache.insert(instrument_id.symbol.inner(), instrument);
        validate_option_price_in_cache(
            &cache.load(),
            instrument_id,
            parse_price("4.79", "price").unwrap(),
        )
        .unwrap();
        let req_id = "checked-option-request";
        let order = serde_json::json!({"symbol": symbol.as_str(), "price": "4.79"});

        let args = if batch {
            serde_json::json!({"category": "option", "request": [order]})
        } else {
            order
        };

        tokio::time::pause();
        handler
            .rate_limiter
            .observe_account(endpoint, Some(product), 1, 0, None);
        cmd_tx
            .send(HandlerCommand::SendOrder {
                command: BybitWsOrderCommand {
                    req_id: req_id.to_string(),
                    op,
                    category: product,
                    weight: 1,
                    referer: None,
                    args: vec![args.clone()],
                    option_price_instrument: Some(instrument_id),
                },
            })
            .unwrap();

        let mut next = Box::pin(handler.next());
        assert!(futures_util::poll!(&mut next).is_pending());
        let mut changed = eth_option_definition();
        let steps = changed.price_filter.tick_size_step.as_mut().unwrap();
        steps[0].max = "4".to_string();
        steps[1].min = "4".to_string();
        let changed = parse_option_instrument(&changed, 2.into(), 2.into()).unwrap();
        cache.insert(instrument_id.symbol.inner(), changed);
        tokio::time::advance(Duration::from_secs(2)).await;

        let Some(BybitWsMessage::OrderNotSent { request_id, reason }) =
            tokio::time::timeout(Duration::from_secs(5), next)
                .await
                .unwrap()
        else {
            panic!("expected the queued option command to fail before transmission");
        };

        assert_eq!(request_id, req_id);
        assert_eq!(
            reason,
            "Client error: Bybit option price 4.79 must be a multiple of tick size 0.1"
        );
        assert!(!handler.pending_rates.contains_key(req_id));

        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
        let raw_id = "raw-option-request";
        cmd_tx
            .send(HandlerCommand::SendOrder {
                command: BybitWsOrderCommand {
                    req_id: raw_id.to_string(),
                    op,
                    category: product,
                    weight: 1,
                    referer: None,
                    args: vec![args],
                    option_price_instrument: None,
                },
            })
            .unwrap();

        let mut next = Box::pin(handler.next());
        assert!(futures_util::poll!(&mut next).is_pending());
        assert_eq!(next_request(&mut requests).await["reqId"], raw_id);
        drop(next);
        handler.inner.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[case::during_write(false)]
    #[case::waiting_for_quota(true)]
    #[tokio::test]
    async fn handler_exit_reports_only_unwritten_batch_requests(
        #[case] consume_write: bool,
        #[values(false, true)] shutdown: bool,
    ) {
        let (mut handler, cmd_tx, mut requests) = connect_book_handler().await;
        let (out_tx, mut messages) = tokio::sync::mpsc::unbounded_channel();
        handler.out_tx = out_tx;
        handler.auth_tracker.succeed();
        handler.rate_limiter = BybitRateLimiter::for_websocket(
            "wss://bybit-interrupted-batch.invalid",
            Some(&format!("batch-{consume_write}-{shutdown}")),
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

        cmd_tx
            .send(HandlerCommand::SendOrders {
                commands: vec![
                    batch("written"),
                    batch("waiting-for-quota"),
                    batch("queued"),
                ],
            })
            .unwrap();

        let limiter = handler.rate_limiter.clone();
        let cancel = handler.cancellation_token.clone();
        let mut next = Box::pin(handler.next());
        assert!(futures_util::poll!(&mut next).is_pending());
        assert_eq!(next_request(&mut requests).await["reqId"], "written");

        if consume_write {
            limiter.observe_account(
                "/v5/order/create-batch",
                Some(BybitProductType::Linear),
                10,
                0,
                Some(jiff::Timestamp::now().as_millisecond() + 60_000),
            );
            assert!(futures_util::poll!(&mut next).is_pending());
        }

        cmd_tx
            .send(HandlerCommand::SendOrder {
                command: batch("in-channel"),
            })
            .unwrap();

        if shutdown {
            cancel.cancel();
            assert!(
                tokio::time::timeout(Duration::from_secs(5), &mut next)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        drop(next);
        drop(handler);

        let mut rejected = Vec::new();

        while let Some(message) = messages.recv().await {
            let BybitWsMessage::OrderNotSent { request_id, reason } = message else {
                panic!("Unexpected message {message:?}");
            };

            assert_eq!(
                reason,
                "Client error: WebSocket handler stopped before write"
            );
            rejected.push(request_id);
        }

        assert_eq!(rejected, ["waiting-for-quota", "queued", "in-channel"]);
    }

    #[tokio::test]
    async fn shutdown_before_first_write_poll_reports_not_sent() {
        let handler = create_test_handler();
        let req_id = "unwritten";

        let write = handler.write_order(
            req_id,
            PendingRate {
                endpoint: "/v5/order/create",
                category: BybitProductType::Linear,
            },
            async { panic!("Polled transport after shutdown") },
        );

        handler.cancellation_token.cancel();

        let Err(OrderSendFailure::NotSent(error)) = write.await else {
            panic!("Expected a definitive unwritten result");
        };

        assert_eq!(
            error.to_string(),
            "Client error: WebSocket handler stopped before write"
        );
        assert!(!handler.pending_rates.contains_key(req_id));
    }

    #[rstest]
    fn connection_change_invalidates_authentication_before_requeue() {
        let handler = create_test_handler();
        handler.auth_tracker.succeed();
        handler.pending_rates.insert(
            "reconnect-request".to_string(),
            PendingRate {
                endpoint: "/v5/order/create",
                category: BybitProductType::Linear,
            },
        );

        let result = handler
            .classify_order_send_error("reconnect-request", SendError::ConnectionChanged)
            .unwrap();

        assert!(!result);
        assert!(!handler.auth_tracker.is_authenticated());
        assert!(!handler.pending_rates.contains_key("reconnect-request"));
    }

    #[rstest]
    fn pre_active_timeout_is_terminal_not_sent() {
        let handler = create_test_handler();
        handler.auth_tracker.succeed();
        handler.pending_rates.insert(
            "timeout-request".to_string(),
            PendingRate {
                endpoint: "/v5/order/create",
                category: BybitProductType::Linear,
            },
        );

        let failure = handler
            .classify_order_send_error("timeout-request", SendError::Timeout)
            .unwrap_err();

        assert!(matches!(failure, OrderSendFailure::NotSent(_)));
        assert!(!handler.auth_tracker.is_authenticated());
        assert!(!handler.pending_rates.contains_key("timeout-request"));
    }

    #[rstest]
    fn buffer_full_is_not_sent_and_preserves_authentication() {
        let handler = create_test_handler();
        handler.auth_tracker.succeed();
        handler.pending_rates.insert(
            "full-request".to_string(),
            PendingRate {
                endpoint: "/v5/order/create",
                category: BybitProductType::Linear,
            },
        );

        let failure = handler
            .classify_order_send_error("full-request", SendError::BufferFull)
            .unwrap_err();

        assert!(matches!(failure, OrderSendFailure::NotSent(_)));
        assert!(handler.auth_tracker.is_authenticated());
        assert!(!handler.pending_rates.contains_key("full-request"));
    }

    #[rstest]
    #[case::private_stream(
        load_test_json("ws_auth_success.json"),
        Some("cejreaspqfm9se7usbrg-2xh"),
        None,
        Some(""),
        Some(true)
    )]
    #[case::trade_stream(
        r#"{"retCode":0,"retMsg":"OK","op":"auth","connId":"cnt5leec0hvan15eukcg-2t"}"#.to_string(),
        Some("cnt5leec0hvan15eukcg-2t"),
        Some(0),
        Some("OK"),
        None
    )]
    fn test_parse_frame_auth_success(
        #[case] frame: String,
        #[case] conn_id: Option<&str>,
        #[case] ret_code: Option<i64>,
        #[case] ret_msg: Option<&str>,
        #[case] success: Option<bool>,
    ) {
        let frame = parse_bybit_ws_frame(serde_json::from_str(&frame).unwrap());

        match frame {
            BybitWsFrame::Auth(auth) => {
                assert_eq!(auth.op, BybitWsOperation::Auth);
                assert_eq!(auth.conn_id.as_deref(), conn_id);
                assert_eq!(auth.ret_code, ret_code);
                assert_eq!(auth.ret_msg.as_deref(), ret_msg);
                assert_eq!(auth.success, success);
            }
            other => panic!("Expected Auth, was {other:?}"),
        }
    }

    #[rstest]
    #[case::private_stream(
        load_test_json("ws_auth_failure.json"),
        Some("cejreaspqfm9se7usbrg-3ab"),
        None,
        Some("API key is invalid."),
        Some(false)
    )]
    #[case::trade_stream(
        r#"{"retCode":10004,"retMsg":"invalid sign","op":"auth","connId":"cnt5leec0hvan15eukcg-3c"}"#.to_string(),
        Some("cnt5leec0hvan15eukcg-3c"),
        Some(10004),
        Some("invalid sign"),
        None
    )]
    fn test_parse_frame_auth_failure(
        #[case] frame: String,
        #[case] conn_id: Option<&str>,
        #[case] ret_code: Option<i64>,
        #[case] ret_msg: Option<&str>,
        #[case] success: Option<bool>,
    ) {
        let frame = parse_bybit_ws_frame(serde_json::from_str(&frame).unwrap());

        match frame {
            BybitWsFrame::ErrorResponse(resp) => {
                assert_eq!(resp.op, Some(BybitWsOperation::Auth));
                assert_eq!(resp.topic, None);
                assert_eq!(resp.conn_id.as_deref(), conn_id);
                assert_eq!(resp.req_id, None);
                assert_eq!(resp.ret_code, ret_code);
                assert_eq!(resp.ret_msg.as_deref(), ret_msg);
                assert_eq!(resp.success, success);
            }
            other => panic!("Expected ErrorResponse, was {other:?}"),
        }
    }

    #[rstest]
    fn test_parse_frame_subscription_ack() {
        let value = load_value("ws_subscription_ack.json");
        let frame = parse_bybit_ws_frame(value);
        match frame {
            BybitWsFrame::Subscription(sub) => {
                assert!(sub.success);
                assert_eq!(sub.op, BybitWsOperation::Subscribe);
                assert_eq!(sub.req_id.as_deref(), Some("sub-orderbook-1"));
            }
            other => panic!("Expected Subscription, was {other:?}"),
        }
    }

    #[rstest]
    fn test_parse_frame_subscription_failure() {
        let value = load_value("ws_subscription_failure.json");
        let frame = parse_bybit_ws_frame(value);
        match frame {
            BybitWsFrame::ErrorResponse(resp) => {
                assert_eq!(
                    resp.ret_msg.as_deref(),
                    Some("Invalid topic: invalid.topic.BTCUSDT")
                );
            }
            other => panic!("Expected ErrorResponse, was {other:?}"),
        }
    }

    #[rstest]
    fn test_parse_frame_order_response() {
        let value = load_value("ws_order_response.json");
        let frame = parse_bybit_ws_frame(value);
        match frame {
            BybitWsFrame::OrderResponse(resp) => {
                assert_eq!(resp.op, "order.create");
                assert_eq!(resp.ret_code, 0);
                assert_eq!(resp.ret_msg, "OK");
            }
            other => panic!("Expected OrderResponse, was {other:?}"),
        }
    }

    #[rstest]
    fn test_parse_frame_orderbook() {
        let value = load_value("ws_orderbook_snapshot.json");
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::Orderbook(_)),
            "Expected Orderbook, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_frame_trade() {
        let value = load_value("ws_public_trade.json");
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::Trade(_)),
            "Expected Trade, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_frame_kline() {
        let value = load_value("ws_kline.json");
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::Kline(_)),
            "Expected Kline, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_frame_ticker_linear() {
        let value = load_value("ws_ticker_linear.json");
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::TickerLinear(_)),
            "Expected TickerLinear, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_frame_ticker_option() {
        let value = load_value("ws_ticker_option.json");
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::TickerOption(_)),
            "Expected TickerOption, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_frame_account_order() {
        let value = load_value("ws_account_order.json");
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::AccountOrder(_)),
            "Expected AccountOrder, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_frame_account_order_option_without_tp_sl_limit_prices() {
        let frame = parse_bybit_ws_frame(load_value("ws_account_order_option.json"));

        let BybitWsFrame::AccountOrder(message) = frame else {
            panic!("Expected AccountOrder, was {frame:?}");
        };

        let [order] = message.data.as_slice() else {
            panic!("Expected one order, found {}", message.data.len());
        };

        assert_eq!(order.category, BybitProductType::Option);
        assert_eq!(order.order_id, Ustr::from("option-order-1"));
        assert_eq!(order.order_link_id, Ustr::from("client-1"));
        assert_eq!(order.order_status, BybitOrderStatus::Canceled);
        assert_eq!(order.cancel_type, BybitCancelType::CancelByUser);
        assert_eq!(order.cum_exec_qty, "0");
        assert_eq!(order.tp_limit_price, "");
        assert_eq!(order.sl_limit_price, "");
    }

    #[rstest]
    fn test_parse_frame_account_execution() {
        let value = load_value("ws_account_execution.json");
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::AccountExecution(_)),
            "Expected AccountExecution, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_frame_account_wallet() {
        let value = load_value("ws_account_wallet.json");
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::AccountWallet(_)),
            "Expected AccountWallet, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_frame_account_position() {
        let value = load_value("ws_account_position.json");
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::AccountPosition(_)),
            "Expected AccountPosition, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_frame_unknown_message() {
        let value: serde_json::Value = serde_json::json!({"foo": "bar"});
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::Unknown(_)),
            "Expected Unknown, was {frame:?}"
        );
    }

    #[rstest]
    fn test_parse_raw_reconnected_signal() {
        let msg = Message::Text(nautilus_network::RECONNECTED.to_string().into());
        let result = BybitWsFeedHandler::parse_raw_frame(msg, false);
        assert!(
            matches!(result, Some((BybitWsFrame::Reconnected, None))),
            "Expected Some(Reconnected), was {result:?}"
        );
    }

    #[rstest]
    fn test_parse_raw_pong_text() {
        let msg = Message::Text("pong".into());
        let result = BybitWsFeedHandler::parse_raw_frame(msg, false);
        assert!(result.is_none(), "Expected None for pong, was {result:?}");
    }

    #[rstest]
    fn test_parse_raw_json_pong_message() {
        let msg = Message::Text(
            r#"{"args":["1777226678908"],"conn_id":"yzr7jz02gws1vh60mk5m-hxqdp","op":"pong"}"#
                .into(),
        );
        let result = BybitWsFeedHandler::parse_raw_frame(msg, false);
        assert!(
            result.is_none(),
            "Expected None for JSON pong, was {result:?}"
        );
    }

    #[rstest]
    fn test_parse_raw_valid_json() {
        let json = load_test_json("ws_public_trade.json");
        let msg = Message::Text(json.into());
        let result = BybitWsFeedHandler::parse_raw_frame(msg, false);
        assert!(
            matches!(result, Some((BybitWsFrame::Trade(_), None))),
            "Expected Some(Trade), was {result:?}"
        );
    }

    #[rstest]
    fn test_parse_raw_invalid_json() {
        let msg = Message::Text("not valid json".into());
        let result = BybitWsFeedHandler::parse_raw_frame(msg, false);
        assert!(
            result.is_none(),
            "Expected None for invalid JSON, was {result:?}"
        );
    }

    #[rstest]
    fn test_parse_raw_binary_message() {
        let msg = Message::Binary(vec![0x01, 0x02].into());
        let result = BybitWsFeedHandler::parse_raw_frame(msg, false);
        assert!(result.is_none(), "Expected None for binary, was {result:?}");
    }

    #[rstest]
    fn test_subscription_ack_with_req_id_confirms_only_that_topic() {
        let handler = create_test_handler();
        handler.subscriptions.mark_subscribe("orderbook.50.BTCUSDT");
        handler.subscriptions.mark_subscribe("publicTrade.BTCUSDT");

        let ack = BybitWsSubscriptionMsg {
            success: true,
            op: BybitWsOperation::Subscribe,
            conn_id: None,
            req_id: Some("orderbook.50.BTCUSDT".to_string()),
            ret_msg: None,
        };

        handler.handle_subscription_ack(&ack);

        // Only orderbook should be confirmed, trade stays pending
        assert!(
            handler
                .subscriptions
                .pending_subscribe_topics()
                .iter()
                .any(|i| i == "publicTrade.BTCUSDT")
        );
        assert!(
            !handler
                .subscriptions
                .pending_subscribe_topics()
                .iter()
                .any(|i| i == "orderbook.50.BTCUSDT")
        );
    }

    #[rstest]
    fn test_subscription_failure_with_req_id_marks_only_that_topic() {
        let handler = create_test_handler();
        handler.subscriptions.mark_subscribe("orderbook.50.BTCUSDT");
        handler.subscriptions.mark_subscribe("publicTrade.BTCUSDT");

        let ack = BybitWsSubscriptionMsg {
            success: false,
            op: BybitWsOperation::Subscribe,
            conn_id: None,
            req_id: Some("orderbook.50.BTCUSDT".to_string()),
            ret_msg: Some("Invalid topic".to_string()),
        };

        handler.handle_subscription_ack(&ack);

        // Orderbook should be marked as failed (back to pending for retry)
        // Trade should remain pending (unaffected)
        let pending = handler.subscriptions.pending_subscribe_topics();
        assert!(pending.iter().any(|i| i == "orderbook.50.BTCUSDT"));
        assert!(pending.iter().any(|i| i == "publicTrade.BTCUSDT"));
    }

    #[rstest]
    fn test_error_response_with_subscribe_op_triggers_mark_failure() {
        let handler = create_test_handler();
        handler
            .subscriptions
            .mark_subscribe("invalid.topic.BTCUSDT");

        let resp = BybitWsResponse {
            op: Some(BybitWsOperation::Subscribe),
            topic: None,
            success: Some(false),
            conn_id: None,
            req_id: Some("invalid.topic.BTCUSDT".to_string()),
            ret_code: Some(10001),
            ret_msg: Some("Invalid topic".to_string()),
        };

        handler.handle_subscription_error(&resp);

        // Topic should still be in pending (mark_failure moves confirmed -> pending)
        let pending = handler.subscriptions.pending_subscribe_topics();
        assert!(pending.iter().any(|i| i == "invalid.topic.BTCUSDT"));
    }

    #[rstest]
    fn test_already_subscribed_error_confirms_topic() {
        let handler = create_test_handler();
        handler.subscriptions.mark_subscribe("tickers.ETHUSDT");

        let resp = BybitWsResponse {
            op: Some(BybitWsOperation::Subscribe),
            topic: None,
            success: Some(false),
            conn_id: None,
            req_id: Some("tickers.ETHUSDT".to_string()),
            ret_code: Some(10001),
            ret_msg: Some("error:already subscribed,topic:tickers.ETHUSDT".to_string()),
        };

        handler.handle_subscription_error(&resp);

        let pending = handler.subscriptions.pending_subscribe_topics();
        assert!(!pending.iter().any(|i| i == "tickers.ETHUSDT"));
        let symbols = handler.subscriptions.confirmed();
        let entry = symbols
            .get(&Ustr::from("tickers"))
            .expect("channel present");
        assert!(entry.contains(&Ustr::from("ETHUSDT")));
    }

    #[rstest]
    fn test_subscription_ack_without_req_id_confirms_all_pending() {
        let handler = create_test_handler();
        handler.subscriptions.mark_subscribe("orderbook.50.BTCUSDT");
        handler.subscriptions.mark_subscribe("publicTrade.BTCUSDT");

        let ack = BybitWsSubscriptionMsg {
            success: true,
            op: BybitWsOperation::Subscribe,
            conn_id: None,
            req_id: None,
            ret_msg: None,
        };

        handler.handle_subscription_ack(&ack);

        // Both should be confirmed when no req_id
        assert!(handler.subscriptions.pending_subscribe_topics().is_empty());
    }
}
