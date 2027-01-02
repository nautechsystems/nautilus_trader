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

//! Live Futures market data over the Kraken Unified WebSocket.
//!
//! Kraken lists no demo endpoint for this feed, so the demo environment stays on the v1 feed.

use std::{sync::Arc, time::Duration};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use dashmap::DashMap;
use futures_util::StreamExt;
use nautilus_common::{
    clients::DataClient,
    live::{dst::time::Instant, sender::EventSender},
    messages::DataEvent,
};
use nautilus_core::{
    AtomicMap, AtomicSet,
    nanos::{DurationNanos, UnixNanos},
    time::AtomicTime,
};
use nautilus_live::SocketControl;
use nautilus_model::{
    data::{Data, IndexPriceUpdate, OrderBookDeltas, QuoteTick, TradeTick},
    identifiers::{ClientId, InstrumentId, TradeId},
    instruments::{Instrument, InstrumentAny},
    types::Price,
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::KrakenFuturesDataClient;
use crate::{
    common::{
        consts::{KRAKEN_FUTURES_WS_PUBLIC_URL, KRAKEN_VENUE},
        enums::KrakenEnvironment,
        lookup_instrument_in_snapshot,
        parse::parse_rfc3339_timestamp,
    },
    config::KrakenDataClientConfig,
    data::{held_l2_subscriptions, spawn_l2_resyncs},
    http::{KrakenFuturesHttpClient, models::FuturesHistoryTrade},
    websocket::{
        error::KrakenWsError,
        futures::client::KrakenFuturesWebSocketClient,
        spot_v2::{
            client::KrakenSpotWebSocketClient,
            enums::KrakenWsChannel,
            level_2::{BookRequests, L2BookState, L2Depths, L2ResyncRequest, L2Subscription},
            messages::{
                KrakenSpotWsMessage, KrakenWsBookData, KrakenWsDerivativesTickerData,
                KrakenWsTradeData,
            },
            parse::{
                parse_derivatives_funding_rate, parse_derivatives_mark_price, parse_trade_tick,
            },
        },
    },
};

// The deepest book Kraken offers. Quotes and deltas share one stream and Kraken refuses a second
// depth for a symbol, so every book uses the same one.
const BOOK_DEPTH: u32 = 1_000;

const INDEX_PRICE_POLL_INTERVAL: Duration = Duration::from_secs(1);

// Ends an attempt that hangs well before the client's own timeout, so that a retry can replace it.
// The wait for the client's rate limit does not count.
const REST_ATTEMPT_TIMEOUT_SECS: u64 = 3;

const TRADE_HISTORY_PAGE: usize = 100;

// How long before a request a trade can print and still reach the live feed after it.
const LIVE_TRADE_DELAY: DurationNanos = DurationNanos::from_secs(30);

// The public feed of the configured environment.
#[derive(Clone, Debug)]
pub(super) enum FuturesFeed {
    Unified(Box<KrakenSpotWebSocketClient>),
    V1(Box<KrakenFuturesWebSocketClient>),
}

impl FuturesFeed {
    pub(super) fn new(
        client_id: ClientId,
        config: &KrakenDataClientConfig,
        cancellation_token: CancellationToken,
    ) -> anyhow::Result<Self> {
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let control = SocketControl::new(
            client_id,
            Some(*KRAKEN_VENUE),
            "kraken-futures-data-streams",
        );

        if config.environment == KrakenEnvironment::Demo {
            let ws_client = KrakenFuturesWebSocketClient::with_credentials(
                config.ws_public_url(),
                config.heartbeat_interval_secs,
                None,
                None,
                config.transport_backend,
                proxy_url,
            )
            .with_socket_control(control);

            return Ok(Self::V1(Box::new(ws_client)));
        }

        // The v1 endpoint accepts the connection and then sends no data
        let ws_url = config.ws_public_url();
        let ws_path = ws_url.split(['?', '#']).next().unwrap_or_default();
        anyhow::ensure!(
            !ws_path.trim_end_matches('/').ends_with("/ws/v1"),
            "`ws_public_url` is a Kraken Futures v1 endpoint, but live market data needs a Unified \
             WebSocket endpoint such as {KRAKEN_FUTURES_WS_PUBLIC_URL}"
        );

        let config = KrakenDataClientConfig {
            // The client would connect to a private endpoint in preference to the public one
            ws_private_url: None,
            // Kraken sends no heartbeat while nothing is subscribed, so silence is no fault
            ws_idle_timeout_ms: 0,
            ..config.clone()
        };

        let ws_client = KrakenSpotWebSocketClient::new(config, cancellation_token, proxy_url)?
            .with_socket_control(control);

        Ok(Self::Unified(Box::new(ws_client)))
    }

    pub(super) async fn connect(&mut self) -> Result<(), KrakenWsError> {
        match self {
            Self::Unified(ws_client) => ws_client.connect().await,
            Self::V1(ws_client) => ws_client.connect_books().await,
        }
    }

    pub(super) async fn wait_until_active(&self, timeout_secs: f64) -> Result<(), KrakenWsError> {
        match self {
            Self::Unified(ws_client) => ws_client.wait_until_active(timeout_secs).await,
            Self::V1(ws_client) => ws_client.wait_until_active(timeout_secs).await,
        }
    }

    pub(super) async fn close(&mut self) -> Result<(), KrakenWsError> {
        match self {
            Self::Unified(ws_client) => ws_client.close().await,
            Self::V1(ws_client) => ws_client.close().await,
        }
    }

    pub(super) fn begin_shutdown(&self) {
        match self {
            Self::Unified(ws_client) => ws_client.begin_shutdown(),
            Self::V1(ws_client) => ws_client.begin_shutdown(),
        }
    }

    pub(super) async fn subscribe_trades(&self, id: InstrumentId) -> Result<(), KrakenWsError> {
        match self {
            Self::Unified(ws_client) => ws_client.subscribe_trades(id).await,
            Self::V1(ws_client) => ws_client.subscribe_trades(id).await,
        }
    }

    pub(super) async fn unsubscribe_trades(&self, id: InstrumentId) -> Result<(), KrakenWsError> {
        match self {
            Self::Unified(ws_client) => ws_client.unsubscribe_trades(id).await,
            Self::V1(ws_client) => ws_client.unsubscribe_trades(id).await,
        }
    }
}

// Turns the frames of one Unified connection into data events.
struct UnifiedSession {
    sender: EventSender<DataEvent>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    quote_instruments: Arc<AtomicSet<InstrumentId>>,
    book_instruments: Arc<AtomicSet<InstrumentId>>,
    unseeded_books: Arc<Mutex<AHashSet<InstrumentId>>>,
    last_quotes: Arc<DashMap<InstrumentId, QuoteTick>>,
    l2_depths: L2Depths,
    book_requests: BookRequests,
    books: L2BookState,
    book_sequence: u64,
    clock: &'static AtomicTime,
}

impl UnifiedSession {
    fn handle(&mut self, msg: KrakenSpotWsMessage) -> Vec<L2ResyncRequest> {
        let ts_init = self.clock.get_time_ns();

        match msg {
            KrakenSpotWsMessage::DerivativesTicker(tickers) => {
                for ticker in &tickers {
                    self.publish_ticker(ticker, ts_init);
                }
            }
            KrakenSpotWsMessage::Trade(trades) => self.publish_trades(&trades, ts_init),
            KrakenSpotWsMessage::Book { data, is_snapshot } => {
                return data
                    .iter()
                    .filter_map(|book| self.handle_book(book, is_snapshot, ts_init))
                    .collect();
            }
            KrakenSpotWsMessage::SubscriptionAck {
                req_id: Some(req_id),
                success,
                error,
                ..
            } => {
                return self
                    .handle_book_answer(req_id, success, error.as_deref())
                    .into_iter()
                    .collect();
            }
            KrakenSpotWsMessage::Reconnected => {
                self.books.reset_after_reconnect(Instant::now());
                self.last_quotes.clear();
                log::info!("Futures WebSocket reconnected");
            }
            _ => {}
        }

        Vec::new()
    }

    fn publish_trades(&self, trades: &[KrakenWsTradeData], ts_init: UnixNanos) {
        let instruments = self.instruments.load();

        for trade in trades {
            let Some(instrument) =
                lookup_instrument_in_snapshot(&instruments, trade.symbol.as_str())
            else {
                log::warn!("No instrument for symbol: {}", trade.symbol);
                continue;
            };

            match parse_trade_tick(trade, instrument, ts_init) {
                Ok(tick) => send(&self.sender, Data::Trade(tick)),
                Err(e) => log::error!("Failed to parse futures trade tick: {e}"),
            }
        }
    }

    fn publish_ticker(&self, ticker: &KrakenWsDerivativesTickerData, ts_init: UnixNanos) {
        let instruments = self.instruments.load();

        let Some(instrument) = lookup_instrument_in_snapshot(&instruments, ticker.symbol.as_str())
        else {
            log::warn!("No instrument for symbol: {}", ticker.symbol);
            return;
        };

        match parse_derivatives_mark_price(ticker, instrument, ts_init) {
            Ok(Some(mark)) => send(&self.sender, Data::MarkPrice(mark)),
            Ok(None) => {}
            Err(e) => log::error!("Failed to parse futures mark price: {e}"),
        }

        match parse_derivatives_funding_rate(ticker, instrument, ts_init) {
            Ok(Some(funding)) => send(&self.sender, Data::FundingRate(funding)),
            Ok(None) => {}
            Err(e) => log::error!("Failed to parse futures funding rate: {e}"),
        }
    }

    fn handle_book(
        &mut self,
        book: &KrakenWsBookData,
        is_snapshot: bool,
        ts_init: UnixNanos,
    ) -> Option<L2ResyncRequest> {
        let instruments = self.instruments.load();

        let Some(instrument) = lookup_instrument_in_snapshot(&instruments, book.symbol.as_str())
        else {
            log::warn!("No instrument for symbol: {}", book.symbol);
            return None;
        };

        // A retry can close the gate between the replay acknowledgement and its snapshot.
        let request = self.books.live_request.get(&instrument.id()).copied();

        if is_snapshot
            && let Some(req_id) = request
            && self.book_requests.lock().contains_key(&req_id)
        {
            self.l2_depths.confirm_recovery(book.symbol, req_id)?;
        }

        let outcome = self
            .books
            .process_book(
                book,
                instrument,
                self.book_sequence,
                is_snapshot,
                &self.l2_depths,
                ts_init,
            )
            .inspect_err(|e| log::error!("Failed to parse futures book: {e}"))
            .ok()?;

        if (is_snapshot || outcome.resync.is_some())
            && let Some(req_id) = request
        {
            self.book_requests.lock().remove(&req_id);
        }

        if let Some(batch) = outcome.deltas {
            self.publish_book(book.symbol, batch, is_snapshot, ts_init);
        }

        // The quote of a book that is gone may be repeated by its replacement
        if !self.books.books.contains_key(&instrument.id()) {
            self.last_quotes.remove(&instrument.id());
        }

        outcome.resync
    }

    fn publish_book(
        &mut self,
        symbol: Ustr,
        (deltas, next_sequence, subscription): (OrderBookDeltas, u64, L2Subscription),
        is_snapshot: bool,
        ts_init: UnixNanos,
    ) {
        let instrument_id = deltas.instrument_id;

        let Some(book) = self.books.books.get(&instrument_id) else {
            return;
        };

        self.l2_depths
            .with_current_request(symbol.as_str(), subscription.latest_request, |_| {
                self.book_sequence = next_sequence;

                if self.quote_instruments.contains(&instrument_id) {
                    KrakenFuturesDataClient::maybe_emit_quote(
                        book,
                        instrument_id,
                        &self.last_quotes,
                        ts_init,
                        &self.sender,
                    );
                }

                if !self.book_instruments.contains(&instrument_id) {
                    return;
                }

                // Deltas that join a book held for quotes start from a snapshot of it
                let unseeded = self.unseeded_books.lock().remove(&instrument_id);
                let deltas = if unseeded && !is_snapshot {
                    book.to_deltas(book.ts_last, ts_init)
                } else {
                    deltas
                };

                send(&self.sender, Data::BookDeltas(Box::new(deltas)));
            });
    }

    fn handle_book_answer(
        &mut self,
        req_id: u64,
        success: bool,
        error: Option<&str>,
    ) -> Option<L2ResyncRequest> {
        let instruments = self.instruments.load();
        let now = Instant::now();

        if success {
            // A recovery can retry between the acknowledgement and the replay snapshot.
            let symbol = self.book_requests.lock().get(&req_id)?.symbol;
            let subscription = self.l2_depths.confirm_recovery(symbol, req_id)?;
            let instrument = lookup_instrument_in_snapshot(&instruments, symbol.as_str())?;
            self.books.start_stream(instrument.id(), subscription, now);
            return None;
        }

        let symbol = self.book_requests.lock().remove(&req_id)?.symbol;
        let instrument = lookup_instrument_in_snapshot(&instruments, symbol.as_str())?;
        let reason = error.unwrap_or("no reason given");

        self.l2_depths
            .with_current_request(symbol.as_str(), req_id, |subscription| {
                log::warn!("Kraken rejected the L2 book subscription for {symbol}: {reason}");
                self.books
                    .reject_subscription(instrument.id(), subscription, now, reason)
            })
            .flatten()
    }

    // Returns the books whose snapshot is overdue and seeds the deltas of quiet ones.
    fn check_books(&mut self, now: Instant) -> Vec<L2ResyncRequest> {
        let held = held_l2_subscriptions(&self.l2_depths, &self.instruments);

        {
            let mut requests = self.book_requests.lock();
            for (&id, subscription) in &held {
                if let Some(start) = requests
                    .get_mut(&subscription.latest_request)
                    .and_then(|request| request.snapshot_wait_start(now))
                {
                    self.books.sync.postpone(id, subscription.generation, start);
                }
            }
        }

        let overdue = self.books.overdue_snapshots(now, &held);

        // A new recovery has already waited for the initial write's snapshot.
        if !overdue.is_empty() {
            let mut requests = self.book_requests.lock();
            for request in &overdue {
                requests.remove(&held[&request.instrument_id].latest_request);
            }
        }

        self.seed_books(&held);
        overdue
    }

    fn seed_books(&self, held: &AHashMap<InstrumentId, L2Subscription>) {
        let ts_init = self.clock.get_time_ns();

        for (id, book) in &self.books.books {
            if !self.book_instruments.contains(id) {
                continue;
            }

            self.l2_depths.with_current_request(
                id.symbol.as_str(),
                held[id].latest_request,
                |_| {
                    if self.unseeded_books.lock().remove(id) {
                        let deltas = book.to_deltas(book.ts_last, ts_init);
                        send(&self.sender, Data::BookDeltas(Box::new(deltas)));
                    }
                },
            );
        }
    }
}

fn send(sender: &EventSender<DataEvent>, data: Data) {
    if let Err(e) = sender.send(DataEvent::Data(data)) {
        log::error!("Failed to send Kraken Futures data: {e}");
    }
}

impl KrakenFuturesDataClient {
    pub(super) fn spawn_unified_handler(&mut self) -> anyhow::Result<()> {
        let FuturesFeed::Unified(ws_client) = &mut self.ws else {
            anyhow::bail!("The configured environment has no Unified WebSocket");
        };

        // Fails while a command holds a clone of the client, so held books are replayed after it
        let stream = ws_client
            .stream()
            .context("Failed to take futures WebSocket output receiver")?;
        let ws_client = ws_client.clone();
        let snapshot_timeout = Duration::from_secs(self.config.book_snapshot_timeout_secs);

        let mut session = UnifiedSession {
            sender: self.data_sender.clone(),
            instruments: Arc::clone(&self.instruments),
            quote_instruments: Arc::clone(&self.quote_instruments),
            book_instruments: Arc::clone(&self.book_instruments),
            unseeded_books: Arc::clone(&self.unseeded_books),
            last_quotes: Arc::clone(&self.last_quotes),
            l2_depths: ws_client.l2_depths_handle(),
            book_requests: ws_client.book_requests_handle(),
            books: L2BookState::new(ws_client.validate_l2_checksum())
                .with_snapshot_timeout(snapshot_timeout)
                .with_arrival_order(),
            book_sequence: 0,
            clock: self.clock,
        };

        let cancellation_token = self.cancellation_token.clone();
        let spawner = self.session_tasks.spawner()?;

        let future = async move {
            tokio::pin!(stream);
            let mut watchdog = tokio::time::interval(Duration::from_millis(100));
            watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                let resyncs = tokio::select! {
                    () = cancellation_token.cancelled() => {
                        log::debug!("Futures message handler cancelled");
                        break;
                    }
                    msg = stream.next() => {
                        let Some(msg) = msg else {
                            log::debug!("Futures WebSocket stream ended");
                            break;
                        };

                        session.handle(msg)
                    }
                    _ = watchdog.tick() => session.check_books(Instant::now()),
                };

                // Timing out a rate-limited write would put it at the back of the queue
                spawn_l2_resyncs(
                    &spawner,
                    &ws_client,
                    &mut session.books,
                    snapshot_timeout,
                    Duration::ZERO,
                    resyncs,
                );
            }
        };

        self.session_tasks
            .spawn(future)
            .context("failed to register Kraken Futures message handler")
    }

    // Opens or closes the book stream of `id` to match whether deltas or quotes hold it.
    //
    // The commands run in no fixed order, so each reads the holders when it runs. They take turns,
    // since two that both found the stream missing would each count as a holder of it.
    pub(super) fn align_book(&self, ws_client: &KrakenSpotWebSocketClient, id: InstrumentId) {
        let ws_client = ws_client.clone();
        let stream_align = Arc::clone(&self.stream_align);
        let quote_instruments = Arc::clone(&self.quote_instruments);
        let book_instruments = Arc::clone(&self.book_instruments);

        self.spawn_ws(
            async move {
                let _turn = stream_align.lock().await;
                let wanted = quote_instruments.contains(&id) || book_instruments.contains(&id);
                let held = ws_client
                    .l2_depths_handle()
                    .get(id.symbol.as_str())
                    .is_some();

                match (wanted, held) {
                    (true, false) => ws_client.subscribe_book(id, Some(BOOK_DEPTH)).await,
                    (false, true) => ws_client.unsubscribe_book(id).await,
                    _ => Ok(()),
                }
            },
            "align book",
        );
    }

    // Opens or closes the ticker of `id` to match whether mark prices or funding rates hold it.
    //
    // Takes turns as [`Self::align_book`] does. Without a session this does nothing, since the next
    // connect aligns every held ticker.
    pub(super) fn align_ticker(&self, ws_client: &KrakenSpotWebSocketClient, id: InstrumentId) {
        if !self.is_connected() {
            return;
        }

        let ws_client = ws_client.clone();
        let stream_align = Arc::clone(&self.stream_align);
        let mark_instruments = Arc::clone(&self.mark_instruments);
        let funding_instruments = Arc::clone(&self.funding_instruments);

        self.spawn_ws(
            async move {
                let _turn = stream_align.lock().await;
                let wanted = mark_instruments.contains(&id) || funding_instruments.contains(&id);
                let channel = KrakenWsChannel::Ticker;
                let symbol = id.symbol.inner();
                let held = ws_client.is_subscribed(channel, symbol);
                match (wanted, held) {
                    (true, false) => ws_client.subscribe(channel, vec![symbol], None).await,
                    (false, true) => ws_client.unsubscribe(channel, vec![symbol]).await,
                    _ => Ok(()),
                }
            },
            "align ticker",
        );
    }

    // Serves index price subscriptions from one REST request for all contracts.
    pub(super) fn spawn_index_price_poll(&self) -> anyhow::Result<()> {
        let http = self.http.clone();
        let sender = self.data_sender.clone();
        let instruments = Arc::clone(&self.instruments);
        let index_instruments = Arc::clone(&self.index_instruments);
        let instrument_publish_lock = Arc::clone(&self.instrument_publish_lock);
        let cancel = self.cancellation_token.clone();
        let clock = self.clock;

        self.session_tasks.spawn(async move {
            let mut interval = tokio::time::interval(INDEX_PRICE_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut failing = false;
            let mut unpriced = AHashSet::new();

            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {}
                }

                if index_instruments.load().is_empty() {
                    continue;
                }

                let request = Box::pin(
                    http.inner
                        .get_tickers_within(Some(REST_ATTEMPT_TIMEOUT_SECS)),
                );

                let Some(result) = cancel.run_until_cancelled(request).await else {
                    break;
                };

                let response = match result {
                    Ok(response) => response,
                    Err(e) if failing => {
                        log::debug!("Failed to poll Kraken Futures index prices: {e}");
                        continue;
                    }
                    Err(e) => {
                        // Once per outage, since the poll runs every second
                        log::warn!("Failed to poll Kraken Futures index prices: {e}");
                        failing = true;
                        continue;
                    }
                };

                failing = false;
                let mut prices = AHashMap::with_capacity(response.tickers.len());
                for ticker in &response.tickers {
                    prices
                        .entry(ticker.symbol.as_str())
                        .or_insert(ticker.index_price);
                }

                let _publish_guard = instrument_publish_lock.lock();

                if cancel.is_cancelled() {
                    break;
                }

                let ts_init = clock.get_time_ns();
                let ts_event = response
                    .server_time
                    .as_deref()
                    .and_then(|time| parse_rfc3339_timestamp(time, "serverTime").ok())
                    .unwrap_or(ts_init);
                let instruments = instruments.load();
                for id in index_instruments.load().iter() {
                    let price = instruments.get(id).and_then(|instrument| {
                        let index = prices.get(id.symbol.as_str()).copied().flatten()?;
                        Price::from_decimal_dp(index, instrument.price_precision()).ok()
                    });

                    let Some(price) = price else {
                        if unpriced.insert(*id) {
                            log::warn!("Kraken lists no index price for {id}");
                        }

                        continue;
                    };

                    unpriced.remove(id);
                    let update = IndexPriceUpdate::new(*id, price, ts_event, ts_init);

                    send(&sender, Data::IndexPrice(update));
                }
            }
        })?;

        Ok(())
    }
}

