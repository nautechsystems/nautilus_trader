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

//! Stream API session for one symbol filter, with replay and catalog recovery.
//!
//! The session publishes acknowledged items that match the filter and drops recently seen item
//! IDs. After a disconnect it subscribes with `since` set to the last committed stream sequence.
//! Replayed items publish as they arrive, but the cursor advances only when `replay_complete`
//! reports a complete replay. An interrupted, incomplete, or stalled replay retries from the
//! committed cursor.
//!
//! The session backfills from the catalog query when the provider reports that the cursor cannot
//! continue, when an acknowledged subscription drops without a cursor, or when replay retries
//! outlast their budget. The backfill covers the last recorded catalog time, if within seven
//! days, up to 35 seconds before now, and the session then subscribes without `since`. Until an
//! item or backfill records a catalog time, the local acknowledgement time stands in for it. After
//! a spent retry budget, a backfill that cannot run or fails keeps the cursor for the next resume.
//! Items cataloged between the backfill window end and the new subscription are recovered only
//! when the stream drops again before the next live item.

use std::{fmt::Display, sync::Arc, time::Duration};

use futures_util::StreamExt;
use jiff::Timestamp;
use nautilus_common::{cache::fifo::FifoCacheMap, live::sender::EventSender, messages::DataEvent};
use nautilus_core::{
    UnixNanos, datetime::datetime_to_unix_nanos, string::secret::SecretString,
    time::get_atomic_clock_realtime,
};
use nautilus_model::data::{CustomData, Data};
use nautilus_network::{
    Message, TransportError,
    backoff::ExponentialBackoff,
    dst::time,
    http::create_standard_nautilus_headers,
    websocket::{MessageReader, TransportBackend, WebSocketClient, WebSocketConfig},
};
use serde::{Deserialize, Serialize};

use crate::{
    API_KEY_HEADER,
    config::parse_origin,
    http::GridNewsHttpClient,
    news::{GridNewsEvent, GridNewsItem, symbols_match},
};

const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
const ACK_TIMEOUT: Duration = Duration::from_secs(5);
const REPLAY_TIMEOUT: Duration = Duration::from_secs(10);
const REPLAY_RETRY_BUDGET: Duration = Duration::from_secs(30);
const REPLAY_RETRY_DELAY: Duration = Duration::from_secs(1);
const REPLAY_RATE_LIMIT_DELAY: Duration = Duration::from_secs(10);
const CONNECTION_LIMIT_DELAY: Duration = Duration::from_secs(30);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(5);
const CATALOG_SETTLE_SECS: i64 = 35;
const CATALOG_HISTORY_SECS: i64 = 7 * 24 * 60 * 60;
const RECENT_IDS: usize = 16_384;
const RECONNECT_INITIAL: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(8);
const RECONNECT_FACTOR: f64 = 2.0;
const RECONNECT_JITTER_MS: u64 = 100;

// `revision` changes on every `set`, so a repeated request retries a filter that GridNews has not
// acknowledged. `generation` changes only with the symbol and resets the cursor, catalog bound,
// and seen item IDs.
#[derive(Clone, Default)]
pub(crate) struct FilterIntent {
    symbol: Option<String>,
    revision: u64,
    generation: u64,
}

impl FilterIntent {
    pub(crate) fn set(&mut self, symbol: Option<String>) {
        if self.symbol != symbol {
            self.symbol = symbol;
            self.generation = self.generation.wrapping_add(1);
        }

        self.revision = self.revision.wrapping_add(1);
    }
}

