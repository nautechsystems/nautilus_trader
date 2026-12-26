// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Portfolio Margin listen-key and private WebSocket lifecycle.

use std::{
    fmt::Debug,
    future::Future,
    hash::{DefaultHasher, Hash, Hasher},
    pin::Pin,
    time::Duration,
};

use ahash::AHashSet;
use futures_util::{FutureExt, StreamExt};
use nautilus_common::cache::fifo::FifoCache;
use nautilus_core::string::secret::SecretString;
use nautilus_network::{
    Message, TransportError,
    backoff::ExponentialBackoff,
    dst::time::{Instant, sleep, sleep_until, timeout},
    websocket::{MessageReader, WebSocketClient, WebSocketConfig},
};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::messages::{BinancePapiEvent, BinancePapiFuturesUnit, BinancePapiTradeKey};
use crate::{
    common::{
        consts::{BINANCE_INVALID_LISTEN_KEY_CODE, BINANCE_WS_HEARTBEAT_SECS},
        enums::BinanceProductType,
        http::sha256,
    },
    papi::http::{BinancePapiHttpError, BinancePapiHttpResult, BinanceRawPapiHttpClient},
};

const STREAM_URL: &str = "wss://fstream.binance.com/pm";
const RENEW_INTERVAL: Duration = Duration::from_secs(45 * 60);
const ROLLOVER_INTERVAL: Duration = Duration::from_secs(23 * 3600 + 55 * 60);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(3 * BINANCE_WS_HEARTBEAT_SECS);
const LISTEN_KEY_TIMEOUT: Duration = Duration::from_secs(10);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);
const RECOVERY_EVENTS_CAPACITY: usize = 8192;
const RECENT_EVENTS_CAPACITY: usize = 8192;

/// Reason the private stream requires reconciliation before it can resume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinancePapiStreamGap {
    /// Starting a stream.
    Starting,
    /// Stop requested by the owner.
    Stopped,
    /// Socket connection failed, closed, or stopped receiving frames.
    Transport,
    /// Binance reported that the listen key expired or no longer exists.
    ListenKeyExpired,
    /// Listen-key acquisition or renewal failed.
    ListenKeyRequestFailed,
    /// Scheduled socket replacement before Binance's connection limit.
    Rollover,
    /// An event did not match the expected wire schema.
    InvalidEvent,
    /// The consumer failed to fetch or reconcile the required state.
    RecoveryFailed,
    /// The stream reached its maximum number of pending recovery updates.
    RecoveryBufferFull,
    /// The consumer failed to apply an event.
    ApplyFailed,
}

/// An event and its receive-side provenance.
///
/// The generation identifies the originating socket. Local receive time identifies events
/// buffered before an observation began. REST and WebSocket have no common cursor, so the
/// consumer uses venue evidence to determine which events a snapshot covers.
#[derive(Debug)]
pub struct BinancePapiStreamUpdate {
    /// Monotonically increasing socket generation in this session.
    pub generation: u64,
    /// Local monotonic time when the session decoded the frame.
    pub received_at: Instant,
    /// Decoded Portfolio Margin event.
    pub event: BinancePapiEvent,
    key: ReplayKey,
}

/// Pending updates returned when the recovery buffer reaches capacity.
///
/// The session closes readiness and exits. The owner retains these updates as evidence for
/// recovery, which must also account for activity during the resulting stream gap.
#[derive(thiserror::Error)]
#[error("PAPI recovery buffer reached capacity")]
pub struct BinancePapiRecoveryBufferFull {
    /// Previously received updates in receive order.
    pub updates: Vec<BinancePapiStreamUpdate>,
}

impl Debug for BinancePapiRecoveryBufferFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BinancePapiRecoveryBufferFull))
            .field("updates_len", &self.updates.len())
            .finish()
    }
}

/// Account and execution owner boundary for a Portfolio Margin private stream.
///
/// Callbacks run serially in the session task. The owner manages admission and reconciles
/// authoritative account and execution state. Binance provides no replay cursor.
pub trait BinancePapiStreamConsumer: Send {
    /// Observations staged for reconciliation.
    type Recovery: Send;

    /// Closes readiness after a stream gap or shutdown.
    fn invalidate(&mut self, gap: BinancePapiStreamGap);

    /// Fetches staged observations for reconciliation.
    ///
    /// The session cancels the fetch after 60 seconds or on a stream gap. A timeout or failed
    /// fetch requests recovery again with the buffered updates still available.
    fn recover(&mut self) -> impl Future<Output = anyhow::Result<Self::Recovery>> + Send;