// Gives requested trades the ID and time the Unified WebSocket has for them.
//
// The data engine drops a live trade that a warm-up request also returns by these two fields, and
// the endpoint behind `request_trades` has neither. Trades too old to have a live copy after
// `requested_at` can keep what they came with.
pub(super) async fn match_trades_to_feed(
    http: &KrakenFuturesHttpClient,
    instrument_id: InstrumentId,
    trades: &mut [TradeTick],
    requested_at: UnixNanos,
) {
    let (Some(first), Some(last)) = (trades.first(), trades.last()) else {
        return;
    };

    let overlap_start = requested_at.saturating_sub(LIVE_TRADE_DELAY);
    if last.ts_event < overlap_start {
        return;
    }

    let from = first.ts_event.max(overlap_start);
    if let Err(e) = read_feed_ids(http, instrument_id.symbol.as_str(), trades, from).await {
        log::warn!(
            "Requested trades for {instrument_id} may repeat live ones, since their feed IDs could \
             not be read: {e}"
        );
    }
}

// Reads the trade history back to `from`, newest page first.
async fn read_feed_ids(
    http: &KrakenFuturesHttpClient,
    symbol: &str,
    trades: &mut [TradeTick],
    from: UnixNanos,
) -> anyhow::Result<()> {
    let mut last_time: Option<UnixNanos> = None;

    loop {
        let page = http
            .inner
            .get_trade_history(symbol, last_time, Some(REST_ATTEMPT_TIMEOUT_SECS))
            .await?;
        let oldest = apply_feed_ids(&page.history, trades)
            .filter(|oldest| *oldest >= from && page.history.len() >= TRADE_HISTORY_PAGE);

        let Some(oldest) = oldest else {
            return Ok(());
        };

        anyhow::ensure!(
            last_time.is_none_or(|last_time| oldest < last_time),
            "the history does not lead further back"
        );

        // Kraken returns the trades before `lastTime`, and the next page can hold others of the
        // same instant
        let next = oldest + DurationNanos::new(1);
        if last_time == Some(next) {
            log::warn!(
                "Requested trades for {symbol} may repeat live ones, since Kraken lists at most \
                 {TRADE_HISTORY_PAGE} trades of one instant"
            );
            last_time = Some(oldest);
        } else {
            last_time = Some(next);
        }
    }
}

