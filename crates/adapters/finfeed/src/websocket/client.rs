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

//! Per-venue WebSocket configuration, subscription intent, and session management.

use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nautilus_common::{
    live::{dst::time, sender::EventSender},
    messages::DataEvent,
};
use nautilus_core::{UnixNanos, string::secret::SecretString, time::AtomicTime};
use nautilus_model::{
    data::Data,
    identifiers::{InstrumentId, Symbol, Venue},
    instruments::BinaryOption,
};
use nautilus_network::{
    SocketState, SocketStateSink,
    backoff::ExponentialBackoff,
    http::create_standard_nautilus_headers,
    ratelimiter::{RateLimiter, quota::Quota},
    transport::{Message, TransportError},
    websocket::{HeaderProvider, TransportBackend, WebSocketClient, WebSocketConfig},
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;
use ustr::Ustr;

use super::{
    messages::{WsDataType, WsHelloAck, WsHelloRequest, WsServerMessage},
    parse::{ws_quote, ws_trade},
};
use crate::{
    common::{
        enums::Exchange,
        symbol::{VENUE_PREFIX, from_instrument_id, venue_exchange},
    },
    data::{Publication, send, terminal},
    http::{client::is_canonical_loopback, error::Error},
};

const DURATION_MAX_SECS: u64 = 86_400;
const SUBSCRIPTIONS_MAX: usize = 128;
const RECONNECT_DELAY_INITIAL_MS: u64 = 1_000;
const RECONNECT_DELAY_MAX_MS: u64 = 10_000;
const RECONNECT_BACKOFF_FACTOR: f64 = 2.0;
const RECONNECT_JITTER_MS: u64 = 200;
const RECONNECT_STABILITY_SECS: u64 = 30;

/// Production Kalshi prediction-market WebSocket endpoint.
pub const WS_KALSHI_URL: &str = "wss://ws-kalshi.prediction-markets.finfeedapi.com/";

/// Production Polymarket prediction-market WebSocket endpoint.
pub const WS_POLYMARKET_URL: &str = "wss://ws-polymarket.prediction-markets.finfeedapi.com/";

/// WebSocket endpoint and timeout controls shared across FinFeed venue connections.
///
/// Each venue uses its own WebSocket connection. Production endpoints require `wss://`;
/// plaintext `ws://` is accepted only for direct canonical loopback IP addresses without a proxy.
/// Debug output redacts both endpoint URLs.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[builder(on(SecretString, into))]
#[serde(default, deny_unknown_fields)]
pub struct FinFeedWsConfig {
    /// Kalshi WebSocket endpoint (`wss://`, or direct canonical loopback `ws://`).
    #[builder(default = FinFeedWsConfig::default().kalshi_url)]
    pub kalshi_url: SecretString,
    /// Polymarket WebSocket endpoint (`wss://`, or direct canonical loopback `ws://`).
    #[builder(default = FinFeedWsConfig::default().polymarket_url)]
    pub polymarket_url: SecretString,
    /// Timeout in `[1, 86400]` seconds applied separately to WebSocket connect, sending `hello`, and waiting for `hello` acknowledgment.
    #[builder(default = FinFeedWsConfig::default().timeout_secs)]
    pub timeout_secs: u64,
    /// Maximum quiet interval before a silent connection reconnects, in seconds, in `[1, 86400]`.
    #[builder(default = FinFeedWsConfig::default().heartbeat_timeout_secs)]
    pub heartbeat_timeout_secs: u64,
}

impl Default for FinFeedWsConfig {
    fn default() -> Self {
        Self {
            kalshi_url: WS_KALSHI_URL.into(),
            polymarket_url: WS_POLYMARKET_URL.into(),
            timeout_secs: 30,
            heartbeat_timeout_secs: 15,
        }
    }
}

impl FinFeedWsConfig {
    pub(crate) fn url(&self, exchange: Exchange) -> Option<&SecretString> {
        match exchange {
            Exchange::Kalshi => Some(&self.kalshi_url),
            Exchange::Polymarket => Some(&self.polymarket_url),
            _ => None,
        }
    }

    pub(crate) fn validate(
        &self,
        proxy_url: Option<&SecretString>,
        api_key: &SecretString,
    ) -> Result<(), Error> {
        validate_ws_url(&self.kalshi_url, proxy_url, api_key)?;
        validate_ws_url(&self.polymarket_url, proxy_url, api_key)?;

        if self.timeout_secs == 0 || self.timeout_secs > DURATION_MAX_SECS {
            return Err(Error::Validation(format!(
                "invalid FinFeed WebSocket controls: ws.timeout_secs must be in [1, {DURATION_MAX_SECS}], was {}",
                self.timeout_secs
            )));
        }

        if self.heartbeat_timeout_secs == 0 || self.heartbeat_timeout_secs > DURATION_MAX_SECS {
            return Err(Error::Validation(format!(
                "invalid FinFeed WebSocket controls: ws.heartbeat_timeout_secs must be in [1, {DURATION_MAX_SECS}], was {}",
                self.heartbeat_timeout_secs
            )));
        }

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct InstrumentFeeds {
    quotes: Option<u64>,
    trades: Option<u64>,
}

impl InstrumentFeeds {
    fn is_empty(self) -> bool {
        self.quotes.is_none() && self.trades.is_none()
    }
}

/// Persistent quote and trade WebSocket subscription intent across venues.
#[derive(Debug, Default)]
pub(crate) struct WsSubscriptions {
    instruments: BTreeMap<InstrumentId, InstrumentFeeds>,
    suspended_venues: HashMap<Exchange, u64>,
    venue_revisions: HashMap<Exchange, u64>,
    venue_sessions: HashMap<Exchange, u64>,
    subscription_gen: Arc<AtomicU64>,
}

impl WsSubscriptions {
    fn venue_revision(&self, exchange: Exchange) -> u64 {
        self.venue_revisions.get(&exchange).copied().unwrap_or(0)
    }

    fn venue_session(&self, exchange: Exchange) -> u64 {
        self.venue_sessions.get(&exchange).copied().unwrap_or(0)
    }

    fn subscription_gen(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.subscription_gen)
    }

    fn has_venue_demand(&self, exchange: Exchange) -> bool {
        let exchange_str = exchange.as_ref();
        self.instruments
            .keys()
            .any(|id| venue_exchange(id) == Some(exchange_str))
    }

    fn bump_venue(&mut self, exchange: Exchange) {
        let revision = self.venue_revisions.entry(exchange).or_insert(0);
        *revision = revision.wrapping_add(1);
        self.suspended_venues.remove(&exchange);
    }

    fn bump_venue_session(&mut self, exchange: Exchange) {
        let session = self.venue_sessions.entry(exchange).or_insert(0);
        *session = session.wrapping_add(1);
    }

    fn bump_all_venues(&mut self) {
        for exchange in [Exchange::Kalshi, Exchange::Polymarket] {
            self.bump_venue(exchange);
        }

        self.suspended_venues.clear();
    }

    pub(crate) fn subscribe(&mut self, id: InstrumentId, quotes: bool) -> anyhow::Result<bool> {
        let (exchange_id, _) = from_instrument_id(id)?;
        let exchange = exchange_id
            .as_str()
            .parse::<Exchange>()
            .map_err(|_| Error::Validation(format!("unknown exchange {exchange_id}")))?;
        anyhow::ensure!(
            matches!(exchange, Exchange::Kalshi | Exchange::Polymarket),
            "FinFeed WebSocket subscriptions are unsupported for {exchange_id}"
        );

        let exists = self.instruments.contains_key(&id);
        anyhow::ensure!(
            exists || self.instruments.len() < SUBSCRIPTIONS_MAX,
            "FinFeed subscription limit exceeded"
        );

        let suspended = self.suspended_venues.contains_key(&exchange);
        let entry = self.instruments.entry(id).or_default();
        let target = if quotes {
            &mut entry.quotes
        } else {
            &mut entry.trades
        };

        if target.is_some() && !suspended {
            return Ok(false);
        }

        if target.is_none() {
            let generation = self.subscription_gen.fetch_add(1, Ordering::AcqRel) + 1;
            *target = Some(generation);
        }

        self.bump_venue(exchange);
        Ok(true)
    }

    pub(crate) fn unsubscribe(&mut self, id: InstrumentId, quotes: bool) -> bool {
        let Some(entry) = self.instruments.get_mut(&id) else {
            return false;
        };

        let subscribed = if quotes {
            &mut entry.quotes
        } else {
            &mut entry.trades
        };

        if subscribed.is_none() {
            return false;
        }

        *subscribed = None;

        if entry.is_empty() {
            self.instruments.remove(&id);
        }

        if let Some(exchange) = venue_exchange(&id).and_then(|ex| ex.parse::<Exchange>().ok()) {
            self.bump_venue(exchange);

            if !self.has_venue_demand(exchange) {
                self.bump_venue_session(exchange);
            }
        }

        true
    }

    pub(crate) fn deactivate(&mut self, id: InstrumentId) -> bool {
        if self.instruments.remove(&id).is_some() {
            if let Some(exchange) = venue_exchange(&id).and_then(|ex| ex.parse::<Exchange>().ok()) {
                self.bump_venue(exchange);

                if !self.has_venue_demand(exchange) {
                    self.bump_venue_session(exchange);
                }
            }

            log::debug!("Deactivated FinFeed WebSocket subscriptions for {id}");
            return true;
        }

        false
    }

    pub(crate) fn restore(&mut self) {
        self.bump_all_venues();
    }

    pub(crate) fn clear(&mut self) {
        self.instruments.clear();
        self.bump_all_venues();

        for exchange in [Exchange::Kalshi, Exchange::Polymarket] {
            self.bump_venue_session(exchange);
        }
    }

    pub(crate) fn instrument_ids(&self) -> Vec<InstrumentId> {
        self.instruments.keys().copied().collect()
    }

    fn wants_quotes_at(&self, id: InstrumentId, frame_gen: u64) -> bool {
        self.instruments
            .get(&id)
            .and_then(|feeds| feeds.quotes)
            .is_some_and(|activated_gen| frame_gen >= activated_gen)
    }

    fn wants_trades_at(&self, id: InstrumentId, frame_gen: u64) -> bool {
        self.instruments
            .get(&id)
            .and_then(|feeds| feeds.trades)
            .is_some_and(|activated_gen| frame_gen >= activated_gen)
    }

    fn suspend_venue(&mut self, exchange: Exchange, revision: u64) {
        if self.venue_revision(exchange) == revision {
            self.suspended_venues.insert(exchange, revision);
        }
    }

    fn desired(&self, exchange: Exchange) -> Option<(u64, WsHelloRequest)> {
        let revision = self.venue_revision(exchange);
        if self.suspended_venues.get(&exchange) == Some(&revision) {
            return None;
        }

        let exchange_str = exchange.as_ref();
        let exchange_id = Ustr::from(exchange_str);
        let mut quotes = false;
        let mut trades = false;
        let mut market_ids = Vec::new();

        for (&id, &feeds) in &self.instruments {
            if venue_exchange(&id) != Some(exchange_str) {
                continue;
            }

            quotes |= feeds.quotes.is_some();
            trades |= feeds.trades.is_some();
            market_ids.push(Ustr::from(id.symbol.as_str()));
        }

        if market_ids.is_empty() || (!quotes && !trades) {
            return None;
        }

        let mut data_types = Vec::with_capacity(2);
        if quotes {
            data_types.push(WsDataType::Quote);
        }

        if trades {
            data_types.push(WsDataType::Trade);
        }

        market_ids.sort_unstable();
        market_ids.dedup();
        Some((
            revision,
            WsHelloRequest::new(exchange_id, data_types, market_ids),
        ))
    }
}

struct IncomingFrame {
    epoch: u64,
    frame_gen: u64,
    ts_init: UnixNanos,
    message: Message,
}

enum SessionExit {
    Stop,
    Idle { stable: bool },
    Replace,
    Reconnect { stable: bool },
}

#[expect(
    clippy::too_many_arguments,
    reason = "venue runner coordinates clock, shared state, transport config, credentials, and cancellation"
)]
pub(crate) async fn run_venue(
    clock: &'static AtomicTime,
    exchange: Exchange,
    state: Arc<Mutex<Publication>>,
    sender: EventSender<DataEvent>,
    ws_config: FinFeedWsConfig,
    proxy_url: Option<SecretString>,
    api_key: SecretString,
    mut changed: tokio::sync::watch::Receiver<u64>,
    cancellation: CancellationToken,
) {
    let mut backoff = ExponentialBackoff::new(
        Duration::from_millis(RECONNECT_DELAY_INITIAL_MS),
        Duration::from_millis(RECONNECT_DELAY_MAX_MS),
        RECONNECT_BACKOFF_FACTOR,
        RECONNECT_JITTER_MS,
        false,
    )
    .expect("FinFeed WebSocket reconnect backoff is valid");

    loop {
        let Some((revision, session_gen)) = current_session(&state, exchange) else {
            if !state.lock().session_established || cancellation.is_cancelled() {
                return;
            }

            tokio::select! {
                biased;
                () = cancellation.cancelled() => return,
                result = changed.changed() => {
                    if result.is_err() {
                        return;
                    }
                    continue;
                }
            }
        };

        let Some(url) = ws_config.url(exchange) else {
            return;
        };

        let (frame_tx, mut frame_rx) = tokio::sync::mpsc::unbounded_channel();
        let (disconnect_tx, mut disconnect_rx) = tokio::sync::mpsc::unbounded_channel();

        let transport_config = match build_transport_config(url, &ws_config, proxy_url.as_ref()) {
            Ok(config) => config,
            Err(e) => {
                log::error!("Invalid FinFeed WebSocket config for {exchange}: {e}");
                state.lock().ws.suspend_venue(exchange, revision);
                continue;
            }
        };

        let header_provider = auth_header_provider(api_key.clone());
        let attempt_cancel = cancellation.child_token();
        let connect_key = Ustr::from("connect");

        let connect_limiter = Arc::new(RateLimiter::new_with_quota(
            None,
            vec![(
                connect_key,
                Quota::per_second(NonZeroU32::new(2).expect("nonzero")).expect("valid quota"),
            )],
        ));

        let limiter_for_sink = Arc::clone(&connect_limiter);
        let frame_gen_source = state.lock().ws.subscription_gen();
        let connect_fut = WebSocketClient::epoch_builder()
            .config(transport_config)
            .header_provider(header_provider)
            .epoch_handler(Arc::new(move |epoch, message| {
                let frame_gen = frame_gen_source.load(Ordering::Acquire);
                let ts_init = clock.get_time_ns();

                let _ = frame_tx.send(IncomingFrame {
                    epoch,
                    frame_gen,
                    ts_init,
                    message,
                });
            }))
            .close_handler(Arc::new(|_| false))
            .state_sink(SocketStateSink::new(move |socket_state| {
                match socket_state {
                    SocketState::Connected => {
                        // Clamp burst below the two-key acquisition before transport tasks spawn
                        // so immediate EOF or heartbeat timeout closes cleanly before any dial.
                        limiter_for_sink.add_quota_for_key(
                            connect_key,
                            Quota::per_second(NonZeroU32::new(1).expect("nonzero"))
                                .expect("valid quota"),
                        );
                    }
                    SocketState::Disconnected => {
                        let _ = disconnect_tx.send(());
                    }
                }
            }))
            .connection_rate_limiter(connect_limiter)
            .connection_rate_keys(Arc::from([connect_key, connect_key]))
            .cancellation_token(attempt_cancel.clone())
            .connect();

        let connect_result = tokio::select! {
            biased;
            result = connect_fut => Some(result),
            () = wait_until_session_reset(&state, exchange, session_gen, &mut changed, &cancellation) => {
                attempt_cancel.cancel();
                None
            }
        };

        let Some(connect_result) = connect_result else {
            if cancellation.is_cancelled() || !state.lock().session_established {
                return;
            }

            continue;
        };

        let ws_client = match connect_result {
            Ok(ws_client) => ws_client,
            Err(e) => {
                if cancellation.is_cancelled() || !state.lock().session_established {
                    return;
                }

                let permanent = is_permanent_connect_error(&e);
                if permanent {
                    log::error!(
                        "FinFeed WebSocket connection permanently rejected for {exchange}: {}",
                        e.redacted_message()
                    );
                    state.lock().ws.suspend_venue(exchange, revision);
                    continue;
                }

                log::warn!(
                    "FinFeed WebSocket connection failed for {exchange}: {}",
                    e.redacted_message()
                );

                let delay = backoff.next_duration();
                if !wait_for_retry_delay(&state, exchange, delay, &mut changed, &cancellation).await
                {
                    return;
                }

                continue;
            }
        };

        log::info!("Connected FinFeed WebSocket for {exchange}");
        let exit = run_connected(
            exchange,
            revision,
            session_gen,
            &ws_client,
            &state,
            &sender,
            &ws_config,
            &mut frame_rx,
            &mut disconnect_rx,
            &mut changed,
            &cancellation,
        )
        .await;

        ws_client.disconnect().await;
        log::info!("Disconnected FinFeed WebSocket for {exchange}");

        match exit {
            SessionExit::Stop => return,
            SessionExit::Idle { stable } => {
                if stable {
                    backoff.reset();
                }
            }
            SessionExit::Replace => {}
            SessionExit::Reconnect { stable } => {
                if cancellation.is_cancelled() || !state.lock().session_established {
                    return;
                }

                if stable {
                    backoff.reset();
                    continue;
                }

                if current_desired(&state, exchange).is_none() {
                    continue;
                }

                let delay = backoff.next_duration();
                if !wait_for_retry_delay(&state, exchange, delay, &mut changed, &cancellation).await
                {
                    return;
                }
            }
        }
    }
}

