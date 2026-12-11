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

//! Static transport and lifecycle configuration for WebSocket connections.
//!
//! [`WebSocketConfig`] selects the endpoint, upgrade headers, heartbeat and idle detection,
//! reconnect policy, inbound size limits, transport backend, and optional proxy. Runtime handlers
//! and rate limiting are supplied through the client builders instead.
//!
//! # Reconnection strategy
//!
//! Reconnect settings apply only in handler mode; stream mode ignores them.
//! `reconnect_max_attempts: None` permits unlimited attempts with exponential backoff, while
//! `Some(n)` closes the client once `n` consecutive reconnect attempts have either failed or
//! established connections active for less than 10 seconds. A reconnect active for at least 10
//! seconds resets its attempt count and backoff delay; shorter-lived connections continue the
//! current cycle.

use std::{fmt::Debug, num::NonZeroU32, time::Duration};

use nautilus_core::string::secret::REDACTED;
use serde::{Deserialize, Serialize};

use crate::{
    backoff::BACKOFF_FACTOR_RANGE,
    error::{NetworkConfigError, NetworkConfigResult},
};

/// WebSocket transport backend selection.
///
/// Selection is runtime so multiple backends can compile side-by-side without
/// a `compile_error!` collision under `--all-features`.
///
/// `Sockudo` is the default backend and is enabled by the `transport-sockudo`
/// Cargo feature (on by default); it uses a local HTTP/1.1 handshake path to
/// pass custom upgrade headers through. When the feature is disabled the
/// default falls back to `Tungstenite`, which is always compiled and supports
/// custom HTTP upgrade headers on the WebSocket handshake (see
/// [`WebSocketConfig::headers`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.network")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.network",
        eq,
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
#[allow(
    clippy::unsafe_derive_deserialize,
    reason = "network configuration requires strict serde decoding"
)]
pub enum TransportBackend {
    /// `tokio-tungstenite` backed transport (default when `transport-sockudo` is disabled).
    #[cfg_attr(not(feature = "transport-sockudo"), default)]
    Tungstenite,
    /// `sockudo-ws` backed transport (default; gated on `transport-sockudo` feature).
    #[cfg_attr(feature = "transport-sockudo", default)]
    Sockudo,
}