pub(crate) fn configuration(url: &str) -> anyhow::Result<WebSocketConfig> {
    let url = parse_origin(url, "wss", "ws").ok_or_else(|| {
        anyhow::anyhow!("GridNews stream URL must be a WSS or numeric loopback WS origin")
    })?;

    let backend = if cfg!(all(feature = "simulation", madsim)) {
        TransportBackend::Tungstenite
    } else {
        TransportBackend::Sockudo
    };

    let config = WebSocketConfig::builder()
        .url(url.to_string())
        .headers(create_standard_nautilus_headers())
        .backend(backend)
        .max_message_size_bytes(MAX_EVENT_BYTES)
        .max_frame_size_bytes(MAX_EVENT_BYTES)
        .build()?;
    Ok(config)
}

pub(crate) async fn run(
    config: WebSocketConfig,
    api_key: SecretString,
    mut desired: tokio::sync::watch::Receiver<FilterIntent>,
    sender: EventSender<DataEvent>,
    http: Arc<GridNewsHttpClient>,
) {
    let mut backoff = ExponentialBackoff::new(
        RECONNECT_INITIAL,
        RECONNECT_MAX,
        RECONNECT_FACTOR,
        RECONNECT_JITTER_MS,
        false,
    )
    .expect("valid GridNews reconnect backoff");
    let mut recovery = Recovery::default();

    loop {
        let generation = match desired.wait_for(|intent| intent.symbol.is_some()).await {
            Ok(intent) => intent.generation,
            Err(_) => return,
        };

        recovery.set_generation(generation);
        if let Some(reason) = recovery.disconnected_gap() {
            if recovery
                .backfill(reason, &http, &mut desired, &sender)
                .await
                .is_err()
            {
                return;
            }

            continue;
        }

        let error = match open(&config, &api_key).await {
            Ok((reader, ws_client)) => {
                log::info!("GridNews stream connected");
                let opened_at = time::Instant::now();
                let result =
                    session(reader, &ws_client, &mut desired, &sender, &mut recovery).await;

                if opened_at.elapsed() >= RECONNECT_MAX {
                    backoff.reset();
                }

                result
            }
            Err(e) => e,
        };

        if matches!(error, SessionEnd::Stopped) {
            return;
        }

        if matches!(error, SessionEnd::Unsubscribed) {
            log::info!("GridNews stream closed after unsubscribe");
            continue;
        }

        if matches!(error, SessionEnd::HandshakeTracing) {
            log::error!("GridNews stream refused to connect, {error}");
            return;
        }

        if let SessionEnd::Transport(error) = &error
            && let Some(code) = auth_failure(error)
        {
            log::error!("GridNews stream authentication failed, code {code}");
            return;
        }

        if let SessionEnd::Gap(reason) = error {
            if recovery
                .backfill(reason, &http, &mut desired, &sender)
                .await
                .is_err()
            {
                return;
            }
        } else {
            log::warn!("GridNews stream disconnected, {error}");
        }

        let delay = backoff.next_duration().max(match &error {
            SessionEnd::ReplayRateLimited => REPLAY_RATE_LIMIT_DELAY,
            SessionEnd::ReplayRetry => REPLAY_RETRY_DELAY,
            SessionEnd::Transport(TransportError::ClosedByPeer(Some(frame)))
                if frame.code == 1008 =>
            {
                CONNECTION_LIMIT_DELAY
            }
            _ => Duration::ZERO,
        });

        time::sleep(delay).await;
    }
}

async fn open(
    config: &WebSocketConfig,
    api_key: &SecretString,
) -> Result<(MessageReader, WebSocketClient), SessionEnd> {
    // Tungstenite traces the serialized upgrade request, including custom headers
    if config.backend == TransportBackend::Tungstenite
        && log::log_enabled!(target: "tungstenite::handshake::client", log::Level::Trace)
    {
        return Err(SessionEnd::HandshakeTracing);
    }

    let mut config = config.clone();
    config
        .headers
        .push((API_KEY_HEADER.into(), api_key.expose_secret().into()));

    WebSocketClient::stream_builder()
        .config(config)
        .connect()
        .await
        .map_err(SessionEnd::Transport)
}