#[derive(Default)]
struct HelloState {
    in_flight: Option<(u64, WsHelloRequest)>,
    confirmed: Option<(u64, WsHelloRequest)>,
    ack_deadline: Option<time::Instant>,
    acked_at: Option<time::Instant>,
}

impl HelloState {
    fn active_revision(&self, connect_revision: u64) -> u64 {
        self.in_flight
            .as_ref()
            .or(self.confirmed.as_ref())
            .map_or(connect_revision, |(rev, _)| *rev)
    }

    fn is_stable(&self) -> bool {
        self.acked_at
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(RECONNECT_STABILITY_SECS))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "session loop coordinates shared state, transport, and cancellation"
)]
async fn run_connected(
    exchange: Exchange,
    connect_revision: u64,
    session_gen: u64,
    ws_client: &WebSocketClient,
    state: &Arc<Mutex<Publication>>,
    sender: &EventSender<DataEvent>,
    ws_config: &FinFeedWsConfig,
    frame_rx: &mut tokio::sync::mpsc::UnboundedReceiver<IncomingFrame>,
    disconnect_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    changed: &mut tokio::sync::watch::Receiver<u64>,
    cancellation: &CancellationToken,
) -> SessionExit {
    let venue = Venue::new_checked(format!("{VENUE_PREFIX}{exchange}"))
        .expect("FinFeed exchange venue is valid");
    let timeout = Duration::from_secs(ws_config.timeout_secs);
    let epoch = ws_client.connection_epoch_atomic().load(Ordering::Acquire);
    let mut hello = HelloState::default();

    if session_was_reset(state, exchange, session_gen) {
        return if state.lock().session_established {
            SessionExit::Idle { stable: false }
        } else {
            SessionExit::Stop
        };
    }

    if let Some((latest_rev, latest)) = current_desired(state, exchange) {
        if !send_hello(
            exchange,
            ws_client,
            epoch,
            timeout,
            latest_rev,
            latest,
            &mut hello.in_flight,
            &mut hello.ack_deadline,
        )
        .await
        {
            return SessionExit::Reconnect { stable: false };
        }
    } else {
        return if state.lock().session_established {
            SessionExit::Idle { stable: false }
        } else {
            SessionExit::Stop
        };
    }

    loop {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return SessionExit::Stop,
            result = changed.changed() => {
                if result.is_err() || !state.lock().session_established {
                    return SessionExit::Stop;
                }

                if session_was_reset(state, exchange, session_gen) {
                    return SessionExit::Idle {
                        stable: hello.is_stable(),
                    };
                }

                let Some((desired_rev, desired)) = current_desired(state, exchange) else {
                    return SessionExit::Idle {
                        stable: hello.is_stable(),
                    };
                };

                // Keep at most one hello outstanding so every ack or permanent error correlates unambiguously
                if hello.in_flight.is_none() {
                    if let Some((confirmed_rev, confirmed_req)) = &mut hello.confirmed
                        && *confirmed_req == desired
                    {
                        *confirmed_rev = desired_rev;
                    } else if ws_client.is_active()
                        && !send_hello(
                            exchange,
                            ws_client,
                            epoch,
                            timeout,
                            desired_rev,
                            desired,
                            &mut hello.in_flight,
                            &mut hello.ack_deadline,
                        )
                        .await
                    {
                        return SessionExit::Reconnect {
                            stable: hello.is_stable(),
                        };
                    }
                }
            }
            () = wait_deadline(hello.ack_deadline) => {
                let expired_deadline = hello.ack_deadline;
                let queued = frame_rx.len();

                for _ in 0..queued {
                    if cancellation.is_cancelled() {
                        return SessionExit::Stop;
                    }

                    let Ok(frame) = frame_rx.try_recv() else {
                        break;
                    };

                    if let Some(exit) = process_frame(
                        exchange,
                        venue,
                        connect_revision,
                        session_gen,
                        epoch,
                        timeout,
                        ws_client,
                        state,
                        sender,
                        &mut hello,
                        frame,
                    )
                    .await
                    {
                        return exit;
                    }

                    if hello.ack_deadline != expired_deadline {
                        break;
                    }
                }

                if hello.ack_deadline != expired_deadline {
                    continue;
                }

                log::warn!("FinFeed WebSocket hello acknowledgment timed out for {exchange}");
                return SessionExit::Reconnect { stable: false };
            }
            frame = frame_rx.recv() => {
                let Some(frame) = frame else {
                    return SessionExit::Reconnect {
                        stable: hello.is_stable(),
                    };
                };

                if let Some(exit) = process_frame(
                    exchange,
                    venue,
                    connect_revision,
                    session_gen,
                    epoch,
                    timeout,
                    ws_client,
                    state,
                    sender,
                    &mut hello,
                    frame,
                )
                .await
                {
                    return exit;
                }
            }
            _ = disconnect_rx.recv() => {
                while let Ok(frame) = frame_rx.try_recv() {
                    if cancellation.is_cancelled() {
                        return SessionExit::Stop;
                    }

                    if let Some(exit) = process_frame(
                        exchange,
                        venue,
                        connect_revision,
                        session_gen,
                        epoch,
                        timeout,
                        ws_client,
                        state,
                        sender,
                        &mut hello,
                        frame,
                    )
                    .await
                    {
                        return exit;
                    }
                }

                return SessionExit::Reconnect {
                    stable: hello.is_stable(),
                };
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "frame handler updates correlated hello state and publishes validated ticks"
)]
async fn process_frame(
    exchange: Exchange,
    venue: Venue,
    connect_revision: u64,
    session_gen: u64,
    epoch: u64,
    timeout: Duration,
    ws_client: &WebSocketClient,
    state: &Arc<Mutex<Publication>>,
    sender: &EventSender<DataEvent>,
    hello: &mut HelloState,
    frame: IncomingFrame,
) -> Option<SessionExit> {
    if frame.epoch != epoch {
        return None;
    }

    let Message::Text(text) = frame.message else {
        return None;
    };

    match WsServerMessage::from_slice(text.as_ref()) {
        Ok(WsServerMessage::Hello(ack)) => {
            if hello
                .in_flight
                .as_ref()
                .is_some_and(|(_, expected)| hello_ack_matches(&ack, expected))
            {
                hello.confirmed = hello.in_flight.take();
                hello.ack_deadline = None;
                hello.acked_at.get_or_insert_with(time::Instant::now);
                log::debug!(
                    "FinFeed WebSocket hello acknowledged for {exchange}, data_types={:?}, markets={}",
                    ack.subscribe_data_type,
                    ack.subscribe_filter_market_id.len(),
                );

                if session_was_reset(state, exchange, session_gen) {
                    return Some(SessionExit::Idle {
                        stable: hello.is_stable(),
                    });
                }

                let Some((desired_rev, desired)) = current_desired(state, exchange) else {
                    return Some(SessionExit::Idle {
                        stable: hello.is_stable(),
                    });
                };

                if let Some((confirmed_rev, confirmed_req)) = &mut hello.confirmed
                    && *confirmed_req == desired
                {
                    *confirmed_rev = desired_rev;
                } else if ws_client.is_active()
                    && !send_hello(
                        exchange,
                        ws_client,
                        epoch,
                        timeout,
                        desired_rev,
                        desired,
                        &mut hello.in_flight,
                        &mut hello.ack_deadline,
                    )
                    .await
                {
                    return Some(SessionExit::Reconnect {
                        stable: hello.is_stable(),
                    });
                }
            } else {
                log::debug!("Ignoring stale FinFeed WebSocket hello acknowledgment for {exchange}");
            }
        }
        Ok(WsServerMessage::Heartbeat) => {}
        Ok(WsServerMessage::Reconnect(info)) => {
            log::info!(
                "FinFeed WebSocket requested reconnect for {exchange}, within_seconds={:?}",
                info.within_seconds,
            );
            return Some(SessionExit::Reconnect {
                stable: hello.is_stable(),
            });
        }
        Ok(WsServerMessage::Error(error)) => {
            let permanent = error.is_permanent();
            let failed_rev = hello.active_revision(connect_revision);

            if permanent {
                log::error!(
                    "FinFeed WebSocket error for {exchange}, error_code={}, permanent=true",
                    error.classification(),
                );
                state.lock().ws.suspend_venue(exchange, failed_rev);

                return Some(if current_desired(state, exchange).is_none() {
                    SessionExit::Idle { stable: false }
                } else {
                    SessionExit::Replace
                });
            }

            log::warn!(
                "FinFeed WebSocket transient error for {exchange}, error_code={}",
                error.classification(),
            );

            return Some(SessionExit::Reconnect {
                stable: hello.is_stable(),
            });
        }
        Ok(WsServerMessage::Quote(quote)) => {
            if publish_tick(
                exchange,
                venue,
                quote.exchange_id.as_str(),
                quote.market_id.as_str(),
                "quote",
                frame.ts_init,
                state,
                sender,
                |ws, id| ws.wants_quotes_at(id, frame.frame_gen),
                |instrument, ts_init| ws_quote(&quote, instrument, ts_init).map(Data::Quote),
            ) {
                return Some(SessionExit::Stop);
            }
        }
        Ok(WsServerMessage::Trade(trade)) => {
            if publish_tick(
                exchange,
                venue,
                trade.exchange_id.as_str(),
                trade.market_id.as_str(),
                "trade",
                frame.ts_init,
                state,
                sender,
                |ws, id| ws.wants_trades_at(id, frame.frame_gen),
                |instrument, ts_init| ws_trade(&trade, instrument, ts_init).map(Data::Trade),
            ) {
                return Some(SessionExit::Stop);
            }
        }
        Err(_) => {
            log::warn!("Invalid FinFeed WebSocket frame for {exchange}");
        }
    }

    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "hello dispatch updates correlated pending state and deadline"
)]
async fn send_hello(
    exchange: Exchange,
    ws_client: &WebSocketClient,
    epoch: u64,
    timeout: Duration,
    revision: u64,
    desired: WsHelloRequest,
    sent_hello: &mut Option<(u64, WsHelloRequest)>,
    ack_deadline: &mut Option<time::Instant>,
) -> bool {
    let payload = serde_json::to_string(&desired).expect("hello serialization is infallible");
    let result = time::timeout(
        timeout,
        ws_client.send_text_on_connection(payload, None, epoch),
    )
    .await;

    match result {
        Ok(Ok(())) => {
            *sent_hello = Some((revision, desired));
            *ack_deadline = Some(time::Instant::now() + timeout);
            true
        }
        Ok(Err(e)) => {
            log::warn!("Failed to send FinFeed WebSocket hello for {exchange}: {e}");
            *ack_deadline = None;
            false
        }
        Err(_) => {
            log::warn!("Timed out sending FinFeed WebSocket hello for {exchange}");
            *ack_deadline = None;
            false
        }
    }
}