    /// Reconciles staged REST observations with buffered updates in receive order.
    ///
    /// The consumer commits the recovered state atomically. It restores readiness when the
    /// evidence covers the required state and reports gaps in historical coverage.
    ///
    /// The consumer matches fills by the same identity in REST and WebSocket data. Buffered
    /// events can come from multiple socket generations.
    /// The session processes ready socket frames up to its recovery capacity before this callback.
    ///
    /// # Errors
    ///
    /// Returns an error if state or overlap cannot be reconciled. The session retains the
    /// buffered events and keeps readiness closed.
    fn reconcile(
        &mut self,
        recovery: Self::Recovery,
        buffered: &[BinancePapiStreamUpdate],
    ) -> anyhow::Result<()>;

    /// Routes and applies a live update atomically.
    ///
    /// The owner handles idempotence across recovery sources and preserves unlisted account
    /// fields. A Margin balance-delta notification prompts the consumer to refresh authoritative
    /// balances through REST. The consumer can tighten admission when it receives a risk warning.
    ///
    /// # Errors
    ///
    /// Returns an error if an update cannot be applied. The session retains it for recovery.
    fn apply(&mut self, update: &BinancePapiStreamUpdate) -> anyhow::Result<()>;
}

/// Owns one Portfolio Margin account's listen key and private WebSocket connection.
///
/// The session buffers received updates until the consumer reconciles them. It retains a
/// bounded set of recent event keys to suppress repeated stream updates.
pub struct BinancePapiStream {
    http: BinanceRawPapiHttpClient,
    ws_url: String,
    proxy_url: Option<SecretString>,
    received: ReceivedEvents,
    generation: u64,
}