/// Static configuration for WebSocket client connections.
///
/// Runtime handlers and rate limiters are passed separately through the client builders.
///
/// # Connection modes
///
/// ## Handler mode
///
/// - Uses [`WebSocketClient::builder`](crate::websocket::WebSocketClient::builder).
/// - Delivers messages through the supplied callback.
/// - Runs the reader in an internal task.
/// - Supports automatic reconnection with exponential backoff.
/// - Applies `reconnect_*`, `heartbeat_timeout_secs`, and `idle_timeout_ms` settings.
/// - Suits long-lived connections and callback-based APIs.
///
/// ## Stream mode
///
/// - Uses [`WebSocketClient::stream_builder`](crate::websocket::WebSocketClient::stream_builder).
/// - Returns a [`MessageReader`](super::types::MessageReader) owned by the caller.
/// - Does not support automatic reconnection because the client cannot replace the caller's reader.
/// - Ignores `reconnect_*`, `heartbeat_timeout_secs`, and `idle_timeout_ms` settings.
/// - Enters the closed state after disconnection, requiring the caller to create a new connection.
#[allow(
    clippy::unsafe_derive_deserialize,
    reason = "network configuration requires strict serde decoding"
)]
#[derive(Clone, Serialize, Deserialize, bon::Builder)]
#[builder(finish_fn(name = build_inner, vis = ""))]
#[serde(deny_unknown_fields)]
pub struct WebSocketConfig {
    /// The URL to connect to.
    pub url: String,
    /// The default headers.
    #[serde(default)]
    #[builder(default)]
    pub headers: Vec<(String, String)>,
    /// The optional heartbeat interval (seconds).
    ///
    /// Each timing field carries the coarsest unit that expresses every legitimate value, and
    /// quantities compared against each other share a unit: this and [`Self::heartbeat_timeout_secs`]
    /// are bounded below by whole-second cadences, while reconnect delays and jitter have real
    /// sub-second values and stay in milliseconds.
    #[serde(default)]
    pub heartbeat_interval_secs: Option<u64>,
    /// The optional heartbeat payload sent as a text frame.
    ///
    /// When `None`, the heartbeat is an empty Ping control frame instead. A venue that counts only
    /// an application-level keepalive needs the text form; the two are not interchangeable.
    #[serde(default)]
    pub heartbeat_payload: Option<String>,
    /// The timeout (milliseconds) for establishing a usable connection. Defaults to 10 seconds.
    ///
    /// Bounds three things: the initial connection attempt, each reconnect attempt, and how long a
    /// send waits for the client to become active again. A short value therefore makes sends give
    /// up early during a reconnect as well as failing a connection attempt faster; keep it above
    /// the reconnect backoff. The client has no separate send-wait timeout.
    ///
    /// Only applies to handler mode and must be non-zero when set. Stream mode ignores this field
    /// and bounds its connection attempt at 10 seconds.
    #[serde(default)]
    pub connect_timeout_ms: Option<u64>,
    /// The initial reconnection delay (milliseconds) for reconnects.
    ///
    /// Only applies to handler mode. Stream mode ignores this field.
    #[serde(default)]
    pub reconnect_delay_initial_ms: Option<u64>,
    /// The maximum reconnect delay (milliseconds) for exponential backoff.
    ///
    /// Only applies to handler mode. Stream mode ignores this field.
    #[serde(default)]
    pub reconnect_delay_max_ms: Option<u64>,
    /// The exponential backoff factor for reconnection delays.
    ///
    /// Only applies to handler mode. Stream mode ignores this field.
    #[serde(default)]
    pub reconnect_backoff_factor: Option<f64>,
    /// The maximum jitter (milliseconds) added to reconnection delays.
    ///
    /// Only applies to handler mode. Stream mode ignores this field.
    #[serde(default)]
    pub reconnect_jitter_ms: Option<u64>,
    /// The maximum number of reconnection attempts before giving up.
    ///
    /// Only applies to handler mode. Stream mode ignores this field.
    ///
    /// - `None`: Unlimited reconnection attempts (default, recommended for production).
    /// - `Some(0)`: Disables reconnection; any reconnect trigger closes the client.
    /// - `Some(n)` for `n > 0`: Transitions to CLOSED once `n` consecutive reconnect attempts have
    ///   either failed or established connections active for less than 10 seconds.
    #[serde(default)]
    pub reconnect_max_attempts: Option<u32>,
    /// The dead-peer timeout (seconds) for the read task.
    ///
    /// Seconds rather than milliseconds because this is a multiple of
    /// [`Self::heartbeat_interval_secs`]: it can never sensibly sit below one heartbeat cycle.
    ///
    /// When set, the read task stops and triggers reconnection if no inbound frame of any kind
    /// arrives within this duration. Ping and Pong both refresh it, so this detects a peer that has
    /// gone silent rather than one whose feed is merely quiet. Continuation frames refresh it
    /// before their message is complete. Set it above
    /// [`Self::heartbeat_interval_secs`] so a healthy connection cannot trip it; three intervals is
    /// the usual choice, tolerating two lost replies.
    ///
    /// `None` derives three heartbeat intervals when a heartbeat is configured, and disables
    /// detection otherwise. `Some(0)` is rejected.
    ///
    /// Only applies to handler mode; stream mode ignores this field.
    #[serde(default)]
    pub heartbeat_timeout_secs: Option<u64>,
    /// The idle timeout (milliseconds) for the read task.
    ///
    /// When set, the read task stops and triggers reconnection if no Text or Binary frame arrives
    /// within this duration. Ping and Pong deliberately do not refresh it, so this detects a feed
    /// that has stopped flowing even while the transport is provably alive. Contrast
    /// [`Self::heartbeat_timeout_secs`], which any inbound frame refreshes.
    ///
    /// `None` disables this timeout. `Some(0)` is rejected. Adapters that expose a required integer
    /// map `0` to `None` rather than passing it through.
    ///
    /// The raw-socket client has no equivalent: TCP carries no control frames, so there is no
    /// transport-level way to tell keepalive traffic from data.
    ///
    /// A venue answering the keepalive with a text payload refreshes this timer exactly like real
    /// data does, so on those venues the window must sit below
    /// [`Self::heartbeat_interval_secs`] to mean anything. Prefer
    /// [`Self::heartbeat_timeout_secs`] unless the venue guarantees periodic inbound data.
    ///
    /// Only applies to handler mode; stream mode ignores this field.
    #[serde(default)]
    pub idle_timeout_ms: Option<u64>,
    /// The maximum number of outstanding ordinary messages, including queued, in-flight, and replay messages.
    ///
    /// Ownership-bound sends, keepalives, and control frames share a separate allowance of the same size,
    /// so authentication can proceed when replay fills the ordinary allowance.
    ///
    /// Defaults to 1,024. Sends fail immediately when full. Must be positive and no greater
    /// than [`tokio::sync::Semaphore::MAX_PERMITS`]. This bounds message count, not payload bytes.
    #[serde(default)]
    pub writer_capacity: Option<usize>,
    /// The transport backend to use for the WebSocket connection.
    ///
    /// Defaults to [`TransportBackend::Sockudo`] when the `transport-sockudo`
    /// Cargo feature is enabled (the default), otherwise [`TransportBackend::Tungstenite`].
    /// When the feature is disabled, `connect_with_server` returns an error if
    /// `Sockudo` is selected. Both backends pass `headers` into the HTTP
    /// upgrade request and both honor [`Self::proxy_url`].
    #[serde(default)]
    #[builder(default)]
    pub backend: TransportBackend,
    /// Optional forward proxy URL for the WebSocket connection.
    ///
    /// Routes the connection through an HTTP `CONNECT` tunnel. Accepts
    /// `http://` and `https://` schemes; SOCKS schemes are not yet supported.
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// Maximum size in bytes of one inbound WebSocket message.
    ///
    /// `None` passes the selected backend's default message cap of 64 MiB. The cap applies to
    /// single-frame and fragmented messages. `Some(0)` is rejected. A message that exceeds this cap
    /// and fits in the frame cap fails the read with `MessageTooLarge`. This cap does not bound
    /// per-frame memory: both backends apply it after the frame payload is read. Set
    /// `max_frame_size_bytes` for that bound.
    #[serde(default)]
    pub max_message_size_bytes: Option<usize>,
    /// Maximum size in bytes of one inbound WebSocket frame payload, excluding the frame header.
    ///
    /// `None` keeps the selected backend's default of 16 MiB. `Some(0)` is rejected. Sockudo reports
    /// a frame that exceeds the cap as `FrameTooLarge`, including a fully buffered small frame.
    /// Tungstenite uses one capacity error for both limits, so every frame breach is
    /// `MessageTooLarge`. On Sockudo, a frame that exceeds this cap fails before the message cap.
    #[serde(default)]
    pub max_frame_size_bytes: Option<usize>,
}

