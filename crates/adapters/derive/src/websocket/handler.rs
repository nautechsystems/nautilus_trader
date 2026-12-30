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

//! Inner I/O feed handler for the Derive WebSocket transport.
//!
//! The handler owns the [`WebSocketClient`] exclusively and runs in a dedicated
//! Tokio task. The outer [`super::client::DeriveWebSocketClient`] talks to it
//! via a command channel and consumes a stream of [`DeriveWsMessage`] events.
//!
//! Each outbound JSON-RPC request is registered in a `pending` map keyed by the
//! correlator `id`. When the venue echoes the id on a response frame, the
//! matching oneshot is fulfilled with `result` or the JSON-RPC error.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use nautilus_common::live::dst::{task, time};
use nautilus_core::string::secret::{SecretString, zeroize_json_value};
use nautilus_live::task::{SharedTaskSlot, TaskJoinOutcome};
use nautilus_network::{
    RECONNECTED,
    error::SendError,
    websocket::{AuthTracker, WebSocketClient},
};
use parking_lot::Mutex;
use serde_json::{Value, value::RawValue};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use super::{
    client::{SUBSCRIPTION_ACCEPTED_STATUSES, UNAUTHENTICATED_CONNECTION_EPOCH},
    error::{DeriveWsError, RequestFailure, RequestResult, Result},
    messages::{
        DeriveWsChannel, ParsedFrame, WsSubscribeParams, WsSubscribeResult, WsSubscriptionPayload,
        methods,
    },
};
use crate::{
    book::sync::{BookSyncTracker, BookWrite},
    http::models::{JsonRpcError, JsonRpcRequest},
};

type Response = Result<Box<RawValue>>;

/// Outbound commands the outer client sends to the inner handler.
#[derive(Debug)]
pub(super) enum HandlerCommand {
    /// Hand the active [`WebSocketClient`] to the handler.
    SetClient(WebSocketClient),
    /// Send a JSON-RPC request and resolve the oneshot when the venue replies.
    /// `params` is pre-serialized JSON so the handler stays agnostic to the
    /// per-method param types (login, subscribe, signed `private/*` bodies).
    Request {
        method: &'static str,
        params: SecretString,
        connection_epoch: Option<u64>,
        cancellation: Option<CancellationToken>,
        registration: RequestRegistration,
        response_tx: tokio::sync::oneshot::Sender<Response>,
    },
    RetireRequest(u64),
    /// Gracefully tear down the WebSocket connection.
    Disconnect,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RequestState {
    #[default]
    Queued,
    Pending(u64),
    Sending(u64),
    Retired,
}

#[derive(Clone, Debug, Default)]
pub(super) struct RequestRegistration(Arc<Mutex<RequestState>>);

impl RequestRegistration {
    fn register(&self, id: u64) -> bool {
        let mut state = self.0.lock();
        if *state != RequestState::Queued {
            return false;
        }

        *state = RequestState::Pending(id);
        true
    }

    fn claim_send(&self) -> bool {
        let mut state = self.0.lock();
        let RequestState::Pending(id) = *state else {
            return false;
        };

        *state = RequestState::Sending(id);
        true
    }

    // A send claim is final, so retirement proves non-delivery only when it wins
    fn retire(&self) -> RequestState {
        let mut state = self.0.lock();
        let prior = *state;

        if !matches!(prior, RequestState::Sending(_)) {
            *state = RequestState::Retired;
        }

        prior
    }
}

pub(super) struct PendingResponse<'a> {
    cmd_tx: &'a tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
    response_rx: tokio::sync::oneshot::Receiver<Response>,
    registration: Option<RequestRegistration>,
}

impl<'a> PendingResponse<'a> {
    pub(super) fn enqueue(
        cmd_tx: &'a tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        method: &'static str,
        params: SecretString,
        connection_epoch: Option<u64>,
        cancellation: Option<CancellationToken>,
    ) -> Result<Self> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let registration = RequestRegistration::default();
        cmd_tx
            .send(HandlerCommand::Request {
                method,
                params,
                connection_epoch,
                cancellation,
                registration: registration.clone(),
                response_tx,
            })
            .map_err(|_| DeriveWsError::NotConnected)?;

        Ok(Self {
            cmd_tx,
            response_rx,
            registration: Some(registration),
        })
    }

    pub(super) async fn wait(
        &mut self,
        method: &'static str,
        timeout: Duration,
    ) -> RequestResult<Box<RawValue>> {
        let outcome = match time::timeout(timeout, &mut self.response_rx).await {
            Ok(Ok(outcome)) => {
                self.registration.take();
                outcome
            }
            Ok(Err(_)) if self.retire_unsent() => Err(DeriveWsError::NotConnected),
            Ok(Err(_)) => Err(DeriveWsError::RequestCancelled {
                method: method.to_owned(),
            }),
            Err(_) => return self.timeout(method),
        };

        outcome.map_err(Into::into)
    }

    fn timeout(&mut self, method: &'static str) -> RequestResult<Box<RawValue>> {
        if let Some(outcome) = self.close() {
            return outcome.map_err(Into::into);
        }

        if self.retire_unsent() {
            return Err(RequestFailure::TimeoutNotSent(method));
        }

        Err(DeriveWsError::Timeout {
            method: method.to_owned(),
        }
        .into())
    }

    pub(super) fn close(&mut self) -> Option<Response> {
        // A response published before closure also owns any book acknowledgment it carried
        self.response_rx.close();
        let outcome = self.response_rx.try_recv().ok()?;
        self.registration.take();
        Some(outcome)
    }

    fn retire_unsent(&mut self) -> bool {
        let Some(registration) = self.registration.take() else {
            return false;
        };

        let prior = registration.retire();
        if let RequestState::Pending(id) | RequestState::Sending(id) = prior {
            let _ = self.cmd_tx.send(HandlerCommand::RetireRequest(id));
        }

        !matches!(prior, RequestState::Sending(_))
    }
}

impl Drop for PendingResponse<'_> {
    fn drop(&mut self) {
        self.response_rx.close();
        let _ = self.retire_unsent();
    }
}

/// Events emitted by the handler for the outer client and downstream consumers.
#[derive(Clone, Debug)]
pub enum DeriveWsMessage {
    /// `public/login` succeeded. Consumed by the client's spawn loop to drive
    /// resubscription; not forwarded to data/execution layers.
    Authenticated,
    /// Underlying transport reconnected; outer client triggers re-login and
    /// resubscribes the tracked channels.
    Reconnected,
    /// Re-login or subscription replay exhausted its retry budget.
    SessionRecoveryFailed(String),
    /// Channel update pushed by the venue.
    Subscription(WsSubscriptionPayload),
    /// Book update admitted at ingress with its subscription generation.
    BookSubscription {
        /// Channel update pushed by the venue.
        payload: WsSubscriptionPayload,
        /// Cancelled when replacement, unsubscribe, or reconnect obsoletes the frame.
        generation: CancellationToken,
    },
}

#[derive(Debug)]
struct SendCommand {
    id: u64,
    token: u64,
    connection_epoch: u64,
    payload: SecretString,
    cancellation: Option<CancellationToken>,
    book_generations: Vec<CancellationToken>,
    registration: RequestRegistration,
}

#[derive(Debug)]
struct SendFailure {
    id: u64,
    token: u64,
    error: SendError,
}

#[derive(Debug)]
struct PendingRequest {
    token: u64,
    cancellation: Option<CancellationToken>,
    book_writes: Vec<(String, BookWrite)>,
    registration: RequestRegistration,
    response_tx: tokio::sync::oneshot::Sender<Response>,
}

#[derive(Debug)]
struct SessionRequests {
    epoch: u64,
    sole_login: Option<u64>,
}

/// Inner I/O loop. Lives in a Tokio task spawned by
/// [`super::client::DeriveWebSocketClient::connect`].
pub(super) struct FeedHandler {
    signal: Arc<AtomicBool>,
    book_sync: Option<(BookSyncTracker, Duration)>,
    client: Option<Arc<WebSocketClient>>,
    cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
    cmd_closed: bool,
    raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
    raw_closed: bool,
    next_id: Arc<AtomicU64>,
    next_send_token: u64,
    pending: AHashMap<u64, PendingRequest>,
    session_requests: Option<SessionRequests>,
    send_tx: Option<tokio::sync::mpsc::UnboundedSender<SendCommand>>,
    send_failure_rx: tokio::sync::mpsc::UnboundedReceiver<SendFailure>,
    send_task: Arc<SharedTaskSlot<()>>,
    auth_tracker: AuthTracker,
    authenticated_epoch: Arc<AtomicU64>,
}

impl FeedHandler {
    pub(super) fn new_with_send_task(
        signal: Arc<AtomicBool>,
        cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
        raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
        next_id: Arc<AtomicU64>,
        auth_tracker: AuthTracker,
        authenticated_epoch: Arc<AtomicU64>,
        send_task: Arc<SharedTaskSlot<()>>,
    ) -> Self {
        let (_, send_failure_rx) = tokio::sync::mpsc::unbounded_channel();

        Self {
            signal,
            book_sync: None,
            client: None,
            cmd_rx,
            cmd_closed: false,
            raw_rx,
            raw_closed: false,
            next_id,
            next_send_token: 0,
            pending: AHashMap::new(),
            session_requests: None,
            send_tx: None,
            send_failure_rx,
            send_task,
            auth_tracker,
            authenticated_epoch,
        }
    }

    pub(super) fn with_book_sync(mut self, book_sync: Option<(BookSyncTracker, Duration)>) -> Self {
        self.book_sync = book_sync;
        self
    }