impl Debug for BinancePapiStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BinancePapiStream))
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl BinancePapiStream {
    /// Creates a private stream session for one Portfolio Margin account.
    ///
    /// The default WebSocket base is `wss://fstream.binance.com/pm`. The client appends
    /// `/ws/<listenKey>` to the default or supplied base URL.
    #[must_use]
    pub fn new(
        http: BinanceRawPapiHttpClient,
        ws_url: Option<String>,
        proxy_url: Option<String>,
    ) -> Self {
        let ws_url = ws_url.unwrap_or_else(|| STREAM_URL.to_owned());

        Self {
            http,
            ws_url,
            proxy_url: proxy_url.map(SecretString::from),
            received: ReceivedEvents::default(),
            generation: 0,
        }
    }

    /// Runs the private stream until cancellation. Await shutdown before restarting this session.
    ///
    /// The session renews the listen key before its 60-minute expiry and replaces the socket
    /// before its 24-hour connection limit. It closes the socket before opening a replacement.
    /// Shutdown allows an in-flight listen-key acquisition up to 10 seconds to finish before
    /// attempting to close the account's key.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the WebSocket configuration is invalid.
    /// Permanent listen-key acquisition failures and unsuccessful closes also return errors.
    /// Returns a [`BinancePapiRecoveryBufferFull`] with the buffered updates if recovery reaches
    /// capacity.
    pub async fn run(
        &mut self,
        consumer: &mut impl BinancePapiStreamConsumer,
        stop: &CancellationToken,
    ) -> anyhow::Result<()> {
        consumer.invalidate(BinancePapiStreamGap::Starting);
        anyhow::ensure!(self.http.has_credentials(), "Missing PAPI credentials");

        if stop.is_cancelled() {
            consumer.invalidate(BinancePapiStreamGap::Stopped);
            return Ok(());
        }

        let result = self.run_connections(consumer, stop).await;
        let close = timeout(LISTEN_KEY_TIMEOUT, self.http.close_listen_key()).await;
        match (result, close) {
            (Err(e), _) => Err(e),
            (
                Ok(()),
                Ok(
                    Ok(())
                    | Err(BinancePapiHttpError::BinanceError {
                        code: BINANCE_INVALID_LISTEN_KEY_CODE,
                        ..
                    }),
                ),
            ) => Ok(()),
            _ => Err(anyhow::anyhow!("Failed to close the PAPI listen key")),
        }
    }

    async fn run_connections(
        &mut self,
        consumer: &mut impl BinancePapiStreamConsumer,
        stop: &CancellationToken,
    ) -> anyhow::Result<()> {
        let mut backoff = ExponentialBackoff::new(
            Duration::from_millis(500),
            Duration::from_secs(30),
            2.0,
            100,
            true,
        )?;

        loop {
            let gap = match self.run_connection(consumer, stop, &mut backoff).await? {
                BinancePapiStreamGap::Stopped => return Ok(()),
                BinancePapiStreamGap::RecoveryBufferFull => {
                    return Err(BinancePapiRecoveryBufferFull {
                        updates: self.received.take_buffered(),
                    }
                    .into());
                }
                gap => gap,
            };

            log::warn!("Binance PAPI private stream interrupted: {gap:?}");
            let delay = backoff.next_duration();
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                () = sleep(delay) => {}
            }
        }

        consumer.invalidate(BinancePapiStreamGap::Stopped);
        Ok(())
    }

    async fn run_connection(
        &mut self,
        consumer: &mut impl BinancePapiStreamConsumer,
        stop: &CancellationToken,
        backoff: &mut ExponentialBackoff,
    ) -> anyhow::Result<BinancePapiStreamGap> {
        let request_started = Instant::now();
        let response = timeout(LISTEN_KEY_TIMEOUT, self.http.create_listen_key()).await;

        if stop.is_cancelled() {
            consumer.invalidate(BinancePapiStreamGap::Stopped);
            return Ok(BinancePapiStreamGap::Stopped);
        }

        let key = match response {
            Ok(Ok(key)) => key,
            Ok(Err(e))
                if !e.is_retryable() && !matches!(e, BinancePapiHttpError::RateLimitBlocked) =>
            {
                consumer.invalidate(BinancePapiStreamGap::ListenKeyRequestFailed);
                anyhow::bail!("PAPI listen-key acquisition was rejected");
            }
            _ => {
                consumer.invalidate(BinancePapiStreamGap::ListenKeyRequestFailed);
                return Ok(BinancePapiStreamGap::ListenKeyRequestFailed);
            }
        };

        let config = self.websocket_config(&key)?;
        let connection = tokio::select! {
            biased;
            () = stop.cancelled() => {
                consumer.invalidate(BinancePapiStreamGap::Stopped);
                return Ok(BinancePapiStreamGap::Stopped);
            }
            connection = WebSocketClient::stream_builder().config(config).connect() => connection,
        };

        let (reader, client) = match connection {
            Ok(connection) => connection,
            Err(TransportError::InvalidUrl(_)) => {
                anyhow::bail!("Invalid PAPI WebSocket configuration");
            }
            Err(TransportError::ProxyConnectRejected(407)) => {
                anyhow::bail!("PAPI WebSocket proxy authentication was rejected");
            }
            Err(_) => {
                consumer.invalidate(BinancePapiStreamGap::Transport);
                return Ok(BinancePapiStreamGap::Transport);
            }
        };

        self.generation += 1;

        let mut socket = PapiSocket {
            reader,
            generation: self.generation,
            receive_by: Instant::now() + HEARTBEAT_TIMEOUT,
            roll_at: Box::pin(sleep(ROLLOVER_INTERVAL)),
            renewal: renewal_at(&self.http, request_started + RENEW_INTERVAL),
            http: &self.http,
        };

        let gap = match self.received.recover(consumer, &mut socket, stop).await {
            Ok(()) => {
                let live_started = Instant::now();
                let gap = self.received.apply_live(consumer, &mut socket, stop).await;

                if live_started.elapsed() >= HEARTBEAT_TIMEOUT {
                    backoff.reset();
                }

                gap
            }
            Err(gap) => gap,
        };

        consumer.invalidate(gap);
        client.disconnect().await;
        Ok(gap)
    }

    fn websocket_config(&self, key: &SecretString) -> anyhow::Result<WebSocketConfig> {
        let base = self.ws_url.trim_end_matches('/');
        let key = BinanceRawPapiHttpClient::percent_encode(key.expose_secret());
        let url = format!("{base}/ws/{key}");
        let proxy_url = self
            .proxy_url
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned());
        WebSocketConfig::builder()
            .url(url)
            .maybe_proxy_url(proxy_url)
            .heartbeat_interval_secs(BINANCE_WS_HEARTBEAT_SECS)
            .build()
            .map_err(|_| anyhow::anyhow!("Invalid PAPI WebSocket configuration"))
    }
}