async fn session(
    mut reader: MessageReader,
    ws_client: &WebSocketClient,
    desired: &mut tokio::sync::watch::Receiver<FilterIntent>,
    sender: &EventSender<DataEvent>,
    recovery: &mut Recovery,
) -> SessionEnd {
    let mut filter = SessionFilter::default();
    loop {
        if let Err(e) = filter.send_if_needed(ws_client, desired, recovery).await {
            return e;
        }

        tokio::select! {
            biased;

            result = desired.changed() => {
                if result.is_err() {
                    return SessionEnd::Stopped;
                }
            }
            () = wait_until(filter.pending.as_ref().map(|pending| pending.deadline)) => return SessionEnd::AckTimeout,
            () = wait_until(filter.replay.as_ref().map(|replay| replay.deadline)) => return SessionEnd::ReplayRetry,
            message = reader.next() => match message {
                Some(Ok(Message::Text(bytes))) => {
                    let received_at = get_atomic_clock_realtime().get_time_ns();
                    if let Err(e) = filter.on_text(&bytes, received_at, desired, sender, recovery) {
                        return e;
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    return SessionEnd::Transport(TransportError::ClosedByPeer(frame));
                }
                Some(Err(e)) => return SessionEnd::Transport(e),
                Some(Ok(_)) => {}
                None => return SessionEnd::Transport(TransportError::ConnectionClosed),
            },
        }
    }
}

#[derive(Default)]
struct SessionFilter {
    acknowledged: FilterIntent,
    attempt: Option<u64>,
    pending: Option<PendingFilter>,
    replay: Option<Replay>,
}

impl SessionFilter {
    async fn send_if_needed(
        &mut self,
        ws_client: &WebSocketClient,
        desired: &tokio::sync::watch::Receiver<FilterIntent>,
        recovery: &mut Recovery,
    ) -> Result<(), SessionEnd> {
        let intent = {
            let intent = desired.borrow();
            recovery.set_generation(intent.generation);

            if self.replay.is_some() && self.acknowledged.generation != intent.generation {
                return Err(SessionEnd::FilterChanged);
            }

            if self.pending.is_some() {
                return Ok(());
            }

            let already_acknowledged = self.acknowledged.symbol == intent.symbol
                && (intent.symbol.is_none() || self.acknowledged.generation == intent.generation);

            if already_acknowledged || self.attempt == Some(intent.revision) {
                // GridNews delivers every item to a connection without a filter
                return match intent.symbol {
                    Some(_) => Ok(()),
                    None => Err(SessionEnd::Unsubscribed),
                };
            }

            intent.clone()
        };

        let since = recovery.since();

        let command = match intent.symbol.as_deref() {
            Some(symbol) => FilterCommand::Subscribe {
                filter: SymbolFilter { symbols: [symbol] },
                since,
            },
            None => FilterCommand::Unsubscribe,
        };

        let message = serde_json::to_string(&command).expect("serializable GridNews command");

        ws_client
            .send_text(message, None)
            .await
            .map_err(|_| SessionEnd::Write)?;
        self.attempt = Some(intent.revision);
        self.pending = Some(PendingFilter {
            intent,
            resuming: since.is_some(),
            deadline: time::Instant::now() + ACK_TIMEOUT,
        });

        Ok(())
    }

    fn on_text(
        &mut self,
        bytes: &[u8],
        received_at: UnixNanos,
        desired: &tokio::sync::watch::Receiver<FilterIntent>,
        sender: &EventSender<DataEvent>,
        recovery: &mut Recovery,
    ) -> Result<(), SessionEnd> {
        let Ok(frame) = serde_json::from_slice::<FrameHeader>(bytes) else {
            return self.skip_invalid(InvalidInput::Frame);
        };

        match frame.kind {
            Some(kind @ (FrameKind::Subscribed | FrameKind::Unsubscribed)) => {
                if self.pending.as_ref().is_some_and(|pending| {
                    pending.matches_acknowledgement(kind, frame.filter.as_ref())
                }) {
                    self.confirm(received_at, desired, recovery);
                }
            }
            Some(FrameKind::ReplayComplete)
                if self.replay.is_some()
                    && self.acknowledged.generation == desired.borrow().generation =>
            {
                self.complete_replay(frame.complete, frame.error, recovery)?;
            }
            Some(FrameKind::Error) => self.on_error(),
            Some(_) => {}
            None => self.publish(bytes, received_at, frame.stream, desired, sender, recovery)?,
        }

        Ok(())
    }

    // An unparsable frame can hide the replay completion or a cursor, so the replay cannot continue
    fn skip_invalid(&self, input: InvalidInput) -> Result<(), SessionEnd> {
        match input {
            InvalidInput::Frame => log::warn!("Ignoring invalid GridNews stream frame"),
            InvalidInput::Item => log::warn!("Ignoring invalid GridNews stream item"),
        }

        if input == InvalidInput::Frame && self.replay.is_some() {
            Err(SessionEnd::ReplayRetry)
        } else {
            Ok(())
        }
    }

    fn on_error(&mut self) {
        // A replay error may precede a terminal authentication close
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !pending.resuming)
        {
            self.pending = None;
            log::warn!("GridNews rejected a stream filter command");
        } else {
            log::warn!("GridNews reported a stream error");
        }
    }

    fn confirm(
        &mut self,
        received_at: UnixNanos,
        desired: &tokio::sync::watch::Receiver<FilterIntent>,
        recovery: &mut Recovery,
    ) {
        let Some(pending) = self.pending.take() else {
            return;
        };

        self.acknowledged = pending.intent;
        log::debug!("GridNews acknowledged the stream filter");

        if self.acknowledged.symbol.is_none()
            || self.acknowledged.generation != desired.borrow().generation
        {
            return;
        }

        if pending.resuming {
            self.replay = Some(Replay {
                deadline: time::Instant::now() + REPLAY_TIMEOUT,
                position: StreamPosition::default(),
            });
        }

        recovery.acknowledged = true;

        // A drop before the first item backfills from here, so a quiet symbol still recovers
        recovery.position.cataloged_at.get_or_insert(received_at);
    }

    fn complete_replay(
        &mut self,
        complete: Option<bool>,
        error: Option<ReplayError>,
        recovery: &mut Recovery,
    ) -> Result<(), SessionEnd> {
        let replay = self.replay.take().expect("active replay");

        match (complete, error) {
            (Some(true), None) => {
                recovery.position.merge(replay.position);
                recovery.retry_started = None;
                log::debug!("GridNews stream replay completed");
                Ok(())
            }
            (Some(false), Some(error)) => Err(match error {
                ReplayError::ReplayRateLimited => SessionEnd::ReplayRateLimited,
                ReplayError::ReplayGap => SessionEnd::Gap(GapReason::ReplayGap),
                ReplayError::InvalidCursor => SessionEnd::Gap(GapReason::InvalidCursor),
                ReplayError::ReplayWindowTruncated => {
                    SessionEnd::Gap(GapReason::ReplayWindowTruncated)
                }
                ReplayError::ReplayLimitExceeded => SessionEnd::Gap(GapReason::ReplayLimitExceeded),
                ReplayError::ReplayUnavailable | ReplayError::Other => SessionEnd::ReplayRetry,
            }),
            _ => Err(SessionEnd::ReplayRetry),
        }
    }

    fn publish(
        &mut self,
        bytes: &[u8],
        received_at: UnixNanos,
        stream: Option<StreamDelivery<'_>>,
        desired: &tokio::sync::watch::Receiver<FilterIntent>,
        sender: &EventSender<DataEvent>,
        recovery: &mut Recovery,
    ) -> Result<(), SessionEnd> {
        let Some(symbol) = self.acknowledged.symbol.as_deref() else {
            return Ok(());
        };

        if self.pending.is_some() || self.acknowledged.generation != desired.borrow().generation {
            return Ok(());
        }

        let replayed = stream.as_ref().is_some_and(|stream| stream.replay);
        if replayed && let Some(replay) = &mut self.replay {
            replay.deadline = time::Instant::now() + REPLAY_TIMEOUT;
        }

        let event = serde_json::from_slice::<GridNewsItem>(bytes)
            .map_err(anyhow::Error::from)
            .and_then(|item| item.into_event(received_at));

        let Ok(event) = event else {
            return self.skip_invalid(InvalidInput::Item);
        };

        let intent = desired.borrow();
        if self.acknowledged.generation != intent.generation || !event.matches_symbol(symbol) {
            return Ok(());
        }

        if self.replay.is_some() != replayed {
            return Err(SessionEnd::ReplayRetry);
        }

        let sequence = stream.and_then(StreamDelivery::sequence);
        let (published, cataloged_at) = recovery.publish(event, sender)?;

        let position = match &mut self.replay {
            Some(replay) => &mut replay.position,
            None => &mut recovery.position,
        };

        if let Some(sequence) = sequence {
            position.sequence = Some(sequence.to_owned());
        }

        if (published || replayed) && cataloged_at.is_some() {
            position.cataloged_at = cataloged_at;
        }

        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InvalidInput {
    Frame,
    Item,
}

#[derive(Default)]
struct Recovery {
    generation: u64,
    acknowledged: bool,
    position: StreamPosition,
    retry_started: Option<time::Instant>,
    recent: FifoCacheMap<Arc<str>, Option<UnixNanos>, RECENT_IDS>,
}

impl Recovery {
    fn set_generation(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.acknowledged = false;
            self.position = StreamPosition::default();
            self.retry_started = None;
            self.recent.clear();
        }
    }

    fn since(&mut self) -> Option<&str> {
        let sequence = self.position.sequence.as_deref()?;
        self.retry_started.get_or_insert_with(time::Instant::now);
        Some(sequence)
    }

    fn disconnected_gap(&self) -> Option<GapReason> {
        if self.acknowledged && self.position.sequence.is_none() {
            Some(GapReason::NoCursor)
        } else if self
            .retry_started
            .is_some_and(|started| started.elapsed() >= REPLAY_RETRY_BUDGET)
        {
            Some(GapReason::RetryBudget)
        } else {
            None
        }
    }

    fn publish(
        &mut self,
        event: GridNewsEvent,
        sender: &EventSender<DataEvent>,
    ) -> Result<(bool, Option<UnixNanos>), SessionEnd> {
        let id = Arc::<str>::from(event.id.as_str());
        if let Some(&cataloged_at) = self.recent.get(&id) {
            return Ok((false, cataloged_at));
        }

        let cataloged_at = event.cataloged_at;
        let event = DataEvent::Data(Data::Custom(CustomData::from(event)));
        if sender.send(event).is_err() {
            log::warn!("GridNews data event receiver is unavailable");
            return Err(SessionEnd::Stopped);
        }

        self.recent.insert(id, cataloged_at);
        Ok((true, cataloged_at))
    }

    async fn backfill(
        &mut self,
        reason: GapReason,
        http: &GridNewsHttpClient,
        desired: &mut tokio::sync::watch::Receiver<FilterIntent>,
        sender: &EventSender<DataEvent>,
    ) -> Result<(), SessionEnd> {
        let intent = desired.borrow().clone();
        let Some(symbol) = intent
            .symbol
            .filter(|_| intent.generation == self.generation)
        else {
            return Ok(());
        };

        self.retry_started = None;
        self.acknowledged = false;
        log::warn!("GridNews stream gap for {symbol} remains unresolved: {reason}");
        let position = std::mem::take(&mut self.position);

        match self
            .backfill_catalog(&symbol, position.cataloged_at, http, desired, sender)
            .await?
        {
            // The next gap backfills from here if the stream drops before a live item
            Some(end) => self.position.cataloged_at = datetime_to_unix_nanos(Some(end)),
            // GridNews can still replay a cursor that only outlasted the retry budget, and a gap
            // without a cursor keeps its catalog bound for the next backfill
            None if matches!(reason, GapReason::RetryBudget | GapReason::NoCursor) => {
                self.position = position;
            }
            None => {}
        }

        Ok(())
    }

    async fn backfill_catalog(
        &mut self,
        symbol: &str,
        cataloged_at: Option<UnixNanos>,
        http: &GridNewsHttpClient,
        desired: &mut tokio::sync::watch::Receiver<FilterIntent>,
        sender: &EventSender<DataEvent>,
    ) -> Result<Option<Timestamp>, SessionEnd> {
        let Some((from, to)) = catalog_bounds(cataloged_at) else {
            log::debug!("GridNews catalog backfill has no eligible interval for {symbol}");
            return Ok(None);
        };

        let generation = self.generation;
        let backfill = tokio::select! {
            biased;
            _ = desired.wait_for(|desired| desired.generation != generation) => return Ok(None),
            result = time::timeout(CATALOG_TIMEOUT, http.cataloged(symbol, from, to)) => result,
        };

        let events = match backfill {
            Ok(Ok(events)) => events,
            Ok(Err(e)) => {
                log::warn!("GridNews catalog backfill failed for {symbol}: {e}");
                return Ok(None);
            }
            Err(_) => {
                log::warn!("GridNews catalog backfill timed out for {symbol}");
                return Ok(None);
            }
        };

        // Holding the borrow blocks a filter change until these rows are queued
        let current = desired.borrow();
        if current.generation != generation {
            return Ok(None);
        }

        let mut published = 0;

        for event in events {
            let (accepted, _) = self.publish(event, sender)?;
            published += usize::from(accepted);
        }

        drop(current);

        log::info!(
            "GridNews catalog backfill published {published} items for {symbol} from {from} to {to}"
        );
        Ok(Some(to))
    }
}

fn catalog_bounds(cataloged_at: Option<UnixNanos>) -> Option<(Timestamp, Timestamp)> {
    let from = cataloged_at?.to_datetime_utc().as_second();
    let now = get_atomic_clock_realtime()
        .get_time_ns()
        .to_datetime_utc()
        .as_second();
    let to = now - CATALOG_SETTLE_SECS;
    if from < now - CATALOG_HISTORY_SECS || from >= to {
        return None;
    }

    Some((
        Timestamp::from_second(from).ok()?,
        Timestamp::from_second(to).ok()?,
    ))
}

#[derive(Default)]
struct StreamPosition {
    sequence: Option<String>,
    cataloged_at: Option<UnixNanos>,
}

impl StreamPosition {
    fn merge(&mut self, replayed: Self) {
        self.sequence = replayed.sequence.or(self.sequence.take());
        self.cataloged_at = replayed.cataloged_at.or(self.cataloged_at);
    }
}

struct Replay {
    deadline: time::Instant,
    position: StreamPosition,
}

struct PendingFilter {
    intent: FilterIntent,
    resuming: bool,
    deadline: time::Instant,
}

impl PendingFilter {
    fn matches_acknowledgement(&self, kind: FrameKind, filter: Option<&FilterEcho>) -> bool {
        match (kind, self.intent.symbol.as_deref()) {
            (FrameKind::Subscribed, Some(symbol)) => filter.is_some_and(
                |filter| matches!(filter.symbols.as_slice(), [echo] if symbols_match(echo, symbol)),
            ),
            (FrameKind::Unsubscribed, None) => true,
            _ => false,
        }
    }
}

async fn wait_until(deadline: Option<time::Instant>) {
    match deadline {
        Some(deadline) => time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FilterCommand<'a> {
    Subscribe {
        filter: SymbolFilter<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        since: Option<&'a str>,
    },
    Unsubscribe,
}

#[derive(Serialize)]
struct SymbolFilter<'a> {
    symbols: [&'a str; 1],
}

#[derive(Deserialize)]
struct FrameHeader<'a> {
    #[serde(rename = "type")]
    kind: Option<FrameKind>,
    filter: Option<FilterEcho>,
    complete: Option<bool>,
    error: Option<ReplayError>,
    #[serde(borrow)]
    stream: Option<StreamDelivery<'a>>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FrameKind {
    Subscribed,
    Unsubscribed,
    ReplayComplete,
    Error,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReplayError {
    ReplayRateLimited,
    ReplayUnavailable,
    ReplayGap,
    InvalidCursor,
    ReplayWindowTruncated,
    ReplayLimitExceeded,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamDelivery<'a> {
    sequence: Option<&'a str>,
    replay_available: Option<bool>,
    #[serde(default)]
    replay: bool,
}

impl<'a> StreamDelivery<'a> {
    fn sequence(self) -> Option<&'a str> {
        self.sequence
            .filter(|sequence| self.replay_available != Some(false) && !sequence.trim().is_empty())
    }
}

#[derive(Deserialize)]
struct FilterEcho {
    symbols: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GapReason {
    NoCursor,
    RetryBudget,
    ReplayGap,
    InvalidCursor,
    ReplayWindowTruncated,
    ReplayLimitExceeded,
}

impl Display for GapReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoCursor => "no usable stream cursor",
            Self::RetryBudget => "replay retry budget exhausted",
            Self::ReplayGap => "replay_gap",
            Self::InvalidCursor => "invalid_cursor",
            Self::ReplayWindowTruncated => "replay_window_truncated",
            Self::ReplayLimitExceeded => "replay_limit_exceeded",
        })
    }
}