    /// Drains the next event from the underlying channels, processes it, and
    /// returns the resulting outbound message (if any). Returns `None` when
    /// the handler is shutting down or both channels closed.
    pub(super) async fn next(&mut self) -> Option<(u64, DeriveWsMessage)> {
        let mut command_ready = true;

        loop {
            tokio::select! {
                biased;
                Some(failure) = self.send_failure_rx.recv() => {
                    self.handle_send_failure(&failure);
                }
                cmd = self.cmd_rx.recv(), if !self.cmd_closed && command_ready => {
                    command_ready = false;

                    match cmd {
                        None => {
                            self.cmd_closed = true;

                            if self.raw_closed {
                                self.shutdown_send_path(
                                    "WebSocket handler stopped before response was received",
                                )
                                .await;
                                return None;
                            }
                        }
                        Some(HandlerCommand::SetClient(client)) => {
                            log::debug!("Setting WebSocket client in Derive handler");
                            let client = Arc::new(client);
                            self.stop_send_worker().await;
                            self.start_send_worker(Arc::clone(&client));
                            self.session_requests = None;
                            self.client = Some(client);
                        }
                        Some(HandlerCommand::Request {
                            method,
                            params,
                            connection_epoch,
                            cancellation,
                            registration,
                            response_tx,
                        }) => {
                            self.dispatch_request(method, params, connection_epoch, cancellation, &registration, response_tx);
                        }
                        Some(HandlerCommand::RetireRequest(id)) => {
                            if self.pending.get(&id).is_some_and(|pending| pending.response_tx.is_closed()) {
                                self.pending.remove(&id);
                            }
                        }
                        Some(HandlerCommand::Disconnect) => {
                            log::debug!("Derive handler received disconnect command");
                            self.shutdown_send_path(
                                "WebSocket disconnected before response was received",
                            )
                            .await;

                            if let Some(ref client) = self.client {
                                client.disconnect().await;
                            }
                            self.signal.store(true, Ordering::SeqCst);
                            return None;
                        }
                    }
                }

                raw = self.raw_rx.recv(), if !self.raw_closed => {
                    command_ready = true;

                    match raw {
                        None => {
                            self.raw_closed = true;

                            if self.cmd_closed {
                                self.shutdown_send_path(
                                    "WebSocket handler stopped before response was received",
                                )
                                .await;
                                return None;
                            }
                        }
                        Some((epoch, Message::Text(text))) => {
                            if text.as_str() == RECONNECTED {
                                log::info!("Derive WebSocket reconnected sentinel received");
                                self.auth_tracker.invalidate();
                                self.authenticated_epoch.store(
                                    UNAUTHENTICATED_CONNECTION_EPOCH,
                                    Ordering::Release,
                                );
                                self.restart_send_worker(
                                    "WebSocket reconnected before response was received",
                                )
                                .await;
                                if let Some((tracker, timeout)) = &self.book_sync {
                                    tracker.reset_on_reconnect(*timeout);
                                }
                                return Some((epoch, DeriveWsMessage::Reconnected));
                            }

                            match ParsedFrame::parse(&text) {
                                Ok(ParsedFrame::Response { id, result, error }) => {
                                    self.handle_response(id, result, error);
                                }
                                Ok(ParsedFrame::Subscription(payload)) => {
                                    if let Some((tracker, _)) = &self.book_sync
                                        && payload.channel.as_str().starts_with("orderbook.") {
                                        let Some(write) = tracker.write(payload.channel.as_str()) else {
                                            continue;
                                        };

                                        if write.generation.is_cancelled() || write.gate.lock().is_closed() {
                                            continue;
                                        }
                                        return Some((epoch, DeriveWsMessage::BookSubscription {
                                            payload,
                                            generation: write.generation,
                                        }));
                                    }
                                    return Some((epoch, DeriveWsMessage::Subscription(payload)));
                                }
                                Ok(ParsedFrame::UncorrelatedError(error)) => {
                                    self.handle_uncorrelated_error(epoch, error);
                                }
                                Ok(ParsedFrame::Unknown(_)) => {
                                    log::debug!("Derive WebSocket unknown frame, bytes={}", text.len());
                                }
                                Err(e) => {
                                    log::error!(
                                        "Derive WebSocket frame parse error: {:?}, line={}, column={}, bytes={}",
                                        e.classify(),
                                        e.line(),
                                        e.column(),
                                        text.len(),
                                    );
                                }
                            }
                        }
                        Some((_, Message::Ping(data))) => {
                            if let Some(ref client) = self.client
                                && let Err(e) = client.send_pong(data.to_vec()).await {
                                log::error!("Derive WebSocket send_pong failed: {e}");
                            }
                        }
                        Some((_, Message::Close(_))) => {
                            log::debug!("Derive WebSocket close frame received");
                            self.shutdown_send_path(
                                "WebSocket closed before response was received",
                            )
                            .await;
                            return None;
                        }
                        Some(_) => {}
                    }
                }

                () = task::yield_now(), if !command_ready => command_ready = true,

                else => {
                    log::debug!("Derive handler shutting down: channels closed");
                    self.shutdown_send_path(
                        "WebSocket handler stopped before response was received",
                    )
                    .await;
                    return None;
                }
            }
        }
    }

    fn dispatch_request(
        &mut self,
        method: &'static str,
        params: SecretString,
        connection_epoch: Option<u64>,
        cancellation: Option<CancellationToken>,
        registration: &RequestRegistration,
        response_tx: tokio::sync::oneshot::Sender<Response>,
    ) {
        if response_tx.is_closed() {
            return;
        }

        if cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            let _ = response_tx.send(Err(DeriveWsError::NotConnected));
            return;
        }

        let Some(client) = self.client.as_ref() else {
            let _ = response_tx.send(Err(DeriveWsError::NotConnected));
            return;
        };

        let current_epoch = client.connection_epoch();

        let connection_epoch = if method.starts_with("private/") {
            let authenticated_epoch = self.authenticated_epoch.load(Ordering::Acquire);
            if !client.connection_mode().is_active() || authenticated_epoch != current_epoch {
                let _ = response_tx.send(Err(DeriveWsError::Authentication {
                    operation: method.to_string(),
                    reason: "WebSocket session is not authenticated".to_string(),
                }));

                return;
            }

            connection_epoch.unwrap_or(authenticated_epoch)
        } else {
            connection_epoch.unwrap_or(current_epoch)
        };

        if !client.connection_mode().is_active() || connection_epoch != current_epoch {
            let _ = response_tx.send(Err(DeriveWsError::NotConnected));
            return;
        }