#[derive(Default)]
struct ReceivedEvents {
    buffered: Vec<BinancePapiStreamUpdate>,
    keys_buffered: AHashSet<ReplayKey>,
    keys_applied: FifoCache<ReplayKey, RECENT_EVENTS_CAPACITY>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ReplayKey {
    Trade(BinancePapiTradeKey),
    FuturesAccount {
        product: BinanceProductType,
        event_time: u64,
        transaction_time: u64,
        content: u64,
    },
    MarginBalance {
        asset: Ustr,
        update_id: u64,
    },
    MarginAccount {
        update_id: u64,
    },
    Liability {
        asset: Ustr,
        change_type: Ustr,
        transaction_id: u64,
    },
    FrameDigest([u8; 32]),
}

impl ReplayKey {
    fn from_event(event: &BinancePapiEvent, frame: &str) -> Self {
        if let Some(trade) = event.trade_key() {
            return Self::Trade(trade);
        }

        match event {
            BinancePapiEvent::FuturesAccount(event) => {
                let mut content = DefaultHasher::new();
                event
                    .account_alias
                    .filter(|_| event.context.unit == BinancePapiFuturesUnit::CoinM)
                    .hash(&mut content);
                std::mem::discriminant(&event.account.reason).hash(&mut content);
                hash_account_rows(
                    event.account.balances.as_deref(),
                    |row| row.asset,
                    &mut content,
                );
                hash_account_rows(
                    event.account.positions.as_deref(),
                    |row| (row.symbol, row.position_side as u8),
                    &mut content,
                );
                event.account.funding_fee_symbol.hash(&mut content);

                Self::FuturesAccount {
                    product: event.context.unit.into(),
                    event_time: event.context.event_time,
                    transaction_time: event.context.transaction_time,
                    content: content.finish(),
                }
            }
            BinancePapiEvent::MarginBalance(event) => Self::MarginBalance {
                asset: event.asset,
                update_id: event.update_id,
            },
            BinancePapiEvent::MarginAccount(event) => Self::MarginAccount {
                update_id: event.update_id,
            },
            BinancePapiEvent::Liability(event) => Self::Liability {
                asset: event.asset,
                change_type: event.change_type,
                transaction_id: event.transaction_id,
            },
            _ => Self::FrameDigest(sha256(frame)),
        }
    }
}

fn hash_account_rows<T: Hash, K: Ord>(
    rows: Option<&[T]>,
    key: impl Fn(&T) -> K,
    content: &mut DefaultHasher,
) {
    match rows {
        Some(rows) if !rows.is_sorted_by_key(&key) => {
            let mut ordered: Vec<_> = rows.iter().collect();
            ordered.sort_by_key(|row| key(row));
            Some(ordered.as_slice()).hash(content);
        }
        _ => rows.hash(content),
    }
}

impl ReceivedEvents {
    fn buffer(&mut self, update: BinancePapiStreamUpdate) -> Result<(), BinancePapiStreamGap> {
        if self.keys_applied.contains(&update.key) || !self.keys_buffered.insert(update.key) {
            return Ok(());
        }

        self.buffered.push(update);

        if self.buffered.len() == RECOVERY_EVENTS_CAPACITY {
            return Err(BinancePapiStreamGap::RecoveryBufferFull);
        }

        Ok(())
    }

    fn accept_recovery(&mut self) {
        for update in self.take_buffered() {
            let _ = self.keys_applied.insert(update.key);
        }
    }

    fn take_buffered(&mut self) -> Vec<BinancePapiStreamUpdate> {
        self.keys_buffered = AHashSet::new();
        std::mem::take(&mut self.buffered)
    }

    fn apply(
        &mut self,
        consumer: &mut impl BinancePapiStreamConsumer,
        update: BinancePapiStreamUpdate,
    ) -> Result<(), BinancePapiStreamGap> {
        if self.keys_applied.contains(&update.key) {
            return Ok(());
        }

        if consumer.apply(&update).is_err() {
            self.buffer(update)?;
            return Err(BinancePapiStreamGap::ApplyFailed);
        }

        let _ = self.keys_applied.insert(update.key);
        Ok(())
    }

    async fn recover<C: BinancePapiStreamConsumer>(
        &mut self,
        consumer: &mut C,
        socket: &mut PapiSocket<'_>,
        stop: &CancellationToken,
    ) -> Result<(), BinancePapiStreamGap> {
        let recovery = {
            let response = timeout(RECOVERY_TIMEOUT, consumer.recover());
            tokio::pin!(response);

            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return Err(BinancePapiStreamGap::Stopped),
                    result = &mut response => break result,
                    update = socket.next(stop) => self.buffer(update?)?,
                }
            }
        };

        if stop.is_cancelled() {
            return Err(BinancePapiStreamGap::Stopped);
        }

        let Ok(Ok(recovery)) = recovery else {
            return Err(BinancePapiStreamGap::RecoveryFailed);
        };

        let mut buffer_gap = None;

