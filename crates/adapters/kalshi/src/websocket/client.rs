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

//! Authenticated multiplexed WebSocket lifecycle and persistent subscription intent.

use std::{
    collections::BTreeMap,
    fmt::Debug,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Poll,
    time::Duration,
};

use nautilus_common::live::dst::time;
use nautilus_core::{string::secret::SecretString, time::get_atomic_clock_realtime};
use nautilus_live::task::TaskGroup;
use nautilus_network::{
    SocketState, SocketStateSink,
    error::SendError,
    http::create_standard_nautilus_headers,
    websocket::{
        AuthTracker, HeaderProvider, MessageHandler, SubscriptionState, WebSocketClient,
        WebSocketConfig,
    },
};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{
    error::KalshiWsError,
    handler::{HandlerCommand, KalshiWsHandler},
    messages::{KalshiSubscription, KalshiUpdateAction, KalshiWsMessage},
};
use crate::{
    common::{
        consts::{RECONNECT_BASE_BACKOFF, RECONNECT_MAX_BACKOFF, WS_PING_INTERVAL},
        credential::KalshiCredential,
    },
    config::KalshiDataClientConfig,
};

/// Events from one authenticated protocol generation.
#[derive(Clone, Debug, PartialEq)]
pub enum KalshiWsEvent {
    /// All retained subscription intent has authoritative confirmation.
    Ready { generation: u64 },
    /// A decoded frame whose subscription belongs to this generation.
    Message {
        generation: u64,
        message: KalshiWsMessage,
    },
    /// A sanitized protocol, command, or transport failure.
    Error { generation: u64, message: String },
    /// A sequence gap on a book subscription; every book on `sid` needs a snapshot.
    BookSequenceGap { generation: u64, sid: u64 },
    /// A managed snapshot write completed on the current connection, before its replies are forwarded.
    BookSnapshotRequested {
        generation: u64,
        sid: u64,
        id: u64,
        attempt: u64,
    },
}

impl KalshiWsEvent {
    pub(crate) fn generation(&self) -> u64 {
        match self {
            Self::Ready { generation }
            | Self::Message { generation, .. }
            | Self::Error { generation, .. }
            | Self::BookSequenceGap { generation, .. }
            | Self::BookSnapshotRequested { generation, .. } => *generation,
        }
    }
}

/// One multiplexed Predictions connection with reference-counted subscription intent.
///
/// Subscription calls record intent; events report venue confirmation or failure.
/// Intent survives disconnect and stop. Reset clears it, and dispose permanently closes admission.
/// The transport signs each replacement handshake afresh and the handler restores retained intent.
/// The session becomes active again after the venue confirms the restored subscriptions.
/// Clones share lifecycle, subscription intent, and task ownership.
#[derive(Clone)]
pub struct KalshiWebSocketClient {
    inner: Arc<Shared>,
    tasks: Arc<TaskGroup>,
}

impl Debug for KalshiWebSocketClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(KalshiWebSocketClient))
            .field("active", &self.is_active())
            .finish_non_exhaustive()
    }
}

#[allow(
    clippy::missing_panics_doc,
    reason = "client state mutex poisoning is not expected"
)]
impl KalshiWebSocketClient {
    /// Creates a disconnected client and its unbounded event receiver.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration is invalid.
    pub fn new(
        config: KalshiDataClientConfig,
    ) -> anyhow::Result<(Self, tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>)> {
        config.validate()?;
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();

        let inner = Arc::new(Shared {
            config,
            state: Mutex::new(ClientState::default()),
            lifecycle: tokio::sync::Mutex::new(()),
            generation: AtomicU64::new(0),
            subscriptions: SubscriptionState::new('|'),
            auth: AuthTracker::new(),
            ready: AtomicBool::new(false),
            ready_notify: tokio::sync::Notify::new(),
            events,
        });

        Ok((
            Self {
                inner,
                tasks: Arc::new(TaskGroup::new()),
            },
            receiver,
        ))
    }

    /// Connects, authenticates, and waits for retained subscriptions to be confirmed.
    ///
    /// # Errors
    ///
    /// Returns an error if the client is disposed, credentials or signing fail, connection or task
    /// admission fails, or retained subscriptions are not restored before the timeout. If the
    /// transport disconnects before initial confirmation and recovery misses that deadline, the
    /// error identifies the disconnect.
    pub async fn connect(&self) -> anyhow::Result<()> {
        self.connect_inner(false).await
    }

    pub(crate) async fn connect_private(&self) -> anyhow::Result<()> {
        self.connect_inner(true).await
    }

    async fn connect_inner(&self, report_disconnect: bool) -> anyhow::Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;

        let exists = {
            let state = self
                .inner
                .state
                .lock()
                .expect("client state lock is not poisoned");
            anyhow::ensure!(!state.disposed, "Kalshi WebSocket client is disposed");
            state.sender.is_some()
        };

        let startup = if exists {
            None
        } else {
            if !self.tasks.is_open() {
                self.tasks.start_generation()?;
            }

            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let startup = Arc::new(tokio::sync::Notify::new());
            let ws_client = self
                .open_managed_transport(&sender, report_disconnect, &startup)
                .await?;

            ws_client.set_auth_tracker(self.inner.auth.clone(), false);
            self.inner.auth.succeed();
            {
                let mut state = self
                    .inner
                    .state
                    .lock()
                    .expect("client state lock is not poisoned");

                let handler = KalshiWsHandler::new(
                    Arc::clone(&self.inner),
                    Arc::clone(&ws_client),
                    receiver,
                    self.tasks.cancellation_token(),
                );

                state.disconnect_notify = Arc::downgrade(&startup);

                self.tasks.spawn(handler.run(report_disconnect))?;
                state.ws_client = Some(ws_client);
                state.sender = Some(sender.clone());
                let _ = sender.send(HandlerCommand::Reconcile);
            }

            Some(startup)
        };

        let result = self.wait_ready(startup.as_ref()).await;
        if result.is_err() {
            self.stop_locked().await?;
        }