impl Debug for WebSocketConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(WebSocketConfig))
            .field("url", &REDACTED)
            .field(
                "headers",
                &format_args!("<{} header(s)>", self.headers.len()),
            )
            .field("heartbeat_interval_secs", &self.heartbeat_interval_secs)
            .field("heartbeat_payload", &self.heartbeat_payload)
            .field("writer_capacity", &self.writer_capacity)
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .field(
                "reconnect_delay_initial_ms",
                &self.reconnect_delay_initial_ms,
            )
            .field("reconnect_delay_max_ms", &self.reconnect_delay_max_ms)
            .field("reconnect_backoff_factor", &self.reconnect_backoff_factor)
            .field("reconnect_jitter_ms", &self.reconnect_jitter_ms)
            .field("reconnect_max_attempts", &self.reconnect_max_attempts)
            .field("heartbeat_timeout_secs", &self.heartbeat_timeout_secs)
            .field("idle_timeout_ms", &self.idle_timeout_ms)
            .field("backend", &self.backend)
            .field("proxy_url", &self.proxy_url.as_ref().map(|_| REDACTED))
            .field("max_message_size_bytes", &self.max_message_size_bytes)
            .field("max_frame_size_bytes", &self.max_frame_size_bytes)
            .finish()
    }
}

impl<S: web_socket_config_builder::IsComplete> WebSocketConfigBuilder<S> {
    /// Validates and builds the [`WebSocketConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation (see [`WebSocketConfig::validate`]).
    pub fn build(self) -> NetworkConfigResult<WebSocketConfig> {
        let config = self.build_inner();
        config.validate()?;
        Ok(config)
    }
}

