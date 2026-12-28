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

//! Authenticated multiplexed WebSocket lifecycle and persistent subscription intent.

use std::{
    collections::BTreeMap,
    fmt::Debug,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use nautilus_common::live::dst::time;
use nautilus_core::{string::secret::SecretString, time::get_atomic_clock_realtime};
use nautilus_live::task::TaskGroup;
use nautilus_network::{
    SocketState, SocketStateSink,
    http::create_standard_nautilus_headers,
    mode::ConnectionMode,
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
            disconnect_notify: tokio::sync::Notify::new(),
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
    /// Returns an error if the client is disposed, credentials or signing fail, the connection or
    /// task admission fails, transport loss interrupts initial subscription confirmation, or
    /// retained subscriptions are not restored before the timeout.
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

        // Observe notifications even if the handler runs before the wait is polled
        let ready = self.inner.ready_notify.notified();
        let disconnect = self.inner.disconnect_notify.notified();
        let opening_epoch = if exists {
            None
        } else {
            if !self.tasks.is_open() {
                self.tasks.start_generation()?;
            }

            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let input = sender.clone();
            let state_sink = {
                let sender = sender.clone();
                SocketStateSink::new(move |state| {
                    if state == SocketState::Disconnected {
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

            let ws_client = match result {
                Ok(ws_client) => Arc::new(ws_client),
                Err(e) => {
                    self.inner.auth.fail("Kalshi WebSocket handshake failed");
                    anyhow::bail!(
                        "Kalshi WebSocket connection failed: {}",
                        e.redacted_message()
                    );
                }
            };

            let epoch = ws_client.connection_epoch();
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

                self.tasks.spawn(handler.run(report_disconnect))?;
                state.ws_client = Some(ws_client);
                state.sender = Some(sender.clone());
                let _ = sender.send(HandlerCommand::Reconcile);
            }

            Some(epoch)
        };

        let timeout = Duration::from_secs(self.inner.config.ws_timeout_secs);
        let result = time::timeout(timeout, self.wait_ready(ready, disconnect, opening_epoch))
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "Kalshi WebSocket subscription restoration timed out"
                ))
            });

        if result.is_err() {
            self.stop_locked().await?;
        }

        result
    }

    async fn wait_ready<'a>(
        &'a self,
        ready: tokio::sync::futures::Notified<'a>,
        disconnect: tokio::sync::futures::Notified<'a>,
        opening_epoch: Option<u64>,
    ) -> anyhow::Result<()> {
        tokio::pin!(ready, disconnect);

        if self.is_active() {
            return Ok(());
        }

        loop {
            let disconnected_epoch = tokio::select! {
                biased;
                () = &mut disconnect, if opening_epoch.is_some() => {
                    disconnect.set(self.inner.disconnect_notify.notified());
                    opening_epoch
                }
                () = &mut ready => {
                    ready.set(self.inner.ready_notify.notified());
                    None
                }
            };

            if self.is_active() {
                return Ok(());
            }

            if let Some(epoch) = disconnected_epoch {
                let state = self
                    .inner
                    .state
                    .lock()
                    .expect("client state lock is not poisoned");

                if state.ws_client.as_ref().is_some_and(|ws_client| {
                    matches!(
                        ws_client.connection_mode(),
                        ConnectionMode::Reconnect | ConnectionMode::Closed
                    ) && !self.inner.subscriptions.pending_subscribe().is_empty()
                        && ws_client.connection_epoch() == epoch
                }) {
                    anyhow::bail!("Kalshi WebSocket disconnected before subscription confirmation");
                }
            }
        }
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
    pub disconnect_notify: tokio::sync::Notify,
    pub events: tokio::sync::mpsc::UnboundedSender<KalshiWsEvent>,
}

#[derive(Default)]
pub(super) struct ClientState {
    pub desired: BTreeMap<String, KalshiSubscription>,
    sender: Option<tokio::sync::mpsc::UnboundedSender<HandlerCommand>>,
    ws_client: Option<Arc<WebSocketClient>>,
    disposed: bool,
}

impl ClientState {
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
                config.ws_timeout_secs = 30;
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
                let mut peer = tokio::select! {
                    biased;
                    result = &mut initial => panic!("Connect completed before confirmation: {result:?}"),
                    peer = accept_subscribe() => peer,
                };
                assert!(!client.is_active());
                peer.send(Message::Close(None)).await.unwrap();

                // Hold the replacement at TCP accept while the opening connect future is unpolled
                let (replacement, _) = listener.accept().await.unwrap();
                assert_eq!(
                    initial.await.unwrap_err().to_string(),
                    "Kalshi WebSocket disconnected before subscription confirmation"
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
    }
}
