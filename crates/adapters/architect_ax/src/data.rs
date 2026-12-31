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

//! Live market data client implementation for the AX Exchange adapter.

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use futures_util::StreamExt;
use jiff::{SignedDuration, Timestamp};
use nautilus_common::{
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    live::{dst::time::Instant, runner::get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent, DataResponse,
        data::{
            BarsResponse, BookResponse, FundingRatesResponse, InstrumentResponse,
            InstrumentsResponse, RequestBars, RequestBookSnapshot, RequestFundingRates,
            RequestInstrument, RequestInstruments, RequestTrades, SubscribeBars,
            SubscribeBookDeltas, SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
            SubscribeInstrumentClose, SubscribeInstrumentStatus, SubscribeInstruments,
            SubscribeMarkPrices, SubscribeQuotes, SubscribeTrades, TradesResponse, UnsubscribeBars,
            UnsubscribeBookDeltas, UnsubscribeFundingRates, UnsubscribeIndexPrices,
            UnsubscribeInstrument, UnsubscribeInstrumentClose, UnsubscribeInstrumentStatus,
            UnsubscribeInstruments, UnsubscribeMarkPrices, UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
};
use nautilus_core::{
    AtomicMap,
    datetime::datetime_to_unix_nanos,
    nanos::UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControl,
    task::{TaskGroup, TaskGroupGuard, TaskSpawner},
};
use nautilus_model::{
    data::{
        Data, FundingRateUpdate, IndexPriceUpdate, InstrumentStatus, MarkPriceUpdate,
        OrderBookDeltas, QuoteTick,
    },
    enums::{BookType, MarketStatusAction},
    identifiers::{ClientId, InstrumentId, Symbol, Venue},
    instruments::{Instrument, InstrumentAny},
    types::Price,
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::{
    book::{self, sync::BookSyncTracker},
    common::{
        auth::run_auth_token_refresh,
        consts::{
            AX_AUTH_TOKEN_TTL_SECS, AX_FUNDING_RATE_LOOKBACK_DAYS,
            AX_INDEX_PRICE_POLL_INTERVAL_SECS, AX_VENUE,
        },
        credential::Credential,
        enums::{AxCandleWidth, AxInstrumentState, AxMarketDataLevel},
        parse::{ax_timestamp_stn_to_unix_nanos, map_bar_spec_to_candle_width},
    },
    config::AxDataClientConfig,
    http::client::AxHttpClient,
    websocket::{
        data::{
            client::{AxMdWebSocketClient, AxWsClientError, SymbolDataTypes},
            parse::{
                parse_book_l1_quote, parse_book_l2_deltas, parse_book_l2_quote,
                parse_book_l3_deltas, parse_book_l3_quote, parse_candle_bar, parse_trade_tick,
            },
            subscription::SubscriptionOrder,
        },
        messages::{AxDataWsMessage, AxMdCandle, AxMdMessage},
    },
};

/// AX Exchange data client for live market data streaming and historical data requests.
///
/// This client integrates with the Nautilus `DataEngine` to provide:
/// - Real-time market data via WebSocket subscriptions
/// - Historical data via REST API requests
/// - Automatic instrument discovery and caching
/// - Connection lifecycle management
#[derive(Debug)]
pub struct AxDataClient {
    client_id: ClientId,
    config: AxDataClientConfig,
    http_client: AxHttpClient,
    ws_client: AxMdWebSocketClient,
    session_established: Arc<AtomicBool>,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    subscription_order: SubscriptionOrder,
    shutdown_errors: Vec<String>,
    data_sender: EventSender<DataEvent>,
    instrument_publish_lock: Arc<Mutex<()>>,
    instruments: Arc<AtomicMap<Ustr, InstrumentAny>>,
    clock: &'static AtomicTime,
    index_price_poller: BatchPoller<IndexPriceUpdate>,
    funding_rate_poller: BatchPoller<FundingRateUpdate>,
    book_sync: BookSyncTracker,
}

impl AxDataClient {
    /// Creates a new [`AxDataClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the data event sender cannot be obtained.
    pub fn new(
        client_id: ClientId,
        config: AxDataClientConfig,
        http_client: AxHttpClient,
        ws_client: AxMdWebSocketClient,
    ) -> anyhow::Result<Self> {
        config
            .validate_proxy_url()
            .context("Invalid AX proxy URL")?;

        let clock = get_atomic_clock_realtime();
        let data_sender = get_data_event_sender();
        let ws_client = ws_client.with_socket_control(SocketControl::new(
            client_id,
            Some(*AX_VENUE),
            "architect-ax-data-streams",
        ));

        // Share instruments cache with HTTP client
        let instruments = http_client.instruments_cache.clone();

        let session_tasks = TaskGroup::new();
        let pending_tasks = TaskGroup::new();

        let index_price_poller = BatchPoller::new(
            "index price",
            Duration::from_secs(AX_INDEX_PRICE_POLL_INTERVAL_SECS),
            index_price_changed,
            Data::IndexPrice,
        );

        let funding_rate_poller = BatchPoller::new(
            "funding rate",
            Duration::from_mins(config.funding_rate_poll_interval_mins.max(1)),
            |last, update| last != Some(update),
            Data::FundingRate,
        );

        Ok(Self {
            client_id,
            config,
            http_client,
            ws_client,
            session_established: Arc::new(AtomicBool::new(false)),
            cancellation_token: CancellationToken::new(),
            session_tasks,
            pending_tasks,
            subscription_order: SubscriptionOrder::default(),
            shutdown_errors: Vec::new(),
            data_sender,
            instrument_publish_lock: Arc::new(Mutex::new(())),
            instruments,
            clock,
            index_price_poller,
            funding_rate_poller,
            book_sync: BookSyncTracker::default(),
        })
    }

    /// Returns the venue for this data client.
    #[must_use]
    pub fn venue(&self) -> Venue {
        *AX_VENUE
    }

    fn map_book_type_to_market_data_level(book_type: BookType) -> AxMarketDataLevel {
        match book_type {
            BookType::L3_MBO => AxMarketDataLevel::Level3,
            BookType::L1_MBP | BookType::L2_MBP => AxMarketDataLevel::Level2,
        }
    }

    /// Returns a reference to the instruments cache.
    #[must_use]
    pub fn instruments(&self) -> &Arc<AtomicMap<Ustr, InstrumentAny>> {
        &self.instruments
    }

    /// Spawns a message handler task to forward WebSocket data to the `DataEngine`.
    fn spawn_message_handler(&mut self) -> anyhow::Result<()> {
        let stream = self.ws_client.stream();
        let data_sender = self.data_sender.clone();
        let cancellation_token = self.cancellation_token.clone();
        let session_established = Arc::clone(&self.session_established);
        let instruments = Arc::clone(&self.instruments);
        let symbol_data_types = self.ws_client.symbol_data_types();
        let status_invalidations = self.ws_client.status_invalidations();
        let clock = self.clock;
        let book_sync = self.book_sync.clone();
        let ws_client = self.ws_client.clone();
        let snapshot_timeout = self.book_snapshot_timeout();
        let book_tasks = self.pending_tasks.spawner()?;

        self.session_tasks.spawn(async move {
            tokio::pin!(stream);

            let mut book_sequences: AHashMap<Ustr, u64> = AHashMap::new();
            let mut last_quotes = AHashMap::new();
            let mut candle_cache: AHashMap<(Ustr, AxCandleWidth), AxMdCandle> = AHashMap::new();
            let mut instrument_states: AHashMap<Ustr, AxInstrumentState> = AHashMap::new();

            loop {
                tokio::select! {
                    () = cancellation_token.cancelled() => {
                        log::debug!("Message handler cancelled");
                        break;
                    }
                    msg = stream.next() => {
                        match msg {
                            Some(ws_msg) => {
                                drain_status_invalidations(
                                    &status_invalidations,
                                    &mut instrument_states,
                                );

                                handle_ws_message(
                                    ws_msg,
                                    &data_sender,
                                    &instruments,
                                    &symbol_data_types,
                                    &mut book_sequences,
                                    &mut last_quotes,
                                    &mut candle_cache,
                                    &mut instrument_states,
                                    clock,
                                    &book_sync,
                                    &ws_client,
                                    snapshot_timeout,
                                    &book_tasks,
                                );
                            }
                            None => {
                                log::debug!("WebSocket stream ended");
                                session_established.store(false, Ordering::Release);
                                break;
                            }
                        }
                    }
                }
            }
        })?;
        Ok(())
    }

    fn book_snapshot_timeout(&self) -> Duration {
        Duration::from_secs(self.config.book_snapshot_timeout_secs)
    }

    fn spawn_instrument_refresh(&self) -> anyhow::Result<()> {
        let minutes = self.config.update_instruments_interval_mins;
        if minutes == 0 {
            return Ok(());
        }

        let interval = Duration::from_secs(minutes.saturating_mul(60));
        let cancellation = self.cancellation_token.clone();
        let http_client = self.http_client.clone();
        let instrument_publish_lock = Arc::clone(&self.instrument_publish_lock);
        let data_sender = self.data_sender.clone();
        let client_id = self.client_id;

        self.session_tasks.spawn(async move {
            loop {
                let sleep = tokio::time::sleep(interval);
                tokio::pin!(sleep);
                tokio::select! {
                    () = cancellation.cancelled() => {
                        log::debug!("Instrument refresh task cancelled");
                        break;
                    }
                    () = &mut sleep => {
                        let Some(result) = cancellation
                            .run_until_cancelled(Box::pin(http_client.request_instruments()))
                            .await
                        else {
                            break;
                        };

                        let _publish_guard = instrument_publish_lock.lock();
                        if cancellation.is_cancelled() {
                            break;
                        }

                        match result {
                            Ok(instruments) => {
                                Self::apply_instruments(
                                    &instruments,
                                    &http_client,
                                    &data_sender,
                                    true,
                                );
                                log::debug!(
                                    "Instruments refreshed: client_id={client_id}, count={}",
                                    instruments.len(),
                                );
                            }
                            Err(e) => {
                                log::warn!("Failed to refresh instruments: client_id={client_id}, error={e:?}");
                            }
                        }
                    }
                }
            }
        })?;
        Ok(())
    }

    fn apply_instruments(
        instruments: &[InstrumentAny],
        http: &AxHttpClient,
        sender: &EventSender<DataEvent>,
        publish: bool,
    ) {
        if !publish {
            return;
        }

        let cached = http.instruments_cache.load();
        let accepted: Vec<_> = instruments
            .iter()
            .filter(|instrument| {
                cached
                    .get(&instrument.raw_symbol().inner())
                    .is_none_or(|current| current.ts_init() <= instrument.ts_init())
            })
            .cloned()
            .collect();

        if accepted.is_empty() {
            return;
        }

        http.cache_instruments(&accepted);
        for instrument in accepted {
            if let Err(e) = sender.send(DataEvent::Data(instrument.into())) {
                log::warn!("Failed to send instrument: {e}");
            }
        }
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "callers forward Result to trait methods"
    )]
    fn ws_symbol_op<F, Fut>(
        &mut self,
        instrument_id: InstrumentId,
        op: F,
        context: &'static str,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(AxMdWebSocketClient, String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), AxWsClientError>> + Send,
    {
        let symbol = instrument_id.symbol.to_string();
        log::debug!("{context} for {symbol}");

        let ws = self.ws_client.clone();
        self.spawn_ws(
            async move { op(ws, symbol).await.map_err(|e| anyhow::anyhow!(e)) },
            context,
        );

        Ok(())
    }

    // Runs each subscription change after the earlier ones, so the venue sees command order
    fn spawn_ws<F>(&mut self, fut: F, context: &'static str)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let mut turn = self.subscription_order.next();

        let future = async move {
            turn.wait().await;

            if let Err(e) = fut.await {
                log::error!("{context}: {e:?}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            log::warn!("Skipping AX {context} after shutdown began: {e}");
        }
    }

    fn spawn_task<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if let Err(e) = self.pending_tasks.spawn(fut) {
            log::warn!("Skipping AX data task after shutdown began: {e}");
        }
    }

    fn abort_pending_tasks(&self) {
        self.pending_tasks.begin_shutdown();
    }

    fn abort_all_tasks(&self) {
        {
            let _publish_guard = self.instrument_publish_lock.lock();
            self.cancellation_token.cancel();
        }

        self.session_tasks.begin_shutdown();
        self.abort_pending_tasks();
        self.ws_client.begin_shutdown();
    }

    async fn finish_all_tasks(&mut self) -> anyhow::Result<()> {
        self.pending_tasks.begin_shutdown();
        self.session_tasks.begin_shutdown();
        let (pending_result, session_result) = tokio::join!(
            self.pending_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
        );
        self.index_price_poller.clear();
        self.funding_rate_poller.clear();

        pending_result.map_err(|e| anyhow::anyhow!("Failed to terminate AX data tasks: {e}"))?;
        session_result
            .map_err(|e| anyhow::anyhow!("Failed to terminate AX data session tasks: {e}"))?;
        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.abort_all_tasks();

        if let Err(e) = self.ws_client.close().await {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = self.finish_all_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        self.session_established.store(false, Ordering::Release);

        if !self.shutdown_errors.is_empty() {
            anyhow::bail!(std::mem::take(&mut self.shutdown_errors).join("; "));
        }
        Ok(())
    }

    fn start_index_price_poller(&mut self) -> anyhow::Result<()> {
        let http = self.http_client.clone();
        self.index_price_poller.start(
            &self.session_tasks,
            &self.cancellation_token,
            &self.instrument_publish_lock,
            &self.data_sender,
            move |instrument_id| {
                let http = http.clone();
                async move { http.request_index_price(instrument_id).await }
            },
        )
    }

    fn start_funding_rate_poller(&mut self) -> anyhow::Result<()> {
        // Use 7-day lookback to capture latest rate across weekends/holidays
        let lookback = SignedDuration::from_hours(24 * (AX_FUNDING_RATE_LOOKBACK_DAYS));
        let clock = self.clock;
        let http = self.http_client.clone();
        self.funding_rate_poller.start(
            &self.session_tasks,
            &self.cancellation_token,
            &self.instrument_publish_lock,
            &self.data_sender,
            move |instrument_id| {
                let http = http.clone();

                async move {
                    let now: Timestamp = clock.get_time_ns().into();
                    let start = now - lookback;
                    let funding_rates = http
                        .request_funding_rates(instrument_id, Some(start), Some(now))
                        .await
                        .map_err(|e| anyhow::anyhow!(e))?;
                    Ok(funding_rates.last().copied().map(|mut update| {
                        // A polled update is live data, stamped when it arrives
                        update.ts_init = clock.get_time_ns();
                        update
                    }))
                }
            },
        )
    }
}

#[async_trait(?Send)]
impl DataClient for AxDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(*AX_VENUE)
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::debug!("Starting {}", self.client_id);
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::debug!("Stopping {}", self.client_id);

        self.abort_all_tasks();
        self.session_established.store(false, Ordering::Release);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::debug!("Resetting {}", self.client_id);

        self.abort_all_tasks();
        self.session_established.store(false, Ordering::Release);
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing {}", self.client_id);

        self.abort_all_tasks();
        self.session_established.store(false, Ordering::Release);
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Acquire)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_connected()
            && !self.cancellation_token.is_cancelled()
            && self.pending_tasks.is_open()
            && self.session_tasks.is_open()
        {
            log::debug!("Already connected {}", self.client_id);
            return Ok(());
        }

        log::info!("Connecting {}", self.client_id);

        if self.cancellation_token.is_cancelled()
            || !self.pending_tasks.is_open()
            || !self.session_tasks.is_open()
            || self.index_price_poller.running
            || self.funding_rate_poller.running
        {
            self.teardown_partial_connect().await?;
            self.session_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start AX data session generation: {e}"))?;
            self.pending_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start AX data task generation: {e}"))?;
            self.cancellation_token = CancellationToken::new();
        }
        let cancellation_token = self.cancellation_token.clone();
        let ws_client = self.ws_client.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                cancellation_token.cancel();
                ws_client.begin_shutdown();
            });

        let credential = Credential::resolve(
            self.config.api_key.clone().map(|value| value.into_inner()),
            self.config
                .api_secret
                .clone()
                .map(|value| value.into_inner()),
        )
        .context("API credentials not configured")?;

        let token = self
            .http_client
            .authenticate(
                credential.api_key(),
                credential.api_secret(),
                AX_AUTH_TOKEN_TTL_SECS,
            )
            .await
            .context("Failed to authenticate with Ax")?;
        log::debug!("Authenticated with Ax");
        self.ws_client.set_auth_token(token);

        self.http_client
            .request_account_fees()
            .await
            .context("Failed to resolve Ax account fee rates")?;

        let instruments = self
            .http_client
            .request_instruments()
            .await
            .context("Failed to fetch instruments")?;

        {
            let _publish_guard = self.instrument_publish_lock.lock();
            Self::apply_instruments(&instruments, &self.http_client, &self.data_sender, true);
        }

        log::debug!(
            "Cached {} instruments",
            self.http_client.get_cached_symbols().len()
        );

        self.ws_client
            .connect()
            .await
            .context("Failed to connect WebSocket")?;
        log::debug!("WebSocket connected");

        let session_result = async {
            // The client replays subscriptions on connect, so tracked books need fresh snapshots
            book::recovery::reset_on_reconnect(
                &self.book_sync,
                &self.ws_client,
                self.book_snapshot_timeout(),
                &self.pending_tasks.spawner()?,
            );
            self.spawn_message_handler()?;
            self.spawn_instrument_refresh()?;

            let ws_client = self.ws_client.clone();
            self.session_tasks.spawn(run_auth_token_refresh(
                self.http_client.clone(),
                credential,
                move |token| ws_client.update_auth_token(token),
            ))?;
            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!("AX data startup teardown failed: {teardown_error}")));
            }
            return Err(e);
        }

        self.session_established.store(true, Ordering::Release);
        setup_guard.disarm();
        log::info!("Connected {}", self.client_id);

        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        log::info!("Disconnecting {}", self.client_id);

        self.abort_all_tasks();
        let ws_result = self.ws_client.close().await;
        let tasks_result = self.finish_all_tasks().await;

        self.session_established.store(false, Ordering::Release);
        log::info!("Disconnected {}", self.client_id);

        ws_result?;
        tasks_result
    }

    fn subscribe_instruments(&mut self, _cmd: SubscribeInstruments) -> anyhow::Result<()> {
        // AX does not have a real-time instruments channel; instruments are fetched via HTTP
        log::debug!("Instruments subscription not applicable for AX (use request_instruments)");
        Ok(())
    }

    fn subscribe_instrument(&mut self, _cmd: SubscribeInstrument) -> anyhow::Result<()> {
        // AX does not have a real-time instrument channel; instruments are fetched via HTTP
        log::debug!("Instrument subscription not applicable for AX (use request_instrument)");
        Ok(())
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            let symbol = instrument_id.symbol;
            let level = Self::map_book_type_to_market_data_level(cmd.book_type);
            if cmd.book_type == BookType::L1_MBP {
                log::warn!(
                    "Book type L1_MBP not supported by AX for deltas, downgrading {symbol} to LEVEL_2"
                );
            }

            log::debug!("Subscribing to book deltas for {symbol} at {level:?}");

            match self.pending_tasks.spawner() {
                Ok(tasks) => book::recovery::spawn_subscription_task(
                    instrument_id,
                    level,
                    self.subscription_order.next(),
                    self.book_sync.clone(),
                    self.ws_client.clone(),
                    self.book_snapshot_timeout(),
                    &tasks,
                ),
                Err(e) => log::warn!("Skipping AX subscribe book deltas after shutdown began: {e}"),
            }

            Ok(())
        })
    }

    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.ws_symbol_op(
                instrument_id,
                |ws, s| async move { ws.subscribe_quotes(&s).await },
                "Subscribing to quotes",
            )
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.ws_symbol_op(
                instrument_id,
                |ws, s| async move { ws.subscribe_trades(&s).await },
                "Subscribing to trades",
            )
        })
    }

    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.ws_symbol_op(
                instrument_id,
                |ws, s| async move { ws.subscribe_mark_prices(&s).await },
                "Subscribing to mark prices",
            )
        })
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        self.start_index_price_poller()?;

        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if self.index_price_poller.add(instrument_id) {
                log::debug!("Subscribing to index prices for {instrument_id} (HTTP polling)");
            } else {
                log::debug!("Already subscribed to index prices for {instrument_id}");
            }

            Ok(())
        })
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            let symbol = bar_type.instrument_id().symbol.to_string();
            let width = map_bar_spec_to_candle_width(&bar_type.spec())?;
            log::debug!("Subscribing to bars for {bar_type} (width: {width:?})");

            let ws = self.ws_client.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_candles(&symbol, width)
                        .await
                        .map_err(|e| anyhow::anyhow!(e))
                },
                "subscribe bars",
            );

            Ok(())
        })
    }

    fn subscribe_funding_rates(&mut self, cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        self.start_funding_rate_poller()?;

        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if self.funding_rate_poller.add(instrument_id) {
                log::debug!("Subscribing to funding rates for {instrument_id} (HTTP polling)");
            } else {
                log::debug!("Already subscribed to funding rates for {instrument_id}");
            }

            Ok(())
        })
    }

    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.ws_symbol_op(
                instrument_id,
                |ws, s| async move { ws.subscribe_instrument_status(&s).await },
                "Subscribing to instrument status",
            )
        })
    }

    fn subscribe_instrument_close(&mut self, _cmd: SubscribeInstrumentClose) -> anyhow::Result<()> {
        log::warn!("Instrument close not supported by AX Exchange");
        Ok(())
    }

    fn unsubscribe_instruments(&mut self, _cmd: &UnsubscribeInstruments) -> anyhow::Result<()> {
        Ok(())
    }

    fn unsubscribe_instrument(&mut self, _cmd: &UnsubscribeInstrument) -> anyhow::Result<()> {
        Ok(())
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.book_sync.remove(instrument_id);

            self.ws_symbol_op(
                instrument_id,
                |ws, s| async move { ws.unsubscribe_book_deltas(&s).await },
                "Unsubscribing from book deltas",
            )
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.ws_symbol_op(
                instrument_id,
                |ws, s| async move { ws.unsubscribe_quotes(&s).await },
                "Unsubscribing from quotes",
            )
        })
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.ws_symbol_op(
                instrument_id,
                |ws, s| async move { ws.unsubscribe_trades(&s).await },
                "Unsubscribing from trades",
            )
        })
    }

    fn unsubscribe_mark_prices(&mut self, cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.ws_symbol_op(
                instrument_id,
                |ws, s| async move { ws.unsubscribe_mark_prices(&s).await },
                "Unsubscribing from mark prices",
            )
        })
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if self.index_price_poller.remove(instrument_id) {
                log::debug!("Unsubscribing from index prices for {instrument_id}");
            } else {
                log::debug!("Not subscribed to index prices for {instrument_id}");
            }

            Ok(())
        })
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            let symbol = bar_type.instrument_id().symbol.to_string();
            let width = map_bar_spec_to_candle_width(&bar_type.spec())?;
            log::debug!("Unsubscribing from bars for {bar_type}");

            let ws = self.ws_client.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_candles(&symbol, width)
                        .await
                        .map_err(|e| anyhow::anyhow!(e))
                },
                "unsubscribe bars",
            );

            Ok(())
        })
    }

    fn unsubscribe_funding_rates(&mut self, cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if self.funding_rate_poller.remove(instrument_id) {
                log::debug!("Unsubscribing from funding rates for {instrument_id}");
            } else {
                log::debug!("Not subscribed to funding rates for {instrument_id}");
            }

            Ok(())
        })
    }

    fn unsubscribe_instrument_status(
        &mut self,
        cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.ws_symbol_op(
                instrument_id,
                |ws, s| async move { ws.unsubscribe_instrument_status(&s).await },
                "Unsubscribing from instrument status",
            )
        })
    }

    fn unsubscribe_instrument_close(
        &mut self,
        _cmd: &UnsubscribeInstrumentClose,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        let http = self.http_client.clone();
        let instrument_publish_lock = Arc::clone(&self.instrument_publish_lock);
        let sender = self.data_sender.clone();
        let cancel = self.cancellation_token.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let venue = *AX_VENUE;
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let params = request.params;
        let clock = self.clock;

        self.spawn_task(async move {
            let Some(result) = cancel
                .run_until_cancelled(Box::pin(http.request_instruments()))
                .await
            else {
                return;
            };

            match result {
                Ok(instruments) => {
                    let _publish_guard = instrument_publish_lock.lock();

                    if cancel.is_cancelled() {
                        return;
                    }
                    log::debug!("Fetched {} instruments from Ax", instruments.len());

                    Self::apply_instruments(&instruments, &http, &sender, publish);

                    let response = DataResponse::Instruments(InstrumentsResponse::new(
                        request_id,
                        client_id,
                        venue,
                        instruments,
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send instruments response: {e}");
                    }
                }
                Err(e) => {
                    log::error!("Failed to request instruments: {e}");
                }
            }
        });

        Ok(())
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let instrument_publish_lock = Arc::clone(&self.instrument_publish_lock);
        let sender = self.data_sender.clone();
        let cancel = self.cancellation_token.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let symbol = instrument_id.symbol.inner();
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let params = request.params;
        let clock = self.clock;

        self.spawn_task(async move {
            let Some(result) = cancel
                .run_until_cancelled(Box::pin(http.request_instrument(symbol)))
                .await
            else {
                return;
            };

            match result {
                Ok(instrument) => {
                    let _publish_guard = instrument_publish_lock.lock();

                    if cancel.is_cancelled() {
                        return;
                    }
                    log::debug!("Fetched instrument {symbol} from Ax");

                    Self::apply_instruments(
                        std::slice::from_ref(&instrument),
                        &http,
                        &sender,
                        publish,
                    );

                    let response = DataResponse::Instrument(Box::new(InstrumentResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        instrument,
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    )));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send instrument response: {e}");
                    }
                }
                Err(e) => {
                    log::error!("Failed to request instrument {symbol}: {e}");
                }
            }
        });

        Ok(())
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let cancel = self.cancellation_token.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let symbol = instrument_id.symbol.inner();
        let depth = request.depth.map(|n| n.get());
        let params = request.params;
        let clock = self.clock;

        self.spawn_task(async move {
            match http.request_book_snapshot(symbol, depth).await {
                Ok(book) => {
                    if cancel.is_cancelled() {
                        return;
                    }
                    log::debug!(
                        "Fetched book snapshot for {symbol} ({} bids, {} asks)",
                        book.bids(None).count(),
                        book.asks(None).count(),
                    );

                    let response = DataResponse::Book(BookResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        book,
                        None,
                        None,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send book snapshot response: {e}");
                    }
                }
                Err(e) => {
                    log::error!("Failed to request book snapshot for {symbol}: {e}");
                }
            }
        });

        Ok(())
    }

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let cancel = self.cancellation_token.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let symbol = instrument_id.symbol.inner();
        let limit = request.limit.map(|n| n.get() as i32);
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let params = request.params;
        let clock = self.clock;

        self.spawn_task(async move {
            match http
                .request_trades(symbol, limit, start_nanos, end_nanos)
                .await
            {
                Ok(ticks) => {
                    if cancel.is_cancelled() {
                        return;
                    }
                    log::debug!("Fetched {} trades for {symbol}", ticks.len());

                    let response = DataResponse::Trades(TradesResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        ticks,
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send trades response: {e}");
                    }
                }
                Err(e) => {
                    log::error!("Failed to request trades for {symbol}: {e}");
                }
            }
        });

        Ok(())
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;

        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let symbol = bar_type.instrument_id().symbol.inner();
        let start = request.start;
        let end = request.end;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        let params = request.params;
        let clock = self.clock;
        let width = map_bar_spec_to_candle_width(&bar_type.spec())?;

        let cancel = self.cancellation_token.clone();

        self.spawn_task(async move {
            match http.request_bars(symbol, start, end, width).await {
                Ok(bars) => {
                    if cancel.is_cancelled() {
                        return;
                    }
                    log::debug!("Fetched {} bars for {symbol}", bars.len());

                    let response = DataResponse::Bars(BarsResponse::new(
                        request_id,
                        client_id,
                        bar_type,
                        bars,
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send bars response: {e}");
                    }
                }
                Err(e) => {
                    log::error!("Failed to request bars for {symbol}: {e}");
                }
            }
        });

        Ok(())
    }

    fn request_funding_rates(&self, request: RequestFundingRates) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let cancel = self.cancellation_token.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let symbol = instrument_id.symbol.inner();
        let start = request.start;
        let end = request.end;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        let params = request.params;
        let clock = self.clock;

        self.spawn_task(async move {
            match http.request_funding_rates(instrument_id, start, end).await {
                Ok(funding_rates) => {
                    if cancel.is_cancelled() {
                        return;
                    }
                    log::debug!("Fetched {} funding rates for {symbol}", funding_rates.len());

                    let ts_init = clock.get_time_ns();
                    let response = DataResponse::FundingRates(FundingRatesResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        funding_rates,
                        start_nanos,
                        end_nanos,
                        ts_init,
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send funding rates response: {e}");
                    }
                }
                Err(e) => {
                    log::error!("Failed to request funding rates for {symbol}: {e}");
                }
            }
        });

        Ok(())
    }
}