fn hello_ack_matches(ack: &WsHelloAck, expected: &WsHelloRequest) -> bool {
    let mut ack_types = ack.subscribe_data_type.clone();
    ack_types.sort_unstable();
    ack_types.dedup();

    if ack_types != expected.subscribe_data_type {
        return false;
    }

    let mut ack_exchanges = ack.subscribe_filter_exchange_id.clone();
    ack_exchanges.sort_unstable();
    ack_exchanges.dedup();

    if ack_exchanges != expected.subscribe_filter_exchange_id {
        return false;
    }

    let mut ack_markets = ack.subscribe_filter_market_id.clone();
    ack_markets.sort_unstable();
    ack_markets.dedup();
    ack_markets == expected.subscribe_filter_market_id
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared tick lookup, checked parsing, and publication gate for quotes and trades"
)]
fn publish_tick(
    exchange: Exchange,
    venue: Venue,
    exchange_id: &str,
    market_id: &str,
    label: &str,
    ts_init: UnixNanos,
    state: &Arc<Mutex<Publication>>,
    sender: &EventSender<DataEvent>,
    wants: impl FnOnce(&WsSubscriptions, InstrumentId) -> bool,
    parse: impl FnOnce(&BinaryOption, UnixNanos) -> anyhow::Result<Data>,
) -> bool {
    enum Outcome {
        Skip,
        Sent,
        ParseError(anyhow::Error),
        SendError(anyhow::Error),
    }

    if exchange_id != exchange.as_ref() {
        log::warn!("FinFeed WebSocket {label} exchange mismatch for {exchange}");
        return false;
    }

    if matches!(market_id, "." | "..") {
        log::warn!("Invalid FinFeed WebSocket {label} market ID for {exchange}");
        return false;
    }

    let Ok(symbol) = Symbol::new_checked(market_id) else {
        log::warn!("Invalid FinFeed WebSocket {label} market ID for {exchange}");
        return false;
    };

    let id = InstrumentId::new(symbol, venue);

    // Hold the publication lock across eligibility, parse, and non-blocking enqueue so
    // unsubscribe and terminal definition updates strictly order after any emitted tick.
    let outcome = {
        let state = state.lock();
        if !state.session_established || !wants(&state.ws, id) {
            Outcome::Skip
        } else if let Some(instrument) = state.instruments.get(&id) {
            if terminal(instrument) {
                Outcome::Skip
            } else {
                match parse(instrument, ts_init) {
                    Ok(data) => match send(sender, DataEvent::Data(data)) {
                        Ok(()) => Outcome::Sent,
                        Err(e) => Outcome::SendError(e),
                    },
                    Err(e) => Outcome::ParseError(e),
                }
            }
        } else {
            Outcome::Skip
        }
    };

    match outcome {
        Outcome::Skip | Outcome::Sent => false,
        Outcome::ParseError(e) => {
            log::warn!("Invalid FinFeed WebSocket {label} omitted for {id}: {e}");
            false
        }
        Outcome::SendError(e) => {
            log::error!("FinFeed WebSocket {label} publication failed: {e}");
            true
        }
    }
}