        result
    }

    async fn open_managed_transport(
        &self,
        sender: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        report_disconnect: bool,
        startup: &Arc<tokio::sync::Notify>,
    ) -> anyhow::Result<Arc<WebSocketClient>> {
        let input = sender.clone();
        let startup = Arc::downgrade(startup);
        let subscriptions = self.inner.subscriptions.clone();
        let state_sink = {
            let sender = sender.clone();
            SocketStateSink::new(move |state| {
                if state == SocketState::Disconnected {
                    if let Some(signal) = startup.upgrade()
                        && !subscriptions.pending_subscribe().is_empty()
                    {
                        signal.notify_one();
                    }

                    let _ = sender.send(HandlerCommand::Disconnected { report_disconnect });
                }
            })
        };
        let (config, provider) = managed_connection_config(&self.inner.config)?;
        self.inner.auth.begin();

        let result = WebSocketClient::epoch_builder()
            .config(config)
            .header_provider(provider)
            .epoch_handler(Arc::new(move |epoch, message| {
                let _ = input.send(HandlerCommand::Frame {
                    epoch,
                    received: time::Instant::now(),
                    message,
                });
            }))
            .state_sink(state_sink)
            .connect()
            .await;

        match result {
            Ok(ws_client) => Ok(Arc::new(ws_client)),
            Err(e) => {
                self.inner.auth.fail("Kalshi WebSocket handshake failed");
                anyhow::bail!(
                    "Kalshi WebSocket connection failed: {}",
                    e.redacted_message()
                );
            }
        }
    }

    async fn wait_ready(&self, startup: Option<&Arc<tokio::sync::Notify>>) -> anyhow::Result<()> {
        let timeout = Duration::from_secs(self.inner.config.ws_timeout_secs);
        let deadline = time::Instant::now()
            .checked_add(timeout)
            .map(time::sleep_until);
        let ready = self.inner.ready_notify.notified();
        tokio::pin!(deadline, ready);

        std::future::poll_fn(|cx| {
            let state = self
                .inner
                .state
                .lock()
                .expect("client state lock is not poisoned");

            // Rearm a stale wake while Ready publication is excluded
            while ready.as_mut().poll(cx).is_ready() {
                ready.set(self.inner.ready_notify.notified());
            }

            // A due timer permits a decision, so freeze the cause before choosing the result
            let due = deadline
                .as_mut()
                .as_pin_mut()
                .is_some_and(|timer| timer.poll(cx).is_ready());
            let disconnected = due
                && startup.is_some_and(|signal| {
                    if !state.disconnect_notify.ptr_eq(&Arc::downgrade(signal)) {
                        return false;
                    }

                    let edge = signal.notified();
                    tokio::pin!(edge);
                    edge.as_mut().enable()
                });

            if self.ready_connection_epoch(&state).is_some() {
                return Poll::Ready(Ok(()));
            }

            if !due {
                return Poll::Pending;
            }

            let message = if disconnected {
                "Kalshi WebSocket disconnected before subscription confirmation"
            } else {
                "Kalshi WebSocket subscription restoration timed out"
            };
            Poll::Ready(Err(message))
        })
        .await
        .map_err(anyhow::Error::msg)
    }

    /// Returns whether the authenticated transport and retained subscriptions are ready.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.connection_epoch().is_some()
    }

    pub(crate) fn connection_epoch(&self) -> Option<(u64, u64)> {
        let state = self
            .inner
            .state
            .lock()
            .expect("client state lock is not poisoned");
        self.ready_connection_epoch(&state)
    }

    fn ready_connection_epoch(&self, state: &ClientState) -> Option<(u64, u64)> {
        let ws_client = state.ws_client.as_ref()?;
        let transport_epoch = ws_client.connection_epoch_atomic();
        let epoch = transport_epoch.load(Ordering::Acquire);

        // Replacement clears readiness before publishing authentication for the new epoch
        if !ws_client.is_active()
            || !self.inner.auth.is_authenticated()
            || !self.inner.ready.load(Ordering::Acquire)
        {
            return None;
        }

        let generation = self.inner.generation.load(Ordering::Acquire);
        (ws_client.is_active() && transport_epoch.load(Ordering::Acquire) == epoch)
            .then_some((generation, epoch))
    }

    /// Adds one local reference and records intent, including before connection.
    ///
    /// # Errors
    ///
    /// Returns an error if arguments are invalid, the client is disposed, or the handler is stopped.
    pub fn subscribe(&self, subscription: KalshiSubscription) -> anyhow::Result<()> {
        let subscription = subscription.normalize()?;
        let topic = subscription.topic();
        let mut state = self
            .inner
            .state
            .lock()
            .expect("client state lock is not poisoned");
        anyhow::ensure!(!state.disposed, "Kalshi WebSocket client is disposed");

        if self.inner.subscriptions.add_reference(&topic) {
            self.inner.subscriptions.mark_subscribe(&topic);
            state.desired.insert(topic, subscription);
            self.inner.ready.store(false, Ordering::Release);
            state.notify()?;
        }

        Ok(())
    }

    /// Removes one local reference; the final removal cancels replay intent.
    ///
    /// # Errors
    ///
    /// Returns an error if arguments are invalid or the handler is stopped.
    pub fn unsubscribe(&self, subscription: &KalshiSubscription) -> anyhow::Result<()> {
        let topic = subscription.clone().normalize()?.topic();
        let mut state = self
            .inner
            .state
            .lock()
            .expect("client state lock is not poisoned");

        if self.inner.subscriptions.remove_reference(&topic) {
            self.inner.subscriptions.mark_unsubscribe(&topic);
            state.desired.remove(&topic);
            self.inner.ready.store(false, Ordering::Release);
            state.notify()?;
        }

        Ok(())
    }

    /// Updates the shared subscription identified by its original arguments.
    ///
    /// Adds and deletes change retained replay intent. Snapshot requests are connection-bound.
    /// Removing every explicitly selected market requires unsubscribe instead.
    ///
    /// # Errors
    ///
    /// Returns an error if the client is disposed, the channel or filter change is unsupported,
    /// intent is absent, markets are empty or duplicated, all markets would be deleted, the handler
    /// is stopped, or a snapshot is requested before the connection is ready.
    pub fn update_subscription(
        &self,
        original: &KalshiSubscription,
        action: KalshiUpdateAction,
        markets: Vec<String>,
    ) -> anyhow::Result<()> {
        let original = original.clone().normalize()?;
        let topic = original.topic();
        anyhow::ensure!(
            matches!(
                original.channel,
                super::messages::KalshiChannel::OrderbookDelta
                    | super::messages::KalshiChannel::Ticker
                    | super::messages::KalshiChannel::Fill
                    | super::messages::KalshiChannel::UserOrders
            ),
            "channel does not support market updates"
        );
        anyhow::ensure!(!markets.is_empty(), "market updates require tickers");

        let requested = KalshiSubscription {
            channel: original.channel,
            market_tickers: markets,
        }
        .normalize()?;

        let mut state = self
            .inner
            .state
            .lock()
            .expect("client state lock is not poisoned");
        anyhow::ensure!(!state.disposed, "Kalshi WebSocket client is disposed");
        let subscription = state
            .desired
            .get_mut(&topic)
            .ok_or_else(|| anyhow::anyhow!("subscription intent is absent"))?;

        if action == KalshiUpdateAction::GetSnapshot {
            anyhow::ensure!(
                original.channel == super::messages::KalshiChannel::OrderbookDelta,
                "snapshots require an order-book subscription"
            );
            anyhow::ensure!(
                self.ready_connection_epoch(&state).is_some(),
                "snapshot requires a ready connection"
            );
            let sender = state
                .sender
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("snapshot requires a connected handler"))?;
            sender
                .send(HandlerCommand::Snapshot {
                    topic,
                    markets: requested.market_tickers,
                })
                .map_err(|_| anyhow::anyhow!("Kalshi WebSocket handler stopped"))?;

            return Ok(());
        }

        anyhow::ensure!(
            !subscription.market_tickers.is_empty(),
            "global subscription filters cannot be updated"
        );
        let mut updated = subscription.clone();

        match action {
            KalshiUpdateAction::AddMarkets => {
                updated.market_tickers.extend(requested.market_tickers);
                updated.market_tickers.sort();
                updated.market_tickers.dedup();
            }
            KalshiUpdateAction::DeleteMarkets => updated
                .market_tickers
                .retain(|market| !requested.market_tickers.contains(market)),
            KalshiUpdateAction::GetSnapshot => unreachable!(),
        }

        anyhow::ensure!(
            !updated.market_tickers.is_empty(),
            "unsubscribe to remove all markets"
        );
        *subscription = updated;
        self.inner.subscriptions.mark_failure(&topic);
        self.inner.ready.store(false, Ordering::Release);
        state.notify()
    }

    pub(crate) async fn request_book_snapshot(
        &self,
        subscription: &KalshiSubscription,
        market: String,
        attempt: u64,
        cancel: CancellationToken,
    ) -> Result<(), KalshiWsError> {
        let sender = {
            let state = self
                .inner
                .state
                .lock()
                .expect("client state lock is not poisoned");

            if state.disposed {
                return Err(KalshiWsError::Client(
                    "Kalshi WebSocket client is disposed".into(),
                ));
            }

            state
                .sender
                .clone()
                .ok_or_else(|| KalshiWsError::Client("handler is stopped".into()))?
        };

        let (completed, result) = tokio::sync::oneshot::channel();
        sender
            .send(HandlerCommand::BookSnapshot {
                topic: subscription.topic(),
                markets: vec![market],
                attempt,
                cancel: cancel.clone(),
                completed,
            })
            .map_err(|_| KalshiWsError::Client("handler is stopped".into()))?;

        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(KalshiWsError::Client("snapshot attempt canceled".into())),
            result = result => result.unwrap_or_else(|_| Err(KalshiWsError::Client("snapshot write abandoned".into()))),
        }
    }

    /// Stops the connection and drains owned tasks while retaining subscription intent.
    ///
    /// # Errors
    ///
    /// Returns an error if bounded task teardown fails.
    pub async fn stop(&self) -> anyhow::Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.stop_locked().await
    }

    /// Stops the connection and clears subscription intent and reference counts.
    ///
    /// # Errors
    ///
    /// Returns an error if bounded task teardown fails.
    pub async fn reset(&self) -> anyhow::Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.stop_locked().await?;
        let mut state = self
            .inner
            .state
            .lock()
            .expect("client state lock is not poisoned");
        state.desired.clear();
        self.inner.subscriptions.clear();
        Ok(())
    }

    /// Stops the connection and permanently rejects new connection and subscription requests.
    ///
    /// # Errors
    ///
    /// Returns an error if bounded task teardown fails.
    pub async fn dispose(&self) -> anyhow::Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.inner
            .state
            .lock()
            .expect("client state lock is not poisoned")
            .disposed = true;
        self.stop_locked().await?;
        let mut state = self
            .inner
            .state
            .lock()
            .expect("client state lock is not poisoned");
        state.desired.clear();
        self.inner.subscriptions.clear();
        Ok(())
    }

    async fn stop_locked(&self) -> anyhow::Result<()> {
        let ws_client = {
            let mut state = self
                .inner
                .state
                .lock()
                .expect("client state lock is not poisoned");
            state.sender = None;
            state.disconnect_notify = Weak::new();
            self.inner.ready.store(false, Ordering::Release);
            self.inner.auth.fail("Kalshi WebSocket client stopped");
            state.ws_client.clone()
        };

        self.tasks.begin_shutdown();

        if let Some(ws_client) = ws_client {
            ws_client.disconnect().await;
        }

        self.tasks
            .finish_shutdown(Duration::from_secs(2), Duration::from_secs(2))
            .await?;
        self.inner
            .state
            .lock()
            .expect("client state lock is not poisoned")
            .ws_client = None;
        self.inner.subscriptions.reset_after_reconnect();
        Ok(())
    }
}

pub(super) struct Shared {
    pub config: KalshiDataClientConfig,
    pub state: Mutex<ClientState>,
    lifecycle: tokio::sync::Mutex<()>,
    pub generation: AtomicU64,
    pub subscriptions: SubscriptionState,
    pub auth: AuthTracker,
    pub ready: AtomicBool,
    pub ready_notify: tokio::sync::Notify,
    pub events: tokio::sync::mpsc::UnboundedSender<KalshiWsEvent>,
}