fn drain_status_invalidations(
    invalidations: &Arc<Mutex<AHashSet<Ustr>>>,
    instrument_states: &mut AHashMap<Ustr, AxInstrumentState>,
) {
    for symbol in invalidations.lock().drain() {
        instrument_states.remove(&symbol);
    }
}

#[expect(clippy::too_many_arguments)]
fn handle_ws_message(
    msg: AxDataWsMessage,
    sender: &EventSender<DataEvent>,
    instruments: &Arc<AtomicMap<Ustr, InstrumentAny>>,
    symbol_data_types: &Arc<AtomicMap<String, SymbolDataTypes>>,
    book_sequences: &mut AHashMap<Ustr, u64>,
    last_quotes: &mut AHashMap<Ustr, (i64, QuoteTick)>,
    candle_cache: &mut AHashMap<(Ustr, AxCandleWidth), AxMdCandle>,
    instrument_states: &mut AHashMap<Ustr, AxInstrumentState>,
    clock: &'static AtomicTime,
    book_sync: &BookSyncTracker,
    ws_client: &AxMdWebSocketClient,
    snapshot_timeout: Duration,
    book_tasks: &TaskSpawner,
) {
    match msg {
        AxDataWsMessage::Reconnected => {
            last_quotes.clear();
            candle_cache.clear();
            instrument_states.clear();
            log::info!("WebSocket reconnected");
            book::recovery::reset_on_reconnect(book_sync, ws_client, snapshot_timeout, book_tasks);
        }
        AxDataWsMessage::CandleUnsubscribed { symbol, width } => {
            candle_cache.remove(&(symbol, width));
        }
        AxDataWsMessage::MdMessage(md_msg) => {
            handle_md_message(
                md_msg,
                sender,
                instruments,
                symbol_data_types,
                book_sequences,
                last_quotes,
                candle_cache,
                instrument_states,
                clock,
                book_sync,
                ws_client,
                snapshot_timeout,
                book_tasks,
            );
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn handle_md_message(
    message: AxMdMessage,
    sender: &EventSender<DataEvent>,
    instruments: &Arc<AtomicMap<Ustr, InstrumentAny>>,
    symbol_data_types: &Arc<AtomicMap<String, SymbolDataTypes>>,
    book_sequences: &mut AHashMap<Ustr, u64>,
    last_quotes: &mut AHashMap<Ustr, (i64, QuoteTick)>,
    candle_cache: &mut AHashMap<(Ustr, AxCandleWidth), AxMdCandle>,
    instrument_states: &mut AHashMap<Ustr, AxInstrumentState>,
    clock: &'static AtomicTime,
    book_sync: &BookSyncTracker,
    ws_client: &AxMdWebSocketClient,
    snapshot_timeout: Duration,
    book_tasks: &TaskSpawner,
) {
    let ts_init = || -> UnixNanos { clock.get_time_ns() };

    let instruments_snap = instruments.load();
    let sdt_snap = symbol_data_types.load();

    match message {
        AxMdMessage::BookL1(book) => {
            let quote_epoch = ws_client.quote_epoch(book.s.as_str());
            if quote_epoch.is_none()
                && !sdt_snap
                    .get(book.s.as_str())
                    .is_some_and(|entry| entry.book_level == Some(AxMarketDataLevel::Level1))
            {
                return;
            }

            let Some(instrument) = instruments_snap.get(&book.s) else {
                log::error!(
                    "No instrument cached for symbol '{}' - cannot parse L1 book",
                    book.s
                );
                return;
            };

            match parse_book_l1_quote(&book, instrument, ts_init()) {
                Ok(quote) => {
                    publish_quote(book.s, quote_epoch.unwrap_or(0), quote, last_quotes, sender);
                }
                Err(e) => log::error!("Failed to parse L1 to QuoteTick: {e}"),
            }
        }
        AxMdMessage::BookL2(book) => {
            let symbol = book.s;
            let seq = book_sequences.entry(symbol).or_insert(0);
            *seq += 1;
            let sequence = *seq;

            let Some(instrument) = instruments_snap.get(&symbol) else {
                log::error!("No instrument cached for symbol '{symbol}' - cannot parse L2 book");
                return;
            };

            handle_book_deltas(
                parse_book_l2_deltas(&book, instrument, sequence, ts_init()),
                instrument.id(),
                sender,
                book_sync,
                ws_client,
                snapshot_timeout,
                book_tasks,
            );

            if let Some(epoch) = ws_client.quote_epoch(symbol.as_str()) {
                match parse_book_l2_quote(&book, instrument, ts_init()) {
                    Ok(quote) => publish_quote(symbol, epoch, quote, last_quotes, sender),
                    Err(e) => log::error!("Failed to parse L2 to QuoteTick: {e}"),
                }
            }
        }
        AxMdMessage::BookL3(book) => {
            let symbol = book.s;
            let seq = book_sequences.entry(symbol).or_insert(0);
            *seq += 1;
            let sequence = *seq;

            let Some(instrument) = instruments_snap.get(&symbol) else {
                log::error!("No instrument cached for symbol '{symbol}' - cannot parse L3 book");
                return;
            };

            handle_book_deltas(
                parse_book_l3_deltas(&book, instrument, sequence, ts_init()),
                instrument.id(),
                sender,
                book_sync,
                ws_client,
                snapshot_timeout,
                book_tasks,
            );

            if let Some(epoch) = ws_client.quote_epoch(symbol.as_str()) {
                match parse_book_l3_quote(&book, instrument, ts_init()) {
                    Ok(quote) => publish_quote(symbol, epoch, quote, last_quotes, sender),
                    Err(e) => log::error!("Failed to parse L3 to QuoteTick: {e}"),
                }
            }
        }
        AxMdMessage::Ticker(ticker) => {
            let Some(instrument) = instruments_snap.get(&ticker.s) else {
                log::debug!("No instrument cached for ticker symbol '{}'", ticker.s);
                return;
            };

            let instrument_id = instrument.id();
            let price_precision = instrument.price_precision();
            let ts_event =
                ax_timestamp_stn_to_unix_nanos(ticker.ts, ticker.tn).unwrap_or_else(|_| ts_init());
            let ts_init = ts_init();

            let mark_prices_subscribed = sdt_snap
                .get(ticker.s.as_str())
                .is_some_and(|e| e.mark_prices);

            if mark_prices_subscribed && let Some(mark_price) = ticker.m {
                match Price::from_decimal_dp(mark_price, price_precision) {
                    Ok(price) => {
                        let update = MarkPriceUpdate::new(instrument_id, price, ts_event, ts_init);
                        let _ = sender.send(DataEvent::Data(Data::MarkPrice(update)));
                    }
                    Err(e) => {
                        log::error!("Failed to parse mark price for {}: {e}", ticker.s);
                    }
                }
            }

            if let Some(state) = ticker.i {
                let status_subscribed = sdt_snap
                    .get(ticker.s.as_str())
                    .is_some_and(|e| e.instrument_status);

                if status_subscribed {
                    let prev = instrument_states.insert(ticker.s, state);
                    if prev != Some(state) {
                        let action = MarketStatusAction::from(state);
                        let status = InstrumentStatus::new(
                            instrument_id,
                            action,
                            ts_event,
                            ts_init,
                            None,
                            None,
                            Some(state == AxInstrumentState::Open),
                            None,
                            None,
                        );
                        let _ = sender.send(DataEvent::Data(Data::InstrumentStatus(status)));
                    }
                }
            }
        }
        AxMdMessage::Trade(trade) => {
            let trades_subscribed = sdt_snap.get(trade.s.as_str()).is_some_and(|e| e.trades);

            if !trades_subscribed {
                return;
            }

            let Some(instrument) = instruments_snap.get(&trade.s) else {
                log::error!(
                    "No instrument cached for symbol '{}' - cannot parse trade",
                    trade.s
                );
                return;
            };

            match parse_trade_tick(&trade, instrument, ts_init()) {
                Ok(tick) => {
                    let _ = sender.send(DataEvent::Data(Data::Trade(tick)));
                }
                Err(e) => log::error!("Failed to parse trade to TradeTick: {e}"),
            }
        }
        AxMdMessage::Candle(candle) => {
            let cache_key = (candle.symbol, candle.width);

            let closed_candle = if let Some(cached) = candle_cache.get(&cache_key) {
                if cached.ts == candle.ts {
                    None
                } else {
                    Some(cached.clone())
                }
            } else {
                None
            };

            candle_cache.insert(cache_key, candle);

            if let Some(closed) = closed_candle {
                let Some(instrument) = instruments_snap.get(&closed.symbol) else {
                    log::error!(
                        "No instrument cached for symbol '{}' - cannot parse candle",
                        closed.symbol
                    );
                    return;
                };

                match parse_candle_bar(&closed, instrument, ts_init()) {
                    Ok(bar) => {
                        let _ = sender.send(DataEvent::Data(Data::Bar(bar)));
                    }
                    Err(e) => log::error!("Failed to parse candle to Bar: {e}"),
                }
            }
        }
        AxMdMessage::Heartbeat(_) => {
            log::trace!("Received heartbeat");
        }
        AxMdMessage::SubscriptionResponse(_) | AxMdMessage::Error(_) => {}
    }
}

fn publish_quote(
    symbol: Ustr,
    epoch: i64,
    quote: QuoteTick,
    last_quotes: &mut AHashMap<Ustr, (i64, QuoteTick)>,
    sender: &EventSender<DataEvent>,
) {
    match last_quotes.entry(symbol) {
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            let (previous_epoch, previous) = *entry.get();
            if previous_epoch == epoch
                && previous.ts_event == quote.ts_event
                && previous.has_same_bid_ask(&quote)
            {
                log::trace!(
                    "Suppressing repeated AX quote for {symbol}, ts_event={}",
                    quote.ts_event
                );
                return;
            }

            entry.insert((epoch, quote));
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert((epoch, quote));
        }
    }

    let _ = sender.send(DataEvent::Data(Data::Quote(quote)));
}

// Emits a book snapshot its book accepts, or recovers a book whose frame failed to parse
fn handle_book_deltas(
    deltas: anyhow::Result<OrderBookDeltas>,
    instrument_id: InstrumentId,
    sender: &EventSender<DataEvent>,
    book_sync: &BookSyncTracker,
    ws_client: &AxMdWebSocketClient,
    snapshot_timeout: Duration,
    book_tasks: &TaskSpawner,
) {
    match deltas {
        Ok(deltas) => {
            if book_sync.record_snapshot(instrument_id, Instant::now()) {
                let _ = sender.send(DataEvent::Data(Data::BookDeltas(Box::new(deltas))));
            }
        }
        Err(e) => {
            log::error!("Failed to parse book frame for {instrument_id}: {e}");
            book::recovery::reject_snapshot(
                instrument_id,
                book_sync,
                ws_client,
                snapshot_timeout,
                book_tasks,
            );
        }
    }
}

fn index_price_changed(last: Option<&IndexPriceUpdate>, update: &IndexPriceUpdate) -> bool {
    last.is_none_or(|last| last.ts_event != update.ts_event || last.value != update.value)
}

// Polls one HTTP data type for every subscribed instrument from a single task. AX takes one
// symbol per request, so each cycle requests the instruments in turn
#[derive(Debug)]
struct BatchPoller<T> {
    label: &'static str,
    interval: Duration,
    changed: fn(Option<&T>, &T) -> bool,
    to_data: fn(T) -> Data,
    targets: Arc<Mutex<AHashMap<InstrumentId, PollTarget<T>>>>,
    wake: Arc<tokio::sync::Notify>,
    running: bool,
}

impl<T: Copy + Send + 'static> BatchPoller<T> {
    fn new(
        label: &'static str,
        interval: Duration,
        changed: fn(Option<&T>, &T) -> bool,
        to_data: fn(T) -> Data,
    ) -> Self {
        Self {
            label,
            interval,
            changed,
            to_data,
            targets: Arc::new(Mutex::new(AHashMap::new())),
            wake: Arc::new(tokio::sync::Notify::new()),
            running: false,
        }
    }

    fn add(&self, instrument_id: InstrumentId) -> bool {
        {
            let mut targets = self.targets.lock();
            if targets.contains_key(&instrument_id) {
                return false;
            }

            targets.insert(
                instrument_id,
                PollTarget {
                    last: None,
                    polled: false,
                    warned_empty: false,
                },
            );
        }

        // Poll the new instrument now rather than at the next cycle
        self.wake.notify_one();
        true
    }

    fn remove(&self, instrument_id: InstrumentId) -> bool {
        self.targets.lock().remove(&instrument_id).is_some()
    }

    fn start<F, Fut>(
        &mut self,
        tasks: &TaskGroup,
        parent: &CancellationToken,
        publish_lock: &Arc<Mutex<()>>,
        sender: &EventSender<DataEvent>,
        fetch: F,
    ) -> anyhow::Result<()>
    where
        F: Fn(InstrumentId) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Option<T>>> + Send,
    {
        // Stop and reset cancel the session but leave `running` set until disconnect clears it
        if self.running && !parent.is_cancelled() {
            return Ok(());
        }

        let cancellation = parent.child_token();
        let task = self.poll_loop(
            cancellation,
            Arc::clone(publish_lock),
            sender.clone(),
            fetch,
        );

        tasks.spawn(task)?;
        self.running = true;
        Ok(())
    }

    fn poll_loop<F, Fut>(
        &self,
        cancellation: CancellationToken,
        publish_lock: Arc<Mutex<()>>,
        sender: EventSender<DataEvent>,
        fetch: F,
    ) -> impl Future<Output = ()> + Send + 'static
    where
        F: Fn(InstrumentId) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Option<T>>> + Send,
    {
        let label = self.label;
        let period = self.interval;
        let changed = self.changed;
        let to_data = self.to_data;
        let targets = Arc::clone(&self.targets);
        let wake = Arc::clone(&self.wake);

        async move {
            // New targets are polled on wake, so cycles start one period later
            let mut interval =
                tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                let poll_all = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => break,
                    () = wake.notified() => false,
                    _ = interval.tick() => true,
                };
                let instrument_ids: Vec<InstrumentId> = targets
                    .lock()
                    .iter()
                    .filter(|(_, target)| poll_all || !target.polled)
                    .map(|(instrument_id, _)| *instrument_id)
                    .collect();

                for instrument_id in instrument_ids {
                    // Unsubscribed before its turn in this cycle
                    if !targets.lock().contains_key(&instrument_id) {
                        continue;
                    }

                    // Check cancellation first so a shutdown stops HTTP retries and pages
                    let result = tokio::select! {
                        biased;
                        () = cancellation.cancelled() => break,
                        result = fetch(instrument_id) => result,
                    };

                    let _publish_guard = publish_lock.lock();

                    if cancellation.is_cancelled() {
                        break;
                    }

                    let mut targets = targets.lock();

                    // Unsubscribed while the request was in flight
                    let Some(target) = targets.get_mut(&instrument_id) else {
                        continue;
                    };

                    let symbol = instrument_id.symbol;
                    if let Some(update) = target.record(result, changed, label, symbol)
                        && let Err(e) = sender.send(DataEvent::Data(to_data(update)))
                    {
                        log::error!("Failed to send {label} for {symbol}: {e}");
                    }
                }
            }

            log::debug!("Stopped {label} polling");
        }
    }

    fn clear(&mut self) {
        self.targets.lock().clear();
        self.running = false;
    }
}