async fn wait_for_retry_delay(
    state: &Arc<Mutex<Publication>>,
    exchange: Exchange,
    delay: Duration,
    changed: &mut tokio::sync::watch::Receiver<u64>,
    cancellation: &CancellationToken,
) -> bool {
    let deadline = time::Instant::now() + delay;

    loop {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return false,
            () = time::sleep_until(deadline) => return true,
            result = changed.changed() => {
                if result.is_err() || !state.lock().session_established {
                    return false;
                }

                if current_desired(state, exchange).is_none() {
                    return true;
                }
            }
        }
    }
}

async fn wait_until_session_reset(
    state: &Arc<Mutex<Publication>>,
    exchange: Exchange,
    session_gen: u64,
    changed: &mut tokio::sync::watch::Receiver<u64>,
    cancellation: &CancellationToken,
) {
    loop {
        if cancellation.is_cancelled()
            || session_was_reset(state, exchange, session_gen)
            || current_desired(state, exchange).is_none()
        {
            return;
        }

        tokio::select! {
            biased;
            () = cancellation.cancelled() => return,
            result = changed.changed() => {
                if result.is_err() {
                    return;
                }
            }
        }
    }
}

fn current_session(state: &Arc<Mutex<Publication>>, exchange: Exchange) -> Option<(u64, u64)> {
    let state = state.lock();
    if !state.session_established {
        return None;
    }

    let (revision, _) = state.ws.desired(exchange)?;
    Some((revision, state.ws.venue_session(exchange)))
}