impl WebSocketConfig {
    /// Checks whether all WebSocket settings are valid.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The URL is empty or whitespace.
    /// - The `writer_capacity` is outside `[1, Semaphore::MAX_PERMITS]`.
    /// - Any of `heartbeat_interval_secs`, `connect_timeout_ms`, `heartbeat_timeout_secs`,
    ///   `idle_timeout_ms`, `reconnect_delay_initial_ms`, `reconnect_delay_max_ms`,
    ///   `max_message_size_bytes`, or `max_frame_size_bytes` is zero.
    /// - Both heartbeat values are set and `heartbeat_timeout_secs` does not exceed
    ///   `heartbeat_interval_secs`.
    /// - The `reconnect_backoff_factor` is outside `[1.0, 100.0]`.
    /// - The `reconnect_delay_initial_ms` exceeds `reconnect_delay_max_ms`.
    pub fn validate(&self) -> NetworkConfigResult<()> {
        let mut errors = Vec::new();
        if let Err(e) = crate::writer::validate_capacity(self.writer_capacity) {
            errors.push(e);
        }

        if self.url.trim().is_empty() {
            errors.push(NetworkConfigError::invalid("url", "must not be empty"));
        }

        if let Some(interval) = self.heartbeat_interval_secs
            && interval == 0
        {
            errors.push(NetworkConfigError::invalid(
                "heartbeat_interval_secs",
                "interval must be positive",
            ));
        }

        // A timeout at or below the send cadence tears every connection down before its first
        // reply is due, so a healthy socket would reconnect forever.
        if let (Some(interval_secs), Some(timeout_secs)) =
            (self.heartbeat_interval_secs, self.heartbeat_timeout_secs)
            && timeout_secs <= interval_secs
        {
            errors.push(NetworkConfigError::invalid(
                "heartbeat_timeout_secs",
                format!(
                    "must exceed heartbeat_interval_secs ({interval_secs}s), was {timeout_secs}s"
                ),
            ));
        }

        // `reconnect_jitter_ms` is intentionally unchecked: zero disables jitter and
        // `ExponentialBackoff::new` accepts it.
        for (field, value) in [
            ("connect_timeout_ms", self.connect_timeout_ms),
            (
                "reconnect_delay_initial_ms",
                self.reconnect_delay_initial_ms,
            ),
            ("reconnect_delay_max_ms", self.reconnect_delay_max_ms),
            ("heartbeat_timeout_secs", self.heartbeat_timeout_secs),
            ("idle_timeout_ms", self.idle_timeout_ms),
        ] {
            if let Some(value) = value
                && value == 0
            {
                errors.push(NetworkConfigError::invalid(
                    field,
                    format!("must be positive, was {value}"),
                ));
            }
        }

        for (field, value) in [
            ("max_message_size_bytes", self.max_message_size_bytes),
            ("max_frame_size_bytes", self.max_frame_size_bytes),
        ] {
            if let Some(value) = value
                && value == 0
            {
                errors.push(NetworkConfigError::invalid(
                    field,
                    format!("must be positive, was {value}"),
                ));
            }
        }

        if let Some(factor) = self.reconnect_backoff_factor
            && !BACKOFF_FACTOR_RANGE.contains(&factor)
        {
            errors.push(NetworkConfigError::invalid(
                "reconnect_backoff_factor",
                format!(
                    "must be in range [{:?}, {:?}], was {factor}",
                    BACKOFF_FACTOR_RANGE.start(),
                    BACKOFF_FACTOR_RANGE.end()
                ),
            ));
        }

        if let (Some(initial), Some(max)) =
            (self.reconnect_delay_initial_ms, self.reconnect_delay_max_ms)
            && initial > max
        {
            errors.push(NetworkConfigError::invalid(
                "reconnect_delay_initial_ms",
                format!("must not exceed reconnect_delay_max_ms ({max}), was {initial}"),
            ));
        }

        NetworkConfigError::collect(errors)
    }

    pub(crate) fn resolved_heartbeat_timeout(&self) -> Option<u64> {
        crate::heartbeat::resolve_heartbeat_timeout(
            self.heartbeat_timeout_secs,
            self.heartbeat_interval_secs,
        )
    }
}