fn apply_feed_ids(history: &[FuturesHistoryTrade], trades: &mut [TradeTick]) -> Option<UnixNanos> {
    let mut streamed = AHashMap::with_capacity(history.len());
    let mut oldest = None;

    for trade in history {
        let Ok(time) = parse_rfc3339_timestamp(&trade.time, "history.time") else {
            continue;
        };

        // A row without identifiers still advances the history cursor
        oldest = Some(time.min(oldest.unwrap_or(time)));

        if let Some(uid) = trade.uid.as_deref()
            && let Some(sequence) = trade.sequence_id.as_deref()
            && let Ok(uid) = TradeId::new_checked(uid)
            && let Ok(id) = TradeId::new_checked(sequence)
        {
            streamed.insert(uid, (id, time));
        }
    }

    for trade in trades {
        if let Some((trade_id, ts_event)) = streamed.get(&trade.trade_id) {
            trade.trade_id = *trade_id;
            trade.ts_event = *ts_event;
        }
    }

    oldest
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroUsize,
        ops::Range,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use axum::{
        Json, Router,
        extract::{
            Query, State,
            ws::{Message, WebSocket, WebSocketUpgrade},
        },
        http::StatusCode,
        response::{IntoResponse, Response},
        routing::get,
    };
    use jiff::Timestamp;
    use nautilus_common::{
        live::runner::replace_data_event_sender,
        messages::data::{
            DataResponse, RequestTrades, SubscribeBookDeltas, SubscribeFundingRates,
            SubscribeIndexPrices, SubscribeMarkPrices, SubscribeQuotes, SubscribeTrades,
            UnsubscribeBookDeltas, UnsubscribeFundingRates, UnsubscribeIndexPrices,
            UnsubscribeMarkPrices, UnsubscribeQuotes,
        },
    };
    use nautilus_core::UUID4;
    use nautilus_model::{
        data::BookOrder,
        enums::{BookAction, BookType, OrderSide, RecordFlag},
        orderbook::OrderBook,
        types::Quantity,
    };
    use rstest::rstest;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        common::{
            consts::{KRAKEN_CLIENT_ID, KRAKEN_FUTURES_WS_URL},
            enums::KrakenProductType,
            parse::parse_futures_instrument,
        },
        http::models::FuturesInstrumentsResponse,
        websocket::spot_v2::{
            level_2::{BookRequest, compute_checksum},
            messages::KrakenWsRawMessage,
        },
    };

    const XBT: &str = "PF_XBTUSD";
    const WAIT: Duration = Duration::from_secs(5);
    const START: UnixNanos = UnixNanos::new(1_798_462_000_000_000_000);
    const CAPTURED_TRADE_TIME: &str = "2026-12-28T12:29:14.978Z";

    fn xbt() -> InstrumentId {
        InstrumentId::from("PF_XBTUSD.KRAKEN")
    }

    fn eth() -> InstrumentId {
        InstrumentId::from("FF_ETHUSD_270326.KRAKEN")
    }

    fn definitions() -> Vec<InstrumentAny> {
        let response: FuturesInstrumentsResponse = serde_json::from_str(include_str!(
            "../../../test_data/http_futures_instruments_unified.json"
        ))
        .unwrap();

        response
            .instruments
            .iter()
            .map(|definition| parse_futures_instrument(definition, START, START).unwrap())
            .collect()
    }

    fn book_data(message: &Value) -> KrakenSpotWsMessage {
        let raw: KrakenWsRawMessage = serde_json::from_value(message.clone()).unwrap();

        KrakenSpotWsMessage::Book {
            data: raw
                .data
                .iter()
                .map(|row| serde_json::from_str(row.get()).unwrap())
                .collect(),
            is_snapshot: message["type"] == "snapshot",
        }
    }

    fn captured_snapshot() -> Value {
        serde_json::from_str(include_str!(
            "../../../test_data/ws_unified_book_snapshot.json"
        ))
        .unwrap()
    }

    fn captured_updates() -> Vec<Value> {
        serde_json::from_str(include_str!(
            "../../../test_data/ws_unified_book_updates.json"
        ))
        .unwrap()
    }

    fn checksum(book: &OrderBook) -> u32 {
        compute_checksum(book, 0, 4, &mut String::new(), &mut String::new())
    }

    fn event_data(event: DataEvent) -> Data {
        match event {
            DataEvent::Data(data) => data,
            other => panic!("unexpected event: {other:?}"),
        }
    }

    // The kinds of a run of events, with the deltas marked as a snapshot or an update.
    fn kinds(events: &[Data]) -> Vec<&'static str> {
        events
            .iter()
            .map(|event| match event {
                Data::Quote(_) => "quote",
                Data::BookDeltas(deltas) if deltas.deltas[0].action == BookAction::Clear => {
                    "snapshot"
                }
                Data::BookDeltas(_) => "update",
                Data::Trade(_) => "trade",
                Data::MarkPrice(_) => "mark",
                Data::FundingRate(_) => "funding",
                Data::IndexPrice(_) => "index",
                other => panic!("unexpected data: {other:?}"),
            })
            .collect()
    }

    // A session without a socket, fed the messages the handler would pass on.
    struct Harness {
        session: UnifiedSession,
        receiver: tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    }

    impl Harness {
        fn new(quotes: bool, deltas: bool) -> Self {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let instruments = Arc::new(AtomicMap::new());
            for instrument in definitions() {
                instruments.insert(instrument.id(), instrument);
            }

            let harness = Self {
                session: UnifiedSession {
                    sender: sender.into(),
                    instruments,
                    quote_instruments: Arc::new(AtomicSet::new()),
                    book_instruments: Arc::new(AtomicSet::new()),
                    unseeded_books: Arc::new(Mutex::new(AHashSet::new())),
                    last_quotes: Arc::new(DashMap::new()),
                    l2_depths: L2Depths::default(),
                    book_requests: Arc::new(Mutex::new(AHashMap::new())),
                    books: L2BookState::new(true).with_arrival_order(),
                    book_sequence: 0,
                    clock: Box::leak(Box::new(AtomicTime::new(false, START))),
                },
                receiver,
            };

            if quotes {
                harness.session.quote_instruments.insert(xbt());
            }

            if deltas {
                harness.join_deltas();
            }

            harness
        }

        fn synced(quotes: bool, deltas: bool) -> Self {
            let mut harness = Self::new(quotes, deltas);
            harness.subscribe(1);
            harness.answer(1, None);
            assert!(harness.book(&captured_snapshot()).is_empty());
            harness.events();
            harness
        }

        // Holds the book for deltas, as `subscribe_book_deltas` does.
        fn join_deltas(&self) {
            self.session.unseeded_books.lock().insert(xbt());
            self.session.book_instruments.insert(xbt());
        }

        fn leave_deltas(&self) {
            self.session.book_instruments.remove(&xbt());
            self.session.unseeded_books.lock().remove(&xbt());
        }

        fn subscribe(&self, request: u64) {
            self.session.l2_depths.insert(XBT, BOOK_DEPTH, request);
            self.session
                .book_requests
                .lock()
                .insert(request, BookRequest::new(Ustr::from(XBT)));
        }

        fn answer(&mut self, request: u64, error: Option<&str>) -> Vec<L2ResyncRequest> {
            self.session.handle(KrakenSpotWsMessage::SubscriptionAck {
                req_id: Some(request),
                symbol: None,
                success: error.is_none(),
                error: error.map(str::to_string),
            })
        }

        fn book(&mut self, message: &Value) -> Vec<L2ResyncRequest> {
            self.session.handle(book_data(message))
        }

        // An update with the checksum the local book has once `bids` and `asks` are applied.
        fn valid_update(&self, bids: Value, asks: Value) -> Value {
            let mut update = captured_updates().pop().unwrap();
            update["data"][0]["bids"] = bids;
            update["data"][0]["asks"] = asks;
            let mut expected = self.session.books.books[&xbt()].clone();

            for (levels, side) in [("bids", OrderSide::Buy), ("asks", OrderSide::Sell)] {
                for level in update["data"][0][levels].as_array().unwrap() {
                    let order = BookOrder::new(
                        side,
                        Price::from(level["price"].to_string().as_str()),
                        Quantity::from(level["qty"].to_string().as_str()),
                        0,
                    );

                    if order.size.is_zero() {
                        expected.delete(order, 0, 0, START);
                    } else {
                        expected.update(order, 0, 0, START);
                    }
                }
            }

            update["data"][0]["checksum"] = json!(checksum(&expected));
            update
        }

        fn events(&mut self) -> Vec<Data> {
            std::iter::from_fn(|| self.receiver.try_recv().ok())
                .map(event_data)
                .collect()
        }
    }

    fn assert_last_flag(deltas: &OrderBookDeltas) {
        let last = RecordFlag::F_LAST as u8;
        let flagged: Vec<_> = deltas
            .deltas
            .iter()
            .map(|delta| delta.flags & last != 0)
            .collect();
        let mut expected = vec![false; flagged.len()];
        *expected.last_mut().unwrap() = true;

        assert_eq!(flagged, expected);
    }

    #[rstest]
    #[case::both(true, true, &["quote", "snapshot"], &["update"])]
    #[case::quotes_only(true, false, &["quote"], &[])]
    #[case::deltas_only(false, true, &["snapshot"], &["update"])]
    fn test_book_publishes_what_its_holders_asked_for(
        #[case] quotes: bool,
        #[case] deltas: bool,
        #[case] on_snapshot: &[&str],
        #[case] on_update: &[&str],
    ) {
        let mut harness = Harness::new(quotes, deltas);
        harness.subscribe(1);
        harness.answer(1, None);

        assert!(harness.book(&captured_snapshot()).is_empty());
        let events = harness.events();
        assert_eq!(kinds(&events), on_snapshot);

        for event in &events {
            match event {
                Data::Quote(quote) => {
                    assert_eq!(quote.bid_price, Price::from("48249"));
                    assert_eq!(quote.ask_price, Price::from("48250"));
                    assert_eq!(quote.bid_size, Quantity::from("0.0638"));
                    assert_eq!(quote.ask_size, Quantity::from("1.3369"));
                }
                Data::BookDeltas(deltas) => {
                    assert_eq!(deltas.deltas.len(), 201);
                    assert_last_flag(deltas);
                }
                other => panic!("unexpected data: {other:?}"),
            }
        }

        // Kraken stamped the first of these before the snapshot
        for update in captured_updates() {
            assert!(harness.book(&update).is_empty());
            assert_eq!(kinds(&harness.events()), on_update);
        }
    }

    #[rstest]
    fn test_empty_snapshot_publishes_a_single_clear() {
        let mut harness = Harness::new(true, true);
        harness.subscribe(1);
        harness.answer(1, None);
        let mut snapshot = captured_snapshot();
        snapshot["data"][0]["bids"] = json!([]);
        snapshot["data"][0]["asks"] = json!([]);
        snapshot["data"][0]["checksum"] = json!(0);

        assert!(harness.book(&snapshot).is_empty());

        let events = harness.events();
        assert_eq!(kinds(&events), ["snapshot"]);

        let Data::BookDeltas(deltas) = &events[0] else {
            unreachable!()
        };

        assert_eq!(deltas.deltas.len(), 1);
        assert_last_flag(deltas);
    }

    #[rstest]
    #[case::one_level(json!([{"price": 48249, "qty": 2.5}]), json!([]), 1)]
    #[case::both_sides(
        json!([{"price": 48249, "qty": 2.5}]),
        json!([{"price": 48250, "qty": 0}, {"price": 48252, "qty": 3}]),
        3
    )]
    #[case::repeated_price(
        json!([{"price": 48249, "qty": 2.5}, {"price": 48249, "qty": 0.5}]),
        json!([]),
        2
    )]
    fn test_update_publishes_every_level(
        #[case] bids: Value,
        #[case] asks: Value,
        #[case] expected: usize,
    ) {
        let mut harness = Harness::synced(false, true);
        let update = harness.valid_update(bids, asks);

        assert!(harness.book(&update).is_empty());

        let events = harness.events();
        assert_eq!(kinds(&events), ["update"]);

        let Data::BookDeltas(deltas) = &events[0] else {
            unreachable!()
        };

        assert_eq!(deltas.deltas.len(), expected);
        assert_last_flag(deltas);
    }

    #[rstest]
    fn test_frames_before_the_answer_are_dropped() {
        let mut harness = Harness::new(true, true);
        harness.subscribe(1);

        assert!(harness.book(&captured_snapshot()).is_empty());
        assert!(harness.book(&captured_updates()[0]).is_empty());
        assert!(harness.events().is_empty());

        harness.answer(1, None);
        harness.book(&captured_snapshot());
        assert_eq!(kinds(&harness.events()), ["quote", "snapshot"]);
    }

    #[rstest]
    #[case::corrupt_snapshot(captured_snapshot())]
    #[case::missing_snapshot(captured_updates().remove(0))]
    fn test_failed_initial_book_releases_the_request(#[case] mut frame: Value) {
        let mut harness = Harness::new(true, true);
        harness.session.books = L2BookState::new(true)
            .with_snapshot_timeout(Duration::ZERO)
            .with_arrival_order();
        harness.subscribe(1);
        drop(
            harness
                .session
                .book_requests
                .lock()
                .get_mut(&1)
                .unwrap()
                .start_write(),
        );
        harness.answer(1, None);
        frame["data"][0]["checksum"] = json!(1);

        let requests = harness.book(&frame);

        assert!(harness.session.book_requests.lock().is_empty());
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].instrument_id, xbt());
        assert!(harness.events().is_empty());
    }

    // The quote is sent again with the replacement book even when it has not changed, since
    // consumers cannot tell a quote that still holds from one that went stale.
    #[rstest]
    fn test_checksum_mismatch_stops_the_book_until_a_new_snapshot() {
        let mut harness = Harness::synced(true, true);
        let mut corrupt = captured_updates().remove(0);
        corrupt["data"][0]["checksum"] = json!(1);

        let resyncs = harness.book(&corrupt);
        assert_eq!(resyncs.len(), 1);
        assert_eq!(resyncs[0].instrument_id, xbt());
        assert!(harness.events().is_empty());

        // One owner: neither the frames of the broken stream nor the watchdog asks again
        let _recovery = harness
            .session
            .books
            .sync
            .get_mut(xbt())
            .unwrap()
            .claim()
            .unwrap();
        assert!(harness.book(&captured_updates()[1]).is_empty());
        assert!(harness.session.check_books(Instant::now()).is_empty());
        assert!(harness.events().is_empty());

        harness.subscribe(2);
        harness.answer(2, None);
        assert!(harness.book(&captured_snapshot()).is_empty());
        assert_eq!(kinds(&harness.events()), ["quote", "snapshot"]);
    }

    #[rstest]
    #[case::unknown_symbol("Currency pair not supported PF_XBTUSD")]
    #[case::still_subscribed("Already subscribed to PF_XBTUSD")]
    fn test_refused_book_is_requested_again_at_the_snapshot_deadline(#[case] error: &str) {
        let mut harness = Harness::new(true, true);
        harness.subscribe(1);

        assert!(harness.answer(1, Some(error)).is_empty());
        assert!(harness.book(&captured_snapshot()).is_empty());
        assert!(harness.events().is_empty());

        let late = Instant::now() + Duration::from_secs(60);
        assert_eq!(harness.session.check_books(late).len(), 1);
    }

    #[rstest]
    #[case::bounded(10, 1)]
    #[case::disabled(0, 0)]
    fn test_missing_snapshot_is_requested_once(#[case] timeout: u64, #[case] expected: usize) {
        let mut harness = Harness::new(true, true);
        harness.session.books = L2BookState::new(true)
            .with_snapshot_timeout(Duration::from_secs(timeout))
            .with_arrival_order();
        harness.subscribe(1);
        harness.answer(1, None);
        let now = Instant::now();

        assert!(harness.session.check_books(now).is_empty());

        let late = now + Duration::from_secs(60);
        assert_eq!(harness.session.check_books(late).len(), expected);
    }

    // The write ends when it is sent, fails or is dropped. Kraken may never answer it, so the
    // deadline must run from there.
    #[rstest]
    #[case::bounded(10, 1)]
    #[case::disabled(0, 0)]
    #[tokio::test(start_paused = true)]
    async fn test_snapshot_deadline_starts_when_the_write_ends(
        #[case] timeout: u64,
        #[case] expected: usize,
    ) {
        let mut harness = Harness::new(true, true);
        harness.session.books = L2BookState::new(true)
            .with_snapshot_timeout(Duration::from_secs(timeout))
            .with_arrival_order();
        harness.subscribe(1);
        let write = harness
            .session
            .book_requests
            .lock()
            .get_mut(&1)
            .unwrap()
            .start_write();
        assert!(harness.session.check_books(Instant::now()).is_empty());
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(harness.session.check_books(Instant::now()).is_empty());
        tokio::time::advance(Duration::from_millis(90)).await;
        drop(write);
        let deadline = Instant::now() + Duration::from_secs(10);

        assert!(
            harness
                .session
                .check_books(deadline - Duration::from_nanos(1))
                .is_empty()
        );
        assert_eq!(harness.session.check_books(deadline).len(), expected);
        assert_eq!(
            harness.session.book_requests.lock().contains_key(&1),
            timeout == 0
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum Join {
        Pending,
        Busy,
        Quiet,
        Rejoined,
        Recovering,
    }

    // Deltas that join a book held for quotes must start from a whole book, whatever its state.
    #[rstest]
    #[case::pending(Join::Pending)]
    #[case::busy(Join::Busy)]
    #[case::quiet(Join::Quiet)]
    #[case::rejoined(Join::Rejoined)]
    #[case::recovering(Join::Recovering)]
    fn test_deltas_join_a_quotes_book(#[case] join: Join) {
        let mut harness = match join {
            Join::Pending => Harness::new(true, false),
            Join::Rejoined => Harness::synced(true, true),
            _ => Harness::synced(true, false),
        };

        match join {
            Join::Pending => {
                harness.subscribe(1);
                harness.answer(1, None);
                harness.join_deltas();
                assert!(harness.session.check_books(Instant::now()).is_empty());
                assert!(harness.events().is_empty());
                harness.book(&captured_snapshot());
            }
            Join::Busy => {
                harness.join_deltas();
                harness.book(&captured_updates()[0]);
            }
            Join::Quiet => {
                harness.join_deltas();
                harness.session.check_books(Instant::now());
            }
            Join::Rejoined => {
                harness.leave_deltas();
                harness.book(&captured_updates()[0]);
                assert!(harness.events().is_empty());
                harness.join_deltas();
                harness.book(&captured_updates()[1]);
            }
            Join::Recovering => {
                let mut corrupt = captured_updates().remove(0);
                corrupt["data"][0]["checksum"] = json!(1);
                harness.book(&corrupt);
                harness.join_deltas();
                harness.session.check_books(Instant::now());
                assert!(harness.events().is_empty());
                harness.subscribe(2);
                harness.answer(2, None);
                harness.book(&captured_snapshot());
            }
        }

        let events = harness.events();

        let Some(Data::BookDeltas(seed)) = events.last() else {
            panic!("expected deltas last: {events:?}");
        };

        assert_eq!(kinds(&events[events.len() - 1..]), ["snapshot"]);
        assert_last_flag(seed);
        let mut consumer = OrderBook::new(xbt(), BookType::L2_MBP);
        consumer.apply_deltas(seed).unwrap();

        // Only one snapshot is sent, and the updates after it fit the consumer's book
        harness.session.check_books(Instant::now());

        for update in &captured_updates()[2..] {
            harness.book(update);
        }

        let events = harness.events();
        assert_eq!(kinds(&events), ["update"; 4]);

        for event in &events {
            let Data::BookDeltas(deltas) = event else {
                unreachable!()
            };

            consumer.apply_deltas(deltas).unwrap();
        }

        let local = &harness.session.books.books[&xbt()];
        assert_eq!(
            consumer.bids_as_map(None),
            local.bids_as_map(None),
            "bids differ"
        );
        assert_eq!(
            consumer.asks_as_map(None),
            local.asks_as_map(None),
            "asks differ"
        );
    }

    #[rstest]
    fn test_quiet_book_seed_requires_the_current_request() {
        let mut harness = Harness::synced(true, false);
        harness.join_deltas();
        let session = &harness.session;
        let held = held_l2_subscriptions(&session.l2_depths, &session.instruments);
        session.l2_depths.retire_requests(2);

        session.seed_books(&held);

        assert!(session.unseeded_books.lock().contains(&xbt()));
        assert!(harness.events().is_empty());
    }

    #[rstest]
    fn test_reconnect_drops_the_books_and_quotes_of_the_old_connection() {
        let mut harness = Harness::synced(true, true);

        harness.session.handle(KrakenSpotWsMessage::Reconnected);
        harness.book(&captured_updates()[0]);
        assert!(harness.events().is_empty());

        harness.subscribe(2);
        harness.answer(2, None);
        assert!(harness.session.book_requests.lock().contains_key(&2));

        harness.book(&captured_snapshot());
        assert!(harness.session.book_requests.lock().is_empty());
        assert_eq!(kinds(&harness.events()), ["quote", "snapshot"]);

        // The eleventh bid is outside the ten levels covered by the checksum.
        let update = harness.valid_update(json!([{"price": 48239, "qty": 3.25}]), json!([]));
        assert!(harness.book(&update).is_empty());
        let events = harness.events();
        assert_eq!(kinds(&events), ["update"]);

        let Data::BookDeltas(deltas) = &events[0] else {
            unreachable!()
        };

        assert_eq!(deltas.deltas.len(), 1);
        assert_eq!(deltas.deltas[0].order.price, Price::from("48239"));
        assert_eq!(deltas.deltas[0].order.size, Quantity::from("3.25"));
    }

    #[rstest]
    fn test_retry_between_replay_ack_and_snapshot_accepts_the_book() {
        let mut harness = Harness::new(true, true);
        harness.subscribe(1);
        harness.answer(1, None);
        let generation = harness
            .session
            .l2_depths
            .subscription(XBT)
            .unwrap()
            .generation;
        let episode = harness
            .session
            .books
            .sync
            .get_mut(xbt())
            .unwrap()
            .claim()
            .unwrap();
        harness
            .session
            .l2_depths
            .register_recovery(Ustr::from(XBT), generation, &episode);
        harness.session.handle(KrakenSpotWsMessage::Reconnected);
        harness.session.l2_depths.begin_replay(XBT, 2).unwrap();
        harness
            .session
            .book_requests
            .lock()
            .insert(2, BookRequest::new(Ustr::from(XBT)));
        harness.answer(2, None);
        assert!(episode.begin_replacement());

        harness.book(&captured_snapshot());

        assert!(episode.is_accepted());
        assert_eq!(kinds(&harness.events()), ["quote", "snapshot"]);
    }

    #[rstest]
    fn test_ticker_and_trades_publish_per_contract() {
        let mut harness = Harness::new(false, false);

        for json in [
            include_str!("../../../test_data/ws_unified_ticker_perpetual.json"),
            include_str!("../../../test_data/ws_unified_ticker_fixed_maturity.json"),
        ] {
            let raw: KrakenWsRawMessage = serde_json::from_str(json).unwrap();
            let ticker = serde_json::from_str(raw.data[0].get()).unwrap();
            harness
                .session
                .handle(KrakenSpotWsMessage::DerivativesTicker(vec![ticker]));
        }

        assert_eq!(kinds(&harness.events()), ["mark", "funding", "mark"]);

        let raw: KrakenWsRawMessage =
            serde_json::from_str(include_str!("../../../test_data/ws_unified_trade.json")).unwrap();
        let trade: crate::websocket::spot_v2::messages::KrakenWsTradeData =
            serde_json::from_str(raw.data[0].get()).unwrap();
        harness
            .session
            .handle(KrakenSpotWsMessage::Trade(vec![trade.clone(), trade]));
        let events = harness.events();
        assert_eq!(kinds(&events), ["trade", "trade"]);
        assert!(matches!(&events[0], Data::Trade(tick) if tick.trade_id.as_str() == "19452773"));
    }

    #[rstest]
    fn test_unknown_instruments_are_skipped() {
        let mut harness = Harness::new(true, true);
        harness.subscribe(1);
        harness.answer(1, None);
        harness.session.instruments.store(AHashMap::new());

        let raw: KrakenWsRawMessage = serde_json::from_str(include_str!(
            "../../../test_data/ws_unified_ticker_perpetual.json"
        ))
        .unwrap();
        let ticker = serde_json::from_str(raw.data[0].get()).unwrap();
        harness
            .session
            .handle(KrakenSpotWsMessage::DerivativesTicker(vec![ticker]));
        let raw: KrakenWsRawMessage =
            serde_json::from_str(include_str!("../../../test_data/ws_unified_trade.json")).unwrap();
        let trade = serde_json::from_str(raw.data[0].get()).unwrap();
        harness
            .session
            .handle(KrakenSpotWsMessage::Trade(vec![trade]));

        assert!(harness.book(&captured_snapshot()).is_empty());
        assert!(harness.events().is_empty());
    }

    #[derive(Clone, Copy, Debug)]
    enum History {
        Served,
        Refused,
        // Never answers the first request.
        HangingOnce,
        // Answers every request with the newest trades.
        Unpaged,
        // Lists only the first captured trade.
        FirstTradeOnly,
        Paged,
    }

    #[derive(Clone, Copy, Debug)]
    struct RecentTrade {
        sequence_id: u64,
        time: Timestamp,
    }

    impl RecentTrade {
        fn uid(&self) -> String {
            format!("00000000-0000-4000-8000-{:012}", self.sequence_id)
        }
    }

    struct VenueState {
        // Each request with the number of the connection it came on.
        requests: tokio::sync::mpsc::UnboundedSender<(usize, Value, Instant)>,
        // Frames for the open connection; dropping the sender closes it.
        socket: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
        instruments: Mutex<Value>,
        tickers: Mutex<Value>,
        // Answers with a status the HTTP client does not retry.
        fail_tickers: AtomicBool,
        history: Mutex<History>,
        // Replaces the captured trades of both trade endpoints unless it is empty.
        recent_trades: Mutex<Vec<RecentTrade>>,
        history_requests: AtomicUsize,
        hold_executions: AtomicBool,
        execution_requests: AtomicUsize,
        hold_tickers: AtomicBool,
        ticker_requests: AtomicUsize,
        connections: AtomicUsize,
    }

    // Kraken's Futures REST and Unified WebSocket endpoints on one local port.
    struct Venue {
        url: String,
        state: Arc<VenueState>,
        requests: tokio::sync::mpsc::UnboundedReceiver<(usize, Value, Instant)>,
    }

    async fn serve_tickers(State(state): State<Arc<VenueState>>) -> Response {
        state.ticker_requests.fetch_add(1, Ordering::SeqCst);

        while state.hold_tickers.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        if state.fail_tickers.load(Ordering::SeqCst) {
            return StatusCode::FORBIDDEN.into_response();
        }

        let tickers = state.tickers.lock().clone();
        Json(tickers).into_response()
    }

    async fn serve_executions(
        State(state): State<Arc<VenueState>>,
        Query(query): Query<AHashMap<String, String>>,
    ) -> Response {
        state.execution_requests.fetch_add(1, Ordering::SeqCst);

        while state.hold_executions.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let captured = include_str!("../../../test_data/http_futures_executions_unified.json");
        let mut response: Value = serde_json::from_str(captured).unwrap();
        let recent = state.recent_trades.lock().clone();
        if !recent.is_empty() {
            let captured = response["elements"][0].clone();
            let elements = recent.iter().map(|trade| {
                let mut element = captured.clone();
                let execution = &mut element["event"]["Execution"]["execution"];
                execution["uid"] = json!(trade.uid());
                execution["timestamp"] = json!(trade.time.as_millisecond());
                element
            });

            response["elements"] = elements.collect();
        }

        if matches!(*state.history.lock(), History::Paged) {
            let rows = response["elements"].as_array_mut().unwrap();

            // The two matched trades straddle the page boundary. The unmatched one comes last.
            if query
                .get("continuation_token")
                .is_some_and(|token| token == "next")
            {
                rows.remove(1);
                rows.reverse();
            } else {
                rows.truncate(2);
                let earlier = &mut rows[0]["event"]["Execution"]["execution"];
                earlier["uid"] = json!("earlier");
                earlier["timestamp"] = json!(1_798_460_954_977_i64);
                response["continuationToken"] = json!("next");
            }
        }

        // Kraken returns the executions at or after `since` and before `before`
        let bound = |name: &str| query.get(name).map(|value| value.parse::<i64>().unwrap());
        let since = bound("since").unwrap_or(i64::MIN);
        let before = bound("before").unwrap_or(i64::MAX);
        response["elements"]
            .as_array_mut()
            .unwrap()
            .retain(|element| {
                let execution = &element["event"]["Execution"]["execution"];
                let time = execution["timestamp"].as_i64().unwrap();
                time >= since && time < before
            });

        Json(response).into_response()
    }

    // Serves the 100 newest trades before `lastTime`, as Kraken does.
    fn history_page(recent: &[RecentTrade], last_time: Option<&String>) -> Value {
        let before = last_time.map(|time| time.parse::<Timestamp>().unwrap());
        let mut page: Vec<_> = recent
            .iter()
            .rev()
            .filter(|trade| before.is_none_or(|before| trade.time < before))
            .take(100)
            .map(|trade| {
                json!({
                    "time": trade.time.to_string(),
                    "uid": trade.uid(),
                    "sequence_id": trade.sequence_id.to_string(),
                })
            })
            .collect();

        page.reverse();
        json!({"result": "success", "history": page})
    }

    async fn serve_history(
        State(state): State<Arc<VenueState>>,
        Query(query): Query<AHashMap<String, String>>,
    ) -> Response {
        let previous = state.history_requests.fetch_add(1, Ordering::SeqCst);
        let recent = state.recent_trades.lock().clone();
        let history = *state.history.lock();

        if !recent.is_empty() {
            if matches!(history, History::HangingOnce) && previous == 1 {
                return std::future::pending().await;
            }

            let last_time = query.get("lastTime");
            let last_time = last_time.filter(|_| !matches!(history, History::Unpaged));
            return Json(history_page(&recent, last_time)).into_response();
        }

        match history {
            History::HangingOnce if previous == 0 => std::future::pending().await,
            History::Served | History::HangingOnce | History::Unpaged | History::Paged => {
                include_str!("../../../test_data/http_futures_trade_history.json").into_response()
            }
            History::Refused => StatusCode::FORBIDDEN.into_response(),
            History::FirstTradeOnly => Json(json!({
                "result": "success",
                "history": [{
                    "time": "2026-12-28T12:29:14.978413349Z",
                    "uid": "4869708f-57ec-41ee-8afe-8227a457af86",
                    "sequence_id": "119637461",
                }],
            }))
            .into_response(),
        }
    }

    async fn serve_socket(mut socket: WebSocket, state: Arc<VenueState>) {
        let (sender, mut frames) = tokio::sync::mpsc::unbounded_channel();
        *state.socket.lock() = Some(sender);
        let connection = state.connections.fetch_add(1, Ordering::SeqCst) + 1;

        loop {
            tokio::select! {
                frame = frames.recv() => {
                    let Some(frame) = frame else { break };

                    if socket.send(Message::text(frame)).await.is_err() {
                        break;
                    }
                }
                message = socket.recv() => {
                    let Some(Ok(message)) = message else { break };

                    if let Message::Text(text) = message
                        && let Ok(request) = serde_json::from_str::<Value>(&text)
                        && request["method"] != "ping"
                    {
                        let _ = state.requests.send((connection, request, Instant::now()));
                    }
                }
            }
        }
    }

    impl Venue {
        async fn start() -> Self {
            let (sender, requests) = tokio::sync::mpsc::unbounded_channel();

            let state = Arc::new(VenueState {
                requests: sender,
                socket: Mutex::new(None),
                instruments: Mutex::new(
                    serde_json::from_str(include_str!(
                        "../../../test_data/http_futures_instruments_unified.json"
                    ))
                    .unwrap(),
                ),
                tickers: Mutex::new(
                    serde_json::from_str(include_str!(
                        "../../../test_data/http_futures_tickers_unified.json"
                    ))
                    .unwrap(),
                ),
                fail_tickers: AtomicBool::new(false),
                history: Mutex::new(History::Served),
                recent_trades: Mutex::new(Vec::new()),
                history_requests: AtomicUsize::new(0),
                hold_executions: AtomicBool::new(false),
                execution_requests: AtomicUsize::new(0),
                hold_tickers: AtomicBool::new(false),
                ticker_requests: AtomicUsize::new(0),
                connections: AtomicUsize::new(0),
            });

            let app = Router::new()
                .route(
                    "/derivatives/api/v3/instruments",
                    get(|State(state): State<Arc<VenueState>>| async move {
                        Json(state.instruments.lock().clone())
                    }),
                )
                .route("/derivatives/api/v3/tickers", get(serve_tickers))
                .route("/derivatives/api/v3/history", get(serve_history))
                .route(
                    "/api/history/v3/market/PF_XBTUSD/executions",
                    get(serve_executions),
                )
                .route(
                    "/ws",
                    get(
                        |upgrade: WebSocketUpgrade, State(state): State<Arc<VenueState>>| async {
                            upgrade.on_upgrade(|socket| serve_socket(socket, state))
                        },
                    ),
                )
                .with_state(Arc::clone(&state));

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = listener.local_addr().unwrap().to_string();

            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            Self {
                url,
                state,
                requests,
            }
        }

        fn config(&self, environment: KrakenEnvironment) -> KrakenDataClientConfig {
            KrakenDataClientConfig {
                product_type: KrakenProductType::Futures,
                environment,
                base_url: Some(format!("http://{}", self.url)),
                ws_public_url: Some(format!("ws://{}/ws", self.url)),
                ..Default::default()
            }
        }

        fn client(
            &self,
            environment: KrakenEnvironment,
        ) -> (
            KrakenFuturesDataClient,
            tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        ) {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            replace_data_event_sender(sender);
            let client =
                KrakenFuturesDataClient::new(*KRAKEN_CLIENT_ID, self.config(environment)).unwrap();
            (client, receiver)
        }

        async fn request(&mut self) -> Value {
            self.numbered_request().await.1
        }

        async fn numbered_request(&mut self) -> (usize, Value, Instant) {
            tokio::time::timeout(WAIT, self.requests.recv())
                .await
                .expect("no request in time")
                .unwrap()
        }

        // Confirms a book `request` and, if it subscribes, answers with a snapshot.
        fn serve_book(&self, request: &Value) {
            let symbol = &request["params"]["symbol"][0];
            self.send(&json!({
                "method": request["method"],
                "req_id": request["req_id"],
                "result": {"channel": "book", "depth": 1000, "symbol": symbol},
                "success": true,
                "time_in": "2026-12-28T12:45:01.400665Z",
                "time_out": "2026-12-28T12:45:01.400769Z",
            }));

            if request["method"] == "subscribe" {
                let mut snapshot = captured_snapshot();
                snapshot["data"][0]["symbol"] = symbol.clone();
                self.send(&snapshot);
            }
        }

        // The next request, which must be `method` for the XBT book, confirmed as Kraken does.
        async fn book_request(&mut self, method: &str) -> u64 {
            let request = self.request().await;
            assert_eq!(request["method"], method, "{request}");
            assert_eq!(request["params"]["channel"], "book", "{request}");
            assert_eq!(request["params"]["asset_class"], "derivatives", "{request}");
            assert_eq!(request["params"]["symbol"], json!([XBT]), "{request}");
            assert_eq!(request["params"]["depth"], BOOK_DEPTH, "{request}");
            self.send(&json!({
                "method": method,
                "req_id": request["req_id"],
                "result": {"channel": "book", "depth": 1000, "snapshot": true, "symbol": XBT},
                "success": true,
                "time_in": "2026-12-28T12:45:01.400665Z",
                "time_out": "2026-12-28T12:45:01.400769Z",
            }));
            request["req_id"].as_u64().unwrap()
        }

        async fn assert_silent(&mut self) {
            let request =
                tokio::time::timeout(Duration::from_millis(300), self.requests.recv()).await;
            assert!(request.is_err(), "unexpected request: {request:?}");
        }

        fn send(&self, frame: &Value) {
            let socket = self.state.socket.lock();
            socket.as_ref().unwrap().send(frame.to_string()).unwrap();
        }

        // Lists `count` more contracts with the terms of XBT.
        fn list_contracts(&self, count: usize) -> Vec<InstrumentId> {
            let mut page = self.state.instruments.lock();
            let rows = page["instruments"].as_array_mut().unwrap();
            let terms = rows.iter().find(|row| row["symbol"] == XBT).unwrap();
            let mut row = terms.clone();

            (0..count)
                .map(|index| {
                    let symbol = format!("PF_T{index}USD");
                    row["symbol"] = json!(symbol);
                    rows.push(row.clone());
                    InstrumentId::from(format!("{symbol}.KRAKEN").as_str())
                })
                .collect()
        }

        fn drop_connection(&self) {
            self.state.socket.lock().take();
        }

        fn ticker_requests(&self) -> usize {
            self.state.ticker_requests.load(Ordering::SeqCst)
        }
    }

    // Sets the client's clock to when the captured trades are `age` old.
    fn age_captured_trades(client: &mut KrakenFuturesDataClient, age: DurationNanos) {
        let now = UnixNanos::from(CAPTURED_TRADE_TIME) + age;
        client.clock = Box::leak(Box::new(AtomicTime::new(false, now)));
    }

    fn queued_data(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> Vec<Data> {
        std::iter::from_fn(|| receiver.try_recv().ok())
            .map(event_data)
            .filter(|data| !matches!(data, Data::Instrument(_)))
            .collect()
    }

    // The next `count` data events, ignoring instrument definitions.
    async fn next_data(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        count: usize,
    ) -> Vec<Data> {
        let mut data = Vec::new();
        while data.len() < count {
            let event = tokio::time::timeout(WAIT, receiver.recv())
                .await
                .unwrap_or_else(|_| panic!("only {:?} in time", kinds(&data)))
                .unwrap();

            match event_data(event) {
                Data::Instrument(_) => {}
                item => data.push(item),
            }
        }

        data
    }

    macro_rules! command {
        ($command:ident, $id:expr) => {
            $command::new(
                $id,
                Some(*KRAKEN_CLIENT_ID),
                None,
                UUID4::new(),
                START,
                None,
                None,
            )
        };
    }

    fn subscribe_deltas(depth: Option<usize>) -> SubscribeBookDeltas {
        SubscribeBookDeltas::new(
            xbt(),
            BookType::L2_MBP,
            Some(*KRAKEN_CLIENT_ID),
            None,
            UUID4::new(),
            START,
            depth.and_then(std::num::NonZeroUsize::new),
            false,
            None,
            None,
        )
    }

    #[rstest]
    #[case::live(KrakenEnvironment::Live, false)]
    #[case::live_with_a_private_url(KrakenEnvironment::Live, true)]
    #[case::demo(KrakenEnvironment::Demo, false)]
    #[tokio::test]
    async fn test_environment_selects_the_feed(
        #[case] environment: KrakenEnvironment,
        #[case] private_url: bool,
    ) {
        let mut venue = Venue::start().await;
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(sender);
        let mut config = venue.config(environment);
        if private_url {
            config.ws_private_url = Some("ws://127.0.0.1:1/private".to_string());
        }

        let mut client = KrakenFuturesDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        client.connect().await.unwrap();
        client
            .subscribe_trades(command!(SubscribeTrades, xbt()))
            .unwrap();

        let request = venue.request().await;

        if environment == KrakenEnvironment::Demo {
            assert_eq!(
                request,
                json!({"event": "subscribe", "feed": "trade", "product_ids": [XBT]})
            );
        } else {
            assert_eq!(
                request["params"],
                json!({"channel": "trade", "asset_class": "derivatives", "symbol": [XBT]})
            );
        }

        client.disconnect().await.unwrap();
    }

    // The v1 endpoint accepts the connection and answers no Unified request, so an override kept
    // from v1 would leave the client connected without data.
    #[rstest]
    #[case::kraken(KrakenEnvironment::Live, KRAKEN_FUTURES_WS_URL, false)]
    #[case::proxied(KrakenEnvironment::Live, "ws://localhost:9000/kraken/ws/v1/", false)]
    #[case::with_query(
        KrakenEnvironment::Live,
        "wss://futures.kraken.com/ws/v1?region=eu",
        false
    )]
    #[case::slash_and_query(KrakenEnvironment::Live, "wss://futures.kraken.com/ws/v1/?a=b", false)]
    #[case::unified(KrakenEnvironment::Live, KRAKEN_FUTURES_WS_PUBLIC_URL, true)]
    #[case::unified_with_query(KrakenEnvironment::Live, "ws://localhost:9000/v2?from=/ws/v1", true)]
    #[case::demo(KrakenEnvironment::Demo, KRAKEN_FUTURES_WS_URL, true)]
    fn test_live_client_refuses_a_v1_override(
        #[case] environment: KrakenEnvironment,
        #[case] url: &str,
        #[case] accepted: bool,
    ) {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = KrakenDataClientConfig {
            product_type: KrakenProductType::Futures,
            environment,
            ws_public_url: Some(url.to_string()),
            ..Default::default()
        };

        let result = KrakenFuturesDataClient::new(*KRAKEN_CLIENT_ID, config);
        match result {
            Ok(_) => assert!(accepted),
            Err(e) => {
                assert!(!accepted, "{e}");
                assert!(e.to_string().contains("ws_public_url"), "{e}");
            }
        }
    }

    // Kraken sends no heartbeat until something is subscribed, so silence must not cost the
    // connection, whatever timeout is set for Spot.
    #[rstest]
    #[tokio::test]
    async fn test_silent_feed_keeps_its_connection() {
        let venue = Venue::start().await;
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = KrakenDataClientConfig {
            ws_idle_timeout_ms: 100,
            ..venue.config(KrakenEnvironment::Live)
        };

        let mut client = KrakenFuturesDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        client.connect().await.unwrap();

        tokio::time::sleep(Duration::from_secs(1)).await;

        assert_eq!(venue.state.connections.load(Ordering::SeqCst), 1);
        client.disconnect().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_mark_and_funding_share_one_ticker() {
        let mut venue = Venue::start().await;
        let (mut client, _receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();

        client
            .subscribe_mark_prices(command!(SubscribeMarkPrices, xbt()))
            .unwrap();
        client
            .subscribe_funding_rates(command!(SubscribeFundingRates, xbt()))
            .unwrap();
        let request = venue.request().await;
        assert_eq!(request["method"], "subscribe");
        assert_eq!(
            request["params"],
            json!({"channel": "ticker", "asset_class": "derivatives", "symbol": [XBT]})
        );
        venue.assert_silent().await;

        client
            .unsubscribe_mark_prices(&command!(UnsubscribeMarkPrices, xbt()))
            .unwrap();
        venue.assert_silent().await;

        client
            .unsubscribe_funding_rates(&command!(UnsubscribeFundingRates, xbt()))
            .unwrap();
        assert_eq!(venue.request().await["method"], "unsubscribe");
        client.disconnect().await.unwrap();
    }

    #[derive(Clone, Copy, Debug)]
    enum TickerHolder {
        Mark,
        Funding,
    }

    impl TickerHolder {
        fn subscribe(self, client: &mut KrakenFuturesDataClient) {
            match self {
                Self::Mark => client.subscribe_mark_prices(command!(SubscribeMarkPrices, xbt())),
                Self::Funding => {
                    client.subscribe_funding_rates(command!(SubscribeFundingRates, xbt()))
                }
            }
            .unwrap();
        }

        fn unsubscribe(self, client: &mut KrakenFuturesDataClient) {
            match self {
                Self::Mark => {
                    client.unsubscribe_mark_prices(&command!(UnsubscribeMarkPrices, xbt()))
                }
                Self::Funding => {
                    client.unsubscribe_funding_rates(&command!(UnsubscribeFundingRates, xbt()))
                }
            }
            .unwrap();
        }
    }

    // An unsubscribe can come without its subscribe or run ahead of it. Neither may close the
    // ticker the other data type still holds. The v1 feed counts per command, so only the first
    // has a fixed outcome there.
    #[rstest]
    #[case::mark_leaves_funding(TickerHolder::Funding, TickerHolder::Mark)]
    #[case::funding_leaves_mark(TickerHolder::Mark, TickerHolder::Funding)]
    #[tokio::test]
    async fn test_only_the_last_holder_closes_the_ticker(
        #[case] held: TickerHolder,
        #[case] other: TickerHolder,
        #[values(
            (KrakenEnvironment::Live, false),
            (KrakenEnvironment::Live, true),
            (KrakenEnvironment::Demo, false)
        )]
        (environment, joins): (KrakenEnvironment, bool),
    ) {
        let action = match environment {
            KrakenEnvironment::Live => "method",
            KrakenEnvironment::Demo => "event",
        };

        let mut venue = Venue::start().await;
        let (mut client, _receiver) = venue.client(environment);
        client.connect().await.unwrap();
        held.subscribe(&mut client);
        assert_eq!(venue.request().await[action], "subscribe");

        other.unsubscribe(&mut client);

        if joins {
            other.subscribe(&mut client);
        }

        venue.assert_silent().await;

        held.unsubscribe(&mut client);

        if joins {
            venue.assert_silent().await;
            other.unsubscribe(&mut client);
        }

        assert_eq!(venue.request().await[action], "unsubscribe");
        venue.assert_silent().await;
        client.disconnect().await.unwrap();
    }

    // Kraken refuses requests past about 25 in a second without naming them, so none may be sent.
    #[rstest]
    #[tokio::test]
    async fn test_subscriptions_stay_below_the_venue_limit() {
        const LIMIT: usize = 25;
        let mut venue = Venue::start().await;
        let (mut client, _receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();

        for index in 0..LIMIT {
            let id = InstrumentId::from(format!("PF_{index}USD.KRAKEN").as_str());
            client
                .subscribe_quotes(command!(SubscribeQuotes, id))
                .unwrap();
            client
                .subscribe_trades(command!(SubscribeTrades, id))
                .unwrap();
        }

        let mut arrivals = Vec::new();
        for _ in 0..2 * LIMIT {
            arrivals.push(venue.numbered_request().await.2);
        }

        let fastest = arrivals
            .windows(LIMIT)
            .map(|window| window[LIMIT - 1] - window[0])
            .min()
            .unwrap();
        assert!(fastest > Duration::from_secs(1), "{LIMIT} in {fastest:?}");
        client.disconnect().await.unwrap();
    }

    // Requests wait for the venue limit, which must not delay the frames of the open streams.
    #[rstest]
    #[tokio::test]
    async fn test_requests_waiting_for_the_limit_do_not_hold_up_market_data() {
        const REQUESTS: usize = 40;
        const TRADES: usize = 100;
        let ada = InstrumentId::from("PF_ADAUSD.KRAKEN");
        let trade: Value =
            serde_json::from_str(include_str!("../../../test_data/ws_unified_trade.json")).unwrap();
        let mut venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();
        client
            .subscribe_trades(command!(SubscribeTrades, ada))
            .unwrap();
        venue.request().await;

        for index in 1..REQUESTS {
            let id = InstrumentId::from(format!("PF_{index}USD.KRAKEN").as_str());
            client
                .subscribe_trades(command!(SubscribeTrades, id))
                .unwrap();
        }

        for _ in 0..TRADES {
            venue.send(&trade);
        }

        next_data(&mut receiver, TRADES).await;
        let mut sent = 1;
        while venue.requests.try_recv().is_ok() {
            sent += 1;
        }

        assert!(sent < REQUESTS, "the trades waited for every request");

        for _ in sent..REQUESTS {
            venue.request().await;
        }

        client.disconnect().await.unwrap();
    }

    // A book whose request still waits for the venue limit has no snapshot to miss, on the first
    // connection or on a replacement.
    #[rstest]
    #[tokio::test]
    async fn test_queued_books_are_requested_once_a_connection() {
        const BOOKS: usize = 45;
        let mut venue = Venue::start().await;
        let contracts = venue.list_contracts(BOOKS);
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = KrakenDataClientConfig {
            book_snapshot_timeout_secs: 1,
            ..venue.config(KrakenEnvironment::Live)
        };

        let mut client = KrakenFuturesDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        client.connect().await.unwrap();

        for &id in &contracts {
            client
                .subscribe_quotes(command!(SubscribeQuotes, id))
                .unwrap();
        }

        for connection in 0..2 {
            for _ in 0..BOOKS {
                let request = venue.request().await;
                assert_eq!(request["method"], "subscribe", "{connection}: {request}");
                venue.serve_book(&request);
            }

            venue.assert_silent().await;
            venue.drop_connection();
        }

        client.disconnect().await.unwrap();
    }

    // The replay covers every request the old connection still queued.
    #[rstest]
    #[tokio::test]
    async fn test_queued_requests_are_not_repeated_after_a_reconnect() {
        const TRADES: usize = 40;
        let mut venue = Venue::start().await;
        let (mut client, _receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();

        for index in 0..TRADES {
            let id = InstrumentId::from(format!("PF_{index}USD.KRAKEN").as_str());
            client
                .subscribe_trades(command!(SubscribeTrades, id))
                .unwrap();
        }

        for _ in 0..10 {
            assert_eq!(venue.numbered_request().await.0, 1);
        }

        venue.drop_connection();
        let mut replayed = Vec::new();
        while replayed.len() < TRADES {
            if let (2, request, _) = venue.numbered_request().await {
                replayed.push(request["params"]["symbol"][0].to_string());
            }
        }

        replayed.sort();
        replayed.dedup();
        assert_eq!(replayed.len(), TRADES);
        venue.assert_silent().await;
        client.disconnect().await.unwrap();
    }

    // A replacement that waits for the venue limit keeps its place, however long the queue takes.
    #[rstest]
    #[tokio::test]
    async fn test_queued_replacement_keeps_its_place() {
        const BOOKS: usize = 45;
        const LATE: usize = 10;
        let mut venue = Venue::start().await;
        let contracts = venue.list_contracts(BOOKS + LATE);
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = KrakenDataClientConfig {
            book_snapshot_timeout_secs: 1,
            ..venue.config(KrakenEnvironment::Live)
        };

        let mut client = KrakenFuturesDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        client.connect().await.unwrap();
        let (books, late) = contracts.split_at(BOOKS);
        for &id in books {
            client
                .subscribe_quotes(command!(SubscribeQuotes, id))
                .unwrap();
        }

        let first = venue.request().await;
        venue.serve_book(&first);
        let mut corrupt = captured_updates().remove(0);
        corrupt["data"][0]["checksum"] = json!(1);
        corrupt["data"][0]["symbol"] = first["params"]["symbol"][0].clone();

        for sent in 1..BOOKS {
            let request = venue.request().await;
            venue.serve_book(&request);

            // Every first request is in the queue by then
            if sent == 10 {
                venue.send(&corrupt);
            }

            // Behind the replacement, and before it has waited for the snapshot timeout
            if sent == 20 {
                for &id in late {
                    client
                        .subscribe_quotes(command!(SubscribeQuotes, id))
                        .unwrap();
                }
            }
        }

        for method in ["unsubscribe", "subscribe"] {
            let request = venue.request().await;
            assert_eq!(request["method"], method, "{request}");
            assert_eq!(request["params"]["symbol"], first["params"]["symbol"]);
            venue.serve_book(&request);
        }

        for _ in late {
            let request = venue.request().await;
            assert_eq!(request["method"], "subscribe", "{request}");
            venue.serve_book(&request);
        }

        venue.assert_silent().await;
        client.disconnect().await.unwrap();
    }

    // A recovery that finds its book in the replay queue waits for that request instead of
    // replacing it.
    #[rstest]
    #[tokio::test]
    async fn test_recovering_books_keep_their_place_in_the_replay() {
        const BOOKS: usize = 45;
        let mut venue = Venue::start().await;
        let contracts = venue.list_contracts(BOOKS);
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = KrakenDataClientConfig {
            book_snapshot_timeout_secs: 1,
            ..venue.config(KrakenEnvironment::Live)
        };

        let mut client = KrakenFuturesDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        client.connect().await.unwrap();

        for id in contracts {
            client
                .subscribe_quotes(command!(SubscribeQuotes, id))
                .unwrap();
        }

        for _ in 0..BOOKS {
            let request = venue.request().await;
            venue.serve_book(&request);
        }

        let mut corrupt = captured_updates().remove(0);
        corrupt["data"][0]["checksum"] = json!(1);

        for index in 0..BOOKS {
            corrupt["data"][0]["symbol"] = json!(format!("PF_T{index}USD"));
            venue.send(&corrupt);
        }

        // The first replacement shows that the recoveries run
        assert_eq!(venue.request().await["method"], "unsubscribe");
        venue.drop_connection();
        let mut replayed = Vec::new();
        while replayed.len() < BOOKS {
            if let (2, request, _) = venue.numbered_request().await {
                assert_eq!(request["method"], "subscribe", "{request}");
                venue.serve_book(&request);
                replayed.push(request["params"]["symbol"][0].to_string());
            }
        }

        replayed.sort();
        replayed.dedup();
        assert_eq!(replayed.len(), BOOKS);
        // Longer than the snapshot timeout, after which an unsettled recovery would retry
        tokio::time::sleep(Duration::from_secs(2)).await;
        venue.assert_silent().await;
        client.disconnect().await.unwrap();
    }

    // Kraken refuses a second depth for a symbol, so the requested one must not reach the wire.
    #[rstest]
    #[case(None)]
    #[case(Some(10))]
    #[case(Some(5_000))]
    #[tokio::test]
    async fn test_quotes_and_deltas_share_one_book(#[case] depth: Option<usize>) {
        let mut venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();

        client
            .subscribe_quotes(command!(SubscribeQuotes, xbt()))
            .unwrap();
        venue.book_request("subscribe").await;
        venue.send(&captured_snapshot());
        assert_eq!(kinds(&next_data(&mut receiver, 1).await), ["quote"]);

        client
            .subscribe_book_deltas(subscribe_deltas(depth))
            .unwrap();
        assert_eq!(kinds(&next_data(&mut receiver, 1).await), ["snapshot"]);
        venue.assert_silent().await;

        client
            .unsubscribe_quotes(&command!(UnsubscribeQuotes, xbt()))
            .unwrap();
        venue.assert_silent().await;

        client
            .unsubscribe_book_deltas(&command!(UnsubscribeBookDeltas, xbt()))
            .unwrap();
        venue.book_request("unsubscribe").await;
        client.disconnect().await.unwrap();
    }

    #[rstest]
    #[case::ends_held(true)]
    #[case::ends_released(false)]
    #[tokio::test]
    async fn test_book_commands_settle_on_the_last_holder_state(#[case] held: bool) {
        let mut venue = Venue::start().await;
        let (mut client, _receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();

        for _ in 0..3 {
            client
                .subscribe_quotes(command!(SubscribeQuotes, xbt()))
                .unwrap();
            client
                .unsubscribe_quotes(&command!(UnsubscribeQuotes, xbt()))
                .unwrap();
        }

        if held {
            client
                .subscribe_quotes(command!(SubscribeQuotes, xbt()))
                .unwrap();
        }

        let mut open = false;

        while let Ok(Some((_, request, _))) =
            tokio::time::timeout(Duration::from_millis(300), venue.requests.recv()).await
        {
            let subscribe = request["method"] == "subscribe";
            assert!(!(open && subscribe), "a second subscribe is refused");
            open = subscribe;
        }

        assert_eq!(open, held);
        client.disconnect().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_checksum_mismatch_replaces_the_book() {
        let mut venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();
        client
            .subscribe_quotes(command!(SubscribeQuotes, xbt()))
            .unwrap();
        client
            .subscribe_book_deltas(subscribe_deltas(None))
            .unwrap();
        let first = venue.book_request("subscribe").await;
        venue.send(&captured_snapshot());
        assert_eq!(
            kinds(&next_data(&mut receiver, 2).await),
            ["quote", "snapshot"]
        );

        let mut corrupt = captured_updates().remove(0);
        corrupt["data"][0]["checksum"] = json!(1);
        venue.send(&corrupt);
        venue.send(&captured_updates()[1]);
        venue.book_request("unsubscribe").await;
        let second = venue.book_request("subscribe").await;
        assert_ne!(first, second);

        venue.send(&captured_snapshot());
        venue.send(&captured_updates()[0]);
        let events = next_data(&mut receiver, 3).await;
        assert_eq!(kinds(&events), ["quote", "snapshot", "update"]);
        venue.assert_silent().await;
        client.disconnect().await.unwrap();
    }

    #[derive(Clone, Copy, Debug)]
    enum Interruption {
        Unsubscribe,
        Reconnect,
    }

    // A recovery that lost its reason must neither reopen a released book nor request a replayed
    // one twice.
    #[rstest]
    #[case::unsubscribe(Interruption::Unsubscribe)]
    #[case::reconnect(Interruption::Reconnect)]
    #[tokio::test]
    async fn test_interrupted_recovery_leaves_one_owner(#[case] interruption: Interruption) {
        let mut venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();
        client
            .subscribe_quotes(command!(SubscribeQuotes, xbt()))
            .unwrap();
        venue.book_request("subscribe").await;
        venue.send(&captured_snapshot());
        next_data(&mut receiver, 1).await;

        let mut corrupt = captured_updates().remove(0);
        corrupt["data"][0]["checksum"] = json!(1);
        venue.send(&corrupt);
        venue.book_request("unsubscribe").await;
        venue.book_request("subscribe").await;

        match interruption {
            Interruption::Unsubscribe => {
                client
                    .unsubscribe_quotes(&command!(UnsubscribeQuotes, xbt()))
                    .unwrap();
                venue.book_request("unsubscribe").await;
                venue.send(&captured_snapshot());
                venue.assert_silent().await;
                assert!(queued_data(&mut receiver).is_empty());
            }
            Interruption::Reconnect => {
                venue.drop_connection();
                venue.book_request("subscribe").await;
                venue.send(&captured_snapshot());
                assert_eq!(kinds(&next_data(&mut receiver, 1).await), ["quote"]);
                venue.assert_silent().await;
            }
        }

        client.disconnect().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_reconnect_replays_every_topic() {
        let mut venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();
        client
            .subscribe_quotes(command!(SubscribeQuotes, xbt()))
            .unwrap();
        venue.book_request("subscribe").await;
        venue.send(&captured_snapshot());
        assert_eq!(kinds(&next_data(&mut receiver, 1).await), ["quote"]);
        client
            .subscribe_trades(command!(SubscribeTrades, xbt()))
            .unwrap();
        venue.request().await;
        client
            .subscribe_mark_prices(command!(SubscribeMarkPrices, xbt()))
            .unwrap();
        venue.request().await;

        venue.drop_connection();

        let mut channels = Vec::new();

        for _ in 0..3 {
            let request = venue.request().await;
            assert_eq!(request["method"], "subscribe", "{request}");
            assert_eq!(request["params"]["asset_class"], "derivatives", "{request}");

            if request["params"]["channel"] == "book" {
                assert_eq!(request["params"]["depth"], BOOK_DEPTH);
                venue.send(&json!({
                    "method": "subscribe",
                    "req_id": request["req_id"],
                    "result": {"channel": "book", "depth": 1000, "snapshot": true, "symbol": XBT},
                    "success": true,
                }));
            }

            channels.push(request["params"]["channel"].as_str().unwrap().to_string());
        }

        channels.sort();
        assert_eq!(channels, ["book", "ticker", "trade"]);

        venue.send(&captured_snapshot());
        assert_eq!(kinds(&next_data(&mut receiver, 1).await), ["quote"]);
        venue.assert_silent().await;
        client.disconnect().await.unwrap();
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Ending {
        Stop,
        Disconnect,
        Reset,
    }

    // A stopped client resumes what it held, while a disconnect or a reset lets go of it.
    #[rstest]
    #[case::stop(Ending::Stop)]
    #[case::disconnect(Ending::Disconnect)]
    #[case::reset(Ending::Reset)]
    #[tokio::test]
    async fn test_subscriptions_across_sessions(#[case] ending: Ending) {
        let mut venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);

        // Subscribed before the first connection, so only the replay can open it
        client
            .subscribe_book_deltas(subscribe_deltas(None))
            .unwrap();
        client.connect().await.unwrap();
        venue.book_request("subscribe").await;
        venue.send(&captured_snapshot());
        assert_eq!(kinds(&next_data(&mut receiver, 1).await), ["snapshot"]);
        client
            .subscribe_index_prices(command!(SubscribeIndexPrices, xbt()))
            .unwrap();
        assert_eq!(kinds(&next_data(&mut receiver, 1).await), ["index"]);

        match ending {
            Ending::Stop => client.stop().unwrap(),
            Ending::Disconnect => client.disconnect().await.unwrap(),
            Ending::Reset => client.reset().unwrap(),
        }

        let polled = venue.ticker_requests();
        client.connect().await.unwrap();

        if ending == Ending::Stop {
            venue.book_request("subscribe").await;
            venue.send(&captured_snapshot());
            let mut resumed = kinds(&next_data(&mut receiver, 2).await);
            resumed.sort_unstable();
            assert_eq!(resumed, ["index", "snapshot"]);
        }

        venue.assert_silent().await;
        assert_eq!(venue.ticker_requests() > polled, ending == Ending::Stop);
        client.disconnect().await.unwrap();
    }

    // A stopped client resumes the ticker it still holds when it connects again, while a disconnect
    // or a reset lets go of it.
    #[rstest]
    #[case::stop(Ending::Stop)]
    #[case::disconnect(Ending::Disconnect)]
    #[case::reset(Ending::Reset)]
    #[tokio::test]
    async fn test_ticker_holders_across_sessions(
        #[case] ending: Ending,
        #[values(
            (TickerHolder::Mark, TickerHolder::Funding),
            (TickerHolder::Funding, TickerHolder::Mark)
        )]
        (first, last): (TickerHolder, TickerHolder),
        #[values(false, true)] released: bool,
    ) {
        let mut venue = Venue::start().await;
        let (mut client, _receiver) = venue.client(KrakenEnvironment::Live);
        first.subscribe(&mut client);
        last.subscribe(&mut client);
        client.connect().await.unwrap();
        assert_eq!(venue.request().await["method"], "subscribe");
        venue.assert_silent().await;

        match ending {
            Ending::Stop => client.stop().unwrap(),
            Ending::Disconnect => client.disconnect().await.unwrap(),
            Ending::Reset => client.reset().unwrap(),
        }

        first.unsubscribe(&mut client);

        if released {
            last.unsubscribe(&mut client);
        }

        client.connect().await.unwrap();

        if ending == Ending::Stop && !released {
            assert_eq!(venue.request().await["method"], "subscribe");
            last.unsubscribe(&mut client);
            assert_eq!(venue.request().await["method"], "unsubscribe");
        }

        venue.assert_silent().await;
        client.disconnect().await.unwrap();
    }

    fn index_prices(events: &[Data]) -> Vec<(InstrumentId, Price, UnixNanos)> {
        let mut prices: Vec<_> = events
            .iter()
            .map(|event| match event {
                Data::IndexPrice(index) => (index.instrument_id, index.value, index.ts_event),
                other => panic!("unexpected data: {other:?}"),
            })
            .collect();

        prices.sort_by_key(|(id, _, _)| id.to_string());
        prices
    }

    #[rstest]
    #[tokio::test]
    async fn test_index_prices_come_from_one_request_for_all() {
        let mut venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();
        tokio::time::sleep(INDEX_PRICE_POLL_INTERVAL + Duration::from_millis(200)).await;
        assert_eq!(venue.ticker_requests(), 0, "polled without a subscription");

        for id in [xbt(), eth()] {
            client
                .subscribe_index_prices(command!(SubscribeIndexPrices, id))
                .unwrap();
        }

        let ts_event = UnixNanos::from("2026-12-28T12:29:12.011Z");
        assert_eq!(
            index_prices(&next_data(&mut receiver, 2).await),
            [
                (eth(), Price::from("1530.2"), ts_event),
                (xbt(), Price::from("48126"), ts_event),
            ]
        );
        assert_eq!(venue.ticker_requests(), 1);
        venue.assert_silent().await;

        for id in [xbt(), eth()] {
            client
                .unsubscribe_index_prices(&command!(UnsubscribeIndexPrices, id))
                .unwrap();
        }

        let polls = venue.ticker_requests();
        tokio::time::sleep(INDEX_PRICE_POLL_INTERVAL * 2).await;
        assert!(venue.ticker_requests() <= polls + 1);
        client.disconnect().await.unwrap();
    }

    #[derive(Clone, Copy, Debug)]
    enum Outage {
        Refused,
        Hanging,
        NoServerTime,
        MissingRow,
        MissingPrice,
    }

    // One bad answer or contract must not stop the prices of the others.
    #[rstest]
    #[case::refused(Outage::Refused)]
    #[case::hanging(Outage::Hanging)]
    #[case::no_server_time(Outage::NoServerTime)]
    #[case::missing_row(Outage::MissingRow)]
    #[case::missing_price(Outage::MissingPrice)]
    #[tokio::test]
    async fn test_index_poll_survives_bad_answers(#[case] outage: Outage) {
        let venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);

        {
            let mut tickers = venue.state.tickers.lock();

            match outage {
                Outage::Refused => venue.state.fail_tickers.store(true, Ordering::SeqCst),
                Outage::Hanging => venue.state.hold_tickers.store(true, Ordering::SeqCst),
                Outage::NoServerTime => {
                    tickers.as_object_mut().unwrap().remove("serverTime");
                }
                Outage::MissingRow => {
                    tickers["tickers"].as_array_mut().unwrap().remove(0);
                }
                Outage::MissingPrice => {
                    let row = tickers["tickers"][0].as_object_mut().unwrap();
                    row.remove("indexPrice");
                }
            }
        }

        client.connect().await.unwrap();

        for id in [xbt(), eth()] {
            client
                .subscribe_index_prices(command!(SubscribeIndexPrices, id))
                .unwrap();
        }

        if matches!(outage, Outage::Refused | Outage::Hanging) {
            tokio::time::timeout(WAIT * 2, async {
                while venue.ticker_requests() < 2 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("one bad answer stopped the poll");

            assert!(queued_data(&mut receiver).is_empty());
            venue.state.fail_tickers.store(false, Ordering::SeqCst);
            venue.state.hold_tickers.store(false, Ordering::SeqCst);
        }

        let prices = index_prices(&next_data(&mut receiver, 2).await);
        let ids: Vec<_> = prices.iter().map(|(id, _, _)| *id).collect();

        match outage {
            Outage::Refused | Outage::Hanging | Outage::NoServerTime => {
                assert_eq!(ids, [eth(), xbt()]);
            }
            Outage::MissingRow | Outage::MissingPrice => assert_eq!(ids, [eth(), eth()]),
        }

        if matches!(outage, Outage::NoServerTime) {
            assert!(prices.iter().all(|(_, _, ts_event)| *ts_event > START));
        }

        client.disconnect().await.unwrap();
    }

    #[rstest]
    #[case::unsubscribed(false)]
    #[case::stopped(true)]
    #[tokio::test]
    async fn test_index_answer_after_the_holder_left_is_dropped(#[case] stop: bool) {
        let venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();

        venue.state.hold_tickers.store(true, Ordering::SeqCst);
        client
            .subscribe_index_prices(command!(SubscribeIndexPrices, xbt()))
            .unwrap();

        tokio::time::timeout(WAIT, async {
            while venue.ticker_requests() == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("no ticker request in time");

        assert!(queued_data(&mut receiver).is_empty());

        if stop {
            client.stop().unwrap();
        } else {
            client
                .unsubscribe_index_prices(&command!(UnsubscribeIndexPrices, xbt()))
                .unwrap();
        }

        venue.state.hold_tickers.store(false, Ordering::SeqCst);
        tokio::time::sleep(INDEX_PRICE_POLL_INTERVAL * 2).await;
        assert!(queued_data(&mut receiver).is_empty());
        client.disconnect().await.unwrap();
    }

    async fn next_trades(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) -> Vec<TradeTick> {
        loop {
            let event = tokio::time::timeout(WAIT * 2, receiver.recv())
                .await
                .expect("no response in time")
                .unwrap();

            if let DataEvent::Response(DataResponse::Trades(response)) = event {
                return response.data.to_vec();
            }
        }
    }

    // The data engine drops a live trade that a warm-up request also returns by its ID and event
    // time, so a requested trade must carry both as the feed does.
    #[rstest]
    #[case::live(KrakenEnvironment::Live, History::Served, true)]
    #[case::history_refused(KrakenEnvironment::Live, History::Refused, false)]
    #[case::history_hanging(KrakenEnvironment::Live, History::HangingOnce, true)]
    #[case::demo(KrakenEnvironment::Demo, History::Served, false)]
    #[tokio::test]
    async fn test_requested_trades_match_the_feed(
        #[case] environment: KrakenEnvironment,
        #[case] history: History,
        #[case] matched: bool,
    ) {
        let venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(environment);
        *venue.state.history.lock() = history;
        client.connect().await.unwrap();
        age_captured_trades(&mut client, LIVE_TRADE_DELAY);

        client
            .request_trades(RequestTrades::new(
                xbt(),
                Some("2026-12-28T00:00:00Z".parse().unwrap()),
                None,
                None,
                Some(*KRAKEN_CLIENT_ID),
                UUID4::new(),
                START,
                None,
            ))
            .unwrap();

        let trades = next_trades(&mut receiver).await;

        let received: Vec<_> = trades
            .iter()
            .map(|trade| (trade.trade_id.to_string(), trade.ts_event))
            .collect();
        let requested = UnixNanos::from(CAPTURED_TRADE_TIME);

        let mut expected = [
            ("4869708f-57ec-41ee-8afe-8227a457af86", requested),
            ("c4290bc8-5099-4267-9b01-656c03d900e1", requested),
            ("12ab074d-afdc-4af3-8499-aa2fefbd5525", requested),
        ];

        // The history page starts at the second trade
        if matched {
            let streamed = UnixNanos::from("2026-12-28T12:29:14.978413349Z");
            expected[1] = ("119637462", streamed);
            expected[2] = ("119637463", streamed);
        }

        assert_eq!(
            received,
            expected.map(|(id, ts_event)| (id.to_string(), ts_event))
        );
        client.disconnect().await.unwrap();
    }

    // The venue lists the captured trades at 12:29:14.978, and the feed at 12:29:14.978413349
    #[rstest]
    #[case::start_before_the_trades(
        History::Served,
        "2026-12-28T12:29:14.978100Z",
        None,
        None,
        &[("119637462", true), ("119637463", true)]
    )]
    #[case::start_with_a_limit(
        History::Served,
        "2026-12-28T12:29:14.978100Z",
        None,
        Some(1),
        &[("119637462", true)]
    )]
    #[case::end_before_the_trades(
        History::Served,
        "2026-12-28T00:00:00Z",
        Some("2026-12-28T12:29:14.978300Z"),
        None,
        &[("4869708f-57ec-41ee-8afe-8227a457af86", false)]
    )]
    #[case::end_after_the_trades(
        History::Served,
        "2026-12-28T00:00:00Z",
        Some("2026-12-28T12:29:14.978500Z"),
        None,
        &[
            ("4869708f-57ec-41ee-8afe-8227a457af86", false),
            ("119637462", true),
            ("119637463", true),
        ]
    )]
    #[case::refill_after_matching(
        History::Paged,
        "2026-12-28T00:00:00Z",
        Some("2026-12-28T12:29:14.978300Z"),
        None,
        &[("earlier", false), ("4869708f-57ec-41ee-8afe-8227a457af86", false)]
    )]
    #[case::only_the_first_listed(
        History::FirstTradeOnly,
        "2026-12-28T00:00:00Z",
        None,
        None,
        &[
            ("c4290bc8-5099-4267-9b01-656c03d900e1", false),
            ("12ab074d-afdc-4af3-8499-aa2fefbd5525", false),
            ("119637461", true),
        ]
    )]
    #[case::history_refused(
        History::Refused,
        "2026-12-28T12:29:14.978100Z",
        None,
        None,
        &[]
    )]
    #[case::history_refused_with_an_end(
        History::Refused,
        "2026-12-28T00:00:00Z",
        Some("2026-12-28T12:29:14.978500Z"),
        Some(2),
        &[
            ("4869708f-57ec-41ee-8afe-8227a457af86", false),
            ("c4290bc8-5099-4267-9b01-656c03d900e1", false),
        ]
    )]
    #[tokio::test]
    async fn test_requested_trades_are_bounded_on_feed_times(
        #[case] history: History,
        #[case] start: Timestamp,
        #[case] end: Option<&str>,
        #[case] limit: Option<usize>,
        #[case] expected: &[(&str, bool)],
    ) {
        let venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        *venue.state.history.lock() = history;
        client.connect().await.unwrap();
        age_captured_trades(&mut client, LIVE_TRADE_DELAY);

        client
            .request_trades(RequestTrades::new(
                xbt(),
                Some(start),
                end.map(|end| end.parse().unwrap()),
                limit.and_then(NonZeroUsize::new),
                Some(*KRAKEN_CLIENT_ID),
                UUID4::new(),
                START,
                None,
            ))
            .unwrap();

        let trades = next_trades(&mut receiver).await;

        let received: Vec<_> = trades
            .iter()
            .map(|t| (t.trade_id.to_string(), t.ts_event, t.ts_init))
            .collect();

        let expected: Vec<_> = expected
            .iter()
            .map(|(id, listed)| {
                let time = if *id == "earlier" {
                    "2026-12-28T12:29:14.977Z"
                } else if *listed {
                    "2026-12-28T12:29:14.978413349Z"
                } else {
                    CAPTURED_TRADE_TIME
                };

                let time = UnixNanos::from(time);
                (id.to_string(), time, time)
            })
            .collect();

        assert_eq!(received, expected);
        client.disconnect().await.unwrap();
    }

    // Many contracts can warm up at once, and the wait for the client's own request limit must not
    // count as an answer that is late.
    #[rstest]
    #[tokio::test]
    async fn test_requested_trades_match_the_feed_in_a_burst() {
        const REQUESTS: usize = 8;
        let venue = Venue::start().await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = KrakenDataClientConfig {
            max_requests_per_second: Some(2),
            ..venue.config(KrakenEnvironment::Live)
        };

        let mut client = KrakenFuturesDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        client.connect().await.unwrap();
        age_captured_trades(&mut client, LIVE_TRADE_DELAY);
        venue.state.hold_executions.store(true, Ordering::SeqCst);

        for _ in 0..REQUESTS {
            client
                .request_trades(RequestTrades::new(
                    xbt(),
                    Some("2026-12-28T00:00:00Z".parse().unwrap()),
                    None,
                    None,
                    Some(*KRAKEN_CLIENT_ID),
                    UUID4::new(),
                    START,
                    None,
                ))
                .unwrap();
        }

        tokio::time::timeout(WAIT * 2, async {
            while venue.state.execution_requests.load(Ordering::SeqCst) < REQUESTS {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a request is missing");

        // All lookups queue at once, and the last one waits for four seconds
        venue.state.hold_executions.store(false, Ordering::SeqCst);

        for _ in 0..REQUESTS {
            let trades = next_trades(&mut receiver).await;
            assert_eq!(trades[1].trade_id.to_string(), "119637462");
        }

        client.disconnect().await.unwrap();
    }

    #[rstest]
    #[case::newest_can_be_live(0, 1)]
    #[case::newest_is_too_old(1, 0)]
    #[tokio::test]
    async fn test_history_is_read_only_for_trades_that_can_be_live(
        #[case] nanos_past_the_overlap: u64,
        #[case] requests: usize,
    ) {
        let venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.connect().await.unwrap();
        let past = DurationNanos::new(nanos_past_the_overlap);
        age_captured_trades(&mut client, LIVE_TRADE_DELAY + past);

        let start = "2026-12-28T00:00:00Z".parse().unwrap();
        let trades = requested_trades(&client, &mut receiver, start).await;

        let requested = UnixNanos::from(CAPTURED_TRADE_TIME);
        let matched = trades.iter().filter(|trade| trade.ts_event != requested);
        assert_eq!(matched.count(), requests * 2);
        assert_eq!(
            venue.state.history_requests.load(Ordering::SeqCst),
            requests
        );
        client.disconnect().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_history_is_not_read_without_trades() {
        let venue = Venue::start().await;
        let (client, _receiver) = venue.client(KrakenEnvironment::Live);

        match_trades_to_feed(&client.http, xbt(), &mut [], START).await;

        assert_eq!(venue.state.history_requests.load(Ordering::SeqCst), 0);
    }

    async fn requested_trades(
        client: &KrakenFuturesDataClient,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        start: Timestamp,
    ) -> Vec<TradeTick> {
        client
            .request_trades(RequestTrades::new(
                xbt(),
                Some(start),
                None,
                None,
                Some(*KRAKEN_CLIENT_ID),
                UUID4::new(),
                START,
                None,
            ))
            .unwrap();
        next_trades(receiver).await
    }

    // Requests the trades in `sent`, and checks that all but the `unmatched` ones carry the ID and
    // time of the feed.
    async fn assert_requested_trades_match(
        history: History,
        sent: &[RecentTrade],
        unmatched: Range<usize>,
        requests: usize,
    ) {
        let venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.clock = Box::leak(Box::new(AtomicTime::new(false, START)));
        client.connect().await.unwrap();
        *venue.state.history.lock() = history;
        venue.state.recent_trades.lock().extend_from_slice(sent);

        let start = Timestamp::from(START) - Duration::from_secs(120);
        let trades = requested_trades(&client, &mut receiver, start).await;
        assert_eq!(trades.len(), sent.len());

        for (index, (trade, sent)) in trades.iter().zip(sent).enumerate() {
            let received = (trade.trade_id.to_string(), trade.ts_event);

            let expected = if unmatched.contains(&index) {
                let time = sent.time.as_millisecond() as u64;
                (sent.uid(), UnixNanos::from_millis(time))
            } else {
                let time = sent.time.as_nanosecond() as u64;
                (sent.sequence_id.to_string(), UnixNanos::from(time))
            };

            assert_eq!(received, expected, "trade {index}");
        }

        assert_eq!(
            venue.state.history_requests.load(Ordering::SeqCst),
            requests
        );
        client.disconnect().await.unwrap();
    }

    #[rstest]
    fn test_history_cursor_includes_trades_without_identifiers() {
        let history = [
            FuturesHistoryTrade {
                time: "2026-12-28T12:29:15Z".to_string(),
                uid: Some("abc".to_string()),
                sequence_id: Some("123".to_string()),
            },
            FuturesHistoryTrade {
                time: CAPTURED_TRADE_TIME.to_string(),
                uid: None,
                sequence_id: None,
            },
        ];

        let oldest = apply_feed_ids(&history, &mut []);

        assert_eq!(oldest, Some(UnixNanos::from(CAPTURED_TRADE_TIME)));
    }

    #[rstest]
    #[tokio::test]
    async fn test_requested_trades_keep_matches_on_disconnect() {
        let venue = Venue::start().await;
        let (mut client, mut receiver) = venue.client(KrakenEnvironment::Live);
        client.clock = Box::leak(Box::new(AtomicTime::new(false, START)));
        client.connect().await.unwrap();
        *venue.state.history.lock() = History::HangingOnce;

        let now = Timestamp::from(START) - Duration::from_nanos(123_456);
        venue
            .state
            .recent_trades
            .lock()
            .extend((0..101).map(|sequence_id| RecentTrade {
                sequence_id,
                time: now - Duration::from_millis(100 - sequence_id),
            }));

        let request_id = UUID4::new();
        client
            .request_trades(RequestTrades::new(
                xbt(),
                Some(now - Duration::from_millis(100)),
                None,
                NonZeroUsize::new(1),
                Some(*KRAKEN_CLIENT_ID),
                request_id,
                START,
                None,
            ))
            .unwrap();

        tokio::time::timeout(WAIT, async {
            while venue.state.history_requests.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        client.disconnect().await.unwrap();

        let failure = tokio::time::timeout(WAIT, async {
            loop {
                if let DataEvent::RequestFailed(failure) = receiver.recv().await.unwrap() {
                    break failure;
                }
            }
        })
        .await
        .unwrap();

        let Some(DataResponse::Trades(response)) = failure.response else {
            panic!("missing matched trades")
        };

        let trade = &response.data[0];
        assert_eq!(failure.request_id, request_id);
        assert_eq!(response.data.len(), 1);
        assert_eq!(trade.trade_id.as_str(), "1");
        assert_eq!(
            trade.ts_event,
            UnixNanos::from(now - Duration::from_millis(99))
        );
        assert_eq!(trade.ts_init, trade.ts_event);
    }

    // Every trade a live copy can still follow needs the feed's ID, also when one history page is
    // too short and when trades of one instant fall on two pages.
    #[rstest]
    #[case::several_pages(600, 3, 4, 203)]
    #[case::part_of_a_page(50, 3, 1, 0)]
    #[tokio::test]
    async fn test_requested_trades_match_recent_history(
        #[case] count: u64,
        #[case] trades_an_instant: u64,
        #[case] pages: usize,
        #[case] unmatched: usize,
    ) {
        let now = Timestamp::from(START) - Duration::from_nanos(123_456);

        let sent: Vec<_> = (0..count)
            .map(|index| RecentTrade {
                sequence_id: index,
                time: now - Duration::from_millis((count - 1 - index) / trades_an_instant * 300),
            })
            .collect();

        assert_requested_trades_match(History::Served, &sent, 0..unmatched, pages).await;
    }

    // Kraken lists at most a page of trades for one instant. Only what is beyond that keeps its
    // UUID, not the trades before it.
    #[rstest]
    #[case::one_instant(&[150], Duration::ZERO, 5..55, 3)]
    #[case::exactly_a_page(&[100], Duration::ZERO, 0..0, 3)]
    #[case::two_instants(&[100, 150], Duration::ZERO, 105..155, 4)]
    #[case::one_millisecond(&[150], Duration::from_micros(5), 0..0, 2)]
    #[tokio::test]
    async fn test_requested_trades_match_around_a_burst(
        #[case] bursts: &[u32],
        #[case] spacing: Duration,
        #[case] unmatched: Range<usize>,
        #[case] pages: usize,
    ) {
        let whole_millisecond = Timestamp::from(START).as_millisecond() - 1_000;
        let burst = Timestamp::from_millisecond(whole_millisecond).unwrap();
        let mut times = vec![burst - Duration::from_secs(1); 5];

        for (index, count) in (0..).zip(bursts) {
            let start = burst + Duration::from_nanos(index);
            times.extend((0..*count).map(|trade| start + spacing * trade));
        }

        times.extend([burst + Duration::from_millis(500); 5]);

        let sent: Vec<_> = (0..)
            .zip(times)
            .map(|(sequence_id, time)| RecentTrade { sequence_id, time })
            .collect();

        assert_requested_trades_match(History::Served, &sent, unmatched, pages).await;
    }

    // The lookup must end when a page does not lead further back.
    #[rstest]
    #[tokio::test]
    async fn test_unpaged_history_ends_the_lookup() {
        let now = Timestamp::from(START) - Duration::from_nanos(123_456);

        let sent: Vec<_> = (0..150)
            .map(|index| RecentTrade {
                sequence_id: index,
                time: now - Duration::from_millis(150 - index),
            })
            .collect();

        assert_requested_trades_match(History::Unpaged, &sent, 0..50, 3).await;
    }

    #[rstest]
    #[tokio::test]
    async fn test_demo_index_prices_use_the_v1_ticker() {
        let mut venue = Venue::start().await;
        let (mut client, _receiver) = venue.client(KrakenEnvironment::Demo);
        client.connect().await.unwrap();

        client
            .subscribe_index_prices(command!(SubscribeIndexPrices, xbt()))
            .unwrap();

        assert_eq!(
            venue.request().await,
            json!({"event": "subscribe", "feed": "ticker", "product_ids": [XBT]})
        );
        tokio::time::sleep(INDEX_PRICE_POLL_INTERVAL + Duration::from_millis(200)).await;
        assert_eq!(venue.ticker_requests(), 0);
        client.disconnect().await.unwrap();
    }
}