        self.enqueue_request(
            method,
            params,
            connection_epoch,
            cancellation,
            registration,
            response_tx,
        );
    }

    fn enqueue_request(
        &mut self,
        method: &'static str,
        params_json: SecretString,
        connection_epoch: u64,
        cancellation: Option<CancellationToken>,
        registration: &RequestRegistration,
        response_tx: tokio::sync::oneshot::Sender<Response>,
    ) {
        let Some(send_tx) = self.send_tx.clone() else {
            let _ = response_tx.send(Err(DeriveWsError::NotConnected));
            return;
        };

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = self.next_send_token;
        self.next_send_token = self.next_send_token.wrapping_add(1);

        let params: Value = match serde_json::from_str(params_json.expose_secret()) {
            Ok(params) => params,
            Err(e) => {
                let _ = response_tx.send(Err(DeriveWsError::Serde(e)));
                return;
            }
        };

        drop(params_json);

        let book_writes = self
            .book_sync
            .as_ref()
            .map_or_else(Vec::new, |(tracker, _)| {
                params
                    .get("channels")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter_map(|channel| {
                        tracker
                            .write(channel)
                            .map(|write| (channel.to_owned(), write))
                    })
                    .collect::<Vec<_>>()
            });

        let book_generations = if cancellation.is_some() {
            book_writes
                .iter()
                .map(|(_, write)| write.generation.clone())
                .collect()
        } else {
            Vec::new()
        };

        let book_writes = if method == "subscribe" {
            book_writes
        } else {
            Vec::new()
        };

        let mut request = JsonRpcRequest::new(id, method, params);
        let serialized = serde_json::to_string(&request);
        zeroize_json_value(&mut request.params);

        let payload = match serialized {
            Ok(payload) => SecretString::from(payload),
            Err(e) => {
                let _ = response_tx.send(Err(DeriveWsError::Serde(e)));
                return;
            }
        };

        if !registration.register(id) {
            return;
        }

        let first_on_connection = self
            .session_requests
            .as_ref()
            .is_none_or(|session| session.epoch != connection_epoch);
        self.session_requests = Some(SessionRequests {
            epoch: connection_epoch,
            sole_login: (first_on_connection && method == methods::PUBLIC_LOGIN).then_some(id),
        });

        self.pending.insert(
            id,
            PendingRequest {
                token,
                cancellation: cancellation.clone(),
                book_writes,
                registration: registration.clone(),
                response_tx,
            },
        );

        log::debug!("Derive WebSocket sending `{method}` id={id}");

        if send_tx
            .send(SendCommand {
                id,
                token,
                connection_epoch,
                payload,
                cancellation,
                book_generations,
                registration: registration.clone(),
            })
            .is_err()
            && self
                .pending
                .get(&id)
                .is_some_and(|pending| pending.token == token)
            && let Some(pending) = self.pending.remove(&id)
        {
            let _ = pending.response_tx.send(Err(DeriveWsError::NotConnected));
        }
    }

    fn start_send_worker(&mut self, client: Arc<WebSocketClient>) {
        if !self.send_task.is_empty() {
            log::error!("Cannot start Derive WebSocket send worker while the prior task is owned");
            return;
        }

        let (send_tx, send_rx) = tokio::sync::mpsc::unbounded_channel();
        let (failure_tx, failure_rx) = tokio::sync::mpsc::unbounded_channel();
        self.send_tx = Some(send_tx);
        self.send_failure_rx = failure_rx;

        if let Err(e) = self
            .send_task
            .spawn(run_send_worker(client, send_rx, failure_tx))
        {
            self.send_tx.take();
            log::error!("Failed to start Derive WebSocket send worker: {e}");
        }
    }

    async fn stop_send_worker(&mut self) {
        self.send_tx.take();

        if let Some(outcome) = self
            .send_task
            .finish(Duration::from_secs(1), Duration::from_secs(2))
            .await
        {
            match outcome {
                TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => {}
                TaskJoinOutcome::Failed(e) => {
                    log::error!("Derive WebSocket send worker failed: {e}");
                }
                TaskJoinOutcome::Incomplete => {
                    log::error!("Derive WebSocket send worker did not stop after abort");
                }
            }
        }

        while let Ok(failure) = self.send_failure_rx.try_recv() {
            self.handle_send_failure(&failure);
        }
    }

    async fn restart_send_worker(&mut self, reason: &str) {
        self.stop_send_worker().await;
        self.fail_pending(reason);

        if let Some(client) = self.client.clone() {
            self.start_send_worker(client);
        }
    }

    async fn shutdown_send_path(&mut self, reason: &str) {
        self.stop_send_worker().await;
        self.fail_pending(reason);
    }

    fn handle_send_failure(&mut self, failure: &SendFailure) {
        if !self
            .pending
            .get(&failure.id)
            .is_some_and(|pending| pending.token == failure.token)
        {
            return;
        }

        if let Some(pending) = self.pending.remove(&failure.id) {
            let _ = pending
                .response_tx
                .send(Err(send_error_to_derive(&failure.error)));
        }
    }

    fn handle_response(
        &mut self,
        id: u64,
        result: Option<Box<RawValue>>,
        error: Option<JsonRpcError>,
    ) {
        let Some(pending) = self.pending.remove(&id) else {
            log::debug!("Derive WebSocket response with unknown id={id} dropped");
            return;
        };

        let outcome = if let Some(error) = error {
            Err(DeriveWsError::JsonRpc {
                code: error.code,
                message: error.message,
                data: error.data,
            })
        } else {
            Ok(result.unwrap_or_else(|| RawValue::NULL.to_owned()))
        };

        if let Some((tracker, _)) = &self.book_sync
            && !pending.book_writes.is_empty()
            && let Ok(value) = &outcome
            && let Ok(result) = serde_json::from_str::<WsSubscribeResult>(value.get())
        {
            complete_book_subscription(pending, outcome, &result, tracker);
        } else {
            let _ = pending.response_tx.send(outcome);
        }
    }

    fn handle_uncorrelated_error(&mut self, epoch: u64, error: JsonRpcError) {
        // Only the first and sole RPC on this socket can account for an ID-less login error
        if let Some(SessionRequests {
            epoch: login_epoch,
            sole_login: Some(id),
        }) = self.session_requests
            && epoch == login_epoch
            && self
                .client
                .as_ref()
                .is_some_and(|client| client.is_active() && client.connection_epoch() == epoch)
            && self.pending.contains_key(&id)
        {
            self.handle_response(id, None, Some(error));
        } else {
            log::warn!(
                "Derive WebSocket uncorrelated JSON-RPC error dropped: code={}",
                error.code
            );
        }
    }

    fn fail_pending(&mut self, reason: &str) {
        if self.pending.is_empty() {
            return;
        }

        log::debug!(
            "Failing {} pending Derive WebSocket request(s): {reason}",
            self.pending.len(),
        );

        for (_, pending) in self.pending.drain() {
            let outcome = match pending.registration.retire() {
                RequestState::Sending(_) => Err(DeriveWsError::transport(reason.to_string())),
                _ => Err(DeriveWsError::NotConnected),
            };
            let _ = pending.response_tx.send(outcome);
        }
    }
}

impl Drop for FeedHandler {
    fn drop(&mut self) {
        self.send_tx.take();
        self.send_task.abort();
    }
}