/// Retry policy for establishing the initial handler-mode connection.
///
/// Supplied to the client builder rather than held in [`WebSocketConfig`], because it governs a
/// single invocation of `connect` and has no meaning once a client exists. Without a policy the
/// builder makes exactly one attempt.
///
/// This does not affect automatic reconnection after a connection has been established; that is
/// configured by the `reconnect_*` fields of [`WebSocketConfig`].
///
/// An attempt is retried only after `ConnectionClosed`, `ConnectionReset`, or `ClosedByPeer`; an
/// I/O error of any kind except `InvalidInput`, `InvalidData`, `Unsupported`, and
/// `PermissionDenied`; or an HTTP upgrade or proxy `CONNECT` rejection carrying status 408, 425,
/// 429, or 500 through 599. Every other transport error and rejection status returns immediately
/// without waiting for a backoff delay, however many attempts remain.
///
/// The classification is by error variant, not by cause, and the backends do not map causes to
/// variants uniformly - a TLS failure is permanent as `Tls` but follows the I/O rule where a
/// backend reports it as `Io`. A permanent failure on the first attempt is indistinguishable from
/// an exhausted ladder by the returned error alone.
#[derive(Clone, Debug)]
pub struct InitialConnectRetryPolicy {
    /// Maximum number of connection attempts, including the first attempt.
    ///
    /// A value of 1 disables retries. This is an upper bound rather than a promise: a failure
    /// classified as permanent returns before the bound is reached.
    pub max_attempts: NonZeroU32,
    /// Delay before the second connection attempt.
    pub delay_initial: Duration,
    /// Maximum delay between connection attempts.
    pub delay_max: Duration,
    /// Multiplier applied to the delay after each failed attempt.
    pub backoff_factor: f64,
    /// Maximum random jitter added to each delay, in milliseconds.
    pub jitter_ms: u64,
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::WebSocketConfig;
    use crate::error::NetworkConfigError;

    #[rstest]
    fn test_deserialize_websocket_config_rejects_unknown_field() {
        let config = json!({
            "url": "wss://example.com/ws",
            "unexpected": true,
        });

        let error = serde_json::from_value::<WebSocketConfig>(config).unwrap_err();

        assert!(error.to_string().contains("unknown field `unexpected`"));
    }

    fn valid_config() -> WebSocketConfig {
        WebSocketConfig::builder()
            .url("wss://example.com/ws".to_string())
            .build()
            .expect("baseline websocket config should be valid")
    }

    #[rstest]
    fn test_builder_accepts_valid_config() {
        let result = WebSocketConfig::builder()
            .url("wss://example.com/ws".to_string())
            .build();

        assert!(result.is_ok());
    }

    #[rstest]
    fn test_deserialize_websocket_config_defaults_inbound_size_limits() {
        let config = serde_json::from_value::<WebSocketConfig>(json!({
            "url": "wss://example.com/ws",
        }))
        .unwrap();

        assert_eq!(config.max_message_size_bytes, None);
        assert_eq!(config.max_frame_size_bytes, None);
    }

    #[rstest]
    fn test_validate_accepts_positive_inbound_size_limits() {
        let mut config = valid_config();
        config.max_message_size_bytes = Some(1);
        config.max_frame_size_bytes = Some(1);

        assert!(config.validate().is_ok());
    }

    #[rstest]
    fn test_validate_accepts_zero_jitter() {
        let mut config = valid_config();
        config.reconnect_jitter_ms = Some(0);

        assert!(config.validate().is_ok());
    }

    #[rstest]
    #[case::writer_capacity_zero(|c: &mut WebSocketConfig| c.writer_capacity = Some(0), "writer_capacity")]
    #[case::writer_capacity_excess(|c: &mut WebSocketConfig| c.writer_capacity = Some(usize::MAX), "writer_capacity")]
    #[case::empty_url(|c: &mut WebSocketConfig| c.url = String::new(), "url")]
    #[case::heartbeat_interval(|c: &mut WebSocketConfig| c.heartbeat_interval_secs = Some(0), "heartbeat_interval_secs")]
    #[case::heartbeat_timeout_below_interval(|c: &mut WebSocketConfig| { c.heartbeat_interval_secs = Some(30); c.heartbeat_timeout_secs = Some(30); }, "heartbeat_timeout_secs")]
    #[case::connect_timeout(|c: &mut WebSocketConfig| c.connect_timeout_ms = Some(0), "connect_timeout_ms")]
    #[case::reconnect_delay_initial(|c: &mut WebSocketConfig| c.reconnect_delay_initial_ms = Some(0), "reconnect_delay_initial_ms")]
    #[case::reconnect_delay_max(|c: &mut WebSocketConfig| c.reconnect_delay_max_ms = Some(0), "reconnect_delay_max_ms")]
    #[case::heartbeat_timeout_zero(|c: &mut WebSocketConfig| c.heartbeat_timeout_secs = Some(0), "heartbeat_timeout_secs")]
    #[case::idle_timeout(|c: &mut WebSocketConfig| c.idle_timeout_ms = Some(0), "idle_timeout_ms")]
    #[case::message_size(|c: &mut WebSocketConfig| c.max_message_size_bytes = Some(0), "max_message_size_bytes")]
    #[case::frame_size(|c: &mut WebSocketConfig| c.max_frame_size_bytes = Some(0), "max_frame_size_bytes")]
    fn test_validate_rejects_invalid_field(
        #[case] mutate: fn(&mut WebSocketConfig),
        #[case] expected_field: &str,
    ) {
        let mut config = valid_config();
        mutate(&mut config);

        let err = config
            .validate()
            .expect_err("invalid value should be rejected");

        assert!(
            matches!(err, NetworkConfigError::Invalid { field, .. } if field == expected_field)
        );
    }