impl Shared {
    pub(super) fn is_desired(&self, topic: &str) -> bool {
        self.state
            .lock()
            .expect("client state lock is not poisoned")
            .desired
            .contains_key(topic)
    }

    pub(super) fn confirm_desired(&self, topic: &str, args: &KalshiSubscription) {
        let desired = self
            .state
            .lock()
            .expect("client state lock is not poisoned")
            .desired
            .get(topic)
            == Some(args);

        if desired {
            self.subscriptions.confirm_subscribe(topic);
        }
    }
}

#[derive(Default)]
pub(super) struct ClientState {
    pub desired: BTreeMap<String, KalshiSubscription>,
    pub(super) disconnect_notify: Weak<tokio::sync::Notify>,
    sender: Option<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>,
    ws_client: Option<Arc<WebSocketClient>>,
    disposed: bool,
}

impl ClientState {
    pub(super) fn request_reconnect(
        &self,
        ws_client: &WebSocketClient,
        send_error: Option<&SendError>,
    ) {
        let Some(signal) = self.disconnect_notify.upgrade() else {
            let _ = ws_client.request_reconnect();
            return;
        };

        if matches!(
            send_error,
            Some(SendError::BrokenPipe(_) | SendError::WriteTimeout)
        ) {
            let _ = ws_client.request_reconnect();
            return;
        }

        // The accepted request publishes its own loss synchronously. Reserve that delivery
        // so a loss from another request can remain available to the startup waiter.
        let edge = signal.notified();
        tokio::pin!(edge);
        let prior = edge.as_mut().enable();
        let accepted = ws_client.request_reconnect();
        let delivered = edge.as_mut().enable();
        if prior || (!accepted && delivered) {
            signal.notify_one();
        }
    }

    fn notify(&self) -> anyhow::Result<()> {
        if let Some(sender) = &self.sender {
            sender
                .send(HandlerCommand::Reconcile)
                .map_err(|_| anyhow::anyhow!("Kalshi WebSocket handler stopped"))?;
        }

        Ok(())
    }
}

/// Opens a raw handler-mode connection with freshly signed static headers.
///
/// This low-level entry point does not manage subscriptions, transparent reconnection, or
/// application recovery.
///
/// # Errors
///
/// Returns an error if configuration, credentials, signing, or connection establishment fails.
pub async fn connect(
    config: &KalshiDataClientConfig,
    message_handler: MessageHandler,
) -> anyhow::Result<WebSocketClient> {
    let transport = connection_config(config)?;
    WebSocketClient::builder()
        .config(transport)
        .message_handler(message_handler)
        .connect()
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Kalshi WebSocket connection failed: {}",
                e.redacted_message()
            )
        })
}

fn connection_config(config: &KalshiDataClientConfig) -> anyhow::Result<WebSocketConfig> {
    let (mut transport, credential, path) = connection_parts(config)?;
    let auth_headers = credential
        .headers(
            get_atomic_clock_realtime().get_time_ms(),
            "GET",
            path.expose_secret(),
        )
        .map_err(|_| {
            anyhow::anyhow!("Kalshi WebSocket connection failed: I/O error: InvalidInput")
        })?;

    transport.headers.extend(
        auth_headers
            .into_iter()
            .map(|(name, value)| (name, value.into_inner())),
    );
    transport.reconnect_max_attempts = Some(0);
    Ok(transport)
}

fn managed_connection_config(
    config: &KalshiDataClientConfig,
) -> anyhow::Result<(WebSocketConfig, HeaderProvider)> {
    let (mut transport, credential, path) = connection_parts(config)?;
    transport.reconnect_max_attempts = None;
    transport.reconnect_delay_initial_ms = Some(RECONNECT_BASE_BACKOFF.as_millis() as u64);
    transport.reconnect_delay_max_ms = Some(RECONNECT_MAX_BACKOFF.as_millis() as u64);
    transport.reconnect_backoff_factor = Some(2.0);
    transport.reconnect_jitter_ms = Some(200);

    let provider: HeaderProvider = Arc::new(move || {
        credential
            .headers(
                get_atomic_clock_realtime().get_time_ms(),
                "GET",
                path.expose_secret(),
            )
            .map_err(|_| "Kalshi WebSocket signing failed")
    });
    Ok((transport, provider))
}