async fn run_send_worker(
    client: Arc<WebSocketClient>,
    mut send_rx: tokio::sync::mpsc::UnboundedReceiver<SendCommand>,
    failure_tx: tokio::sync::mpsc::UnboundedSender<SendFailure>,
) {
    while let Some(command) = send_rx.recv().await {
        let result = if !client.connection_mode().is_active()
            || client.connection_epoch() != command.connection_epoch
        {
            Err(SendError::ConnectionChanged)
        } else if command.registration.claim_send() {
            tokio::select! {
                biased;
                () = async {
                    if let Some(cancel) = &command.cancellation {
                        cancel.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => Err(SendError::Closed),
                result = async {
                    if command.book_generations.iter().any(CancellationToken::is_cancelled) {
                        return Err(SendError::Closed);
                    }
                    client.send_text_on_connection(
                        command.payload.expose_secret().to_owned(),
                        None,
                        command.connection_epoch,
                    ).await
                } => result,
            }
        } else {
            continue;
        };

        if let Err(e) = result
            && failure_tx
                .send(SendFailure {
                    id: command.id,
                    token: command.token,
                    error: e,
                })
                .is_err()
        {
            return;
        }
    }
}

fn complete_book_subscription(
    pending: PendingRequest,
    outcome: Response,
    result: &WsSubscribeResult,
    tracker: &BookSyncTracker,
) {
    let PendingRequest {
        cancellation,
        book_writes,
        response_tx,
        ..
    } = pending;

    let accepted = book_writes.iter().filter_map(|(channel, write)| {
        let topic = DeriveWsChannel::from(channel.clone());
        (result
            .status
            .get(&topic)
            .is_some_and(|status| SUBSCRIPTION_ACCEPTED_STATUSES.contains(&status.as_str()))
            && result.channels.contains(&topic))
        .then_some(write)
    });

    tracker.confirm_subscriptions(accepted, || {
        if cancellation.as_ref().is_some_and(|cancel| {
            cancel.is_cancelled()
                || book_writes
                    .iter()
                    .any(|(_, write)| write.generation.is_cancelled())
        }) {
            let _ = response_tx.send(Err(DeriveWsError::NotConnected));
            return false;
        }

        response_tx.send(outcome).is_ok()
    });
}

/// Builds `subscribe` params from a single channel topic.
#[must_use]
pub(super) fn subscribe_params(channel: DeriveWsChannel) -> WsSubscribeParams {
    WsSubscribeParams {
        channels: vec![channel],
    }
}

fn send_error_to_derive(error: &SendError) -> DeriveWsError {
    match error {
        SendError::InvalidInput(_)
        | SendError::BufferFull
        | SendError::Closed
        | SendError::Timeout
        | SendError::ConnectionChanged => {
            log::warn!("Derive WebSocket request was not sent: {error}");
            DeriveWsError::NotConnected
        }
        SendError::BrokenPipe(_) | SendError::WriteTimeout => {
            DeriveWsError::transport(error.to_string())
        }
    }
}

/// Convenience wrapper that produces the `subscribe` params for the
/// `ticker_slim.{instrument_name}.{interval}` channel.
#[must_use]
pub(super) fn ticker_subscribe_params(instrument_name: &str, interval: &str) -> WsSubscribeParams {
    subscribe_params(DeriveWsChannel::ticker_slim(instrument_name, interval))
}

/// Convenience wrapper that produces the `subscribe` params for the
/// `orderbook.{instrument_name}.{group}.{depth}` channel.
#[must_use]
pub(super) fn orderbook_subscribe_params(
    instrument_name: &str,
    group: &str,
    depth: &str,
) -> WsSubscribeParams {
    subscribe_params(DeriveWsChannel::orderbook(instrument_name, group, depth))
}

/// Convenience wrapper that produces the `subscribe` params for the
/// `trades.{instrument_type}.{currency}` channel.
#[must_use]
pub(super) fn trades_subscribe_params(instrument_type: &str, currency: &str) -> WsSubscribeParams {
    subscribe_params(DeriveWsChannel::trades(instrument_type, currency))
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use nautilus_model::identifiers::InstrumentId;
    use nautilus_network::websocket::{WebSocketConfig, channel_epoch_message_handler};
    use rstest::rstest;
    use serde_json::json;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::WebSocketStream;

    use super::*;
    use crate::common::retry::is_write_outcome_ambiguous_ws;

    const WAIT: Duration = Duration::from_secs(3);
    const BOOK_CHANNEL: &str = "orderbook.ETH-USDC.1.10";

    fn unauthenticated_epoch() -> Arc<AtomicU64> {
        Arc::new(AtomicU64::new(u64::MAX))
    }

    fn secret_json(mut value: Value) -> SecretString {
        let serialized = SecretString::from(value.to_string());
        zeroize_json_value(&mut value);
        serialized
    }

    async fn peer_connection() -> (
        FeedHandler,
        tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        TcpListener,
        WebSocketStream<TcpStream>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = WebSocketConfig::builder()
            .url(format!("ws://{}", listener.local_addr().unwrap()))
            .build()
            .unwrap();
        let (epoch_handler, raw_rx) = channel_epoch_message_handler();

        let (client, socket) = tokio::time::timeout(WAIT, async {
            tokio::join!(
                WebSocketClient::epoch_builder()
                    .config(config)
                    .epoch_handler(epoch_handler)
                    .connect(),
                accept_peer(&listener),
            )
        })
        .await
        .unwrap();

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = feed_handler(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            Arc::new(AtomicU64::new(1)),
            AuthTracker::new(),
            unauthenticated_epoch(),
        );
        let client = Arc::new(client.unwrap());
        handler.start_send_worker(Arc::clone(&client));
        handler.client = Some(client);
        (handler, cmd_tx, listener, socket)
    }

    async fn accept_peer(listener: &TcpListener) -> WebSocketStream<TcpStream> {
        let (socket, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(socket).await.unwrap()
    }

    async fn publish(socket: &mut WebSocketStream<TcpStream>, frame: Value) {
        socket.send(Message::text(frame.to_string())).await.unwrap();
    }

    async fn observe_request(
        handler: &mut FeedHandler,
        socket: &mut WebSocketStream<TcpStream>,
        method: &str,
    ) -> u64 {
        let (event, request) = tokio::time::timeout(WAIT, async {
            tokio::join!(handler.next(), async {
                let request = socket.next().await.unwrap().unwrap();
                publish(socket, marker()).await;
                serde_json::from_str::<Value>(request.to_text().unwrap()).unwrap()
            })
        })
        .await
        .unwrap();

        assert_marker(event.unwrap().1);
        assert_eq!(request["method"], method);
        request["id"].as_u64().unwrap()
    }

    fn marker() -> Value {
        json!({"method": "subscription", "params": {"channel": "trades.perp.ETH", "data": []}})
    }

    fn assert_marker(event: DeriveWsMessage) {
        let DeriveWsMessage::Subscription(payload) = event else {
            panic!("expected trade notification, was {event:?}");
        };

        assert_eq!(payload.channel.as_str(), "trades.perp.ETH");
        assert_eq!(payload.data.get(), "[]");
    }

    async fn next_event(handler: &mut FeedHandler) -> (u64, DeriveWsMessage) {
        tokio::time::timeout(WAIT, handler.next())
            .await
            .unwrap()
            .unwrap()
    }

    #[rstest]
    #[case(SendError::InvalidInput("invalid".to_string()), false)]
    #[case(SendError::BufferFull, false)]
    #[case(SendError::Closed, false)]
    #[case(SendError::Timeout, false)]
    #[case(SendError::ConnectionChanged, false)]
    #[case(SendError::BrokenPipe("lost connection".to_string()), true)]
    #[case(SendError::WriteTimeout, true)]
    fn test_send_error_preserves_write_ambiguity(
        #[case] error: SendError,
        #[case] ambiguous: bool,
    ) {
        let reason = error.to_string();
        let error = send_error_to_derive(&error);
        assert_eq!(is_write_outcome_ambiguous_ws(&error), ambiguous);

        if ambiguous {
            let DeriveWsError::Transport(message) = error else {
                panic!("expected ambiguous transport error: {error:?}");
            };

            assert_eq!(message, reason);
        } else {
            assert!(matches!(error, DeriveWsError::NotConnected));
        }
    }

    #[rstest]
    fn test_queued_request_debug_redacts_payload() {
        let secret = "signature-secret";
        let (response_tx, _response_rx) = tokio::sync::oneshot::channel();

        let command = HandlerCommand::Request {
            method: "public/login",
            params: SecretString::from(format!(r#"{{"signature":"{secret}"}}"#)),
            connection_epoch: None,
            cancellation: None,
            registration: RequestRegistration::default(),
            response_tx,
        };

        let send = SendCommand {
            cancellation: None,
            book_generations: Vec::new(),
            id: 1,
            token: 1,
            connection_epoch: 1,
            payload: SecretString::from(format!(r#"{{"signature":"{secret}"}}"#)),
            registration: RequestRegistration::default(),
        };

        let debug = format!("{command:?} {send:?}");

        assert!(!debug.contains(secret));
    }

    #[rstest]
    #[case::episode(true, false, false, false)]
    #[case::generation(false, true, false, false)]
    #[case::request_timeout(false, false, true, false)]
    #[case::connection_changed(false, false, false, true)]
    #[tokio::test]
    async fn cancelled_writes_never_reach_socket(
        #[case] episode: bool,
        #[case] generation_retired: bool,
        #[case] request_retired: bool,
        #[case] connection_changed: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let mut messages = Vec::new();

            while let Some(Ok(message)) = socket.next().await {
                match message {
                    Message::Text(text) => messages.push(text.to_string()),
                    Message::Close(_) => break,
                    _ => {}
                }
            }

            messages
        });

        let config = WebSocketConfig::builder()
            .url(format!("ws://{address}"))
            .build()
            .unwrap();

        let client = Arc::new(
            WebSocketClient::builder()
                .config(config)
                .message_handler(Arc::new(|_| {}))
                .connect()
                .await
                .unwrap(),
        );

        let cancel = CancellationToken::new();
        let generation = CancellationToken::new();

        if episode {
            cancel.cancel();
        }

        if generation_retired {
            generation.cancel();
        }

        let registration = RequestRegistration::default();
        assert!(registration.register(17));

        if request_retired {
            assert_eq!(registration.retire(), RequestState::Pending(17));
        }

        let current = RequestRegistration::default();
        assert!(current.register(31));

        let (send_tx, send_rx) = tokio::sync::mpsc::unbounded_channel();
        let (failure_tx, mut failure_rx) = tokio::sync::mpsc::unbounded_channel();
        send_tx
            .send(SendCommand {
                id: 17,
                token: 29,
                connection_epoch: client.connection_epoch() + u64::from(connection_changed),
                payload: SecretString::from("cancelled"),
                registration: registration.clone(),
                cancellation: (!request_retired).then_some(cancel),
                book_generations: if request_retired {
                    Vec::new()
                } else {
                    vec![generation]
                },
            })
            .unwrap();

        send_tx
            .send(SendCommand {
                id: 31,
                token: 43,
                connection_epoch: client.connection_epoch(),
                payload: SecretString::from("current"),
                registration: current,
                cancellation: None,
                book_generations: Vec::new(),
            })
            .unwrap();

        drop(send_tx);

        run_send_worker(Arc::clone(&client), send_rx, failure_tx).await;
        client.disconnect().await;
        let messages = tokio::time::timeout(std::time::Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();

        if !request_retired {
            let failure = failure_rx.try_recv().unwrap();
            assert_eq!(failure.id, 17);
            assert_eq!(failure.token, 29);

            if connection_changed {
                assert!(matches!(failure.error, SendError::ConnectionChanged));
                assert_eq!(registration.retire(), RequestState::Pending(17));
            } else {
                assert!(matches!(failure.error, SendError::Closed));
            }
        }

        assert!(failure_rx.try_recv().is_err());
        assert_eq!(messages, ["current"]);
    }

    #[rstest]
    #[case::tracked(true)]
    #[case::legacy(false)]
    #[tokio::test]
    async fn unowned_book_frames_are_dropped_only_on_tracked_streams(#[case] tracked: bool) {
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = feed_handler(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            Arc::new(AtomicU64::new(1)),
            AuthTracker::default(),
            unauthenticated_epoch(),
        )
        .with_book_sync(tracked.then(|| (BookSyncTracker::default(), Duration::from_secs(10))));
        let data: Value =
            serde_json::from_str(include_str!("../../test_data/spot/ws_orderbook_eth.json"))
                .unwrap();
        let channel = "orderbook.ETH-USDC.1.10";
        raw_tx
            .send((
                20,
                Message::Text(
                    json!({"method": "subscription", "params": {"channel": channel, "data": data}})
                        .to_string()
                        .into(),
                ),
            ))
            .unwrap();
        raw_tx
            .send((21, Message::Text(RECONNECTED.into())))
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handler.next())
            .await
            .unwrap()
            .unwrap();

        if tracked {
            assert!(matches!(event, (21, DeriveWsMessage::Reconnected)));
        } else {
            let (20, DeriveWsMessage::Subscription(payload)) = event else {
                panic!("expected legacy book event");
            };

            assert_eq!(payload.channel.as_str(), channel);
            assert_eq!(
                serde_json::from_str::<Value>(payload.data.get()).unwrap(),
                data
            );
        }
    }

    #[rstest]
    #[tokio::test]
    async fn book_ack_opens_gate_at_ingress_and_drops_pre_ack_frames() {
        let tracker = BookSyncTracker::default();
        let channel = "orderbook.ETH-USDC.1.10";
        tracker.record_subscription(channel, InstrumentId::from("ETH-USDC.DERIVE"));
        let write = tracker.write(channel).unwrap();
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = feed_handler(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            Arc::new(AtomicU64::new(1)),
            AuthTracker::default(),
            Arc::new(AtomicU64::new(UNAUTHENTICATED_CONNECTION_EPOCH)),
        )
        .with_book_sync(Some((tracker, Duration::from_secs(10))));
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        handler.pending.insert(
            1,
            PendingRequest {
                token: 1,
                cancellation: Some(write.generation.clone()),
                book_writes: vec![(channel.to_owned(), write.clone())],
                registration: RequestRegistration::default(),
                response_tx,
            },
        );

        let ack: Value =
            serde_json::from_str(include_str!("../../test_data/spot/ws_subscribe_ack.json"))
                .unwrap();
        let mut data: Value =
            serde_json::from_str(include_str!("../../test_data/spot/ws_orderbook_eth.json"))
                .unwrap();

        let notification = |data: &Value| {
            Message::Text(
                json!({"method": "subscription", "params": {"channel": channel, "data": data}})
                    .to_string()
                    .into(),
            )
        };

        raw_tx.send((0, notification(&data))).unwrap();
        raw_tx
            .send((
                0,
                Message::Text(json!({"id": 1, "result": ack["result"]}).to_string().into()),
            ))
            .unwrap();
        data["timestamp"] = json!(data["timestamp"].as_i64().unwrap() + 1);
        raw_tx.send((0, notification(&data))).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handler.next())
            .await
            .unwrap()
            .unwrap();

        let (
            0,
            DeriveWsMessage::BookSubscription {
                payload,
                generation,
            },
        ) = event
        else {
            panic!("expected gated book event");
        };

        assert_eq!(
            serde_json::from_str::<Value>(payload.data.get()).unwrap(),
            data
        );
        assert!(!generation.is_cancelled());
        assert!(!write.gate.lock().is_closed());
        assert_eq!(
            serde_json::from_str::<Value>(response_rx.await.unwrap().unwrap().get()).unwrap(),
            ack["result"]
        );
    }

    #[rstest]
    #[case::cancelled(true, false, false, true)]
    #[case::obsolete(false, true, false, true)]
    #[case::abandoned(false, false, true, true)]
    #[case::current(false, false, false, false)]
    fn book_ack_opens_only_live_request(
        #[case] cancelled: bool,
        #[case] obsolete: bool,
        #[case] abandoned: bool,
        #[case] expected_closed: bool,
    ) {
        let tracker = BookSyncTracker::default();
        let channel = "orderbook.ETH-USDC.1.10";
        tracker.record_subscription(channel, InstrumentId::from("ETH-USDC.DERIVE"));
        let write = tracker.write(channel).unwrap();
        let gate = write.gate.clone();
        let generation = write.generation.clone();
        let cancel = CancellationToken::new();
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let _response_rx = if abandoned {
            drop(response_rx);
            None
        } else {
            Some(response_rx)
        };

        let pending = PendingRequest {
            token: 1,
            cancellation: Some(cancel.clone()),
            book_writes: vec![(channel.to_owned(), write)],
            registration: RequestRegistration::default(),
            response_tx,
        };

        if cancelled {
            cancel.cancel();
        }

        if obsolete {
            generation.cancel();
        }

        let ack: Value =
            serde_json::from_str(include_str!("../../test_data/spot/ws_subscribe_ack.json"))
                .unwrap();
        let result = RawValue::from_string(ack["result"].to_string()).unwrap();
        let parsed = serde_json::from_str(result.get()).unwrap();
        complete_book_subscription(pending, Ok(result), &parsed, &tracker);
        assert_eq!(gate.lock().is_closed(), expected_closed);
    }

    mod dst {
        use super::*;

        #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
        #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
        async fn commands_and_frames_progress_when_both_queues_are_ready() {
            let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handler = feed_handler(
                Arc::new(AtomicBool::new(false)),
                cmd_rx,
                raw_rx,
                Arc::new(AtomicU64::new(1)),
                AuthTracker::new(),
                unauthenticated_epoch(),
            );
            let mut responses = Vec::new();

            for _ in 0..2 {
                let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                cmd_tx
                    .send(HandlerCommand::Request {
                        method: "subscribe",
                        params: secret_json(json!({"channels": ["trades.perp.ETH"]})),
                        connection_epoch: None,
                        cancellation: None,
                        registration: RequestRegistration::default(),
                        response_tx,
                    })
                    .unwrap();

                responses.push(response_rx);
            }

            raw_tx
                .send((0, Message::text(
                    r#"{"method":"subscription","params":{"channel":"trades.perp.ETH","data":[]}}"#,
                )))
                .unwrap();
            let event =
                nautilus_common::live::dst::time::timeout(Duration::from_secs(1), handler.next())
                    .await
                    .unwrap()
                    .unwrap();

            let (0, DeriveWsMessage::Subscription(payload)) = event else {
                panic!("expected subscription frame");
            };

            assert_eq!(payload.channel.as_str(), "trades.perp.ETH");
            assert_eq!(payload.data.get(), "[]");
            assert!(matches!(
                responses[0].try_recv().unwrap(),
                Err(DeriveWsError::NotConnected)
            ));
            assert_eq!(
                responses[1].try_recv().unwrap_err(),
                tokio::sync::oneshot::error::TryRecvError::Empty
            );
            cmd_tx.send(HandlerCommand::Disconnect).unwrap();
            assert!(
                nautilus_common::live::dst::time::timeout(Duration::from_secs(1), handler.next())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(matches!(
                responses[1].try_recv().unwrap(),
                Err(DeriveWsError::NotConnected)
            ));
        }
    }

    fn feed_handler(
        signal: Arc<AtomicBool>,
        cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
        raw_rx: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
        next_id: Arc<AtomicU64>,
        auth_tracker: AuthTracker,
        authenticated_epoch: Arc<AtomicU64>,
    ) -> FeedHandler {
        FeedHandler::new_with_send_task(
            signal,
            cmd_rx,
            raw_rx,
            next_id,
            auth_tracker,
            authenticated_epoch,
            Arc::new(SharedTaskSlot::new()),
        )
    }

    #[rstest]
    fn test_subscribe_params_carries_single_channel() {
        let params = subscribe_params(DeriveWsChannel::ticker_slim("ETH-PERP", "1000"));
        assert_eq!(
            params.channels,
            vec![DeriveWsChannel::ticker_slim("ETH-PERP", "1000")],
        );
    }

    #[rstest]
    fn test_ticker_subscribe_params_formats_topic() {
        let params = ticker_subscribe_params("ETH-PERP", "1000");
        assert_eq!(
            params.channels,
            vec![DeriveWsChannel::ticker_slim("ETH-PERP", "1000")],
        );
    }

    #[rstest]
    fn test_orderbook_subscribe_params_formats_topic() {
        let params = orderbook_subscribe_params("ETH-PERP", "1", "10");
        assert_eq!(
            params.channels,
            vec![DeriveWsChannel::orderbook("ETH-PERP", "1", "10")],
        );
    }

    #[rstest]
    fn test_trades_subscribe_params_formats_topic() {
        let params = trades_subscribe_params("perp", "ETH");
        assert_eq!(
            params.channels,
            vec![DeriveWsChannel::trades("perp", "ETH")],
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_dispatch_request_without_client_returns_not_connected() {
        // Requests issued before SetClient must fail fast rather than hang.
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let next_id = Arc::new(AtomicU64::new(1));
        let auth_tracker = AuthTracker::new();
        let mut handler = feed_handler(
            signal,
            cmd_rx,
            raw_rx,
            next_id,
            auth_tracker,
            unauthenticated_epoch(),
        );

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let params =
            secret_json(serde_json::to_value(WsSubscribeParams { channels: vec![] }).unwrap());
        handler.dispatch_request(
            "public/login",
            params,
            None,
            None,
            &RequestRegistration::default(),
            response_tx,
        );

        let outcome = response_rx.await.expect("oneshot resolved");
        match outcome {
            Err(DeriveWsError::NotConnected) => {}
            other => panic!("expected NotConnected, was {other:?}"),
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_queued_private_cancel_cannot_cross_reauthentication() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let first = tokio_tungstenite::accept_async(first).await.unwrap();
            let (second, _) = listener.accept().await.unwrap();
            let mut second = tokio_tungstenite::accept_async(second).await.unwrap();
            drop(first);

            while let Some(Ok(message)) = second.next().await {
                if let Message::Text(text) = message {
                    panic!("unexpected private request on new connection: {text}");
                }
            }
        });

        let (reconnected_tx, mut reconnected_rx) = tokio::sync::mpsc::unbounded_channel();

        let socket = Arc::new(
            WebSocketClient::builder()
                .config(
                    WebSocketConfig::builder()
                        .url(format!("ws://{address}"))
                        .build()
                        .unwrap(),
                )
                .message_handler(Arc::new(move |message| {
                    if message.as_text() == Some(RECONNECTED) {
                        let _ = reconnected_tx.send(());
                    }
                }))
                .connect()
                .await
                .unwrap(),
        );

        let previous = socket.connection_epoch();
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let queued = (previous, response_tx);
        let (send_tx, mut send_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let authenticated_epoch = Arc::new(AtomicU64::new(previous));
        let mut handler = feed_handler(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            Arc::new(AtomicU64::new(1)),
            AuthTracker::new(),
            Arc::clone(&authenticated_epoch),
        );
        handler.client = Some(Arc::clone(&socket));
        handler.send_tx = Some(send_tx);

        assert!(socket.request_reconnect());
        tokio::time::timeout(Duration::from_secs(3), reconnected_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let current = socket.connection_epoch();
        assert_eq!(current, previous + 1);
        authenticated_epoch.store(current, Ordering::Release);

        let (epoch, response_tx) = queued;
        handler.dispatch_request(
            "private/cancel",
            secret_json(json!({"subaccount_id": 42, "order_id": "old-session", "instrument_name": "ETH-PERP"})),
            Some(epoch), None, &RequestRegistration::default(), response_tx,
        );
        assert!(matches!(
            send_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            response_rx.await.unwrap(),
            Err(DeriveWsError::NotConnected)
        ));
        socket.disconnect().await;
        tokio::time::timeout(Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_dispatch_registers_pending_requests_before_ordered_queueing() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let next_id = Arc::new(AtomicU64::new(1));
        let auth_tracker = AuthTracker::new();
        let mut handler = feed_handler(
            signal,
            cmd_rx,
            raw_rx,
            next_id,
            auth_tracker,
            unauthenticated_epoch(),
        );
        let (send_tx, mut send_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.send_tx = Some(send_tx);

        let (first_tx, _first_rx) = tokio::sync::oneshot::channel();
        let (second_tx, _second_rx) = tokio::sync::oneshot::channel();
        handler.enqueue_request(
            "first",
            secret_json(json!({"sequence": 1})),
            0,
            None,
            &RequestRegistration::default(),
            first_tx,
        );
        handler.enqueue_request(
            "second",
            secret_json(json!({"sequence": 2})),
            0,
            None,
            &RequestRegistration::default(),
            second_tx,
        );

        let first = send_rx.recv().await.expect("first queued send");
        let second = send_rx.recv().await.expect("second queued send");
        let first_payload: Value = serde_json::from_str(first.payload.expose_secret()).unwrap();
        let second_payload: Value = serde_json::from_str(second.payload.expose_secret()).unwrap();

        assert_eq!(first.id, 1);
        assert_eq!(second.id, 2);
        assert_eq!(first_payload["method"], "first");
        assert_eq!(second_payload["method"], "second");
        assert_eq!(handler.pending.get(&first.id).unwrap().token, first.token);
        assert_eq!(handler.pending.get(&second.id).unwrap().token, second.token);
    }

    #[rstest]
    #[tokio::test]
    async fn test_late_send_failure_does_not_remove_reused_request_id() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let next_id = Arc::new(AtomicU64::new(1));
        let auth_tracker = AuthTracker::new();
        let mut handler = feed_handler(
            signal,
            cmd_rx,
            raw_rx,
            Arc::clone(&next_id),
            auth_tracker,
            unauthenticated_epoch(),
        );
        let (send_tx, mut send_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.send_tx = Some(send_tx);

        let (old_tx, old_rx) = tokio::sync::oneshot::channel();
        handler.enqueue_request(
            "first",
            secret_json(json!({})),
            0,
            None,
            &RequestRegistration::default(),
            old_tx,
        );
        let old_send = send_rx.recv().await.expect("old queued send");
        let old_pending = handler.pending.remove(&old_send.id).unwrap();
        old_pending
            .response_tx
            .send(Ok(RawValue::NULL.to_owned()))
            .unwrap();
        old_rx.await.unwrap().unwrap();

        next_id.store(old_send.id, Ordering::Relaxed);
        let (new_tx, new_rx) = tokio::sync::oneshot::channel();
        handler.enqueue_request(
            "second",
            secret_json(json!({})),
            0,
            None,
            &RequestRegistration::default(),
            new_tx,
        );
        let new_send = send_rx.recv().await.expect("new queued send");
        handler.handle_send_failure(&SendFailure {
            id: old_send.id,
            token: old_send.token,
            error: SendError::BrokenPipe("late failure".to_string()),
        });

        assert_eq!(old_send.id, new_send.id);
        assert_ne!(old_send.token, new_send.token);
        assert_eq!(
            handler.pending.get(&new_send.id).unwrap().token,
            new_send.token,
        );

        handler.handle_send_failure(&SendFailure {
            id: new_send.id,
            token: new_send.token,
            error: SendError::BrokenPipe("current failure".to_string()),
        });

        let error = new_rx.await.unwrap().expect_err("current request failed");
        assert!(error.to_string().contains("current failure"));
    }

    #[rstest]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    async fn test_shutdown_aborts_send_worker_and_drains_pending_requests() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let next_id = Arc::new(AtomicU64::new(1));
        let auth_tracker = AuthTracker::new();
        let mut handler = feed_handler(
            signal,
            cmd_rx,
            raw_rx,
            next_id,
            auth_tracker,
            unauthenticated_epoch(),
        );
        let (send_tx, mut send_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.send_tx = Some(send_tx);

        let task = task::spawn(std::future::pending::<()>());
        let abort_handle = task.abort_handle();
        handler.send_task.insert(task);

        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let (second_tx, second_rx) = tokio::sync::oneshot::channel();
        handler.enqueue_request(
            "first",
            secret_json(json!({})),
            0,
            None,
            &RequestRegistration::default(),
            first_tx,
        );
        handler.enqueue_request(
            "second",
            secret_json(json!({})),
            0,
            None,
            &RequestRegistration::default(),
            second_tx,
        );
        assert!(send_rx.try_recv().unwrap().registration.claim_send());
        handler.shutdown_send_path("disconnect requested").await;
        task::yield_now().await;

        let first_error = first_rx.await.unwrap().expect_err("first request failed");
        let second_error = second_rx.await.unwrap().expect_err("second request failed");
        assert!(abort_handle.is_finished());
        assert!(handler.send_tx.is_none());
        assert!(handler.send_task.is_empty());
        assert!(handler.pending.is_empty());
        assert!(first_error.to_string().contains("disconnect requested"));
        assert!(matches!(second_error, DeriveWsError::NotConnected));
    }

    #[rstest]
    #[tokio::test]
    async fn test_next_stops_when_input_channels_close_with_failure_channel_open() {
        let signal = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let next_id = Arc::new(AtomicU64::new(1));
        let auth_tracker = AuthTracker::new();
        let mut handler = feed_handler(
            signal,
            cmd_rx,
            raw_rx,
            next_id,
            auth_tracker,
            unauthenticated_epoch(),
        );
        let (_failure_tx, failure_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.send_failure_rx = failure_rx;
        drop(cmd_tx);
        drop(raw_tx);

        let outcome = tokio::time::timeout(std::time::Duration::from_millis(100), handler.next())
            .await
            .expect("handler stopped after both input channels closed");

        assert!(outcome.is_none());
    }

    #[rstest]
    #[tokio::test]
    async fn test_uncorrelated_error_does_not_guess_between_pending_requests() {
        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let next_id = Arc::new(AtomicU64::new(1));
        let auth_tracker = AuthTracker::new();
        let mut handler = feed_handler(
            signal,
            cmd_rx,
            raw_rx,
            next_id,
            auth_tracker,
            unauthenticated_epoch(),
        );
        let (send_tx, _send_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.send_tx = Some(send_tx);
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let (second_tx, second_rx) = tokio::sync::oneshot::channel();
        handler.enqueue_request(
            "first",
            secret_json(json!({})),
            0,
            None,
            &RequestRegistration::default(),
            first_tx,
        );
        handler.enqueue_request(
            "second",
            secret_json(json!({})),
            0,
            None,
            &RequestRegistration::default(),
            second_tx,
        );

        handler.handle_uncorrelated_error(
            0,
            JsonRpcError {
                code: -32600,
                message: "Invalid Request".to_string(),
                data: None,
            },
        );

        assert_eq!(handler.pending.len(), 2);
        handler.fail_pending("test cleanup");
        assert!(first_rx.await.unwrap().is_err());
        assert!(second_rx.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn timed_out_requests_retire_while_peer_keeps_sending() {
        let (handler, cmd_tx, _listener, mut peer) = peer_connection().await;
        let tracker = BookSyncTracker::default();
        tracker.record_subscription(BOOK_CHANNEL, InstrumentId::from("ETH-USDC.DERIVE"));
        let write = tracker.write(BOOK_CHANNEL).unwrap();
        let mut handler = handler.with_book_sync(Some((tracker, WAIT)));
        let client = handler.client.as_ref().unwrap().clone();
        let epoch = client.connection_epoch();
        handler.authenticated_epoch.store(epoch, Ordering::Release);
        let mut retired = Vec::new();

        for method in [
            methods::PRIVATE_ORDER,
            methods::PUBLIC_SUBSCRIBE,
            methods::PRIVATE_CANCEL,
        ] {
            let is_book = method == methods::PUBLIC_SUBSCRIBE;
            let params = if is_book {
                json!({"channels": [BOOK_CHANNEL]})
            } else {
                json!({})
            };

            let mut pending = PendingResponse::enqueue(
                &cmd_tx,
                method,
                secret_json(params),
                Some(epoch),
                is_book.then(|| write.generation.clone()),
            )
            .unwrap();
            let id = observe_request(&mut handler, &mut peer, method).await;
            assert_eq!(handler.pending.len(), 1);
            assert!(handler.pending.contains_key(&id));

            tokio::time::pause();
            let failure = pending
                .wait(method, Duration::from_secs(1))
                .await
                .unwrap_err();
            tokio::time::resume();

            let RequestFailure::WebSocket(error) = failure else {
                panic!("expected possible transmission, was {failure:?}");
            };

            assert!(
                matches!(&error, DeriveWsError::Timeout { method: timed_out } if timed_out == method)
            );

            if !is_book {
                assert!(is_write_outcome_ambiguous_ws(&error));
            }

            retired.push(id);

            publish(&mut peer, marker()).await;
            let (active_epoch, notification) = next_event(&mut handler).await;
            assert_marker(notification);
            assert_eq!(active_epoch, epoch);
            assert!(handler.pending.is_empty());
        }

        let mut current = PendingResponse::enqueue(
            &cmd_tx,
            methods::PRIVATE_ORDER,
            secret_json(json!({})),
            Some(epoch),
            None,
        )
        .unwrap();
        let id = observe_request(&mut handler, &mut peer, methods::PRIVATE_ORDER).await;
        assert_eq!(retired, [1, 2, 3]);
        assert_eq!(id, 4);

        let ack: Value =
            serde_json::from_str(include_str!("../../test_data/spot/ws_subscribe_ack.json"))
                .unwrap();

        for frame in [
            json!({"id": retired[0], "result": {"order_id": "old"}}),
            json!({"id": retired[1], "result": ack["result"]}),
            json!({"id": retired[2], "error": {"code": 11013, "message": "old cancel"}}),
            json!({"id": null, "error": {"code": 11013, "message": "unattributed"}}),
            json!({"error": {"code": -32600, "message": "unattributed"}}),
            json!({"method": "subscription", "params": {"channel": BOOK_CHANNEL, "data": {}}}),
            marker(),
        ] {
            publish(&mut peer, frame).await;
        }

        let (active_epoch, event) = next_event(&mut handler).await;
        assert_marker(event);
        assert_eq!(active_epoch, epoch);
        assert_eq!(handler.pending.len(), 1);
        assert!(handler.pending.contains_key(&id));
        assert!(matches!(
            current.response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(write.gate.lock().is_closed());

        publish(
            &mut peer,
            json!({"id": id, "result": {"order_id": "current"}}),
        )
        .await;
        publish(&mut peer, marker()).await;
        assert_marker(next_event(&mut handler).await.1);
        let result = current.wait(methods::PRIVATE_ORDER, WAIT).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(result.get()).unwrap(),
            json!({"order_id": "current"})
        );
        assert!(handler.pending.is_empty());
        assert!(client.connection_mode().is_active());
        drop(peer);
        client.disconnect().await;
    }

    #[rstest]
    #[case::submit(methods::PRIVATE_ORDER)]
    #[case::modify(methods::PRIVATE_REPLACE)]
    #[case::cancel(methods::PRIVATE_CANCEL)]
    #[tokio::test]
    async fn timeout_before_registration_prevents_dispatch(#[case] method: &'static str) {
        let (mut handler, cmd_tx, _listener, mut peer) = peer_connection().await;
        let client = Arc::clone(handler.client.as_ref().unwrap());
        let epoch = client.connection_epoch();
        handler.authenticated_epoch.store(epoch, Ordering::Release);
        let mut waiter =
            PendingResponse::enqueue(&cmd_tx, method, secret_json(json!({})), Some(epoch), None)
                .unwrap();

        tokio::time::pause();
        let failure = waiter
            .wait(method, Duration::from_secs(1))
            .await
            .unwrap_err();
        tokio::time::resume();

        assert!(
            matches!(failure, RequestFailure::TimeoutNotSent(timed_out) if timed_out == method)
        );
        assert!(
            matches!(DeriveWsError::from(failure), DeriveWsError::Timeout { method: timed_out } if timed_out == method)
        );
        assert!(handler.pending.is_empty());

        let HandlerCommand::Request {
            registration,
            response_tx,
            params,
            ..
        } = handler.cmd_rx.try_recv().unwrap()
        else {
            panic!("expected the queued request");
        };

        assert!(response_tx.is_closed());
        assert!(!registration.register(17));
        handler.dispatch_request(
            method,
            params,
            Some(epoch),
            None,
            &registration,
            response_tx,
        );

        let method = methods::PUBLIC_SUBSCRIBE;
        let mut current = PendingResponse::enqueue(
            &cmd_tx,
            method,
            secret_json(json!({"channels": ["trades.perp.ETH"]})),
            Some(epoch),
            None,
        )
        .unwrap();
        let id = observe_request(&mut handler, &mut peer, method).await;
        publish(
            &mut peer,
            json!({"id": id, "result": {"status": "current"}}),
        )
        .await;
        publish(&mut peer, marker()).await;
        assert_marker(next_event(&mut handler).await.1);

        let result = current.wait(method, WAIT).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(result.get()).unwrap(),
            json!({"status": "current"})
        );
        assert!(handler.pending.is_empty());
        assert_eq!(client.connection_epoch(), epoch);
        drop(peer);
        client.disconnect().await;
    }

    #[rstest]
    #[case::timeout_unclaimed(false, false, None, false)]
    #[case::timeout_claimed(false, true, None, true)]
    #[case::reconnect_unclaimed(true, false, None, false)]
    #[case::reconnect_claimed(true, true, None, true)]
    #[case::reconnect_refused(true, true, Some(SendError::ConnectionChanged), false)]
    #[tokio::test]
    async fn send_claim_decides_unanswered_write_outcome(
        #[case] reconnect: bool,
        #[case] claimed: bool,
        #[case] refusal: Option<SendError>,
        #[case] ambiguous: bool,
        #[values(
            methods::PRIVATE_ORDER,
            methods::PRIVATE_REPLACE,
            methods::PRIVATE_CANCEL
        )]
        method: &'static str,
    ) {
        let (mut handler, cmd_tx, _listener, mut peer) = peer_connection().await;
        let client = Arc::clone(handler.client.as_ref().unwrap());
        let epoch = client.connection_epoch();
        handler.authenticated_epoch.store(epoch, Ordering::Release);

        // Own the send queue to hold the write behind an earlier one
        let (send_tx, mut send_rx) = tokio::sync::mpsc::unbounded_channel();
        let (failure_tx, failure_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.send_tx = Some(send_tx);
        handler.send_failure_rx = failure_rx;

        let mut waiter =
            PendingResponse::enqueue(&cmd_tx, method, secret_json(json!({})), Some(epoch), None)
                .unwrap();
        publish(&mut peer, marker()).await;
        assert_marker(next_event(&mut handler).await.1);
        let command = send_rx.try_recv().unwrap();
        assert_eq!(handler.pending.len(), 1);

        if claimed {
            assert!(command.registration.claim_send());
        }

        if let Some(error) = refusal {
            failure_tx
                .send(SendFailure {
                    id: command.id,
                    token: command.token,
                    error,
                })
                .unwrap();
        }

        let failure = if reconnect {
            handler.restart_send_worker("reconnected").await;
            waiter.wait(method, WAIT).await.unwrap_err()
        } else {
            tokio::time::pause();
            let failure = waiter
                .wait(method, Duration::from_secs(1))
                .await
                .unwrap_err();
            tokio::time::resume();
            failure
        };

        match (reconnect, ambiguous) {
            (false, false) => assert!(
                matches!(failure, RequestFailure::TimeoutNotSent(timed_out) if timed_out == method)
            ),
            (false, true) => assert!(
                matches!(&failure, RequestFailure::WebSocket(error @ DeriveWsError::Timeout { .. }) if is_write_outcome_ambiguous_ws(error))
            ),
            (true, false) => assert!(matches!(
                failure,
                RequestFailure::WebSocket(DeriveWsError::NotConnected)
            )),
            (true, true) => assert!(
                matches!(&failure, RequestFailure::WebSocket(error @ DeriveWsError::Transport(_)) if is_write_outcome_ambiguous_ws(error))
            ),
        }

        // Releasing the held queue must not write a request that was reported as local
        let (send_tx, send_rx) = tokio::sync::mpsc::unbounded_channel();
        let (failure_tx, mut failure_rx) = tokio::sync::mpsc::unbounded_channel();
        send_tx.send(command).unwrap();
        drop(send_tx);
        run_send_worker(Arc::clone(&client), send_rx, failure_tx).await;
        assert!(failure_rx.try_recv().is_err());
        client.send_text("next".to_string(), None).await.unwrap();
        let next = tokio::time::timeout(WAIT, peer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(next, Message::text("next"));

        drop(peer);
        client.disconnect().await;
    }

    #[rstest]
    #[case::unclaimed(false)]
    #[case::claimed(true)]
    #[tokio::test]
    async fn handler_exit_reports_whether_send_was_claimed(#[case] claimed: bool) {
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let method = methods::PRIVATE_ORDER;
        let mut waiter =
            PendingResponse::enqueue(&cmd_tx, method, secret_json(json!({})), None, None).unwrap();
        let HandlerCommand::Request { registration, .. } = cmd_rx.try_recv().unwrap() else {
            panic!("expected the queued request");
        };

        if claimed {
            assert!(registration.register(17));
            assert!(registration.claim_send());
        }

        let RequestFailure::WebSocket(error) = waiter.wait(method, WAIT).await.unwrap_err() else {
            panic!("expected a dropped response");
        };

        if claimed {
            assert!(
                matches!(&error, DeriveWsError::RequestCancelled { method: ended } if ended == method)
            );
        } else {
            assert!(matches!(error, DeriveWsError::NotConnected));
        }

        assert_eq!(is_write_outcome_ambiguous_ws(&error), claimed);
        assert!(!registration.claim_send());
    }

    #[rstest]
    #[case::book_ack_wins(methods::PUBLIC_SUBSCRIBE, true)]
    #[case::book_timeout_wins(methods::PUBLIC_SUBSCRIBE, false)]
    #[case::write_rejection_wins(methods::PRIVATE_CANCEL, true)]
    #[case::write_timeout_wins(methods::PRIVATE_CANCEL, false)]
    #[tokio::test]
    async fn request_retirement_arbitrates_raced_reply(
        #[case] method: &'static str,
        #[case] reply_wins: bool,
    ) {
        let (handler, cmd_tx, _listener, mut peer) = peer_connection().await;
        let tracker = BookSyncTracker::default();
        tracker.record_subscription(BOOK_CHANNEL, InstrumentId::from("ETH-USDC.DERIVE"));
        let write = tracker.write(BOOK_CHANNEL).unwrap();
        let mut handler = handler.with_book_sync(Some((tracker, WAIT)));
        let client = handler.client.as_ref().unwrap().clone();
        let epoch = client.connection_epoch();
        handler.authenticated_epoch.store(epoch, Ordering::Release);
        let mut waiter = PendingResponse::enqueue(
            &cmd_tx,
            method,
            secret_json(json!({"channels": [BOOK_CHANNEL]})),
            Some(epoch),
            None,
        )
        .unwrap();
        let id = observe_request(&mut handler, &mut peer, method).await;

        if !reply_wins {
            // Let the handler see the raced reply before processing retirement
            assert!(waiter.close().is_none());
        }

        let ack: Value =
            serde_json::from_str(include_str!("../../test_data/spot/ws_subscribe_ack.json"))
                .unwrap();
        let is_book = method == methods::PUBLIC_SUBSCRIBE;
        let frame = if is_book {
            json!({"id": id, "result": ack["result"]})
        } else {
            json!({"id": id, "error": {"code": 11013, "message": "Invalid order price"}})
        };

        publish(&mut peer, frame).await;
        publish(&mut peer, marker()).await;
        assert_marker(next_event(&mut handler).await.1);
        let result = waiter.timeout(method);

        match (reply_wins, is_book) {
            (true, true) => {
                assert_eq!(
                    serde_json::from_str::<Value>(result.unwrap().get()).unwrap(),
                    ack["result"]
                );
                assert!(!write.gate.lock().is_closed());
            }
            (true, false) => {
                let RequestFailure::WebSocket(error) = result.unwrap_err() else {
                    panic!("expected the published venue rejection");
                };

                assert!(matches!(&error, DeriveWsError::JsonRpc { code: 11013, .. }));
                assert!(!is_write_outcome_ambiguous_ws(&error));
                assert!(write.gate.lock().is_closed());
            }
            (false, _) => {
                let RequestFailure::WebSocket(error) = result.unwrap_err() else {
                    panic!("expected possible transmission");
                };

                assert!(
                    matches!(&error, DeriveWsError::Timeout { method: timed_out } if timed_out == method)
                );
                assert!(is_write_outcome_ambiguous_ws(&error));
                assert!(write.gate.lock().is_closed());
            }
        }

        assert!(handler.pending.is_empty());
        drop(peer);
        client.disconnect().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn book_acknowledgment_is_published_while_gate_is_locked() {
        let (handler, cmd_tx, _listener, mut peer) = peer_connection().await;
        let tracker = BookSyncTracker::default();
        tracker.record_subscription(BOOK_CHANNEL, InstrumentId::from("ETH-USDC.DERIVE"));
        let write = tracker.write(BOOK_CHANNEL).unwrap();
        let mut handler = handler.with_book_sync(Some((tracker, WAIT)));
        let client = Arc::clone(handler.client.as_ref().unwrap());
        let method = methods::PUBLIC_SUBSCRIBE;
        let mut response = PendingResponse::enqueue(
            &cmd_tx,
            method,
            secret_json(json!({"channels": [BOOK_CHANNEL]})),
            Some(client.connection_epoch()),
            Some(write.generation),
        )
        .unwrap();
        let id = observe_request(&mut handler, &mut peer, method).await;
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gate = write.gate.clone();

        let lock = tokio::task::spawn_blocking(move || {
            let locked = gate.lock();
            locked_tx.send(()).unwrap();
            release_rx.recv_timeout(WAIT * 2).unwrap();
            assert!(locked.is_closed());
        });

        tokio::time::timeout(WAIT, locked_rx)
            .await
            .unwrap()
            .unwrap();

        let ack: Value =
            serde_json::from_str(include_str!("../../test_data/spot/ws_subscribe_ack.json"))
                .unwrap();

        let handler_task = tokio::spawn(async move {
            let (_, event) = next_event(&mut handler).await;
            assert_marker(event);
        });

        publish(&mut peer, json!({"id": id, "result": ack["result"]})).await;
        publish(&mut peer, marker()).await;

        let outcome = response.wait(method, WAIT).await;
        release_tx.send(()).unwrap();
        lock.await.unwrap();
        handler_task.await.unwrap();

        assert_eq!(
            serde_json::from_str::<Value>(outcome.unwrap().get()).unwrap(),
            ack["result"],
        );
        assert!(!write.gate.lock().is_closed());
        drop(peer);
        client.disconnect().await;
    }

    #[tokio::test]
    async fn idless_login_error_applies_to_first_and_only_rpc_in_its_epoch() {
        let (mut handler, cmd_tx, listener, mut peer) = peer_connection().await;
        let client = handler.client.as_ref().unwrap().clone();
        let original_epoch = client.connection_epoch();
        let mut abandoned = PendingResponse::enqueue(
            &cmd_tx,
            methods::PUBLIC_LOGIN,
            secret_json(json!({})),
            Some(original_epoch),
            None,
        )
        .unwrap();
        observe_request(&mut handler, &mut peer, methods::PUBLIC_LOGIN).await;
        assert!(abandoned.close().is_none());
        drop(abandoned);
        publish(&mut peer, marker()).await;
        assert_marker(next_event(&mut handler).await.1);
        assert!(handler.pending.is_empty());

        let mut login = PendingResponse::enqueue(
            &cmd_tx,
            methods::PUBLIC_LOGIN,
            secret_json(json!({})),
            Some(original_epoch),
            None,
        )
        .unwrap();
        let id = observe_request(&mut handler, &mut peer, methods::PUBLIC_LOGIN).await;
        let idless = json!({"id": null, "error": {"code": -32600, "message": "Invalid Request"}});
        publish(&mut peer, idless.clone()).await;
        publish(&mut peer, marker()).await;
        assert_marker(next_event(&mut handler).await.1);
        assert!(handler.pending.contains_key(&id));
        assert!(matches!(
            login.response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        assert!(client.request_reconnect());

        let (mut current_peer, (current_epoch, event)) = tokio::time::timeout(WAIT, async {
            tokio::join!(accept_peer(&listener), next_event(&mut handler))
        })
        .await
        .unwrap();

        assert_eq!(current_epoch, original_epoch + 1);
        assert!(matches!(event, DeriveWsMessage::Reconnected));
        assert!(matches!(
            login.wait(methods::PUBLIC_LOGIN, WAIT).await,
            Err(RequestFailure::WebSocket(DeriveWsError::Transport(_)))
        ));
        let mut login = PendingResponse::enqueue(
            &cmd_tx,
            methods::PUBLIC_LOGIN,
            secret_json(json!({})),
            Some(current_epoch),
            None,
        )
        .unwrap();
        let id = observe_request(&mut handler, &mut current_peer, methods::PUBLIC_LOGIN).await;
        handler.handle_uncorrelated_error(
            original_epoch,
            JsonRpcError {
                code: -32700,
                message: "old parse error".to_owned(),
                data: None,
            },
        );

        assert!(handler.pending.contains_key(&id));
        assert!(matches!(
            login.response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        publish(&mut current_peer, idless).await;
        publish(&mut current_peer, marker()).await;
        assert_marker(next_event(&mut handler).await.1);
        let error = login.wait(methods::PUBLIC_LOGIN, WAIT).await.unwrap_err();
        assert!(
            matches!(error, RequestFailure::WebSocket(DeriveWsError::JsonRpc { code: -32600, message, data: None }) if message == "Invalid Request")
        );
        assert!(handler.pending.is_empty());
        drop(current_peer);
        client.disconnect().await;
    }

    #[tokio::test]
    async fn idless_login_error_is_dropped_while_its_transport_is_reconnecting() {
        let (mut handler, cmd_tx, _listener, mut peer) = peer_connection().await;
        let client = Arc::clone(handler.client.as_ref().unwrap());
        let epoch = client.connection_epoch();
        let method = methods::PUBLIC_LOGIN;
        let mut login =
            PendingResponse::enqueue(&cmd_tx, method, secret_json(json!({})), Some(epoch), None)
                .unwrap();
        let id = observe_request(&mut handler, &mut peer, method).await;

        assert!(client.request_reconnect());
        assert_eq!(client.connection_epoch(), epoch);
        assert!(!client.is_active());
        handler.handle_uncorrelated_error(
            epoch,
            JsonRpcError {
                code: -32600,
                message: "late login error".to_owned(),
                data: None,
            },
        );

        assert!(handler.pending.contains_key(&id));
        assert!(matches!(
            login.response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(peer);
        client.disconnect().await;
    }

    #[tokio::test]
    async fn public_request_before_reconnected_sentinel_precludes_idless_login_error() {
        let (mut handler, cmd_tx, listener, _old_peer) = peer_connection().await;
        let client = Arc::clone(handler.client.as_ref().unwrap());
        let original_epoch = client.connection_epoch();

        assert!(client.request_reconnect());
        let mut peer = tokio::time::timeout(WAIT, accept_peer(&listener))
            .await
            .unwrap();
        tokio::time::timeout(WAIT, async {
            while client.connection_epoch() == original_epoch
                || !client.connection_mode().is_active()
            {
                task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let epoch = client.connection_epoch();
        let (response_tx, subscribe_rx) = tokio::sync::oneshot::channel();
        handler.dispatch_request(
            methods::PUBLIC_SUBSCRIBE,
            secret_json(json!({"channels": ["trades.perp.ETH"]})),
            Some(epoch),
            None,
            &RequestRegistration::default(),
            response_tx,
        );
        let subscription = tokio::time::timeout(WAIT, peer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let subscription: Value = serde_json::from_str(subscription.to_text().unwrap()).unwrap();
        assert_eq!(subscription["method"], methods::PUBLIC_SUBSCRIBE);

        let (published_epoch, event) = next_event(&mut handler).await;
        assert_eq!(published_epoch, epoch);
        assert!(matches!(event, DeriveWsMessage::Reconnected));
        assert!(matches!(
            subscribe_rx.await.unwrap(),
            Err(DeriveWsError::Transport(_))
        ));

        let method = methods::PUBLIC_LOGIN;
        let mut login =
            PendingResponse::enqueue(&cmd_tx, method, secret_json(json!({})), Some(epoch), None)
                .unwrap();
        let login_id = observe_request(&mut handler, &mut peer, method).await;
        publish(
            &mut peer,
            json!({"error": {"code": -32600, "message": "late subscription error"}}),
        )
        .await;
        publish(&mut peer, json!({"id": login_id, "result": [42]})).await;
        publish(&mut peer, marker()).await;
        assert_marker(next_event(&mut handler).await.1);

        let result = login.wait(method, WAIT).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(result.get()).unwrap(),
            json!([42])
        );
        assert!(handler.pending.is_empty());
        drop(peer);
        client.disconnect().await;
    }
}