    #[rstest]
    #[case::too_small(0.5)]
    #[case::too_large(100.1)]
    #[case::nan(f64::NAN)]
    #[case::infinite(f64::INFINITY)]
    fn test_validate_rejects_invalid_backoff_factor(#[case] factor: f64) {
        let mut config = valid_config();
        config.reconnect_backoff_factor = Some(factor);

        let err = config
            .validate()
            .expect_err("invalid backoff factor should be rejected");

        assert!(matches!(
            err,
            NetworkConfigError::Invalid { field, reason }
                if field == "reconnect_backoff_factor"
                    && reason == format!("must be in range [1.0, 100.0], was {factor}")
        ));
    }

    #[rstest]
    fn test_validate_rejects_delay_initial_exceeding_max() {
        let mut config = valid_config();
        config.reconnect_delay_initial_ms = Some(5_000);
        config.reconnect_delay_max_ms = Some(1_000);

        let err = config
            .validate()
            .expect_err("initial delay above max should be rejected");

        assert!(
            matches!(err, NetworkConfigError::Invalid { field, .. } if field == "reconnect_delay_initial_ms")
        );
    }

    #[rstest]
    fn test_validate_collects_multiple_errors() {
        let mut config = valid_config();
        config.url = String::new();
        config.connect_timeout_ms = Some(0);

        let err = config.validate().expect_err("multiple invalid fields");

        match err {
            NetworkConfigError::Multiple { errors } => assert_eq!(errors.len(), 2),
            other @ NetworkConfigError::Invalid { .. } => {
                panic!("expected Multiple, was {other:?}")
            }
        }
    }

    #[rstest]
    #[case::derived(Some(30), None, Some(90))]
    #[case::explicit_wins(Some(30), Some(45), Some(45))]
    fn test_resolve_timeout_from_websocket_heartbeat(
        #[case] interval_secs: Option<u64>,
        #[case] timeout_secs: Option<u64>,
        #[case] expected: Option<u64>,
    ) {
        let mut config = valid_config();
        config.heartbeat_interval_secs = interval_secs;
        config.heartbeat_timeout_secs = timeout_secs;

        assert_eq!(config.resolved_heartbeat_timeout(), expected);
    }

    #[rstest]
    fn test_debug_redacts_endpoint_and_proxy_credentials() {
        const ENDPOINT_PATH_SECRET: &str = "unique-endpoint-path-secret";
        const ENDPOINT_QUERY_SECRET: &str = "unique-endpoint-query-secret";
        const PROXY_SECRET: &str = "unique-proxy-secret";
        let mut config = valid_config();
        config.url =
            format!("wss://rpc.example.com/{ENDPOINT_PATH_SECRET}?api_key={ENDPOINT_QUERY_SECRET}");
        config.proxy_url = Some(format!(
            "http://proxytest:{PROXY_SECRET}@proxy.example.com:8080"
        ));

        let debug = format!("{config:?}");

        assert!(debug.contains("url: \"<redacted>\""));
        assert!(debug.contains("proxy_url: Some(\"<redacted>\")"));
        assert!(!debug.contains(ENDPOINT_PATH_SECRET));
        assert!(!debug.contains(ENDPOINT_QUERY_SECRET));
        assert!(!debug.contains(PROXY_SECRET));
    }
}