#[derive(Debug, thiserror::Error)]
enum SessionEnd {
    #[error("{}", transport_message(.0))]
    Transport(TransportError),
    #[error("filter acknowledgement timed out")]
    AckTimeout,
    #[error("stream filter changed during replay")]
    FilterChanged,
    #[error("stream filter cleared")]
    Unsubscribed,
    #[error("replay did not establish continuity")]
    ReplayRetry,
    #[error("replay rate limited")]
    ReplayRateLimited,
    #[error("unrecoverable replay gap: {0}")]
    Gap(GapReason),
    #[error("WebSocket writer is unavailable")]
    Write,
    #[error("client stopped")]
    Stopped,
    #[error("disable TRACE logging for tungstenite::handshake::client")]
    HandshakeTracing,
}

// The close code tells operators why GridNews closed the connection, such as `1008` at a
// connection limit. The provider's close reason stays redacted.
fn transport_message(error: &TransportError) -> String {
    match error {
        TransportError::ClosedByPeer(Some(frame)) => {
            format!("{} with code {}", error.redacted_message(), frame.code)
        }
        _ => error.redacted_message(),
    }
}

fn auth_failure(error: &TransportError) -> Option<u16> {
    match error {
        TransportError::UpgradeRejected(code @ (401 | 403)) => Some(*code),
        TransportError::ClosedByPeer(Some(frame)) if matches!(frame.code, 4001 | 4003) => {
            Some(frame.code)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use nautilus_network::transport::CloseFrame;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::close_code(
        TransportError::ClosedByPeer(Some(CloseFrame {
            code: 1008,
            reason: "Connection limit reached (25/25)".to_owned(),
        })),
        "connection closed by peer with code 1008"
    )]
    #[case::close_without_frame(TransportError::ClosedByPeer(None), "connection closed by peer")]
    fn test_transport_message_adds_close_code(
        #[case] error: TransportError,
        #[case] expected: &str,
    ) {
        assert_eq!(SessionEnd::Transport(error).to_string(), expected);
    }
}