#[derive(Debug)]
struct PollTarget<T> {
    last: Option<T>,
    polled: bool,
    warned_empty: bool,
}

impl<T: Copy> PollTarget<T> {
    // Returns the update to publish when it changed since the last one
    fn record(
        &mut self,
        result: anyhow::Result<Option<T>>,
        changed: fn(Option<&T>, &T) -> bool,
        label: &str,
        symbol: Symbol,
    ) -> Option<T> {
        self.polled = true;

        match result {
            Ok(Some(update)) => {
                if !changed(self.last.as_ref(), &update) {
                    return None;
                }

                self.last = Some(update);
                Some(update)
            }
            Ok(None) => {
                if !self.warned_empty {
                    log::warn!("No {label} returned for {symbol}");
                    self.warned_empty = true;
                }

                None
            }
            Err(e) => {
                log::error!("Failed to poll {label} for {symbol}: {e}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::AtomicUsize};

    use ahash::{AHashMap, AHashSet};
    use futures_util::future::BoxFuture;
    use nautilus_model::types::Quantity;
    use parking_lot::Mutex;
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::http::{models::AxInstrumentsResponse, parse::parse_instrument};

    #[rstest]
    #[case::first(None, "1.0001", 10, true)]
    #[case::unchanged(Some(("1.0001", 10)), "1.0001", 10, false)]
    #[case::new_timestamp(Some(("1.0001", 10)), "1.0001", 11, true)]
    #[case::new_value(Some(("1.0001", 10)), "1.0002", 10, true)]
    fn test_index_price_changed(
        #[case] last: Option<(&str, u64)>,
        #[case] value: &str,
        #[case] ts_event: u64,
        #[case] expected: bool,
    ) {
        let instrument_id = InstrumentId::from("SPY-PERP.AX");

        let last = last.map(|(value, ts_event)| {
            IndexPriceUpdate::new(
                instrument_id,
                Price::from(value),
                UnixNanos::from(ts_event),
                UnixNanos::from(1),
            )
        });

        let update = IndexPriceUpdate::new(
            instrument_id,
            Price::from(value),
            UnixNanos::from(ts_event),
            UnixNanos::from(2),
        );

        assert_eq!(index_price_changed(last.as_ref(), &update), expected);
    }

    #[rstest]
    fn test_publish_quote_suppresses_only_repeats_in_the_same_epoch() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let mut last_quotes = AHashMap::new();
        let symbol = Ustr::from("EURUSD-PERP");

        let first = QuoteTick::new(
            InstrumentId::from("EURUSD-PERP.AX"),
            Price::from("1.0900"),
            Price::from("1.0901"),
            Quantity::from(100),
            Quantity::from(200),
            UnixNanos::from(1),
            UnixNanos::from(2),
        );

        let repeated = QuoteTick {
            ts_init: UnixNanos::from(3),
            ..first
        };

        let later = QuoteTick {
            ts_event: UnixNanos::from(4),
            ts_init: UnixNanos::from(5),
            ..first
        };

        let changed = QuoteTick {
            ask_price: Price::from("1.0902"),
            ..later
        };

        for (epoch, quote) in [
            (1, first),
            (1, repeated),
            (2, repeated),
            (2, later),
            (2, changed),
            (2, later),
        ] {
            publish_quote(symbol, epoch, quote, &mut last_quotes, &sender);
        }

        for expected in [first, repeated, later, changed, later] {
            let DataEvent::Data(Data::Quote(actual)) = receiver.try_recv().unwrap() else {
                panic!("expected quote");
            };

            assert_eq!(actual, expected);
            assert_eq!(actual.ts_init, expected.ts_init);
        }

        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_bounded_instrument_response_does_not_replace_live_parser_definition() {
        let fixture = include_str!("../test_data/http_get_instruments.json");
        let response: AxInstrumentsResponse = serde_json::from_str(fixture).unwrap();
        let definition = &response.instruments[0];
        let live = parse_instrument(definition, UnixNanos::from(1), UnixNanos::from(1)).unwrap();
        let bounded = parse_instrument(definition, UnixNanos::from(2), UnixNanos::from(2)).unwrap();
        let http = AxHttpClient::new(None, None, 60, 3, 1000, 10_000, None).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        http.cache_instruments(std::slice::from_ref(&live));

        AxDataClient::apply_instruments(&[bounded], &http, &sender, false);

        let cached = http.get_instrument(&live.raw_symbol().inner()).unwrap();
        assert_eq!(cached.ts_init(), live.ts_init());
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    fn test_drain_status_invalidations_removes_cached_state() {
        let invalidations = Arc::new(Mutex::new(AHashSet::new()));
        let mut states = AHashMap::new();
        let sym = Ustr::from("EURUSD-PERP");

        states.insert(sym, AxInstrumentState::Open);
        invalidations.lock().insert(sym);

        drain_status_invalidations(&invalidations, &mut states);

        assert!(!states.contains_key(&sym));
        assert!(invalidations.lock().is_empty());
    }

    #[rstest]
    fn test_drain_status_invalidations_no_op_when_empty() {
        let invalidations = Arc::new(Mutex::new(AHashSet::new()));
        let mut states = AHashMap::new();
        let sym = Ustr::from("EURUSD-PERP");
        states.insert(sym, AxInstrumentState::Open);

        drain_status_invalidations(&invalidations, &mut states);

        assert!(states.contains_key(&sym));
    }

    #[rstest]
    #[tokio::test]
    async fn test_batch_poller_polls_instruments_in_turn() {
        let poller = BatchPoller::new(
            "index price",
            Duration::from_hours(1),
            index_price_changed,
            Data::IndexPrice,
        );

        let initial = ["EURUSD-PERP.AX", "JPYUSD-PERP.AX", "XAG-PERP.AX"].map(InstrumentId::from);
        let late = InstrumentId::from("SPY-PERP.AX");

        for instrument_id in initial {
            poller.add(instrument_id);
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));

        let fetch = {
            let calls = Arc::clone(&calls);
            let in_flight = Arc::clone(&in_flight);
            let max_in_flight = Arc::clone(&max_in_flight);
            move |instrument_id: InstrumentId| {
                let calls = Arc::clone(&calls);
                let in_flight = Arc::clone(&in_flight);
                let max_in_flight = Arc::clone(&max_in_flight);

                async move {
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(current, Ordering::SeqCst);
                    calls.lock().push(instrument_id);

                    // Yield so concurrent requests would overlap
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                    }

                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Ok(Some(IndexPriceUpdate::new(
                        instrument_id,
                        Price::from("1.0"),
                        UnixNanos::from(1),
                        UnixNanos::from(1),
                    )))
                }
            }
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let task = poller.poll_loop(
            cancellation.clone(),
            Arc::new(Mutex::new(())),
            tx.into(),
            fetch,
        );

        let handle = tokio::spawn(task);

        let mut emitted = recv_index_price_ids(&mut rx, initial.len()).await;
        poller.add(late);
        emitted.extend(recv_index_price_ids(&mut rx, 1).await);
        cancellation.cancel();
        handle.await.unwrap();

        let mut expected: Vec<InstrumentId> = initial.into_iter().chain([late]).collect();
        expected.sort();
        let mut polled = calls.lock().clone();
        polled.sort();
        emitted.sort();
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
        assert_eq!(polled, expected);
        assert_eq!(emitted, expected);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_batch_poller_polls_new_subscription_before_due_cycle() {
        let poller = BatchPoller::new(
            "index price",
            Duration::from_secs(10),
            index_price_changed,
            Data::IndexPrice,
        );

        let existing = InstrumentId::from("EURUSD-PERP.AX");
        let late = InstrumentId::from("SPY-PERP.AX");
        poller.add(existing);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());
        let fetch =
            gated_index_price_fetch(Arc::clone(&calls), Arc::clone(&started), Arc::clone(&gate));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let task = poller.poll_loop(
            cancellation.clone(),
            Arc::new(Mutex::new(())),
            tx.into(),
            fetch,
        );

        let handle = tokio::spawn(task);
        wait_first_poll(&started).await;

        // Make the subscription wake and the cycle tick ready while the first poll is in flight
        poller.add(late);
        tokio::time::advance(Duration::from_secs(10)).await;
        gate.notify_one();
        recv_index_price_ids(&mut rx, 2).await;

        for _ in 0..3 {
            tokio::task::yield_now().await;
        }

        cancellation.cancel();
        handle.await.unwrap();

        let calls = calls.lock().clone();
        let mut cycle = calls[2..].to_vec();
        cycle.sort();
        let mut expected_cycle = vec![existing, late];
        expected_cycle.sort();
        assert_eq!(calls[..2], [existing, late]);
        assert_eq!(cycle, expected_cycle);
    }

    #[rstest]
    #[tokio::test]
    async fn test_batch_poller_skips_instrument_removed_before_its_turn() {
        let poller = BatchPoller::new(
            "index price",
            Duration::from_hours(1),
            index_price_changed,
            Data::IndexPrice,
        );

        let pair = ["EURUSD-PERP.AX", "XAG-PERP.AX"].map(InstrumentId::from);
        let late = InstrumentId::from("SPY-PERP.AX");

        for instrument_id in pair {
            poller.add(instrument_id);
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());
        let fetch =
            gated_index_price_fetch(Arc::clone(&calls), Arc::clone(&started), Arc::clone(&gate));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let task = poller.poll_loop(
            cancellation.clone(),
            Arc::new(Mutex::new(())),
            tx.into(),
            fetch,
        );

        let handle = tokio::spawn(task);
        wait_first_poll(&started).await;

        // Unsubscribe the other instrument while the first poll of the cycle is in flight
        let first = calls.lock()[0];
        let removed = if first == pair[0] { pair[1] } else { pair[0] };
        poller.remove(removed);

        // The late subscription polls after the cycle, so its update proves the cycle finished
        poller.add(late);
        gate.notify_one();
        let emitted = recv_index_price_ids(&mut rx, 2).await;
        cancellation.cancel();
        handle.await.unwrap();

        assert_eq!(emitted, [first, late]);
        assert_eq!(*calls.lock(), [first, late]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_batch_poller_cancellation_drops_fetch_before_retry() {
        let poller = BatchPoller::new(
            "index price",
            Duration::from_hours(1),
            index_price_changed,
            Data::IndexPrice,
        );

        poller.add(InstrumentId::from("SPY-PERP.AX"));

        let attempts = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let retry = Arc::new(tokio::sync::Notify::new());

        let fetch = {
            let attempts = Arc::clone(&attempts);
            let started = Arc::clone(&started);
            let retry = Arc::clone(&retry);
            move |_instrument_id: InstrumentId| {
                let attempts = Arc::clone(&attempts);
                let started = Arc::clone(&started);
                let retry = Arc::clone(&retry);

                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();

                    // Back off, then make the retry attempt
                    retry.notified().await;
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Ok(None::<IndexPriceUpdate>)
                }
            }
        };

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let task = poller.poll_loop(
            cancellation.clone(),
            Arc::new(Mutex::new(())),
            tx.into(),
            fetch,
        );

        let handle = tokio::spawn(task);
        wait_first_poll(&started).await;

        // The backoff ends as the session is cancelled
        retry.notify_one();
        cancellation.cancel();
        handle.await.unwrap();

        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn test_batch_poller_start_keeps_running_task() {
        let mut poller = BatchPoller::new(
            "index price",
            Duration::from_hours(1),
            index_price_changed,
            Data::IndexPrice,
        );

        let tasks = TaskGroup::new();
        let parent = CancellationToken::new();
        let publish_lock = Arc::new(Mutex::new(()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();

        let fetch_for = |marker: Arc<()>| {
            move |_instrument_id: InstrumentId| {
                let _marker = Arc::clone(&marker);
                async move { Ok(None::<IndexPriceUpdate>) }
            }
        };

        let first = Arc::new(());
        let second = Arc::new(());

        poller
            .start(
                &tasks,
                &parent,
                &publish_lock,
                &sender,
                fetch_for(Arc::clone(&first)),
            )
            .unwrap();
        poller
            .start(
                &tasks,
                &parent,
                &publish_lock,
                &sender,
                fetch_for(Arc::clone(&second)),
            )
            .unwrap();
        let counts = (Arc::strong_count(&first), Arc::strong_count(&second));
        parent.cancel();

        // The running task keeps the first fetch; the second start drops its fetch unused
        assert_eq!(counts, (2, 1));
    }

    #[rstest]
    #[tokio::test]
    async fn test_batch_poller_start_after_session_shutdown_fails() {
        let mut poller = BatchPoller::new(
            "index price",
            Duration::from_hours(1),
            index_price_changed,
            Data::IndexPrice,
        );

        let tasks = TaskGroup::new();
        let parent = CancellationToken::new();
        let publish_lock = Arc::new(Mutex::new(()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let fetch = |_instrument_id: InstrumentId| async { Ok(None::<IndexPriceUpdate>) };

        poller
            .start(&tasks, &parent, &publish_lock, &sender, fetch)
            .unwrap();

        // Stop and reset cancel the session and close task admission
        parent.cancel();
        tasks.begin_shutdown();
        let result = poller.start(&tasks, &parent, &publish_lock, &sender, fetch);

        assert_eq!(
            result.unwrap_err().to_string(),
            "task group admission is closed"
        );
    }

    #[rstest]
    fn test_poll_target_record_emits_only_changes() {
        let instrument_id = InstrumentId::from("SPY-PERP.AX");

        let first = IndexPriceUpdate::new(
            instrument_id,
            Price::from("739.16"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        let repeat = IndexPriceUpdate::new(
            instrument_id,
            first.value,
            first.ts_event,
            UnixNanos::from(9),
        );

        let changed = IndexPriceUpdate::new(
            instrument_id,
            Price::from("739.20"),
            UnixNanos::from(2),
            UnixNanos::from(10),
        );

        let mut target = PollTarget {
            last: None,
            polled: false,
            warned_empty: false,
        };

        let results: [anyhow::Result<Option<IndexPriceUpdate>>; 5] = [
            Ok(Some(first)),
            Ok(Some(repeat)),
            Ok(None),
            Err(anyhow::anyhow!("request failed")),
            Ok(Some(changed)),
        ];

        let emitted = results.map(|result| {
            target.record(
                result,
                index_price_changed,
                "index price",
                instrument_id.symbol,
            )
        });

        assert_eq!(emitted, [Some(first), None, None, None, Some(changed)]);
    }

    async fn recv_index_price_ids(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        count: usize,
    ) -> Vec<InstrumentId> {
        let mut instrument_ids = Vec::new();
        while instrument_ids.len() < count {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("Timeout waiting for index price")
                .expect("Data event channel closed");

            if let DataEvent::Data(Data::IndexPrice(update)) = event {
                instrument_ids.push(update.instrument_id);
            }
        }

        instrument_ids
    }

    // Holds the first poll until `gate` is notified, and signals `started` when it begins
    fn gated_index_price_fetch(
        calls: Arc<Mutex<Vec<InstrumentId>>>,
        started: Arc<tokio::sync::Notify>,
        gate: Arc<tokio::sync::Notify>,
    ) -> impl Fn(InstrumentId) -> BoxFuture<'static, anyhow::Result<Option<IndexPriceUpdate>>> {
        move |instrument_id: InstrumentId| {
            let mut calls = calls.lock();
            let gated = calls.is_empty();
            calls.push(instrument_id);

            if gated {
                started.notify_one();
            }

            let gate = Arc::clone(&gate);

            Box::pin(async move {
                if gated {
                    gate.notified().await;
                }

                Ok(Some(IndexPriceUpdate::new(
                    instrument_id,
                    Price::from("1.0"),
                    UnixNanos::from(1),
                    UnixNanos::from(1),
                )))
            })
        }
    }

    async fn wait_first_poll(started: &tokio::sync::Notify) {
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("Timeout waiting for first poll");
    }
}