fn session_was_reset(
    state: &Arc<Mutex<Publication>>,
    exchange: Exchange,
    session_gen: u64,
) -> bool {
    let state = state.lock();
    !state.session_established || state.ws.venue_session(exchange) != session_gen
}

fn current_desired(
    state: &Arc<Mutex<Publication>>,
    exchange: Exchange,
) -> Option<(u64, WsHelloRequest)> {
    let state = state.lock();
    if !state.session_established {
        return None;
    }

    state.ws.desired(exchange)
}

fn build_transport_config(
    url: &SecretString,
    ws_config: &FinFeedWsConfig,
    proxy_url: Option<&SecretString>,
) -> anyhow::Result<WebSocketConfig> {
    let mut headers = create_standard_nautilus_headers();
    headers.push(("X-Referrer".to_owned(), "nautilus".to_owned()));

    #[cfg(all(feature = "simulation", madsim))]
    let backend = TransportBackend::Tungstenite;
    #[cfg(not(all(feature = "simulation", madsim)))]
    let backend = TransportBackend::default();

    let config = WebSocketConfig::builder()
        .url(url.expose_secret().to_owned())
        .headers(headers)
        .connect_timeout_ms(ws_config.timeout_secs * 1_000)
        .heartbeat_timeout_secs(ws_config.heartbeat_timeout_secs)
        .reconnect_delay_initial_ms(RECONNECT_DELAY_INITIAL_MS)
        .reconnect_delay_max_ms(RECONNECT_DELAY_MAX_MS)
        .reconnect_backoff_factor(RECONNECT_BACKOFF_FACTOR)
        .reconnect_jitter_ms(RECONNECT_JITTER_MS)
        .maybe_proxy_url(proxy_url.map(|p| p.expose_secret().to_owned()))
        .backend(backend)
        .build()?;
    Ok(config)
}