fn connection_parts(
    config: &KalshiDataClientConfig,
) -> anyhow::Result<(WebSocketConfig, KalshiCredential, SecretString)> {
    config.validate()?;
    let credential = KalshiCredential::resolve(
        config.api_key_id.clone(),
        config.private_key.clone(),
        config.environment,
    )?;
    let endpoint = Url::parse(config.ws_url())
        .map_err(|_| anyhow::anyhow!("invalid Kalshi WebSocket endpoint"))?;
    let path = SecretString::from(endpoint.path());
    let endpoint = SecretString::from(String::from(endpoint));

    let transport = WebSocketConfig::builder()
        .url(endpoint.into_inner())
        .headers(create_standard_nautilus_headers())
        .connect_timeout_ms(config.ws_timeout_secs * 1_000)
        .heartbeat_timeout_secs(WS_PING_INTERVAL.as_secs() * 3)
        .maybe_proxy_url(
            config
                .proxy_url
                .as_ref()
                .map(|s| s.expose_secret().to_owned()),
        )
        .backend(config.transport_backend)
        .build()?;
    Ok((transport, credential, path))
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    #[cfg(not(all(feature = "simulation", madsim)))]
    use super::{HeaderProvider, WebSocketConfig};
    use super::{KalshiWebSocketClient, KalshiWsEvent, Shared};
    use crate::config::KalshiDataClientConfig;

    #[cfg(not(all(feature = "simulation", madsim)))]
    pub(in crate::websocket) fn transport_config(
        config: &KalshiDataClientConfig,
    ) -> (WebSocketConfig, HeaderProvider) {
        super::managed_connection_config(config).unwrap()
    }

    pub(in crate::websocket) fn shared(
        config: KalshiDataClientConfig,
    ) -> (
        Arc<Shared>,
        tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
    ) {
        let (client, events) = KalshiWebSocketClient::new(config).unwrap();
        (Arc::clone(&client.inner), events)
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    mod native {
        use std::{sync::Mutex, time::Duration};

        use aws_lc_rs::signature::{ED25519, UnparsedPublicKey};
        use base64::prelude::*;
        use futures_util::{SinkExt, StreamExt};
        use nautilus_core::time::get_atomic_clock_realtime;
        use nautilus_network::{
            RECONNECTED,
            error::SendError,
            http::create_standard_nautilus_headers,
            websocket::{AuthTracker, TransportBackend, WebSocketClient, auth::AuthState},
        };
        use rstest::rstest;
        use tokio::{io::AsyncReadExt, net::TcpListener, task, time};
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        use super::{
            Arc, HeaderProvider, KalshiDataClientConfig, KalshiWebSocketClient, KalshiWsEvent,
        };
        use crate::websocket::{
            client::{connection_config, managed_connection_config},
            handler::{HandlerCommand, KalshiWsHandler},
            messages::{KalshiChannel, KalshiSubscription, KalshiUpdateAction},
        };

        #[allow(dead_code, reason = "shared key fixtures also serve integration tests")]
        mod keys {
            include!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/integration/keys.rs"
            ));
        }

        const PATH: &str = "/custom/ws/v3";
        const SIGNING_ERROR: &str = "Kalshi WebSocket signing failed";
        const ACCESS_HEADERS: [&str; 3] = [
            "KALSHI-ACCESS-KEY",
            "KALSHI-ACCESS-TIMESTAMP",
            "KALSHI-ACCESS-SIGNATURE",
        ];

        fn config(address: std::net::SocketAddr, rsa: bool) -> KalshiDataClientConfig {
            let private_key = if rsa {
                keys::rsa_pkcs8()
            } else {
                keys::ed25519_pkcs8()
            };

            KalshiDataClientConfig {
                api_key_id: Some("!visible~".into()),
                private_key: Some(private_key.into()),
                base_url_ws: Some(format!("ws://{address}/custom/extra/../ws/v3").into()),
                ws_timeout_secs: 7,
                ..Default::default()
            }
        }

        #[rstest]
        #[case::rsa(true)]
        #[case::ed25519(false)]
        fn managed_config_uses_fresh_headers_and_bounded_backoff(#[case] rsa: bool) {
            let address = ([127, 0, 0, 1], 1234).into();
            let mut config = config(address, rsa);
            config.proxy_url = Some("http://127.0.0.1:8080".into());
            let (transport, provider) = managed_connection_config(&config).unwrap();
            assert_eq!(transport.url, format!("ws://{address}{PATH}"));
            assert_eq!(
                transport.proxy_url.as_deref(),
                Some("http://127.0.0.1:8080")
            );
            assert_eq!(transport.backend, TransportBackend::Sockudo);
            assert_eq!(transport.headers, create_standard_nautilus_headers());
            assert_eq!(transport.connect_timeout_ms, Some(7_000));
            assert_eq!(transport.heartbeat_timeout_secs, Some(30));
            assert_eq!(transport.heartbeat_interval_secs, None);
            assert_eq!(transport.heartbeat_payload, None);
            assert_eq!(transport.idle_timeout_ms, None);
            assert_eq!(transport.reconnect_max_attempts, None);
            assert_eq!(transport.reconnect_delay_initial_ms, Some(250));
            assert_eq!(transport.reconnect_delay_max_ms, Some(5_000));
            assert_eq!(transport.reconnect_backoff_factor, Some(2.0));
            assert_eq!(transport.reconnect_jitter_ms, Some(200));

            let clock = get_atomic_clock_realtime();
            for _ in 0..2 {
                let before = clock.get_time_ms();
                let batch = provider().unwrap();
                assert_eq!(
                    batch
                        .iter()
                        .map(|(name, _)| name.as_str())
                        .collect::<Vec<_>>(),
                    ACCESS_HEADERS
                );
                assert!(batch[0].1.expose_secret() == "!visible~");
                let timestamp = batch[1].1.expose_secret().parse::<u64>().unwrap();
                assert!((before..=clock.get_time_ms()).contains(&timestamp));
                assert!(
                    !BASE64_STANDARD
                        .decode(batch[2].1.expose_secret())
                        .unwrap()
                        .is_empty()
                );
            }

            let raw = connection_config(&config).unwrap();
            let mut expected = create_standard_nautilus_headers()
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>();
            expected.extend(ACCESS_HEADERS.map(String::from));
            assert_eq!(
                raw.headers
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(raw.reconnect_max_attempts, Some(0));
            assert_eq!(raw.reconnect_delay_initial_ms, None);
            assert_eq!(raw.reconnect_delay_max_ms, None);
            assert_eq!(raw.reconnect_backoff_factor, None);
            assert_eq!(raw.reconnect_jitter_ms, None);

            for invalid in ["", "has space", "line\r\nbreak", "\x7f", "\u{e9}"] {
                config.api_key_id = Some(invalid.into());
                assert!(managed_connection_config(&config).is_err());
            }
        }

        #[tokio::test]
        async fn managed_signing_failure_leaves_no_session() {
            time::timeout(Duration::from_secs(10), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let mut config = config(address, false);
                config.base_url_ws = Some(format!("ws://{address}//bad").into());
                let (_, provider) = managed_connection_config(&config).unwrap();
                assert_eq!(provider().unwrap_err(), SIGNING_ERROR);

                let (client, mut events) = KalshiWebSocketClient::new(config).unwrap();
                let (result, ()) = tokio::join!(client.connect(), async {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
                });
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "Kalshi WebSocket connection failed: handshake failed"
                );
                assert!(!client.inner.auth.is_authenticated());
                assert_eq!(client.inner.auth.auth_state(), AuthState::Failed);
                assert!(!client.is_active());
                assert!(events.try_recv().is_err());
                assert!(client.tasks.is_empty());
                let state = client.inner.state.lock().unwrap();
                assert!(state.sender.is_none());
                assert!(state.ws_client.is_none());
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn managed_provider_error_backs_off_without_upgrade_bytes() {
            time::timeout(Duration::from_secs(15), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let mut config = config(address, false);
                let (transport, good) = managed_connection_config(&config).unwrap();
                config.base_url_ws = Some(format!("ws://{address}//bad").into());
                let (_, bad) = managed_connection_config(&config).unwrap();
                let calls = Arc::new(Mutex::new(Vec::new()));
                let observed = Arc::clone(&calls);
                let provider: HeaderProvider = Arc::new(move || {
                    let mut calls = observed.lock().unwrap();
                    let started = time::Instant::now();
                    let result = match calls.len() {
                        0 | 3 => good(),
                        1 | 2 => bad(),
                        _ => panic!("unexpected signing attempt"),
                    };
                    calls.push((started, result.as_ref().err().copied()));
                    result
                });
                let (notified, mut notifications) = tokio::sync::mpsc::unbounded_channel();
                let builder = WebSocketClient::epoch_builder()
                    .config(transport)
                    .header_provider(provider)
                    .epoch_handler(Arc::new(move |epoch, message| {
                        if message.as_text() == Some(RECONNECTED) {
                            notified.send(epoch).unwrap();
                        }
                    }));
                let (client, mut initial) = tokio::join!(builder.connect(), async {
                    let (stream, _) = listener.accept().await.unwrap();
                    accept_async(stream).await.unwrap()
                });
                let client = client.unwrap();
                let auth = AuthTracker::new();
                client.set_auth_tracker(auth.clone(), false);
                auth.succeed();
                let clock = get_atomic_clock_realtime();
                let now = clock.get_time_ms();
                while clock.get_time_ms() <= now {
                    task::yield_now().await;
                }
                let earliest = clock.get_time_ms();
                initial.send(Message::Close(None)).await.unwrap();

                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
                }

                let (replacement, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 2048];
                let request = loop {
                    let count = replacement.peek(&mut buffer).await.unwrap();
                    assert!(count > 0);
                    let request = std::str::from_utf8(&buffer[..count]).unwrap();
                    if request.contains("\r\n\r\n") {
                        break request;
                    }
                    task::yield_now().await;
                };
                assert_eq!(request.lines().next(), Some("GET /custom/ws/v3 HTTP/1.1"));
                let header = |name: &str| {
                    request
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(": ")?;
                            key.eq_ignore_ascii_case(name).then_some(value)
                        })
                        .unwrap()
                };
                let timestamp = header(ACCESS_HEADERS[1]).parse::<u64>().unwrap();
                assert!((earliest..=clock.get_time_ms()).contains(&timestamp));
                let signature = BASE64_STANDARD.decode(header(ACCESS_HEADERS[2])).unwrap();
                let public = include_bytes!("../../test_data/auth_ed25519_public.der");
                UnparsedPublicKey::new(&ED25519, &public[public.len() - 32..])
                    .verify(format!("{timestamp}GET{PATH}").as_bytes(), &signature)
                    .unwrap();
                {
                    let calls = calls.lock().unwrap();
                    assert_eq!(calls.len(), 4);
                    assert_eq!(calls[1].1, Some(SIGNING_ERROR));
                    assert_eq!(calls[2].1, Some(SIGNING_ERROR));
                    assert!(calls[3].0 - calls[2].0 >= Duration::from_millis(250));
                }
                assert_eq!(client.connection_epoch(), 0);
                assert!(!auth.is_authenticated());
                assert!(notifications.try_recv().is_err());
                let _replacement = accept_async(replacement).await.unwrap();
                assert_eq!(notifications.recv().await, Some(1));
                assert_eq!(client.connection_epoch(), 1);
                assert!(notifications.try_recv().is_err());
                assert!(!auth.is_authenticated());
                client.disconnect().await;
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn managed_shutdown_releases_transport_and_handler() {
            time::timeout(Duration::from_secs(10), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let config = config(listener.local_addr().unwrap(), false);
                let (client, _events) = KalshiWebSocketClient::new(config).unwrap();
                let (result, _peer) = tokio::join!(client.connect(), async {
                    let (stream, _) = listener.accept().await.unwrap();
                    accept_async(stream).await.unwrap()
                });
                result.unwrap();

                let transport = Arc::clone(
                    client
                        .inner
                        .state
                        .lock()
                        .unwrap()
                        .ws_client
                        .as_ref()
                        .unwrap(),
                );
                let weak_transport = Arc::downgrade(&transport);
                client.stop().await.unwrap();
                assert!(transport.is_disconnected());
                {
                    let state = client.inner.state.lock().unwrap();
                    assert!(state.sender.is_none());
                    assert!(state.ws_client.is_none());
                }
                assert!(client.tasks.is_empty());
                drop(transport);
                assert!(weak_transport.upgrade().is_none());
            })
            .await
            .unwrap();
        }

        #[rstest]
        #[case::data(false)]
        #[case::private(true)]
        #[tokio::test]
        async fn managed_disconnect_before_subscription_confirmation(#[case] private: bool) {
            time::timeout(Duration::from_secs(10), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut config = config(listener.local_addr().unwrap(), false);
                config.ws_timeout_secs = 2;
                let (client, mut events) = KalshiWebSocketClient::new(config).unwrap();
                client
                    .subscribe(KalshiSubscription {
                        channel: KalshiChannel::OrderbookDelta,
                        market_tickers: vec!["MARKET-A".into()],
                    })
                    .unwrap();

                let frames: serde_json::Value =
                    serde_json::from_str(include_str!("../../test_data/websocket.json")).unwrap();
                let subscribe = frames["book_subscribe"].as_str().unwrap();
                let subscribed = frames["book_subscribed"].as_str().unwrap();
                let connect = || async {
                    if private {
                        client.connect_private().await
                    } else {
                        client.connect().await
                    }
                };
                let accept_subscribe = || async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut socket = accept_async(stream).await.unwrap();
                    let command = socket.next().await.unwrap().unwrap();
                    assert_eq!(command.to_text().unwrap(), subscribe);
                    socket
                };

                let initial = connect();
                tokio::pin!(initial);
                let started = time::Instant::now();
                let mut peer = tokio::select! {
                    biased;
                    result = &mut initial => panic!("Connect completed before confirmation: {result:?}"),
                    peer = accept_subscribe() => peer,
                };
                assert!(!client.is_active());
                peer.send(Message::Close(None)).await.unwrap();

                // Hold the replacement at TCP accept while the opening connect future is unpolled
                let (replacement, _) = listener.accept().await.unwrap();
                assert!(
                    futures_util::poll!(&mut initial).is_pending(),
                    "Connect completed while the replacement handshake was held"
                );
                assert_startup_reconnecting(&client);
                assert_eq!(
                    initial.await.unwrap_err().to_string(),
                    "Kalshi WebSocket disconnected before subscription confirmation"
                );
                assert!(
                    started.elapsed() >= Duration::from_secs(2),
                    "Connect failed before the readiness deadline"
                );
                assert!(!client.is_active());
                assert!(!client.inner.auth.is_authenticated());
                assert_eq!(client.inner.auth.auth_state(), AuthState::Failed);
                assert!(client.tasks.is_empty());
                {
                    let state = client.inner.state.lock().unwrap();
                    assert!(state.sender.is_none());
                    assert!(state.ws_client.is_none());
                }
                assert!(events.try_recv().is_err());
                drop(replacement);

                let (result, _peer) = tokio::join!(connect(), async {
                    let mut peer = accept_subscribe().await;
                    peer.send(Message::Text(subscribed.into())).await.unwrap();
                    peer
                });
                result.unwrap();
                assert_eq!(
                    events.try_recv().unwrap(),
                    KalshiWsEvent::Message {
                        generation: 1,
                        message: serde_json::from_str(subscribed).unwrap(),
                    }
                );
                assert_eq!(
                    events.try_recv().unwrap(),
                    KalshiWsEvent::Ready { generation: 1 }
                );
                assert!(client.is_active());
                assert!(events.try_recv().is_err());
                client.stop().await.unwrap();
            })
            .await
            .expect("Startup disconnect test exceeded its 10-second guard");
        }

        #[rstest]
        #[case::data_subscribe(false, false)]
        #[case::data_update(false, true)]
        #[case::private_subscribe(true, false)]
        #[case::private_update(true, true)]
        #[tokio::test]
        async fn managed_recovery_after_ready(#[case] private: bool, #[case] update: bool) {
            time::timeout(Duration::from_secs(10), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut config = config(listener.local_addr().unwrap(), false);
                config.ws_timeout_secs = 30;
                let (client, mut events) = KalshiWebSocketClient::new(config).unwrap();

                let book = KalshiSubscription {
                    channel: KalshiChannel::OrderbookDelta,
                    market_tickers: vec!["MARKET-A".into()],
                };
                client.subscribe(book.clone()).unwrap();

                let frames: serde_json::Value =
                    serde_json::from_str(include_str!("../../test_data/websocket.json")).unwrap();
                let frame = |name: &str| frames[name].as_str().unwrap();
                let message = |generation, name| KalshiWsEvent::Message {
                    generation,
                    message: serde_json::from_str(frame(name)).unwrap(),
                };
                let initial = async {
                    if private {
                        client.connect_private().await
                    } else {
                        client.connect().await
                    }
                };
                tokio::pin!(initial);

                let mut peer = tokio::select! {
                    biased;
                    result = &mut initial => panic!("Connect completed before confirmation: {result:?}"),
                    peer = async {
                        let (stream, _) = listener.accept().await.unwrap();
                        let mut socket = accept_async(stream).await.unwrap();
                        let command = socket.next().await.unwrap().unwrap();
                        assert_eq!(command.to_text().unwrap(), frame("book_subscribe"));
                        socket
                    } => peer,
                };

                // Leave the original connect unpolled so its readiness notification stays pending
                peer.send(Message::text(frame("book_subscribed")))
                    .await
                    .unwrap();
                assert_eq!(events.recv().await.unwrap(), message(0, "book_subscribed"));
                assert_eq!(events.recv().await.unwrap(), KalshiWsEvent::Ready { generation: 0 });
                assert!(client.is_active());

                let (second_command, replay_command) = if update {
                    client
                        .update_subscription(
                            &book,
                            KalshiUpdateAction::AddMarkets,
                            vec!["MARKET-C".into()],
                        )
                        .unwrap();
                    ("add_market", "replay_updated_filter")
                } else {
                    client
                        .subscribe(KalshiSubscription {
                            channel: KalshiChannel::Ticker,
                            market_tickers: vec!["MARKET-B".into()],
                        })
                        .unwrap();
                    ("ticker_subscribe", "book_resubscribe_3")
                };

                let command = peer.next().await.unwrap().unwrap();
                assert_eq!(command.to_text().unwrap(), frame(second_command));
                peer.send(Message::text(frame("overflow"))).await.unwrap();
                assert_eq!(
                    events.recv().await.unwrap(),
                    KalshiWsEvent::Error {
                        generation: 0,
                        message: "Kalshi WebSocket protocol error 25".into(),
                    }
                );
                assert_eq!(events.recv().await.unwrap(), message(0, "overflow"));

                let (replacement, _) = listener.accept().await.unwrap();
                assert!(!client.is_active());
                let replay = async {
                    let mut socket = accept_async(replacement).await?;
                    let command = socket
                        .next()
                        .await
                        .ok_or_else(|| anyhow::anyhow!("Replacement closed before book replay"))??;
                    assert_eq!(command.to_text().unwrap(), frame(replay_command));

                    if !update {
                        socket
                            .send(Message::text(frame("book_resubscribed_3")))
                            .await?;
                        let command = socket.next().await.ok_or_else(|| {
                            anyhow::anyhow!("Replacement closed before ticker replay")
                        })??;
                        assert_eq!(command.to_text().unwrap(), frame("ticker_replay"));
                    }

                    Ok::<_, anyhow::Error>(socket)
                };

                let replay_result = tokio::select! {
                    biased;
                    result = &mut initial => panic!("Connect completed before replay confirmation: {result:?}"),
                    replacement = replay => replacement,
                };

                let mut replacement = match replay_result {
                    Ok(socket) => socket,
                    Err(e) => {
                        let result = initial.await;
                        panic!("Replacement handshake or replay failed: {e}, original connect: {result:?}");
                    }
                };

                let final_ack = if update {
                    "book_resubscribed_3"
                } else {
                    assert_eq!(events.recv().await.unwrap(), message(1, "book_resubscribed_3"));
                    "ticker_replayed"
                };

                assert!(futures_util::poll!(&mut initial).is_pending());
                assert!(!client.is_active());
                assert!(events.try_recv().is_err());
                replacement
                    .send(Message::text(frame(final_ack)))
                    .await
                    .unwrap();

                initial.await.unwrap();
                assert_eq!(events.recv().await.unwrap(), message(1, final_ack));
                assert_eq!(events.recv().await.unwrap(), KalshiWsEvent::Ready { generation: 1 });
                assert!(client.is_active());
                assert!(events.try_recv().is_err());
                client.stop().await.unwrap();
            })
            .await
            .expect("Startup recovery test exceeded its 10-second guard");
        }

        fn assert_startup_reconnecting(client: &KalshiWebSocketClient) {
            let state = client.inner.state.lock().unwrap();
            assert!(
                state.sender.is_some(),
                "Connect started teardown while the replacement handshake was held"
            );
            let transport = state
                .ws_client
                .as_ref()
                .expect("Startup transport detached");
            assert_eq!(transport.connection_epoch(), 0);
            assert!(transport.is_reconnecting());
        }

        #[rstest]
        #[case::data(false, false)]
        #[case::private(true, false)]
        #[case::installed_before_poll(false, true)]
        #[tokio::test]
        async fn managed_peer_drop_recovers_before_confirmation(
            #[case] private: bool,
            #[case] installed_before_poll: bool,
        ) {
            time::timeout(Duration::from_secs(15), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut config = config(listener.local_addr().unwrap(), false);
                config.ws_timeout_secs = 5;
                let (client, mut events) = KalshiWebSocketClient::new(config).unwrap();
                client
                    .subscribe(KalshiSubscription {
                        channel: KalshiChannel::OrderbookDelta,
                        market_tickers: vec!["MARKET-A".into()],
                    })
                    .unwrap();

                let frames: serde_json::Value =
                    serde_json::from_str(include_str!("../../test_data/websocket.json")).unwrap();
                let frame = |name: &str| frames[name].as_str().unwrap();
                let initial = async {
                    if private {
                        client.connect_private().await
                    } else {
                        client.connect().await
                    }
                };
                tokio::pin!(initial);
                let accept_subscribe = || async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut socket = accept_async(stream).await.unwrap();
                    let command = socket.next().await.unwrap().unwrap();
                    assert_eq!(command.to_text().unwrap(), frame("book_subscribe"));
                    socket
                };
                let mut peer = tokio::select! {
                    biased;
                    result = &mut initial => panic!("Connect completed before confirmation: {result:?}"),
                    peer = accept_subscribe() => peer,
                };
                peer.send(Message::Close(None)).await.unwrap();
                let (replacement, _) = listener.accept().await.unwrap();

                let replay = async {
                    let mut socket = accept_async(replacement).await?;
                    let command = socket
                        .next()
                        .await
                        .ok_or_else(|| anyhow::anyhow!("Replacement closed before book replay"))??;
                    assert_eq!(command.to_text().unwrap(), frame("replay_after_rejection"));
                    Ok::<_, anyhow::Error>(socket)
                };
                let mut replacement = if installed_before_poll {
                    replay.await.unwrap()
                } else {
                    assert!(
                        futures_util::poll!(&mut initial).is_pending(),
                        "Connect completed while the replacement handshake was held"
                    );
                    assert_startup_reconnecting(&client);
                    tokio::select! {
                        biased;
                        result = &mut initial => panic!("Connect completed before replay confirmation: {result:?}"),
                        result = replay => result.expect("Replacement handshake or replay failed"),
                    }
                };

                {
                    let state = client.inner.state.lock().unwrap();
                    assert_eq!(state.ws_client.as_ref().unwrap().connection_epoch(), 1);
                }
                assert!(!client.is_active());
                assert!(events.try_recv().is_err());
                assert!(futures_util::poll!(&mut initial).is_pending());
                replacement
                    .send(Message::text(frame("ack_after_rejection")))
                    .await
                    .unwrap();

                initial.await.unwrap();
                assert_eq!(
                    events.recv().await.unwrap(),
                    KalshiWsEvent::Message {
                        generation: 1,
                        message: serde_json::from_str(frame("ack_after_rejection")).unwrap(),
                    }
                );
                assert_eq!(events.recv().await.unwrap(), KalshiWsEvent::Ready { generation: 1 });
                assert!(client.is_active());
                assert!(events.try_recv().is_err());
                client.stop().await.unwrap();
                assert!(client.tasks.is_empty());

                if installed_before_poll {
                    let retry = client.connect();
                    tokio::pin!(retry);
                    let mut peer = tokio::select! {
                        biased;
                        result = &mut retry => panic!("Fresh connect completed before confirmation: {result:?}"),
                        peer = accept_subscribe() => peer,
                    };
                    peer.send(Message::text(frame("limit_27"))).await.unwrap();
                    assert_eq!(
                        events.recv().await.unwrap(),
                        KalshiWsEvent::Error {
                            generation: 2,
                            message: "Kalshi WebSocket protocol error 27".into(),
                        }
                    );
                    assert_eq!(
                        events.recv().await.unwrap(),
                        KalshiWsEvent::Message {
                            generation: 2,
                            message: serde_json::from_str(frame("limit_27")).unwrap(),
                        }
                    );
                    assert_eq!(
                        retry.await.unwrap_err().to_string(),
                        "Kalshi WebSocket subscription restoration timed out"
                    );
                    assert!(!client.is_active());
                    assert!(client.tasks.is_empty());
                    let state = client.inner.state.lock().unwrap();
                    assert!(state.sender.is_none());
                    assert!(state.ws_client.is_none());
                    assert!(events.try_recv().is_err());
                }
            })
            .await
            .expect("Peer drop recovery test exceeded its 15-second guard");
        }

        async fn open_startup_test_transport(
            client: &KalshiWebSocketClient,
            listener: &TcpListener,
            sender: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
            report_disconnect: bool,
            startup: &Arc<tokio::sync::Notify>,
        ) -> (
            Arc<WebSocketClient>,
            tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        ) {
            let (transport, peer) = tokio::join!(
                client.open_managed_transport(sender, report_disconnect, startup),
                async {
                    let (stream, _) = listener.accept().await.unwrap();
                    accept_async(stream).await.unwrap()
                },
            );
            let transport = transport.unwrap();
            transport.set_auth_tracker(client.inner.auth.clone(), false);
            client.inner.auth.succeed();
            {
                let mut state = client.inner.state.lock().unwrap();
                state.ws_client = Some(Arc::clone(&transport));
                state.sender = Some(sender.clone());
                state.disconnect_notify = Arc::downgrade(startup);
            }
            assert_eq!(transport.connection_epoch(), 0);
            (transport, peer)
        }

        fn startup_frames() -> serde_json::Value {
            serde_json::from_str(include_str!("../../test_data/websocket.json")).unwrap()
        }

        fn retain_book(client: &KalshiWebSocketClient) {
            client
                .subscribe(KalshiSubscription {
                    channel: KalshiChannel::OrderbookDelta,
                    market_tickers: vec!["MARKET-A".into()],
                })
                .unwrap();
        }

        #[rstest]
        #[case::before_first_timeout(false, false)]
        #[case::partway_timeout(true, false)]
        #[case::before_first_recovers(false, true)]
        #[case::partway_recovers(true, true)]
        #[tokio::test(flavor = "current_thread")]
        async fn managed_drop_during_subscribe_writes(
            #[case] partway: bool,
            #[case] recovers: bool,
        ) {
            time::timeout(Duration::from_secs(15), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut config = config(listener.local_addr().unwrap(), false);
                config.ws_timeout_secs = if recovers { 5 } else { 2 };
                let (client, mut events) = KalshiWebSocketClient::new(config).unwrap();
                retain_book(&client);
                client
                    .subscribe(KalshiSubscription {
                        channel: KalshiChannel::Ticker,
                        market_tickers: vec!["MARKET-B".into()],
                    })
                    .unwrap();
                let frames = startup_frames();
                let frame = |name: &str| frames[name].as_str().unwrap();
                let report_disconnect = recovers;
                let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
                let startup = Arc::new(tokio::sync::Notify::new());
                let (transport, mut peer) =
                    open_startup_test_transport(&client, &listener, &sender, report_disconnect, &startup).await;
                let initial = client.wait_ready(Some(&startup));
                tokio::pin!(initial);

                let handler = KalshiWsHandler::new(
                    Arc::clone(&client.inner),
                    Arc::clone(&transport),
                    receiver,
                    client.tasks.cancellation_token(),
                );
                sender.send(HandlerCommand::Reconcile).unwrap();
                let handler = handler.run(report_disconnect);
                tokio::pin!(handler);

                let started = if partway {
                    let started = time::Instant::now();
                    assert!(futures_util::poll!(&mut initial).is_pending());
                    // Poll once so the handler awaits the writer response for the first command
                    assert!(futures_util::poll!(&mut handler).is_pending());
                    let command = peer.next().await.unwrap().unwrap();
                    assert_eq!(command.to_text().unwrap(), frame("book_subscribe"));
                    Some(started)
                } else {
                    None
                };

                peer.send(Message::Close(None)).await.unwrap();
                let (replacement, _) = listener.accept().await.unwrap();
                assert_startup_reconnecting(&client);
                let started = if let Some(started) = started {
                    started
                } else {
                    let started = time::Instant::now();
                    assert!(futures_util::poll!(&mut initial).is_pending());
                    started
                };
                assert!(futures_util::poll!(&mut handler).is_pending());

                if recovers {
                    let confirm = async {
                        let mut socket = accept_async(replacement).await.unwrap();
                        let (book, ticker, book_ack, ticker_ack) = if partway {
                            ("book_resubscribe_3", "ticker_replay", "book_resubscribed_3", "ticker_replayed")
                        } else {
                            ("book_subscribe", "ticker_subscribe", "book_subscribed", "ticker_subscribed")
                        };

                        for name in [book, ticker] {
                            let command = socket.next().await.unwrap().unwrap();
                            assert_eq!(command.to_text().unwrap(), frame(name));
                        }
                        assert_eq!(transport.connection_epoch(), 1);
                        socket.send(Message::text(frame(book_ack))).await.unwrap();
                        assert_eq!(
                            events.recv().await.unwrap(),
                            KalshiWsEvent::Message {
                                generation: 1,
                                message: serde_json::from_str(frame(book_ack)).unwrap(),
                            }
                        );
                        (socket, ticker_ack)
                    };
                    let (mut replacement, ticker_ack) = tokio::select! {
                        biased;
                        () = &mut handler => panic!("Handler exited during replay"),
                        result = &mut initial => panic!("Startup wait completed before both confirmations: {result:?}"),
                        confirmed = confirm => confirmed,
                    };
                    assert!(futures_util::poll!(&mut initial).is_pending());
                    assert!(!client.is_active());
                    assert!(events.try_recv().is_err());
                    replacement.send(Message::text(frame(ticker_ack))).await.unwrap();

                    let result = tokio::select! {
                        biased;
                        () = &mut handler => panic!("Handler exited during replay confirmation"),
                        result = &mut initial => result,
                    };
                    result.unwrap();
                    assert_eq!(
                        events.recv().await.unwrap(),
                        KalshiWsEvent::Message {
                            generation: 1,
                            message: serde_json::from_str(frame(ticker_ack)).unwrap(),
                        }
                    );
                    assert_eq!(events.recv().await.unwrap(), KalshiWsEvent::Ready { generation: 1 });
                    assert!(client.is_active());
                    assert!(events.try_recv().is_err());
                    let (result, ()) = tokio::join!(client.stop(), &mut handler);
                    result.unwrap();
                } else {
                    let result = tokio::select! {
                        biased;
                        result = &mut initial => result,
                        () = &mut handler => panic!("Handler exited while the replacement handshake was held"),
                    };
                    let elapsed = started.elapsed();
                    let error = result.unwrap_err().to_string();
                    let (stop_result, ()) = tokio::join!(client.stop(), &mut handler);
                    stop_result.unwrap();
                    drop(replacement);

                    if let Ok(event) = events.try_recv() {
                        assert!(partway, "Unexpected event before the first write: {event:?}");
                        assert_eq!(
                            event,
                            KalshiWsEvent::Error {
                                generation: 0,
                                message: "Kalshi WebSocket command send failed".into(),
                            }
                        );
                    }
                    assert!(elapsed >= Duration::from_secs(2));
                    assert_eq!(
                        error,
                        "Kalshi WebSocket disconnected before subscription confirmation"
                    );
                }

                assert!(transport.is_disconnected());
                assert!(!client.is_active());
                let state = client.inner.state.lock().unwrap();
                assert!(state.sender.is_none());
                assert!(state.ws_client.is_none());
                assert!(events.try_recv().is_err());
            })
            .await
            .expect("Subscribe write test exceeded its 15-second guard");
        }

        async fn accept_startup_subscribe(
            stream: tokio::net::TcpStream,
            expected: &str,
        ) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
            let mut peer = accept_async(stream).await.unwrap();
            let command = peer.next().await.unwrap().unwrap();
            assert_eq!(command.to_text().unwrap(), expected);
            peer
        }

        fn assert_startup_stopped(
            client: &KalshiWebSocketClient,
            events: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        ) {
            assert!(!client.is_active());
            assert!(client.tasks.is_empty());
            let state = client.inner.state.lock().unwrap();
            assert!(state.sender.is_none());
            assert!(state.ws_client.is_none());
            assert!(events.try_recv().is_err());
        }

        #[derive(Clone, Copy)]
        enum StartupTimeout {
            UnconfirmedReplacement,
            HandlerOnly,
            PeerThenHandler,
            HandlerThenPeer,
        }

        #[rstest]
        #[case::unconfirmed_replacement(StartupTimeout::UnconfirmedReplacement)]
        #[case::handler_only(StartupTimeout::HandlerOnly)]
        #[case::peer_then_handler(StartupTimeout::PeerThenHandler)]
        #[case::handler_then_peer(StartupTimeout::HandlerThenPeer)]
        #[tokio::test]
        async fn managed_startup_timeout_cause(#[case] cause: StartupTimeout) {
            time::timeout(Duration::from_secs(15), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut config = config(listener.local_addr().unwrap(), false);
                config.ws_timeout_secs = 3;
                let (client, mut events) = KalshiWebSocketClient::new(config).unwrap();
                retain_book(&client);
                let frames = startup_frames();
                let frame = |name: &str| frames[name].as_str().unwrap();
                let initial = client.connect();
                tokio::pin!(initial);
                let mut peer = tokio::select! {
                    biased;
                    result = &mut initial => panic!("Connect completed before confirmation: {result:?}"),
                    peer = async {
                        let (stream, _) = listener.accept().await.unwrap();
                        accept_startup_subscribe(stream, frame("book_subscribe")).await
                    } => peer,
                };

                let reject = |id| {
                    let mut message: serde_json::Value = serde_json::from_str(frame("overflow")).unwrap();
                    message.as_object_mut().unwrap().remove("sid");
                    message["id"] = serde_json::json!(id);
                    message
                };
                let opening_rejection = matches!(cause, StartupTimeout::HandlerOnly | StartupTimeout::HandlerThenPeer);
                if opening_rejection {
                    let overflow = reject(1);
                    peer.send(Message::text(overflow.to_string())).await.unwrap();
                    assert_startup_overflow(&mut events, 0, overflow).await;
                } else {
                    peer.send(Message::Close(None)).await.unwrap();
                }

                let (replacement, _) = listener.accept().await.unwrap();
                let mut upgraded = None;
                let mut held = None;
                if matches!(cause, StartupTimeout::HandlerOnly) {
                    held = Some(replacement);
                } else {
                    let mut replacement =
                        accept_startup_subscribe(replacement, frame("replay_after_rejection")).await;
                    {
                        let state = client.inner.state.lock().unwrap();
                        assert_eq!(state.ws_client.as_ref().unwrap().connection_epoch(), 1);
                    }

                    match cause {
                        StartupTimeout::UnconfirmedReplacement => (),
                        StartupTimeout::HandlerThenPeer => {
                            replacement.send(Message::Close(None)).await.unwrap();
                            held = Some(listener.accept().await.unwrap().0);
                        }
                        StartupTimeout::PeerThenHandler => {
                            let overflow = reject(2);
                            replacement.send(Message::text(overflow.to_string())).await.unwrap();
                            assert_startup_overflow(&mut events, 1, overflow).await;
                            held = Some(listener.accept().await.unwrap().0);
                        }
                        StartupTimeout::HandlerOnly => unreachable!(),
                    }
                    upgraded = Some(replacement);
                }
                assert!(!client.is_active());
                let expected = if matches!(cause, StartupTimeout::HandlerOnly) {
                    "Kalshi WebSocket subscription restoration timed out"
                } else {
                    "Kalshi WebSocket disconnected before subscription confirmation"
                };
                assert_eq!(initial.await.unwrap_err().to_string(), expected);
                assert_startup_stopped(&client, &mut events);
                drop((peer, upgraded, held));
            })
            .await
            .expect("Startup timeout cause test exceeded its 15-second guard");
        }

        async fn assert_startup_overflow(
            events: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
            generation: u64,
            message: serde_json::Value,
        ) {
            assert_eq!(
                events.recv().await.unwrap(),
                KalshiWsEvent::Error {
                    generation,
                    message: "Kalshi WebSocket protocol error 25".into(),
                }
            );
            assert_eq!(
                events.recv().await.unwrap(),
                KalshiWsEvent::Message {
                    generation,
                    message: serde_json::from_value(message).unwrap(),
                }
            );
        }

        #[tokio::test]
        async fn managed_first_ready_ends_startup_attribution() {
            time::timeout(Duration::from_secs(15), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut config = config(listener.local_addr().unwrap(), false);
                config.ws_timeout_secs = 5;
                let (client, mut events) = KalshiWebSocketClient::new(config).unwrap();
                retain_book(&client);
                let frames = startup_frames();
                let frame = |name: &str| frames[name].as_str().unwrap();
                let initial = client.connect_private();
                tokio::pin!(initial);
                let mut peer = tokio::select! {
                    biased;
                    result = &mut initial => panic!("Connect completed before confirmation: {result:?}"),
                    peer = async {
                        let (stream, _) = listener.accept().await.unwrap();
                        accept_startup_subscribe(stream, frame("book_subscribe")).await
                    } => peer,
                };
                peer.send(Message::Close(None)).await.unwrap();
                let (replacement, _) = listener.accept().await.unwrap();
                let mut replacement =
                    accept_startup_subscribe(replacement, frame("replay_after_rejection")).await;
                let ack = frame("ack_after_rejection");
                replacement.send(Message::text(ack)).await.unwrap();
                assert_eq!(
                    events.recv().await.unwrap(),
                    KalshiWsEvent::Message {
                        generation: 1,
                        message: serde_json::from_str(ack).unwrap(),
                    }
                );
                assert_eq!(events.recv().await.unwrap(), KalshiWsEvent::Ready { generation: 1 });
                assert!(client.is_active());
                replacement.send(Message::Close(None)).await.unwrap();
                assert_eq!(
                    events.recv().await.unwrap(),
                    KalshiWsEvent::Error {
                        generation: 1,
                        message: "Kalshi WebSocket transport disconnected".into(),
                    }
                );
                let (held, _) = listener.accept().await.unwrap();
                assert!(!client.is_active());
                assert!(futures_util::poll!(&mut initial).is_pending());
                assert_eq!(
                    initial.await.unwrap_err().to_string(),
                    "Kalshi WebSocket subscription restoration timed out"
                );
                assert_startup_stopped(&client, &mut events);
                drop(held);
            })
            .await
            .expect("First Ready attribution test exceeded its 15-second guard");
        }

        #[tokio::test(flavor = "current_thread", start_paused = true)]
        async fn managed_startup_deadline_survives_disconnect() {
            let mut config = config(([127, 0, 0, 1], 1).into(), false);
            config.ws_timeout_secs = 2;
            let (client, _events) = KalshiWebSocketClient::new(config).unwrap();
            retain_book(&client);
            let startup = Arc::new(tokio::sync::Notify::new());
            client.inner.state.lock().unwrap().disconnect_notify = Arc::downgrade(&startup);
            let initial = client.wait_ready(Some(&startup));
            tokio::pin!(initial);

            assert!(futures_util::poll!(&mut initial).is_pending());
            time::advance(Duration::from_secs(1)).await;
            startup.notify_one();
            assert!(futures_util::poll!(&mut initial).is_pending());
            time::advance(Duration::from_millis(999)).await;
            assert!(futures_util::poll!(&mut initial).is_pending());
            time::advance(Duration::from_millis(2)).await;
            assert_eq!(
                time::timeout(Duration::from_millis(10), &mut initial)
                    .await
                    .expect("Startup wait missed its original deadline")
                    .unwrap_err()
                    .to_string(),
                "Kalshi WebSocket disconnected before subscription confirmation"
            );
        }

        #[rstest]
        #[case::broken_pipe(SendError::BrokenPipe("synthetic write result".into()), true)]
        #[case::write_timeout(SendError::WriteTimeout, true)]
        #[case::buffer_full(SendError::BufferFull, false)]
        #[tokio::test]
        async fn managed_startup_write_error_attribution(
            #[case] send_error: SendError,
            #[case] disconnect: bool,
        ) {
            time::timeout(Duration::from_secs(10), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut config = config(listener.local_addr().unwrap(), false);
                config.ws_timeout_secs = 1;
                let (client, mut events) = KalshiWebSocketClient::new(config).unwrap();
                retain_book(&client);
                let startup = Arc::new(tokio::sync::Notify::new());
                let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                let (transport, _peer) =
                    open_startup_test_transport(&client, &listener, &sender, false, &startup).await;
                assert!(transport.is_active());
                let initial = client.wait_ready(Some(&startup));
                tokio::pin!(initial);
                assert!(futures_util::poll!(&mut initial).is_pending());
                client
                    .inner
                    .state
                    .lock()
                    .unwrap()
                    .request_reconnect(&transport, Some(&send_error));
                let (held, _) = listener.accept().await.unwrap();
                assert_startup_reconnecting(&client);
                let expected = if disconnect {
                    "Kalshi WebSocket disconnected before subscription confirmation"
                } else {
                    "Kalshi WebSocket subscription restoration timed out"
                };
                assert_eq!(initial.await.unwrap_err().to_string(), expected);
                client.stop().await.unwrap();
                assert!(transport.is_disconnected());
                assert_startup_stopped(&client, &mut events);
                assert!(matches!(
                    receiver.try_recv().unwrap(),
                    HandlerCommand::Disconnected {
                        report_disconnect: false
                    }
                ));

                while let Ok(command) = receiver.try_recv() {
                    // Shutdown can enqueue one more transport notification
                    assert!(matches!(
                        command,
                        HandlerCommand::Disconnected {
                            report_disconnect: false
                        }
                    ));
                }
                drop(held);
            })
            .await
            .expect("Write error attribution test exceeded its 10-second guard");
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum StartupDeadlineOrder {
            ExpiryBeforeFirstReady,
            FirstReadyBeforeExpiry,
            SilentExpiryBeforeLoss,
        }

        struct DeadlineWake(tokio::sync::Notify);

        impl std::task::Wake for DeadlineWake {
            fn wake(self: Arc<Self>) {
                self.0.notify_one();
            }
        }

        #[rstest]
        #[case::expiry_before_first_ready(StartupDeadlineOrder::ExpiryBeforeFirstReady)]
        #[case::first_ready_before_expiry(StartupDeadlineOrder::FirstReadyBeforeExpiry)]
        #[case::silent_expiry_before_loss(StartupDeadlineOrder::SilentExpiryBeforeLoss)]
        #[tokio::test(flavor = "current_thread")]
        async fn managed_startup_deadline_order(#[case] order: StartupDeadlineOrder) {
            time::timeout(Duration::from_secs(15), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut config = config(listener.local_addr().unwrap(), false);
                config.ws_timeout_secs = 2;
                let (client, mut events) = KalshiWebSocketClient::new(config).unwrap();
                retain_book(&client);
                let frames = startup_frames();
                let frame = |name: &str| frames[name].as_str().unwrap();
                let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                let startup = Arc::new(tokio::sync::Notify::new());
                let (transport, mut peer) =
                    open_startup_test_transport(&client, &listener, &sender, false, &startup).await;
                let (handler, mut receiver) =
                    if order == StartupDeadlineOrder::SilentExpiryBeforeLoss {
                        assert!(receiver.try_recv().is_err());
                        assert_eq!(transport.connection_epoch(), 0);
                        (None, Some(receiver))
                    } else {
                        peer.send(Message::Close(None)).await.unwrap();
                        let disconnected = receiver.recv().await.unwrap();
                        assert!(matches!(
                            &disconnected,
                            HandlerCommand::Disconnected {
                                report_disconnect: false
                            }
                        ));
                        eprintln!("Opening loss published");
                        let (replacement, _) = listener.accept().await.unwrap();
                        peer = accept_async(replacement).await.unwrap();
                        let reconnected = receiver.recv().await.unwrap();
                        assert!(matches!(
                            &reconnected,
                            HandlerCommand::Frame {
                                epoch: 1,
                                message: nautilus_network::Message::Text(text),
                                ..
                            } if text.as_ref() == RECONNECTED.as_bytes()
                        ));
                        sender.send(HandlerCommand::Reconcile).unwrap();
                        sender.send(disconnected).unwrap();
                        sender.send(reconnected).unwrap();
                        assert_eq!(transport.connection_epoch(), 1);
                        let handler = KalshiWsHandler::new(
                            Arc::clone(&client.inner),
                            Arc::clone(&transport),
                            receiver,
                            client.tasks.cancellation_token(),
                        );
                        (Some(handler.run(false)), None)
                    };
                assert!(transport.is_active());
                assert!(!client.inner.subscriptions.pending_subscribe().is_empty());
                assert!(!client.is_active());
                assert!(events.try_recv().is_err());

                let initial = client.wait_ready(Some(&startup));
                tokio::pin!(initial, handler);
                let wake = Arc::new(DeadlineWake(tokio::sync::Notify::new()));
                let waker = std::task::Waker::from(Arc::clone(&wake));
                let started = time::Instant::now();
                {
                    let mut context = std::task::Context::from_waker(&waker);
                    assert!(initial.as_mut().poll(&mut context).is_pending());
                }
                wake.0.notified().await;
                assert!(started.elapsed() >= Duration::from_secs(2));
                assert!(!client.is_active());
                assert!(events.try_recv().is_err());
                eprintln!("Readiness alarm woke the waiter");

                let before_ready = if order == StartupDeadlineOrder::FirstReadyBeforeExpiry {
                    None
                } else {
                    let result = initial.as_mut().await;
                    assert!(
                        result.is_err(),
                        "Wait completed successfully before confirmation"
                    );
                    eprintln!("Readiness waiter completed before the late action");
                    Some(result)
                };
                let outcome = if let Some(mut handler) = handler.as_mut().as_pin_mut() {
                    let confirm = async {
                        let command = peer.next().await.unwrap().unwrap();
                        assert_eq!(command.to_text().unwrap(), frame("book_subscribe"));
                        let ack = frame("book_subscribed");
                        peer.send(Message::text(ack)).await.unwrap();
                        assert_eq!(
                            events.recv().await.unwrap(),
                            KalshiWsEvent::Message {
                                generation: 1,
                                message: serde_json::from_str(ack).unwrap(),
                            }
                        );
                        assert_eq!(
                            events.recv().await.unwrap(),
                            KalshiWsEvent::Ready { generation: 1 }
                        );
                        assert_eq!(transport.connection_epoch(), 1);
                        assert!(client.is_active());
                        assert!(events.try_recv().is_err());
                    };
                    tokio::select! {
                        biased;
                        () = &mut handler => panic!("Handler exited during replay confirmation"),
                        () = confirm => {}
                    }
                    eprintln!("First Ready published at generation 1");
                    let result = if let Some(result) = before_ready {
                        result
                    } else {
                        let result = initial.as_mut().await;
                        eprintln!("Readiness waiter completed after first Ready");
                        result
                    };
                    let (stopped, ()) = tokio::join!(client.stop(), &mut handler);
                    stopped.unwrap();
                    result
                } else {
                    peer.send(Message::Close(None)).await.unwrap();
                    let disconnected = receiver.as_mut().unwrap().recv().await.unwrap();
                    assert!(matches!(
                        disconnected,
                        HandlerCommand::Disconnected {
                            report_disconnect: false
                        }
                    ));
                    assert!(!client.inner.subscriptions.pending_subscribe().is_empty());
                    eprintln!("First loss published after the waiter completed");
                    let result = before_ready.unwrap();
                    client.stop().await.unwrap();
                    result
                };

                assert!(transport.is_disconnected());
                assert_startup_stopped(&client, &mut events);

                match order {
                    StartupDeadlineOrder::ExpiryBeforeFirstReady => assert_eq!(
                        outcome.unwrap_err().to_string(),
                        "Kalshi WebSocket disconnected before subscription confirmation"
                    ),
                    StartupDeadlineOrder::FirstReadyBeforeExpiry => outcome.unwrap(),
                    StartupDeadlineOrder::SilentExpiryBeforeLoss => assert_eq!(
                        outcome.unwrap_err().to_string(),
                        "Kalshi WebSocket subscription restoration timed out"
                    ),
                }
            })
            .await
            .expect("Startup deadline ordering test exceeded its 15-second guard");
        }
    }
}
