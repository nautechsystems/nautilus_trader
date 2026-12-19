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

//! Connection lifecycle and task coordination for [`WebSocketClient`].
//!
//! # Execution model
//!
//! Handler mode runs a controller, reader, and writer task, plus an optional heartbeat task. The
//! reader dispatches frames, the writer serializes all sink access, and the controller drives
//! reconnect and shutdown from the shared [`ConnectionMode`]. Stream mode omits the managed
//! reader task and automatic reconnect.
//!
//! A read failure ends the reader and wakes the controller; a write failure requests reconnect and
//! also wakes it. The controller establishes a replacement transport with exponential backoff,
//! hands its sink to the writer, replaces the reader, then publishes the reconnect notification.
//! Terminal disconnect and close states stop all tasks instead of starting another reconnect.
//!
//! # Reconnect ordering
//!
//! An accepted reconnect request first transitions to `Reconnect` and invalidates registered
//! authentication. The controller may establish the replacement while the synchronous loss
//! callback runs, but cannot restore `Active` until loss publication completes. A reconnect through
//! [`WebSocketReconnectHandle`] releases its controller request fence before invoking the callback,
//! so dropping the client can terminate controller work even if the callback blocks. Terminal
//! states always take precedence.
//!
//! # Send semantics
//!
//! Ordinary sends return after entering the writer channel. Failed ordinary writes and ordinary
//! messages encountered during reconnect enter a FIFO buffer for replay on an active replacement
//! connection. While that replay is pending, ordinary sends also enter the buffer and queue behind
//! it instead of reaching the replacement sink early. Registered authentication state can hold or
//! discard that replay before it reaches the sink. Control frames are never buffered, so a pong
//! sent while replay waits still writes to the replacement sink directly.
//! [`WebSocketConfig::writer_capacity`] bounds ordinary messages across the channel, in-flight
//! writes, and replay. Full capacity rejects a send with [`SendError::BufferFull`] before
//! enqueueing. Ownership-bound sends and control traffic use a separate bounded allowance so
//! authentication can unblock replay.
//!
//! Ownership-bound sends wait for the writer result, require the expected connection epoch, and
//! never enter the reconnect buffer. The writer advances the epoch only when it installs a
//! replacement sink, so inbound attribution and bound sends share one transport ownership boundary.

use std::{
    collections::VecDeque,
    fmt::{Debug, Display},
    future::Future,
    pin::pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderName, HeaderValue};
use nautilus_core::string::secret::REDACTED;
use nautilus_cryptography::providers::install_cryptographic_provider;
#[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
use nautilus_cryptography::tls::create_tls_config;
use parking_lot::RwLock;
#[cfg(feature = "transport-sockudo")]
use sockudo_ws::{
    Config as SockudoConfig, Http1, Role, Stream as SockudoStream,
    WebSocketStream as SockudoWebSocketStream,
};
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, handshake::client::Request, stream::Mode,
};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

#[cfg(not(feature = "turmoil"))]
use super::proxy::{ProxyTarget, WsTarget, tunnel_via_proxy};
use super::{
    auth::{AuthState, AuthTracker},
    config::{InitialConnectRetryPolicy, TransportBackend, WebSocketConfig},
    consts::{
        CONNECTION_STATE_CHECK_INTERVAL_MS, GRACEFUL_SHUTDOWN_DELAY_MS,
        GRACEFUL_SHUTDOWN_TIMEOUT_SECS,
    },
    frame::FrameStream,
    types::{
        CloseHandler, EpochMessageHandler, EpochPingHandler, MessageHandler, MessageReader,
        MessageWriter, PingHandler, WebSocketHeaderProvider, WebSocketHeaderProviderError,
        WriterCommand,
    },
};
#[cfg(feature = "transport-sockudo")]
use crate::net::TcpStream;
#[cfg(feature = "transport-sockudo")]
use crate::transport::sockudo::{
    PrefixedIo, SockudoTransport, client_handshake_with_headers, validate_extra_headers,
};
use crate::{
    RECONNECTED, SocketState, SocketStateSink,
    backoff::{
        ExponentialBackoff, RECONNECT_STABILITY_THRESHOLD, ReconnectThrottle, wait_reconnect_delay,
    },
    dst,
    error::{SendError, is_connection_drop_io_error},
    logging::{log_task_aborted, log_task_started, log_task_stopped},
    mode::{
        ConnectionMode, ControllerLifecycle, ReadSessionFence, ReconnectOutcome,
        ReconnectRequestOutcome,
    },
    ratelimiter::{BurstCapacityError, RateLimiter, clock::MonotonicClock, quota::Quota},
    retry::{RetryConfig, RetryError, RetryManager},
    transport::{
        BoxedWsTransport, CloseFrame, Message, RESERVED_UPGRADE_HEADERS, TransportError,
        error::retryable_status, tungstenite::TungsteniteTransport,
    },
    writer::{DEFAULT_WRITER_CAPACITY, WriterReceiver, WriterSender},
};

const WRITE_TIMEOUT_SECS: u64 = 5;
const CONTROLLER_FALLBACK_INTERVAL_MS: u64 = 100;
const INITIAL_CONNECT_OPERATION: &str = "WebSocket initial connection";

/// The RFC 6455 control-frame payload limit.
const MAX_CONTROL_FRAME_PAYLOAD_BYTES: usize = 125;

/// Owns the transport tasks and reconnect state used by [`WebSocketClient`].
///
/// # Connection ownership
///
/// The client uses one reader and supports concurrent senders. In handler mode, a reader task
/// dispatches incoming messages while a writer task serializes sends received over a channel. The
/// controller owns the connection lifecycle and replaces both transport halves during reconnects.
///
/// Stream mode returns the reader to the caller. The client cannot replace that reader, so stream
/// mode disables automatic reconnection.
///
/// # Heartbeats
///
/// When configured, a dedicated task sends heartbeat messages at the requested interval. Configure
/// the interval below the server's heartbeat deadline. Handler mode can also opt into a heartbeat
/// timeout that reconnects when no frame arrives within a venue-specific duration. The timeout
/// starts with each connection and resets on every inbound frame, including Ping and Pong.
///
/// # Reconnection
///
/// The writer task owns queued sends across reconnects. A successful reconnect installs the
/// replacement writer and starts a reader for the new connection epoch. Depending on the
/// configured authentication gate, buffered sends drain immediately or wait for the new session to
/// authenticate. Failed authentication discards messages that remain buffered.
pub struct WebSocketClientInner {
    config: WebSocketConfig,
    reconnect_headers: ReconnectHeaders,
    header_provider: Option<WebSocketHeaderProvider>,
    handler: Option<IncomingHandler>,
    ping_handler: Option<IncomingPingHandler>,
    close_handler: Option<CloseHandler>,
    read_task: Option<dst::task::JoinHandle<()>>,
    read_fence: Option<ReadSessionFence>,
    write_task: dst::task::JoinHandle<()>,
    writer_tx: WriterSender<WriterCommand>,
    heartbeat_task: Option<dst::task::JoinHandle<()>>,
    connection_mode: Arc<AtomicU8>,
    connection_epoch: Arc<AtomicU64>,
    state_notify: Arc<tokio::sync::Notify>,
    controller_notify: Arc<tokio::sync::Notify>,
    reconnect_published: Arc<AtomicBool>,
    connect_timeout: Duration,
    heartbeat_timeout: Option<Duration>,
    backoff: ExponentialBackoff,
    reconnect_throttle: ReconnectThrottle,
    reconnect_max_attempts: Option<u32>,
    reconnect_attempt_count: u32,
    auth_tracker: Arc<OnceLock<AuthTracker>>,
    reconnect_buffer_waits_for_auth: Arc<AtomicBool>,
    state_sink: Option<SocketStateSink>,
    connection_rate_limit: Option<ConnectionRateLimit>,
}

#[derive(Clone, Debug)]
struct ConnectionRateLimit {
    limiter: Arc<RateLimiter<Ustr, MonotonicClock>>,
    keys: Arc<[Ustr]>,
}

impl ConnectionRateLimit {
    async fn acquire(&self) -> Result<(), TransportError> {
        self.limiter
            .await_keys_ready(Some(&self.keys))
            .await
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e).into())
    }
}

#[derive(Default)]
struct InitialConnectOptions {
    retry_policy: Option<InitialConnectRetryPolicy>,
    cancellation_token: Option<CancellationToken>,
    header_provider: Option<WebSocketHeaderProvider>,
}

struct UpgradeHeaders<'a> {
    base: Vec<(String, String)>,
    provider: Option<&'a WebSocketHeaderProvider>,
}

impl WebSocketClientInner {
    /// Creates an inner WebSocket client with an existing writer.
    ///
    /// This is used for stream mode where the reader is owned by the caller.
    ///
    /// # Errors
    ///
    /// Returns an error if the exponential backoff configuration is invalid.
    #[allow(unknown_lints, reason = "Clippy lint is unavailable on Rust 1.97")]
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "async signature for consistency with connect-based constructors"
    )]
    pub async fn new_with_writer(
        config: WebSocketConfig,
        writer: MessageWriter,
    ) -> Result<Self, TransportError> {
        Self::new_with_writer_and_state_sink(config, writer, None)
    }

    fn new_with_writer_and_state_sink(
        mut config: WebSocketConfig,
        writer: MessageWriter,
        state_sink: Option<SocketStateSink>,
    ) -> Result<Self, TransportError> {
        install_cryptographic_provider();
        validate_honored_writer_settings(&config)?;

        let connection_mode = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let controller_notify = Arc::new(tokio::sync::Notify::new());
        let reconnect_published = Arc::new(AtomicBool::new(true));
        let outcome =
            ConnectionMode::complete_reconnect_with_sink(&connection_mode, state_sink.as_ref());
        debug_assert_eq!(outcome, ReconnectOutcome::Reconnected);

        // Note: We don't spawn a read task here since the reader is handled externally
        let read_task = None;
        let read_fence = None;

        // Stream mode ignores reconnect settings, use harmless defaults
        let backoff = ExponentialBackoff::new(
            Duration::from_secs(2),
            Duration::from_secs(30),
            1.5,
            100,
            true,
        )
        .map_err(|e| {
            TransportError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
        })?;

        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(false));

        let (writer_tx, writer_rx) = crate::writer::channel::<WriterCommand>(
            config.writer_capacity.unwrap_or(DEFAULT_WRITER_CAPACITY),
        );
        let write_task = Self::spawn_write_task(
            Arc::clone(&connection_mode),
            Arc::clone(&controller_notify),
            Arc::clone(&reconnect_published),
            writer,
            writer_rx,
            Arc::clone(&connection_epoch),
            Arc::clone(&auth_tracker),
            Arc::clone(&reconnect_buffer_waits_for_auth),
            state_sink.clone(),
        );

        let heartbeat_task = config.heartbeat_interval_secs.map(|heartbeat_interval| {
            Self::spawn_heartbeat_task(
                Arc::clone(&connection_mode),
                heartbeat_interval,
                config.heartbeat_payload.clone(),
                writer_tx.clone(),
            )
        });

        let reconnect_max_attempts = None; // Stream mode does not reconnect
        let connect_timeout = Duration::from_secs(10);

        let reconnect_headers = ReconnectHeaders::new(std::mem::take(&mut config.headers));

        Ok(Self {
            config,
            reconnect_headers,
            header_provider: None,
            handler: None, // Stream mode has no handler
            ping_handler: None,
            close_handler: None,
            writer_tx,
            connection_mode,
            connection_epoch,
            state_notify,
            controller_notify,
            reconnect_published,
            connect_timeout,
            heartbeat_timeout: None,
            heartbeat_task,
            read_task,
            read_fence,
            write_task,
            backoff,
            reconnect_throttle: ReconnectThrottle::default(),
            reconnect_max_attempts,
            reconnect_attempt_count: 0,
            auth_tracker,
            reconnect_buffer_waits_for_auth,
            state_sink,
            connection_rate_limit: None,
        })
    }

    /// Creates an inner WebSocket client.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The writer capacity is invalid.
    /// - The connection to the server fails.
    /// - The exponential backoff configuration is invalid.
    pub async fn connect_url(
        config: WebSocketConfig,
        message_handler: Option<MessageHandler>,
        ping_handler: Option<PingHandler>,
    ) -> Result<Self, TransportError> {
        Self::connect_url_with_handler(
            config,
            message_handler.map(IncomingHandler::Message),
            ping_handler.map(IncomingPingHandler::Ping),
            None,
            None,
            None,
            InitialConnectOptions::default(),
        )
        .await
    }

    async fn connect_url_with_handler(
        config: WebSocketConfig,
        handler: Option<IncomingHandler>,
        ping_handler: Option<IncomingPingHandler>,
        close_handler: Option<CloseHandler>,
        state_sink: Option<SocketStateSink>,
        connection_rate_limit: Option<ConnectionRateLimit>,
        initial_connect_options: InitialConnectOptions,
    ) -> Result<Self, TransportError> {
        install_cryptographic_provider();

        let is_stream_mode = handler.is_none();

        // Adapters build this config by struct literal, bypassing the builder, so this is the only
        // place the field invariants are enforced for them. Stream mode documents the reconnect and
        // liveness fields as ignored and permits zero for them, so it checks only what it honors.
        if is_stream_mode {
            validate_honored_writer_settings(&config)?;
            validate_honored_inbound_limits(&config)?;
        } else {
            config.validate().map_err(|e| {
                TransportError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
            })?;
        }

        let heartbeat_timeout = config.resolved_heartbeat_timeout().map(Duration::from_secs);
        let frame_activity = (!is_stream_mode && heartbeat_timeout.is_some())
            .then(|| Arc::new(AtomicBool::new(false)));
        let reconnect_max_attempts = config.reconnect_max_attempts;

        // Stream mode documents reconnect_* fields as ignored (callers may pass Some(0))
        let connect_timeout = if is_stream_mode {
            Duration::from_secs(10)
        } else {
            Duration::from_millis(config.connect_timeout_ms.unwrap_or(10_000))
        };

        let backoff = ExponentialBackoff::new(
            Duration::from_millis(config.reconnect_delay_initial_ms.unwrap_or(2_000)),
            Duration::from_millis(config.reconnect_delay_max_ms.unwrap_or(30_000)),
            config.reconnect_backoff_factor.unwrap_or(1.5),
            config.reconnect_jitter_ms.unwrap_or(100),
            true, // immediate-first
        )
        .map_err(|e| {
            TransportError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
        })?;

        let cancellation_token = initial_connect_options
            .cancellation_token
            .unwrap_or_default();
        let header_provider = initial_connect_options.header_provider;
        let retry_policy = initial_connect_options.retry_policy;
        let max_attempts = retry_policy
            .as_ref()
            .map_or(1, |policy| policy.max_attempts.get());
        let retry_manager = RetryManager::new(initial_connect_retry_config(retry_policy.as_ref())?);
        let attempt = AtomicU32::new(0);
        let operation = || {
            attempt.fetch_add(1, Ordering::Relaxed);

            async {
                await_initial_connect_attempt(&cancellation_token, async {
                    if let Some(rate_limit) = &connection_rate_limit {
                        rate_limit.acquire().await?;
                    }

                    // Bound only the dial: the connection rate-limit wait has its own venue timing
                    Self::connect_with_config(
                        &config,
                        UpgradeHeaders {
                            base: config.headers.clone(),
                            provider: header_provider.as_ref(),
                        },
                        frame_activity.clone(),
                        connect_timeout,
                        "connection",
                    )
                    .await
                })
                .await
                .map_err(InitialConnectError)
            }
        };

        let classify = |error: &InitialConnectError| {
            let error = &error.0;
            let retryable = is_retryable_initial_connect_error(error);
            let attempt = attempt.load(Ordering::Relaxed);
            if retryable && attempt < max_attempts && !cancellation_token.is_cancelled() {
                log::warn!(
                    "WebSocket connection attempt {attempt}/{max_attempts} to {REDACTED} failed: {}",
                    error.redacted_message()
                );
            }

            retryable
        };

        let transport = retry_manager
            .invocation(INITIAL_CONNECT_OPERATION, operation, classify, |e| {
                InitialConnectError(initial_connect_retry_error(e))
            })
            .cancellation_token(&cancellation_token)
            .execute()
            .await
            .map_err(|e| e.0)?;

        let attempt = attempt.load(Ordering::Relaxed);
        if attempt > 1 {
            log::info!("WebSocket connection established after {attempt} attempts");
        }

        let (writer, reader) = transport;
        let mut config = config;
        let reconnect_headers = ReconnectHeaders::new(std::mem::take(&mut config.headers));

        let connection_mode = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let controller_notify = Arc::new(tokio::sync::Notify::new());
        let reconnect_published = Arc::new(AtomicBool::new(true));
        let outcome =
            ConnectionMode::complete_reconnect_with_sink(&connection_mode, state_sink.as_ref());
        debug_assert_eq!(outcome, ReconnectOutcome::Reconnected);

        let (read_task, read_fence) = if is_stream_mode {
            (None, None)
        } else {
            let read_fence = ReadSessionFence::new();
            let read_task = Self::spawn_message_handler_task(
                Arc::clone(&connection_mode),
                Arc::clone(&state_notify),
                read_fence.clone(),
                reader,
                0,
                handler.as_ref(),
                ping_handler.as_ref(),
                close_handler.as_ref(),
                state_sink.as_ref(),
                config.idle_timeout_ms,
                heartbeat_timeout,
                frame_activity,
            );
            (Some(read_task), Some(read_fence))
        };

        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(false));

        let (writer_tx, writer_rx) = crate::writer::channel::<WriterCommand>(
            config.writer_capacity.unwrap_or(DEFAULT_WRITER_CAPACITY),
        );
        let write_task = Self::spawn_write_task(
            Arc::clone(&connection_mode),
            Arc::clone(&controller_notify),
            Arc::clone(&reconnect_published),
            writer,
            writer_rx,
            Arc::clone(&connection_epoch),
            Arc::clone(&auth_tracker),
            Arc::clone(&reconnect_buffer_waits_for_auth),
            state_sink.clone(),
        );

        // Optionally spawn a heartbeat task to periodically ping server
        let heartbeat_task = config.heartbeat_interval_secs.map(|heartbeat_secs| {
            Self::spawn_heartbeat_task(
                Arc::clone(&connection_mode),
                heartbeat_secs,
                config.heartbeat_payload.clone(),
                writer_tx.clone(),
            )
        });

        Ok(Self {
            config,
            reconnect_headers,
            header_provider,
            handler,
            ping_handler,
            close_handler,
            read_task,
            read_fence,
            write_task,
            writer_tx,
            heartbeat_task,
            connection_mode,
            connection_epoch,
            state_notify,
            controller_notify,
            reconnect_published,
            connect_timeout,
            heartbeat_timeout,
            backoff,
            reconnect_throttle: ReconnectThrottle::default(),
            reconnect_max_attempts,
            reconnect_attempt_count: 0,
            auth_tracker,
            reconnect_buffer_waits_for_auth,
            state_sink,
            connection_rate_limit,
        })
    }

    /// Connects to the server and returns the split halves of the active transport.
    ///
    /// Dispatches on `backend` to the matching transport implementation. The
    /// [`TransportBackend::Tungstenite`] backend is always available; the
    /// [`TransportBackend::Sockudo`] backend requires the `transport-sockudo`
    /// Cargo feature (enabled by default) and uses a custom HTTP/1.1 handshake
    /// path for upgrade headers.
    ///
    /// When `proxy_url` is `Some`, both backends establish an HTTP `CONNECT`
    /// tunnel through the proxy before performing the WebSocket handshake, and
    /// each keeps its own handshake path over the resulting stream.
    ///
    /// `max_message_size_bytes` and `max_frame_size_bytes` override the selected backend's inbound
    /// caps. `None` passes that backend's current default config.
    ///
    /// # Errors
    ///
    /// Returns an error if the URL is invalid, headers fail to parse, the TCP / TLS layer cannot be
    /// established, the proxy refuses the tunnel, or the WebSocket handshake is rejected by the
    /// peer. Also returns an error if the Sockudo backend is selected without the
    /// `transport-sockudo` feature.
    #[inline]
    pub async fn connect_with_server(
        url: &str,
        headers: Vec<(String, String)>,
        backend: TransportBackend,
        proxy_url: Option<&str>,
        max_message_size_bytes: Option<usize>,
        max_frame_size_bytes: Option<usize>,
    ) -> Result<(MessageWriter, MessageReader), TransportError> {
        Self::connect_with_server_activity(
            url,
            UpgradeHeaders {
                base: headers,
                provider: None,
            },
            backend,
            proxy_url,
            max_message_size_bytes,
            max_frame_size_bytes,
            None,
        )
        .await
    }

    async fn connect_with_config(
        config: &WebSocketConfig,
        headers: UpgradeHeaders<'_>,
        frame_activity: Option<Arc<AtomicBool>>,
        timeout: Duration,
        operation: &str,
    ) -> Result<(MessageWriter, MessageReader), TransportError> {
        dst::time::timeout(
            timeout,
            Box::pin(Self::connect_with_server_activity(
                &config.url,
                headers,
                config.backend,
                config.proxy_url.as_deref(),
                config.max_message_size_bytes,
                config.max_frame_size_bytes,
                frame_activity,
            )),
        )
        .await
        .map_err(|_| {
            TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{operation} timed out after {}s", timeout.as_secs_f64()),
            ))
        })?
    }

    async fn connect_with_server_activity(
        url: &str,
        headers: UpgradeHeaders<'_>,
        backend: TransportBackend,
        proxy_url: Option<&str>,
        max_message_size_bytes: Option<usize>,
        max_frame_size_bytes: Option<usize>,
        frame_activity: Option<Arc<AtomicBool>>,
    ) -> Result<(MessageWriter, MessageReader), TransportError> {
        #[cfg(all(feature = "simulation", madsim))]
        if backend == TransportBackend::Sockudo {
            return Err(TransportError::Other(
                "Sockudo timers are unsupported under simulation; select Tungstenite".into(),
            ));
        }

        #[cfg(all(feature = "simulation", madsim))]
        if proxy_url.is_some() || !url.starts_with("ws://") {
            return Err(TransportError::InvalidUrl(
                "WebSocket simulation requires plaintext ws:// endpoints without a proxy".into(),
            ));
        }

        let limits = InboundConfig {
            max_message_size_bytes,
            max_frame_size_bytes,
            frame_activity,
        };

        match backend {
            TransportBackend::Tungstenite => match proxy_url {
                Some(proxy) => {
                    Box::pin(Self::connect_tungstenite_via_proxy(
                        url, headers, proxy, limits,
                    ))
                    .await
                }
                None => Self::connect_tungstenite(url, headers, limits).await,
            },
            TransportBackend::Sockudo => {
                #[cfg(feature = "transport-sockudo")]
                {
                    match proxy_url {
                        Some(proxy) => {
                            Box::pin(Self::connect_sockudo_via_proxy(url, headers, proxy, limits))
                                .await
                        }
                        None => Self::connect_sockudo(url, headers, limits).await,
                    }
                }

                #[cfg(not(feature = "transport-sockudo"))]
                {
                    Err(TransportError::Other(
                        "sockudo backend selected but the transport-sockudo \
                         Cargo feature is not enabled"
                            .to_string(),
                    ))
                }
            }
        }
    }

    async fn connect_tungstenite(
        url: &str,
        headers: UpgradeHeaders<'_>,
        limits: InboundConfig,
    ) -> Result<(MessageWriter, MessageReader), TransportError> {
        let request = tungstenite_request(url, headers.base)?;
        let mode = tokio_tungstenite::tungstenite::client::uri_mode(request.uri())?;
        let host = request
            .uri()
            .host()
            .ok_or_else(|| TransportError::InvalidUrl("missing hostname".into()))?;
        let port = request
            .uri()
            .port_u16()
            .unwrap_or(if matches!(mode, Mode::Tls) { 443 } else { 80 });
        let address = format!("{host}:{port}");
        let socket = dst::net::TcpStream::connect(address.as_str()).await?;
        #[cfg(not(all(feature = "simulation", madsim)))]
        crate::net::apply_socket_options(&socket);
        let socket = crate::tls::tcp_tls(&request, mode, socket, None).await?;
        Self::finish_tungstenite_handshake(request, socket, headers.provider, limits).await
    }

    /// Connects via an HTTP `CONNECT` proxy and performs the WebSocket
    /// handshake over the resulting tunnel.
    ///
    /// A SOCKS or other unsupported proxy scheme is an error; the client never
    /// falls back to a direct connection. Only available in production builds; the
    /// turmoil simulator does not model arbitrary outbound TCP via a proxy.
    #[inline]
    #[cfg(not(feature = "turmoil"))]
    async fn connect_tungstenite_via_proxy(
        url: &str,
        headers: UpgradeHeaders<'_>,
        proxy_url: &str,
        limits: InboundConfig,
    ) -> Result<(MessageWriter, MessageReader), TransportError> {
        let proxy = ProxyTarget::parse(proxy_url)?;

        let request = tungstenite_request(url, headers.base)?;

        let target = WsTarget::parse(url)?;
        let stream = tunnel_via_proxy(&target, &proxy).await?;

        // `ProxiedStream` implements the IO traits over all four variants, so one
        // instantiation covers every tunnel shape. The future is boxed because
        // `client_async` produces a large state machine.
        Box::pin(Self::finish_tungstenite_handshake(
            request,
            stream,
            headers.provider,
            limits,
        ))
        .await
    }

    /// Turmoil simulator variant: HTTP `CONNECT` tunneling is not supported
    /// under the simulator so any proxy URL is rejected up front.
    #[inline]
    #[cfg(feature = "turmoil")]
    #[allow(unknown_lints, reason = "Clippy lint is unavailable on Rust 1.97")]
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "signature mirrors the production variant; both are awaited in the dispatcher"
    )]
    async fn connect_tungstenite_via_proxy(
        _url: &str,
        _headers: UpgradeHeaders<'_>,
        _proxy_url: &str,
        _limits: InboundConfig,
    ) -> Result<(MessageWriter, MessageReader), TransportError> {
        Err(TransportError::Other(
            "proxy_url is not supported under the turmoil simulator".to_string(),
        ))
    }

    async fn finish_tungstenite_handshake<S>(
        mut request: Request,
        stream: S,
        provider: Option<&WebSocketHeaderProvider>,
        limits: InboundConfig,
    ) -> Result<(MessageWriter, MessageReader), TransportError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let stream = FrameStream::new(stream, limits.frame_activity.clone());

        if let Some(provider) = provider {
            for (name, value) in resolve_provider_headers(provider)? {
                if let Some(name) = name {
                    request
                        .headers_mut()
                        .try_insert(name, value)
                        .map_err(|_| invalid_provider_headers())?;
                }
            }
        }
        let (ws, _) = tokio_tungstenite::client_async_with_config(
            request,
            stream,
            tungstenite_protocol_config(&limits),
        )
        .await?;
        let transport: BoxedWsTransport = Box::pin(TungsteniteTransport::new(ws));
        Ok(transport.split())
    }

    /// Connects with the server using the sockudo-ws backend.
    ///
    /// Uses a local HTTP/1.1 handshake path so error logging and stream
    /// construction stay in our hands regardless of header count.
    ///
    /// Under the turmoil simulator, only plaintext `ws://` is supported (the
    /// simulator does not model TLS), so a `wss://` URL returns
    /// [`TransportError::Tls`] up front.
    #[inline]
    #[cfg(feature = "transport-sockudo")]
    async fn connect_sockudo(
        url: &str,
        headers: UpgradeHeaders<'_>,
        limits: InboundConfig,
    ) -> Result<(MessageWriter, MessageReader), TransportError> {
        let target = SockudoTarget::parse(url)?;
        validate_extra_headers(&headers.base).map_err(TransportError::from)?;

        #[cfg(feature = "turmoil")]
        if target.is_tls {
            return Err(TransportError::Tls(
                "wss:// is not supported under the turmoil simulator; use ws://".to_string(),
            ));
        }

        let tcp_stream = TcpStream::connect((target.host.as_str(), target.port))
            .await
            .map_err(TransportError::Io)?;

        crate::net::apply_socket_options(&tcp_stream);

        #[cfg(not(feature = "turmoil"))]
        if target.is_tls {
            let connector = TlsConnector::from(create_tls_config());
            let domain = rustls::pki_types::ServerName::try_from(target.host.clone())
                .map_err(|e| TransportError::Tls(format!("Invalid DNS name: {e}")))?;
            let tls_stream = connector
                .connect(domain, tcp_stream)
                .await
                .map_err(TransportError::Io)?;
            return Self::finish_sockudo_handshake(tls_stream, &target, headers, limits).await;
        }

        Self::finish_sockudo_handshake(tcp_stream, &target, headers, limits).await
    }

    /// Connects via an HTTP `CONNECT` proxy and performs the sockudo WebSocket
    /// handshake over the resulting tunnel.
    ///
    /// A SOCKS or other unsupported proxy scheme is an error, matching the
    /// Tungstenite path.
    #[inline]
    #[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
    async fn connect_sockudo_via_proxy(
        url: &str,
        headers: UpgradeHeaders<'_>,
        proxy_url: &str,
        limits: InboundConfig,
    ) -> Result<(MessageWriter, MessageReader), TransportError> {
        let proxy = ProxyTarget::parse(proxy_url)?;

        let target = SockudoTarget::parse(url)?;
        validate_extra_headers(&headers.base).map_err(TransportError::from)?;

        // `tunnel_via_proxy` establishes upstream TLS inside the tunnel when the
        // target is `wss://`, so the handshake below runs over the finished stream
        // regardless of which of the four tunnel shapes it returned.
        let ws_target = WsTarget::parse(url)?;
        let stream = tunnel_via_proxy(&ws_target, &proxy).await?;

        Self::finish_sockudo_handshake(stream, &target, headers, limits).await
    }

    /// Turmoil simulator variant: HTTP `CONNECT` tunneling is not modeled under
    /// the simulator so any proxy URL is rejected up front.
    #[inline]
    #[cfg(all(feature = "transport-sockudo", feature = "turmoil"))]
    #[allow(unknown_lints, reason = "Clippy lint is unavailable on Rust 1.97")]
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "signature mirrors the production variant; both are awaited in the dispatcher"
    )]
    async fn connect_sockudo_via_proxy(
        _url: &str,
        _headers: UpgradeHeaders<'_>,
        _proxy_url: &str,
        _limits: InboundConfig,
    ) -> Result<(MessageWriter, MessageReader), TransportError> {
        Err(TransportError::Other(
            "proxy_url is not supported under the turmoil simulator".to_string(),
        ))
    }

    #[cfg(feature = "transport-sockudo")]
    async fn finish_sockudo_handshake<S>(
        stream: S,
        target: &SockudoTarget,
        mut headers: UpgradeHeaders<'_>,
        limits: InboundConfig,
    ) -> Result<(MessageWriter, MessageReader), TransportError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        // Use one path for uniform error logging and ownership of stream
        // construction; sockudo's handshake error drops the rejection status
        // the retry policy needs.
        let mut stream = FrameStream::new(stream, limits.frame_activity.clone());

        if let Some(provider) = headers.provider {
            let provided = resolve_provider_headers(provider)?;
            headers
                .base
                .retain(|(name, _)| !provided.contains_key(name.as_str()));
            for (name, value) in provided {
                if let Some(name) = name {
                    let value = std::str::from_utf8(value.as_bytes())
                        .map_err(|_| invalid_provider_headers())?;
                    headers.base.push((name.to_string(), value.to_owned()));
                }
            }
        }
        let handshake = client_handshake_with_headers(
            &mut stream,
            &target.host_header,
            &target.path,
            &headers.base,
        )
        .await?;

        // Reading the HTTP 101 may also read the first WebSocket frame prefix;
        // replay it only when present so the ordinary path stays unwrapped.
        let stream = match handshake.leftover {
            Some(prefix) => SockudoStream::<Http1>::new(PrefixedIo::new(stream, prefix)),
            None => SockudoStream::<Http1>::new(stream),
        };

        let ws = SockudoWebSocketStream::from_raw(
            stream,
            Role::Client,
            sockudo_protocol_config(&limits),
        );
        let transport: BoxedWsTransport = Box::pin(SockudoTransport::new(ws));
        Ok(transport.split())
    }
}

#[derive(Clone, Debug, Default)]
struct InboundConfig {
    max_message_size_bytes: Option<usize>,
    max_frame_size_bytes: Option<usize>,
    frame_activity: Option<Arc<AtomicBool>>,
}

fn validate_honored_writer_settings(config: &WebSocketConfig) -> Result<(), TransportError> {
    crate::writer::validate_capacity(config.writer_capacity).map_err(|e| {
        TransportError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
    })?;

    if config.heartbeat_interval_secs == Some(0) {
        return Err(TransportError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Heartbeat interval cannot be zero",
        )));
    }

    Ok(())
}

fn validate_honored_inbound_limits(config: &WebSocketConfig) -> Result<(), TransportError> {
    if config.max_message_size_bytes == Some(0) {
        return Err(TransportError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "max_message_size_bytes must be positive",
        )));
    }

    if config.max_frame_size_bytes == Some(0) {
        return Err(TransportError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "max_frame_size_bytes must be positive",
        )));
    }

    Ok(())
}

fn tungstenite_protocol_config(
    limits: &InboundConfig,
) -> Option<tokio_tungstenite::tungstenite::protocol::WebSocketConfig> {
    if limits.max_message_size_bytes.is_none() && limits.max_frame_size_bytes.is_none() {
        return None;
    }

    let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    if let Some(size) = limits.max_message_size_bytes {
        config.max_message_size = Some(size);
    }

    if let Some(size) = limits.max_frame_size_bytes {
        config.max_frame_size = Some(size);
    }

    Some(config)
}

#[cfg(feature = "transport-sockudo")]
fn sockudo_protocol_config(limits: &InboundConfig) -> SockudoConfig {
    let mut config = SockudoConfig::builder()
        .auto_ping(false)
        .idle_timeout(0)
        .build();

    if let Some(size) = limits.max_message_size_bytes {
        config.max_message_size = size;
    }

    if let Some(size) = limits.max_frame_size_bytes {
        config.max_frame_size = size;
    }

    config
}

fn invalid_provider_headers() -> TransportError {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "Invalid WebSocket provider headers",
    )
    .into()
}

fn resolve_provider_headers(
    provider: &WebSocketHeaderProvider,
) -> Result<HeaderMap, TransportError> {
    let batch = provider().map_err(|WebSocketHeaderProviderError| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            WebSocketHeaderProviderError,
        )
    })?;
    let mut headers = HeaderMap::new();

    for (name, value) in batch {
        let name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid_provider_headers())?;

        if RESERVED_UPGRADE_HEADERS.contains(&name.as_str()) {
            return Err(invalid_provider_headers());
        }

        let mut value = HeaderValue::from_bytes(value.expose_secret().as_bytes())
            .map_err(|_| invalid_provider_headers())?;
        value.set_sensitive(true);

        if headers
            .try_insert(name, value)
            .map_err(|_| invalid_provider_headers())?
            .is_some()
        {
            return Err(invalid_provider_headers());
        }
    }

    Ok(headers)
}

fn tungstenite_request(
    url: &str,
    headers: Vec<(String, String)>,
) -> Result<Request, TransportError> {
    let mut request = url.into_client_request().map_err(TransportError::from)?;

    for (key, value) in headers {
        let value = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|e| TransportError::Handshake(format!("invalid header value: {e}")))?;
        let name: HeaderName = key
            .parse()
            .map_err(|e| TransportError::Handshake(format!("invalid header name: {e}")))?;
        request.headers_mut().insert(name, value);
    }

    Ok(request)
}

fn is_connection_drop_transport_error(err: &TransportError) -> bool {
    err.is_closed() || matches!(err, TransportError::Io(e) if is_connection_drop_io_error(e))
}

fn is_retryable_initial_connect_error(err: &TransportError) -> bool {
    match err {
        TransportError::ConnectionClosed
        | TransportError::ConnectionReset
        | TransportError::ClosedByPeer(_) => true,
        TransportError::Io(error) => !matches!(
            error.kind(),
            std::io::ErrorKind::InvalidInput
                | std::io::ErrorKind::InvalidData
                | std::io::ErrorKind::Unsupported
                | std::io::ErrorKind::PermissionDenied
        ),
        TransportError::UpgradeRejected(status) | TransportError::ProxyConnectRejected(status) => {
            retryable_status(*status)
        }
        TransportError::InvalidUrl(_)
        | TransportError::Handshake(_)
        | TransportError::Tls(_)
        | TransportError::Protocol(_)
        | TransportError::MessageTooLarge
        | TransportError::FrameTooLarge
        | TransportError::InvalidUtf8
        | TransportError::Other(_) => false,
    }
}

fn initial_connect_retry_config(
    policy: Option<&InitialConnectRetryPolicy>,
) -> Result<RetryConfig, TransportError> {
    if let Some(policy) = policy {
        ExponentialBackoff::new(
            policy.delay_initial,
            policy.delay_max,
            policy.backoff_factor,
            policy.jitter_ms,
            false,
        )
        .map_err(|e| {
            TransportError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
        })?;

        Ok(RetryConfig {
            max_retries: policy.max_attempts.get() - 1,
            initial_delay_ms: duration_to_millis("delay_initial", policy.delay_initial)?,
            max_delay_ms: duration_to_millis("delay_max", policy.delay_max)?,
            backoff_factor: policy.backoff_factor,
            jitter_ms: policy.jitter_ms,
            operation_timeout_ms: None,
            immediate_first: false,
            max_elapsed_ms: None,
        })
    } else {
        Ok(RetryConfig {
            max_retries: 0,
            initial_delay_ms: 1,
            max_delay_ms: 1,
            backoff_factor: 1.0,
            jitter_ms: 0,
            operation_timeout_ms: None,
            immediate_first: false,
            max_elapsed_ms: None,
        })
    }
}

fn duration_to_millis(field: &str, duration: Duration) -> Result<u64, TransportError> {
    let nanoseconds = duration.as_nanos();
    if nanoseconds > u128::from(u64::MAX) {
        return Err(TransportError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{field} exceeds the maximum backoff duration"),
        )));
    }

    let milliseconds = nanoseconds
        .div_ceil(1_000_000)
        .min(u128::from(u64::MAX / 1_000_000));
    u64::try_from(milliseconds).map_err(|_| {
        TransportError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{field} exceeds the maximum backoff duration"),
        ))
    })
}

async fn await_initial_connect_attempt<F, T>(
    cancellation_token: &CancellationToken,
    attempt: F,
) -> Result<T, TransportError>
where
    F: Future<Output = Result<T, TransportError>>,
{
    tokio::select! {
        biased;
        () = cancellation_token.cancelled() => Err(initial_connect_cancelled()),
        result = attempt => result,
    }
}

struct InitialConnectError(TransportError);

impl std::error::Error for InitialConnectError {}

impl Display for InitialConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.redacted_message())
    }
}

impl Debug for InitialConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Display::fmt(self, f)
    }
}

fn initial_connect_retry_error(error: RetryError) -> TransportError {
    let kind = match error {
        RetryError::Canceled => return initial_connect_cancelled(),
        RetryError::InvalidConfiguration { .. } => std::io::ErrorKind::InvalidInput,
        RetryError::OperationTimeout { .. } | RetryError::ElapsedBudgetExceeded { .. } => {
            std::io::ErrorKind::TimedOut
        }
    };

    TransportError::Io(std::io::Error::new(kind, error))
}

fn initial_connect_cancelled() -> TransportError {
    TransportError::Io(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "initial WebSocket connection cancelled",
    ))
}

// Debug when we asked to disconnect (Disconnect/Closed), else Warn for a peer close
fn read_termination_log_level(connection_state: &AtomicU8) -> log::Level {
    let mode = ConnectionMode::from_atomic(connection_state);
    if mode.is_disconnect() || mode.is_closed() {
        log::Level::Debug
    } else {
        log::Level::Warn
    }
}

#[cfg(test)]
mod connection_error_tests {
    use std::io;

    use rstest::rstest;

    use super::*;
    use crate::transport::CloseFrame;

    #[rstest]
    #[case(TransportError::ConnectionClosed, true)]
    #[case(TransportError::ConnectionReset, true)]
    #[case(TransportError::ClosedByPeer(Some(CloseFrame::new(1000, "bye"))), true)]
    #[case(TransportError::ClosedByPeer(None), true)]
    #[case(TransportError::Io(io::Error::from(io::ErrorKind::BrokenPipe)), true)]
    #[case(
        TransportError::Io(io::Error::from(io::ErrorKind::ConnectionReset)),
        true
    )]
    #[case(TransportError::Io(io::Error::from(io::ErrorKind::TimedOut)), true)]
    #[case(
        TransportError::Io(io::Error::from(io::ErrorKind::UnexpectedEof)),
        true
    )]
    #[case(
        TransportError::Io(io::Error::from(io::ErrorKind::InvalidInput)),
        false
    )]
    #[case(TransportError::InvalidUrl("http://example.com".into()), false)]
    #[case(TransportError::Handshake("bad".into()), false)]
    #[case(TransportError::Protocol("bad opcode".into()), false)]
    #[case(TransportError::Tls("bad certificate".into()), false)]
    #[case(TransportError::MessageTooLarge, false)]
    #[case(TransportError::FrameTooLarge, false)]
    #[case(TransportError::InvalidUtf8, false)]
    #[case(TransportError::Other("backend protocol mismatch".into()), false)]
    fn connection_drop_transport_error_classification(
        #[case] err: TransportError,
        #[case] expected: bool,
    ) {
        assert_eq!(is_connection_drop_transport_error(&err), expected);
    }

    #[rstest]
    #[case(Duration::ZERO, 0)]
    #[case(Duration::from_nanos(1), 1)]
    #[case(Duration::from_micros(500), 1)]
    #[case(Duration::from_nanos(1_000_001), 2)]
    #[case(Duration::from_millis(500), 500)]
    #[case(Duration::from_secs(5), 5_000)]
    fn duration_to_millis_rounds_up(#[case] duration: Duration, #[case] expected: u64) {
        assert_eq!(duration_to_millis("delay", duration).unwrap(), expected);
    }

    #[rstest]
    fn duration_to_millis_caps_at_backoff_maximum() {
        assert_eq!(
            duration_to_millis("delay", Duration::from_nanos(u64::MAX)).unwrap(),
            u64::MAX / 1_000_000
        );
    }

    #[rstest]
    fn duration_to_millis_rejects_excessive_duration() {
        let error = duration_to_millis("delay", Duration::from_secs(u64::MAX)).unwrap_err();

        let TransportError::Io(error) = error else {
            panic!("expected an I/O error, was: {error:?}");
        };

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            "delay exceeds the maximum backoff duration"
        );
    }

    #[rstest]
    fn initial_connect_retry_config_preserves_duration_validation() {
        let policy = InitialConnectRetryPolicy {
            max_attempts: std::num::NonZeroU32::new(2).unwrap(),
            delay_initial: Duration::from_micros(900),
            delay_max: Duration::from_micros(500),
            backoff_factor: 2.0,
            jitter_ms: 0,
        };

        let error = initial_connect_retry_config(Some(&policy)).unwrap_err();

        let TransportError::Io(error) = error else {
            panic!("expected an I/O error, was: {error:?}");
        };

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            error
                .to_string()
                .contains("delay_max must be >= delay_initial")
        );
    }

    #[rstest]
    #[tokio::test]
    async fn initial_connect_attempt_prefers_cancellation_over_ready_result() {
        let token = CancellationToken::new();
        token.cancel();

        let error = await_initial_connect_attempt(&token, std::future::ready(Ok(())))
            .await
            .expect_err("cancellation should take priority");

        assert!(
            matches!(error, TransportError::Io(ref error) if error.kind() == io::ErrorKind::Interrupted)
        );
    }

    #[rstest]
    fn unset_inbound_limits_preserve_backend_defaults() {
        let limits = InboundConfig::default();
        assert!(tungstenite_protocol_config(&limits).is_none());

        #[cfg(feature = "transport-sockudo")]
        {
            let config = sockudo_protocol_config(&limits);
            let default = SockudoConfig::default();
            assert_eq!(config.max_message_size, default.max_message_size);
            assert_eq!(config.max_frame_size, default.max_frame_size);
            assert!(!config.auto_ping);
            assert_eq!(config.idle_timeout, 0);
        }
    }

    #[rstest]
    fn configured_inbound_limit_overrides_only_that_cap() {
        let limits = InboundConfig {
            max_message_size_bytes: Some(32),
            max_frame_size_bytes: None,
            frame_activity: None,
        };

        let config = tungstenite_protocol_config(&limits).expect("override should build a config");
        let default = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();

        assert_eq!(config.max_message_size, Some(32));
        assert_eq!(config.max_frame_size, default.max_frame_size);

        #[cfg(feature = "transport-sockudo")]
        {
            let config = sockudo_protocol_config(&limits);
            let default = SockudoConfig::default();
            assert_eq!(config.max_message_size, 32);
            assert_eq!(config.max_frame_size, default.max_frame_size);
            assert!(!config.auto_ping);
            assert_eq!(config.idle_timeout, 0);
        }
    }
}

/// Parsed components of a `ws://` / `wss://` URL needed by the sockudo backend.
///
/// Sockudo's HTTP/1.1 client passes the `host` argument verbatim as the
/// HTTP `Host:` header, so it must include the explicit port when one is
/// present in the URL (RFC 7230 section 5.4). The DNS / SNI lookup uses the bare
/// host without the port.
#[cfg(feature = "transport-sockudo")]
#[derive(Debug, PartialEq, Eq)]
struct SockudoTarget {
    host: String,
    host_header: String,
    port: u16,
    path: String,
    is_tls: bool,
}

#[cfg(feature = "transport-sockudo")]
impl SockudoTarget {
    fn parse(url: &str) -> Result<Self, TransportError> {
        let parsed = url::Url::parse(url)
            .map_err(|e| TransportError::InvalidUrl(format!("invalid WebSocket URL: {e}")))?;

        let scheme = parsed.scheme();

        let is_tls = match scheme {
            "ws" => false,
            "wss" => true,
            other => {
                return Err(TransportError::InvalidUrl(format!(
                    "expected ws:// or wss:// scheme, was {other}"
                )));
            }
        };

        let raw_host = parsed
            .host_str()
            .ok_or_else(|| TransportError::InvalidUrl("missing hostname".to_string()))?;

        // url::Url stores IPv6 hosts in their bracketed form (e.g. `[::1]`).
        // Brackets are correct for the HTTP `Host:` header but invalid for
        // DNS/TCP and TLS SNI, so we keep two representations: a bracketed
        // `host_header` for the upgrade, and a bare `host` for the socket connection.
        let is_bracketed = raw_host.starts_with('[') && raw_host.ends_with(']');
        let host = if is_bracketed {
            raw_host[1..raw_host.len() - 1].to_string()
        } else {
            raw_host.to_string()
        };

        let explicit_port = parsed.port();
        let port = explicit_port.unwrap_or(if is_tls { 443 } else { 80 });

        let host_header = match explicit_port {
            Some(p) => format!("{raw_host}:{p}"),
            None => raw_host.to_string(),
        };

        let path = if parsed.path().is_empty() {
            "/".to_string()
        } else {
            let mut p = parsed.path().to_string();
            if let Some(query) = parsed.query() {
                p.push('?');
                p.push_str(query);
            }

            p
        };

        Ok(Self {
            host,
            host_header,
            port,
            path,
            is_tls,
        })
    }
}

impl WebSocketClientInner {
    /// Reconnects a handler-mode client with a new writer and reader.
    ///
    /// In stream mode ([`WebSocketClient::stream_builder`]), the caller owns the reader.
    /// This method marks the client closed and returns `Ok(())`. To reconnect, create a new
    /// connection.
    ///
    /// `connect_timeout_ms` bounds only connection establishment. The old writer closes under a
    /// separate timeout. A failed connection attempt leaves the existing transport in place.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - A connection rate-limit key repeats beyond its burst capacity.
    /// - The connection attempt times out or fails.
    /// - The handler-mode client is disconnecting or closed before reconnect completes.
    pub async fn reconnect(&mut self) -> Result<(), TransportError> {
        match Box::pin(self.reconnect_with_outcome()).await? {
            ReconnectOutcome::Aborted if self.handler.is_some() => {
                Err(TransportError::ConnectionClosed)
            }
            ReconnectOutcome::Reconnected | ReconnectOutcome::Aborted => Ok(()),
        }
    }

    async fn wait_for_reconnect_publication(&self) -> bool {
        let fallback_interval = Duration::from_millis(CONTROLLER_FALLBACK_INTERVAL_MS);

        loop {
            let mut notified = pin!(self.controller_notify.notified());
            notified.as_mut().enable();

            if !ConnectionMode::from_atomic(&self.connection_mode).is_reconnect() {
                return false;
            }

            if self.reconnect_published.load(Ordering::SeqCst) {
                return true;
            }

            tokio::select! {
                biased;
                () = notified => {}
                () = dst::time::sleep(fallback_interval) => {}
            }
        }
    }

    async fn reconnect_with_outcome(&mut self) -> Result<ReconnectOutcome, TransportError> {
        log::info!("Reconnecting");

        if self.handler.is_none() {
            log::warn!(
                "Auto-reconnect disabled for stream-based WebSocket client; \
                stream users must manually reconnect by creating a new connection"
            );
            // Transition to CLOSED state to stop reconnection attempts
            self.connection_mode
                .store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
            fail_registered_auth(
                self.auth_tracker.as_ref(),
                "WebSocket stream mode cannot reconnect",
            );
            // Publish the terminal state only once its bookkeeping is complete; the
            // controller used to notify after `reconnect` returned, so a waiter must
            // not observe `Closed` before pending authentication has been failed.
            self.state_notify.notify_waiters();
            return Ok(ReconnectOutcome::Aborted);
        }

        if ConnectionMode::from_atomic(&self.connection_mode).is_terminal() {
            log::debug!("Reconnect aborted due to terminal state");
            return Ok(ReconnectOutcome::Aborted);
        }

        if let Some(rate_limit) = &self.connection_rate_limit {
            rate_limit.acquire().await?;
        }

        if ConnectionMode::from_atomic(&self.connection_mode).is_disconnect() {
            log::debug!("Reconnect aborted during connection rate-limit wait");
            return Ok(ReconnectOutcome::Aborted);
        }

        let frame_activity = self
            .heartbeat_timeout
            .map(|_| Arc::new(AtomicBool::new(false)));

        // Keep the replacement reader available during the writer swap
        let (new_writer, reader) = Self::connect_with_config(
            &self.config,
            UpgradeHeaders {
                base: self.reconnect_headers.snapshot(),
                provider: self.header_provider.as_ref(),
            },
            frame_activity.clone(),
            self.connect_timeout,
            "reconnection",
        )
        .await?;

        if ConnectionMode::from_atomic(&self.connection_mode).is_terminal() {
            log::debug!("Reconnect aborted mid-flight (after connect)");
            return Ok(ReconnectOutcome::Aborted);
        }

        // Use a oneshot channel to synchronize the writer swap before transitioning
        // back to ACTIVE. Buffered messages stay in the writer task and replay later.
        let (tx, rx) = tokio::sync::oneshot::channel();

        if let Err(e) = self
            .writer_tx
            .send_update(WriterCommand::Update(new_writer, tx))
        {
            if ConnectionMode::from_atomic(&self.connection_mode).is_terminal() {
                return Ok(ReconnectOutcome::Aborted);
            }

            log::error!("{e}");
            return Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                format!("Failed to send update command: {e}"),
            )));
        }

        // Wait for writer to confirm it accepted the new socket
        let connection_epoch = match rx.await {
            Ok(connection_epoch) => {
                log::debug!("Writer confirmed socket update: epoch={connection_epoch}");
                connection_epoch
            }
            Err(_) if ConnectionMode::from_atomic(&self.connection_mode).is_terminal() => {
                return Ok(ReconnectOutcome::Aborted);
            }
            Err(e) => {
                log::error!("Writer dropped update channel: {e}");
                return Err(TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "Writer task dropped response channel",
                )));
            }
        };

        // Delay before closing connection
        dst::time::sleep(Duration::from_millis(GRACEFUL_SHUTDOWN_DELAY_MS)).await;

        // Cancelling an unacknowledged writer update can leave the original socket open
        match ConnectionMode::from_atomic(&self.connection_mode) {
            ConnectionMode::Active => {
                _ = request_websocket_reconnect(
                    &self.connection_mode,
                    &self.reconnect_published,
                    self.state_sink.as_ref(),
                    &self.auth_tracker,
                    &self.controller_notify,
                    || {},
                );
            }
            ConnectionMode::Reconnect => {}
            ConnectionMode::Disconnect | ConnectionMode::Closed => {
                log::debug!("Reconnect aborted mid-flight (after delay)");
                return Ok(ReconnectOutcome::Aborted);
            }
        }

        self.end_read_session();

        if !self.wait_for_reconnect_publication().await {
            log::debug!("Reconnect aborted before state publication completed");
            return Ok(ReconnectOutcome::Aborted);
        }

        // Atomically transition from Reconnect to Active
        // This prevents race condition where disconnect could be requested between check and store
        if ConnectionMode::complete_reconnect_with_sink(
            &self.connection_mode,
            self.state_sink.as_ref(),
        ) == ReconnectOutcome::Aborted
        {
            log::debug!("Reconnect aborted (state changed during reconnect)");
            return Ok(ReconnectOutcome::Aborted);
        }

        let read_fence = ReadSessionFence::new();
        self.read_task = Some(Self::spawn_message_handler_task(
            Arc::clone(&self.connection_mode),
            Arc::clone(&self.state_notify),
            read_fence.clone(),
            reader,
            connection_epoch,
            self.handler.as_ref(),
            self.ping_handler.as_ref(),
            self.close_handler.as_ref(),
            self.state_sink.as_ref(),
            self.config.idle_timeout_ms,
            self.heartbeat_timeout,
            frame_activity,
        ));
        self.read_fence = Some(read_fence);

        log::info!("Reconnect succeeded");
        Ok(ReconnectOutcome::Reconnected)
    }

    /// Returns whether the client's transport tasks are still running.
    ///
    /// Returns `true` if both the read and write tasks are still running.
    /// There may be some delay between the connection closing and the
    /// client detecting it.
    #[inline]
    #[must_use]
    pub fn is_alive(&self) -> bool {
        match &self.read_task {
            Some(read_task) => !read_task.is_finished() && !self.write_task.is_finished(),
            None => !self.write_task.is_finished(),
        }
    }

    async fn handle_reconnect_error(&mut self, e: TransportError) {
        if let TransportError::Io(ref cause) = e
            && cause
                .get_ref()
                .is_some_and(|cause| cause.is::<BurstCapacityError>())
        {
            log::warn!("Reconnect rejected: {cause}");

            if ConnectionMode::close_websocket_on_loss(
                &self.connection_mode,
                self.state_sink.as_ref(),
            ) {
                fail_registered_auth(self.auth_tracker.as_ref(), "WebSocket client closed");
            }

            self.state_notify.notify_waiters();
            return;
        }

        let duration = self.backoff.next_duration();
        log::warn!(
            "Reconnect attempt {} failed: {}",
            self.reconnect_attempt_count,
            e.redacted_message()
        );

        _ = wait_backoff(duration, &self.connection_mode, &self.state_notify).await;
    }

    fn end_read_session(&mut self) {
        if let Some(read_fence) = self.read_fence.take() {
            read_fence.invalidate();
        }

        if let Some(ref read_task) = self.read_task.take()
            && !read_task.is_finished()
        {
            read_task.abort();
            log_task_aborted("read");
        }
    }

    fn abort_heartbeat_task(&self) {
        if let Some(task) = &self.heartbeat_task
            && !task.is_finished()
        {
            task.abort();
            log_task_aborted("heartbeat");
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "both handler modes share the same reader lifecycle"
    )]
    fn spawn_message_handler_task(
        connection_state: Arc<AtomicU8>,
        state_notify: Arc<tokio::sync::Notify>,
        read_fence: ReadSessionFence,
        mut reader: MessageReader,
        connection_epoch: u64,
        handler: Option<&IncomingHandler>,
        ping_handler: Option<&IncomingPingHandler>,
        close_handler: Option<&CloseHandler>,
        state_sink: Option<&SocketStateSink>,
        idle_timeout_ms: Option<u64>,
        heartbeat_timeout: Option<Duration>,
        frame_activity: Option<Arc<AtomicBool>>,
    ) -> dst::task::JoinHandle<()> {
        log::debug!("Started message handler task 'read'");

        let check_interval = Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS);
        let idle_timeout = idle_timeout_ms.map(Duration::from_millis);

        let handler = handler.cloned();
        let ping_handler = ping_handler.cloned();
        let close_handler = close_handler.cloned();
        let state_sink = state_sink.cloned();

        dst::task::spawn(async move {
            let mut last_data_time = dst::time::Instant::now();
            let mut last_frame_time = dst::time::Instant::now();

            loop {
                if !read_fence.can_deliver(&connection_state) {
                    break;
                }

                let read_result = dst::time::timeout(check_interval, reader.next()).await;
                if let Ok(Some(Ok(ref message))) = read_result
                    && !read_fence.can_deliver(&connection_state)
                {
                    log::debug!(
                        "Dropping WebSocket message with {} bytes after session ended",
                        message.as_bytes().len()
                    );
                    break;
                }

                if matches!(&read_result, Ok(Some(Ok(_)))) {
                    last_frame_time = dst::time::Instant::now();
                }

                match read_result {
                    Ok(Some(Ok(Message::Text(_) | Message::Binary(_))))
                        if idle_timeout_exceeded(idle_timeout, || {
                            last_frame_time.duration_since(last_data_time)
                        }) =>
                    {
                        break;
                    }
                    Ok(Some(Ok(Message::Binary(data)))) => {
                        log::trace!("Received message <binary> {} bytes", data.len());
                        last_data_time = last_frame_time;

                        if !read_fence.can_deliver(&connection_state) {
                            log::debug!(
                                "Dropping WebSocket message with {} bytes after session ended",
                                data.len()
                            );
                            break;
                        }

                        if let Some(ref handler) = handler {
                            handler.handle(connection_epoch, Message::Binary(data));
                        }
                    }
                    Ok(Some(Ok(Message::Text(data)))) => {
                        log::trace!("Received text frame ({} bytes)", data.len());
                        last_data_time = last_frame_time;

                        if !read_fence.can_deliver(&connection_state) {
                            log::debug!(
                                "Dropping WebSocket message with {} bytes after session ended",
                                data.len()
                            );
                            break;
                        }

                        if let Some(ref handler) = handler {
                            handler.handle(connection_epoch, Message::Text(data));
                        }
                    }
                    Ok(Some(Ok(Message::Ping(ping_data)))) => {
                        log::trace!("Received ping frame ({} bytes)", ping_data.len());
                        // Do not reset last_data_time: pings are keep-alive frames, not application
                        // data, so a peer that emits only pings must still trip the idle timeout.
                        // Checked here too: a ping flood faster than the check interval starves the timeout branch

                        if let Some(ref handler) = ping_handler {
                            if !read_fence.can_deliver(&connection_state) {
                                log::debug!(
                                    "Dropping WebSocket ping with {} bytes after session ended",
                                    ping_data.len()
                                );
                                break;
                            }

                            handler.handle(connection_epoch, ping_data.to_vec());
                        }

                        if idle_timeout_exceeded(idle_timeout, || last_data_time.elapsed()) {
                            break;
                        }
                    }
                    Ok(Some(Ok(Message::Pong(_)))) => {
                        log::trace!("Received pong");
                        // Do not reset last_data_time: pongs are keep-alive replies (not data)

                        if idle_timeout_exceeded(idle_timeout, || last_data_time.elapsed()) {
                            break;
                        }
                    }
                    Ok(Some(Ok(Message::Close(frame)))) => {
                        Self::dispatch_close_frame(
                            &connection_state,
                            &read_fence,
                            close_handler.as_ref(),
                            state_sink.as_ref(),
                            frame,
                        );
                        break;
                    }
                    Ok(Some(Err(e))) => {
                        if is_connection_drop_transport_error(&e) {
                            log::warn!("Received connection error, terminating: {e}");
                        } else {
                            log::error!("Received transport error, terminating: {e}");
                        }

                        break;
                    }
                    Ok(None) => {
                        log::log!(
                            read_termination_log_level(&connection_state),
                            "Connection closed by peer (no close frame), terminating"
                        );
                        break;
                    }
                    Err(_) => {
                        if heartbeat_timeout_exceeded(
                            &mut last_frame_time,
                            heartbeat_timeout,
                            frame_activity.as_deref(),
                        ) {
                            break;
                        }

                        if idle_timeout_exceeded(idle_timeout, || last_data_time.elapsed()) {
                            break;
                        }
                    }
                }
            }

            // Wake the controller immediately so it detects the dead read task
            state_notify.notify_one();
        })
    }

    fn dispatch_close_frame(
        connection_state: &AtomicU8,
        read_fence: &ReadSessionFence,
        close_handler: Option<&CloseHandler>,
        state_sink: Option<&SocketStateSink>,
        frame: Option<CloseFrame>,
    ) {
        match &frame {
            Some(frame) => log::log!(
                read_termination_log_level(connection_state),
                "Received close frame, terminating: code={}, reason={REDACTED}",
                frame.code
            ),
            None => log::log!(
                read_termination_log_level(connection_state),
                "Received close frame with no code or reason, terminating"
            ),
        }

        if !read_fence.can_deliver(connection_state) {
            return;
        }

        if let Some(handler) = close_handler
            && !handler(frame)
        {
            ConnectionMode::close_websocket_on_loss(connection_state, state_sink);
        }
    }

    /// Queues a message for replay on the replacement connection.
    ///
    /// A keepalive belongs to the connection it was issued on: a Pong answers that
    /// connection's Ping, a heartbeat probes it, and a Close terminates it. None
    /// carries its meaning on a replacement connection, so those messages are dropped
    /// instead. Text keepalives reach the writer as [`WriterCommand::Heartbeat`] and
    /// never enter this buffer.
    fn buffer_for_replay(
        buffer: &mut VecDeque<(Message, tokio::sync::OwnedSemaphorePermit)>,
        msg: Message,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        if msg.is_control() {
            return;
        }

        log::debug!(
            "Buffering message for replay (buffer size: {})",
            buffer.len() + 1
        );

        buffer.push_back((msg, permit));
    }

    /// Attempts to send all buffered messages after reconnection.
    ///
    /// Returns `true` if a send error occurred (caller should trigger reconnection).
    /// Messages remain in buffer if send fails, preserving them for the next reconnection attempt.
    async fn drain_reconnect_buffer(
        buffer: &mut VecDeque<(Message, tokio::sync::OwnedSemaphorePermit)>,
        writer: &mut MessageWriter,
        connection_state: &AtomicU8,
        auth_tracker: &Arc<OnceLock<AuthTracker>>,
        reconnect_buffer_waits_for_auth: &AtomicBool,
    ) -> bool {
        if buffer.is_empty() {
            return false;
        }

        let initial_buffer_len = buffer.len();
        log::info!("Sending {initial_buffer_len} buffered messages after reconnection");

        while !buffer.is_empty() {
            match Self::reconnect_buffer_action(
                reconnect_buffer_waits_for_auth,
                auth_tracker,
                connection_state,
            ) {
                ReconnectBufferAction::Drain => {}
                ReconnectBufferAction::Wait => return false,
                ReconnectBufferAction::Discard => {
                    Self::discard_reconnect_buffer(buffer, "after authentication failed");
                    return false;
                }
            }

            // Clone message before attempting send (to keep in buffer if send fails)
            let msg_to_send = buffer
                .front()
                .expect("reconnect buffer should not be empty")
                .0
                .clone();

            if let Err(e) = writer.send(msg_to_send).await {
                if is_connection_drop_transport_error(&e) {
                    log::warn!(
                        "Failed to send buffered message after reconnection: {e}, {} messages remain in buffer",
                        buffer.len()
                    );
                } else {
                    log::error!(
                        "Failed to send buffered message after reconnection: {e}, {} messages remain in buffer",
                        buffer.len()
                    );
                }

                return true;
            }

            // Only remove from buffer after successful send
            buffer.pop_front();
        }

        log::info!("Successfully sent all {initial_buffer_len} buffered messages");
        false
    }

    fn discard_reconnect_buffer(
        buffer: &mut VecDeque<(Message, tokio::sync::OwnedSemaphorePermit)>,
        reason: &str,
    ) {
        if !buffer.is_empty() {
            log::warn!("Discarding {} buffered messages {reason}", buffer.len());
            buffer.clear();
        }
    }

    fn can_drain_reconnect_buffer(
        reconnect_buffer_waits_for_auth: &AtomicBool,
        auth_tracker: &Arc<OnceLock<AuthTracker>>,
    ) -> ReconnectBufferAction {
        if !reconnect_buffer_waits_for_auth.load(Ordering::Acquire) {
            return ReconnectBufferAction::Drain;
        }

        match auth_tracker.get().map(AuthTracker::auth_state) {
            Some(AuthState::Authenticated) => ReconnectBufferAction::Drain,
            Some(AuthState::Failed) => ReconnectBufferAction::Discard,
            Some(AuthState::Unauthenticated) | None => ReconnectBufferAction::Wait,
        }
    }

    fn reconnect_buffer_action(
        reconnect_buffer_waits_for_auth: &AtomicBool,
        auth_tracker: &Arc<OnceLock<AuthTracker>>,
        connection_state: &AtomicU8,
    ) -> ReconnectBufferAction {
        let action =
            Self::can_drain_reconnect_buffer(reconnect_buffer_waits_for_auth, auth_tracker);

        // Keep mode as the final admission check so an accepted reconnect stops the next send.
        if action == ReconnectBufferAction::Drain
            && !ConnectionMode::from_atomic(connection_state).is_active()
        {
            ReconnectBufferAction::Wait
        } else {
            action
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "writer task owns the transport and shared lifecycle coordination state"
    )]
    fn spawn_write_task(
        connection_state: Arc<AtomicU8>,
        controller_notify: Arc<tokio::sync::Notify>,
        reconnect_published: Arc<AtomicBool>,
        writer: MessageWriter,
        mut writer_rx: WriterReceiver<WriterCommand>,
        connection_epoch: Arc<AtomicU64>,
        auth_tracker: Arc<OnceLock<AuthTracker>>,
        reconnect_buffer_waits_for_auth: Arc<AtomicBool>,
        state_sink: Option<SocketStateSink>,
    ) -> dst::task::JoinHandle<()> {
        log_task_started("write");

        // Interval between checking the connection mode
        let check_interval = Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS);

        dst::task::spawn(async move {
            let mut active_writer = writer;
            // Buffer for messages received during reconnection
            // VecDeque for efficient pop_front() operations
            let mut reconnect_buffer: VecDeque<(Message, tokio::sync::OwnedSemaphorePermit)> =
                VecDeque::new();

            let request_reconnect = || {
                request_websocket_reconnect(
                    &connection_state,
                    &reconnect_published,
                    state_sink.as_ref(),
                    &auth_tracker,
                    &controller_notify,
                    || {},
                )
            };

            loop {
                let mode = ConnectionMode::from_atomic(&connection_state);

                match mode {
                    ConnectionMode::Disconnect => {
                        Self::discard_reconnect_buffer(&mut reconnect_buffer, "due to disconnect");
                        break;
                    }
                    ConnectionMode::Closed => {
                        Self::discard_reconnect_buffer(
                            &mut reconnect_buffer,
                            "due to closed connection",
                        );
                        break;
                    }
                    _ => {}
                }

                if mode.is_active() && !reconnect_buffer.is_empty() {
                    match Self::reconnect_buffer_action(
                        reconnect_buffer_waits_for_auth.as_ref(),
                        &auth_tracker,
                        &connection_state,
                    ) {
                        ReconnectBufferAction::Drain => {
                            let drain_result = dst::time::timeout(
                                Duration::from_secs(WRITE_TIMEOUT_SECS),
                                Self::drain_reconnect_buffer(
                                    &mut reconnect_buffer,
                                    &mut active_writer,
                                    &connection_state,
                                    &auth_tracker,
                                    reconnect_buffer_waits_for_auth.as_ref(),
                                ),
                            )
                            .await;

                            let send_error = drain_result.unwrap_or_else(|_| {
                                log::warn!(
                                    "Timed out draining reconnect buffer after {WRITE_TIMEOUT_SECS}s, {} messages remain",
                                    reconnect_buffer.len()
                                );
                                true
                            });

                            // CAS: a disconnect landing mid-drain must not be overwritten
                            if send_error {
                                _ = request_reconnect();
                            }

                            continue;
                        }
                        ReconnectBufferAction::Discard => {
                            Self::discard_reconnect_buffer(
                                &mut reconnect_buffer,
                                "after authentication failed",
                            );
                            continue;
                        }
                        ReconnectBufferAction::Wait => {}
                    }
                }

                match dst::time::timeout(check_interval, writer_rx.recv()).await {
                    Ok(Some((msg, permit))) => {
                        // Re-check connection mode after receiving a message
                        let mode = ConnectionMode::from_atomic(&connection_state);
                        if mode.is_terminal() {
                            break;
                        }

                        match msg {
                            WriterCommand::Update(new_writer, tx) => {
                                Self::replace_writer(
                                    &mut active_writer,
                                    new_writer,
                                    tx,
                                    &connection_state,
                                    &connection_epoch,
                                )
                                .await;
                            }
                            WriterCommand::Send(msg)
                                if mode.is_reconnect()
                                    || (!reconnect_buffer.is_empty() && !msg.is_control()) =>
                            {
                                Self::buffer_for_replay(&mut reconnect_buffer, msg, permit);
                            }
                            WriterCommand::Heartbeat(_)
                            | WriterCommand::SendPongOnConnection { .. }
                                if mode.is_reconnect() => {}
                            WriterCommand::SendOnConnection { response_tx, .. }
                                if mode.is_reconnect() =>
                            {
                                _ = response_tx.send(Err(SendError::ConnectionChanged));
                            }
                            WriterCommand::SendPongOnConnection {
                                data,
                                connection_epoch: expected_epoch,
                            } => {
                                let epoch = connection_epoch.load(Ordering::Acquire);
                                if epoch != expected_epoch {
                                    continue;
                                }

                                let send_result = dst::time::timeout(
                                    Duration::from_secs(WRITE_TIMEOUT_SECS),
                                    active_writer.send(Message::Pong(data.into())),
                                )
                                .await;

                                let send_failed = match send_result {
                                    Ok(Ok(())) => false,
                                    Ok(Err(e)) => {
                                        if is_connection_drop_transport_error(&e) {
                                            log::warn!("Failed to send pong: {e}");
                                        } else {
                                            log::error!("Failed to send pong: {e}");
                                        }

                                        true
                                    }
                                    Err(_) => {
                                        log::warn!(
                                            "Timed out sending pong after {WRITE_TIMEOUT_SECS}s"
                                        );
                                        true
                                    }
                                };

                                if send_failed
                                    && request_reconnect() == ReconnectRequestOutcome::Accepted
                                {
                                    log::warn!("Writer triggering reconnect");
                                }
                            }
                            WriterCommand::SendOnConnection {
                                message,
                                connection_epoch: expected_epoch,
                                response_tx,
                            } => {
                                let epoch = connection_epoch.load(Ordering::Acquire);
                                if epoch != expected_epoch {
                                    _ = response_tx.send(Err(SendError::ConnectionChanged));
                                    continue;
                                }

                                // An ownership-bound message is never replayed, so an expired
                                // deadline reports failure to the caller instead of buffering
                                // the message as the ordinary send path does.
                                let result = Self::write_outbound(&mut active_writer, message)
                                    .await
                                    .map_err(|e| {
                                        e.map_or(SendError::WriteTimeout, |e| {
                                            SendError::BrokenPipe(e.to_string())
                                        })
                                    });

                                let send_failed = result.is_err();
                                _ = response_tx.send(result);

                                if send_failed
                                    && request_reconnect() == ReconnectRequestOutcome::Accepted
                                {
                                    log::warn!("Writer triggering reconnect");
                                }
                            }
                            WriterCommand::Send(msg) => {
                                let send_failed =
                                    Self::write_outbound(&mut active_writer, msg.clone())
                                        .await
                                        .is_err();

                                if send_failed {
                                    Self::buffer_for_replay(&mut reconnect_buffer, msg, permit);

                                    // CAS: a disconnect landing mid-send must not be overwritten
                                    if request_reconnect() == ReconnectRequestOutcome::Accepted {
                                        log::warn!("Writer triggering reconnect");
                                    }
                                }
                            }
                            WriterCommand::Heartbeat(msg) => {
                                let send_failed =
                                    Self::write_outbound(&mut active_writer, msg).await.is_err();

                                if send_failed
                                    && request_reconnect() == ReconnectRequestOutcome::Accepted
                                {
                                    log::warn!("Writer triggering reconnect");
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        // Channel closed - writer task should terminate
                        log::debug!("Writer channel closed, terminating writer task");
                        break;
                    }
                    Err(_) => {
                        // Timeout - just continue the loop
                    }
                }
            }

            // Attempt to close the writer gracefully before exiting,
            // we ignore any error as the writer may already be closed.
            _ = dst::time::timeout(
                Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECS),
                active_writer.close(),
            )
            .await;

            log_task_stopped("write");
        })
    }

    async fn replace_writer(
        active_writer: &mut MessageWriter,
        new_writer: MessageWriter,
        mut tx: tokio::sync::oneshot::Sender<u64>,
        connection_state: &AtomicU8,
        connection_epoch: &AtomicU64,
    ) {
        log::debug!("Received new writer");

        // The controller drops the receiver when shutdown cancels reconnect
        tokio::select! {
            biased;
            () = tx.closed() => {
                if !ConnectionMode::from_atomic(connection_state).is_terminal() {
                    log::error!("Writer update acknowledgment receiver closed during reconnect");
                }
                return;
            }
            () = async {
                dst::time::sleep(Duration::from_millis(100)).await;
                _ = dst::time::timeout(
                    Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECS),
                    active_writer.close(),
                )
                .await;
            } => {}
        }

        if ConnectionMode::from_atomic(connection_state).is_terminal() {
            return;
        }

        *active_writer = new_writer;
        let epoch = connection_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        log::debug!("Updated writer: epoch={epoch}");

        if let Err(e) = tx.send(epoch)
            && !ConnectionMode::from_atomic(connection_state).is_terminal()
        {
            log::error!("Failed to report writer update to controller: {e:?}");
        }
    }

    // Returns `Err(None)` when the write times out
    async fn write_outbound(
        writer: &mut MessageWriter,
        msg: Message,
    ) -> Result<(), Option<TransportError>> {
        let send_result =
            dst::time::timeout(Duration::from_secs(WRITE_TIMEOUT_SECS), writer.send(msg)).await;

        match send_result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                if is_connection_drop_transport_error(&e) {
                    log::warn!("Failed to send message: {e}");
                } else {
                    log::error!("Failed to send message: {e}");
                }

                Err(Some(e))
            }
            Err(_) => {
                log::warn!("Timed out sending message after {WRITE_TIMEOUT_SECS}s");
                Err(None)
            }
        }
    }

    fn spawn_heartbeat_task(
        connection_state: Arc<AtomicU8>,
        heartbeat_secs: u64,
        message: Option<String>,
        writer_tx: WriterSender<WriterCommand>,
    ) -> dst::task::JoinHandle<()> {
        log_task_started("heartbeat");

        dst::task::spawn(async move {
            let interval = Duration::from_secs(heartbeat_secs);
            loop {
                dst::time::sleep(interval).await;

                match ConnectionMode::from_atomic(&connection_state) {
                    ConnectionMode::Active => {
                        let msg = match &message {
                            Some(text) => {
                                WriterCommand::Heartbeat(Message::Text(text.clone().into()))
                            }
                            None => WriterCommand::Heartbeat(Message::Ping(vec![].into())),
                        };

                        match writer_tx.send_control(msg) {
                            Ok(()) => log::trace!("Sent heartbeat to writer task"),
                            Err(e) => {
                                log::warn!("Failed to send heartbeat to writer task: {e}");
                            }
                        }
                    }
                    ConnectionMode::Reconnect => {}
                    ConnectionMode::Disconnect | ConnectionMode::Closed => break,
                }
            }

            log_task_stopped("heartbeat");
        })
    }
}

fn heartbeat_timeout_exceeded(
    last_frame_time: &mut dst::time::Instant,
    timeout: Option<Duration>,
    frame_activity: Option<&AtomicBool>,
) -> bool {
    if frame_activity.is_some_and(|activity| activity.swap(false, Ordering::Relaxed)) {
        *last_frame_time = dst::time::Instant::now();
    }

    if let Some(timeout) = timeout {
        let elapsed = last_frame_time.elapsed();
        if elapsed >= timeout {
            log::warn!(
                "Heartbeat timeout: no frame received for {:.1}s",
                elapsed.as_secs_f64()
            );
            return true;
        }
    }

    false
}

fn idle_timeout_exceeded(
    idle_timeout: Option<Duration>,
    elapsed: impl FnOnce() -> Duration,
) -> bool {
    if let Some(timeout) = idle_timeout {
        let idle_duration = elapsed();
        if idle_duration >= timeout {
            log::warn!(
                "Read idle timeout: no data received for {:.1}s",
                idle_duration.as_secs_f64()
            );
            return true;
        }
    }

    false
}

impl Drop for WebSocketClientInner {
    fn drop(&mut self) {
        self.end_read_session();

        if !self.write_task.is_finished() {
            self.write_task.abort();
            log_task_aborted("write");
        }

        self.abort_heartbeat_task();
    }
}

#[expect(
    clippy::missing_fields_in_debug,
    reason = "handler closures and internal task handles are intentionally omitted"
)]
impl Debug for WebSocketClientInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(WebSocketClientInner))
            .field("config", &self.config)
            .field(
                "connection_mode",
                &ConnectionMode::from_atomic(&self.connection_mode),
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("is_stream_mode", &self.handler.is_none())
            .finish()
    }
}

#[derive(Clone)]
enum IncomingHandler {
    Message(MessageHandler),
    Epoch(EpochMessageHandler),
}

impl IncomingHandler {
    fn handle(&self, connection_epoch: u64, message: Message) {
        match self {
            Self::Message(handler) => handler(message),
            Self::Epoch(handler) => handler(connection_epoch, message),
        }
    }

    fn handle_reconnected(&self, connection_epoch: u64) {
        let message = Message::Text(RECONNECTED.to_string().into());

        match self {
            Self::Message(handler) => {
                handler(message);
                log::debug!("Sent reconnected message to handler");
            }
            Self::Epoch(handler) => {
                handler(connection_epoch, message);
                log::debug!("Sent reconnected message to epoch handler: epoch={connection_epoch}");
            }
        }
    }
}

#[derive(Clone)]
enum IncomingPingHandler {
    Ping(PingHandler),
    Epoch(EpochPingHandler),
}

impl IncomingPingHandler {
    fn handle(&self, connection_epoch: u64, data: Vec<u8>) {
        match self {
            Self::Ping(handler) => handler(data),
            Self::Epoch(handler) => handler(connection_epoch, data),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReconnectBufferAction {
    Drain,
    Wait,
    Discard,
}

/// A WebSocket client with rate limiting, heartbeats, and automatic reconnection in handler mode.
///
/// Handler mode owns the reader and writer tasks, buffers sends during reconnection, and replays
/// them against the replacement connection. Stream mode returns the reader to the caller and does
/// not reconnect automatically. See [`crate::websocket`] for connection ownership, replay, and
/// epoch guarantees.
pub struct WebSocketClient {
    controller_task: dst::task::JoinHandle<()>,
    connection_mode: Arc<AtomicU8>,
    connection_epoch: Arc<AtomicU64>,
    state_notify: Arc<tokio::sync::Notify>,
    connect_timeout: Duration,
    rate_limiter: Arc<RateLimiter<Ustr, MonotonicClock>>,
    writer_tx: WriterSender<WriterCommand>,
    auth_tracker: Arc<OnceLock<AuthTracker>>,
    reconnect_buffer_waits_for_auth: Arc<AtomicBool>,
    reconnect_headers: ReconnectHeaders,
    state_sink: Option<SocketStateSink>,
    controller_lifecycle: Arc<ControllerLifecycle>,
    controller_notify: Arc<tokio::sync::Notify>,
    reconnect_published: Arc<AtomicBool>,
    reconnect_supported: bool,
}

/// Shared headers used by future automatic WebSocket reconnects.
///
/// Updating these headers does not affect the active connection or trigger a reconnect.
#[derive(Clone)]
pub struct ReconnectHeaders {
    inner: Arc<RwLock<Vec<(String, String)>>>,
}

impl ReconnectHeaders {
    fn new(headers: Vec<(String, String)>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(headers)),
        }
    }

    /// Replaces a base header used by future automatic reconnect attempts.
    ///
    /// A configured [header provider](WebSocketHeaderProvider) takes precedence for names it
    /// supplies. Updates apply only to future base snapshots.
    ///
    /// # Errors
    ///
    /// Returns an error if the header name or value is invalid.
    pub fn update(&self, name: &str, value: &str) -> Result<(), TransportError> {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
            TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid WebSocket reconnect header name: {e}"),
            ))
        })?;

        HeaderValue::from_bytes(value.as_bytes()).map_err(|e| {
            TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid WebSocket reconnect header value: {e}"),
            ))
        })?;

        let name = name.as_str();
        let mut headers = self.inner.write();
        headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        headers.push((name.to_string(), value.to_string()));
        Ok(())
    }

    fn snapshot(&self) -> Vec<(String, String)> {
        self.inner.read().clone()
    }
}

impl Debug for ReconnectHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ReconnectHeaders))
            .finish_non_exhaustive()
    }
}

/// Cloneable controller handle for requesting one transport reconnect.
#[derive(Clone)]
pub struct WebSocketReconnectHandle {
    connection_mode: Arc<AtomicU8>,
    auth_tracker: Arc<OnceLock<AuthTracker>>,
    state_sink: Option<SocketStateSink>,
    controller_lifecycle: Arc<ControllerLifecycle>,
    controller_notify: Arc<tokio::sync::Notify>,
    reconnect_published: Arc<AtomicBool>,
    supported: bool,
}

impl Debug for WebSocketReconnectHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(WebSocketReconnectHandle))
            .field(
                "connection_mode",
                &ConnectionMode::from_atomic(&self.connection_mode),
            )
            .field("supported", &self.supported)
            .finish_non_exhaustive()
    }
}

impl WebSocketReconnectHandle {
    /// Requests that the controller replace the active transport.
    ///
    /// An accepted request invalidates registered authentication state, wakes the controller, and
    /// publishes the loss before the replacement can become active. Rejected requests leave the
    /// transport and authentication state unchanged. Handler-mode handles return
    /// [`ReconnectRequestOutcome::Closed`] after the client drops; stream-mode handles always
    /// return [`ReconnectRequestOutcome::Unsupported`].
    #[must_use]
    pub fn request_reconnect(&self) -> ReconnectRequestOutcome {
        if !self.supported {
            return ReconnectRequestOutcome::Unsupported;
        }

        let Some(request) = self.controller_lifecycle.enter_request() else {
            return ReconnectRequestOutcome::Closed;
        };

        let mut request = Some(request);
        request_websocket_reconnect(
            &self.connection_mode,
            &self.reconnect_published,
            self.state_sink.as_ref(),
            &self.auth_tracker,
            &self.controller_notify,
            || drop(request.take()),
        )
    }
}

struct ReconnectPublication<'a> {
    published: &'a AtomicBool,
    controller_notify: &'a tokio::sync::Notify,
}

impl Drop for ReconnectPublication<'_> {
    fn drop(&mut self) {
        self.published.store(true, Ordering::SeqCst);
        self.controller_notify.notify_one();
    }
}

fn request_websocket_reconnect<F>(
    connection_mode: &AtomicU8,
    reconnect_published: &AtomicBool,
    state_sink: Option<&SocketStateSink>,
    auth_tracker: &OnceLock<AuthTracker>,
    controller_notify: &tokio::sync::Notify,
    on_handoff: F,
) -> ReconnectRequestOutcome
where
    F: FnOnce(),
{
    if reconnect_published
        .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return match ConnectionMode::from_atomic(connection_mode) {
            ConnectionMode::Active | ConnectionMode::Reconnect => {
                ReconnectRequestOutcome::AlreadyReconnecting
            }
            ConnectionMode::Disconnect => ReconnectRequestOutcome::Disconnected,
            ConnectionMode::Closed => ReconnectRequestOutcome::Closed,
        };
    }

    let outcome = ConnectionMode::request_reconnect_outcome(connection_mode);
    if outcome != ReconnectRequestOutcome::Accepted {
        reconnect_published.store(true, Ordering::SeqCst);
        return outcome;
    }

    let _publication = ReconnectPublication {
        published: reconnect_published,
        controller_notify,
    };

    if let Some(tracker) = auth_tracker.get() {
        tracker.invalidate();
    }

    controller_notify.notify_one();
    on_handoff();

    if let Some(sink) = state_sink {
        sink.publish_websocket(SocketState::Disconnected);
    }

    ReconnectRequestOutcome::Accepted
}

#[cfg(test)]
mod reconnect_request_tests {
    use std::sync::{Arc, OnceLock, atomic::AtomicU8};

    use rstest::rstest;

    use super::*;

    fn handle(
        mode: ConnectionMode,
        supported: bool,
    ) -> (
        WebSocketReconnectHandle,
        AuthTracker,
        Arc<tokio::sync::Notify>,
    ) {
        let tracker = AuthTracker::new();
        let _receiver = tracker.begin();
        tracker.succeed();
        let auth_tracker = Arc::new(OnceLock::new());
        auth_tracker
            .set(tracker.clone())
            .expect("auth tracker should be unset");
        let notify = Arc::new(tokio::sync::Notify::new());

        let handle = WebSocketReconnectHandle {
            connection_mode: Arc::new(AtomicU8::new(mode.as_u8())),
            auth_tracker,
            state_sink: None,
            controller_lifecycle: Arc::new(ControllerLifecycle::new()),
            controller_notify: Arc::clone(&notify),
            reconnect_published: Arc::new(AtomicBool::new(true)),
            supported,
        };

        (handle, tracker, notify)
    }

    #[rstest]
    #[tokio::test]
    async fn accepted_request_invalidates_auth_and_wakes_controller_once() {
        let (handle, tracker, notify) = handle(ConnectionMode::Active, true);

        assert_eq!(
            handle.request_reconnect(),
            ReconnectRequestOutcome::Accepted
        );
        assert!(!tracker.is_authenticated());
        tokio::time::timeout(Duration::from_millis(10), notify.notified())
            .await
            .expect("accepted request should notify controller");

        let _receiver = tracker.begin();
        tracker.succeed();
        assert_eq!(
            handle.request_reconnect(),
            ReconnectRequestOutcome::AlreadyReconnecting
        );
        assert!(tracker.is_authenticated());
        assert!(
            tokio::time::timeout(Duration::from_millis(10), notify.notified())
                .await
                .is_err(),
            "duplicate request should not notify controller",
        );

        handle
            .connection_mode
            .store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        assert_eq!(
            handle.request_reconnect(),
            ReconnectRequestOutcome::Accepted
        );
        assert!(!tracker.is_authenticated());
        tokio::time::timeout(Duration::from_millis(10), notify.notified())
            .await
            .expect("a later reconnect cycle should notify the controller");
    }

    #[rstest]
    #[case(
        ConnectionMode::Disconnect,
        true,
        ReconnectRequestOutcome::Disconnected
    )]
    #[case(
        ConnectionMode::Reconnect,
        true,
        ReconnectRequestOutcome::AlreadyReconnecting
    )]
    #[case(ConnectionMode::Closed, true, ReconnectRequestOutcome::Closed)]
    #[case(ConnectionMode::Active, false, ReconnectRequestOutcome::Unsupported)]
    #[tokio::test]
    async fn rejected_request_preserves_auth_and_does_not_wake_controller(
        #[case] mode: ConnectionMode,
        #[case] supported: bool,
        #[case] expected: ReconnectRequestOutcome,
    ) {
        let (handle, tracker, notify) = handle(mode, supported);

        assert_eq!(handle.request_reconnect(), expected);
        assert!(tracker.is_authenticated());
        assert!(
            tokio::time::timeout(Duration::from_millis(10), notify.notified())
                .await
                .is_err(),
            "rejected request should not notify controller",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn reconnect_loss_callback_rejects_nested_request() {
        let connection_mode = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let controller_notify = Arc::new(tokio::sync::Notify::new());
        let handle_slot = Arc::new(OnceLock::<WebSocketReconnectHandle>::new());
        let handle_slot_callback = Arc::clone(&handle_slot);
        let nested_outcomes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let nested_outcomes_callback = Arc::clone(&nested_outcomes);
        let states = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
            nested_outcomes_callback
                .lock()
                .push(handle_slot_callback.get().unwrap().request_reconnect());
        });

        let handle = WebSocketReconnectHandle {
            connection_mode,
            auth_tracker: Arc::new(OnceLock::new()),
            state_sink: Some(sink),
            controller_lifecycle: Arc::new(ControllerLifecycle::new()),
            controller_notify,
            reconnect_published: Arc::new(AtomicBool::new(true)),
            supported: true,
        };

        handle_slot.set(handle.clone()).unwrap();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            _ = result_tx.send(handle.request_reconnect());
        });

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), result_rx)
                .await
                .expect("reentrant reconnect callback deadlocked")
                .unwrap(),
            ReconnectRequestOutcome::Accepted
        );
        assert_eq!(
            *nested_outcomes.lock(),
            vec![ReconnectRequestOutcome::AlreadyReconnecting]
        );
        assert_eq!(*states.lock(), vec![SocketState::Disconnected]);
    }

    #[rstest]
    fn closed_stream_handle_remains_unsupported() {
        let (handle, tracker, _notify) = handle(ConnectionMode::Closed, false);
        handle.controller_lifecycle.close_and_abort();

        assert_eq!(
            handle.request_reconnect(),
            ReconnectRequestOutcome::Unsupported
        );
        assert!(tracker.is_authenticated());
    }
}

impl Debug for WebSocketClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(WebSocketClient)).finish()
    }
}

#[bon::bon]
impl WebSocketClient {
    /// Returns a builder for a websocket client in **stream mode**.
    ///
    /// Calling `connect` returns a stream that the caller owns and reads from directly. Automatic
    /// reconnection is **disabled** because the reader cannot be replaced internally. On
    /// disconnection, the client transitions to CLOSED state and the caller must manually create a
    /// new connection.
    ///
    /// Use stream mode when you need custom reconnection logic, direct control over message
    /// reading, or fine-grained backpressure handling.
    ///
    /// `default_quota` and `keyed_quotas` limit outgoing messages. `state_sink` reports transport
    /// availability changes.
    ///
    /// See [`WebSocketConfig`] documentation for comparison with handler mode.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection cannot be established.
    #[builder(
        builder_type = WebSocketClientStreamBuilder,
        finish_fn = connect
    )]
    pub async fn stream_builder(
        config: WebSocketConfig,
        #[builder(default)] keyed_quotas: Vec<(String, Quota)>,
        default_quota: Option<Quota>,
        state_sink: Option<SocketStateSink>,
    ) -> Result<(MessageReader, Self), TransportError> {
        install_cryptographic_provider();
        validate_honored_inbound_limits(&config)?;

        // Create a single connection and split it, respecting configured headers.
        // The connection attempt bound is a fixed default: stream mode documents reconnect_* fields as ignored
        let connect_timeout = Duration::from_secs(10);

        let (writer, reader) = WebSocketClientInner::connect_with_config(
            &config,
            UpgradeHeaders {
                base: config.headers.clone(),
                provider: None,
            },
            None,
            connect_timeout,
            "connection",
        )
        .await?;

        // Create inner without connecting (we'll provide the writer)
        let inner =
            WebSocketClientInner::new_with_writer_and_state_sink(config, writer, state_sink)?;
        let rate_limiter = Self::resolve_rate_limiter(default_quota, keyed_quotas, None)?;

        Ok((reader, Self::from_inner(inner, rate_limiter)))
    }

    /// Returns a builder for a websocket client in **handler mode**.
    ///
    /// The handler is called for each incoming message on an internal task.
    /// Automatic reconnection is **enabled** with exponential backoff. On disconnection,
    /// the client automatically attempts to reconnect and replaces the internal reader
    /// (the handler continues working seamlessly).
    ///
    /// Use handler mode for simplified connection management, automatic reconnection, or
    /// callback-based message handling.
    ///
    /// See [`WebSocketConfig`] documentation for comparison with stream mode.
    ///
    /// Set `rate_limiter` to share message quota state across clients. Otherwise, the client
    /// creates one from `default_quota` and `keyed_quotas`. `connection_rate_limiter` gates the
    /// initial connection and reconnects using `connection_rate_keys`.
    /// If a quota change leaves a connection rate-limit key repeated beyond its burst capacity,
    /// the client closes on its next automatic reconnect attempt.
    ///
    /// Without `initial_connect_retry_policy` the builder makes exactly one connection attempt.
    /// With one, failures classified as retryable are retried up to its `max_attempts`; see
    /// [`InitialConnectRetryPolicy`] for which failures return before that bound is reached.
    ///
    /// `cancellation_token` aborts the initial connection only, and is observed during the
    /// connection rate-limit wait, the dial itself, and each backoff delay. It has no effect once
    /// this function returns a client: use [`WebSocketClient::disconnect`] to stop an established one, whose
    /// reconnect loop the token does not govern.
    ///
    /// Set `close_handler` to observe peer close frames and decide whether automatic reconnection
    /// continues. Close frames are not delivered to the message handler.
    ///
    /// The message handler is required:
    ///
    /// ```compile_fail
    /// use nautilus_network::websocket::{WebSocketClient, WebSocketConfig};
    ///
    /// let config: WebSocketConfig = unimplemented!();
    /// let _ = WebSocketClient::builder().config(config).connect();
    /// ```
    ///
    /// Set `header_provider` to supply [per-upgrade headers](WebSocketHeaderProvider) for
    /// the initial connection and automatic replacements.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The configuration is invalid or the connection cannot be established.
    /// - A shared rate limiter is combined with quota configuration.
    /// - The connection rate limiter and its keys are not configured together.
    /// - A connection rate-limit key repeats beyond its burst capacity.
    #[builder(finish_fn = connect)]
    pub async fn builder(
        config: WebSocketConfig,
        message_handler: MessageHandler,
        ping_handler: Option<PingHandler>,
        close_handler: Option<CloseHandler>,
        #[builder(default)] keyed_quotas: Vec<(String, Quota)>,
        default_quota: Option<Quota>,
        rate_limiter: Option<Arc<RateLimiter<Ustr, MonotonicClock>>>,
        state_sink: Option<SocketStateSink>,
        connection_rate_limiter: Option<Arc<RateLimiter<Ustr, MonotonicClock>>>,
        #[builder(default)] connection_rate_keys: Arc<[Ustr]>,
        initial_connect_retry_policy: Option<InitialConnectRetryPolicy>,
        cancellation_token: Option<CancellationToken>,
        header_provider: Option<WebSocketHeaderProvider>,
    ) -> Result<Self, TransportError> {
        let rate_limiter = Self::resolve_rate_limiter(default_quota, keyed_quotas, rate_limiter)?;
        let connection_rate_limit =
            Self::resolve_connection_rate_limit(connection_rate_limiter, connection_rate_keys)?;
        Self::connect_with_handler_scoped(
            config,
            IncomingHandler::Message(message_handler),
            ping_handler.map(IncomingPingHandler::Ping),
            close_handler,
            rate_limiter,
            state_sink,
            connection_rate_limit,
            InitialConnectOptions {
                retry_policy: initial_connect_retry_policy,
                cancellation_token,
                header_provider,
            },
        )
        .await
    }

    /// Returns a builder for a handler-mode client whose messages carry connection ownership.
    ///
    /// The initial connection has epoch `0`. Each replacement connection increments the epoch,
    /// and both its incoming messages and `RECONNECTED` notification carry that new value. Use
    /// [`Self::send_text_on_connection`] or [`Self::send_bytes_on_connection`] to bind an
    /// outgoing message to one of those epochs.
    /// Rate-limit, state, initial-connect retry, cancellation and
    /// [header provider](WebSocketHeaderProvider) options match [`Self::builder`].
    /// Set either `ping_handler` or `epoch_ping_handler` when custom ping handling is required.
    /// `close_handler` has the same behavior as [`Self::builder`].
    ///
    /// The epoch handler is required:
    ///
    /// ```compile_fail
    /// use nautilus_network::websocket::{WebSocketClient, WebSocketConfig};
    ///
    /// let config: WebSocketConfig = unimplemented!();
    /// let _ = WebSocketClient::epoch_builder().config(config).connect();
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The configuration is invalid or the connection cannot be established.
    /// - A shared rate limiter is combined with quota configuration.
    /// - The connection rate limiter and its keys are not configured together.
    /// - A connection rate-limit key repeats beyond its burst capacity.
    /// - Both `ping_handler` and `epoch_ping_handler` are configured.
    #[builder(
        builder_type = WebSocketClientEpochBuilder,
        finish_fn = connect
    )]
    pub async fn epoch_builder(
        config: WebSocketConfig,
        epoch_handler: EpochMessageHandler,
        ping_handler: Option<PingHandler>,
        epoch_ping_handler: Option<EpochPingHandler>,
        close_handler: Option<CloseHandler>,
        #[builder(default)] keyed_quotas: Vec<(String, Quota)>,
        default_quota: Option<Quota>,
        rate_limiter: Option<Arc<RateLimiter<Ustr, MonotonicClock>>>,
        state_sink: Option<SocketStateSink>,
        connection_rate_limiter: Option<Arc<RateLimiter<Ustr, MonotonicClock>>>,
        #[builder(default)] connection_rate_keys: Arc<[Ustr]>,
        initial_connect_retry_policy: Option<InitialConnectRetryPolicy>,
        cancellation_token: Option<CancellationToken>,
        header_provider: Option<WebSocketHeaderProvider>,
    ) -> Result<Self, TransportError> {
        let ping_handler = match (ping_handler, epoch_ping_handler) {
            (Some(_), Some(_)) => {
                return Err(TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Cannot configure both ping_handler and epoch_ping_handler",
                )));
            }
            (Some(handler), None) => Some(IncomingPingHandler::Ping(handler)),
            (None, Some(handler)) => Some(IncomingPingHandler::Epoch(handler)),
            (None, None) => None,
        };

        let rate_limiter = Self::resolve_rate_limiter(default_quota, keyed_quotas, rate_limiter)?;
        let connection_rate_limit =
            Self::resolve_connection_rate_limit(connection_rate_limiter, connection_rate_keys)?;
        Self::connect_with_handler_scoped(
            config,
            IncomingHandler::Epoch(epoch_handler),
            ping_handler,
            close_handler,
            rate_limiter,
            state_sink,
            connection_rate_limit,
            InitialConnectOptions {
                retry_policy: initial_connect_retry_policy,
                cancellation_token,
                header_provider,
            },
        )
        .await
    }

    fn resolve_connection_rate_limit(
        rate_limiter: Option<Arc<RateLimiter<Ustr, MonotonicClock>>>,
        keys: Arc<[Ustr]>,
    ) -> Result<Option<ConnectionRateLimit>, TransportError> {
        if rate_limiter.is_none() && !keys.is_empty() {
            return Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Connection rate keys require a connection rate limiter",
            )));
        }

        if rate_limiter.is_some() && keys.is_empty() {
            return Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Connection rate limiter requires at least one connection rate key",
            )));
        }

        Ok(rate_limiter.map(|limiter| ConnectionRateLimit { limiter, keys }))
    }

    fn resolve_rate_limiter(
        default_quota: Option<Quota>,
        keyed_quotas: Vec<(String, Quota)>,
        rate_limiter: Option<Arc<RateLimiter<Ustr, MonotonicClock>>>,
    ) -> Result<Arc<RateLimiter<Ustr, MonotonicClock>>, TransportError> {
        if let Some(rate_limiter) = rate_limiter {
            if default_quota.is_some() || !keyed_quotas.is_empty() {
                return Err(TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Cannot combine a shared rate limiter with quota configuration",
                )));
            }

            return Ok(rate_limiter);
        }

        let keyed_quotas = keyed_quotas
            .into_iter()
            .map(|(key, quota)| (Ustr::from(&key), quota))
            .collect();
        Ok(Arc::new(RateLimiter::new_with_quota(
            default_quota,
            keyed_quotas,
        )))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "handler delivery and connection controls are independent options"
    )]
    async fn connect_with_handler_scoped(
        config: WebSocketConfig,
        handler: IncomingHandler,
        ping_handler: Option<IncomingPingHandler>,
        close_handler: Option<CloseHandler>,
        rate_limiter: Arc<RateLimiter<Ustr, MonotonicClock>>,
        state_sink: Option<SocketStateSink>,
        connection_rate_limit: Option<ConnectionRateLimit>,
        initial_connect_options: InitialConnectOptions,
    ) -> Result<Self, TransportError> {
        log::debug!("Connecting");
        let inner = WebSocketClientInner::connect_url_with_handler(
            config,
            Some(handler),
            ping_handler,
            close_handler,
            state_sink,
            connection_rate_limit,
            initial_connect_options,
        )
        .await?;

        Ok(Self::from_inner(inner, rate_limiter))
    }

    fn from_inner(
        inner: WebSocketClientInner,
        rate_limiter: Arc<RateLimiter<Ustr, MonotonicClock>>,
    ) -> Self {
        let connection_mode = Arc::clone(&inner.connection_mode);
        let connection_epoch = Arc::clone(&inner.connection_epoch);
        let state_notify = Arc::clone(&inner.state_notify);
        let controller_notify = Arc::clone(&inner.controller_notify);
        let reconnect_published = Arc::clone(&inner.reconnect_published);
        let writer_tx = inner.writer_tx.clone();
        let connect_timeout = inner.connect_timeout;
        let auth_tracker = Arc::clone(&inner.auth_tracker);
        let reconnect_buffer_waits_for_auth = Arc::clone(&inner.reconnect_buffer_waits_for_auth);
        let reconnect_headers = inner.reconnect_headers.clone();
        let state_sink = inner.state_sink.clone();
        // Stream mode has no handler, so only handler mode supports reconnect requests
        let reconnect_supported = inner.handler.is_some();
        let controller_lifecycle = Arc::new(ControllerLifecycle::new());

        let controller_task = Self::spawn_controller_task(inner, Arc::clone(&controller_lifecycle));
        let abort_handle = controller_task.abort_handle();
        controller_lifecycle.set_abort(move || abort_handle.abort());

        Self {
            controller_task,
            connection_mode,
            connection_epoch,
            state_notify,
            connect_timeout,
            rate_limiter,
            writer_tx,
            auth_tracker,
            reconnect_buffer_waits_for_auth,
            reconnect_headers,
            state_sink,
            controller_lifecycle,
            controller_notify,
            reconnect_published,
            reconnect_supported,
        }
    }

    /// Returns shared base headers used by future automatic reconnect attempts.
    ///
    /// A configured [header provider](WebSocketHeaderProvider) can override these headers for
    /// an individual upgrade.
    #[must_use]
    pub fn reconnect_headers(&self) -> ReconnectHeaders {
        self.reconnect_headers.clone()
    }

    /// Returns a cloneable handle to this client's reconnect controller.
    #[must_use]
    pub fn reconnect_handle(&self) -> WebSocketReconnectHandle {
        WebSocketReconnectHandle {
            connection_mode: Arc::clone(&self.connection_mode),
            auth_tracker: Arc::clone(&self.auth_tracker),
            state_sink: self.state_sink.clone(),
            controller_lifecycle: Arc::clone(&self.controller_lifecycle),
            controller_notify: Arc::clone(&self.controller_notify),
            reconnect_published: Arc::clone(&self.reconnect_published),
            supported: self.reconnect_supported,
        }
    }

    /// Requests that the controller replace the active transport.
    ///
    /// Returns `true` only when this call transitions a handler-mode client from active to
    /// reconnecting. Stream-mode, duplicate, disconnecting, and closed requests return `false`.
    #[must_use]
    pub fn request_reconnect(&self) -> bool {
        self.reconnect_handle().request_reconnect() == ReconnectRequestOutcome::Accepted
    }

    /// Returns the current connection mode.
    #[must_use]
    pub fn connection_mode(&self) -> ConnectionMode {
        ConnectionMode::from_atomic(&self.connection_mode)
    }

    /// Returns the ownership epoch of the current connection.
    ///
    /// A connection keeps one epoch for its lifetime. The value increments when the writer swaps
    /// to a replacement connection.
    #[must_use]
    pub fn connection_epoch(&self) -> u64 {
        self.connection_epoch.load(Ordering::Acquire)
    }

    /// Returns a clone of the connection mode atomic for external state tracking.
    ///
    /// This allows adapter clients to track connection state across reconnections
    /// without message-passing delays.
    #[must_use]
    pub fn connection_mode_atomic(&self) -> Arc<AtomicU8> {
        Arc::clone(&self.connection_mode)
    }

    /// Returns shared read access to the current connection epoch.
    ///
    /// Callers must treat the returned atomic as read-only. The WebSocket writer task exclusively
    /// advances it when installing a replacement connection.
    #[must_use]
    pub fn connection_epoch_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.connection_epoch)
    }

    /// Returns whether the client connection is active.
    ///
    /// Returns `true` if the client is connected and has not been signaled to disconnect.
    /// The client will automatically retry connection based on its configuration.
    #[inline]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.connection_mode().is_active()
    }

    /// Returns whether the controller task has stopped.
    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        self.controller_task.is_finished()
    }

    /// Returns whether the client is reconnecting.
    ///
    /// Returns `true` if the client lost connection and is attempting to reestablish it.
    /// The client will automatically retry connection based on its configuration.
    #[inline]
    #[must_use]
    pub fn is_reconnecting(&self) -> bool {
        self.connection_mode().is_reconnect()
    }

    /// Registers an [`AuthTracker`] with the client.
    ///
    /// When the controller detects a dead connection and transitions to
    /// `Reconnect`, it calls `invalidate()` on the tracker so that any
    /// pending authenticated sends see the state change immediately. Terminal
    /// transitions fail the tracker so pending auth waits can terminate.
    /// Set `reconnect_buffer_waits_for_auth` for clients that must not replay
    /// buffered messages until the next session authenticates.
    ///
    /// Call this once after construction, before any authenticated sends.
    pub fn set_auth_tracker(&self, tracker: AuthTracker, reconnect_buffer_waits_for_auth: bool) {
        let _ = self.auth_tracker.set(tracker);
        self.reconnect_buffer_waits_for_auth
            .store(reconnect_buffer_waits_for_auth, Ordering::Release);
    }

    /// Returns whether the client is disconnecting.
    ///
    /// Returns `true` if the client is in disconnect mode.
    #[inline]
    #[must_use]
    pub fn is_disconnecting(&self) -> bool {
        self.connection_mode().is_disconnect()
    }

    /// Returns whether the client is closed.
    ///
    /// Returns `true` if the client has been explicitly disconnected or reached
    /// maximum reconnection attempts. In this state, the client cannot be reused
    /// and a new client must be created for further connections.
    #[inline]
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.connection_mode().is_closed()
    }

    /// Checks whether the connection is in a terminal state (disconnecting or closed).
    ///
    /// Single atomic load to fail fast before rate limiting or waiting.
    #[inline]
    fn check_not_terminal(&self) -> Result<(), SendError> {
        match self.connection_mode() {
            ConnectionMode::Disconnect | ConnectionMode::Closed => Err(SendError::Closed),
            _ => Ok(()),
        }
    }

    /// Waits for rate limiter quota, aborting early if connection enters a terminal state.
    async fn await_rate_limit_or_closed(&self, keys: Option<&[Ustr]>) -> Result<(), SendError> {
        const CHECK_INTERVAL_MS: u64 = 100;

        tokio::select! {
            biased;
            result = self.rate_limiter.await_keys_ready(keys) => {
                result.map_err(|e| SendError::InvalidInput(e.to_string()))
            }
            () = async {
                loop {
                    // Enable before the state check: an unpolled Notified is unregistered and misses notifies
                    let mut notified = pin!(self.state_notify.notified());
                    notified.as_mut().enable();

                    if self.connection_mode().is_terminal() {
                        break;
                    }
                    tokio::select! {
                        biased;
                        () = notified => {}
                        () = dst::time::sleep(Duration::from_millis(CHECK_INTERVAL_MS)) => {}
                    }
                }
            } => Err(SendError::Closed),
        }
    }

    /// Waits for the client to become active before sending.
    ///
    /// Uses `state_notify` for event-driven wakeup so sends resume immediately
    /// after reconnection completes. A fallback interval guards against missed
    /// notifications.
    async fn wait_for_active(&self) -> Result<(), SendError> {
        const FALLBACK_INTERVAL_MS: u64 = 100;

        let mode = self.connection_mode();
        if mode.is_active() {
            return Ok(());
        }

        if mode.is_terminal() {
            return Err(SendError::Closed);
        }

        log::debug!("Waiting for client to become ACTIVE before sending...");

        let fallback_interval = Duration::from_millis(FALLBACK_INTERVAL_MS);

        dst::time::timeout(self.connect_timeout, async {
            loop {
                // Enable before the state check: an unpolled Notified is unregistered and misses notifies
                let mut notified = pin!(self.state_notify.notified());
                notified.as_mut().enable();

                let mode = self.connection_mode();
                if mode.is_active() {
                    return Ok(());
                }

                if mode.is_terminal() {
                    return Err(());
                }

                tokio::select! {
                    biased;
                    () = notified => {}
                    () = dst::time::sleep(fallback_interval) => {}
                }
            }
        })
        .await
        .map_err(|_| SendError::Timeout)?
        .map_err(|()| SendError::Closed)
    }

    /// Signals that the caller's reader has observed EOF or a fatal error.
    ///
    /// In stream mode the controller has no visibility into the caller-owned reader.
    /// Call this method when `reader.next().await` returns `None` or an unrecoverable
    /// error so the controller transitions to `Closed` and dependent tasks shut down.
    ///
    /// For peer-initiated close frames (`Message::Close`), use [`disconnect`](Self::disconnect)
    /// instead so the writer can send the close reply before shutting down.
    ///
    /// If an [`AuthTracker`] is registered, this fails pending auth waits.
    ///
    /// This is a no-op if the connection is already closed or disconnecting.
    pub fn notify_closed(&self) {
        let mode = self.connection_mode();
        if mode.is_disconnect() || mode.is_closed() {
            return;
        }

        log::debug!("Stream reader signalled EOF, transitioning to CLOSED");

        if ConnectionMode::close_websocket_on_loss(&self.connection_mode, self.state_sink.as_ref())
        {
            fail_registered_auth(self.auth_tracker.as_ref(), "WebSocket client closed");
            self.state_notify.notify_waiters();
        }
    }

    /// Disconnects the client and waits up to 5 seconds for the controller task to stop.
    ///
    /// On timeout, aborts the controller and waits briefly for it to stop. A controller blocked in
    /// a synchronous handler can still be running when this returns, in which case
    /// [`Self::is_disconnected`] returns `false`.
    ///
    /// If an [`AuthTracker`] is registered, this fails pending auth waits.
    pub async fn disconnect(&self) {
        log::debug!("Disconnecting");

        // A CLOSED client keeps its terminal state; its tracker is already failed
        if ConnectionMode::request_disconnect(&self.connection_mode)
            && let Some(tracker) = self.auth_tracker.get()
        {
            tracker.fail("WebSocket client disconnected");
        }

        self.state_notify.notify_waiters();

        if dst::time::timeout(Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECS), async {
            while !self.is_disconnected() {
                dst::time::sleep(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;
            }
        })
        .await
            == Ok(())
        {
            log::debug!("Controller task finished");
        } else {
            log::warn!("Timeout waiting for controller task to finish");

            if !self.controller_task.is_finished() {
                self.controller_task.abort();
                log_task_aborted("controller");
            }

            self.connection_mode
                .store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);

            // Abort lands at the controller's next poll, which a blocked handler can postpone
            if dst::time::timeout(Duration::from_millis(GRACEFUL_SHUTDOWN_DELAY_MS), async {
                while !self.controller_task.is_finished() {
                    dst::time::sleep(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS))
                        .await;
                }
            })
            .await
            .is_err()
            {
                log::warn!("Controller task still running after abort");
            }
        }
    }

    /// Sends the given text `data` to the server.
    ///
    /// Returns `Ok(())` when the message is enqueued to the writer channel. This does not
    /// guarantee delivery: if a disconnect occurs concurrently, the writer task may drop the
    /// message. During reconnection, messages are buffered and replayed on the new connection.
    ///
    /// # Errors
    ///
    /// Returns an error if a rate-limit key repeats beyond its burst capacity, the writer capacity
    /// is exhausted, or the client cannot send.
    pub async fn send_text(&self, data: String, keys: Option<&[Ustr]>) -> Result<(), SendError> {
        self.check_not_terminal()?;

        self.await_rate_limit_or_closed(keys).await?;
        self.wait_for_active().await?;

        log::trace!("Sending text frame ({} bytes)", data.len());

        let msg = Message::Text(data.into());
        self.writer_tx.send(WriterCommand::Send(msg))
    }

    /// Sends text once if the active connection matches `connection_epoch`.
    ///
    /// The writer rejects the send if reconnection changes ownership before the write. The
    /// message is never replayed on another connection.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - A rate-limit key repeats beyond its burst capacity.
    /// - The shared control allowance is full.
    /// - The client closes.
    /// - The active wait times out before the write starts.
    /// - The expected connection no longer owns the writer.
    /// - The command or transport write fails.
    /// - The write starts but does not complete within the write
    ///   deadline. Delivery is undetermined in that case: the message is not replayed, and it
    ///   must not be resent blindly.
    pub async fn send_text_on_connection(
        &self,
        data: String,
        keys: Option<&[Ustr]>,
        connection_epoch: u64,
    ) -> Result<(), SendError> {
        self.check_not_terminal()?;
        self.await_rate_limit_or_closed(keys).await?;
        self.wait_for_active().await?;

        log::trace!(
            "Sending text frame once: epoch={connection_epoch} ({} bytes)",
            data.len()
        );

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::Text(data.into()),
                connection_epoch,
                response_tx,
            })?;

        response_rx
            .await
            .map_err(|e| SendError::BrokenPipe(e.to_string()))?
    }

    /// Sends a pong frame back to the server when the connection is active.
    ///
    /// The pong is skipped silently if the connection is not active when called:
    /// a pong belongs to the connection whose ping caused it, so this method does
    /// not wait for reconnection before enqueueing it.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The payload exceeds 125 bytes, the RFC 6455 control-frame limit.
    /// - The writer channel is broken or its control allowance is full.
    #[allow(unknown_lints, reason = "Clippy lint is unavailable on Rust 1.97")]
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "skipping instead of waiting removes the only await; the signature is public API shared with the other send methods"
    )]
    pub async fn send_pong(&self, data: Vec<u8>) -> Result<(), SendError> {
        validate_pong_payload(&data)?;

        if !self.connection_mode().is_active() {
            log::debug!("Skipping pong: connection not active");
            return Ok(());
        }

        log::trace!("Sending pong frame ({} bytes)", data.len());

        self.writer_tx
            .send_control(WriterCommand::Send(Message::Pong(data.into())))
    }

    /// Sends a pong if the connection that received its ping is still active.
    ///
    /// The pong is skipped silently if the connection is inactive or its epoch has changed.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The payload exceeds 125 bytes, the RFC 6455 control-frame limit.
    /// - The writer channel is broken or its control allowance is full.
    #[allow(unknown_lints, reason = "Clippy lint is unavailable on Rust 1.97")]
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the public send API is async even though this method only enqueues"
    )]
    pub async fn send_pong_on_connection(
        &self,
        data: Vec<u8>,
        connection_epoch: u64,
    ) -> Result<(), SendError> {
        validate_pong_payload(&data)?;

        if !self.connection_mode().is_active() {
            log::debug!("Skipping pong: connection not active");
            return Ok(());
        }

        log::trace!(
            "Sending pong frame once: epoch={connection_epoch} ({} bytes)",
            data.len()
        );

        self.writer_tx
            .send_control(WriterCommand::SendPongOnConnection {
                data,
                connection_epoch,
            })
    }

    /// Sends the given bytes `data` to the server.
    ///
    /// Returns `Ok(())` when the message is enqueued to the writer channel. This does not
    /// guarantee delivery: if a disconnect occurs concurrently, the writer task may drop the
    /// message. During reconnection, messages are buffered and replayed on the new connection.
    ///
    /// # Errors
    ///
    /// Returns an error if a rate-limit key repeats beyond its burst capacity, the writer capacity
    /// is exhausted, or the client cannot send.
    pub async fn send_bytes(&self, data: Vec<u8>, keys: Option<&[Ustr]>) -> Result<(), SendError> {
        self.check_not_terminal()?;

        self.await_rate_limit_or_closed(keys).await?;
        self.wait_for_active().await?;

        log::trace!("Sending binary frame ({} bytes)", data.len());

        let msg = Message::Binary(data.into());
        self.writer_tx.send(WriterCommand::Send(msg))
    }

    /// Sends bytes once if the active connection matches `connection_epoch`.
    ///
    /// The writer rejects the send if reconnection changes ownership before the write. The
    /// message is never replayed on another connection.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - A rate-limit key repeats beyond its burst capacity.
    /// - The shared control allowance is full.
    /// - The client closes.
    /// - The active wait times out before the write starts.
    /// - The expected connection no longer owns the writer.
    /// - The command or transport write fails.
    /// - The write starts but does not complete within the write
    ///   deadline. Delivery is undetermined in that case: the message is not replayed, and it
    ///   must not be resent blindly.
    pub async fn send_bytes_on_connection(
        &self,
        data: Vec<u8>,
        keys: Option<&[Ustr]>,
        connection_epoch: u64,
    ) -> Result<(), SendError> {
        self.check_not_terminal()?;
        self.await_rate_limit_or_closed(keys).await?;
        self.wait_for_active().await?;

        log::trace!(
            "Sending binary frame once: epoch={connection_epoch} ({} bytes)",
            data.len()
        );

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::Binary(data.into()),
                connection_epoch,
                response_tx,
            })?;

        response_rx
            .await
            .map_err(|e| SendError::BrokenPipe(e.to_string()))?
    }

    /// Sends a close message to the server.
    ///
    /// # Errors
    ///
    /// Returns an error if the shared control allowance is full, or if the client cannot send.
    pub async fn send_close_message(&self) -> Result<(), SendError> {
        self.wait_for_active().await?;

        let msg = Message::Close(None);
        self.writer_tx.send_control(WriterCommand::Send(msg))
    }

    fn spawn_controller_task(
        mut inner: WebSocketClientInner,
        controller_lifecycle: Arc<ControllerLifecycle>,
    ) -> dst::task::JoinHandle<()> {
        // Separate handles: the reconnect future borrows `inner` mutably while these stay readable
        let connection_mode = Arc::clone(&inner.connection_mode);
        let state_notify = Arc::clone(&inner.state_notify);
        let auth_tracker = Arc::clone(&inner.auth_tracker);
        let controller_notify = Arc::clone(&inner.controller_notify);
        let reconnect_published = Arc::clone(&inner.reconnect_published);

        dst::task::spawn(async move {
            let _activity = controller_lifecycle.activity();
            log_task_started("controller");

            let fallback_interval = Duration::from_millis(CONTROLLER_FALLBACK_INTERVAL_MS);
            let mut reconnected_at = None;

            loop {
                tokio::select! {
                    biased;
                    () = controller_notify.notified() => {}
                    () = state_notify.notified() => {}
                    () = dst::time::sleep(fallback_interval) => {}
                }

                let mut mode = ConnectionMode::from_atomic(&connection_mode);

                if mode.is_disconnect() {
                    log::debug!("Disconnecting");

                    let timeout = Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECS);
                    if dst::time::timeout(timeout, async {
                        // Delay awaiting graceful shutdown
                        dst::time::sleep(Duration::from_millis(GRACEFUL_SHUTDOWN_DELAY_MS)).await;

                        if let Some(read_fence) = inner.read_fence.take() {
                            read_fence.invalidate();
                        }

                        if let Some(task) = &inner.read_task
                            && !task.is_finished()
                        {
                            task.abort();
                            log_task_aborted("read");
                        }

                        inner.abort_heartbeat_task();

                        // Dropping inner aborts the writer, so let it finish its bounded close
                        _ = (&mut inner.write_task).await;
                    })
                    .await
                    .is_err()
                    {
                        log::warn!("Shutdown timed out after {}s", timeout.as_secs());
                    }

                    log::debug!("Closed");
                    break; // Controller finished
                }

                if mode.is_closed() {
                    log::debug!("Connection closed");
                    fail_registered_auth(auth_tracker.as_ref(), "WebSocket client closed");
                    state_notify.notify_waiters();
                    break;
                }

                if mode.is_active() && !inner.is_alive() {
                    let target = if inner.handler.is_none() {
                        ConnectionMode::Closed
                    } else {
                        ConnectionMode::Reconnect
                    };

                    let transitioned = if target.is_closed() {
                        ConnectionMode::close_websocket_on_loss(
                            &connection_mode,
                            inner.state_sink.as_ref(),
                        )
                    } else {
                        request_websocket_reconnect(
                            &connection_mode,
                            &reconnect_published,
                            inner.state_sink.as_ref(),
                            &auth_tracker,
                            &controller_notify,
                            || {},
                        ) == ReconnectRequestOutcome::Accepted
                    };

                    if transitioned {
                        if target.is_closed() {
                            fail_registered_auth(auth_tracker.as_ref(), "WebSocket client closed");
                        }

                        log::info!("Detected dead connection, transitioning to {target:?}");
                    }

                    mode = ConnectionMode::from_atomic(&connection_mode);
                }

                if mode.is_reconnect() {
                    if let Some(tracker) = auth_tracker.get() {
                        tracker.invalidate();
                    }

                    let reconnect_uptime = reconnected_at
                        .take()
                        .map(|started: dst::time::Instant| started.elapsed());
                    let previous_reconnect_stable = reconnect_uptime
                        .is_some_and(|uptime| uptime >= RECONNECT_STABILITY_THRESHOLD);

                    if previous_reconnect_stable {
                        inner.backoff.reset();
                        inner.reconnect_attempt_count = 0;
                        log::debug!(
                            "WebSocket remained active for at least {}s, resetting reconnect cycle",
                            RECONNECT_STABILITY_THRESHOLD.as_secs()
                        );
                    }

                    if let Some(max_attempts) = inner.reconnect_max_attempts
                        && inner.reconnect_attempt_count >= max_attempts
                    {
                        log::error!(
                            "Max reconnection attempts ({max_attempts}) exceeded, transitioning to CLOSED"
                        );
                        connection_mode.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
                        fail_registered_auth(
                            auth_tracker.as_ref(),
                            "WebSocket reconnect attempts exhausted",
                        );
                        state_notify.notify_waiters();
                        break;
                    }

                    let backoff_delay = if reconnect_uptime.is_some() && !previous_reconnect_stable
                    {
                        inner.backoff.next_duration()
                    } else {
                        Duration::ZERO
                    };

                    let duration = inner.reconnect_throttle.gated_delay(backoff_delay);
                    if !wait_backoff(duration, &connection_mode, &state_notify).await {
                        continue;
                    }

                    inner.reconnect_attempt_count += 1;
                    inner.reconnect_throttle.record_attempt();
                    log::debug!(
                        "Reconnection attempt {} of {}",
                        inner.reconnect_attempt_count,
                        inner
                            .reconnect_max_attempts
                            .map_or_else(|| "unlimited".to_string(), |m| m.to_string())
                    );

                    let reconnect_result = tokio::select! {
                        biased;
                        result = inner.reconnect_with_outcome() => Some(result),
                        () = async {
                            loop {
                                // Register before checking to avoid missing a terminal state notification
                                let mut notified = pin!(state_notify.notified());
                                notified.as_mut().enable();

                                if ConnectionMode::from_atomic(&connection_mode).is_terminal() {
                                    break;
                                }
                                notified.await;
                            }
                        } => None,
                    };

                    match reconnect_result {
                        None => {
                            log::debug!("Reconnect interrupted by terminal state");
                        }
                        Some(Ok(ReconnectOutcome::Reconnected)) => {
                            reconnected_at = Some(dst::time::Instant::now());

                            state_notify.notify_waiters();

                            // The outcome records a completed reconnection; emit recovery
                            // callbacks only while the replacement is still `Active`, not
                            // after a teardown or another drop.
                            if ConnectionMode::from_atomic(&connection_mode).is_active() {
                                if let Some(ref handler) = inner.handler {
                                    handler.handle_reconnected(
                                        inner.connection_epoch.load(Ordering::Acquire),
                                    );
                                }

                                log::debug!("Reconnected successfully");
                            } else {
                                log::debug!("Skipping reconnect handlers due to disconnect state");
                            }
                        }
                        Some(Ok(ReconnectOutcome::Aborted)) => {
                            log::debug!("Reconnect aborted");
                        }
                        Some(Err(e)) => {
                            inner.handle_reconnect_error(e).await;
                        }
                    }
                }
            }

            inner
                .connection_mode
                .store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);

            log_task_stopped("controller");
        })
    }
}

// Returns `false` when a terminal state interrupts the backoff
async fn wait_backoff(
    duration: Duration,
    connection_mode: &AtomicU8,
    state_notify: &tokio::sync::Notify,
) -> bool {
    if duration.is_zero() {
        return true;
    }

    log::warn!("Backing off for {}s...", duration.as_secs_f64());

    if !wait_reconnect_delay(duration, connection_mode, state_notify).await {
        log::debug!("Backoff interrupted by terminal state");
        return false;
    }

    true
}

fn fail_registered_auth(auth_tracker: &OnceLock<AuthTracker>, reason: &str) {
    if let Some(tracker) = auth_tracker.get() {
        tracker.fail(reason);
    }
}

fn validate_pong_payload(data: &[u8]) -> Result<(), SendError> {
    if data.len() > MAX_CONTROL_FRAME_PAYLOAD_BYTES {
        return Err(SendError::InvalidInput(format!(
            "pong payload exceeds {MAX_CONTROL_FRAME_PAYLOAD_BYTES} bytes"
        )));
    }

    Ok(())
}

impl Drop for WebSocketClient {
    fn drop(&mut self) {
        self.connection_mode
            .store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        fail_registered_auth(self.auth_tracker.as_ref(), "WebSocket client closed");
        self.state_notify.notify_waiters();
        self.controller_notify.notify_waiters();
        self.controller_lifecycle.close_and_abort();
    }
}

#[cfg(test)]
#[cfg(not(feature = "turmoil"))]
#[cfg(not(all(feature = "simulation", madsim)))] // These tests drive real localhost sockets
#[cfg(target_os = "linux")] // Only run network tests on Linux (CI stability)
mod tests {
    use std::{
        collections::{HashMap, VecDeque},
        num::NonZeroU32,
        sync::{
            Arc,
            atomic::{AtomicU8, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use axum::{Router, routing::post};
    use futures_util::{SinkExt, StreamExt};
    use log::Level;
    use nautilus_common::testing::wait_until_async;
    use nautilus_core::string::secret::REDACTED;
    use parking_lot::Mutex;
    use rstest::rstest;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::{mpsc, oneshot},
        task::{self, JoinHandle},
    };
    use tokio_tungstenite::{
        accept_async, accept_hdr_async,
        tungstenite::{
            Message as WsMessage,
            handshake::server::{self, Callback},
            http::HeaderValue,
            protocol::frame::{CloseFrame as WsCloseFrame, coding::CloseCode},
        },
    };

    use super::wait_backoff;
    use crate::{
        RECONNECTED, SocketState, SocketStateSink,
        error::SendError,
        http::{HttpClient, Method},
        logging::tests::capture_logs_for,
        mode::{ConnectionMode, ReadSessionFence},
        ratelimiter::quota::Quota,
        transport::{CloseFrame, Message, TransportError},
        websocket::{
            AuthTracker, CloseHandler, InitialConnectRetryPolicy, PingHandler, ReconnectHeaders,
            TransportBackend, WebSocketClient, WebSocketClientInner, WebSocketConfig,
            auth::AuthState,
            types::{WriterCommand, channel_epoch_message_handler, channel_message_handler},
        },
    };

    const SECRET_MARKER: &str = "OUTBOUND_SECRET_MARKER";
    const PING_TRIGGER: &str = "send-test-ping";
    const HOSTILE_CLOSE_TRIGGER: &str = "close-hostile";
    const CODED_CLOSE_TRIGGER: &str = "close-coded";
    const CODED_CLOSE_CODE: u16 = 4003;
    const CODED_CLOSE_REASON: &str = "draining";
    const HOSTILE_CLOSE_REASON: &str = "injected\r\n\u{1b}[31mforged\u{1b}[0m";
    const NETWORK_LOG_TARGETS: &[&str] = &[
        "nautilus_network::http::client",
        "nautilus_network::websocket::client",
    ];

    struct TestServer {
        task: JoinHandle<()>,
        port: u16,
    }

    #[derive(Clone, Debug)]
    struct TestCallback {
        key: String,
        value: HeaderValue,
    }

    impl Callback for TestCallback {
        #[expect(clippy::panic_in_result_fn)]
        fn on_request(
            self,
            request: &server::Request,
            response: server::Response,
        ) -> Result<server::Response, server::ErrorResponse> {
            let _ = response;
            let value = request.headers().get(&self.key);
            assert!(value.is_some());

            if let Some(value) = request.headers().get(&self.key) {
                assert_eq!(value, self.value);
            }

            Ok(response)
        }
    }

    impl TestServer {
        async fn setup() -> Self {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = TcpListener::local_addr(&server).unwrap().port();

            let header_key = "test".to_string();
            let header_value = "test".to_string();

            let test_call_back = TestCallback {
                key: header_key,
                value: HeaderValue::from_str(&header_value).unwrap(),
            };

            let task = task::spawn(async move {
                // Keep accepting connections
                loop {
                    let (conn, _) = server.accept().await.unwrap();
                    let mut websocket = accept_hdr_async(conn, test_call_back.clone())
                        .await
                        .unwrap();

                    task::spawn(async move {
                        while let Some(Ok(msg)) = websocket.next().await {
                            match msg {
                                WsMessage::Text(txt) if txt == "close-now" => {
                                    log::debug!("Forcibly closing from server side");
                                    // This sends a close frame, then stops reading
                                    let _ = websocket.close(None).await;
                                    break;
                                }
                                WsMessage::Text(txt) if txt == HOSTILE_CLOSE_TRIGGER => {
                                    // Close reasons are server-controlled: this one carries a
                                    // forged line break and ANSI color sequences for the log
                                    // sanitization test.
                                    let _ = websocket
                                        .send(WsMessage::Close(Some(WsCloseFrame {
                                            code: CloseCode::Error,
                                            reason: HOSTILE_CLOSE_REASON.into(),
                                        })))
                                        .await;

                                    break;
                                }
                                WsMessage::Text(txt) if txt == CODED_CLOSE_TRIGGER => {
                                    let _ = websocket
                                        .send(WsMessage::Close(Some(WsCloseFrame {
                                            code: CloseCode::from(CODED_CLOSE_CODE),
                                            reason: CODED_CLOSE_REASON.into(),
                                        })))
                                        .await;

                                    break;
                                }
                                WsMessage::Text(txt) if txt == PING_TRIGGER => {
                                    let ping = format!("{SECRET_MARKER}:ping");
                                    if websocket.send(WsMessage::Ping(ping.into())).await.is_err() {
                                        break;
                                    }
                                }
                                // Echo text/binary frames
                                WsMessage::Text(_) | WsMessage::Binary(_) => {
                                    if websocket.send(msg).await.is_err() {
                                        break;
                                    }
                                }
                                // If the client closes, we also break
                                WsMessage::Close(_frame) => {
                                    let _ = websocket.close(None).await;
                                    break;
                                }
                                // Ignore pings/pongs
                                _ => {}
                            }
                        }
                    });
                }
            });

            Self { task, port }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn setup_test_client(port: u16) -> WebSocketClient {
        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![("test".into(), "test".into())],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: None,
            reconnect_delay_initial_ms: None,
            reconnect_backoff_factor: None,
            reconnect_delay_max_ms: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .connect()
            .await
            .expect("Failed to connect")
    }

    #[rstest]
    #[case::handler(false)]
    #[case::stream(true)]
    #[tokio::test]
    async fn test_writer_capacity_from_config(#[case] stream_mode: bool) {
        let server = TestServer::setup().await;
        let config = WebSocketConfig::builder()
            .url(format!("ws://127.0.0.1:{}", server.port))
            .headers(vec![("test".to_string(), "test".to_string())])
            .backend(TransportBackend::Tungstenite)
            .writer_capacity(2)
            .build()
            .unwrap();

        let (client, _reader) = if stream_mode {
            let (reader, client) = WebSocketClient::stream_builder()
                .config(config)
                .connect()
                .await
                .unwrap();
            (client, Some(reader))
        } else {
            let client = WebSocketClient::builder()
                .config(config)
                .message_handler(Arc::new(|_| {}))
                .connect()
                .await
                .unwrap();
            (client, None)
        };

        // Ready sends do not yield on this current-thread runtime, keeping the queue occupied
        client.send_text("first".to_string(), None).await.unwrap();
        client.send_bytes(vec![2], None).await.unwrap();
        let overflow = client.send_text("overflow".to_string(), None).await;

        assert_eq!(client.connection_mode(), ConnectionMode::Active);
        assert!(matches!(overflow, Err(SendError::BufferFull)));
        client.disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_reports_writer_buffer_full() {
        let server = TestServer::setup().await;
        let mut client = setup_test_client(server.port).await;
        let (writer_tx, mut writer_rx) = crate::writer::channel(1);
        client.writer_tx = writer_tx;

        client.send_text("first".to_string(), None).await.unwrap();
        let result = client.send_bytes(vec![2], None).await;
        assert!(matches!(result, Err(SendError::BufferFull)));
        let (command, permit) = writer_rx.recv().await.unwrap();
        assert!(
            matches!(command, WriterCommand::Send(message) if message == Message::text("first"))
        );
        assert!(matches!(
            client.send_text("overflow".to_string(), None).await,
            Err(SendError::BufferFull)
        ));
        drop(permit);
        client.send_bytes(vec![3], None).await.unwrap();
        let (command, _) = writer_rx.recv().await.unwrap();
        assert!(
            matches!(command, WriterCommand::Send(message) if message == Message::Binary(vec![3].into()))
        );
        client.disconnect().await;
    }

    async fn setup_reconnecting_client(port: u16) -> WebSocketClient {
        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(5_000),
            reconnect_delay_initial_ms: Some(1),
            reconnect_backoff_factor: Some(1.0),
            reconnect_delay_max_ms: Some(1),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .connect()
            .await
            .expect("client should connect")
    }

    async fn wait_for_mode(client: &WebSocketClient, expected: ConnectionMode) {
        crate::dst::time::timeout(Duration::from_secs(5), async {
            loop {
                if ConnectionMode::from_atomic(&client.connection_mode) == expected {
                    break;
                }

                crate::dst::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("client should reach expected connection mode");
    }

    async fn setup_http_test_server() -> (JoinHandle<()>, u16) {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();

        let app = Router::new().route(
            "/logging",
            post(|| async {
                (
                    [("x-secret-response", SECRET_MARKER)],
                    format!("{SECRET_MARKER}:response"),
                )
            }),
        );

        let task = task::spawn(async move {
            axum::serve(server, app).await.unwrap();
        });

        (task, port)
    }

    #[rstest]
    #[tokio::test]
    async fn test_network_logs_omit_payload_bodies() {
        let server = TestServer::setup().await;
        let client = setup_test_client(server.port).await;
        let capture = capture_logs_for(NETWORK_LOG_TARGETS).await;
        let binary = format!("{SECRET_MARKER}:binary").into_bytes();
        let binary_marker = format!("{binary:?}");

        client
            .send_text(format!("{SECRET_MARKER}:café"), None)
            .await
            .unwrap();
        client
            .send_text_on_connection(
                format!("{SECRET_MARKER}:owned-é"),
                None,
                client.connection_epoch(),
            )
            .await
            .unwrap();
        client.send_bytes(binary.clone(), None).await.unwrap();
        client
            .send_bytes_on_connection(binary, None, client.connection_epoch())
            .await
            .unwrap();
        client
            .send_text(PING_TRIGGER.to_string(), None)
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if capture.messages().iter().any(|(level, message)| {
                    matches!(level, Level::Trace | Level::Warn)
                        && message == "Received ping frame (27 bytes)"
                }) {
                    break;
                }

                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for inbound WebSocket metadata log");

        let (http_task, http_port) = setup_http_test_server().await;
        let invalid_headers =
            HashMap::from([("x-secret-default".to_string(), format!("{SECRET_MARKER}\n"))]);
        let invalid_header_error = HttpClient::builder()
            .headers(invalid_headers)
            .build()
            .unwrap_err();
        let http_client = HttpClient::builder().build().unwrap();
        let params = HashMap::from([("secret".to_string(), vec![SECRET_MARKER.to_string()])]);
        let headers = HashMap::from([
            (
                "X-Secret-Request".to_string(),
                format!("{SECRET_MARKER}:first"),
            ),
            (
                "x-secret-request".to_string(),
                format!("{SECRET_MARKER}:second"),
            ),
        ]);
        let http_body = format!("{SECRET_MARKER}:http-body").into_bytes();
        http_client
            .request(
                Method::POST,
                format!("http://127.0.0.1:{http_port}/logging"),
                Some(&params),
                Some(headers),
                Some(http_body),
                None,
                None,
            )
            .await
            .unwrap();

        // The initial-connect retry warning names the endpoint, which can carry credentials or
        // signed query data, so it must report the redaction placeholder rather than the URL.
        let rejecting = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rejecting_port = rejecting.local_addr().unwrap().port();

        let rejecting_server = task::spawn(async move {
            loop {
                let (mut stream, _) = rejecting.accept().await.unwrap();
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await.unwrap();
                stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\n")
                    .await
                    .unwrap();
            }
        });

        let retry_config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{rejecting_port}/?token={SECRET_MARKER}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(5_000),
            reconnect_delay_initial_ms: None,
            reconnect_backoff_factor: None,
            reconnect_delay_max_ms: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let retry_error = WebSocketClient::builder()
            .config(retry_config)
            .message_handler(Arc::new(|_| {}))
            .initial_connect_retry_policy(InitialConnectRetryPolicy {
                max_attempts: NonZeroU32::new(2).unwrap(),
                delay_initial: Duration::from_millis(1),
                delay_max: Duration::from_millis(1),
                backoff_factor: 1.0,
                jitter_ms: 0,
            })
            .connect()
            .await
            .expect_err("server always rejects the upgrade");

        rejecting_server.abort();

        assert!(
            matches!(retry_error, TransportError::UpgradeRejected(503)),
            "expected a 503 upgrade rejection, was: {retry_error:?}"
        );

        let messages: Vec<_> = capture
            .messages()
            .into_iter()
            .filter(|(level, message)| {
                matches!(level, Level::Trace | Level::Warn)
                    && (message.starts_with("Sending ")
                        || message.starts_with("Received ")
                        || message.starts_with("Replaced ")
                        || message.starts_with("WebSocket connection attempt "))
            })
            .map(|(_, message)| message)
            .collect();

        let invalid_header_message = invalid_header_error.to_string();

        // Asserted positively so the blanket secret assertion below cannot pass vacuously by
        // capturing no warning at all.
        let retry_warning = messages
            .iter()
            .find(|message| message.starts_with("WebSocket connection attempt 1/2 "))
            .expect("initial-connect retry warning was not captured");
        assert!(
            retry_warning.contains(REDACTED),
            "retry warning omitted the redaction placeholder: {retry_warning}"
        );

        assert!(
            messages.iter().all(|message| {
                !message.contains(SECRET_MARKER) && !message.contains(&binary_marker)
            }),
            "network logs exposed the secret marker: {messages:?}"
        );
        assert!(
            !invalid_header_message.contains(SECRET_MARKER),
            "invalid header error exposed the secret marker: {invalid_header_message}"
        );
        assert!(
            invalid_header_message.contains("x-secret-default"),
            "invalid header error omitted safe header metadata: {invalid_header_message}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message == "Sending text frame (28 bytes)"),
            "text send metadata missing or inaccurate: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| { message == "Sending text frame once: epoch=0 (31 bytes)" }),
            "ownership-bound text metadata missing or inaccurate: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message == "Sending binary frame (29 bytes)"),
            "binary send metadata missing or inaccurate: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message == "Sending binary frame once: epoch=0 (29 bytes)"),
            "ownership-bound binary metadata missing or inaccurate: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message == "Received text frame (28 bytes)"),
            "text receive metadata missing or inaccurate: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message == "Received text frame (31 bytes)"),
            "ownership-bound text receive metadata missing or inaccurate: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message == "Received message <binary> 29 bytes"),
            "binary receive metadata missing or inaccurate: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message == "Received ping frame (27 bytes)"),
            "ping receive metadata missing or inaccurate: {messages:?}"
        );
        // Two caller headers plus the `accept-encoding: gzip` added for buffered requests
        assert!(
            messages.iter().any(|message| {
                message
                    == "Sending HTTP request: method=POST extra_headers=3 query_bytes=29 \
                        body_bytes=32"
            }),
            "HTTP request metadata missing or inaccurate: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message == "Replaced duplicate request header 'x-secret-request'"),
            "duplicate header metadata missing: {messages:?}"
        );
        assert!(
            messages.iter().any(|message| {
                message.starts_with("Received HTTP response: status=200 OK headers=")
                    && message.ends_with(" body_bytes=31")
            }),
            "HTTP response metadata missing or inaccurate: {messages:?}"
        );

        client.disconnect().await;
        http_task.abort();
    }

    // A pong belongs to the connection whose ping caused it: while the
    // replacement handshake is gated the pong must be dropped rather than
    // waited on, and the next pong must ride the new connection.
    #[rstest]
    #[tokio::test]
    async fn test_send_pong_skips_gated_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (second_accepted_tx, second_accepted_rx) = oneshot::channel();
        let (handshake_gate_tx, handshake_gate_rx) = oneshot::channel();
        let (observed_tx, mut observed_rx) = mpsc::unbounded_channel();

        let server_task = task::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let first_websocket = accept_async(first).await.unwrap();
            drop(first_websocket);

            let (second, _) = listener.accept().await.unwrap();
            second_accepted_tx.send(()).unwrap();
            handshake_gate_rx.await.unwrap();
            let mut replacement = accept_async(second).await.unwrap();

            while let Some(message) = replacement.next().await {
                match message.unwrap() {
                    WsMessage::Pong(data) => observed_tx.send(data.to_vec()).unwrap(),
                    WsMessage::Close(_) => {
                        let _ = replacement.close(None).await;
                        break;
                    }
                    _ => {}
                }
            }
        });

        let client = setup_reconnecting_client(port).await;

        crate::dst::time::timeout(Duration::from_secs(5), second_accepted_rx)
            .await
            .expect("replacement connection should be accepted")
            .unwrap();
        wait_for_mode(&client, ConnectionMode::Reconnect).await;

        let rejected = client.send_pong(vec![2; 126]).await;
        assert!(matches!(rejected, Err(SendError::InvalidInput(_))));

        // The gate is still shut, so a pong that waited for the connection to
        // become active could not complete here.
        crate::dst::time::timeout(
            Duration::from_secs(1),
            client.send_pong(b"stale-pong".to_vec()),
        )
        .await
        .expect("pong raised during reconnect should not wait for the replacement")
        .expect("skipped pong should report success");

        handshake_gate_tx.send(()).unwrap();
        wait_for_mode(&client, ConnectionMode::Active).await;

        let fresh_payload = b"fresh-pong".to_vec();
        client.send_pong(fresh_payload.clone()).await.unwrap();
        assert_eq!(
            crate::dst::time::timeout(Duration::from_secs(5), observed_rx.recv())
                .await
                .expect("replacement connection should receive the fresh pong"),
            Some(fresh_payload)
        );

        client.disconnect().await;
        server_task.await.unwrap();
        assert_eq!(
            observed_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected),
            "replacement connection should receive exactly one pong"
        );
    }

    // Validation must precede the inactive skip: an oversized pong during
    // reconnect is a caller error, not a silently skipped frame.
    #[rstest]
    #[tokio::test]
    async fn test_pong_validation_precedes_inactive_skip() {
        let server = TestServer::setup().await;
        let client = setup_test_client(server.port).await;
        client
            .connection_mode
            .store(ConnectionMode::Reconnect.as_u8(), Ordering::SeqCst);

        let result = client.send_pong(vec![2; 126]).await;
        let epoch_result = client.send_pong_on_connection(vec![2; 126], 0).await;

        assert!(matches!(result, Err(SendError::InvalidInput(_))));
        assert!(matches!(epoch_result, Err(SendError::InvalidInput(_))));
    }

    // A rejected oversized pong must not disturb the connection: the frame is
    // never enqueued, so the next in-range pong still rides the same socket.
    #[rstest]
    #[tokio::test]
    async fn test_pong_payload_limit_preserves_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (pong_tx, mut pong_rx) = mpsc::unbounded_channel();

        let server_task = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.unwrap();

            while let Some(message) = websocket.next().await {
                match message.unwrap() {
                    WsMessage::Pong(data) => pong_tx.send(data.to_vec()).unwrap(),
                    WsMessage::Close(_) => {
                        let _ = websocket.close(None).await;
                        break;
                    }
                    _ => {}
                }
            }
        });

        let client = setup_reconnecting_client(port).await;
        let accepted = vec![1; 125];
        let follow_up = vec![3; 125];

        client.send_pong(accepted.clone()).await.unwrap();
        assert_eq!(
            crate::dst::time::timeout(Duration::from_secs(5), pong_rx.recv())
                .await
                .unwrap(),
            Some(accepted)
        );

        let rejected = client.send_pong(vec![2; 126]).await;
        assert!(matches!(rejected, Err(SendError::InvalidInput(_))));

        client.send_pong(follow_up.clone()).await.unwrap();
        assert_eq!(
            crate::dst::time::timeout(Duration::from_secs(5), pong_rx.recv())
                .await
                .unwrap(),
            Some(follow_up)
        );

        client.disconnect().await;
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn test_websocket_basic() {
        let server = TestServer::setup().await;
        let client = setup_test_client(server.port).await;

        assert!(!client.is_disconnected());

        client.disconnect().await;
        assert!(client.is_disconnected());
    }

    #[rstest]
    #[tokio::test]
    async fn test_drop_sets_shared_connection_mode_closed() {
        let server = TestServer::setup().await;
        let client = setup_test_client(server.port).await;
        let connection_mode = client.connection_mode_atomic();

        drop(client);

        assert_eq!(
            ConnectionMode::from_atomic(&connection_mode),
            ConnectionMode::Closed
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_notify_closed_closes_reconnecting_client() {
        let server = TestServer::setup().await;
        let client = setup_test_client(server.port).await;
        client
            .connection_mode
            .store(ConnectionMode::Reconnect.as_u8(), Ordering::SeqCst);

        client.notify_closed();

        assert!(client.is_closed());
    }

    #[rstest]
    #[tokio::test]
    async fn test_websocket_reconnect_exhausted() {
        let config = WebSocketConfig {
            url: "ws://127.0.0.1:9997".into(), // <-- No server
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: None,
            reconnect_delay_initial_ms: None,
            reconnect_backoff_factor: None,
            reconnect_delay_max_ms: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let states = Arc::new(Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
        });

        let res = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .state_sink(sink)
            .connect()
            .await;
        assert!(res.is_err(), "Should fail quickly with no server");
        assert_eq!(*states.lock(), Vec::new());
    }

    #[tokio::test]
    async fn test_websocket_forced_close_reconnect() {
        let server = TestServer::setup().await;
        let client = setup_test_client(server.port).await;

        // 1) Send normal message
        client.send_text("Hello".into(), None).await.unwrap();

        // 2) Trigger forced close from server
        client.send_text("close-now".into(), None).await.unwrap();

        // 3) Wait a bit => read loop sees close => reconnect
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        // Confirm not disconnected
        assert!(!client.is_disconnected());

        // Cleanup
        client.disconnect().await;
        assert!(client.is_disconnected());
    }

    #[rstest]
    #[case::plain(false)]
    #[case::epoch(true)]
    #[tokio::test]
    async fn test_peer_close_preserves_forwarded_messages(#[case] epoch_aware: bool) {
        let timeout = Duration::from_secs(5);
        let subscription = "subscribe-retained";
        let server = TestServer::setup().await;
        let config = WebSocketConfig::builder()
            .url(format!("ws://127.0.0.1:{}", server.port))
            .headers(vec![("test".to_string(), "test".to_string())])
            .backend(TransportBackend::Tungstenite)
            .reconnect_delay_initial_ms(50)
            .reconnect_jitter_ms(0)
            .build()
            .unwrap();
        let (handler, mut raw_rx) = channel_epoch_message_handler();

        let ws_client = if epoch_aware {
            WebSocketClient::epoch_builder()
                .config(config)
                .epoch_handler(handler)
                .connect()
                .await
        } else {
            WebSocketClient::builder()
                .config(config)
                .message_handler(Arc::new(move |message| handler(0, message)))
                .connect()
                .await
        }
        .unwrap();

        let ws_client = Arc::new(ws_client);
        let (bytes_tx, mut bytes_rx) = tokio::sync::mpsc::unbounded_channel();
        let forwarding_client = Arc::clone(&ws_client);

        let forwarding_task = tokio::spawn(async move {
            while let Some((epoch, message)) = raw_rx.recv().await {
                let data = match message {
                    WsMessage::Text(text) => text.as_bytes().to_vec(),
                    WsMessage::Binary(data) => data.to_vec(),
                    WsMessage::Close(_) => break,
                    _ => continue,
                };

                if data == RECONNECTED.as_bytes() {
                    forwarding_client
                        .send_text(subscription.into(), None)
                        .await
                        .unwrap();
                }

                if bytes_tx.send((epoch, data)).is_err() {
                    break;
                }
            }
        });

        ws_client
            .send_text(subscription.into(), None)
            .await
            .unwrap();
        let initial = tokio::time::timeout(timeout, bytes_rx.recv())
            .await
            .expect("initial subscription response timed out")
            .expect("forwarding task ended before peer close");

        ws_client.send_text("close-now".into(), None).await.unwrap();
        let reconnected = tokio::time::timeout(timeout, bytes_rx.recv())
            .await
            .expect("reconnect notification timed out")
            .expect("peer close terminated the forwarding task");
        let replayed = tokio::time::timeout(timeout, bytes_rx.recv())
            .await
            .expect("subscription replay response timed out")
            .expect("forwarding task ended before subscription replay");
        let payload = vec![3, 7, 11];
        ws_client.send_bytes(payload.clone(), None).await.unwrap();
        let live = tokio::time::timeout(timeout, bytes_rx.recv())
            .await
            .expect("replacement connection data timed out")
            .expect("forwarding task ended before replacement data");

        let expected_epoch = u64::from(epoch_aware);
        assert_eq!(initial, (0, subscription.as_bytes().to_vec()));
        assert_eq!(
            reconnected,
            (expected_epoch, RECONNECTED.as_bytes().to_vec())
        );
        assert_eq!(replayed, (expected_epoch, subscription.as_bytes().to_vec()));
        assert_eq!(live, (expected_epoch, payload));
        assert_eq!(ws_client.connection_epoch(), 1);
        assert!(!forwarding_task.is_finished());

        ws_client.disconnect().await;
        forwarding_task.abort();
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    #[tokio::test]
    async fn test_peer_close_frame_is_forwarded_to_close_handler(#[case] reconnect: bool) {
        let server = TestServer::setup().await;
        let (handler, mut handler_rx) = channel_message_handler();
        let (state_tx, mut state_rx) = tokio::sync::mpsc::unbounded_channel();

        let client = WebSocketClient::builder()
            .config(WebSocketConfig {
                url: format!("ws://127.0.0.1:{}", server.port),
                headers: vec![("test".into(), "test".into())],
                heartbeat_interval_secs: None,
                heartbeat_payload: None,
                connect_timeout_ms: Some(1_000),
                reconnect_delay_initial_ms: Some(1_000),
                reconnect_backoff_factor: None,
                reconnect_delay_max_ms: None,
                reconnect_jitter_ms: Some(0),
                reconnect_max_attempts: None,
                heartbeat_timeout_secs: None,
                idle_timeout_ms: None,
                writer_capacity: None,
                backend: TransportBackend::Tungstenite,
                proxy_url: None,
                max_message_size_bytes: None,
                max_frame_size_bytes: None,
            })
            .message_handler(Arc::new(|_| {}))
            .state_sink(SocketStateSink::new(move |state| {
                state_tx.send(state).expect("state channel closed");
            }))
            .close_handler(Arc::new(move |frame| {
                handler(Message::Close(frame));
                reconnect
            }))
            .connect()
            .await
            .expect("Failed to connect");

        let tracker = AuthTracker::new();
        let pending_auth = tracker.begin();
        client.set_auth_tracker(tracker.clone(), false);

        client
            .send_text(CODED_CLOSE_TRIGGER.to_string(), None)
            .await
            .unwrap();

        let message = tokio::time::timeout(Duration::from_secs(10), handler_rx.recv())
            .await
            .expect("close frame was not forwarded")
            .expect("handler channel closed");

        let WsMessage::Close(Some(frame)) = message else {
            panic!("expected a close frame, was {message:?}");
        };

        let connected = state_rx.recv().await.expect("initial socket state");
        let disconnected = tokio::time::timeout(Duration::from_secs(5), state_rx.recv())
            .await
            .expect("peer close must publish socket loss")
            .expect("state channel closed");

        assert_eq!(u16::from(frame.code), CODED_CLOSE_CODE);
        assert_eq!(frame.reason.as_str(), CODED_CLOSE_REASON);
        assert_eq!(connected, SocketState::Connected);
        assert_eq!(disconnected, SocketState::Disconnected);

        if !reconnect {
            let auth_result = tokio::time::timeout(Duration::from_secs(1), pending_auth)
                .await
                .expect("terminal close should resolve pending authentication")
                .expect("authentication sender should report its terminal result");

            assert_eq!(auth_result, Err("WebSocket client closed".to_string()));
            assert_eq!(tracker.auth_state(), AuthState::Failed);
        }

        client.disconnect().await;
    }

    #[rstest]
    #[case(true, ConnectionMode::Active)]
    #[case(false, ConnectionMode::Closed)]
    fn test_peer_close_callback_controls_reconnect(
        #[case] reconnect: bool,
        #[case] expected_mode: ConnectionMode,
    ) {
        let mode = AtomicU8::new(ConnectionMode::Active.as_u8());
        let fence = ReadSessionFence::new();
        let received = Arc::new(Mutex::new(Vec::new()));
        let states = Arc::new(Mutex::new(Vec::new()));
        let sink_states = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| sink_states.lock().push(state));
        let callback_received = Arc::clone(&received);
        let callback: CloseHandler = Arc::new(move |frame| {
            callback_received.lock().push(frame);
            reconnect
        });

        let frame = CloseFrame::new(CODED_CLOSE_CODE, CODED_CLOSE_REASON);

        WebSocketClientInner::dispatch_close_frame(
            &mode,
            &fence,
            Some(&callback),
            Some(&sink),
            Some(frame.clone()),
        );

        assert_eq!(*received.lock(), vec![Some(frame)]);
        assert_eq!(ConnectionMode::from_atomic(&mode), expected_mode);
        assert_eq!(
            *states.lock(),
            if reconnect {
                Vec::new()
            } else {
                vec![SocketState::Disconnected]
            },
        );
    }

    #[rstest]
    fn test_peer_close_callback_ignores_retired_reader() {
        let mode = AtomicU8::new(ConnectionMode::Active.as_u8());
        let fence = ReadSessionFence::new();
        fence.invalidate();
        let calls = Arc::new(AtomicUsize::new(0));
        let callback_calls = Arc::clone(&calls);
        let callback: CloseHandler = Arc::new(move |_| {
            callback_calls.fetch_add(1, Ordering::SeqCst);
            false
        });

        WebSocketClientInner::dispatch_close_frame(&mode, &fence, Some(&callback), None, None);

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(ConnectionMode::from_atomic(&mode), ConnectionMode::Active);
    }

    // Server-controlled reasons can contain credentials and forged log lines
    #[rstest]
    #[tokio::test]
    async fn test_close_frame_reason_is_redacted_in_logs() {
        let server = TestServer::setup().await;
        let client = setup_test_client(server.port).await;
        let capture = capture_logs_for(&["nautilus_network::websocket::client"]).await;

        client
            .send_text(HOSTILE_CLOSE_TRIGGER.to_string(), None)
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if capture.messages().iter().any(|(_, message)| {
                    message.starts_with("Received close frame, terminating: code=")
                }) {
                    break;
                }

                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for the close frame log");

        let close_frame_logs: Vec<String> = capture
            .messages()
            .iter()
            .map(|(_, message)| message.clone())
            .filter(|message| message.starts_with("Received close frame, terminating: code="))
            .collect();

        let expected = "Received close frame, terminating: code=1011, reason=<redacted>";
        assert!(
            close_frame_logs.iter().any(|message| message == expected),
            "close frame reason was not redacted: {close_frame_logs:?}"
        );
        assert!(
            close_frame_logs.iter().all(|message| {
                !message.contains('\r') && !message.contains('\n') && !message.contains('\u{1b}')
            }),
            "close frame log forged line breaks or escape sequences: {close_frame_logs:?}"
        );

        assert!(
            close_frame_logs
                .iter()
                .all(|message| !message.contains("injected") && !message.contains("forged"))
        );

        client.disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn test_state_sink_reports_initial_loss_and_recovery() {
        let server = TestServer::setup().await;

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{}", server.port),
            headers: vec![("test".into(), "test".into())],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(1),
            reconnect_backoff_factor: Some(1.0),
            reconnect_delay_max_ms: Some(1),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: Some(3),
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let states = Arc::new(Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
        });

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .state_sink(sink)
            .connect()
            .await
            .unwrap();

        assert_eq!(*states.lock(), vec![SocketState::Connected]);

        client.send_text("close-now".into(), None).await.unwrap();
        wait_until_async(
            || {
                let states = Arc::clone(&states);
                async move { states.lock().len() == 3 }
            },
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(
            *states.lock(),
            vec![
                SocketState::Connected,
                SocketState::Disconnected,
                SocketState::Connected,
            ]
        );

        client.disconnect().await;
        assert_eq!(states.lock().len(), 3);
    }

    #[rstest]
    #[tokio::test]
    async fn test_drop_suppresses_socket_state_event() {
        let server = TestServer::setup().await;

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{}", server.port),
            headers: vec![("test".into(), "test".into())],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(1),
            reconnect_backoff_factor: Some(1.0),
            reconnect_delay_max_ms: Some(1),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: Some(3),
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let states = Arc::new(Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
        });

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .state_sink(sink)
            .connect()
            .await
            .unwrap();

        drop(client);
        crate::dst::time::sleep(Duration::from_millis(25)).await;

        assert_eq!(*states.lock(), vec![SocketState::Connected]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_stream_state_sink_reports_reader_loss() {
        let server = TestServer::setup().await;

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{}", server.port),
            headers: vec![("test".into(), "test".into())],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: None,
            reconnect_delay_initial_ms: None,
            reconnect_backoff_factor: None,
            reconnect_delay_max_ms: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let states = Arc::new(Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
        });

        let (_reader, client) = WebSocketClient::stream_builder()
            .config(config)
            .state_sink(sink)
            .connect()
            .await
            .unwrap();

        client.notify_closed();

        assert!(client.is_closed());
        assert_eq!(
            *states.lock(),
            vec![SocketState::Connected, SocketState::Disconnected]
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_state_sink_emits_no_retry_or_exhaustion_events() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_task = task::spawn(async move {
            let (connection, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(connection).await.unwrap();
            while let Some(Ok(message)) = websocket.next().await {
                if matches!(&message, WsMessage::Text(text) if text.as_str() == "close-now") {
                    websocket.close(None).await.unwrap();
                    break;
                }
            }
        });

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(100),
            reconnect_delay_initial_ms: Some(1),
            reconnect_backoff_factor: Some(1.0),
            reconnect_delay_max_ms: Some(1),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: Some(2),
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let states = Arc::new(Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
        });

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .state_sink(sink)
            .connect()
            .await
            .unwrap();

        client.send_text("close-now".into(), None).await.unwrap();
        wait_until_async(
            || async { client.is_disconnected() },
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            *states.lock(),
            vec![SocketState::Connected, SocketState::Disconnected]
        );

        server_task.await.unwrap();
    }

    #[rstest]
    #[case(
        "invalid header",
        "value",
        "Invalid WebSocket reconnect header name: invalid HTTP header name"
    )]
    #[case(
        "x-test",
        "invalid\nvalue",
        "Invalid WebSocket reconnect header value: failed to parse header value"
    )]
    fn test_reconnect_headers_reject_invalid_update(
        #[case] name: &str,
        #[case] value: &str,
        #[case] expected_message: &str,
    ) {
        let initial = vec![("x-existing".to_string(), "initial".to_string())];
        let headers = ReconnectHeaders::new(initial.clone());

        let error = headers.update(name, value).unwrap_err();

        let TransportError::Io(error) = error else {
            panic!("expected I/O error, was {error:?}");
        };

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), expected_message);
        assert_eq!(headers.snapshot(), initial);
    }

    #[rstest]
    #[case::tungstenite_ascii(TransportBackend::Tungstenite, "Bearer initial", "Bearer refreshed")]
    #[case::tungstenite_utf8(
        TransportBackend::Tungstenite,
        "Bearer initial-\u{e9}",
        "Bearer refreshed-\u{a3}"
    )]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo_utf8(
            TransportBackend::Sockudo,
            "Bearer initial-\u{e9}",
            "Bearer refreshed-\u{a3}"
        )
    )]
    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn test_reconnect_uses_updated_headers_without_interrupting_active_connection(
        #[case] backend: TransportBackend,
        #[case] initial_header: &str,
        #[case] refreshed_header: &str,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (header_tx, mut header_rx) = tokio::sync::mpsc::unbounded_channel();

        let server_task = task::spawn(async move {
            loop {
                let (conn, _) = listener.accept().await.unwrap();
                let header_tx = header_tx.clone();

                let mut websocket = accept_hdr_async(
                    conn,
                    move |request: &server::Request, response: server::Response| {
                        let values = request
                            .headers()
                            .get_all("authorization")
                            .iter()
                            .map(|value| std::str::from_utf8(value.as_bytes()).unwrap().to_string())
                            .collect::<Vec<_>>();
                        header_tx.send(values).unwrap();
                        Ok(response)
                    },
                )
                .await
                .unwrap();

                task::spawn(async move {
                    while let Some(Ok(msg)) = websocket.next().await {
                        if matches!(&msg, WsMessage::Text(text) if text.as_str() == "close-now") {
                            let _ = websocket.close(None).await;
                            break;
                        }
                    }
                });
            }
        });

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![("Authorization".into(), initial_header.into())],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(50),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .connect()
            .await
            .unwrap();

        let initial = header_rx.recv().await.unwrap();
        let reconnect_headers = client.reconnect_headers();
        reconnect_headers
            .update("authorization", refreshed_header)
            .unwrap();

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(initial, vec![initial_header]);
        assert!(client.is_active());
        assert!(header_rx.try_recv().is_err());
        assert!(!format!("{reconnect_headers:?}").contains("refreshed"));

        client.send_text("close-now".into(), None).await.unwrap();
        let refreshed = tokio::time::timeout(Duration::from_secs(3), header_rx.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(refreshed, vec![refreshed_header]);

        client.disconnect().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn test_rate_limiter() {
        let server = TestServer::setup().await;
        let quota = Quota::per_second(NonZeroU32::new(2).unwrap()).unwrap();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{}", server.port),
            headers: vec![("test".into(), "test".into())],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: None,
            reconnect_delay_initial_ms: None,
            reconnect_backoff_factor: None,
            reconnect_delay_max_ms: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .keyed_quotas(vec![("default".into(), quota)])
            .connect()
            .await
            .unwrap();

        // Burst of 2 passes immediately; the third send must wait for the
        // ~500ms replenish interval (keys=None would bypass the limiter)
        let keys: [ustr::Ustr; 1] = [ustr::Ustr::from("default")];
        let start = std::time::Instant::now();
        client
            .send_text("test1".into(), Some(keys.as_slice()))
            .await
            .unwrap();
        client
            .send_text("test2".into(), Some(keys.as_slice()))
            .await
            .unwrap();
        let after_burst = start.elapsed();
        client
            .send_text("test3".into(), Some(keys.as_slice()))
            .await
            .unwrap();
        let after_third = start.elapsed();

        assert!(
            after_burst < std::time::Duration::from_millis(300),
            "Burst sends should not be rate limited, took {after_burst:?}"
        );
        assert!(
            after_third >= std::time::Duration::from_millis(400),
            "Third send should wait for quota replenishment, took {after_third:?}"
        );

        // Cleanup
        client.disconnect().await;
        assert!(client.is_disconnected());
    }

    #[tokio::test]
    async fn test_concurrent_writers() {
        let server = TestServer::setup().await;
        let client = Arc::new(setup_test_client(server.port).await);

        let mut handles = vec![];

        for i in 0..10 {
            let client = Arc::clone(&client);
            handles.push(task::spawn(async move {
                client.send_text(format!("test{i}"), None).await.unwrap();
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        // Cleanup
        client.disconnect().await;
        assert!(client.is_disconnected());
    }

    #[rstest]
    #[tokio::test]
    async fn test_ping_handler_receives_ping_while_session_continues() {
        let server = TestServer::setup().await;
        let (ping_tx, mut ping_rx) = mpsc::unbounded_channel();

        let ping_handler: PingHandler = Arc::new(move |data: Vec<u8>| {
            let _ = ping_tx.send(data);
        });

        let (handler, mut rx) = channel_message_handler();
        let config = WebSocketConfig::builder()
            .url(format!("ws://127.0.0.1:{}", server.port))
            .headers(vec![("test".into(), "test".into())])
            .backend(TransportBackend::Tungstenite)
            .build()
            .unwrap();
        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .ping_handler(ping_handler)
            .connect()
            .await
            .unwrap();
        let epoch = client.connection_epoch();

        client
            .send_text(PING_TRIGGER.to_string(), None)
            .await
            .unwrap();
        let ping = tokio::time::timeout(Duration::from_secs(5), ping_rx.recv())
            .await
            .unwrap();
        client
            .send_text("after-ping".to_string(), None)
            .await
            .unwrap();

        let echoed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(WsMessage::Text(text)) if text.as_str() == "after-ping" => break text,
                    Some(_) => {}
                    None => panic!("message channel closed before the echo"),
                }
            }
        })
        .await
        .unwrap();

        let echo_epoch = client.connection_epoch();

        client.disconnect().await;

        assert_eq!(ping, Some(format!("{SECRET_MARKER}:ping").into_bytes()));
        assert_eq!(echoed.as_str(), "after-ping");
        assert_eq!(echo_epoch, epoch);
    }

    #[rstest]
    #[case::empty(0, vec![])]
    #[case::buffered(
        2,
        vec![(
            Level::Warn,
            "Discarding 2 buffered messages after authentication failed".to_string(),
        )],
    )]
    #[tokio::test]
    async fn test_discard_reconnect_buffer_releases_permits(
        #[case] buffered: usize,
        #[case] expected_logs: Vec<(Level, String)>,
    ) {
        let permits = Arc::new(tokio::sync::Semaphore::new(buffered));
        let mut buffer = VecDeque::new();

        for index in 0..buffered {
            let permit = Arc::clone(&permits).try_acquire_owned().unwrap();
            buffer.push_back((Message::Text(format!("message-{index}").into()), permit));
        }

        let capture = capture_logs_for(&["nautilus_network::websocket::client"]).await;

        WebSocketClientInner::discard_reconnect_buffer(&mut buffer, "after authentication failed");

        assert!(buffer.is_empty());
        assert_eq!(permits.available_permits(), buffered);
        assert_eq!(capture.messages(), expected_logs);
    }

    #[rstest]
    #[case::zero_delay(ConnectionMode::Reconnect, 0, true, 0, vec![])]
    #[case::completed(
        ConnectionMode::Reconnect,
        50,
        true,
        50,
        vec![(Level::Warn, "Backing off for 0.05s...".to_string())],
    )]
    #[case::interrupted(
        ConnectionMode::Disconnect,
        50,
        false,
        0,
        vec![
            (Level::Warn, "Backing off for 0.05s...".to_string()),
            (Level::Debug, "Backoff interrupted by terminal state".to_string()),
        ],
    )]
    #[tokio::test(start_paused = true)]
    async fn test_wait_backoff_reports_interruption(
        #[case] mode: ConnectionMode,
        #[case] delay_ms: u64,
        #[case] expected_result: bool,
        #[case] expected_waited_ms: u64,
        #[case] expected_logs: Vec<(Level, String)>,
    ) {
        let connection_mode = AtomicU8::new(mode.as_u8());
        let state_notify = tokio::sync::Notify::new();
        let capture = capture_logs_for(&["nautilus_network::websocket::client"]).await;
        let start = tokio::time::Instant::now();

        let result = wait_backoff(
            Duration::from_millis(delay_ms),
            &connection_mode,
            &state_notify,
        )
        .await;
        let waited = start.elapsed();

        assert_eq!(result, expected_result);
        assert_eq!(waited, Duration::from_millis(expected_waited_ms));
        assert_eq!(capture.messages(), expected_logs);
    }
}

#[cfg(test)]
#[cfg(not(feature = "turmoil"))]
#[cfg(not(all(feature = "simulation", madsim)))] // These tests drive real localhost sockets
mod rust_tests {
    use std::{
        pin::Pin,
        sync::{
            Arc, OnceLock,
            atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
        },
        task::{Context, Poll},
    };

    use futures_util::{SinkExt, StreamExt};
    #[cfg(target_os = "linux")]
    use log::Level;
    use nautilus_common::testing::wait_until_async;
    use nautilus_core::string::secret::SecretString;
    use parking_lot::{Condvar, Mutex};
    use rstest::rstest;
    #[cfg(feature = "transport-sockudo")]
    use sockudo_ws::handshake as sockudo_handshake;
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
        task::{self, JoinHandle},
        time::{Duration, sleep},
    };
    #[cfg(feature = "transport-sockudo")]
    use tokio_tungstenite::tungstenite::handshake::server::Callback;
    use tokio_tungstenite::{
        accept_async, accept_hdr_async,
        tungstenite::{Message as WsMessage, handshake::server},
    };

    use super::*;
    #[cfg(target_os = "linux")]
    use crate::logging::tests::capture_logs_for;
    use crate::{
        SocketState,
        websocket::types::{channel_epoch_message_handler, channel_message_handler},
    };

    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    // A retryable upgrade rejection must stay below ERROR on both the transport that reports it
    // and the client that retries it.
    #[cfg(all(feature = "transport-sockudo", target_os = "linux"))]
    const RECONNECT_LOG_TARGETS: &[&str] = &[
        "nautilus_network::transport::sockudo",
        "nautilus_network::websocket::client",
    ];

    #[cfg(target_os = "linux")]
    #[rstest]
    #[case::tungstenite(TransportBackend::Tungstenite)]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo(TransportBackend::Sockudo)
    )]
    #[tokio::test]
    async fn test_initial_connect_redacts_error_text(#[case] backend: TransportBackend) {
        let capture = capture_logs_for(&["nautilus_network::retry"]).await;
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut config = reconnect_test_config(socket.local_addr().unwrap().port());
        config.backend = backend;
        let error = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .connect()
            .await
            .unwrap_err();
        let messages = capture.messages();
        let raw_message = error.to_string();
        let redacted_message = error.redacted_message();

        assert!(
            matches!(error, TransportError::Io(ref e) if e.kind() == std::io::ErrorKind::ConnectionRefused)
        );
        assert_ne!(raw_message, redacted_message);
        assert_eq!(redacted_message, "I/O error: ConnectionRefused");
        assert!(messages.contains(&(
            Level::Trace,
            format!(
                "Operation '{INITIAL_CONNECT_OPERATION}' retries exhausted after 1 attempts: {redacted_message}"
            ),
        )), "{messages:?}");
        assert!(
            messages
                .iter()
                .all(|(_, message)| !message.contains(&raw_message)),
            "{messages:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[rstest]
    #[case::tungstenite(TransportBackend::Tungstenite)]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo(TransportBackend::Sockudo)
    )]
    #[tokio::test]
    async fn test_reconnect_redacts_error_text(#[case] backend: TransportBackend) {
        let capture = capture_logs_for(&["nautilus_network::websocket::client"]).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (close_tx, close_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws_client = accept_async(stream).await.unwrap();
            close_rx.await.unwrap();
            drop(ws_client);
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });

        let mut config = reconnect_test_config(port);
        config.backend = backend;
        config.reconnect_max_attempts = Some(1);
        config.reconnect_delay_initial_ms = Some(1);
        config.reconnect_delay_max_ms = Some(1);
        config.reconnect_jitter_ms = Some(0);
        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .connect()
            .await
            .unwrap();
        close_tx.send(()).unwrap();

        wait_until_async(
            || async {
                capture.messages().iter().any(|(level, message)| {
                    *level == Level::Warn && message.starts_with("Reconnect attempt 1 failed:")
                })
            },
            TEST_TIMEOUT,
        )
        .await;

        client.disconnect().await;
        server.abort();
        await_task_termination(server, "redaction peer").await;
        let messages = capture.messages();
        let warnings: Vec<_> = messages
            .iter()
            .filter(|(_, message)| message.starts_with("Reconnect attempt "))
            .cloned()
            .collect();

        assert_eq!(
            warnings,
            vec![(
                Level::Warn,
                "Reconnect attempt 1 failed: I/O error: TimedOut".into()
            )],
        );
    }

    #[cfg(all(feature = "transport-sockudo", target_os = "linux"))]
    #[rstest]
    #[tokio::test]
    async fn test_sockudo_handshake_trace_redacts_authentication(
        #[values(false, true)] provided: bool,
    ) {
        let capture = capture_logs_for(&[
            "tungstenite::handshake::client",
            "nautilus_network::transport::sockudo",
            "nautilus_network::retry",
            "nautilus_network::websocket::client",
        ])
        .await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            stream.flush().await.unwrap();
            request
        };

        let headers = vec![
            ("KALSHI-ACCESS-KEY".into(), "TRACE_KEY_SECRET".into()),
            (
                "KALSHI-ACCESS-SIGNATURE".into(),
                "TRACE_SIGNATURE_SECRET".into(),
            ),
        ];
        let (base, provider) = if provided {
            let provider: WebSocketHeaderProvider = Arc::new(move || {
                Ok(headers
                    .iter()
                    .cloned()
                    .map(|(name, value): (String, String)| (name, value.into()))
                    .collect())
            });
            (vec![], Some(provider))
        } else {
            (headers, None)
        };
        let config = WebSocketConfig::builder()
            .url(format!(
                "ws://{addr}/TRACE_PATH_SECRET?token=TRACE_QUERY_SECRET"
            ))
            .headers(base)
            .backend(TransportBackend::Sockudo)
            .build()
            .unwrap();
        let connect = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .maybe_header_provider(provider)
            .connect();
        let (result, request) =
            tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(connect, peer) })
                .await
                .unwrap();
        let error = result.unwrap_err();
        let request = String::from_utf8(request).unwrap();
        let messages = capture.messages();

        assert!(matches!(error, TransportError::UpgradeRejected(503)));

        for secret in [
            "TRACE_KEY_SECRET",
            "TRACE_SIGNATURE_SECRET",
            "TRACE_PATH_SECRET",
            "TRACE_QUERY_SECRET",
        ] {
            assert!(request.contains(secret));
            assert!(
                messages
                    .iter()
                    .all(|(_, message)| !message.contains(secret)),
                "{messages:?}"
            );
        }

        assert!(
            messages
                .iter()
                .any(|(level, message)| *level == log::Level::Trace
                    && message.contains("retries exhausted after 1 attempts")),
            "{messages:?}"
        );
    }

    struct CondvarReleaseGuard<'a> {
        release: &'a (Mutex<bool>, Condvar),
    }

    impl<'a> CondvarReleaseGuard<'a> {
        fn new(release: &'a (Mutex<bool>, Condvar)) -> Self {
            Self { release }
        }

        fn release(&self) {
            let (lock, condvar) = self.release;
            let mut released = lock.lock();
            *released = true;
            condvar.notify_all();
        }
    }

    impl Drop for CondvarReleaseGuard<'_> {
        fn drop(&mut self) {
            self.release();
        }
    }

    async fn recv_rendezvous<T: Send + 'static>(
        receiver: std::sync::mpsc::Receiver<T>,
        name: &'static str,
    ) -> T {
        let receive_task = tokio::task::spawn_blocking(move || receiver.recv_timeout(TEST_TIMEOUT));

        match tokio::time::timeout(TEST_TIMEOUT * 2, receive_task).await {
            Ok(Ok(Ok(value))) => value,
            Ok(Ok(Err(e))) => {
                panic!("{name} did not arrive within the test timeout: {e}")
            }
            Ok(Err(e)) => panic!("{name} receive task failed: {e}"),
            Err(e) => panic!("{name} receive task did not finish: {e}"),
        }
    }

    async fn await_task_termination(task: tokio::task::JoinHandle<()>, name: &'static str) {
        match tokio::time::timeout(TEST_TIMEOUT, task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) if e.is_cancelled() => {}
            Ok(Err(e)) => panic!("{name} failed: {e}"),
            Err(e) => panic!("{name} did not terminate within the test timeout: {e}"),
        }
    }

    fn reconnect_test_config(port: u16) -> WebSocketConfig {
        WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: None,
            reconnect_delay_max_ms: None,
            reconnect_backoff_factor: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        }
    }

    const UNAVAILABLE: &[u8] =
        b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    async fn provider_peer(
        listener: &TcpListener,
    ) -> (
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        HeaderMap,
    ) {
        let (stream, _) = listener.accept().await.unwrap();
        let mut headers = HeaderMap::new();
        let socket = accept_hdr_async(
            stream,
            |request: &server::Request, response: server::Response| {
                headers = request.headers().clone();
                Ok(response)
            },
        )
        .await
        .unwrap();
        (socket, headers)
    }

    fn provider_config(listener: &TcpListener, backend: TransportBackend) -> WebSocketConfig {
        let mut config = reconnect_test_config(listener.local_addr().unwrap().port());
        config.backend = backend;
        config.connect_timeout_ms = Some(5_000);
        config
    }

    fn assert_provider_pair(headers: &HeaderMap, attempt: u32) {
        assert_eq!(headers["x-attempt"], attempt.to_string());
        assert_eq!(headers["x-pair"], format!("pair-{attempt}"));
    }

    #[rstest]
    #[case::tungstenite(TransportBackend::Tungstenite)]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo(TransportBackend::Sockudo)
    )]
    #[tokio::test]
    async fn header_provider_signs_each_upgrade_attempt(
        #[case] backend: TransportBackend,
        #[values(false, true)] epoch_builder: bool,
    ) {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let config = provider_config(&listener, backend);
            let calls = Arc::new(AtomicU32::new(0));
            let provider_calls = Arc::clone(&calls);
            let provider: WebSocketHeaderProvider = Arc::new(move || {
                let attempt = provider_calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(vec![
                    ("x-attempt".into(), attempt.to_string().into()),
                    ("x-pair".into(), format!("pair-{attempt}").into()),
                ])
            });
            let (tx, mut notices) = tokio::sync::mpsc::unbounded_channel();

            let connect = task::spawn(async move {
                let retry = initial_connect_retry_policy(2, 1);

                if epoch_builder {
                    WebSocketClient::epoch_builder()
                        .config(config)
                        .header_provider(provider)
                        .initial_connect_retry_policy(retry)
                        .epoch_handler(Arc::new(move |epoch, msg| {
                            assert_eq!(msg.as_text(), Some(RECONNECTED));
                            tx.send(Some(epoch)).unwrap();
                        }))
                        .connect()
                        .await
                } else {
                    WebSocketClient::builder()
                        .config(config)
                        .header_provider(provider)
                        .initial_connect_retry_policy(retry)
                        .message_handler(Arc::new(move |msg| {
                            assert_eq!(msg.as_text(), Some(RECONNECTED));
                            tx.send(None).unwrap();
                        }))
                        .connect()
                        .await
                }
            });

            let reject = |attempt| {
                let listener = &listener;
                async move {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let request = read_http_request(&mut stream).await;
                    let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
                    assert!(request.contains(&format!("\r\nx-attempt: {attempt}\r\n")));
                    assert!(request.contains(&format!("\r\nx-pair: pair-{attempt}\r\n")));
                    stream.write_all(UNAVAILABLE).await.unwrap();
                }
            };
            reject(1).await;
            let (first, headers) = provider_peer(&listener).await;
            assert_provider_pair(&headers, 2);
            let client = connect.await.unwrap().unwrap();
            assert_eq!(client.connection_epoch(), 0);
            assert!(notices.try_recv().is_err());
            assert_eq!(calls.load(Ordering::Relaxed), 2);
            drop(first);

            reject(3).await;
            let (_replacement, headers) = provider_peer(&listener).await;
            assert_provider_pair(&headers, 4);
            assert_eq!(notices.recv().await.unwrap(), epoch_builder.then_some(1));
            assert_eq!(client.connection_epoch(), 1);
            assert!(
                tokio::time::timeout(Duration::from_millis(50), notices.recv())
                    .await
                    .is_err()
            );
            assert_eq!(calls.load(Ordering::Relaxed), 4);
            client.disconnect().await;
        })
        .await
        .unwrap();
    }

    #[rstest]
    #[case::tungstenite(TransportBackend::Tungstenite)]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo(TransportBackend::Sockudo)
    )]
    #[tokio::test]
    async fn header_provider_overrides_only_matching_base_headers(
        #[case] backend: TransportBackend,
    ) {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut config = provider_config(&listener, backend);
            config.headers = vec![
                ("X-Overlay".into(), "first".into()),
                ("x-overlay".into(), "second".into()),
                ("X-Unrelated".into(), "original".into()),
                ("User-Agent".into(), "agent-test".into()),
            ];
            let calls = AtomicU32::new(0);
            let (handler, mut incoming) = channel_epoch_message_handler();
            let connect = WebSocketClient::epoch_builder()
                .config(config)
                .epoch_handler(handler)
                .header_provider(Arc::new(move || {
                    let attempt = calls.fetch_add(1, Ordering::Relaxed) + 1;
                    if attempt <= 2 {
                        Ok(vec![("X-Overlay".into(), format!("café-{attempt}").into())])
                    } else {
                        Ok(vec![])
                    }
                }))
                .connect();

            let (client, (first, headers)) = tokio::join!(connect, provider_peer(&listener));
            let client = client.unwrap();
            let check = |headers: &HeaderMap, overlaid: &str, unrelated: &str| {
                let values: Vec<_> = headers.get_all("x-overlay").iter().collect();
                assert_eq!(values.len(), 1);
                assert_eq!(values[0].as_bytes(), overlaid.as_bytes());
                assert_eq!(headers["x-unrelated"], unrelated);
                assert_eq!(headers["user-agent"], "agent-test");
            };
            check(&headers, "café-1", "original");

            let base = client.reconnect_headers();
            base.update("X-Overlay", "updated-base").unwrap();
            base.update("X-Unrelated", "updated-unrelated").unwrap();
            drop(first);
            let (second, headers) = provider_peer(&listener).await;
            check(&headers, "café-2", "updated-unrelated");
            assert_eq!(
                incoming.recv().await.unwrap(),
                (1, WsMessage::text(RECONNECTED))
            );

            drop(second);
            let (_third, headers) = provider_peer(&listener).await;
            check(&headers, "updated-base", "updated-unrelated");
            assert_eq!(
                incoming.recv().await.unwrap(),
                (2, WsMessage::text(RECONNECTED))
            );
            client.disconnect().await;
        })
        .await
        .unwrap();
    }

    const PROVIDER_SECRET: &str = "synthetic-provider-secret";
    const PROVIDER_NAME: &str = "x-synthetic-provider-secret";
    #[cfg(target_os = "linux")]
    const PROVIDER_LOG_TARGETS: &[&str] = &[
        "nautilus_network::retry",
        "nautilus_network::websocket::client",
        "nautilus_network::transport::sockudo",
        "tungstenite::handshake::client",
    ];

    #[derive(Clone, Copy)]
    enum ProviderFailure {
        Callback,
        Name,
        Value,
        Duplicate,
        Reserved,
    }

    impl ProviderFailure {
        fn headers(self) -> Result<Vec<(String, SecretString)>, WebSocketHeaderProviderError> {
            let (name, value) = match self {
                Self::Callback => return Err(WebSocketHeaderProviderError),
                Self::Name => ("invalid synthetic-provider-secret", PROVIDER_SECRET),
                Self::Value => ("x-invalid-value", "synthetic-provider-secret\r\ninjected"),
                Self::Duplicate => ("X-Synthetic-Provider-Secret", PROVIDER_SECRET),
                Self::Reserved => ("Sec-WebSocket-Key", PROVIDER_SECRET),
            };
            Ok(vec![
                (PROVIDER_NAME.into(), PROVIDER_SECRET.into()),
                (name.into(), value.into()),
            ])
        }

        fn message(self) -> &'static str {
            match self {
                Self::Callback => "WebSocket header provider failed",
                _ => "Invalid WebSocket provider headers",
            }
        }
    }

    async fn assert_upgrade_eof(stream: &mut tokio::net::TcpStream) {
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
    }

    #[rstest]
    #[case::tungstenite(TransportBackend::Tungstenite)]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo(TransportBackend::Sockudo)
    )]
    #[tokio::test]
    async fn header_provider_failure_stops_initial_connect(
        #[case] backend: TransportBackend,
        #[values(
            ProviderFailure::Callback,
            ProviderFailure::Name,
            ProviderFailure::Value,
            ProviderFailure::Duplicate,
            ProviderFailure::Reserved
        )]
        failure: ProviderFailure,
    ) {
        #[cfg(target_os = "linux")]
        let capture = capture_logs_for(PROVIDER_LOG_TARGETS).await;

        tokio::time::timeout(TEST_TIMEOUT, async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let calls = Arc::new(AtomicU32::new(0));
            let provider_calls = Arc::clone(&calls);
            let (states, mut state_events) = tokio::sync::mpsc::unbounded_channel();
            let mut config = provider_config(&listener, backend);
            config.url.push_str("/synthetic-provider-endpoint");

            let connect = WebSocketClient::builder()
                .config(config)
                .message_handler(Arc::new(|_| panic!("Unexpected startup message")))
                .state_sink(SocketStateSink::new(move |state| states.send(state).unwrap()))
                .initial_connect_retry_policy(initial_connect_retry_policy(3, 1))
                .header_provider(Arc::new(move || {
                    provider_calls.fetch_add(1, Ordering::Relaxed);
                    failure.headers()
                }))
                .connect();
            let peer = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert_upgrade_eof(&mut stream).await;
            };
            let (result, ()) = tokio::join!(connect, peer);
            let error = result.unwrap_err();
            assert!(matches!(&error, TransportError::Io(e) if e.kind() == std::io::ErrorKind::InvalidInput));
            assert_eq!(error.to_string(), format!("I/O error: {}", failure.message()));
            assert_eq!(error.redacted_message(), "I/O error: InvalidInput");
            let mut source = Some(&error as &dyn std::error::Error);
            while let Some(error) = source {
                assert!(!format!("{error:?} {error}").contains(PROVIDER_SECRET));
                source = error.source();
            }
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert!(state_events.try_recv().is_err());
            assert!(tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err());

            #[cfg(target_os = "linux")]
            for (_, message) in capture.messages() {
                assert!(!message.contains(PROVIDER_SECRET));
                assert!(!message.contains("synthetic-provider-endpoint"));
            }
        })
        .await
        .unwrap();
    }

    #[rstest]
    #[case::tungstenite(TransportBackend::Tungstenite)]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo(TransportBackend::Sockudo)
    )]
    #[tokio::test]
    async fn header_provider_failure_retries_without_publishing_recovery(
        #[case] backend: TransportBackend,
        #[values(ProviderFailure::Callback, ProviderFailure::Value)] failure: ProviderFailure,
        #[values(false, true)] finite: bool,
    ) {
        #[cfg(target_os = "linux")]
        let capture = capture_logs_for(PROVIDER_LOG_TARGETS).await;

        tokio::time::timeout(TEST_TIMEOUT, async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut config = provider_config(&listener, backend);
            config.reconnect_max_attempts = finite.then_some(1);
            let calls = AtomicU32::new(0);
            let (handler, mut incoming) = channel_epoch_message_handler();
            let (states, mut state_events) = tokio::sync::mpsc::unbounded_channel();
            let connect = WebSocketClient::epoch_builder()
                .config(config)
                .epoch_handler(handler)
                .state_sink(SocketStateSink::new(move |state| {
                    let _ = states.send(state);
                }))
                .header_provider(Arc::new(move || {
                    let attempt = calls.fetch_add(1, Ordering::Relaxed) + 1;
                    if attempt == 2 {
                        failure.headers()
                    } else {
                        Ok(vec![("x-attempt".into(), attempt.to_string().into())])
                    }
                }))
                .connect();
            let (client, (first, headers)) = tokio::join!(connect, provider_peer(&listener));
            let client = client.unwrap();
            assert_eq!(headers["x-attempt"], "1");
            assert_eq!(state_events.recv().await.unwrap(), SocketState::Connected);
            let auth = AuthTracker::new();
            client.set_auth_tracker(auth.clone(), false);
            auth.succeed();
            drop(first);

            let (mut failed, _) = listener.accept().await.unwrap();
            assert_upgrade_eof(&mut failed).await;
            assert_eq!(client.connection_epoch(), 0);
            assert!(!auth.is_authenticated());
            assert!(incoming.try_recv().is_err());
            while let Ok(state) = state_events.try_recv() {
                assert_ne!(state, SocketState::Connected);
            }

            if finite {
                wait_until_async(
                    || async {
                        client.is_closed() && matches!(auth.auth_state(), AuthState::Failed)
                    },
                    TEST_TIMEOUT,
                )
                .await;
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), listener.accept())
                        .await
                        .is_err()
                );
                assert!(incoming.try_recv().is_err());
            } else {
                let (replacement, _) = listener.accept().await.unwrap();
                assert_eq!(auth.auth_state(), AuthState::Unauthenticated);
                assert!(client.is_reconnecting());
                assert_eq!(client.connection_epoch(), 0);
                assert!(incoming.try_recv().is_err());
                assert!(state_events.try_recv().is_err());
                let replacement = accept_hdr_async(
                    replacement,
                    |request: &server::Request, response: server::Response| {
                        assert_eq!(request.headers()["x-attempt"], "3");
                        Ok(response)
                    },
                )
                .await
                .unwrap();
                assert_eq!(
                    incoming.recv().await.unwrap(),
                    (1, WsMessage::text(RECONNECTED))
                );
                assert_eq!(state_events.recv().await.unwrap(), SocketState::Connected);
                assert!(!auth.is_authenticated());
                assert!(incoming.try_recv().is_err());
                auth.succeed();
                assert!(auth.is_authenticated());
                client.disconnect().await;
                drop(replacement);
            }

            #[cfg(target_os = "linux")]
            {
                let logs = capture.messages();
                assert!(logs.iter().any(|(level, message)| *level == Level::Warn
                    && message == "Reconnect attempt 1 failed: I/O error: InvalidInput"));
                assert!(
                    logs.iter()
                        .all(|(_, message)| !message.contains(PROVIDER_SECRET))
                );
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn disconnect_during_header_provider_backoff_stops_attempts() {
        #[cfg(target_os = "linux")]
        let capture = capture_logs_for(PROVIDER_LOG_TARGETS).await;
        tokio::time::timeout(Duration::from_secs(25), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut config = provider_config(&listener, TransportBackend::Tungstenite);
            config.reconnect_delay_initial_ms = Some(13_000);
            config.reconnect_delay_max_ms = Some(13_000);
            config.reconnect_jitter_ms = Some(0);

            let calls = Arc::new(AtomicU32::new(0));
            let provider_calls = Arc::clone(&calls);
            let weak_capture = Arc::downgrade(&provider_calls);
            let (handler, mut incoming) = channel_epoch_message_handler();
            let connect = WebSocketClient::epoch_builder()
                .config(config)
                .epoch_handler(handler)
                .header_provider(Arc::new(move || {
                    if provider_calls.fetch_add(1, Ordering::Relaxed) == 0 {
                        Ok(vec![])
                    } else {
                        Err(WebSocketHeaderProviderError)
                    }
                }))
                .connect();
            let (client, (first, _)) = tokio::join!(connect, provider_peer(&listener));
            let client = client.unwrap();
            drop(first);

            for _ in 0..2 {
                let (mut failed, _) = listener.accept().await.unwrap();
                assert_upgrade_eof(&mut failed).await;
            }
            #[cfg(target_os = "linux")]
            wait_until_async(
                || async {
                    capture.messages().iter().any(|(level, message)| {
                        *level == Level::Warn && message == "Backing off for 13s..."
                    })
                },
                TEST_TIMEOUT,
            )
            .await;
            assert!(client.is_reconnecting());
            assert_eq!(calls.load(Ordering::Relaxed), 3);
            tokio::time::timeout(Duration::from_secs(2), client.disconnect())
                .await
                .unwrap();
            assert!(client.is_disconnected());
            drop(calls);
            assert!(weak_capture.upgrade().is_none());

            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(14)).await;
            tokio::time::resume();
            assert!(
                tokio::time::timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
            assert!(incoming.try_recv().is_err());
        })
        .await
        .unwrap();
    }

    #[rstest]
    #[case::tungstenite(TransportBackend::Tungstenite)]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo(TransportBackend::Sockudo)
    )]
    #[tokio::test]
    async fn header_provider_skips_failed_transport_setup(
        #[case] backend: TransportBackend,
        #[values(false, true)] tls: bool,
    ) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        let mut config = reconnect_test_config(port);
        config.backend = backend;
        let calls = Arc::new(AtomicU32::new(0));
        let provider_calls = Arc::clone(&calls);
        let (peer, _reserved) = if tls {
            config.url = format!("wss://127.0.0.1:{port}");
            let listener = socket.listen(1).unwrap();
            let peer = task::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert_eq!(stream.read_u8().await.unwrap(), 0x16); // TLS handshake record
            });
            (Some(peer), None)
        } else {
            (None, Some(socket))
        };
        let error = WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .header_provider(Arc::new(move || {
                provider_calls.fetch_add(1, Ordering::Relaxed);
                Ok(vec![])
            }))
            .connect()
            .await
            .unwrap_err();

        if let Some(peer) = peer {
            tokio::time::timeout(TEST_TIMEOUT, peer)
                .await
                .unwrap()
                .unwrap();
        } else {
            assert!(
                matches!(error, TransportError::Io(e) if e.kind() == std::io::ErrorKind::ConnectionRefused)
            );
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    fn initial_connect_retry_policy(
        max_attempts: u32,
        initial_delay_ms: u64,
    ) -> InitialConnectRetryPolicy {
        InitialConnectRetryPolicy {
            max_attempts: std::num::NonZeroU32::new(max_attempts).unwrap(),
            delay_initial: Duration::from_millis(initial_delay_ms),
            delay_max: Duration::from_millis(initial_delay_ms),
            backoff_factor: 2.0,
            jitter_ms: 0,
        }
    }

    #[rstest]
    #[case(TransportError::UpgradeRejected(408), true)]
    #[case(TransportError::UpgradeRejected(425), true)]
    #[case(TransportError::UpgradeRejected(429), true)]
    #[case(TransportError::UpgradeRejected(500), true)]
    #[case(TransportError::UpgradeRejected(599), true)]
    #[case(TransportError::UpgradeRejected(404), false)]
    #[case(TransportError::UpgradeRejected(600), false)]
    #[case(TransportError::ProxyConnectRejected(429), true)]
    #[case(TransportError::ProxyConnectRejected(407), false)]
    #[case(TransportError::ConnectionClosed, true)]
    #[case(
        TransportError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)),
        true
    )]
    #[case(
        TransportError::Io(std::io::Error::from(std::io::ErrorKind::Interrupted)),
        true
    )]
    #[case(
        TransportError::Io(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        false
    )]
    #[case(
        TransportError::Io(std::io::Error::from(std::io::ErrorKind::InvalidData)),
        false
    )]
    #[case(
        TransportError::Io(std::io::Error::from(std::io::ErrorKind::Unsupported)),
        false
    )]
    #[case(
        TransportError::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        false
    )]
    #[case(TransportError::Handshake("malformed".to_string()), false)]
    fn initial_connect_error_classification(#[case] error: TransportError, #[case] expected: bool) {
        assert_eq!(is_retryable_initial_connect_error(&error), expected);
    }

    async fn rejected_upgrade_attempts(
        status: u16,
        backend: TransportBackend,
        retry_policy: Option<InitialConnectRetryPolicy>,
    ) -> u64 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicU64::new(0));
        let accepted_server = Arc::clone(&accepted);

        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                accepted_server.fetch_add(1, Ordering::SeqCst);
                let mut request = Vec::new();

                loop {
                    let mut chunk = [0; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }

                    request.extend_from_slice(&chunk[..n]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }

                stream
                    .write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
            }
        });

        let (handler, _rx) = channel_message_handler();
        let mut config = reconnect_test_config(port);
        config.backend = backend;
        WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .maybe_initial_connect_retry_policy(retry_policy)
            .connect()
            .await
            .expect_err("server always rejects the upgrade");

        let attempts = accepted.load(Ordering::SeqCst);
        server.abort();
        attempts
    }

    async fn closed_proxy_attempts() -> u64 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicU64::new(0));
        let accepted_server = Arc::clone(&accepted);

        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                accepted_server.fetch_add(1, Ordering::SeqCst);
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await.unwrap();
            }
        });

        let (handler, _rx) = channel_message_handler();
        let mut config = reconnect_test_config(9);
        config.proxy_url = Some(format!("http://{proxy_addr}"));
        WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .initial_connect_retry_policy(initial_connect_retry_policy(3, 1))
            .connect()
            .await
            .expect_err("proxy always closes before its CONNECT response");

        let attempts = accepted.load(Ordering::SeqCst);
        server.abort();
        attempts
    }

    #[rstest]
    #[tokio::test]
    async fn initial_connect_cancellation_interrupts_in_flight_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
        });

        let token = CancellationToken::new();
        let (handler, _rx) = channel_message_handler();
        let mut config = reconnect_test_config(port);
        config.connect_timeout_ms = Some(10_000);
        let connect = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .initial_connect_retry_policy(initial_connect_retry_policy(5, 30_000))
            .cancellation_token(token.clone())
            .connect();
        tokio::pin!(connect);

        tokio::select! {
            biased;
            result = &mut connect => panic!("connect completed before cancellation: {result:?}"),
            result = accepted_rx => result.unwrap(),
        }
        token.cancel();

        let err = tokio::time::timeout(Duration::from_millis(250), connect)
            .await
            .expect("cancellation should interrupt the handshake")
            .expect_err("cancelled connect should fail");
        assert!(
            matches!(err, TransportError::Io(ref e) if e.kind() == std::io::ErrorKind::Interrupted)
        );
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn timed_out_initial_connect_attempt_is_retried() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicU64::new(0));
        let accepted_server = Arc::clone(&accepted);

        // Accept the TCP connection but never complete the upgrade, so every attempt
        // reaches the connect timeout rather than failing fast.
        let server = tokio::spawn(async move {
            let mut held = Vec::new();

            loop {
                let (stream, _) = listener.accept().await.unwrap();
                accepted_server.fetch_add(1, Ordering::SeqCst);
                held.push(stream);
            }
        });

        let (handler, _rx) = channel_message_handler();
        let mut config = reconnect_test_config(port);
        config.connect_timeout_ms = Some(50);
        let err = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .initial_connect_retry_policy(initial_connect_retry_policy(3, 1))
            .connect()
            .await
            .expect_err("every attempt times out");

        assert!(matches!(
            err,
            TransportError::Io(ref e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    && e.to_string() == "connection timed out after 0.05s"
        ));

        // The ladder must exhaust its attempts: a timeout is transient, so returning after
        // the first one leaves this at 1. Wait for the count rather than sampling it, since
        // the final connection can complete through the listen backlog before the accepting
        // task is scheduled to record it.
        let counted = tokio::time::timeout(Duration::from_secs(1), async {
            while accepted.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;

        assert!(
            counted.is_ok(),
            "expected 3 connection attempts, observed {}",
            accepted.load(Ordering::SeqCst)
        );
        // Exactly three: the wait above resolves the scheduling race, but the ladder must
        // also stop at its configured maximum rather than exceeding it.
        assert_eq!(accepted.load(Ordering::SeqCst), 3);
        server.abort();
    }

    #[rstest]
    #[case::too_many_requests(429)]
    #[case::server_error(503)]
    #[tokio::test]
    async fn transient_upgrade_rejection_is_retried(#[case] status: u16) {
        assert_eq!(
            rejected_upgrade_attempts(
                status,
                TransportBackend::Tungstenite,
                Some(initial_connect_retry_policy(3, 1)),
            )
            .await,
            3
        );
    }

    #[rstest]
    #[tokio::test]
    async fn initial_connect_without_retry_policy_makes_one_attempt() {
        assert_eq!(
            rejected_upgrade_attempts(503, TransportBackend::Tungstenite, None).await,
            1
        );
    }

    #[cfg(feature = "transport-sockudo")]
    #[rstest]
    #[tokio::test]
    async fn sockudo_too_many_requests_upgrade_rejection_is_retried() {
        assert_eq!(
            rejected_upgrade_attempts(
                429,
                TransportBackend::Sockudo,
                Some(initial_connect_retry_policy(3, 1)),
            )
            .await,
            3
        );
    }

    #[rstest]
    #[tokio::test]
    async fn permanent_upgrade_rejection_is_not_retried() {
        assert_eq!(
            rejected_upgrade_attempts(
                404,
                TransportBackend::Tungstenite,
                Some(initial_connect_retry_policy(3, 1)),
            )
            .await,
            1
        );
    }

    #[rstest]
    #[tokio::test]
    async fn proxy_close_before_connect_response_is_retried() {
        assert_eq!(closed_proxy_attempts().await, 3);
    }

    #[rstest]
    #[tokio::test]
    async fn initial_connect_cancellation_interrupts_retry_backoff() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicU64::new(0));
        let accepted_server = Arc::clone(&accepted);
        let (rejected_tx, rejected_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut rejected_tx = Some(rejected_tx);

            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                accepted_server.fetch_add(1, Ordering::SeqCst);
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await.unwrap();
                stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\n")
                    .await
                    .unwrap();

                if let Some(rejected_tx) = rejected_tx.take() {
                    rejected_tx.send(()).unwrap();
                }
            }
        });

        let token = CancellationToken::new();
        let (handler, _rx) = channel_message_handler();
        let connect = WebSocketClient::builder()
            .config(reconnect_test_config(port))
            .message_handler(handler)
            .initial_connect_retry_policy(initial_connect_retry_policy(5, 30_000))
            .cancellation_token(token.clone())
            .connect();
        tokio::pin!(connect);

        tokio::select! {
            biased;
            result = &mut connect => panic!("connect completed before backoff: {result:?}"),
            result = rejected_rx => result.unwrap(),
        }
        assert!(futures_util::poll!(&mut connect).is_pending());
        token.cancel();

        let error = tokio::time::timeout(Duration::from_millis(250), connect)
            .await
            .expect("cancellation should interrupt retry backoff")
            .expect_err("cancelled connect should fail");

        assert!(
            matches!(error, TransportError::Io(ref error) if error.kind() == std::io::ErrorKind::Interrupted)
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn permanent_initial_connect_error_does_not_wait_for_retry_ladder() {
        let (handler, _rx) = channel_message_handler();
        let mut config = reconnect_test_config(1);
        config.url = "not a websocket URL".to_string();
        let connect = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .initial_connect_retry_policy(initial_connect_retry_policy(5, 30_000))
            .connect();

        let err = tokio::time::timeout(Duration::from_millis(250), connect)
            .await
            .expect("permanent error should not enter retry backoff")
            .expect_err("invalid URL should fail");
        assert!(matches!(
            err,
            TransportError::InvalidUrl(_) | TransportError::Handshake(_)
        ));
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn connection_rate_limit_gates_initial_connect_and_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _first = accept_async(stream).await.unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let _second = accept_async(stream).await.unwrap();
            std::future::pending::<()>().await;
        });

        let key = Ustr::from("connection-attempt");

        let limiter = Arc::new(RateLimiter::new_with_quota(
            None,
            vec![(key, Quota::with_period(Duration::from_secs(1)).unwrap())],
        ));

        limiter.await_keys_ready(Some(&[key])).await.unwrap();

        let rate_limit = ConnectionRateLimit {
            limiter,
            keys: Arc::from([key]),
        };

        let (handler, _rx) = channel_message_handler();
        let mut config = reconnect_test_config(port);
        config.connect_timeout_ms = Some(10_000);
        let initial = WebSocketClientInner::connect_url_with_handler(
            config,
            Some(IncomingHandler::Message(handler)),
            None,
            None,
            None,
            Some(rate_limit),
            InitialConnectOptions::default(),
        );
        tokio::pin!(initial);
        assert!(futures_util::poll!(&mut initial).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;

        // Paused time auto-advances while the runtime waits on socket I/O, which
        // would fire the connect timeout, so run the handshake on the real clock
        tokio::time::resume();
        let mut inner = initial.await.unwrap();
        tokio::time::pause();

        inner
            .connection_mode
            .store(ConnectionMode::Reconnect.as_u8(), Ordering::SeqCst);
        let reconnect = inner.reconnect_with_outcome();
        tokio::pin!(reconnect);
        assert!(futures_util::poll!(&mut reconnect).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        assert_eq!(reconnect.await.unwrap(), ReconnectOutcome::Reconnected);

        server.abort();
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn initial_connect_cancellation_interrupts_connection_rate_limit_wait() {
        let key = Ustr::from("connection-attempt");

        let limiter = Arc::new(RateLimiter::new_with_quota(
            None,
            vec![(key, Quota::with_period(Duration::from_secs(1)).unwrap())],
        ));

        limiter.await_keys_ready(Some(&[key])).await.unwrap();

        let rate_limit = ConnectionRateLimit {
            limiter,
            keys: Arc::from([key]),
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let provider_calls = Arc::clone(&calls);
        let token = CancellationToken::new();
        let (handler, _rx) = channel_message_handler();

        let connect = WebSocketClientInner::connect_url_with_handler(
            reconnect_test_config(1),
            Some(IncomingHandler::Message(handler)),
            None,
            None,
            None,
            Some(rate_limit),
            InitialConnectOptions {
                retry_policy: None,
                cancellation_token: Some(token.clone()),
                header_provider: Some(Arc::new(move || {
                    provider_calls.fetch_add(1, Ordering::Relaxed);
                    Ok(vec![])
                })),
            },
        );

        tokio::pin!(connect);
        assert!(futures_util::poll!(&mut connect).is_pending());

        token.cancel();
        let error = connect.await.expect_err("cancelled connect should fail");
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        assert!(
            matches!(error, TransportError::Io(ref error) if error.kind() == std::io::ErrorKind::Interrupted)
        );
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn initial_connect_rejects_connection_weight_above_burst() {
        let key = Ustr::from("connection-attempt");
        let quota = Quota::with_period(Duration::from_secs(1)).unwrap();
        let limiter = Arc::new(RateLimiter::new_with_quota(None, vec![(key, quota)]));
        let (handler, _rx) = channel_message_handler();

        let connect = WebSocketClient::builder()
            .config(reconnect_test_config(1))
            .message_handler(handler)
            .connection_rate_limiter(Arc::clone(&limiter))
            .connection_rate_keys(Arc::from([key; 2]))
            .initial_connect_retry_policy(initial_connect_retry_policy(5, 30_000))
            .connect();
        tokio::pin!(connect);

        let std::task::Poll::Ready(Err(TransportError::Io(error))) =
            futures_util::poll!(&mut connect)
        else {
            panic!("Expected an immediate admission error");
        };

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            "Rate limit reservation weight 2 exceeds burst capacity 1"
        );
        assert_eq!(limiter.check_key(&key), Ok(()));
    }

    #[rstest]
    #[tokio::test]
    async fn reconnect_closes_when_connection_weight_exceeds_updated_burst() {
        #[cfg(target_os = "linux")]
        let capture = capture_logs_for(&["nautilus_network::websocket::client"]).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (close, close_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            close_rx.await.unwrap();
            socket.close(None).await.unwrap();
            listener
        });

        let key = Ustr::from("connection-attempt");
        let quota = Quota::with_period(Duration::from_secs(1)).unwrap();

        let limiter = Arc::new(RateLimiter::new_with_quota(
            Some(quota.allow_burst(std::num::NonZeroU32::new(2).unwrap())),
            vec![],
        ));

        let (handler, _rx) = channel_message_handler();
        let ws_client = WebSocketClient::builder()
            .config(reconnect_test_config(port))
            .message_handler(handler)
            .connection_rate_limiter(Arc::clone(&limiter))
            .connection_rate_keys(Arc::from([key; 2]))
            .connect()
            .await
            .unwrap();

        limiter.add_quota_for_key(key, quota);
        close.send(()).unwrap();
        let listener = server.await.unwrap();
        wait_until_async(|| async { ws_client.is_closed() }, Duration::from_secs(3)).await;

        assert!(futures_util::poll!(std::pin::pin!(listener.accept())).is_pending());
        assert_eq!(limiter.check_key(&key), Ok(()));
        #[cfg(target_os = "linux")]
        assert!(
            capture.messages().contains(&(
                log::Level::Warn,
                "Reconnect rejected: Rate limit reservation weight 2 exceeds burst capacity 1"
                    .to_string(),
            ))
        );
    }

    #[rstest]
    #[tokio::test]
    async fn send_rejects_weight_above_burst_before_enqueue() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            socket.next().await.unwrap().unwrap()
        });

        let quota = Quota::with_period(Duration::from_secs(1)).unwrap();
        let limiter = Arc::new(RateLimiter::new_with_quota(Some(quota), vec![]));
        let (handler, _rx) = channel_message_handler();
        let ws_client = WebSocketClient::builder()
            .config(reconnect_test_config(port))
            .message_handler(handler)
            .rate_limiter(Arc::clone(&limiter))
            .connect()
            .await
            .unwrap();
        let key = Ustr::from("messages");
        let keys = [key; 2];

        let send = ws_client.send_text("rejected".to_string(), Some(&keys));
        tokio::pin!(send);
        assert!(matches!(
            futures_util::poll!(&mut send),
            std::task::Poll::Ready(Err(SendError::InvalidInput(message)))
                if message == "Rate limit reservation weight 2 exceeds burst capacity 1"
        ));
        assert_eq!(limiter.check_key(&key), Ok(()));

        ws_client
            .send_text("accepted".to_string(), None)
            .await
            .unwrap();
        let message = tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message, WsMessage::Text("accepted".into()));
    }

    #[cfg(target_os = "linux")]
    #[rstest]
    #[tokio::test]
    async fn test_inner_drop_aborts_running_tasks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _websocket = accept_async(stream).await.unwrap();
            std::future::pending::<()>().await;
        });

        let (handler, _rx) = channel_message_handler();
        let inner =
            WebSocketClientInner::connect_url(reconnect_test_config(port), Some(handler), None)
                .await
                .unwrap();
        let capture = capture_logs_for(&["nautilus_network::logging"]).await;

        drop(inner);
        let aborted: Vec<_> = capture
            .messages()
            .into_iter()
            .filter(|(_, message)| message.starts_with("Aborted task"))
            .collect();

        assert_eq!(
            aborted,
            vec![
                (Level::Debug, "Aborted task 'read'".to_string()),
                (Level::Debug, "Aborted task 'write'".to_string()),
            ]
        );
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_inner_drop_aborts_stalled_write() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _websocket = accept_async(stream).await.unwrap();
            std::future::pending::<()>().await;
        });

        let (handler, _rx) = channel_message_handler();
        let inner =
            WebSocketClientInner::connect_url(reconnect_test_config(port), Some(handler), None)
                .await
                .unwrap();

        let state = Arc::new(BlockingFailState::default());

        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::clone(&state),
        });

        let (blocking_writer, _reader) = transport.split();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel();
        inner
            .writer_tx
            .send_update(WriterCommand::Update(blocking_writer, update_tx))
            .unwrap();
        let epoch = tokio::time::timeout(TEST_TIMEOUT, update_rx)
            .await
            .unwrap()
            .unwrap();

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        inner
            .writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("stalled"),
                connection_epoch: epoch,
                response_tx,
            })
            .unwrap();

        tokio::time::timeout(TEST_TIMEOUT, state.send_entered_notify.notified())
            .await
            .unwrap();

        drop(inner);

        // A write that is not aborted replies `WriteTimeout` after its deadline
        let response = tokio::time::timeout(TEST_TIMEOUT, response_rx)
            .await
            .unwrap();

        assert!(
            response.is_err(),
            "stalled write was not aborted: {response:?}"
        );
        server.abort();
    }

    #[rstest]
    #[case::tungstenite(TransportBackend::Tungstenite)]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo(TransportBackend::Sockudo)
    )]
    #[tokio::test]
    async fn test_direct_reconnect_restores_handler_after_peer_close(
        #[case] backend: TransportBackend,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (close_tx, close_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut first = accept_async(stream).await.unwrap();
            first
                .send(WsMessage::Text("original".into()))
                .await
                .unwrap();
            first.close(None).await.unwrap();

            let (stream, _) = listener.accept().await.unwrap();
            let mut second = accept_async(stream).await.unwrap();
            second
                .send(WsMessage::Text("replacement".into()))
                .await
                .unwrap();
            close_rx.await.unwrap();
            second.close(None).await.unwrap();
        });

        let mut config = reconnect_test_config(port);
        config.backend = backend;
        let (handler, mut rx) = channel_message_handler();
        let mut inner = WebSocketClientInner::connect_url(config, Some(handler), None)
            .await
            .unwrap();

        let original = tokio::time::timeout(TEST_TIMEOUT, rx.recv()).await.unwrap();
        assert_eq!(original, Some(WsMessage::Text("original".into())));
        tokio::time::timeout(TEST_TIMEOUT, inner.read_task.as_mut().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(!inner.is_alive());

        tokio::time::timeout(TEST_TIMEOUT, inner.reconnect())
            .await
            .unwrap()
            .unwrap();

        let replacement = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
            .await
            .expect("direct reconnect did not restore handler delivery");
        assert_eq!(replacement, Some(WsMessage::Text("replacement".into())));
        assert!(inner.is_alive());

        close_tx.send(()).unwrap();
        tokio::time::timeout(TEST_TIMEOUT, inner.read_task.as_mut().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        );
        await_task_termination(server, "server").await;
    }

    #[rstest]
    #[tokio::test]
    async fn test_direct_reconnect_keeps_handler_after_upgrade_rejection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send_tx, send_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            _ = read_http_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(stream);

            send_rx.await.unwrap();
            ws_client
                .send(WsMessage::Text("original".into()))
                .await
                .unwrap();
            ws_client.close(None).await.unwrap();
        });

        let (handler, mut rx) = channel_message_handler();
        let mut inner =
            WebSocketClientInner::connect_url(reconnect_test_config(port), Some(handler), None)
                .await
                .unwrap();
        let error = inner.reconnect().await.unwrap_err();

        assert!(matches!(error, TransportError::UpgradeRejected(503)));
        assert_eq!(
            ConnectionMode::from_atomic(&inner.connection_mode),
            ConnectionMode::Active
        );

        send_tx.send(()).unwrap();
        let original = tokio::time::timeout(TEST_TIMEOUT, rx.recv()).await.unwrap();
        assert_eq!(original, Some(WsMessage::Text("original".into())));
        await_task_termination(server, "server").await;
    }

    #[rstest]
    #[tokio::test]
    async fn test_direct_reconnect_keeps_handler_when_update_is_cancelled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send_tx, send_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let _replacement = accept_async(stream).await.unwrap();

            send_rx.await.unwrap();
            ws_client
                .send(WsMessage::Text("original".into()))
                .await
                .unwrap();
            ws_client.close(None).await.unwrap();
        });

        let (handler, mut rx) = channel_message_handler();
        let mut inner =
            WebSocketClientInner::connect_url(reconnect_test_config(port), Some(handler), None)
                .await
                .unwrap();
        let (writer_tx, mut writer_rx) = crate::writer::channel(1);
        let _original_writer_tx = std::mem::replace(&mut inner.writer_tx, writer_tx);

        let update = {
            let reconnect = inner.reconnect();
            tokio::pin!(reconnect);
            tokio::select! {
                result = &mut reconnect => panic!("Reconnect finished before writer update: {result:?}"),
                update = tokio::time::timeout(TEST_TIMEOUT, writer_rx.recv()) => update.unwrap().unwrap(),
            }
        };

        let (WriterCommand::Update(_writer, acknowledgment), _permit) = update else {
            panic!("Expected a reconnect writer update");
        };

        assert!(acknowledgment.is_closed());
        assert_eq!(
            ConnectionMode::from_atomic(&inner.connection_mode),
            ConnectionMode::Active
        );

        send_tx.send(()).unwrap();
        let original = tokio::time::timeout(TEST_TIMEOUT, rx.recv()).await.unwrap();
        assert_eq!(original, Some(WsMessage::Text("original".into())));
        await_task_termination(server, "server").await;
    }

    #[rstest]
    #[case(ConnectionMode::Disconnect)]
    #[case(ConnectionMode::Closed)]
    #[tokio::test]
    async fn test_reconnect_is_aborted_in_terminal_mode(#[case] mode: ConnectionMode) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _websocket = accept_async(stream).await.unwrap();
            std::future::pending::<()>().await;
        });

        let (handler, _rx) = channel_message_handler();
        let mut inner =
            WebSocketClientInner::connect_url(reconnect_test_config(port), Some(handler), None)
                .await
                .unwrap();
        inner.connection_mode.store(mode.as_u8(), Ordering::SeqCst);

        let outcome = inner.reconnect_with_outcome().await;
        let direct = inner.reconnect().await;

        assert_eq!(outcome.unwrap(), ReconnectOutcome::Aborted);
        assert!(matches!(direct, Err(TransportError::ConnectionClosed)));
        assert_eq!(ConnectionMode::from_atomic(&inner.connection_mode), mode);
        server.abort();
    }

    #[rstest]
    #[case::direct(true)]
    #[case::internal(false)]
    #[tokio::test]
    async fn test_stream_reconnect_notifies_closed(#[case] direct: bool) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _websocket = accept_async(stream).await.unwrap();
            std::future::pending::<()>().await;
        });

        let mut inner = WebSocketClientInner::connect_url(reconnect_test_config(port), None, None)
            .await
            .unwrap();
        let state_notify = Arc::clone(&inner.state_notify);
        let mut notified = std::pin::pin!(state_notify.notified());
        notified.as_mut().enable();

        if direct {
            inner.reconnect().await.unwrap();
        } else {
            let outcome = inner.reconnect_with_outcome().await.unwrap();
            assert_eq!(outcome, ReconnectOutcome::Aborted);
        }

        assert_eq!(
            ConnectionMode::from_atomic(&inner.connection_mode),
            ConnectionMode::Closed
        );
        tokio::time::timeout(TEST_TIMEOUT, notified)
            .await
            .expect("stream close notification was not published");
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_reconnect_outcome_is_reconnected_with_handler() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _first = accept_async(stream).await.unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let mut second = accept_async(stream).await.unwrap();
            second
                .send(WsMessage::Text("replacement".into()))
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });

        let (epoch_handler, mut epoch_rx) = channel_epoch_message_handler();
        let mut inner = WebSocketClientInner::connect_url_with_handler(
            reconnect_test_config(port),
            Some(IncomingHandler::Epoch(epoch_handler)),
            None,
            None,
            None,
            None,
            InitialConnectOptions::default(),
        )
        .await
        .unwrap();
        inner
            .connection_mode
            .store(ConnectionMode::Reconnect.as_u8(), Ordering::SeqCst);

        let outcome = inner.reconnect_with_outcome().await.unwrap();

        assert_eq!(outcome, ReconnectOutcome::Reconnected);
        assert_eq!(
            ConnectionMode::from_atomic(&inner.connection_mode),
            ConnectionMode::Active
        );
        let (epoch, message) = tokio::time::timeout(TEST_TIMEOUT, epoch_rx.recv())
            .await
            .expect("replacement epoch message was not delivered")
            .expect("epoch handler channel closed");
        assert_eq!(epoch, 1);
        assert_eq!(message, WsMessage::Text("replacement".into()));
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_inner_drop_invalidates_read_fence_and_aborts_tasks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _websocket = accept_async(stream).await.unwrap();
            std::future::pending::<()>().await;
        });

        let mut config = reconnect_test_config(port);
        config.heartbeat_interval_secs = Some(60);
        let (handler, _handler_rx) = channel_message_handler();
        let inner = WebSocketClientInner::connect_url(config, Some(handler), None)
            .await
            .unwrap();
        let read_fence = inner
            .read_fence
            .clone()
            .expect("read fence should exist in handler mode");
        let read_abort = inner
            .read_task
            .as_ref()
            .expect("read task should be spawned in handler mode")
            .abort_handle();
        let write_abort = inner.write_task.abort_handle();
        let heartbeat_abort = inner
            .heartbeat_task
            .as_ref()
            .expect("heartbeat task should be spawned for a configured heartbeat")
            .abort_handle();

        assert!(read_fence.is_valid(), "read fence should start valid");
        assert!(
            !read_abort.is_finished(),
            "read task should be running before drop"
        );
        assert!(
            !write_abort.is_finished(),
            "write task should be running before drop"
        );
        assert!(
            !heartbeat_abort.is_finished(),
            "heartbeat task should be running before drop"
        );

        drop(inner);
        wait_until_async(
            || async {
                read_abort.is_finished()
                    && write_abort.is_finished()
                    && heartbeat_abort.is_finished()
            },
            TEST_TIMEOUT,
        )
        .await;

        assert!(!read_fence.is_valid(), "read fence was not invalidated");
        assert!(read_abort.is_finished(), "read task was not aborted");
        assert!(write_abort.is_finished(), "write task was not aborted");
        assert!(
            heartbeat_abort.is_finished(),
            "heartbeat task was not aborted"
        );
        server.abort();
    }

    struct RecordingServer {
        task: JoinHandle<()>,
        port: u16,
        messages: Arc<tokio::sync::Mutex<Vec<String>>>,
        binary_frames: Arc<tokio::sync::Mutex<Vec<Vec<u8>>>>,
        control_frames: Arc<tokio::sync::Mutex<Vec<String>>>,
        connections: Arc<AtomicUsize>,
    }

    async fn read_http_request<S>(stream: &mut S) -> Vec<u8>
    where
        S: AsyncRead + Unpin,
    {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 256];
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "HTTP request closed before headers completed");
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                return buf;
            }
        }
    }

    #[cfg(feature = "transport-sockudo")]
    fn extract_header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request.lines().find_map(|line| {
            let (header_name, header_value) = line.split_once(':')?;
            if header_name.eq_ignore_ascii_case(name) {
                Some(header_value.trim())
            } else {
                None
            }
        })
    }

    #[cfg(feature = "transport-sockudo")]
    #[derive(Clone, Debug)]
    struct HeaderAssertCallback {
        key: String,
        value: HeaderValue,
    }

    #[cfg(feature = "transport-sockudo")]
    impl Callback for HeaderAssertCallback {
        #[expect(
            clippy::panic_in_result_fn,
            reason = "assertion failures should fail the test"
        )]
        fn on_request(
            self,
            request: &server::Request,
            response: server::Response,
        ) -> Result<server::Response, server::ErrorResponse> {
            assert_eq!(request.headers().get(&self.key), Some(&self.value));
            Ok(response)
        }
    }

    impl RecordingServer {
        async fn setup() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let messages = Arc::new(tokio::sync::Mutex::new(Vec::new()));
            let messages_clone = Arc::clone(&messages);
            let binary_frames = Arc::new(tokio::sync::Mutex::new(Vec::new()));
            let binary_frames_clone = Arc::clone(&binary_frames);
            let control_frames = Arc::new(tokio::sync::Mutex::new(Vec::new()));
            let control_frames_clone = Arc::clone(&control_frames);
            let connections = Arc::new(AtomicUsize::new(0));
            let connections_clone = Arc::clone(&connections);

            let task = task::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut websocket = accept_async(stream).await.unwrap();
                    connections_clone.fetch_add(1, Ordering::SeqCst);
                    let messages = Arc::clone(&messages_clone);
                    let binary_frames = Arc::clone(&binary_frames_clone);
                    let control_frames = Arc::clone(&control_frames_clone);

                    task::spawn(async move {
                        while let Some(Ok(msg)) = websocket.next().await {
                            match msg {
                                WsMessage::Text(text) => {
                                    messages.lock().await.push(text.to_string());
                                }
                                WsMessage::Binary(data) => {
                                    binary_frames.lock().await.push(data.to_vec());
                                }
                                WsMessage::Pong(data) => {
                                    control_frames
                                        .lock()
                                        .await
                                        .push(format!("pong:{}", String::from_utf8_lossy(&data)));
                                }
                                WsMessage::Close(_) => {
                                    let _ = websocket.close(None).await;
                                    break;
                                }
                                _ => {}
                            }
                        }
                    });
                }
            });

            Self {
                task,
                port,
                messages,
                binary_frames,
                control_frames,
                connections,
            }
        }

        async fn messages(&self) -> Vec<String> {
            self.messages.lock().await.clone()
        }

        async fn binary_frames(&self) -> Vec<Vec<u8>> {
            self.binary_frames.lock().await.clone()
        }

        async fn control_frames(&self) -> Vec<String> {
            self.control_frames.lock().await.clone()
        }

        async fn wait_for_connections(&self, expected: usize) {
            wait_until_async(
                || async { self.connections.load(Ordering::SeqCst) == expected },
                TEST_TIMEOUT,
            )
            .await;
        }
    }

    impl Drop for RecordingServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_manual_reconnect_waits_for_slow_loss_callback_and_new_auth() {
        let server = RecordingServer::setup().await;
        let tracker = AuthTracker::new();
        let _initial_auth = tracker.begin();
        tracker.succeed();
        let states = Arc::new(Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let auth_at_loss = Arc::new(Mutex::new(Vec::new()));
        let auth_at_loss_callback = Arc::clone(&auth_at_loss);
        let tracker_callback = tracker.clone();
        let callback_release = Arc::new((Mutex::new(false), Condvar::new()));
        let callback_release_guard = CondvarReleaseGuard::new(callback_release.as_ref());
        let callback_release_clone = Arc::clone(&callback_release);
        let (callback_entered_tx, callback_entered_rx) = std::sync::mpsc::channel();

        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
            if state == SocketState::Disconnected {
                auth_at_loss_callback
                    .lock()
                    .push(tracker_callback.auth_state());
                callback_entered_tx.send(()).unwrap();
                let (lock, condvar) = callback_release_clone.as_ref();
                let mut released = lock.lock();
                while !*released {
                    condvar.wait(&mut released);
                }
            }
        });

        let (handler, mut handler_rx) = channel_message_handler();
        let client = WebSocketClient::builder()
            .config(reconnect_test_config(server.port))
            .message_handler(handler)
            .state_sink(sink)
            .connect()
            .await
            .unwrap();
        client.set_auth_tracker(tracker.clone(), true);
        server.wait_for_connections(1).await;

        let handle = client.reconnect_handle();
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        let request_thread = std::thread::spawn(move || {
            request_tx.send(handle.request_reconnect()).unwrap();
        });

        recv_rendezvous(callback_entered_rx, "slow reconnect callback entry").await;
        client
            .writer_tx
            .send(WriterCommand::Send(Message::text("buffered")))
            .unwrap();
        server.wait_for_connections(2).await;
        tokio::time::sleep(Duration::from_millis(250)).await;

        assert_eq!(client.connection_mode(), ConnectionMode::Reconnect);
        assert!(!client.reconnect_published.load(Ordering::SeqCst));
        assert_eq!(tracker.auth_state(), AuthState::Unauthenticated);
        assert_eq!(*auth_at_loss.lock(), vec![AuthState::Unauthenticated]);
        assert_eq!(
            *states.lock(),
            vec![SocketState::Connected, SocketState::Disconnected]
        );
        assert!(server.messages().await.is_empty());

        callback_release_guard.release();
        assert_eq!(
            recv_rendezvous(request_rx, "manual reconnect result").await,
            ReconnectRequestOutcome::Accepted
        );
        request_thread.join().unwrap();
        wait_until_async(|| async { client.is_active() }, TEST_TIMEOUT).await;
        wait_until_async(
            || {
                let states = Arc::clone(&states);
                async move { states.lock().len() == 3 }
            },
            TEST_TIMEOUT,
        )
        .await;

        let notification = tokio::time::timeout(TEST_TIMEOUT, handler_rx.recv())
            .await
            .expect("reconnect notification was not delivered")
            .expect("handler channel closed");
        assert_eq!(notification, WsMessage::Text(RECONNECTED.into()));
        assert!(handler_rx.try_recv().is_err());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(server.messages().await.is_empty());

        // The auth frame is bound to the replacement connection, so it is written while the
        // replay waits for that authentication.
        let _replacement_auth = tracker.begin();
        client
            .send_bytes_on_connection(b"auth".to_vec(), None, client.connection_epoch())
            .await
            .unwrap();
        wait_until_async(
            || {
                let binary_frames = Arc::clone(&server.binary_frames);
                async move { binary_frames.lock().await.len() == 1 }
            },
            TEST_TIMEOUT,
        )
        .await;
        assert_eq!(server.binary_frames().await, vec![b"auth".to_vec()]);
        assert!(server.messages().await.is_empty());

        tracker.succeed();
        wait_until_async(
            || {
                let messages = Arc::clone(&server.messages);
                async move { messages.lock().await.len() == 1 }
            },
            TEST_TIMEOUT,
        )
        .await;

        client.send_text("live".into(), None).await.unwrap();
        wait_until_async(
            || {
                let messages = Arc::clone(&server.messages);
                async move { messages.lock().await.len() == 2 }
            },
            TEST_TIMEOUT,
        )
        .await;

        assert_eq!(server.messages().await, vec!["buffered", "live"]);
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
        assert_eq!(
            *states.lock(),
            vec![
                SocketState::Connected,
                SocketState::Disconnected,
                SocketState::Connected,
            ]
        );

        client.disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn test_reconnect_handle_is_closed_after_client_drop() {
        let server = RecordingServer::setup().await;
        let (handler, _handler_rx) = channel_message_handler();
        let client = WebSocketClient::builder()
            .config(reconnect_test_config(server.port))
            .message_handler(handler)
            .connect()
            .await
            .unwrap();
        let tracker = AuthTracker::new();
        let pending_auth = tracker.begin();
        client.set_auth_tracker(tracker.clone(), true);
        let controller_abort = client.controller_task.abort_handle();
        let handle = client.reconnect_handle();

        drop(client);
        wait_until_async(|| async { controller_abort.is_finished() }, TEST_TIMEOUT).await;

        assert_eq!(handle.request_reconnect(), ReconnectRequestOutcome::Closed);
        assert_eq!(tracker.auth_state(), AuthState::Failed);
        assert_eq!(
            tokio::time::timeout(TEST_TIMEOUT, pending_auth)
                .await
                .expect("client drop should resolve pending authentication")
                .expect("authentication sender should report its terminal result"),
            Err("WebSocket client closed".to_string())
        );
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_drop_closes_accepted_reconnect() {
        let server = RecordingServer::setup().await;
        let tracker = AuthTracker::new();
        let _initial_auth = tracker.begin();
        tracker.succeed();
        let callback_release = Arc::new((Mutex::new(false), Condvar::new()));
        let callback_release_guard = CondvarReleaseGuard::new(callback_release.as_ref());
        let callback_release_clone = Arc::clone(&callback_release);
        let (callback_entered_tx, callback_entered_rx) = std::sync::mpsc::channel();
        let states = Arc::new(Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
            if state == SocketState::Disconnected {
                callback_entered_tx.send(()).unwrap();
                let (lock, condvar) = callback_release_clone.as_ref();
                let mut released = lock.lock();
                while !*released {
                    condvar.wait(&mut released);
                }
            }
        });

        let (handler, _handler_rx) = channel_message_handler();
        let client = WebSocketClient::builder()
            .config(reconnect_test_config(server.port))
            .message_handler(handler)
            .state_sink(sink)
            .connect()
            .await
            .unwrap();
        client.set_auth_tracker(tracker.clone(), true);
        let controller_abort = client.controller_task.abort_handle();
        let connection_mode = Arc::clone(&client.connection_mode);
        let handle = client.reconnect_handle();
        let surviving_handle = handle.clone();
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        let request_thread = std::thread::spawn(move || {
            request_tx.send(handle.request_reconnect()).unwrap();
        });

        recv_rendezvous(callback_entered_rx, "concurrent drop callback entry").await;
        drop(client);
        wait_until_async(|| async { controller_abort.is_finished() }, TEST_TIMEOUT).await;
        assert_eq!(
            ConnectionMode::from_atomic(&connection_mode),
            ConnectionMode::Closed
        );
        assert_eq!(tracker.auth_state(), AuthState::Failed);

        callback_release_guard.release();
        assert_eq!(
            recv_rendezvous(request_rx, "concurrent drop reconnect result").await,
            ReconnectRequestOutcome::Accepted
        );
        request_thread.join().unwrap();
        assert_eq!(
            surviving_handle.request_reconnect(),
            ReconnectRequestOutcome::Closed
        );
        assert_eq!(
            *states.lock(),
            vec![SocketState::Connected, SocketState::Disconnected]
        );
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_reconnect_callback_can_drop_client() {
        let server = RecordingServer::setup().await;
        let client_slot = Arc::new(Mutex::new(None::<WebSocketClient>));
        let client_slot_callback = Arc::clone(&client_slot);
        let states = Arc::new(Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
            if state == SocketState::Disconnected {
                drop(client_slot_callback.lock().take());
            }
        });

        let (handler, _handler_rx) = channel_message_handler();
        let client = WebSocketClient::builder()
            .config(reconnect_test_config(server.port))
            .message_handler(handler)
            .state_sink(sink)
            .connect()
            .await
            .unwrap();
        let tracker = AuthTracker::new();
        let _initial_auth = tracker.begin();
        tracker.succeed();
        client.set_auth_tracker(tracker.clone(), true);
        let controller_abort = client.controller_task.abort_handle();
        let connection_mode = Arc::clone(&client.connection_mode);
        let handle = client.reconnect_handle();
        let surviving_handle = handle.clone();
        *client_slot.lock() = Some(client);
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            result_tx.send(handle.request_reconnect()).unwrap();
        });

        assert_eq!(
            recv_rendezvous(result_rx, "callback drop reconnect result").await,
            ReconnectRequestOutcome::Accepted
        );
        wait_until_async(|| async { controller_abort.is_finished() }, TEST_TIMEOUT).await;

        assert!(client_slot.lock().is_none());
        assert_eq!(
            ConnectionMode::from_atomic(&connection_mode),
            ConnectionMode::Closed
        );
        assert_eq!(tracker.auth_state(), AuthState::Failed);
        assert_eq!(
            surviving_handle.request_reconnect(),
            ReconnectRequestOutcome::Closed
        );
        assert_eq!(
            *states.lock(),
            vec![SocketState::Connected, SocketState::Disconnected]
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_reconnect_then_disconnect() {
        // Bind an ephemeral port
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Server task: accept one ws connection then close it
        let server = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = accept_async(stream).await.unwrap();
            drop(ws);
            // Keep alive briefly
            sleep(Duration::from_secs(1)).await;
        });

        // Build a channel-based message handler for incoming messages (unused here)
        let (handler, _rx) = channel_message_handler();

        // Configure client with short reconnect backoff
        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        // Connect the client
        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        // Allow server to drop connection and client to detect
        sleep(Duration::from_millis(100)).await;
        // Now immediately disconnect the client
        client.disconnect().await;
        assert!(client.is_disconnected());
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_reconnect_state_flips_when_reader_stops() {
        // Bind an ephemeral port and accept a single websocket connection which we drop.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                drop(ws);
            }

            sleep(Duration::from_millis(50)).await;
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if client.is_reconnecting() {
                    break;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("client did not enter RECONNECT state");

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_stream_mode_disables_auto_reconnect() {
        // Test that stream-based clients do not retain an internal message handler
        // and that reconnect() transitions to CLOSED state for stream mode
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(_ws) = accept_async(stream).await
            {
                // Keep connection alive briefly
                sleep(Duration::from_millis(100)).await;
            }
        });

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let (_reader, client) = WebSocketClient::stream_builder()
            .config(config)
            .connect()
            .await
            .unwrap();

        // Note: We can't easily test the reconnect behavior from the outside since
        // the inner client is private. The key fix is that WebSocketClientInner
        // now has no internal handler in stream mode, and reconnect() will
        // transition to CLOSED state instead of creating a new reader that gets dropped.
        // This is tested implicitly by the fact that stream users won't get stuck
        // in an infinite reconnect loop.
        assert_eq!(
            client.reconnect_handle().request_reconnect(),
            ReconnectRequestOutcome::Unsupported
        );

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_message_handler_mode_allows_auto_reconnect() {
        // Test that regular clients (with message handler) can auto-reconnect
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // Accept first connection and close it
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                drop(ws);
            }

            sleep(Duration::from_millis(50)).await;
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        // Wait for the connection to be dropped and reconnection to be attempted
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if client.is_reconnecting() || client.is_closed() {
                    break;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("client should attempt reconnection or close");

        // Should either be reconnecting or closed (depending on timing)
        // The important thing is it's not staying active forever
        assert!(
            client.is_reconnecting() || client.is_closed(),
            "Client with message handler should attempt reconnection"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_handler_mode_reconnect_with_new_connection() {
        // Test that handler mode successfully reconnects and messages continue flowing
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // First connection - accept and immediately close
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                drop(ws);
            }

            // Small delay to let client detect disconnection
            sleep(Duration::from_millis(100)).await;

            // Second connection - accept, send a message, then keep alive
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                use futures_util::SinkExt;
                let _ = ws
                    .send(WsMessage::Text("reconnected".to_string().into()))
                    .await;
                sleep(Duration::from_secs(1)).await;
            }
        });

        let (handler, mut rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(200),
            reconnect_backoff_factor: Some(1.5),
            reconnect_jitter_ms: Some(10),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        // Wait for reconnection to happen and message to arrive
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(msg) = rx.try_recv()
                    && matches!(msg, WsMessage::Text(ref text) if AsRef::<str>::as_ref(text) == "reconnected")
                {
                    return true;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        assert!(
            result.is_ok(),
            "Should receive message after reconnection within timeout"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_stream_mode_no_auto_reconnect() {
        // Test that stream mode does not automatically reconnect when connection is lost
        // The caller owns the reader and is responsible for detecting disconnection
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // Accept connection and send one message, then close
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                use futures_util::SinkExt;
                let _ = ws.send(WsMessage::Text("hello".to_string().into())).await;
                sleep(Duration::from_millis(50)).await;
                // Connection closes when ws is dropped
            }
        });

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let (mut reader, client) = WebSocketClient::stream_builder()
            .config(config)
            .connect()
            .await
            .unwrap();

        // Initially active
        assert!(client.is_active(), "Client should start as active");

        // Read the hello message
        let msg = reader.next().await;
        assert!(
            matches!(&msg, Some(Ok(Message::Text(bytes))) if bytes.as_ref() == b"hello"),
            "Should receive initial message"
        );

        // Read until connection closes (reader will return None or error)
        while let Some(msg) = reader.next().await {
            if msg.is_err() || matches!(msg, Ok(Message::Close(_))) {
                break;
            }
        }

        // Controller cannot detect reader EOF (reader is owned by caller),
        // so the client stays ACTIVE until the caller signals.
        sleep(Duration::from_millis(200)).await;
        assert!(
            client.is_active(),
            "Stream mode client stays ACTIVE before notify_closed()"
        );

        // Caller signals EOF via notify_closed()
        client.notify_closed();

        assert!(
            client.is_closed(),
            "Stream mode client should be CLOSED after notify_closed()"
        );
        assert!(
            !client.is_reconnecting(),
            "Stream mode client should never attempt reconnection"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_timeout_uses_configured_connect_timeout() {
        // Test that send operations respect the configured connect_timeout.
        // When a client is stuck in RECONNECT longer than the timeout, sends should fail with Timeout.
        use nautilus_common::testing::wait_until_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // Accept first connection and immediately close it
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                drop(ws);
            }

            // Don't accept second connection - client will be stuck in RECONNECT
            sleep(Duration::from_mins(1)).await;
        });

        let (handler, _rx) = channel_message_handler();

        // Configure with SHORT 2s reconnect timeout
        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000), // 2s timeout
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        // Wait for client to enter RECONNECT state
        wait_until_async(
            || async { client.is_reconnecting() },
            Duration::from_secs(3),
        )
        .await;

        // Attempt send while stuck in RECONNECT - should timeout after 2s (configured timeout)
        let start = std::time::Instant::now();
        let send_result = client.send_text("test".to_string(), None).await;
        let elapsed = start.elapsed();

        assert!(
            send_result.is_err(),
            "Send should fail when client stuck in RECONNECT"
        );
        assert!(
            matches!(send_result, Err(crate::error::SendError::Timeout)),
            "Send should return Timeout error, was: {send_result:?}"
        );
        // Verify timeout respects configured value (2s), but don't check upper bound
        // as CI scheduler jitter can cause legitimate delays beyond the timeout
        assert!(
            elapsed >= Duration::from_millis(1800),
            "Send should timeout after at least 2s (configured timeout), took {elapsed:?}"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_waits_during_reconnection() {
        // Test that send operations wait for reconnection to complete (up to timeout)
        use nautilus_common::testing::wait_until_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // First connection - accept and immediately close
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                drop(ws);
            }

            // Wait a bit before accepting second connection
            sleep(Duration::from_millis(500)).await;

            // Second connection - accept and keep alive
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                // Echo messages
                while let Some(Ok(msg)) = ws.next().await {
                    if ws.send(msg).await.is_err() {
                        break;
                    }
                }
            }
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(5_000), // 5s timeout - enough for reconnect
            reconnect_delay_initial_ms: Some(100),
            reconnect_delay_max_ms: Some(200),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        // Wait for reconnection to trigger
        wait_until_async(
            || async { client.is_reconnecting() },
            Duration::from_secs(2),
        )
        .await;

        // Try to send while reconnecting - should wait and succeed after reconnect
        let send_result = tokio::time::timeout(
            Duration::from_secs(3),
            client.send_text("test_message".to_string(), None),
        )
        .await;

        assert!(
            send_result.is_ok() && send_result.unwrap().is_ok(),
            "Send should succeed after waiting for reconnection"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_rate_limiter_before_active_wait() {
        // Test that rate limiting happens BEFORE active state check.
        // This prevents race conditions where connection state changes during rate limit wait.
        // We verify this by: (1) exhausting rate limit, (2) ensuring client is RECONNECTING,
        // (3) sending again and confirming it waits for rate limit THEN reconnection.
        use std::{num::NonZeroU32, sync::Arc};

        use nautilus_common::testing::wait_until_async;

        use crate::ratelimiter::quota::Quota;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // First connection - accept and close after receiving one message
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                // Receive first message then close
                if let Some(Ok(_)) = ws.next().await {
                    drop(ws);
                }
            }

            // Wait before accepting reconnection
            sleep(Duration::from_millis(500)).await;

            // Second connection - accept and keep alive
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(msg)) = ws.next().await {
                    if ws.send(msg).await.is_err() {
                        break;
                    }
                }
            }
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(5_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        // Very restrictive rate limit: 1 request per second, burst of 1
        let quota = Quota::per_second(NonZeroU32::new(1).unwrap())
            .unwrap()
            .allow_burst(NonZeroU32::new(1).unwrap());

        let client = Arc::new(
            WebSocketClient::builder()
                .config(config)
                .message_handler(handler)
                .keyed_quotas(vec![("test_key".to_string(), quota)])
                .connect()
                .await
                .unwrap(),
        );

        // First send exhausts burst capacity and triggers connection close
        let test_key: [Ustr; 1] = [Ustr::from("test_key")];
        client
            .send_text("msg1".to_string(), Some(test_key.as_slice()))
            .await
            .unwrap();

        // Wait for client to enter RECONNECT state
        wait_until_async(
            || async { client.is_reconnecting() },
            Duration::from_secs(2),
        )
        .await;

        // Second send: will hit rate limit (~1s) THEN wait for reconnection (~0.5s)
        let start = std::time::Instant::now();
        let send_result = client
            .send_text("msg2".to_string(), Some(test_key.as_slice()))
            .await;
        let elapsed = start.elapsed();

        // Should succeed after both rate limit AND reconnection
        assert!(
            send_result.is_ok(),
            "Send should succeed after rate limit + reconnection, was: {send_result:?}"
        );
        // Total wait should be at least rate limit time (~1s)
        // The reconnection completes while rate limiting or after
        // Use 850ms threshold to account for timing jitter in CI
        assert!(
            elapsed >= Duration::from_millis(850),
            "Should wait for rate limit (~1s), waited {elapsed:?}"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_disconnect_during_reconnect_exits_cleanly() {
        // Test CAS race condition: disconnect called during reconnection
        // Should exit cleanly without spawning new tasks
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // Accept first connection and immediately close
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                drop(ws);
            }

            // Don't accept second connection - let reconnect hang
            sleep(Duration::from_mins(1)).await;
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000), // 2s timeout - shorter than disconnect timeout
            reconnect_delay_initial_ms: Some(100),
            reconnect_delay_max_ms: Some(200),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        // Wait for reconnection to start
        tokio::time::timeout(Duration::from_secs(2), async {
            while !client.is_reconnecting() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Client should enter RECONNECT state");

        // Disconnect while reconnecting
        client.disconnect().await;

        // Should be cleanly closed
        assert!(
            client.is_disconnected(),
            "Client should be cleanly disconnected"
        );

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_fails_fast_when_closed_before_rate_limit() {
        // Test that send operations check connection state BEFORE rate limiting,
        // preventing unnecessary delays when the connection is already closed.
        use std::{num::NonZeroU32, sync::Arc};

        use nautilus_common::testing::wait_until_async;

        use crate::ratelimiter::quota::Quota;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // Accept connection and immediately close
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                drop(ws);
            }

            sleep(Duration::from_mins(1)).await;
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(5_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        // Very restrictive rate limit: 1 request per 10 seconds
        // This ensures that if we wait for rate limit, the test will timeout
        let quota = Quota::with_period(Duration::from_secs(10))
            .unwrap()
            .allow_burst(NonZeroU32::new(1).unwrap());

        let client = Arc::new(
            WebSocketClient::builder()
                .config(config)
                .message_handler(handler)
                .keyed_quotas(vec![("test_key".to_string(), quota)])
                .connect()
                .await
                .unwrap(),
        );

        // Wait for disconnection
        wait_until_async(
            || async { client.is_reconnecting() || client.is_closed() },
            Duration::from_secs(2),
        )
        .await;

        // Explicitly disconnect to move away from ACTIVE state
        client.disconnect().await;
        assert!(
            !client.is_active(),
            "Client should not be active after disconnect"
        );

        // Attempt send - should fail IMMEDIATELY without waiting for rate limit
        let start = std::time::Instant::now();
        let test_key: [Ustr; 1] = [Ustr::from("test_key")];
        let result = client
            .send_text("test".to_string(), Some(test_key.as_slice()))
            .await;
        let elapsed = start.elapsed();

        // Should fail with Closed error
        assert!(result.is_err(), "Send should fail when client is closed");
        assert!(
            matches!(result, Err(crate::error::SendError::Closed)),
            "Send should return Closed error, was: {result:?}"
        );

        // Should fail FAST (< 100ms) without waiting for rate limit (10s)
        assert!(
            elapsed < Duration::from_millis(100),
            "Send should fail fast without rate limiting, took {elapsed:?}"
        );

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_builder_rejects_shared_rate_limiter_with_quotas() {
        let (handler, _rx) = channel_message_handler();
        let rate_limiter = Arc::new(RateLimiter::new_with_quota(None, Vec::new()));
        let result = WebSocketClient::builder()
            .config(reconnect_test_config(1))
            .message_handler(handler)
            .default_quota(Quota::with_period(Duration::from_secs(1)).unwrap())
            .rate_limiter(rate_limiter)
            .connect()
            .await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "I/O error: Cannot combine a shared rate limiter with quota configuration"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_builder_rejects_connection_keys_without_limiter() {
        let (handler, _rx) = channel_message_handler();
        let result = WebSocketClient::builder()
            .config(reconnect_test_config(1))
            .message_handler(handler)
            .connection_rate_keys(Arc::from([Ustr::from("connect")]))
            .connect()
            .await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "I/O error: Connection rate keys require a connection rate limiter"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_builder_rejects_connection_limiter_without_keys() {
        let (handler, _rx) = channel_message_handler();
        let rate_limiter = Arc::new(RateLimiter::new_with_quota(None, Vec::new()));
        let result = WebSocketClient::builder()
            .config(reconnect_test_config(1))
            .message_handler(handler)
            .connection_rate_limiter(rate_limiter)
            .connect()
            .await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "I/O error: Connection rate limiter requires at least one connection rate key"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_epoch_builder_rejects_both_ping_handler_types() {
        let (handler, _rx) = channel_epoch_message_handler();
        let ping_handler: PingHandler = Arc::new(|_| {});
        let epoch_ping_handler: EpochPingHandler = Arc::new(|_, _| {});
        let result = WebSocketClient::epoch_builder()
            .config(reconnect_test_config(1))
            .epoch_handler(handler)
            .ping_handler(ping_handler)
            .epoch_ping_handler(epoch_ping_handler)
            .connect()
            .await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "I/O error: Cannot configure both ping_handler and epoch_ping_handler"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_connect_url_rejects_invalid_reconnect_timing_before_connect() {
        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: "ws://127.0.0.1:1".to_string(),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(0),
            reconnect_delay_initial_ms: Some(100),
            reconnect_delay_max_ms: Some(500),
            reconnect_backoff_factor: Some(1.5),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let err = WebSocketClientInner::connect_url(config, Some(handler), None)
            .await
            .expect_err("invalid reconnect timing should be rejected");

        match err {
            TransportError::Io(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
                assert!(
                    error.to_string().contains("connect_timeout_ms"),
                    "error should mention zero reconnect timeout, was: {error}"
                );
            }
            other => panic!("expected InvalidInput IO error, was: {other:?}"),
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_connect_url_rejects_invalid_reconnect_backoff_before_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accepted_clone = Arc::clone(&accepted);

        let server = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            accepted_clone.store(true, Ordering::SeqCst);
            accept_async(stream).await.unwrap();
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(100.1),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let error = WebSocketClientInner::connect_url(config, Some(handler), None)
            .await
            .expect_err("invalid reconnect backoff should be rejected");

        match error {
            TransportError::Io(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
                assert!(
                    error.to_string().contains("factor"),
                    "error should mention the invalid factor, was: {error}"
                );
            }
            other => panic!("expected InvalidInput IO error, was: {other:?}"),
        }

        assert!(
            !accepted.load(Ordering::SeqCst),
            "invalid reconnect backoff must be rejected before connecting"
        );
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_client_without_handler_sets_stream_mode() {
        // Test that if a client is created without a handler via connect_url,
        // it keeps the internal handler empty to prevent zombie connections

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // Accept and immediately close to simulate server disconnect
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                drop(ws); // Drop connection immediately
            }
        });

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(100),
            reconnect_delay_max_ms: Some(500),
            reconnect_backoff_factor: Some(1.5),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        // Create client directly via connect_url with no handler (stream mode)
        let inner = WebSocketClientInner::connect_url(config, None, None)
            .await
            .unwrap();

        // Verify stream mode does not retain an internal handler
        assert!(
            inner.handler.is_none(),
            "Client without handler should not retain an internal handler"
        );

        // Verify that when stream mode is enabled, reconnection is disabled
        // (documented behavior - stream mode clients close instead of reconnecting)

        server.abort();
    }

    #[rstest]
    #[case::tungstenite(TransportBackend::Tungstenite)]
    #[cfg_attr(
        feature = "transport-sockudo",
        case::sockudo(TransportBackend::Sockudo)
    )]
    #[tokio::test(start_paused = true)]
    async fn test_idle_timeout_rejects_late_data(
        #[case] backend: TransportBackend,
        #[values(WsMessage::Text("data".into()), WsMessage::Binary(vec![1, 2, 3].into()))]
        message: WsMessage,
        #[values(5, 7)] gap_ms: u64,
    ) {
        let (client_io, server_io) = tokio::io::duplex(1024);
        let url = "ws://localhost/";

        let connect = async {
            let limits = InboundConfig::default();

            match backend {
                TransportBackend::Tungstenite => {
                    let request = tungstenite_request(url, vec![]).unwrap();
                    WebSocketClientInner::finish_tungstenite_handshake(
                        request, client_io, None, limits,
                    )
                    .await
                }
                #[cfg(feature = "transport-sockudo")]
                TransportBackend::Sockudo => {
                    let target = SockudoTarget::parse(url).unwrap();
                    WebSocketClientInner::finish_sockudo_handshake(
                        client_io,
                        &target,
                        UpgradeHeaders {
                            base: vec![],
                            provider: None,
                        },
                        limits,
                    )
                    .await
                }
                #[cfg(not(feature = "transport-sockudo"))]
                TransportBackend::Sockudo => unreachable!(),
            }
        };

        let (client, server) = tokio::join!(connect, accept_async(server_io));
        let (_writer, reader) = client.unwrap();
        let mut server = server.unwrap();
        let (handler, mut rx) = channel_message_handler();
        let read_task = WebSocketClientInner::spawn_message_handler_task(
            Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8())),
            Arc::new(tokio::sync::Notify::new()),
            ReadSessionFence::new(),
            reader,
            0,
            Some(&IncomingHandler::Message(handler)),
            None,
            None,
            None,
            Some(5),
            None,
            None,
        );

        for _ in 0..3 {
            tokio::time::advance(Duration::from_millis(4)).await;
            server.send(message.clone()).await.unwrap();
            let delivered = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
                .await
                .expect("in-window message should reach the handler");
            assert_eq!(delivered, Some(message.clone()));
        }

        tokio::time::advance(Duration::from_millis(gap_ms)).await;
        server.send(message).await.unwrap();

        let delivered = tokio::time::timeout(Duration::from_millis(1), rx.recv())
            .await
            .expect("reader should stop before the next periodic check");
        assert_eq!(delivered, None);
        read_task.await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_idle_timeout_triggers_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Server accepts WS connection but sends nothing (simulates silent death)
        let server = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ws = accept_async(stream).await.unwrap();
            // Hold connection open but send nothing
            sleep(Duration::from_secs(5)).await;
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: Some(1),
            heartbeat_timeout_secs: None,
            idle_timeout_ms: Some(500),
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        assert!(client.is_active());

        // Wait for idle timeout to fire and client to enter reconnect/closed
        wait_until_async(
            || async { client.is_reconnecting() || client.is_disconnected() },
            Duration::from_secs(3),
        )
        .await;

        assert!(
            !client.is_active(),
            "Client should not be active after idle timeout"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_idle_timeout_resets_on_data() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Server sends a message every 200ms (well within 1s idle timeout)
        let server = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            for _ in 0..10 {
                sleep(Duration::from_millis(200)).await;

                if ws.send(WsMessage::Text("ping".into())).await.is_err() {
                    break;
                }
            }
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: Some(1),
            heartbeat_timeout_secs: None,
            idle_timeout_ms: Some(1_000),
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        assert!(client.is_active());

        // Wait 1.5s - data arrives every 200ms so idle timeout (1s) should NOT fire
        sleep(Duration::from_millis(1_500)).await;

        assert!(
            client.is_active(),
            "Client should remain active when data is flowing"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_idle_timeout_fires_when_only_pings_received() {
        // Regression: pings and pongs are keep-alive frames, not application data,
        // so a peer that only emits control frames must still trip the idle timeout.
        // The peer keeps pinging for well past the observation window so the
        // pre-fix behavior (reset-on-ping) would keep the client active; under the
        // fix the idle timer never resets and fires after ~500ms.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            for _ in 0..60 {
                sleep(Duration::from_millis(100)).await;

                if ws.send(WsMessage::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: Some(1),
            heartbeat_timeout_secs: None,
            idle_timeout_ms: Some(500),
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        assert!(client.is_active());

        // Observation window is shorter than the ping stream (6s). If the idle
        // timer mistakenly reset on every ping the client would still be active
        // here; under the fix it goes inactive at ~500ms.
        wait_until_async(
            || async { client.is_reconnecting() || client.is_disconnected() },
            Duration::from_millis(1_500),
        )
        .await;

        assert!(
            !client.is_active(),
            "Client should not be active after idle timeout when only pings/pongs flow"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_idle_timeout_fires_when_only_pongs_received() {
        // Regression for the heartbeat-reply path. When the client heartbeat is
        // enabled, the peer auto-replies with pongs for every outgoing ping. If
        // those pongs refreshed last_data_time the idle timer would never fire on
        // a zombie connection (the motivating Polymarket scenario).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            // Drain incoming frames so tungstenite's internal pong replies are
            // actually flushed to the client. Hold the connection open well past
            // the observation window.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
            while tokio::time::Instant::now() < deadline {
                if let Ok(Some(Err(_)) | None) =
                    tokio::time::timeout(Duration::from_millis(100), ws.next()).await
                {
                    break;
                }
            }
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: Some(1),
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: Some(1),
            heartbeat_timeout_secs: None,
            idle_timeout_ms: Some(1_500),
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        assert!(client.is_active());

        // Heartbeat cadence is 1s; each ping draws a pong reply. Under the fix
        // the idle timer ignores those pongs and fires at ~1.5s. Under the bug
        // every pong reset the timer and the client would stay active.
        wait_until_async(
            || async { client.is_reconnecting() || client.is_disconnected() },
            Duration::from_millis(2_500),
        )
        .await;

        assert!(
            !client.is_active(),
            "Client should not be active after idle timeout when only pongs flow"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_disconnect_during_backoff_exits_promptly() {
        // Verify that disconnect interrupts backoff sleep (Finding 1).
        // Server accepts then drops, no second listener -> reconnect fails -> enters backoff.
        // We disconnect while backing off and assert the client shuts down quickly.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // Accept first connection, close immediately
            if let Ok((stream, _)) = listener.accept().await {
                let _ = accept_async(stream).await;
            }

            // Don't accept again so reconnect fails and enters backoff
            sleep(Duration::from_mins(1)).await;
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(10_000), // 10s backoff to ensure we're sleeping
            reconnect_delay_max_ms: Some(10_000),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        // Wait for client to enter reconnect
        wait_until_async(
            || async { client.is_reconnecting() },
            Duration::from_secs(3),
        )
        .await;

        // Wait a bit more for the reconnect attempt to fail and enter backoff sleep
        sleep(Duration::from_millis(1_500)).await;

        // Disconnect while backing off
        let start = std::time::Instant::now();
        client.disconnect().await;
        let elapsed = start.elapsed();

        assert!(client.is_disconnected(), "Client should be disconnected");
        // Should exit well before the 10s backoff sleep completes
        assert!(
            elapsed < Duration::from_secs(2),
            "Disconnect should interrupt backoff sleep, took {elapsed:?}"
        );

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_rate_limit_cancelled_on_disconnect() {
        // Verify that a send blocked on rate limiting returns Closed when
        // the client disconnects (Finding 6).
        use std::{num::NonZeroU32, sync::Arc};

        use crate::ratelimiter::quota::Quota;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let mut ws = accept_async(stream).await.unwrap();
                // Keep alive and echo
                while let Some(Ok(msg)) = ws.next().await {
                    if ws.send(msg).await.is_err() {
                        break;
                    }
                }
            }
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(5_000),
            reconnect_delay_initial_ms: Some(100),
            reconnect_delay_max_ms: Some(500),
            reconnect_backoff_factor: Some(1.5),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        // Very restrictive: 1 req per 60 seconds
        let quota = Quota::with_period(Duration::from_mins(1))
            .unwrap()
            .allow_burst(NonZeroU32::new(1).unwrap());

        let client = Arc::new(
            WebSocketClient::builder()
                .config(config)
                .message_handler(handler)
                .keyed_quotas(vec![("rate_key".to_string(), quota)])
                .connect()
                .await
                .unwrap(),
        );

        let test_key: [Ustr; 1] = [Ustr::from("rate_key")];

        // Exhaust the burst quota
        client
            .send_text("exhaust".to_string(), Some(test_key.as_slice()))
            .await
            .unwrap();

        // Spawn a send that will block on rate limiter
        let client_clone = Arc::clone(&client);
        let send_handle = task::spawn(async move {
            client_clone
                .send_text("blocked".to_string(), Some(&[Ustr::from("rate_key")]))
                .await
        });

        // Let the send block on rate limit
        sleep(Duration::from_millis(200)).await;

        // Disconnect while send is blocked
        let start = std::time::Instant::now();
        client.disconnect().await;
        let elapsed_disconnect = start.elapsed();

        // The blocked send should return Closed
        let result = tokio::time::timeout(Duration::from_secs(2), send_handle)
            .await
            .expect("Send task should complete quickly")
            .expect("Send task should not panic");

        assert!(
            matches!(result, Err(crate::error::SendError::Closed)),
            "Blocked send should return Closed, was: {result:?}"
        );

        // Disconnect should be fast, not waiting for the 60s rate limit
        assert!(
            elapsed_disconnect < Duration::from_secs(3),
            "Disconnect should not wait for rate limiter, took {elapsed_disconnect:?}"
        );

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_stream_mode_transitions_to_closed_on_dead_write_task() {
        // Verify that stream mode transitions to CLOSED (not RECONNECT) when
        // the write task dies (Finding 4). We force write failure by sending
        // after the server closes the connection.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                // Close immediately to cause write errors
                drop(ws);
            }
        });

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(1_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let (_reader, client) = WebSocketClient::stream_builder()
            .config(config)
            .connect()
            .await
            .unwrap();

        assert!(client.is_active(), "Client should start active");

        // Wait for server to close, then send to trigger write task failure
        sleep(Duration::from_millis(100)).await;

        // Keep sending until the write task detects the broken connection
        for _ in 0..20 {
            let _ = client.send_text("ping".to_string(), None).await;
            sleep(Duration::from_millis(50)).await;

            if !client.is_active() {
                break;
            }
        }

        // Wait for controller to process the state change
        wait_until_async(|| async { !client.is_active() }, Duration::from_secs(5)).await;

        // Stream mode should go to CLOSED, not RECONNECT
        assert!(
            client.is_closed() || client.is_disconnected(),
            "Stream mode should transition to CLOSED, not RECONNECT. \
             is_reconnecting={}, is_closed={}, is_disconnected={}",
            client.is_reconnecting(),
            client.is_closed(),
            client.is_disconnected(),
        );
        assert!(
            !client.is_reconnecting(),
            "Stream mode should never attempt reconnection"
        );

        server.abort();
    }

    #[derive(Default)]
    struct BlockingFailState {
        send_entered: AtomicBool,
        send_entered_notify: tokio::sync::Notify,
        released: AtomicBool,
        fail: AtomicBool,
        waker: parking_lot::Mutex<Option<std::task::Waker>>,
    }

    impl BlockingFailState {
        fn trigger_failure(&self) {
            self.fail.store(true, Ordering::SeqCst);
            self.release_send();
        }

        fn release_send(&self) {
            self.released.store(true, Ordering::SeqCst);

            if let Some(waker) = self.waker.lock().take() {
                waker.wake();
            }
        }
    }

    /// Transport whose sends block until released and can fail on demand.
    struct BlockingFailTransport {
        state: Arc<BlockingFailState>,
    }

    impl futures_util::Stream for BlockingFailTransport {
        type Item = Result<Message, TransportError>;

        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Pending
        }
    }

    impl futures_util::Sink<Message> for BlockingFailTransport {
        type Error = TransportError;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            // Store the waker before checking the flag so trigger_failure
            // cannot slip between the check and the registration
            *self.state.waker.lock() = Some(cx.waker().clone());
            self.state.send_entered.store(true, Ordering::SeqCst);
            self.state.send_entered_notify.notify_one();

            if !self.state.released.load(Ordering::SeqCst) {
                std::task::Poll::Pending
            } else if self.state.fail.load(Ordering::SeqCst) {
                std::task::Poll::Ready(Err(TransportError::ConnectionReset))
            } else {
                std::task::Poll::Ready(Ok(()))
            }
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    struct BlockingMessageState {
        polled_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: (Mutex<bool>, parking_lot::Condvar),
        message: Mutex<Option<Message>>,
    }

    struct BlockingMessageTransport {
        state: Arc<BlockingMessageState>,
    }

    impl futures_util::Stream for BlockingMessageTransport {
        type Item = Result<Message, TransportError>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if let Some(polled_tx) = self.state.polled_tx.lock().take() {
                polled_tx.send(()).unwrap();
            }

            let (lock, condvar) = &self.state.release;
            let mut released = lock.lock();
            while !*released {
                condvar.wait(&mut released);
            }

            Poll::Ready(self.state.message.lock().take().map(Ok))
        }
    }

    impl futures_util::Sink<Message> for BlockingMessageTransport {
        type Error = TransportError;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    struct RecordingState {
        messages: Arc<Mutex<Vec<Message>>>,
        recorded_notify: tokio::sync::Notify,
    }

    struct RecordingTransport {
        state: Arc<RecordingState>,
    }

    impl futures_util::Stream for RecordingTransport {
        type Item = Result<Message, TransportError>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    impl futures_util::Sink<Message> for RecordingTransport {
        type Error = TransportError;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.state.messages.lock().push(item);
            self.state.recorded_notify.notify_one();
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[cfg(target_os = "linux")]
    struct FailingSendTransport;

    #[cfg(target_os = "linux")]
    impl futures_util::Stream for FailingSendTransport {
        type Item = Result<Message, TransportError>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    #[cfg(target_os = "linux")]
    impl futures_util::Sink<Message> for FailingSendTransport {
        type Error = TransportError;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Err(TransportError::ConnectionReset)
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy, Debug)]
    enum FailedWrite {
        Pong,
        OwnedSend,
        Send,
        Heartbeat,
    }

    #[cfg(target_os = "linux")]
    #[rstest]
    #[case::pong(FailedWrite::Pong, "Failed to send pong")]
    #[case::owned_send(FailedWrite::OwnedSend, "Failed to send message")]
    #[case::send(FailedWrite::Send, "Failed to send message")]
    #[case::heartbeat(FailedWrite::Heartbeat, "Failed to send message")]
    #[tokio::test]
    async fn test_write_failure_requests_reconnect(
        #[case] command: FailedWrite,
        #[case] failure_log: &str,
    ) {
        let transport: BoxedWsTransport = Box::pin(FailingSendTransport);
        let (writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let capture = capture_logs_for(&["nautilus_network::websocket::client"]).await;
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(OnceLock::new()),
            Arc::new(AtomicBool::new(false)),
            None,
        );

        let (response_tx, _response_rx) = oneshot::channel();

        match command {
            FailedWrite::Pong => writer_tx.send_control(WriterCommand::SendPongOnConnection {
                data: b"pong".to_vec(),
                connection_epoch: 0,
            }),
            FailedWrite::OwnedSend => writer_tx.send_control(WriterCommand::SendOnConnection {
                message: Message::text("owned"),
                connection_epoch: 0,
                response_tx,
            }),
            FailedWrite::Send => writer_tx.send(WriterCommand::Send(Message::text("plain"))),
            FailedWrite::Heartbeat => {
                writer_tx.send_control(WriterCommand::Heartbeat(Message::Ping(Vec::new().into())))
            }
        }
        .unwrap();

        let warnings = || {
            capture
                .messages()
                .into_iter()
                .filter(|(level, _)| *level <= Level::Warn)
                .collect::<Vec<_>>()
        };

        wait_until_async(|| async { warnings().len() == 2 }, TEST_TIMEOUT).await;
        let observed = warnings();
        let mode = ConnectionMode::from_atomic(&connection_state);

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        drop(writer_tx);
        write_task.await.unwrap();

        assert_eq!(mode, ConnectionMode::Reconnect);
        assert_eq!(
            observed,
            vec![
                (
                    Level::Warn,
                    format!("{failure_log}: {}", TransportError::ConnectionReset),
                ),
                (Level::Warn, "Writer triggering reconnect".to_string()),
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[rstest]
    #[tokio::test]
    async fn test_drain_reconnect_buffer_discards_after_auth_failure() {
        let state = Arc::new(RecordingState {
            messages: Arc::new(Mutex::new(Vec::new())),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: Arc::clone(&state),
        });

        let (mut writer, _reader) = transport.split();
        let permits = Arc::new(tokio::sync::Semaphore::new(2));
        let mut buffer = VecDeque::new();

        for text in ["first", "second"] {
            let permit = Arc::clone(&permits).try_acquire_owned().unwrap();
            buffer.push_back((Message::text(text), permit));
        }

        let tracker = AuthTracker::new();
        tracker.fail("rejected");
        let auth_tracker = Arc::new(OnceLock::new());
        assert!(auth_tracker.set(tracker).is_ok());
        let connection_state = AtomicU8::new(ConnectionMode::Active.as_u8());
        let capture = capture_logs_for(&["nautilus_network::websocket::client"]).await;

        let send_error = WebSocketClientInner::drain_reconnect_buffer(
            &mut buffer,
            &mut writer,
            &connection_state,
            &auth_tracker,
            &AtomicBool::new(true),
        )
        .await;

        assert!(!send_error);
        assert!(buffer.is_empty());
        assert_eq!(permits.available_permits(), 2);
        assert!(state.messages.lock().is_empty());
        assert_eq!(
            capture.messages(),
            vec![
                (
                    Level::Info,
                    "Sending 2 buffered messages after reconnection".to_string(),
                ),
                (
                    Level::Warn,
                    "Discarding 2 buffered messages after authentication failed".to_string(),
                ),
            ]
        );
    }

    struct SlowCloseTransport {
        delay: Duration,
        pending_close: Option<Pin<Box<tokio::time::Sleep>>>,
        closes: Arc<AtomicUsize>,
    }

    impl futures_util::Stream for SlowCloseTransport {
        type Item = Result<Message, TransportError>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    impl futures_util::Sink<Message> for SlowCloseTransport {
        type Error = TransportError;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            let delay = self.delay;
            let pending_close = self
                .pending_close
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(delay)));
            std::task::ready!(pending_close.as_mut().poll(cx));
            self.pending_close = None;
            self.closes.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(Ok(()))
        }
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_controller_disconnect_waits_for_writer_close() {
        let closes = Arc::new(AtomicUsize::new(0));

        let transport: BoxedWsTransport = Box::pin(SlowCloseTransport {
            // Outlasts the controller's shutdown delay but fits its shutdown timeout
            delay: Duration::from_secs(1),
            pending_close: None,
            closes: Arc::clone(&closes),
        });

        let (writer, _reader) = transport.split();
        let config = WebSocketConfig::builder()
            .url("ws://localhost".to_string())
            .build()
            .unwrap();
        let inner = WebSocketClientInner::new_with_writer(config, writer)
            .await
            .unwrap();
        let connection_mode = Arc::clone(&inner.connection_mode);
        let state_notify = Arc::clone(&inner.state_notify);
        let controller_task =
            WebSocketClient::spawn_controller_task(inner, Arc::new(ControllerLifecycle::new()));

        assert!(ConnectionMode::request_disconnect(&connection_mode));
        state_notify.notify_waiters();
        controller_task.await.unwrap();

        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    fn test_websocket_client(controller_task: dst::task::JoinHandle<()>) -> WebSocketClient {
        let controller_lifecycle = Arc::new(ControllerLifecycle::new());
        let abort_handle = controller_task.abort_handle();
        controller_lifecycle.set_abort(move || abort_handle.abort());
        let (writer_tx, _writer_rx) = crate::writer::channel(DEFAULT_WRITER_CAPACITY);

        WebSocketClient {
            controller_task,
            connection_mode: Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8())),
            connection_epoch: Arc::new(AtomicU64::new(0)),
            state_notify: Arc::new(tokio::sync::Notify::new()),
            connect_timeout: TEST_TIMEOUT,
            rate_limiter: Arc::new(RateLimiter::new_with_quota(None, Vec::new())),
            writer_tx,
            auth_tracker: Arc::new(OnceLock::new()),
            reconnect_buffer_waits_for_auth: Arc::new(AtomicBool::new(false)),
            reconnect_headers: ReconnectHeaders::new(Vec::new()),
            state_sink: None,
            controller_lifecycle,
            controller_notify: Arc::new(tokio::sync::Notify::new()),
            reconnect_published: Arc::new(AtomicBool::new(false)),
            reconnect_supported: true,
        }
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_disconnect_timeout_waits_for_aborted_controller() {
        let client = test_websocket_client(dst::task::spawn(std::future::pending::<()>()));

        client.disconnect().await;

        assert!(client.is_disconnected());
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_disconnect_timeout_returns_while_aborted_controller_is_blocked() {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        // Abort cannot cancel a running blocking task, like a controller stuck in a handler
        let client = test_websocket_client(task::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
        }));

        // A queued blocking task is still cancellable, so start blocking before the abort
        started_rx.await.unwrap();

        let disconnect = client.disconnect();
        tokio::pin!(disconnect);

        // Blocking tasks inhibit auto-advance, so drive the clock past the shutdown timeout
        let mut returned = false;

        for _ in 0..1_000 {
            if futures_util::poll!(&mut disconnect).is_ready() {
                returned = true;
                break;
            }

            tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;
        }

        let disconnected = client.is_disconnected();
        release_tx.send(()).unwrap();

        assert!(
            returned,
            "disconnect did not return while the controller stayed blocked"
        );
        assert!(!disconnected);
    }

    #[rstest]
    #[tokio::test]
    async fn test_controller_cancels_writer_update_when_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _initial = accept_async(stream).await.unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let _replacement = accept_async(stream).await.unwrap();
            std::future::pending::<()>().await;
        });

        let (handler, _rx) = channel_message_handler();
        let mut inner =
            WebSocketClientInner::connect_url(reconnect_test_config(port), Some(handler), None)
                .await
                .unwrap();
        let (writer_tx, mut writer_rx) = crate::writer::channel(1);
        let _original_writer_tx = std::mem::replace(&mut inner.writer_tx, writer_tx);
        let connection_mode = Arc::clone(&inner.connection_mode);
        let state_notify = Arc::clone(&inner.state_notify);
        assert!(ConnectionMode::request_reconnect(&connection_mode));
        inner.controller_notify.notify_one();
        let controller_task =
            WebSocketClient::spawn_controller_task(inner, Arc::new(ControllerLifecycle::new()));

        let (WriterCommand::Update(_writer, mut acknowledgment), _permit) =
            tokio::time::timeout(TEST_TIMEOUT, writer_rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("Expected a reconnect writer update");
        };

        assert!(ConnectionMode::close_websocket_on_loss(
            &connection_mode,
            None
        ));
        state_notify.notify_waiters();
        tokio::time::timeout(TEST_TIMEOUT, acknowledgment.closed())
            .await
            .expect("Controller did not cancel the writer update");
        tokio::time::timeout(TEST_TIMEOUT, controller_task)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }

    #[rstest]
    #[case::disconnect_drops_acknowledgment(ConnectionMode::Disconnect, false)]
    #[case::closed_drops_acknowledgment(ConnectionMode::Closed, false)]
    #[case::disconnect_keeps_acknowledgment(ConnectionMode::Disconnect, true)]
    #[case::closed_keeps_acknowledgment(ConnectionMode::Closed, true)]
    #[tokio::test(start_paused = true)]
    async fn test_writer_update_aborts_on_shutdown(
        #[case] terminal: ConnectionMode,
        #[case] keep_acknowledgment: bool,
    ) {
        let make_writer = || {
            let transport: BoxedWsTransport = Box::pin(RecordingTransport {
                state: Arc::new(RecordingState {
                    messages: Arc::new(Mutex::new(Vec::new())),
                    recorded_notify: tokio::sync::Notify::new(),
                }),
            });

            transport.split().0
        };

        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let (writer_tx, writer_rx) = crate::writer::channel(1);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(AtomicBool::new(true)),
            make_writer(),
            writer_rx,
            Arc::clone(&connection_epoch),
            Arc::new(OnceLock::new()),
            Arc::new(AtomicBool::new(false)),
            None,
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_update(WriterCommand::Update(make_writer(), tx))
            .unwrap();

        // Paused time advances after the writer receives the update and enters its swap delay
        tokio::time::sleep(Duration::from_millis(1)).await;
        connection_state.store(terminal.as_u8(), Ordering::SeqCst);
        let acknowledgment = keep_acknowledgment.then_some(rx);
        let deadline = if keep_acknowledgment {
            Duration::from_secs(1)
        } else {
            // Receiver closure interrupts the 100 ms swap delay
            Duration::from_millis(50)
        };

        tokio::time::timeout(deadline, write_task)
            .await
            .expect("Writer did not cancel the swap")
            .unwrap();

        if let Some(acknowledgment) = acknowledgment {
            assert!(acknowledgment.await.is_err());
        }

        assert_eq!(connection_epoch.load(Ordering::Acquire), 0);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_pong_is_bound_to_connection_epoch() {
        let initial_state = Arc::new(RecordingState {
            messages: Arc::new(Mutex::new(Vec::new())),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let initial_transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: initial_state,
        });

        let (writer, _reader) = initial_transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(false));
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::new(AtomicU64::new(0)),
            auth_tracker,
            reconnect_buffer_waits_for_auth,
            None,
        );

        let recorded = Arc::new(Mutex::new(Vec::new()));

        let replacement_state = Arc::new(RecordingState {
            messages: Arc::clone(&recorded),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let replacement_transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: replacement_state,
        });

        let (replacement_writer, _reader) = replacement_transport.split();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send(WriterCommand::Update(replacement_writer, update_tx))
            .unwrap();
        writer_tx
            .send_control(WriterCommand::SendPongOnConnection {
                data: b"stale-pong".to_vec(),
                connection_epoch: 0,
            })
            .unwrap();

        tokio::time::advance(Duration::from_millis(100)).await;
        assert_eq!(update_rx.await.unwrap(), 1);

        let (sentinel_tx, sentinel_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("sentinel-1"),
                connection_epoch: 1,
                response_tx: sentinel_tx,
            })
            .unwrap();

        sentinel_rx.await.unwrap().unwrap();
        assert_eq!(recorded.lock().as_slice(), &[Message::text("sentinel-1")]);

        writer_tx
            .send_control(WriterCommand::SendPongOnConnection {
                data: b"fresh-pong".to_vec(),
                connection_epoch: 1,
            })
            .unwrap();

        let (sentinel_tx, sentinel_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("sentinel-2"),
                connection_epoch: 1,
                response_tx: sentinel_tx,
            })
            .unwrap();

        sentinel_rx.await.unwrap().unwrap();
        assert_eq!(
            recorded.lock().as_slice(),
            &[
                Message::text("sentinel-1"),
                Message::Pong(b"fresh-pong".to_vec().into()),
                Message::text("sentinel-2"),
            ]
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.await.unwrap();
    }

    #[rstest]
    #[case(Message::text("stale"))]
    #[case(Message::Binary(vec![1, 2, 3].into()))]
    #[case(Message::Ping(vec![1, 2, 3].into()))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_message_handler_drops_old_session_message(#[case] message: Message) {
        let (polled_tx, polled_rx) = std::sync::mpsc::channel();

        let state = Arc::new(BlockingMessageState {
            polled_tx: Mutex::new(Some(polled_tx)),
            release: (Mutex::new(false), Condvar::new()),
            message: Mutex::new(Some(message)),
        });

        let release_guard = CondvarReleaseGuard::new(&state.release);

        let transport: BoxedWsTransport = Box::pin(BlockingMessageTransport {
            state: Arc::clone(&state),
        });

        let (_writer, reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let read_fence = ReadSessionFence::new();
        let message_count = Arc::new(AtomicUsize::new(0));
        let ping_count = Arc::new(AtomicUsize::new(0));
        let message_count_clone = Arc::clone(&message_count);
        let ping_count_clone = Arc::clone(&ping_count);
        let message_handler: MessageHandler =
            Arc::new(move |_| _ = message_count_clone.fetch_add(1, Ordering::SeqCst));
        let message_handler = IncomingHandler::Message(message_handler);
        let ping_handler: PingHandler =
            Arc::new(move |_| _ = ping_count_clone.fetch_add(1, Ordering::SeqCst));
        let ping_handler = IncomingPingHandler::Ping(ping_handler);

        let read_task = WebSocketClientInner::spawn_message_handler_task(
            Arc::clone(&connection_state),
            state_notify,
            read_fence.clone(),
            reader,
            0,
            Some(&message_handler),
            Some(&ping_handler),
            None,
            None,
            None,
            None,
            None,
        );

        recv_rendezvous(polled_rx, "WebSocket reader poll entry").await;
        connection_state.store(ConnectionMode::Reconnect.as_u8(), Ordering::SeqCst);
        read_fence.invalidate();
        read_task.abort();
        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        release_guard.release();
        await_task_termination(read_task, "old WebSocket read task").await;

        assert_eq!(message_count.load(Ordering::SeqCst), 0);
        assert_eq!(ping_count.load(Ordering::SeqCst), 0);
    }

    #[rstest]
    #[tokio::test]
    async fn test_reconnect_buffer_drain_stops_after_reconnect_request() {
        let state = Arc::new(BlockingFailState::default());

        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::clone(&state),
        });

        let (mut writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let task_connection_state = Arc::clone(&connection_state);

        let drain_task = tokio::spawn(async move {
            let auth_tracker = Arc::new(OnceLock::new());
            let reconnect_buffer_waits_for_auth = AtomicBool::new(false);
            let (sender, mut receiver) = crate::writer::channel(2);
            sender.send(Message::text("admitted")).unwrap();
            sender.send(Message::text("held-for-reconnect")).unwrap();
            let mut buffer = VecDeque::from([
                receiver.recv().await.unwrap(),
                receiver.recv().await.unwrap(),
            ]);
            let send_error = WebSocketClientInner::drain_reconnect_buffer(
                &mut buffer,
                &mut writer,
                &task_connection_state,
                &auth_tracker,
                &reconnect_buffer_waits_for_auth,
            )
            .await;
            (buffer, send_error)
        });

        state.send_entered_notify.notified().await;
        connection_state.store(ConnectionMode::Reconnect.as_u8(), Ordering::SeqCst);
        state.release_send();

        let (buffer, send_error) = tokio::time::timeout(TEST_TIMEOUT, drain_task)
            .await
            .expect("buffer drain should stop after reconnect acceptance")
            .unwrap();
        assert!(!send_error);
        assert_eq!(
            buffer
                .into_iter()
                .map(|(message, _)| message)
                .collect::<Vec<_>>(),
            vec![Message::text("held-for-reconnect")]
        );
    }

    #[rstest]
    #[case(0)]
    #[case(usize::MAX)]
    #[tokio::test]
    async fn test_stream_writer_rejects_invalid_capacity(#[case] capacity: usize) {
        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::new(BlockingFailState::default()),
        });

        let (writer, _reader) = transport.split();
        let mut config = WebSocketConfig::builder()
            .url("ws://localhost".to_string())
            .build()
            .unwrap();
        config.writer_capacity = Some(capacity);

        let result = WebSocketClientInner::new_with_writer(config, writer).await;

        assert!(
            matches!(result, Err(TransportError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput && e.to_string().contains("writer_capacity"))
        );
    }

    #[rstest]
    #[case(0)]
    #[case(usize::MAX)]
    #[tokio::test]
    async fn test_handlerless_connect_rejects_invalid_capacity(#[case] capacity: usize) {
        let mut config = WebSocketConfig::builder()
            .url("ws://127.0.0.1:1".to_string())
            .build()
            .unwrap();
        config.writer_capacity = Some(capacity);

        let result = WebSocketClientInner::connect_url(config, None, None).await;

        assert!(
            matches!(result, Err(TransportError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput && e.to_string().contains("writer_capacity"))
        );
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_stalled_websocket_send_reconnects_and_replays() {
        let state = Arc::new(BlockingFailState::default());

        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::clone(&state),
        });

        let (writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(false));
        let (writer_tx, writer_rx) = crate::writer::channel(2);
        let states = Arc::new(Mutex::new(Vec::new()));
        let states_callback = Arc::clone(&states);
        let sink = SocketStateSink::new(move |state| {
            states_callback.lock().push(state);
        });

        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&auth_tracker),
            reconnect_buffer_waits_for_auth,
            Some(sink),
        );

        writer_tx
            .send(WriterCommand::Send(Message::text("complete-message")))
            .unwrap();
        state.send_entered_notify.notified().await;
        writer_tx
            .send(WriterCommand::Send(Message::text("second-message")))
            .unwrap();
        assert_eq!(
            ConnectionMode::from_atomic(&connection_state),
            ConnectionMode::Active
        );

        for _ in 0..100 {
            assert!(matches!(
                writer_tx.send(WriterCommand::Send(Message::text("overflow"))),
                Err(SendError::BufferFull)
            ));
        }

        tokio::time::advance(Duration::from_secs(WRITE_TIMEOUT_SECS)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            ConnectionMode::from_atomic(&connection_state),
            ConnectionMode::Reconnect
        );
        assert!(matches!(
            writer_tx.send(WriterCommand::Send(Message::text("overflow"))),
            Err(SendError::BufferFull)
        ));

        let recorded = Arc::new(Mutex::new(Vec::new()));

        let recording_state = Arc::new(RecordingState {
            messages: Arc::clone(&recorded),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: Arc::clone(&recording_state),
        });

        let (new_writer, _reader) = transport.split();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_update(WriterCommand::Update(new_writer, update_tx))
            .unwrap();

        tokio::time::advance(Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECS)).await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), update_rx)
                .await
                .expect("writer update should not remain queued behind a stalled send")
                .unwrap(),
            1,
            "the replacement sink should install as connection epoch 1"
        );
        assert_eq!(
            ConnectionMode::from_atomic(&connection_state),
            ConnectionMode::Reconnect
        );

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;
        recording_state.recorded_notify.notified().await;
        assert_eq!(
            recorded.lock().as_slice(),
            &[
                Message::text("complete-message"),
                Message::text("second-message")
            ]
        );

        writer_tx
            .send(WriterCommand::Send(Message::text("second-message")))
            .unwrap();

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.await.unwrap();

        assert_eq!(*states.lock(), vec![SocketState::Disconnected]);
    }

    #[rstest]
    #[case(Message::Ping(vec![1, 2, 3].into()))]
    #[case(Message::Pong(vec![4, 5, 6].into()))]
    #[case(Message::Close(None))]
    #[tokio::test(start_paused = true)]
    async fn test_stalled_control_frame_is_not_replayed(#[case] control: Message) {
        // A control frame belongs to the connection it was issued on, so a failed write must
        // drop it instead of replaying it onto the replacement connection.
        let state = Arc::new(BlockingFailState::default());

        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::clone(&state),
        });

        let (writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(OnceLock::new()),
            Arc::new(AtomicBool::new(false)),
            None,
        );

        writer_tx.send(WriterCommand::Send(control)).unwrap();
        state.send_entered_notify.notified().await;

        let recorded = Arc::new(Mutex::new(Vec::new()));

        let recording_state = Arc::new(RecordingState {
            messages: Arc::clone(&recorded),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: recording_state,
        });

        let (new_writer, _reader) = transport.split();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send(WriterCommand::Update(new_writer, update_tx))
            .unwrap();

        tokio::time::advance(Duration::from_secs(WRITE_TIMEOUT_SECS)).await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), update_rx)
                .await
                .expect("writer update should not remain queued behind a stalled send")
                .unwrap(),
            1,
            "the replacement sink should install as connection epoch 1"
        );
        assert_eq!(
            ConnectionMode::from_atomic(&connection_state),
            ConnectionMode::Reconnect,
            "a failed control-frame write should still trigger a reconnect"
        );

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();

        // Each pass returns the writer to the loop top, where a buffered frame would drain
        for _ in 0..5 {
            tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;
        }

        let replayed = recorded.lock().clone();
        assert!(
            replayed.is_empty(),
            "a failed control frame must not reach the replacement connection, was {replayed:?}"
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.await.unwrap();
    }

    #[rstest]
    #[case(Message::Ping(vec![1, 2, 3].into()))]
    #[case(Message::Pong(vec![4, 5, 6].into()))]
    #[case(Message::Close(None))]
    #[tokio::test(start_paused = true)]
    async fn test_control_frame_enqueued_during_reconnect_is_not_replayed(
        #[case] control: Message,
    ) {
        // `send_pong` and the heartbeat task check for an active connection before enqueueing,
        // so a mode flip can land their frame on the writer's reconnect-mode branch instead.
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let recording_state = Arc::new(RecordingState {
            messages: Arc::clone(&recorded),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: recording_state,
        });

        let (writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(OnceLock::new()),
            Arc::new(AtomicBool::new(false)),
            None,
        );

        writer_tx.send(WriterCommand::Send(control)).unwrap();
        tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();

        // Each pass returns the writer to the loop top, where a buffered frame would drain
        for _ in 0..5 {
            tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;
        }

        let replayed = recorded.lock().clone();
        assert!(
            replayed.is_empty(),
            "a control frame enqueued during reconnect must not reach the replacement connection, was {replayed:?}"
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.await.unwrap();
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_stalled_text_heartbeat_is_not_replayed() {
        let state = Arc::new(BlockingFailState::default());

        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::clone(&state),
        });

        let (writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(OnceLock::new()),
            Arc::new(AtomicBool::new(false)),
            None,
        );

        writer_tx
            .send(WriterCommand::Heartbeat(Message::text(
                "{\"op\":\"heartbeat\"}",
            )))
            .unwrap();
        state.send_entered_notify.notified().await;

        let recorded = Arc::new(Mutex::new(Vec::new()));

        let recording_state = Arc::new(RecordingState {
            messages: Arc::clone(&recorded),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: recording_state,
        });

        let (new_writer, _reader) = transport.split();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send(WriterCommand::Update(new_writer, update_tx))
            .unwrap();

        tokio::time::advance(Duration::from_secs(WRITE_TIMEOUT_SECS)).await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), update_rx)
                .await
                .expect("writer update should not remain queued behind a stalled send")
                .unwrap(),
            1,
            "the replacement sink should install as connection epoch 1"
        );
        assert_eq!(
            ConnectionMode::from_atomic(&connection_state),
            ConnectionMode::Reconnect,
            "a failed heartbeat write should still trigger a reconnect"
        );

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();

        for _ in 0..5 {
            tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;
        }

        let replayed = recorded.lock().clone();
        assert!(
            replayed.is_empty(),
            "a failed text heartbeat must not reach the replacement connection, was {replayed:?}"
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.await.unwrap();
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_text_heartbeat_enqueued_during_reconnect_is_not_replayed() {
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let recording_state = Arc::new(RecordingState {
            messages: Arc::clone(&recorded),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: recording_state,
        });

        let (writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(OnceLock::new()),
            Arc::new(AtomicBool::new(false)),
            None,
        );

        writer_tx
            .send(WriterCommand::Heartbeat(Message::text(
                "{\"op\":\"heartbeat\"}",
            )))
            .unwrap();
        tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();

        for _ in 0..5 {
            tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;
        }

        let replayed = recorded.lock().clone();
        assert!(
            replayed.is_empty(),
            "a text heartbeat enqueued during reconnect must not reach the replacement connection, was {replayed:?}"
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.await.unwrap();
    }

    #[rstest]
    #[case::text(
        Some("{\"op\":\"heartbeat\"}"),
        Message::text("{\"op\":\"heartbeat\"}")
    )]
    #[case::ping(None, Message::Ping(vec![].into()))]
    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_task_enqueues_writer_heartbeat_command(
        #[case] payload: Option<&str>,
        #[case] expected: Message,
    ) {
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let (writer_tx, mut writer_rx) =
            crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let task = WebSocketClientInner::spawn_heartbeat_task(
            Arc::clone(&connection_state),
            1,
            payload.map(ToString::to_string),
            writer_tx,
        );

        tokio::time::advance(Duration::from_secs(1)).await;
        let cmd = writer_rx
            .recv()
            .await
            .expect("heartbeat task should enqueue");

        match cmd.0 {
            WriterCommand::Heartbeat(msg) => assert_eq!(msg, expected),
            other => panic!("expected Heartbeat, was {other:?}"),
        }

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(1)).await;
        task.await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[rstest]
    #[tokio::test]
    async fn test_heartbeat_task_warns_when_writer_channel_closed() {
        let capture = capture_logs_for(&["nautilus_network::websocket::client"]).await;
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let (writer_tx, mut writer_rx) =
            crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let task = WebSocketClientInner::spawn_heartbeat_task(
            Arc::clone(&connection_state),
            1,
            None,
            writer_tx,
        );

        let _ = tokio::time::timeout(Duration::from_secs(2), writer_rx.recv())
            .await
            .expect("timed out waiting for the first heartbeat")
            .expect("heartbeat channel closed before the first heartbeat");
        drop(writer_rx);
        tokio::time::sleep(Duration::from_millis(1_200)).await;

        let messages = capture.messages();
        assert!(
            messages.iter().any(|(level, message)| {
                *level == Level::Warn && message.contains("Failed to send heartbeat to writer task")
            }),
            "expected WARN when the writer channel is closed, was {messages:?}"
        );
        assert!(
            !messages.iter().any(|(level, _)| *level == Level::Error),
            "a closed writer channel must not log ERROR, was {messages:?}"
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("heartbeat task should stop after close")
            .unwrap();
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_stalled_ownership_bound_send_times_out_without_replay() {
        let state = Arc::new(BlockingFailState::default());

        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::clone(&state),
        });

        let (writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(false));
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&auth_tracker),
            reconnect_buffer_waits_for_auth,
            None,
        );

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("ownership-bound"),
                connection_epoch: 0,
                response_tx,
            })
            .unwrap();

        state.send_entered_notify.notified().await;

        tokio::time::advance(Duration::from_secs(WRITE_TIMEOUT_SECS)).await;
        let outcome = tokio::time::timeout(Duration::from_secs(1), response_rx)
            .await
            .expect("a stalled ownership-bound send must not wedge the writer task")
            .unwrap();
        assert!(
            matches!(outcome, Err(SendError::WriteTimeout)),
            "expected the write deadline to be reported, was {outcome:?}"
        );
        assert_eq!(
            ConnectionMode::from_atomic(&connection_state),
            ConnectionMode::Reconnect
        );

        // The timed-out message is ownership-bound, so unlike an ordinary send it must
        // NOT be buffered for replay onto the replacement sink.
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let recording_state = Arc::new(RecordingState {
            messages: Arc::clone(&recorded),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: Arc::clone(&recording_state),
        });

        let (new_writer, _reader) = transport.split();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send(WriterCommand::Update(new_writer, update_tx))
            .unwrap();

        tokio::time::advance(Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECS)).await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), update_rx)
                .await
                .expect("writer update should not remain queued behind a stalled send")
                .unwrap(),
            1
        );

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;

        // Barrier: two sentinels bound to the NEW epoch, the second sent only after the first
        // is acknowledged. The writer can accept the first from a `recv()` that was already
        // pending when the mode flipped, so only the second is necessarily processed after the
        // intervening loop-top drain - which is where a mistakenly buffered message would be
        // replayed. One sentinel alone would leave the ordering to chance.
        for name in ["sentinel-1", "sentinel-2"] {
            let (sentinel_tx, sentinel_rx) = tokio::sync::oneshot::channel();
            writer_tx
                .send_control(WriterCommand::SendOnConnection {
                    message: Message::text(name),
                    connection_epoch: 1,
                    response_tx: sentinel_tx,
                })
                .unwrap();

            recording_state.recorded_notify.notified().await;
            sentinel_rx
                .await
                .unwrap()
                .expect("the sentinel should send on the replacement connection");
        }

        assert_eq!(
            recorded.lock().as_slice(),
            &[Message::text("sentinel-1"), Message::text("sentinel-2")],
            "an ownership-bound message must never be replayed after its deadline expires"
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.await.unwrap();
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_stalled_websocket_replay_reconnects_and_retries_buffer() {
        let initial_messages = Arc::new(Mutex::new(Vec::new()));

        let initial_recording_state = Arc::new(RecordingState {
            messages: initial_messages,
            recorded_notify: tokio::sync::Notify::new(),
        });

        let transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: initial_recording_state,
        });

        let (writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(false));
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&auth_tracker),
            reconnect_buffer_waits_for_auth,
            None,
        );

        writer_tx
            .send(WriterCommand::Send(Message::text("buffered-message")))
            .unwrap();

        let blocking_state = Arc::new(BlockingFailState::default());

        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::clone(&blocking_state),
        });

        let (blocking_writer, _reader) = transport.split();
        let (blocking_tx, blocking_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send(WriterCommand::Update(blocking_writer, blocking_tx))
            .unwrap();
        assert_eq!(blocking_rx.await.unwrap(), 1);

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;
        blocking_state.send_entered_notify.notified().await;

        let recorded = Arc::new(Mutex::new(Vec::new()));

        let recording_state = Arc::new(RecordingState {
            messages: Arc::clone(&recorded),
            recorded_notify: tokio::sync::Notify::new(),
        });

        let transport: BoxedWsTransport = Box::pin(RecordingTransport {
            state: Arc::clone(&recording_state),
        });

        let (new_writer, _reader) = transport.split();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send(WriterCommand::Update(new_writer, update_tx))
            .unwrap();

        tokio::time::advance(Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECS)).await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), update_rx)
                .await
                .expect("writer update should not remain queued behind stalled replay")
                .unwrap(),
            2,
            "the second replacement sink should install as connection epoch 2"
        );
        assert_eq!(
            ConnectionMode::from_atomic(&connection_state),
            ConnectionMode::Reconnect
        );

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        tokio::time::advance(Duration::from_millis(CONNECTION_STATE_CHECK_INTERVAL_MS)).await;
        recording_state.recorded_notify.notified().await;
        assert_eq!(
            recorded.lock().as_slice(),
            &[Message::text("buffered-message")]
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_new_with_writer_rejects_zero_heartbeat() {
        // Stream mode shares connect_url's validation: a zero heartbeat would
        // spawn a busy-loop ping flood
        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::new(BlockingFailState::default()),
        });

        let (writer, _reader) = transport.split();

        let config = WebSocketConfig {
            url: "ws://127.0.0.1:1".to_string(),
            headers: vec![],
            heartbeat_interval_secs: Some(0),
            heartbeat_payload: None,
            connect_timeout_ms: None,
            reconnect_delay_initial_ms: None,
            reconnect_delay_max_ms: None,
            reconnect_backoff_factor: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let err = WebSocketClientInner::new_with_writer(config, writer)
            .await
            .expect_err("zero heartbeat should be rejected in stream mode");
        assert!(
            err.to_string()
                .contains("Heartbeat interval cannot be zero"),
            "error should mention zero heartbeat, was: {err}"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_connect_times_out_on_silent_server() {
        // A server that accepts TCP but never completes the WebSocket upgrade
        // must not hang connect() indefinitely
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // Accept and hold the socket open without responding
            if let Ok((_stream, _)) = listener.accept().await {
                sleep(Duration::from_secs(30)).await;
            }
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(500),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            WebSocketClient::builder()
                .config(config)
                .message_handler(handler)
                .connect(),
        )
        .await
        .expect("connect should not hang on a silent server");

        assert!(result.is_err(), "connect should fail with a timeout error");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("timed out"),
            "error should mention the timeout, was: {err_msg}"
        );

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_reconnect_succeeds_with_timeout_shorter_than_swap_ceremony() {
        // Regression: the reconnect timeout used to cover the writer swap and
        // graceful-shutdown delays (~200ms minimum), so a short timeout caused
        // every otherwise-successful reconnect to be discarded mid-swap and the
        // already-swapped writer to be orphaned. The timeout now bounds only
        // connection establishment.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel();

        let server = task::spawn(async move {
            // Keep the first socket until connect() returns; an immediate drop
            // can fail the initial handshake
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                let _ = release_first_rx.await;
                drop(ws);
            }

            // A timed-out reconnect can consume an accept without completing the
            // handshake, so keep accepting and announce on every replacement
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };

                if let Ok(mut ws) = accept_async(stream).await {
                    loop {
                        if ws
                            .send(WsMessage::Text("reconnected-msg".to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        });

        let (handler, mut rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(150), // Shorter than the ~200ms swap ceremony
            reconnect_delay_initial_ms: Some(25),
            reconnect_delay_max_ms: Some(50),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .expect("Initial WebSocket connection should succeed before triggering reconnect");
        wait_until_async(|| async { client.is_active() }, Duration::from_secs(2)).await;
        release_first_tx
            .send(())
            .expect("server should still be holding the first connection");

        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(WsMessage::Text(text)) if text.as_str() == "reconnected-msg" => {
                        return true;
                    }
                    Some(_) => {}
                    None => return false,
                }
            }
        })
        .await
        .expect("Timed out waiting for a message from the replacement WebSocket connection");

        assert!(
            received,
            "Replacement WebSocket message channel closed before delivering the reconnect message"
        );
        assert!(
            client.is_active(),
            "WebSocket client should be active after delivering the reconnect message"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_idle_timeout_fires_under_ping_flood() {
        // Regression: the idle check used to run only when nothing arrived for a
        // full check interval (10ms), so pings flooding faster than that starved
        // it and a ping-only zombie connection never tripped the timeout
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            for _ in 0..600 {
                sleep(Duration::from_millis(5)).await;

                if ws.send(WsMessage::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        });

        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: Some(1),
            heartbeat_timeout_secs: None,
            idle_timeout_ms: Some(500),
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .unwrap();

        assert!(client.is_active());

        wait_until_async(
            || async { client.is_reconnecting() || client.is_disconnected() },
            Duration::from_millis(1_500),
        )
        .await;

        assert!(
            !client.is_active(),
            "Client should not be active after idle timeout under a ping flood"
        );

        client.disconnect().await;
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_failure_does_not_overwrite_disconnect() {
        let state = Arc::new(BlockingFailState::default());

        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::clone(&state),
        });

        let (writer, _reader) = transport.split();

        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(false));
        let connection_epoch = Arc::new(AtomicU64::new(0));

        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            connection_epoch,
            Arc::clone(&auth_tracker),
            Arc::clone(&reconnect_buffer_waits_for_auth),
            None,
        );

        writer_tx
            .send(WriterCommand::Send(Message::text("doomed")))
            .unwrap();

        // Wait until the writer task is blocked inside the transport send
        wait_until_async(
            || {
                let state = Arc::clone(&state);
                async move { state.send_entered.load(Ordering::SeqCst) }
            },
            Duration::from_secs(2),
        )
        .await;

        // Disconnect lands while the send is in flight, then the send fails;
        // the writer error path must not overwrite DISCONNECT with RECONNECT
        connection_state.store(ConnectionMode::Disconnect.as_u8(), Ordering::SeqCst);
        state.trigger_failure();

        tokio::time::timeout(Duration::from_secs(2), write_task)
            .await
            .expect("write task should exit after disconnect")
            .unwrap();

        assert_eq!(
            ConnectionMode::from_atomic(&connection_state),
            ConnectionMode::Disconnect,
            "Send failure must not resurrect a disconnecting client into RECONNECT"
        );
    }

    #[tokio::test]
    async fn send_on_connection_write_failure_reports_broken_pipe_and_reconnects() {
        let state = Arc::new(BlockingFailState::default());

        let transport: BoxedWsTransport = Box::pin(BlockingFailTransport {
            state: Arc::clone(&state),
        });

        let (writer, _reader) = transport.split();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::clone(&connection_epoch),
            Arc::new(OnceLock::new()),
            Arc::new(AtomicBool::new(false)),
            None,
        );

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("doomed"),
                connection_epoch: 0,
                response_tx,
            })
            .unwrap();

        wait_until_async(
            || {
                let state = Arc::clone(&state);
                async move { state.send_entered.load(Ordering::SeqCst) }
            },
            Duration::from_secs(2),
        )
        .await;

        state.trigger_failure();

        match response_rx.await.unwrap().unwrap_err() {
            SendError::BrokenPipe(message) => assert_eq!(message, "connection reset"),
            other => panic!("expected broken-pipe send error, was {other:?}"),
        }

        wait_until_async(
            || async {
                ConnectionMode::from_atomic(&connection_state) == ConnectionMode::Reconnect
            },
            Duration::from_secs(2),
        )
        .await;

        assert_eq!(
            ConnectionMode::from_atomic(&connection_state),
            ConnectionMode::Reconnect,
        );
        assert_eq!(connection_epoch.load(Ordering::Acquire), 0);

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_send_bytes_on_connection_rejects_stale_epoch_without_replay() {
        let server = RecordingServer::setup().await;
        let (handler, _handler_rx) = channel_message_handler();
        let client = WebSocketClient::builder()
            .config(reconnect_test_config(server.port))
            .message_handler(handler)
            .connect()
            .await
            .unwrap();
        let stale_epoch = client.connection_epoch();

        client
            .send_bytes_on_connection(vec![0x00, 0x7f, 0x80, 0xff], None, stale_epoch)
            .await
            .unwrap();
        assert!(client.request_reconnect());
        wait_until_async(
            || async { client.is_active() && client.connection_epoch() == stale_epoch + 1 },
            TEST_TIMEOUT,
        )
        .await;

        let stale_result = client
            .send_bytes_on_connection(vec![0xde, 0xad], None, stale_epoch)
            .await;
        assert!(matches!(stale_result, Err(SendError::ConnectionChanged)));

        client
            .send_bytes_on_connection(
                vec![0xfe, 0xed, 0xfa, 0xce],
                None,
                client.connection_epoch(),
            )
            .await
            .unwrap();
        wait_until_async(
            || {
                let binary_frames = Arc::clone(&server.binary_frames);
                async move { binary_frames.lock().await.len() == 2 }
            },
            TEST_TIMEOUT,
        )
        .await;

        assert_eq!(
            server.binary_frames().await,
            vec![vec![0x00, 0x7f, 0x80, 0xff], vec![0xfe, 0xed, 0xfa, 0xce]],
        );
        assert!(server.messages().await.is_empty());

        client.disconnect().await;
    }

    #[tokio::test]
    async fn send_on_connection_rejects_stale_epoch_without_replay() {
        let server = RecordingServer::setup().await;
        let url = format!("ws://127.0.0.1:{}", server.port);
        let (writer, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Active.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::clone(&connection_epoch),
            auth_tracker,
            Arc::new(AtomicBool::new(false)),
            None,
        );

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("epoch-0"),
                connection_epoch: 0,
                response_tx,
            })
            .unwrap();

        response_rx.await.unwrap().unwrap();

        connection_state.store(ConnectionMode::Reconnect.as_u8(), Ordering::SeqCst);
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("during-reconnect"),
                connection_epoch: 0,
                response_tx,
            })
            .unwrap();

        assert!(matches!(
            response_rx.await.unwrap(),
            Err(SendError::ConnectionChanged),
        ));

        let (replacement, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send(WriterCommand::Update(replacement, update_tx))
            .unwrap();
        assert_eq!(update_rx.await.unwrap(), 1);
        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("stale"),
                connection_epoch: 0,
                response_tx,
            })
            .unwrap();

        assert!(matches!(
            response_rx.await.unwrap(),
            Err(SendError::ConnectionChanged),
        ));

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("epoch-1"),
                connection_epoch: 1,
                response_tx,
            })
            .unwrap();

        response_rx.await.unwrap().unwrap();

        connection_state.store(ConnectionMode::Reconnect.as_u8(), Ordering::SeqCst);
        let (second_replacement, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let (update_tx, update_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send(WriterCommand::Update(second_replacement, update_tx))
            .unwrap();
        assert_eq!(update_rx.await.unwrap(), 2);
        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("stale-after-second-reconnect"),
                connection_epoch: 1,
                response_tx,
            })
            .unwrap();

        assert!(matches!(
            response_rx.await.unwrap(),
            Err(SendError::ConnectionChanged),
        ));

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("epoch-2"),
                connection_epoch: 2,
                response_tx,
            })
            .unwrap();

        response_rx.await.unwrap().unwrap();

        wait_until_async(
            || {
                let messages = Arc::clone(&server.messages);
                async move { messages.lock().await.len() == 3 }
            },
            Duration::from_secs(2),
        )
        .await;

        assert_eq!(connection_epoch.load(Ordering::Acquire), 2);
        assert_eq!(
            server.messages().await,
            vec![
                "epoch-0".to_string(),
                "epoch-1".to_string(),
                "epoch-2".to_string(),
            ],
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.abort();
    }

    #[rstest]
    fn test_reconnect_buffer_action_requires_active_mode() {
        let connection_state = AtomicU8::new(ConnectionMode::Active.as_u8());
        let reconnect_buffer_waits_for_auth = AtomicBool::new(true);
        let auth_tracker = Arc::new(OnceLock::new());
        let tracker = AuthTracker::new();
        tracker.succeed();
        auth_tracker.set(tracker).unwrap();

        assert_eq!(
            WebSocketClientInner::reconnect_buffer_action(
                &reconnect_buffer_waits_for_auth,
                &auth_tracker,
                &connection_state,
            ),
            ReconnectBufferAction::Drain,
        );

        connection_state.store(ConnectionMode::Reconnect.as_u8(), Ordering::SeqCst);
        assert_eq!(
            WebSocketClientInner::reconnect_buffer_action(
                &reconnect_buffer_waits_for_auth,
                &auth_tracker,
                &connection_state,
            ),
            ReconnectBufferAction::Wait,
        );
    }

    #[tokio::test]
    async fn test_write_task_waits_for_auth_before_replaying_buffer() {
        use nautilus_common::testing::wait_until_async;

        let server = RecordingServer::setup().await;
        let url = format!("ws://127.0.0.1:{}", server.port);
        let (writer, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(true));
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let tracker = AuthTracker::new();
        auth_tracker.set(tracker.clone()).unwrap();

        let (writer_tx, writer_rx) = crate::writer::channel(1);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::clone(&connection_epoch),
            Arc::clone(&auth_tracker),
            Arc::clone(&reconnect_buffer_waits_for_auth),
            None,
        );

        writer_tx
            .send(WriterCommand::Send(Message::Text("stale".into())))
            .unwrap();

        let (new_writer, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_update(WriterCommand::Update(new_writer, tx))
            .unwrap();
        assert_eq!(rx.await.unwrap(), 1);

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            server.messages().await.is_empty(),
            "buffered messages should wait for re-authentication"
        );

        assert!(matches!(
            writer_tx.send(WriterCommand::Send(Message::text("overflow"))),
            Err(SendError::BufferFull)
        ));
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("authenticate"),
                connection_epoch: 1,
                response_tx,
            })
            .unwrap();

        response_rx.await.unwrap().unwrap();
        tracker.succeed();

        wait_until_async(
            || {
                let messages = Arc::clone(&server.messages);
                async move { messages.lock().await.len() == 2 }
            },
            Duration::from_secs(3),
        )
        .await;

        assert_eq!(
            server.messages().await,
            vec!["authenticate".to_string(), "stale".to_string()]
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_write_task_buffers_send_behind_pending_replay() {
        use nautilus_common::testing::wait_until_async;

        let server = RecordingServer::setup().await;
        let url = format!("ws://127.0.0.1:{}", server.port);
        let (writer, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(true));
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let tracker = AuthTracker::new();
        auth_tracker.set(tracker.clone()).unwrap();

        // Two slots: the buffered message holds one while replay waits for auth, so a second
        // ordinary send is still admissible and reaches the writer loop.
        let (writer_tx, writer_rx) = crate::writer::channel(2);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::clone(&connection_epoch),
            Arc::clone(&auth_tracker),
            Arc::clone(&reconnect_buffer_waits_for_auth),
            None,
        );

        writer_tx
            .send(WriterCommand::Send(Message::Text("stale".into())))
            .unwrap();

        let (new_writer, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_update(WriterCommand::Update(new_writer, tx))
            .unwrap();
        assert_eq!(rx.await.unwrap(), 1);

        // Active with a non-empty replay buffer: the drain is gated on authentication.
        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            server.messages().await.is_empty(),
            "buffered message should wait for re-authentication"
        );

        // A later ordinary send must not overtake the still-buffered message, nor bypass
        // the authentication gate by writing to the replacement connection.
        writer_tx
            .send(WriterCommand::Send(Message::Text("fresh".into())))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            server.messages().await.is_empty(),
            "a send arriving before the gate opens must not reach the connection, was {:?}",
            server.messages().await
        );

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("authenticate"),
                connection_epoch: 1,
                response_tx,
            })
            .unwrap();

        response_rx.await.unwrap().unwrap();
        tracker.succeed();

        wait_until_async(
            || {
                let messages = Arc::clone(&server.messages);
                async move { messages.lock().await.len() == 3 }
            },
            Duration::from_secs(3),
        )
        .await;

        assert_eq!(
            server.messages().await,
            vec![
                "authenticate".to_string(),
                "stale".to_string(),
                "fresh".to_string(),
            ],
            "replay must preserve FIFO order behind the authentication handshake"
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_write_task_control_send_reaches_connection_behind_pending_replay() {
        use nautilus_common::testing::wait_until_async;

        let server = RecordingServer::setup().await;
        let url = format!("ws://127.0.0.1:{}", server.port);
        let (writer, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(true));
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let tracker = AuthTracker::new();
        auth_tracker.set(tracker.clone()).unwrap();

        let (writer_tx, writer_rx) = crate::writer::channel(2);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::clone(&connection_epoch),
            Arc::clone(&auth_tracker),
            Arc::clone(&reconnect_buffer_waits_for_auth),
            None,
        );

        writer_tx
            .send(WriterCommand::Send(Message::Text("stale".into())))
            .unwrap();

        let (new_writer, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_update(WriterCommand::Update(new_writer, tx))
            .unwrap();
        assert_eq!(rx.await.unwrap(), 1);

        // Active with a non-empty replay buffer: the drain is gated on authentication.
        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            server.messages().await.is_empty(),
            "buffered message should wait for re-authentication"
        );

        // A control frame enqueued through the ordinary send path in the same window must not be
        // buffered with the replay: it has to reach the replacement connection while the gate is
        // still closed.
        writer_tx
            .send_control(WriterCommand::Send(Message::Pong(
                b"keepalive".to_vec().into(),
            )))
            .unwrap();

        wait_until_async(
            || {
                let control_frames = Arc::clone(&server.control_frames);
                async move { !control_frames.lock().await.is_empty() }
            },
            Duration::from_secs(3),
        )
        .await;

        assert_eq!(
            server.control_frames().await,
            vec!["pong:keepalive".to_string()],
            "a control frame sent during the wait must reach the new connection without replay"
        );
        assert!(
            server.messages().await.is_empty(),
            "ordinary sends must still wait for re-authentication, was {:?}",
            server.messages().await
        );

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send_control(WriterCommand::SendOnConnection {
                message: Message::text("authenticate"),
                connection_epoch: 1,
                response_tx,
            })
            .unwrap();

        response_rx.await.unwrap().unwrap();
        tracker.succeed();

        wait_until_async(
            || {
                let messages = Arc::clone(&server.messages);
                async move { messages.lock().await.len() == 2 }
            },
            Duration::from_secs(3),
        )
        .await;

        assert_eq!(
            server.messages().await,
            vec!["authenticate".to_string(), "stale".to_string()],
            "the control frame must not disturb ordinary replay ordering"
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.abort();
    }

    #[tokio::test]
    async fn test_write_task_discards_buffer_after_auth_failure() {
        let server = RecordingServer::setup().await;
        let url = format!("ws://127.0.0.1:{}", server.port);
        let (writer, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let connection_state = Arc::new(AtomicU8::new(ConnectionMode::Reconnect.as_u8()));
        let state_notify = Arc::new(tokio::sync::Notify::new());
        let auth_tracker = Arc::new(OnceLock::new());
        let reconnect_buffer_waits_for_auth = Arc::new(AtomicBool::new(true));
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let tracker = AuthTracker::new();
        auth_tracker.set(tracker.clone()).unwrap();

        let (writer_tx, writer_rx) = crate::writer::channel(crate::writer::DEFAULT_WRITER_CAPACITY);
        let write_task = WebSocketClientInner::spawn_write_task(
            Arc::clone(&connection_state),
            Arc::clone(&state_notify),
            Arc::new(AtomicBool::new(true)),
            writer,
            writer_rx,
            Arc::clone(&connection_epoch),
            Arc::clone(&auth_tracker),
            Arc::clone(&reconnect_buffer_waits_for_auth),
            None,
        );

        writer_tx
            .send(WriterCommand::Send(Message::Text("stale".into())))
            .unwrap();

        let (new_writer, _reader) = WebSocketClientInner::connect_with_server(
            &url,
            vec![],
            TransportBackend::Tungstenite,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        writer_tx
            .send(WriterCommand::Update(new_writer, tx))
            .unwrap();
        assert_eq!(rx.await.unwrap(), 1);

        connection_state.store(ConnectionMode::Active.as_u8(), Ordering::SeqCst);
        tracker.fail("rejected");
        tracker.invalidate();
        assert_eq!(tracker.auth_state(), AuthState::Failed);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            server.messages().await.is_empty(),
            "buffered messages should be discarded after authentication failure"
        );

        let _auth_receiver = tracker.begin();
        tracker.succeed();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            server.messages().await.is_empty(),
            "discarded buffered messages should not replay on a later auth success"
        );

        connection_state.store(ConnectionMode::Closed.as_u8(), Ordering::SeqCst);
        state_notify.notify_waiters();
        drop(writer_tx);
        write_task.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_zero_idle_timeout_rejected() {
        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: "ws://127.0.0.1:9999".to_string(),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: None,
            reconnect_delay_initial_ms: None,
            reconnect_delay_max_ms: None,
            reconnect_backoff_factor: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: Some(0),
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let result = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await;

        assert!(result.is_err(), "Zero idle timeout should be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("idle_timeout_ms"),
            "Error should name the offending field, was: {err_msg}"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_zero_heartbeat_timeout_rejected() {
        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: "ws://127.0.0.1:9999".to_string(),
            headers: vec![],
            heartbeat_interval_secs: Some(30),
            heartbeat_payload: None,
            connect_timeout_ms: None,
            reconnect_delay_initial_ms: None,
            reconnect_delay_max_ms: None,
            reconnect_backoff_factor: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: Some(0),
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let result = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await;

        assert!(result.is_err(), "Zero heartbeat timeout should be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("heartbeat_timeout_secs"),
            "Error should name the offending field, was: {err_msg}"
        );
    }

    #[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
    #[rstest]
    #[tokio::test]
    async fn test_sockudo_backend_rejects_reserved_headers_before_connect() {
        let (handler, _rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: "ws://127.0.0.1:1".to_string(),
            headers: vec![("Host".to_string(), "example.com".to_string())],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: None,
            reconnect_delay_initial_ms: None,
            reconnect_delay_max_ms: None,
            reconnect_backoff_factor: None,
            reconnect_jitter_ms: None,
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Sockudo,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let err = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .expect_err("reserved header should fail before TCP connect");

        assert!(
            err.to_string()
                .contains("reserved upgrade header not allowed in extra_headers"),
            "expected reserved-header failure, was: {err}"
        );
    }

    // The log-capture harness is Linux-only for CI stability.
    #[cfg(all(feature = "transport-sockudo", target_os = "linux"))]
    #[rstest]
    #[tokio::test]
    async fn test_sockudo_reconnect_recovers_from_retryable_upgrade_rejection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = task::spawn(async move {
            // First connection: accept the upgrade, then drop it to force a reconnect.
            let (stream, _) = listener.accept().await.unwrap();
            drop(accept_async(stream).await.unwrap());

            // Second connection: reject the reconnect handshake with a retryable status.
            let (mut stream, _) = listener.accept().await.unwrap();
            let _request = read_http_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
                .await
                .unwrap();
            stream.flush().await.unwrap();
            sleep(Duration::from_millis(50)).await;
            drop(stream);

            // Third connection: accept the upgrade so the reconnect loop completes recovery.
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            ws.send(WsMessage::Text("recovered".to_string().into()))
                .await
                .unwrap();
            sleep(Duration::from_secs(1)).await;
        });

        let (handler, mut rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!(
                "ws://user-secret:password-secret@127.0.0.1:{port}/path-secret?token=query-secret"
            ),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Sockudo,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        // Capture before connecting so the whole reconnect cycle is observed. The harness owns
        // the global logger, so the Nautilus logger that arms `shutdown_on_error` on an ERROR
        // record cannot run here; the absence of ERROR records is what rules the trigger out.
        let capture = capture_logs_for(RECONNECT_LOG_TARGETS).await;

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .expect("sockudo connect should succeed");

        let recovered = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(WsMessage::Text(text)) = rx.try_recv()
                    && text.as_str() == "recovered"
                {
                    return;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        let messages = capture.messages();
        client.disconnect().await;
        server.abort();

        recovered.expect("client should recover after the retryable upgrade rejection");

        let errors: Vec<_> = messages
            .iter()
            .filter(|(level, _)| *level == Level::Error)
            .collect();
        assert!(
            errors.is_empty(),
            "a retryable rejection must not log at ERROR, was: {errors:?}"
        );

        // Asserted positively so the ERROR assertion above cannot pass by capturing nothing.
        assert!(
            messages.iter().any(|(level, message)| *level == Level::Warn
                && message.contains(&format!(
                    "Sockudo handshake rejected by 127.0.0.1:{port} with retryable status 502"
                ))),
            "expected a warning naming the retryable rejection, was: {messages:?}"
        );

        for secret in [
            "user-secret",
            "password-secret",
            "path-secret",
            "query-secret",
        ] {
            assert!(
                messages
                    .iter()
                    .all(|(_, message)| !message.contains(secret)),
                "logs must not contain {secret}, was: {messages:?}"
            );
        }
    }

    #[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
    #[rstest]
    #[tokio::test]
    async fn test_sockudo_backend_replays_leftover_without_custom_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let request = read_http_request(&mut stream).await;
                let request = String::from_utf8(request).unwrap();
                let sec_websocket_key = extract_header(&request, "Sec-WebSocket-Key").unwrap();
                let accept = sockudo_handshake::generate_accept_key(sec_websocket_key);
                let mut response = format!(
                    concat!(
                        "HTTP/1.1 101 Switching Protocols\r\n",
                        "Upgrade: websocket\r\n",
                        "Connection: Upgrade\r\n",
                        "Sec-WebSocket-Accept: {}\r\n",
                        "\r\n",
                    ),
                    accept
                )
                .into_bytes();
                response.extend_from_slice(b"\x81\x05hello");
                stream.write_all(&response).await.unwrap();
            }
        });

        let (handler, mut rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}/ws"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Sockudo,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .expect("sockudo connect without custom headers");

        let received = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(msg) = rx.try_recv() {
                    return msg;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("did not receive leftover frame before timeout");

        match received {
            WsMessage::Text(t) => assert_eq!(t.as_str(), "hello"),
            other => panic!("expected text, was {other:?}"),
        }

        client.disconnect().await;
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("server did not close before timeout")
            .unwrap();
    }

    #[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
    #[rstest]
    #[tokio::test]
    async fn test_sockudo_backend_sends_custom_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let callback = HeaderAssertCallback {
                    key: "X-Test".to_string(),
                    value: HeaderValue::from_static("value"),
                };

                if let Ok(mut ws) = accept_hdr_async(stream, callback).await {
                    while let Some(Ok(msg)) = ws.next().await {
                        if msg.is_text() || msg.is_binary() {
                            if ws.send(msg).await.is_err() {
                                break;
                            }

                            continue;
                        }

                        if msg.is_close() {
                            let _ = ws.close(None).await;
                            break;
                        }
                    }
                }
            }
        });

        let (handler, mut rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![("X-Test".to_string(), "value".to_string())],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Sockudo,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .expect("sockudo connect with custom headers");

        client.send_text("ping".to_string(), None).await.unwrap();

        let received = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(msg) = rx.try_recv() {
                    return msg;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("did not receive echo before timeout");

        match received {
            WsMessage::Text(t) => assert_eq!(t.as_str(), "ping"),
            other => panic!("expected text, was {other:?}"),
        }

        client.disconnect().await;
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("server did not close before timeout")
            .unwrap();
    }

    #[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
    #[rstest]
    #[tokio::test]
    async fn test_sockudo_backend_round_trip_text() {
        // tokio-tungstenite test peer paired with a sockudo client.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = task::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(msg)) = ws.next().await {
                    match msg {
                        WsMessage::Text(_) | WsMessage::Binary(_) => {
                            if ws.send(msg).await.is_err() {
                                break;
                            }
                        }
                        WsMessage::Close(_) => {
                            let _ = ws.close(None).await;
                            break;
                        }
                        _ => {}
                    }
                }
            }
        });

        let (handler, mut rx) = channel_message_handler();

        let config = WebSocketConfig {
            url: format!("ws://127.0.0.1:{port}"),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(2_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(100),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Sockudo,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        };

        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(handler)
            .connect()
            .await
            .expect("sockudo connect");

        client.send_text("ping".to_string(), None).await.unwrap();

        let received = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(msg) = rx.try_recv() {
                    return msg;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("did not receive echo before timeout");

        match received {
            WsMessage::Text(t) => assert_eq!(t.as_str(), "ping"),
            other => panic!("expected text, was {other:?}"),
        }

        client.disconnect().await;
        server.abort();
    }

    #[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
    #[rstest]
    #[case::ws_default_port("ws://example.com/ws", "example.com", "example.com", 80, "/ws", false)]
    #[case::wss_default_port(
        "wss://example.com/ws",
        "example.com",
        "example.com",
        443,
        "/ws",
        true
    )]
    // url::Url normalizes explicit default ports (`:80` for ws, `:443` for wss)
    // away, so `parsed.port()` reports `None` here and Host stays unqualified.
    #[case::ws_explicit_default(
        "ws://example.com:80/ws",
        "example.com",
        "example.com",
        80,
        "/ws",
        false
    )]
    #[case::ws_non_default(
        "ws://example.com:8443/feed",
        "example.com",
        "example.com:8443",
        8443,
        "/feed",
        false
    )]
    #[case::wss_non_default(
        "wss://example.com:9443/feed",
        "example.com",
        "example.com:9443",
        9443,
        "/feed",
        true
    )]
    #[case::root_path(
        "ws://example.com:9000/",
        "example.com",
        "example.com:9000",
        9000,
        "/",
        false
    )]
    #[case::query_string(
        "ws://example.com/feed?token=abc&channel=trades",
        "example.com",
        "example.com",
        80,
        "/feed?token=abc&channel=trades",
        false
    )]
    // IPv6: bare host strips brackets for DNS/TCP/SNI; Host header keeps them.
    #[case::ipv6_default("ws://[::1]/feed", "::1", "[::1]", 80, "/feed", false)]
    #[case::ipv6_explicit_port("ws://[::1]:9000/feed", "::1", "[::1]:9000", 9000, "/feed", false)]
    #[case::ipv6_wss(
        "wss://[2001:db8::1]:8443/",
        "2001:db8::1",
        "[2001:db8::1]:8443",
        8443,
        "/",
        true
    )]
    fn sockudo_target_parses_url(
        #[case] url: &str,
        #[case] host: &str,
        #[case] host_header: &str,
        #[case] port: u16,
        #[case] path: &str,
        #[case] is_tls: bool,
    ) {
        let target = super::SockudoTarget::parse(url).expect("parse should succeed");
        assert_eq!(target.host, host);
        assert_eq!(target.host_header, host_header);
        assert_eq!(target.port, port);
        assert_eq!(target.path, path);
        assert_eq!(target.is_tls, is_tls);
    }

    #[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
    #[rstest]
    fn sockudo_target_rejects_unsupported_scheme() {
        let err = super::SockudoTarget::parse("http://example.com/feed").expect_err("not a ws URL");
        let msg = err.to_string();
        assert!(
            msg.contains("expected ws:// or wss://"),
            "unexpected error: {msg}"
        );
    }

    #[cfg(all(feature = "transport-sockudo", not(feature = "turmoil")))]
    #[rstest]
    fn sockudo_target_rejects_malformed_url() {
        const SECRET: &str = "malformed-websocket-url-secret";
        let url = format!("not a url {SECRET}");
        let err = super::SockudoTarget::parse(&url).expect_err("malformed URL");
        let message = err.to_string();

        assert!(
            matches!(err, super::TransportError::InvalidUrl(_)),
            "expected InvalidUrl, was: {err:?}"
        );
        assert!(!message.contains(SECRET));
        assert!(!message.contains(&url));
    }
}

#[cfg(test)]
mod property_tests {
    use std::{
        collections::{HashSet, VecDeque},
        sync::{Arc, OnceLock, atomic::AtomicBool},
    };

    use proptest::prelude::*;
    use rstest::rstest;

    use super::{super::auth::AuthResultReceiver, *};

    const AUTH_FAILED: &str = "model auth failed";

    #[derive(Clone, Debug)]
    enum ReconnectBufferTraceOp {
        BeginAuth,
        AuthSucceeds,
        AuthFails,
        AuthInvalidates,
        ReconnectStarts,
        ReconnectCompletes,
        BufferedMessage(u8),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ModelConnectionMode {
        Active,
        Reconnect,
    }

    #[derive(Clone, Copy, Debug)]
    enum ExpectedReconnectBufferAction {
        Drain,
        Wait,
        Discard,
    }

    #[derive(Debug)]
    struct ReconnectBufferModel {
        mode: ModelConnectionMode,
        auth_state: AuthState,
        buffer: VecDeque<String>,
        released: Vec<String>,
        discarded: Vec<String>,
        live_sent: Vec<String>,
        handler_controls: Vec<&'static str>,
        next_message_index: usize,
    }

    impl ReconnectBufferModel {
        fn new() -> Self {
            Self {
                mode: ModelConnectionMode::Active,
                auth_state: AuthState::Unauthenticated,
                buffer: VecDeque::new(),
                released: Vec::new(),
                discarded: Vec::new(),
                live_sent: Vec::new(),
                handler_controls: Vec::new(),
                next_message_index: 0,
            }
        }

        fn next_payload(&mut self, raw: u8) -> String {
            let payload = format!("message-{}-{raw}", self.next_message_index);
            self.next_message_index += 1;
            payload
        }

        fn expected_action(&self, waits_for_auth: bool) -> ExpectedReconnectBufferAction {
            if !waits_for_auth {
                return ExpectedReconnectBufferAction::Drain;
            }

            match self.auth_state {
                AuthState::Authenticated => ExpectedReconnectBufferAction::Drain,
                AuthState::Failed => ExpectedReconnectBufferAction::Discard,
                AuthState::Unauthenticated => ExpectedReconnectBufferAction::Wait,
            }
        }
    }

    fn reconnect_buffer_trace_op_strategy() -> impl Strategy<Value = ReconnectBufferTraceOp> {
        prop_oneof![
            Just(ReconnectBufferTraceOp::BeginAuth),
            Just(ReconnectBufferTraceOp::AuthSucceeds),
            Just(ReconnectBufferTraceOp::AuthFails),
            Just(ReconnectBufferTraceOp::AuthInvalidates),
            Just(ReconnectBufferTraceOp::ReconnectStarts),
            Just(ReconnectBufferTraceOp::ReconnectCompletes),
            any::<u8>().prop_map(ReconnectBufferTraceOp::BufferedMessage),
        ]
    }

    fn reconnect_buffer_actions_match(
        actual: ReconnectBufferAction,
        expected: ExpectedReconnectBufferAction,
    ) -> bool {
        matches!(
            (actual, expected),
            (
                ReconnectBufferAction::Drain,
                ExpectedReconnectBufferAction::Drain
            ) | (
                ReconnectBufferAction::Wait,
                ExpectedReconnectBufferAction::Wait
            ) | (
                ReconnectBufferAction::Discard,
                ExpectedReconnectBufferAction::Discard
            )
        )
    }

    fn apply_ready_reconnect_buffer_action(
        model: &mut ReconnectBufferModel,
        reconnect_buffer_waits_for_auth: &AtomicBool,
        auth_tracker: &Arc<OnceLock<AuthTracker>>,
        waits_for_auth: bool,
        step: usize,
        op: &ReconnectBufferTraceOp,
    ) -> Result<(), TestCaseError> {
        if model.mode != ModelConnectionMode::Active || model.buffer.is_empty() {
            return Ok(());
        }

        let expected = model.expected_action(waits_for_auth);
        let actual = WebSocketClientInner::can_drain_reconnect_buffer(
            reconnect_buffer_waits_for_auth,
            auth_tracker,
        );

        prop_assert!(
            reconnect_buffer_actions_match(actual, expected),
            "reconnect buffer action mismatch at step {}, op {:?}, waits_for_auth={}, auth_state={:?}",
            step,
            op,
            waits_for_auth,
            model.auth_state
        );

        match expected {
            ExpectedReconnectBufferAction::Drain => {
                model.released.extend(model.buffer.drain(..));
            }
            ExpectedReconnectBufferAction::Wait => {}
            ExpectedReconnectBufferAction::Discard => {
                model.discarded.extend(model.buffer.drain(..));
            }
        }

        Ok(())
    }

    fn assert_reconnected_control_stays_separate(
        model: &ReconnectBufferModel,
        step: usize,
    ) -> Result<(), TestCaseError> {
        prop_assert!(
            model
                .handler_controls
                .iter()
                .all(|message| *message == RECONNECTED),
            "handler control stream contained a non-RECONNECTED message at step {}",
            step
        );
        prop_assert!(
            !model.buffer.iter().any(|message| message == RECONNECTED),
            "RECONNECTED control message entered reconnect buffer at step {}",
            step
        );
        prop_assert!(
            !model.released.iter().any(|message| message == RECONNECTED),
            "RECONNECTED control message entered replayed messages at step {}",
            step
        );
        prop_assert!(
            !model.discarded.iter().any(|message| message == RECONNECTED),
            "RECONNECTED control message entered discarded messages at step {}",
            step
        );
        prop_assert!(
            !model.live_sent.iter().any(|message| message == RECONNECTED),
            "RECONNECTED control message entered application sends at step {}",
            step
        );

        Ok(())
    }

    fn assert_messages_accounted_once(
        model: &ReconnectBufferModel,
        step: usize,
    ) -> Result<(), TestCaseError> {
        let mut seen = HashSet::new();

        for message in model
            .released
            .iter()
            .chain(model.discarded.iter())
            .chain(model.buffer.iter())
            .chain(model.live_sent.iter())
        {
            prop_assert!(
                seen.insert(message.as_str()),
                "message {} appeared more than once at step {}",
                message,
                step
            );
        }

        Ok(())
    }

    fn apply_reconnect_buffer_trace_op(
        model: &mut ReconnectBufferModel,
        tracker: &AuthTracker,
        auth_receivers: &mut Vec<AuthResultReceiver>,
        op: &ReconnectBufferTraceOp,
    ) -> Result<(), TestCaseError> {
        match op {
            ReconnectBufferTraceOp::BeginAuth => {
                auth_receivers.push(tracker.begin());
                model.auth_state = AuthState::Unauthenticated;
            }
            ReconnectBufferTraceOp::AuthSucceeds => {
                tracker.succeed();
                model.auth_state = AuthState::Authenticated;
            }
            ReconnectBufferTraceOp::AuthFails => {
                tracker.fail(AUTH_FAILED);
                model.auth_state = AuthState::Failed;
            }
            ReconnectBufferTraceOp::AuthInvalidates => {
                tracker.invalidate();

                if model.auth_state == AuthState::Authenticated {
                    model.auth_state = AuthState::Unauthenticated;
                }
            }
            ReconnectBufferTraceOp::ReconnectStarts => {
                tracker.invalidate();

                if model.auth_state == AuthState::Authenticated {
                    model.auth_state = AuthState::Unauthenticated;
                }

                model.mode = ModelConnectionMode::Reconnect;
            }
            ReconnectBufferTraceOp::ReconnectCompletes => {
                model.mode = ModelConnectionMode::Active;
                model.handler_controls.push(RECONNECTED);
            }
            ReconnectBufferTraceOp::BufferedMessage(raw) => {
                let payload = model.next_payload(*raw);
                prop_assert_ne!(payload.as_str(), RECONNECTED);

                if model.mode == ModelConnectionMode::Reconnect {
                    model.buffer.push_back(payload);
                } else {
                    model.live_sent.push(payload);
                }
            }
        }

        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Property: reconnect-buffer traces match the auth-gated release and
        /// discard model, and `RECONNECTED` remains a separate control signal.
        #[rstest]
        fn test_reconnect_buffer_trace_matches_auth_gate_model(
            waits_for_auth in any::<bool>(),
            ops in proptest::collection::vec(reconnect_buffer_trace_op_strategy(), 1..100)
        ) {
            let auth_tracker = Arc::new(OnceLock::new());
            let reconnect_buffer_waits_for_auth = AtomicBool::new(waits_for_auth);
            let tracker = AuthTracker::new();
            auth_tracker.set(tracker.clone()).unwrap();
            let mut auth_receivers = Vec::new();
            let mut model = ReconnectBufferModel::new();

            for (step, op) in ops.iter().enumerate() {
                apply_reconnect_buffer_trace_op(
                    &mut model,
                    &tracker,
                    &mut auth_receivers,
                    op,
                )?;

                prop_assert_eq!(
                    tracker.auth_state(),
                    model.auth_state,
                    "auth state mismatch at step {}, op {:?}",
                    step,
                    op
                );

                apply_ready_reconnect_buffer_action(
                    &mut model,
                    &reconnect_buffer_waits_for_auth,
                    &auth_tracker,
                    waits_for_auth,
                    step,
                    op,
                )?;
                assert_reconnected_control_stays_separate(&model, step)?;
                prop_assert_eq!(
                    model.handler_controls.len(),
                    ops[..=step]
                        .iter()
                        .filter(|op| matches!(op, ReconnectBufferTraceOp::ReconnectCompletes))
                        .count(),
                    "handler control count mismatch at step {}",
                    step
                );
                assert_messages_accounted_once(&model, step)?;
            }
        }

        /// Property: successful re-authentication releases buffered messages
        /// exactly once when replay is configured to wait for auth.
        #[rstest]
        fn test_reconnect_buffer_releases_after_auth_success_once(
            payloads in proptest::collection::vec(any::<u8>(), 1..32),
            extra_success_ticks in 0_usize..16
        ) {
            let auth_tracker = Arc::new(OnceLock::new());
            let reconnect_buffer_waits_for_auth = AtomicBool::new(true);
            let tracker = AuthTracker::new();
            auth_tracker.set(tracker.clone()).unwrap();
            let mut auth_receivers = Vec::new();
            let mut model = ReconnectBufferModel::new();

            apply_reconnect_buffer_trace_op(
                &mut model,
                &tracker,
                &mut auth_receivers,
                &ReconnectBufferTraceOp::ReconnectStarts,
            )?;
            apply_reconnect_buffer_trace_op(
                &mut model,
                &tracker,
                &mut auth_receivers,
                &ReconnectBufferTraceOp::BeginAuth,
            )?;

            for payload in payloads {
                apply_reconnect_buffer_trace_op(
                    &mut model,
                    &tracker,
                    &mut auth_receivers,
                    &ReconnectBufferTraceOp::BufferedMessage(payload),
                )?;
            }

            let buffered_len = model.buffer.len();
            apply_reconnect_buffer_trace_op(
                &mut model,
                &tracker,
                &mut auth_receivers,
                &ReconnectBufferTraceOp::ReconnectCompletes,
            )?;
            apply_ready_reconnect_buffer_action(
                &mut model,
                &reconnect_buffer_waits_for_auth,
                &auth_tracker,
                true,
                0,
                &ReconnectBufferTraceOp::ReconnectCompletes,
            )?;

            prop_assert_eq!(model.released.len(), 0);
            prop_assert_eq!(model.buffer.len(), buffered_len);

            apply_reconnect_buffer_trace_op(
                &mut model,
                &tracker,
                &mut auth_receivers,
                &ReconnectBufferTraceOp::AuthSucceeds,
            )?;
            apply_ready_reconnect_buffer_action(
                &mut model,
                &reconnect_buffer_waits_for_auth,
                &auth_tracker,
                true,
                1,
                &ReconnectBufferTraceOp::AuthSucceeds,
            )?;

            prop_assert_eq!(model.released.len(), buffered_len);
            prop_assert!(model.buffer.is_empty());
            assert_messages_accounted_once(&model, 1)?;

            for tick in 0..extra_success_ticks {
                apply_reconnect_buffer_trace_op(
                    &mut model,
                    &tracker,
                    &mut auth_receivers,
                    &ReconnectBufferTraceOp::AuthSucceeds,
                )?;
                apply_ready_reconnect_buffer_action(
                    &mut model,
                    &reconnect_buffer_waits_for_auth,
                    &auth_tracker,
                    true,
                    tick + 2,
                    &ReconnectBufferTraceOp::AuthSucceeds,
                )?;
                prop_assert_eq!(
                    model.released.len(),
                    buffered_len,
                    "buffered messages replayed more than once at tick {}",
                    tick
                );
            }
        }

        /// Property: auth failure discards messages buffered before or after
        /// that failure, and later auth success does not replay discarded data.
        #[rstest]
        fn test_reconnect_buffer_discards_after_auth_failure(
            before_failure_payloads in proptest::collection::vec(any::<u8>(), 0..16),
            after_failure_payloads in proptest::collection::vec(any::<u8>(), 1..16),
            later_success_ticks in 0_usize..16
        ) {
            let auth_tracker = Arc::new(OnceLock::new());
            let reconnect_buffer_waits_for_auth = AtomicBool::new(true);
            let tracker = AuthTracker::new();
            auth_tracker.set(tracker.clone()).unwrap();
            let mut auth_receivers = Vec::new();
            let mut model = ReconnectBufferModel::new();

            apply_reconnect_buffer_trace_op(
                &mut model,
                &tracker,
                &mut auth_receivers,
                &ReconnectBufferTraceOp::ReconnectStarts,
            )?;
            apply_reconnect_buffer_trace_op(
                &mut model,
                &tracker,
                &mut auth_receivers,
                &ReconnectBufferTraceOp::BeginAuth,
            )?;

            for payload in before_failure_payloads {
                apply_reconnect_buffer_trace_op(
                    &mut model,
                    &tracker,
                    &mut auth_receivers,
                    &ReconnectBufferTraceOp::BufferedMessage(payload),
                )?;
            }

            apply_reconnect_buffer_trace_op(
                &mut model,
                &tracker,
                &mut auth_receivers,
                &ReconnectBufferTraceOp::AuthFails,
            )?;

            for payload in after_failure_payloads {
                apply_reconnect_buffer_trace_op(
                    &mut model,
                    &tracker,
                    &mut auth_receivers,
                    &ReconnectBufferTraceOp::BufferedMessage(payload),
                )?;
            }

            let buffered_len = model.buffer.len();
            apply_reconnect_buffer_trace_op(
                &mut model,
                &tracker,
                &mut auth_receivers,
                &ReconnectBufferTraceOp::ReconnectCompletes,
            )?;
            apply_ready_reconnect_buffer_action(
                &mut model,
                &reconnect_buffer_waits_for_auth,
                &auth_tracker,
                true,
                0,
                &ReconnectBufferTraceOp::ReconnectCompletes,
            )?;

            prop_assert_eq!(model.discarded.len(), buffered_len);
            prop_assert!(model.released.is_empty());
            prop_assert!(model.buffer.is_empty());
            assert_messages_accounted_once(&model, 0)?;

            for tick in 0..later_success_ticks {
                apply_reconnect_buffer_trace_op(
                    &mut model,
                    &tracker,
                    &mut auth_receivers,
                    &ReconnectBufferTraceOp::BeginAuth,
                )?;
                apply_reconnect_buffer_trace_op(
                    &mut model,
                    &tracker,
                    &mut auth_receivers,
                    &ReconnectBufferTraceOp::AuthSucceeds,
                )?;
                apply_ready_reconnect_buffer_action(
                    &mut model,
                    &reconnect_buffer_waits_for_auth,
                    &auth_tracker,
                    true,
                    tick + 1,
                    &ReconnectBufferTraceOp::AuthSucceeds,
                )?;
                prop_assert!(
                    model.released.is_empty(),
                    "discarded messages replayed after later auth success at tick {}",
                    tick
                );
            }
        }
    }
}

#[cfg(test)]
#[cfg(feature = "turmoil")]
mod turmoil_tests {
    use std::{sync::Arc, time::Duration};

    use futures_util::{SinkExt, StreamExt};
    use nautilus_common::testing::wait_until_async;
    use rstest::rstest;
    use tokio_tungstenite::{accept_async, tungstenite::Message as WsMessage};
    use turmoil::{Builder, net};

    use super::*;
    use crate::websocket::types::channel_message_handler;

    const AUTH_BUFFER_WAIT_SEED: u64 = 0xa17b_0001;
    const AUTH_BUFFER_DISCARD_SEED: u64 = 0xa17b_0002;

    fn seeded_turmoil_builder(seed: u64) -> Builder {
        let mut builder = Builder::new();
        builder.rng_seed(seed);
        builder
    }

    #[rstest]
    fn test_turmoil_reconnect_buffer_waits_for_auth() {
        let mut sim = seeded_turmoil_builder(AUTH_BUFFER_WAIT_SEED).build();
        let messages = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let server_messages = Arc::clone(&messages);
        sim.host("server", move || {
            let messages = Arc::clone(&server_messages);
            auth_buffer_server(messages)
        });

        sim.client("client", async move {
            let tracker = AuthTracker::new();
            let (handler, _rx) = channel_message_handler();
            let client = WebSocketClient::builder()
                .config(turmoil_websocket_config())
                .message_handler(handler)
                .connect()
                .await
                .expect("Should connect");

            client.set_auth_tracker(tracker.clone(), true);
            assert!(client.is_active(), "Client should start active");

            wait_until_async(
                || async { client.is_reconnecting() },
                Duration::from_secs(3),
            )
            .await;

            client
                .writer_tx
                .send(WriterCommand::Send(Message::Text("stale".into())))
                .unwrap();

            wait_until_async(|| async { client.is_active() }, Duration::from_secs(3)).await;

            let _auth_receiver = tracker.begin();

            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                messages.lock().await.is_empty(),
                "buffered messages should wait for auth after reconnect"
            );

            tracker.succeed();

            wait_until_async(
                || {
                    let messages = Arc::clone(&messages);
                    async move { messages.lock().await.as_slice() == ["stale"] }
                },
                Duration::from_secs(3),
            )
            .await;

            assert_eq!(messages.lock().await.as_slice(), ["stale"]);

            client.disconnect().await;
            assert!(client.is_disconnected());

            Ok(())
        });

        sim.run().unwrap();
    }

    #[rstest]
    fn test_turmoil_reconnect_buffer_discards_after_auth_failure() {
        let mut sim = seeded_turmoil_builder(AUTH_BUFFER_DISCARD_SEED).build();
        let messages = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let server_messages = Arc::clone(&messages);
        sim.host("server", move || {
            let messages = Arc::clone(&server_messages);
            auth_buffer_server(messages)
        });

        sim.client("client", async move {
            let tracker = AuthTracker::new();
            let (handler, _rx) = channel_message_handler();
            let client = WebSocketClient::builder()
                .config(turmoil_websocket_config())
                .message_handler(handler)
                .connect()
                .await
                .expect("Should connect");

            client.set_auth_tracker(tracker.clone(), true);
            assert!(client.is_active(), "Client should start active");

            wait_until_async(
                || async { client.is_reconnecting() },
                Duration::from_secs(3),
            )
            .await;

            client
                .writer_tx
                .send(WriterCommand::Send(Message::Text("stale".into())))
                .unwrap();

            wait_until_async(|| async { client.is_active() }, Duration::from_secs(3)).await;

            let _auth_receiver = tracker.begin();
            tracker.fail("rejected");

            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                messages.lock().await.is_empty(),
                "buffered messages should be discarded after auth failure"
            );

            let _retry_auth_receiver = tracker.begin();
            tracker.succeed();

            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                messages.lock().await.is_empty(),
                "discarded messages should not replay on a later auth success"
            );

            client.disconnect().await;
            assert!(client.is_disconnected());

            Ok(())
        });

        sim.run().unwrap();
    }

    fn turmoil_websocket_config() -> WebSocketConfig {
        WebSocketConfig {
            url: "ws://server:8080".to_string(),
            headers: vec![],
            heartbeat_interval_secs: None,
            heartbeat_payload: None,
            connect_timeout_ms: Some(5_000),
            reconnect_delay_initial_ms: Some(50),
            reconnect_delay_max_ms: Some(200),
            reconnect_backoff_factor: Some(1.0),
            reconnect_jitter_ms: Some(0),
            reconnect_max_attempts: None,
            heartbeat_timeout_secs: None,
            idle_timeout_ms: None,
            writer_capacity: None,
            backend: TransportBackend::Tungstenite,
            proxy_url: None,
            max_message_size_bytes: None,
            max_frame_size_bytes: None,
        }
    }

    async fn auth_buffer_server(
        messages: Arc<tokio::sync::Mutex<Vec<String>>>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let listener = net::TcpListener::bind("0.0.0.0:8080").await?;

        let (stream, _) = listener.accept().await?;
        let mut websocket = accept_async(stream).await?;
        let _ = websocket.send(WsMessage::Text("first".into())).await;
        drop(websocket);

        tokio::time::sleep(Duration::from_millis(200)).await;

        let (stream, _) = listener.accept().await?;
        let mut websocket = accept_async(stream).await?;

        while let Some(msg) = websocket.next().await {
            match msg {
                Ok(WsMessage::Text(text)) => {
                    messages.lock().await.push(text.to_string());
                }
                Ok(WsMessage::Close(_)) => {
                    let _ = websocket.close(None).await;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }

        Ok(())
    }
}