fn auth_header_provider(api_key: SecretString) -> HeaderProvider {
    Arc::new(move || Ok(vec![("Authorization".to_owned(), api_key.clone())]))
}

fn is_permanent_connect_error(error: &TransportError) -> bool {
    matches!(
        error,
        TransportError::UpgradeRejected(status) | TransportError::ProxyConnectRejected(status)
            if !matches!(status, 408 | 425 | 429 | 500..=599)
    ) || matches!(error, TransportError::InvalidUrl(_))
}

fn validate_ws_url(
    endpoint: &SecretString,
    proxy_url: Option<&SecretString>,
    api_key: &SecretString,
) -> Result<(), Error> {
    let url = Url::parse(endpoint.expose_secret())
        .map_err(|_| Error::Validation("invalid WebSocket URL".into()))?;

    let valid_scheme = url.scheme() == "wss"
        || (url.scheme() == "ws"
            && proxy_url.is_none()
            && is_canonical_loopback(endpoint.expose_secret(), &url));

    if !valid_scheme
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || endpoint.expose_secret().contains(api_key.expose_secret())
    {
        return Err(Error::Validation(
            "WebSocket URL must use WSS unless connecting directly to a canonical loopback IP without credentials, query, or fragment"
                .into(),
        ));
    }

    Ok(())
}