        for _ in 0..RECOVERY_EVENTS_CAPACITY {
            let Some(frame) = socket.next_frame(stop).now_or_never() else {
                break;
            };

            let Some(update) = frame? else {
                continue;
            };

            buffer_gap = self.buffer(update).err();
            if buffer_gap.is_some() {
                break;
            }
        }

        if stop.is_cancelled() {
            return Err(buffer_gap.unwrap_or(BinancePapiStreamGap::Stopped));
        }

        consumer
            .reconcile(recovery, &self.buffered)
            .map_err(|_| buffer_gap.unwrap_or(BinancePapiStreamGap::RecoveryFailed))?;
        self.accept_recovery();
        Ok(())
    }

    async fn apply_live(
        &mut self,
        consumer: &mut impl BinancePapiStreamConsumer,
        socket: &mut PapiSocket<'_>,
        stop: &CancellationToken,
    ) -> BinancePapiStreamGap {
        loop {
            let update = match socket.next(stop).await {
                Ok(update) => update,
                Err(gap) => return gap,
            };

            if let Err(gap) = self.apply(consumer, update) {
                return gap;
            }
        }
    }
}

type Renewal<'a> = Pin<Box<dyn Future<Output = BinancePapiHttpResult<Instant>> + Send + 'a>>;

struct PapiSocket<'a> {
    reader: MessageReader,
    generation: u64,
    receive_by: Instant,
    roll_at: Pin<Box<dyn Future<Output = ()> + Send>>,
    renewal: Renewal<'a>,
    http: &'a BinanceRawPapiHttpClient,
}

impl PapiSocket<'_> {
    async fn next(
        &mut self,
        stop: &CancellationToken,
    ) -> Result<BinancePapiStreamUpdate, BinancePapiStreamGap> {
        loop {
            if let Some(update) = self.next_frame(stop).await? {
                return Ok(update);
            }
        }
    }

    async fn next_frame(
        &mut self,
        stop: &CancellationToken,
    ) -> Result<Option<BinancePapiStreamUpdate>, BinancePapiStreamGap> {
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(BinancePapiStreamGap::Stopped),
            () = &mut self.roll_at => Err(BinancePapiStreamGap::Rollover),
            result = &mut self.renewal => match result {
                Ok(request_started) => {
                    self.renewal = renewal_at(self.http, request_started + RENEW_INTERVAL);
                    Ok(None)
                }
                Err(BinancePapiHttpError::BinanceError { code: BINANCE_INVALID_LISTEN_KEY_CODE, .. }) => {
                    Err(BinancePapiStreamGap::ListenKeyExpired)
                }
                Err(_) => Err(BinancePapiStreamGap::ListenKeyRequestFailed),
            },
            message = self.reader.next() => {
                self.receive_by = Instant::now() + HEARTBEAT_TIMEOUT;
                self.decode(message)
            }
            () = sleep_until(self.receive_by) => Err(BinancePapiStreamGap::Transport),
        }
    }

    fn decode(
        &self,
        message: Option<Result<Message, TransportError>>,
    ) -> Result<Option<BinancePapiStreamUpdate>, BinancePapiStreamGap> {
        let bytes = match message {
            Some(Ok(Message::Text(bytes))) => bytes,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => return Ok(None),
            Some(Ok(Message::Binary(_))) => return Err(BinancePapiStreamGap::InvalidEvent),
            _ => return Err(BinancePapiStreamGap::Transport),
        };

        let frame = std::str::from_utf8(&bytes).map_err(|_| BinancePapiStreamGap::InvalidEvent)?;
        let event = serde_json::from_str::<BinancePapiEvent>(frame)
            .map_err(|_| BinancePapiStreamGap::InvalidEvent)?;

        if matches!(event, BinancePapiEvent::ListenKeyExpired { .. }) {
            return Err(BinancePapiStreamGap::ListenKeyExpired);
        }

        let key = ReplayKey::from_event(&event, frame);
        Ok(Some(BinancePapiStreamUpdate {
            generation: self.generation,
            received_at: Instant::now(),
            event,
            key,
        }))
    }
}

fn renewal_at(http: &BinanceRawPapiHttpClient, at: Instant) -> Renewal<'_> {
    Box::pin(async move {
        sleep_until(at).await;
        let request_started = Instant::now();
        timeout(LISTEN_KEY_TIMEOUT, http.keepalive_listen_key())
            .await
            .map_err(|_| {
                BinancePapiHttpError::Timeout("PAPI listen-key renewal timed out".into())
            })??;

        Ok(request_started)
    })
}

#[cfg(test)]
mod tests;