async fn wait_deadline(deadline: Option<time::Instant>) {
    if let Some(deadline) = deadline {
        time::sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn ws_config_validation_enforces_scheme_loopback_and_bounds() {
        let key = SecretString::from("test-api-key");
        let valid = FinFeedWsConfig::default();
        assert!(valid.validate(None, &key).is_ok());

        let loopback = FinFeedWsConfig {
            kalshi_url: "ws://127.0.0.1:9001/".into(),
            polymarket_url: "ws://[::1]:9002/".into(),
            ..Default::default()
        };

        assert!(loopback.validate(None, &key).is_ok());

        let proxy = SecretString::from("http://127.0.0.1:8080");
        assert!(loopback.validate(Some(&proxy), &key).is_err());

        for bad_url in [
            "ws://example.com/",
            "ws://localhost:9001/",
            "https://ws-kalshi.prediction-markets.finfeedapi.com/",
            "wss://user:pass@ws-kalshi.prediction-markets.finfeedapi.com/",
            "wss://ws-kalshi.prediction-markets.finfeedapi.com/?apikey=test-api-key",
            "wss://ws-kalshi.prediction-markets.finfeedapi.com/#frag",
            "wss://ws-kalshi.prediction-markets.finfeedapi.com/test-api-key",
        ] {
            let bad = FinFeedWsConfig {
                kalshi_url: bad_url.into(),
                ..Default::default()
            };

            assert!(
                bad.validate(None, &key).is_err(),
                "expected failure for {bad_url}"
            );
        }

        for timeout in [0, DURATION_MAX_SECS + 1] {
            let bad = FinFeedWsConfig {
                timeout_secs: timeout,
                ..Default::default()
            };

            assert!(bad.validate(None, &key).is_err());

            let bad_hb = FinFeedWsConfig {
                heartbeat_timeout_secs: timeout,
                ..Default::default()
            };

            assert!(bad_hb.validate(None, &key).is_err());
        }
    }

    #[rstest]
    fn ws_subscriptions_separate_venues_and_filter_feeds_independently() {
        let mut subs = WsSubscriptions::default();
        let poly_a = InstrumentId::from("A_YES.FINFEED_POLYMARKET");
        let poly_b = InstrumentId::from("B_NO.FINFEED_POLYMARKET");
        let kalshi_c = InstrumentId::from("C_YES.FINFEED_KALSHI");

        assert!(subs.subscribe(poly_a, true).unwrap());
        assert!(!subs.subscribe(poly_a, true).unwrap());
        assert!(subs.subscribe(poly_b, false).unwrap());
        assert!(subs.subscribe(kalshi_c, true).unwrap());

        let current_gen = subs.subscription_gen().load(Ordering::Acquire);
        assert!(subs.wants_quotes_at(poly_a, current_gen));
        assert!(!subs.wants_trades_at(poly_a, current_gen));
        assert!(!subs.wants_quotes_at(poly_b, current_gen));
        assert!(subs.wants_trades_at(poly_b, current_gen));
        assert!(subs.wants_quotes_at(kalshi_c, current_gen));

        let (_, poly_hello) = subs.desired(Exchange::Polymarket).unwrap();
        assert_eq!(
            poly_hello,
            WsHelloRequest::new(
                Ustr::from("POLYMARKET"),
                vec![WsDataType::Quote, WsDataType::Trade],
                vec![Ustr::from("A_YES"), Ustr::from("B_NO")],
            )
        );

        let (_, kalshi_hello) = subs.desired(Exchange::Kalshi).unwrap();
        assert_eq!(
            kalshi_hello,
            WsHelloRequest::new(
                Ustr::from("KALSHI"),
                vec![WsDataType::Quote],
                vec![Ustr::from("C_YES")],
            )
        );

        assert!(subs.unsubscribe(poly_b, false));
        let (_, poly_hello) = subs.desired(Exchange::Polymarket).unwrap();
        assert_eq!(poly_hello.subscribe_data_type, vec![WsDataType::Quote]);
        assert_eq!(
            poly_hello.subscribe_filter_market_id,
            vec![Ustr::from("A_YES")]
        );

        assert!(subs.deactivate(kalshi_c));
        assert!(subs.desired(Exchange::Kalshi).is_none());
    }

    #[rstest]
    fn ws_subscriptions_enforce_limit_and_supported_exchanges() {
        let mut subs = WsSubscriptions::default();

        let unsupported = InstrumentId::from("MKT_YES.FINFEED_MYRIAD");
        assert_eq!(
            subs.subscribe(unsupported, true).unwrap_err().to_string(),
            "FinFeed WebSocket subscriptions are unsupported for MYRIAD"
        );

        let mut last = InstrumentId::from("M0_YES.FINFEED_POLYMARKET");
        for idx in 0..SUBSCRIPTIONS_MAX {
            last = InstrumentId::from(format!("M{idx}_YES.FINFEED_POLYMARKET").as_str());
            assert!(subs.subscribe(last, true).unwrap());
        }

        // Adding the other feed on an already-subscribed instrument still succeeds at the cap
        assert!(subs.subscribe(last, false).unwrap());

        let overflow = InstrumentId::from("OVERFLOW_YES.FINFEED_POLYMARKET");
        assert_eq!(
            subs.subscribe(overflow, true).unwrap_err().to_string(),
            "FinFeed subscription limit exceeded"
        );
    }

    #[rstest]
    fn ws_subscriptions_isolate_suspension_per_venue() {
        let mut subs = WsSubscriptions::default();
        let poly_a = InstrumentId::from("A_YES.FINFEED_POLYMARKET");
        let poly_b = InstrumentId::from("B_YES.FINFEED_POLYMARKET");
        let kalshi_a = InstrumentId::from("K_YES.FINFEED_KALSHI");

        assert!(subs.subscribe(poly_a, true).unwrap());
        assert!(subs.subscribe(kalshi_a, true).unwrap());

        let (kalshi_rev, _) = subs.desired(Exchange::Kalshi).unwrap();
        subs.suspend_venue(Exchange::Kalshi, kalshi_rev);
        assert!(subs.desired(Exchange::Kalshi).is_none());

        // Polymarket subscription churn must not unsuspend Kalshi
        assert!(subs.subscribe(poly_b, false).unwrap());
        assert!(subs.unsubscribe(poly_a, true));
        assert!(subs.deactivate(poly_b));
        assert!(subs.desired(Exchange::Kalshi).is_none());

        // Changing Kalshi's own subscription clears only Kalshi's suspension
        assert!(subs.subscribe(kalshi_a, false).unwrap());
        assert!(subs.desired(Exchange::Kalshi).is_some());
    }

    #[rstest]
    #[case(301, true)]
    #[case(302, true)]
    #[case(401, true)]
    #[case(403, true)]
    #[case(407, true)]
    #[case(408, false)]
    #[case(425, false)]
    #[case(429, false)]
    #[case(500, false)]
    #[case(503, false)]
    fn connect_error_classifier_only_retries_transient_statuses(
        #[case] status: u16,
        #[case] permanent: bool,
    ) {
        assert_eq!(
            is_permanent_connect_error(&TransportError::UpgradeRejected(status)),
            permanent
        );
        assert_eq!(
            is_permanent_connect_error(&TransportError::ProxyConnectRejected(status)),
            permanent
        );
    }

    #[rstest]
    fn ws_subscriptions_track_zero_demand_sessions_and_activation_generations() {
        let mut subs = WsSubscriptions::default();
        let poly_a = InstrumentId::from("A_YES.FINFEED_POLYMARKET");
        let poly_b = InstrumentId::from("B_NO.FINFEED_POLYMARKET");
        let gen_counter = subs.subscription_gen();

        let initial_session = subs.venue_session(Exchange::Polymarket);
        assert!(subs.subscribe(poly_a, true).unwrap());
        let after_a_quotes = gen_counter.load(Ordering::Acquire);
        assert!(subs.subscribe(poly_b, false).unwrap());
        let before_a_trades = gen_counter.load(Ordering::Acquire);

        // Frame queued for A trades before A subscribed to trades must be rejected even after subscribe
        assert!(subs.subscribe(poly_a, false).unwrap());
        let after_a_trades = gen_counter.load(Ordering::Acquire);
        assert!(!subs.wants_trades_at(poly_a, before_a_trades));
        assert!(subs.wants_trades_at(poly_a, after_a_trades));
        assert!(subs.wants_quotes_at(poly_a, after_a_quotes));
        assert!(subs.wants_quotes_at(poly_a, after_a_trades));

        // Unsubscribing and immediately resubscribing advances activation generation
        assert!(subs.unsubscribe(poly_a, false));
        assert!(!subs.wants_trades_at(poly_a, after_a_trades));
        assert!(subs.subscribe(poly_a, false).unwrap());
        assert!(!subs.wants_trades_at(poly_a, after_a_trades));
        assert!(subs.wants_trades_at(poly_a, gen_counter.load(Ordering::Acquire)));

        // Non-empty unsubscribe keeps venue_session unchanged; final unsubscribe bumps it
        assert_eq!(subs.venue_session(Exchange::Polymarket), initial_session);
        assert!(subs.unsubscribe(poly_a, true));
        assert!(subs.unsubscribe(poly_a, false));
        assert_eq!(subs.venue_session(Exchange::Polymarket), initial_session);
        assert!(subs.unsubscribe(poly_b, false));
        assert_eq!(
            subs.venue_session(Exchange::Polymarket),
            initial_session + 1
        );

        // Immediate resubscribe preserves the bumped session generation
        assert!(subs.subscribe(poly_a, true).unwrap());
        assert_eq!(
            subs.venue_session(Exchange::Polymarket),
            initial_session + 1
        );
    }

    #[rstest]
    fn publish_tick_rejects_pre_activation_frame_and_preserves_ingress_ts_init() {
        use rust_decimal::Decimal;

        use super::super::messages::WsTrade;
        use crate::http::{models::Market, parse::parse_instrument};

        let market: Market =
            serde_json::from_str(include_str!("../../test_data/polymarket-market.json")).unwrap();
        let instrument = parse_instrument(&market, UnixNanos::default()).unwrap();
        let id = instrument.id;
        let venue = Venue::new_checked("FINFEED_POLYMARKET").unwrap();

        let state = Arc::new(Mutex::new(Publication::default()));

        {
            let mut guard = state.lock();
            guard.session_established = true;
            guard.instruments.insert(id, instrument);
            assert!(guard.ws.subscribe(id, true).unwrap());
        }

        let gen_counter = state.lock().ws.subscription_gen();
        let pre_activation_gen = gen_counter.load(Ordering::Acquire);
        let pre_activation_ts = UnixNanos::from(1_800_000_000_000_000_100);

        // Activate trades after the pre-activation frame was already stamped at ingress
        assert!(state.lock().ws.subscribe(id, false).unwrap());
        let post_activation_gen = gen_counter.load(Ordering::Acquire);
        let post_activation_ts = UnixNanos::from(1_800_000_000_000_000_200);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender = EventSender::from(tx);

        let pre_trade = WsTrade {
            id: "pre-activation".into(),
            exchange_id: Ustr::from("POLYMARKET"),
            market_id: Ustr::from("TEST-OUTCOME_NO"),
            price: Decimal::new(40, 2),
            quantity: Decimal::new(5, 0),
            outcome: None,
            side: None,
            timestamp: "2026-10-11T00:06:00Z".parse().unwrap(),
            time_finfeed: None,
        };

        assert!(!publish_tick(
            Exchange::Polymarket,
            venue,
            pre_trade.exchange_id.as_str(),
            pre_trade.market_id.as_str(),
            "trade",
            pre_activation_ts,
            &state,
            &sender,
            |ws, target| ws.wants_trades_at(target, pre_activation_gen),
            |inst, ts_init| ws_trade(&pre_trade, inst, ts_init).map(Data::Trade),
        ));
        assert!(
            rx.try_recv().is_err(),
            "pre-activation frame must be rejected"
        );

        let post_trade = WsTrade {
            id: "post-activation".into(),
            ..pre_trade
        };

        assert!(!publish_tick(
            Exchange::Polymarket,
            venue,
            post_trade.exchange_id.as_str(),
            post_trade.market_id.as_str(),
            "trade",
            post_activation_ts,
            &state,
            &sender,
            |ws, target| ws.wants_trades_at(target, post_activation_gen),
            |inst, ts_init| ws_trade(&post_trade, inst, ts_init).map(Data::Trade),
        ));

        let DataEvent::Data(Data::Trade(tick)) = rx.try_recv().unwrap() else {
            panic!("expected post-activation trade");
        };

        assert_eq!(tick.trade_id.as_str(), "post-activation");
        assert_eq!(tick.ts_init, post_activation_ts);
    }
}
