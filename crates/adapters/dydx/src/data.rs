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

//! Live market data client implementation for the dYdX adapter.

use std::{
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use dashmap::{DashMap, mapref::entry::Entry};
use futures_util::{Stream, StreamExt, pin_mut};
use nautilus_common::{
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    live::{runner::get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent, DataResponse,
        data::{
            BarsResponse, BookResponse, FundingRatesResponse, InstrumentResponse,
            InstrumentsResponse, RequestBars, RequestBookSnapshot, RequestFundingRates,
            RequestInstrument, RequestInstruments, RequestTrades, SubscribeBars,
            SubscribeBookDeltas, SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
            SubscribeInstrumentStatus, SubscribeInstruments, SubscribeMarkPrices, SubscribeQuotes,
            SubscribeTrades, TradesResponse, UnsubscribeBars, UnsubscribeBookDeltas,
            UnsubscribeFundingRates, UnsubscribeIndexPrices, UnsubscribeInstrument,
            UnsubscribeInstrumentStatus, UnsubscribeInstruments, UnsubscribeMarkPrices,
            UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
};
use nautilus_core::{
    AtomicMap, AtomicSet,
    datetime::datetime_to_unix_nanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControlFactory,
    task::{TaskGroup, TaskGroupGuard, TaskSpawner},
};
use nautilus_model::{
    data::{
        Bar, BarSpecification, BarType, BookOrder, Data as NautilusData, FundingRateUpdate,
        IndexPriceUpdate, InstrumentStatus, MarkPriceUpdate, OrderBookDelta, OrderBookDeltas,
        QuoteTick,
    },
    enums::{BookAction, BookType, MarketStatusAction, OrderSide, RecordFlag},
    identifiers::{ClientId, InstrumentId, Symbol, Venue},
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
    types::{Price, Quantity, fixed::FIXED_PRECISION},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        consts::DYDX_VENUE,
        enums::DydxCandleResolution,
        instrument_cache::InstrumentCache,
        parse::{extract_raw_symbol, parse_decimal},
    },
    config::DydxDataClientConfig,
    http::client::{DydxHttpClient, bar_type_to_resolution},
    websocket::{
        client::{DYDX_WS_TOPIC_DELIMITER, DydxWebSocketClient, candle_ids_from_topics},
        enums::{DydxWsChannel, DydxWsOutputMessage},
        parse as ws_parse,
    },
};

const INSTRUMENT_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);
const INSTRUMENT_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// dYdX data client for live market data streaming and historical data requests.
///
/// This client integrates with the Nautilus `DataEngine` to provide:
/// - Real-time market data via WebSocket subscriptions
/// - Historical data via REST API requests
/// - Automatic instrument discovery and caching
/// - Connection lifecycle management
#[derive(Debug)]
pub struct DydxDataClient {
    clock: &'static AtomicTime,
    client_id: ClientId,
    config: DydxDataClientConfig,
    http_client: DydxHttpClient,
    ws_client: DydxWebSocketClient,
    session_established: AtomicBool,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    data_sender: EventSender<DataEvent>,
    instrument_cache: Arc<InstrumentCache>,
    instrument_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    instrument_publish_lock: Arc<parking_lot::Mutex<()>>,
    order_books: Arc<DashMap<InstrumentId, OrderBook>>,
    last_quotes: Arc<DashMap<InstrumentId, QuoteTick>>,
    incomplete_bars: Arc<DashMap<BarType, Bar>>,
    bar_type_mappings: Arc<AtomicMap<String, BarType>>,
    active_quote_subs: Arc<AtomicSet<InstrumentId>>,
    active_delta_subs: Arc<AtomicSet<InstrumentId>>,
    active_trade_subs: Arc<AtomicSet<InstrumentId>>,
    active_bar_subs: Arc<AtomicMap<(InstrumentId, String), BarType>>,
    active_mark_price_subs: Arc<AtomicSet<InstrumentId>>,
    active_index_price_subs: Arc<AtomicSet<InstrumentId>>,
    active_funding_rate_subs: Arc<AtomicSet<InstrumentId>>,
    active_instrument_status_subs: Arc<AtomicSet<InstrumentId>>,
    last_instrument_statuses: Arc<DashMap<InstrumentId, InstrumentStatus>>,
}

impl DydxDataClient {
    fn map_bar_spec_to_resolution(spec: &BarSpecification) -> anyhow::Result<&'static str> {
        let resolution: &'static str = DydxCandleResolution::from_bar_spec(spec)?.into();
        Ok(resolution)
    }

    /// Creates a new [`DydxDataClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the client fails to initialize.
    pub fn new(
        client_id: ClientId,
        config: DydxDataClientConfig,
        http_client: DydxHttpClient,
        ws_client: DydxWebSocketClient,
    ) -> anyhow::Result<Self> {
        let clock = get_atomic_clock_realtime();
        let data_sender = get_data_event_sender();
        let ws_client =
            ws_client.with_socket_factory(SocketControlFactory::new(client_id, Some(*DYDX_VENUE)));

        let instrument_cache = Arc::clone(http_client.instrument_cache());
        let session_tasks = TaskGroup::new();
        let command_tasks = TaskGroup::new();

        Ok(Self {
            clock,
            client_id,
            config,
            http_client,
            ws_client,
            session_established: AtomicBool::new(false),
            session_tasks,
            command_tasks,
            shutdown_errors: Vec::new(),
            data_sender,
            instrument_cache,
            instrument_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            instrument_publish_lock: Arc::new(parking_lot::Mutex::new(())),
            order_books: Arc::new(DashMap::new()),
            last_quotes: Arc::new(DashMap::new()),
            incomplete_bars: Arc::new(DashMap::new()),
            bar_type_mappings: Arc::new(AtomicMap::new()),
            active_quote_subs: Arc::new(AtomicSet::new()),
            active_delta_subs: Arc::new(AtomicSet::new()),
            active_trade_subs: Arc::new(AtomicSet::new()),
            active_bar_subs: Arc::new(AtomicMap::new()),
            active_mark_price_subs: Arc::new(AtomicSet::new()),
            active_index_price_subs: Arc::new(AtomicSet::new()),
            active_funding_rate_subs: Arc::new(AtomicSet::new()),
            active_instrument_status_subs: Arc::new(AtomicSet::new()),
            last_instrument_statuses: Arc::new(DashMap::new()),
        })
    }

    /// Returns the venue for this data client.
    #[must_use]
    pub fn venue(&self) -> Venue {
        *DYDX_VENUE
    }

    /// Returns a reference to the client configuration.
    #[must_use]
    pub fn config(&self) -> &DydxDataClientConfig {
        &self.config
    }

    /// Returns `true` when the client is connected.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Relaxed)
    }

    fn spawn_ws<F>(&self, fut: F, context: &'static str)
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let future = async move {
            if let Err(e) = fut.await {
                log::error!("{context}: {e:?}");
            }
        };

        if let Err(e) = self.command_tasks.spawn(future) {
            log::warn!("Skipping dYdX {context} after shutdown began: {e}");
        }
    }

    fn spawn_command<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Err(e) = self.command_tasks.spawn(future) {
            log::warn!("Skipping dYdX data command after shutdown began: {e}");
        }
    }

    fn spawn_ws_stream_handler(
        &self,
        stream: impl Stream<Item = DydxWsOutputMessage> + Send + 'static,
        ctx: WsMessageContext,
    ) -> anyhow::Result<()> {
        let cancellation = self.session_tasks.cancellation_token();

        let future = async move {
            log::debug!("Message processing task started");
            pin_mut!(stream);

            loop {
                tokio::select! {
                    maybe_msg = stream.next() => {
                        match maybe_msg {
                            Some(msg) => Self::handle_ws_message(msg, &ctx),
                            None => {
                                log::debug!("WebSocket message channel closed");
                                break;
                            }
                        }
                    }
                    () = cancellation.cancelled() => {
                        log::debug!("WebSocket message task cancelled");
                        break;
                    }
                }
            }
            log::debug!("WebSocket stream handler ended");
        };

        self.session_tasks
            .spawn(future)
            .context("failed to register dYdX WebSocket stream task")?;
        Ok(())
    }

    fn spawn_instrument_refresh(&self) -> anyhow::Result<()> {
        let cancellation = self.session_tasks.cancellation_token();
        let instrument_refresh_lock = self.instrument_refresh_lock.clone();
        let publish_lock = self.instrument_publish_lock.clone();
        let http_client = self.http_client.clone();
        let instrument_cache = self.instrument_cache.clone();
        let ws_client = self.ws_client.clone();
        let data_sender = self.data_sender.clone();

        self.session_tasks
            .spawn(async move {
                let mut interval = tokio::time::interval_at(
                    tokio::time::Instant::now() + INSTRUMENT_REFRESH_INTERVAL,
                    INSTRUMENT_REFRESH_INTERVAL,
                );
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    let refresh = async {
                        interval.tick().await;
                        let _guard = instrument_refresh_lock.lock().await;

                        let result = http_client.request_instruments(None).await;
                        let _publish_guard = publish_lock.lock();

                        if cancellation.is_cancelled() {
                            return;
                        }

                        match result {
                            Ok(instruments) => publish_changed_definitions(
                                &instrument_cache,
                                &ws_client,
                                &data_sender,
                                &instruments,
                            ),
                            Err(e) => log::warn!("Failed to refresh dYdX instruments: {e}"),
                        }
                    };

                    tokio::select! {
                        biased;
                        () = cancellation.cancelled() => break,
                        () = refresh => {}
                    }
                }
            })
            .context("failed to register dYdX instrument refresh task")?;

        Ok(())
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, command_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.command_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
        );
        session_result.context("failed to finish dYdX data session tasks")?;
        command_result.context("failed to finish dYdX data command tasks")?;
        Ok(())
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.command_tasks.is_open() {
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
            self.ws_client.begin_shutdown();
            self.finish_shutdown().await?;
            self.session_tasks
                .start_generation()
                .context("failed to start dYdX data session task generation")?;
            self.command_tasks
                .start_generation()
                .context("failed to start dYdX data command task generation")?;
        }
        Ok(())
    }

    async fn finish_shutdown(&mut self) -> anyhow::Result<()> {
        if let Err(e) = self
            .ws_client
            .disconnect()
            .await
            .context("failed to disconnect dYdX websocket")
        {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = self.finish_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        if !self.shutdown_errors.is_empty() {
            anyhow::bail!(std::mem::take(&mut self.shutdown_errors).join("; "));
        }
        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.ws_client.begin_shutdown();
        let shutdown_result = self.finish_shutdown().await;
        self.session_established.store(false, Ordering::Release);
        shutdown_result
    }

    async fn bootstrap_instruments(&self) -> anyhow::Result<Vec<InstrumentAny>> {
        self.http_client
            .fetch_and_cache_instruments()
            .await
            .context("failed to load instruments from dYdX")?;

        let instruments: Vec<InstrumentAny> = self.http_client.all_instruments();

        if instruments.is_empty() {
            log::warn!("No instruments were loaded");
            return Ok(instruments);
        }

        log::debug!("Loaded {} instruments into shared cache", instruments.len());

        self.ws_client.cache_instruments(instruments.clone());

        for instrument in &instruments {
            if let Err(e) = self
                .data_sender
                .send(DataEvent::Data(instrument.clone().into()))
            {
                log::warn!("Failed to publish instrument {}: {e}", instrument.id());
            }
        }
        log::debug!("Published {} instruments to data engine", instruments.len());

        Ok(instruments)
    }
}

#[async_trait::async_trait(?Send)]
impl DataClient for DydxDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(*DYDX_VENUE)
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Starting: client_id={}, is_testnet={}",
            self.client_id,
            self.http_client.is_testnet()
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!("Stopping {}", self.client_id);

        {
            let _guard = self.instrument_publish_lock.lock();
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
        }

        self.ws_client.begin_shutdown();
        self.session_established.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::debug!("Resetting {}", self.client_id);

        {
            let _guard = self.instrument_publish_lock.lock();
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
        }

        self.ws_client.begin_shutdown();
        self.last_quotes.clear();
        self.session_established.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing {}", self.client_id);
        self.stop()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_connected() && self.session_tasks.is_open() && self.command_tasks.is_open() {
            return Ok(());
        }

        log::info!("Connecting");

        self.prepare_task_groups().await?;
        self.last_quotes.clear();
        let ws_client = self.ws_client.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.command_tasks], move || {
                ws_client.begin_shutdown();
            });

        {
            let _refresh_guard = self.instrument_refresh_lock.lock().await;
            self.bootstrap_instruments().await?;
        }

        let session_result = async {
            self.ws_client
                .connect()
                .await
                .context("failed to connect dYdX websocket")?;

            self.ws_client
                .subscribe_markets()
                .await
                .context("failed to subscribe to markets channel")?;

            let command_spawner = self
                .command_tasks
                .spawner()
                .context("dYdX data command task admission is closed")?;
            let ctx = WsMessageContext {
                clock: self.clock,
                data_sender: self.data_sender.clone(),
                instrument_cache: self.instrument_cache.clone(),
                order_books: self.order_books.clone(),
                last_quotes: self.last_quotes.clone(),
                ws_client: self.ws_client.clone(),
                http_client: self.http_client.clone(),
                active_quote_subs: self.active_quote_subs.clone(),
                active_delta_subs: self.active_delta_subs.clone(),
                active_trade_subs: self.active_trade_subs.clone(),
                active_bar_subs: self.active_bar_subs.clone(),
                incomplete_bars: self.incomplete_bars.clone(),
                bar_type_mappings: self.bar_type_mappings.clone(),
                active_mark_price_subs: self.active_mark_price_subs.clone(),
                active_index_price_subs: self.active_index_price_subs.clone(),
                active_funding_rate_subs: self.active_funding_rate_subs.clone(),
                active_instrument_status_subs: self.active_instrument_status_subs.clone(),
                last_instrument_statuses: self.last_instrument_statuses.clone(),
                bars_timestamp_on_close: self.ws_client.bars_timestamp_on_close(),
                pending_bars: Arc::new(DashMap::new()),
                instrument_refreshes: Arc::new(DashMap::new()),
                instrument_refresh_lock: self.instrument_refresh_lock.clone(),
                instrument_publish_lock: self.instrument_publish_lock.clone(),
                command_spawner,
            };

            let stream = self.ws_client.stream();
            self.spawn_instrument_refresh()?;
            self.spawn_ws_stream_handler(stream, ctx)?;

            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "dYdX data startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        self.session_established.store(true, Ordering::Relaxed);
        setup_guard.disarm();
        log::info!("Connected");

        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        log::info!("Disconnecting");

        self.teardown_partial_connect().await?;

        self.last_quotes.clear();
        self.last_instrument_statuses.clear();
        self.session_established.store(false, Ordering::Relaxed);
        log::info!("Disconnected dYdX data client");

        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Relaxed)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    fn subscribe_instruments(&mut self, _cmd: SubscribeInstruments) -> anyhow::Result<()> {
        log::debug!(
            "subscribe_instruments: dYdX instruments discovered via global v4_markets channel"
        );
        Ok(())
    }

    fn subscribe_instrument(&mut self, cmd: SubscribeInstrument) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if let Some(instrument) = self.instrument_cache.get(&instrument_id) {
                log::debug!("Sending cached instrument for {instrument_id}");

                if let Err(e) = self.data_sender.send(DataEvent::Data(instrument.into())) {
                    log::warn!("Failed to send instrument {instrument_id}: {e}");
                }
            } else {
                log::warn!(
                    "Instrument {} not found in cache (available: {})",
                    instrument_id,
                    self.instrument_cache.len()
                );
            }

            Ok(())
        })
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            if cmd.book_type != BookType::L2_MBP {
                anyhow::bail!(
                    "dYdX only supports L2_MBP order book deltas, received {:?}",
                    cmd.book_type
                );
            }

            self.ensure_order_book(instrument_id, BookType::L2_MBP);
            self.active_delta_subs.insert(instrument_id);

            let ws = self.ws_client.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_orderbook(instrument_id)
                        .await
                        .context("orderbook subscription")
                },
                "dYdX orderbook subscription",
            );

            Ok(())
        })
    }

    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!(
                "Subscribe_quotes for {instrument_id}: subscribing to orderbook WS channel for quote synthesis"
            );

            self.last_quotes.remove(&instrument_id);
            self.ensure_order_book(instrument_id, BookType::L2_MBP);
            self.active_quote_subs.insert(instrument_id);
            let ws = self.ws_client.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_orderbook(instrument_id)
                        .await
                        .context("orderbook subscription (for quotes)")
                },
                "dYdX orderbook subscription (quotes)",
            );

            Ok(())
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.ws_client.clone();

            self.active_trade_subs.insert(instrument_id);
            self.spawn_ws(
                async move {
                    ws.subscribe_trades(instrument_id)
                        .await
                        .context("trade subscription")
                },
                "dYdX trade subscription",
            );

            Ok(())
        })
    }

    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_mark_price_subs.insert(instrument_id);
            log::debug!("Subscribed to mark prices for {instrument_id} (via v4_markets channel)");
            Ok(())
        })
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_index_price_subs.insert(instrument_id);
            log::debug!("Subscribed to index prices for {instrument_id} (via v4_markets channel)");
            Ok(())
        })
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            let ws = self.ws_client.clone();
            let instrument_id = bar_type.instrument_id();
            let spec = bar_type.spec();

            let resolution = Self::map_bar_spec_to_resolution(&spec)?;
            self.active_bar_subs
                .insert((instrument_id, resolution.to_string()), bar_type);

            let ticker = extract_raw_symbol(instrument_id.symbol.as_str());
            let topic = format!("{ticker}/{resolution}");
            self.bar_type_mappings.insert(topic, bar_type);

            self.spawn_ws(
                async move {
                    ws.subscribe_candles(instrument_id, resolution)
                        .await
                        .context("candles subscription")
                },
                "dYdX candles subscription",
            );

            Ok(())
        })
    }

    fn subscribe_funding_rates(&mut self, cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_funding_rate_subs.insert(instrument_id);
            log::debug!("Subscribed to funding rates for {instrument_id} (via v4_markets channel)");
            Ok(())
        })
    }

    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_instrument_status_subs.insert(instrument_id);
            log::debug!(
                "Subscribed to instrument status for {instrument_id} (via v4_markets channel)"
            );

            // Replay last known status (initial snapshot arrives before subscription)
            if let Some(status) = self.last_instrument_statuses.get(&instrument_id)
                && let Err(e) = self
                    .data_sender
                    .send(DataEvent::Data(NautilusData::InstrumentStatus(*status)))
            {
                log::error!("Failed to replay instrument status for {instrument_id}: {e}");
            }

            Ok(())
        })
    }

    fn unsubscribe_instruments(&mut self, _cmd: &UnsubscribeInstruments) -> anyhow::Result<()> {
        log::debug!("unsubscribe_instruments: dYdX markets channel is global; no-op");
        Ok(())
    }

    fn unsubscribe_instrument(&mut self, _cmd: &UnsubscribeInstrument) -> anyhow::Result<()> {
        log::debug!("unsubscribe_instrument: dYdX markets channel is global; no-op");
        Ok(())
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_delta_subs.remove(&instrument_id);

            let ws = self.ws_client.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_orderbook(instrument_id)
                        .await
                        .context("orderbook unsubscription")
                },
                "dYdX orderbook unsubscription",
            );

            Ok(())
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!("unsubscribe_quotes for {instrument_id}: removing quote subscription");

            self.active_quote_subs.remove(&instrument_id);
            self.last_quotes.remove(&instrument_id);

            let ws = self.ws_client.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_orderbook(instrument_id)
                        .await
                        .context("orderbook unsubscription (for quotes)")
                },
                "dYdX orderbook unsubscription (quotes)",
            );

            Ok(())
        })
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_trade_subs.remove(&instrument_id);

            let ws = self.ws_client.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_trades(instrument_id)
                        .await
                        .context("trade unsubscription")
                },
                "dYdX trade unsubscription",
            );

            Ok(())
        })
    }

    fn unsubscribe_mark_prices(&mut self, cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_mark_price_subs.remove(&instrument_id);
            log::debug!("Unsubscribed from mark prices for {instrument_id}");
            Ok(())
        })
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_index_price_subs.remove(&instrument_id);
            log::debug!("Unsubscribed from index prices for {instrument_id}");
            Ok(())
        })
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            let ws = self.ws_client.clone();
            let instrument_id = bar_type.instrument_id();
            let spec = bar_type.spec();

            let resolution = Self::map_bar_spec_to_resolution(&spec)?;

            self.active_bar_subs
                .remove(&(instrument_id, resolution.to_string()));

            let ticker = extract_raw_symbol(instrument_id.symbol.as_str());
            let topic = format!("{ticker}/{resolution}");
            self.bar_type_mappings.remove(&topic);

            self.spawn_ws(
                async move {
                    ws.unsubscribe_candles(instrument_id, resolution)
                        .await
                        .context("candles unsubscription")
                },
                "dYdX candles unsubscription",
            );

            Ok(())
        })
    }

    fn unsubscribe_funding_rates(&mut self, cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_funding_rate_subs.remove(&instrument_id);
            log::debug!("Unsubscribed from funding rates for {instrument_id}");
            Ok(())
        })
    }

    fn unsubscribe_instrument_status(
        &mut self,
        cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.active_instrument_status_subs.remove(&instrument_id);
            log::debug!("Unsubscribed from instrument status for {instrument_id}");
            Ok(())
        })
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        if request.start.is_some() {
            log::warn!(
                "Requesting instrument {instrument_id} with specified `start` which has no effect"
            );
        }

        if request.end.is_some() {
            log::warn!(
                "Requesting instrument {instrument_id} with specified `end` which has no effect"
            );
        }

        let instrument_cache = self.instrument_cache.clone();
        let ws_client = self.ws_client.clone();
        let instrument_refresh_lock = self.instrument_refresh_lock.clone();
        let publish_lock = self.instrument_publish_lock.clone();
        let cancel = self.command_tasks.cancellation_token();
        let sender = self.data_sender.clone();
        let http = self.http_client.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let start = request.start;
        let end = request.end;
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        let publish = request.start.is_none() && request.end.is_none();

        self.spawn_command(async move {
            let Some(_refresh_guard) = cancel
                .run_until_cancelled(instrument_refresh_lock.lock())
                .await
            else {
                return;
            };

            let Some(result) = cancel
                .run_until_cancelled(Box::pin(http.request_instruments(None)))
                .await
            else {
                return;
            };

            let _publish_guard = publish_lock.lock();

            if cancel.is_cancelled() {
                return;
            }

            let instrument = match result {
                Ok(instruments) => {
                    if publish {
                        publish_changed_definitions(
                            &instrument_cache,
                            &ws_client,
                            &sender,
                            &instruments,
                        );
                    }
                    instruments.into_iter().find(|i| i.id() == instrument_id)
                }
                Err(e) => {
                    log::error!("Failed to fetch instruments from dYdX: {e:?}");
                    None
                }
            };

            if let Some(inst) = instrument {
                let response = DataResponse::Instrument(Box::new(InstrumentResponse::new(
                    request_id,
                    client_id,
                    instrument_id,
                    inst,
                    start_nanos,
                    end_nanos,
                    clock.get_time_ns(),
                    params,
                )));

                if let Err(e) = sender.send(DataEvent::Response(response)) {
                    log::error!("Failed to send instrument response: {e}");
                }
            } else {
                log::error!("Instrument {instrument_id} not found");
            }
        });

        Ok(())
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let instrument_cache = self.instrument_cache.clone();
        let ws_client = self.ws_client.clone();
        let instrument_refresh_lock = self.instrument_refresh_lock.clone();
        let publish_lock = self.instrument_publish_lock.clone();
        let cancel = self.command_tasks.cancellation_token();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let venue = self.venue();
        let start = request.start;
        let end = request.end;
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        let publish = request.start.is_none() && request.end.is_none();

        self.spawn_command(async move {
            let Some(_refresh_guard) = cancel
                .run_until_cancelled(instrument_refresh_lock.lock())
                .await
            else {
                return;
            };

            let Some(result) = cancel
                .run_until_cancelled(Box::pin(http.request_instruments(None)))
                .await
            else {
                return;
            };

            let _publish_guard = publish_lock.lock();

            if cancel.is_cancelled() {
                return;
            }

            match result {
                Ok(instruments) => {
                    log::debug!("Fetched {} instruments from dYdX", instruments.len());

                    if publish {
                        publish_changed_definitions(
                            &instrument_cache,
                            &ws_client,
                            &sender,
                            &instruments,
                        );
                    }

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
                    log::error!("Failed to fetch instruments from dYdX: {e:?}");

                    let response = DataResponse::Instruments(InstrumentsResponse::new(
                        request_id,
                        client_id,
                        venue,
                        Vec::new(),
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send empty instruments response: {e}");
                    }
                }
            }
        });

        Ok(())
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        if request.depth.is_some() {
            log::warn!(
                "Requesting book snapshot for {instrument_id} with specified `depth` which has no effect"
            );
        }

        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;

        self.spawn_command(async move {
            let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

            match http_client.request_orderbook_snapshot(instrument_id).await {
                Ok(deltas) => {
                    if let Err(e) = book.apply_deltas(&deltas) {
                        log::error!("Failed to apply book snapshot for {instrument_id}: {e}");
                        book.reset();
                    }
                }
                Err(e) => {
                    log::error!("Book snapshot request failed for {instrument_id}: {e:?}");
                }
            }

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
        });

        Ok(())
    }

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        self.spawn_command(async move {
            match http_client
                .request_trade_ticks(instrument_id, start, end, limit)
                .await
                .context("failed to request trades from dYdX")
            {
                Ok(trades) => {
                    let response = DataResponse::Trades(TradesResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        trades,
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
                    log::error!("Trade request failed for {instrument_id}: {e:?}");

                    let response = DataResponse::Trades(TradesResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        Vec::new(),
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send empty trades response: {e}");
                    }
                }
            }
        });

        Ok(())
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;
        bar_type_to_resolution(&bar_type)?;

        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        self.spawn_command(async move {
            match http_client
                .request_bars(bar_type, start, end, limit, true)
                .await
                .context("failed to request bars from dYdX")
            {
                Ok(bars) => {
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
                    log::error!("Bar request failed for {bar_type}: {e:?}");

                    let response = DataResponse::Bars(BarsResponse::new(
                        request_id,
                        client_id,
                        bar_type,
                        Vec::new(),
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send empty bars response: {e}");
                    }
                }
            }
        });

        Ok(())
    }

    fn request_funding_rates(&self, request: RequestFundingRates) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        self.spawn_command(async move {
            match http_client
                .request_funding_rates(instrument_id, start, end, limit)
                .await
                .context("failed to request funding rates from dYdX")
            {
                Ok(funding_rates) => {
                    let response = DataResponse::FundingRates(FundingRatesResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        funding_rates,
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send funding rates response: {e}");
                    }
                }
                Err(e) => {
                    log::error!("Funding rates request failed for {instrument_id}: {e:?}");

                    let response = DataResponse::FundingRates(FundingRatesResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        Vec::new(),
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send empty funding rates response: {e}");
                    }
                }
            }
        });

        Ok(())
    }
}

impl DydxDataClient {
    /// Returns a cached instrument by `InstrumentId`.
    #[must_use]
    pub fn get_instrument(&self, instrument_id: &InstrumentId) -> Option<InstrumentAny> {
        self.instrument_cache.get(instrument_id)
    }

    /// Returns all cached instruments.
    #[must_use]
    pub fn get_instruments(&self) -> Vec<InstrumentAny> {
        self.instrument_cache.all_instruments()
    }

    /// Caches a single instrument.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        self.instrument_cache.insert_instrument_only(instrument);
    }

    /// Caches multiple instruments.
    ///
    /// Clears the existing cache first, then adds all provided instruments.
    pub fn cache_instruments(&self, instruments: Vec<InstrumentAny>) {
        self.instrument_cache.clear();
        self.instrument_cache.insert_instruments_only(instruments);
    }

    fn ensure_order_book(&self, instrument_id: InstrumentId, book_type: BookType) {
        self.order_books
            .entry(instrument_id)
            .or_insert_with(|| OrderBook::new(instrument_id, book_type));
    }

    /// Returns the `BarType` for a given WebSocket candle topic.
    #[must_use]
    pub fn get_bar_type_for_topic(&self, topic: &str) -> Option<BarType> {
        self.bar_type_mappings.load().get(topic).copied()
    }

    /// Returns all registered bar topics.
    #[must_use]
    pub fn get_bar_topics(&self) -> Vec<String> {
        self.bar_type_mappings.load().keys().cloned().collect()
    }

    fn handle_ws_message(message: DydxWsOutputMessage, ctx: &WsMessageContext) {
        let ts_init = ctx.clock.get_time_ns();

        match message {
            DydxWsOutputMessage::Trades { id, contents } => {
                let Some(instrument) = ctx.instrument_cache.get_by_market(&id) else {
                    log::warn!("No instrument cached for market {id}");
                    return;
                };
                let instrument_id = instrument.id();
                match ws_parse::parse_trades(instrument_id, &instrument, &contents, ts_init) {
                    Ok(data) => {
                        Self::handle_data_message(
                            data,
                            &ctx.data_sender,
                            &ctx.incomplete_bars,
                            ctx.clock,
                        );
                    }
                    Err(e) => log::error!("Failed to parse trade ticks for {id}: {e}"),
                }
            }
            DydxWsOutputMessage::OrderbookSnapshot { id, contents } => {
                let Some(instrument) = ctx.instrument_cache.get_by_market(&id) else {
                    log::warn!("No instrument cached for market {id}");
                    return;
                };
                let instrument_id = instrument.id();

                match ws_parse::parse_orderbook_snapshot(
                    &instrument_id,
                    &contents,
                    instrument.price_precision(),
                    instrument.size_precision(),
                    ts_init,
                ) {
                    Ok(deltas) => {
                        Self::handle_deltas_message(
                            deltas,
                            &ctx.data_sender,
                            &ctx.order_books,
                            &ctx.last_quotes,
                            &ctx.instrument_cache,
                            &ctx.active_quote_subs,
                            &ctx.active_delta_subs,
                        );
                    }
                    Err(e) => log::error!("Failed to parse orderbook snapshot for {id}: {e}"),
                }
            }
            DydxWsOutputMessage::OrderbookUpdate { id, contents } => {
                let Some(instrument) = ctx.instrument_cache.get_by_market(&id) else {
                    log::warn!("No instrument cached for market {id}");
                    return;
                };
                let instrument_id = instrument.id();

                match ws_parse::parse_orderbook_deltas(
                    &instrument_id,
                    &contents,
                    instrument.price_precision(),
                    instrument.size_precision(),
                    ts_init,
                ) {
                    Ok(deltas) => {
                        Self::handle_deltas_message(
                            deltas,
                            &ctx.data_sender,
                            &ctx.order_books,
                            &ctx.last_quotes,
                            &ctx.instrument_cache,
                            &ctx.active_quote_subs,
                            &ctx.active_delta_subs,
                        );
                    }
                    Err(e) => log::error!("Failed to parse orderbook deltas for {id}: {e}"),
                }
            }
            DydxWsOutputMessage::OrderbookBatch { id, updates } => {
                let Some(instrument) = ctx.instrument_cache.get_by_market(&id) else {
                    log::warn!("No instrument cached for market {id}");
                    return;
                };
                let instrument_id = instrument.id();
                let price_precision = instrument.price_precision();
                let size_precision = instrument.size_precision();

                let mut all_deltas = Vec::new();
                let last_idx = updates.len().saturating_sub(1);

                for (i, update) in updates.iter().enumerate() {
                    let is_last = i == last_idx;
                    let result = if is_last {
                        ws_parse::parse_orderbook_deltas(
                            &instrument_id,
                            update,
                            price_precision,
                            size_precision,
                            ts_init,
                        )
                        .map(|d| d.deltas)
                    } else {
                        ws_parse::parse_orderbook_deltas_with_flag(
                            &instrument_id,
                            update,
                            price_precision,
                            size_precision,
                            ts_init,
                            false,
                        )
                    };

                    match result {
                        Ok(deltas) => all_deltas.extend(deltas),
                        Err(e) => {
                            log::error!("Failed to parse orderbook batch delta {i} for {id}: {e}");
                            return;
                        }
                    }
                }

                if all_deltas.is_empty() {
                    return;
                }
                let deltas = OrderBookDeltas::new(instrument_id, all_deltas);
                Self::handle_deltas_message(
                    deltas,
                    &ctx.data_sender,
                    &ctx.order_books,
                    &ctx.last_quotes,
                    &ctx.instrument_cache,
                    &ctx.active_quote_subs,
                    &ctx.active_delta_subs,
                );
            }
            DydxWsOutputMessage::Candles { id, contents } => {
                let parts: Vec<&str> = id.splitn(2, '/').collect();
                if parts.len() != 2 {
                    log::warn!("Unexpected candle topic format: {id}");
                    return;
                }
                let ticker = parts[0];

                let Some(bar_type) = ctx.bar_type_mappings.load().get(&id).copied() else {
                    log::debug!("No bar type mapping for candle topic {id}");
                    return;
                };

                let Some(instrument) = ctx.instrument_cache.get_by_market(ticker) else {
                    log::warn!("No instrument cached for market {ticker}");
                    return;
                };

                match ws_parse::parse_candle_bar(
                    bar_type,
                    &instrument,
                    &contents,
                    ctx.bars_timestamp_on_close,
                    ts_init,
                ) {
                    Ok(bar) => {
                        let prev = ctx.pending_bars.get(&id).map(|r| *r);
                        if let Some(prev_bar) = prev
                            && bar.ts_event != prev_bar.ts_event
                        {
                            Self::emit_bar_guarded(prev_bar, ctx);
                        }
                        ctx.pending_bars.insert(id, bar);
                    }
                    Err(e) => log::error!("Failed to parse candle bar for {id}: {e}"),
                }
            }
            DydxWsOutputMessage::Markets(contents) => {
                Self::handle_markets_message(&contents, ctx, ts_init);
            }
            DydxWsOutputMessage::SubaccountSubscribed(_) => {
                log::debug!("Ignoring subaccount subscribed on data client");
            }
            DydxWsOutputMessage::SubaccountsChannelData(_) => {
                log::debug!("Ignoring subaccounts channel data on data client");
            }
            DydxWsOutputMessage::BlockHeight { .. } => {
                log::debug!("Ignoring block height on data client");
            }
            DydxWsOutputMessage::Error(err) => {
                log::warn!("dYdX WS error: {err}");
            }
            DydxWsOutputMessage::Reconnected { topics } => {
                Self::clear_reconnected_quotes(&topics, ctx);
                let reconnected_candles = candle_ids_from_topics(&topics);
                ctx.pending_bars
                    .retain(|id, _| !reconnected_candles.contains(id));

                let total_subs = ctx.active_quote_subs.len()
                    + ctx.active_delta_subs.len()
                    + ctx.active_trade_subs.len()
                    + ctx.active_bar_subs.len();

                log::info!(
                    "dYdX WS reconnected; handler replayed channel subscriptions (active data subscriptions: total={}, quotes={}, deltas={}, trades={}, bars={})",
                    total_subs,
                    ctx.active_quote_subs.len(),
                    ctx.active_delta_subs.len(),
                    ctx.active_trade_subs.len(),
                    ctx.active_bar_subs.len()
                );
            }
        }
    }

    fn clear_reconnected_quotes(topics: &[String], ctx: &WsMessageContext) {
        let prefix = format!(
            "{}{}",
            DydxWsChannel::Orderbook.as_ref(),
            DYDX_WS_TOPIC_DELIMITER,
        );

        for topic in topics {
            if let Some(ticker) = topic.strip_prefix(&prefix) {
                ctx.last_quotes
                    .remove(&Self::instrument_id_from_ticker(ticker));
            }
        }
    }

    fn instrument_id_from_ticker(ticker: &str) -> InstrumentId {
        let symbol = format!("{ticker}-PERP");
        InstrumentId::new(Symbol::new(&symbol), *DYDX_VENUE)
    }

    fn handle_markets_message(
        contents: &crate::websocket::messages::DydxMarketsContents,
        ctx: &WsMessageContext,
        ts_init: nautilus_core::UnixNanos,
    ) {
        if let Some(ref oracle_prices) = contents.oracle_prices {
            for (ticker, oracle_data) in oracle_prices {
                let instrument_id = Self::instrument_id_from_ticker(ticker);

                let Ok(price) = parse_oracle_price(&oracle_data.oracle_price) else {
                    log::warn!("Failed to parse oracle price for {ticker}");
                    continue;
                };

                if ctx.active_mark_price_subs.contains(&instrument_id) {
                    let mark_price = MarkPriceUpdate::new(instrument_id, price, ts_init, ts_init);
                    let data = NautilusData::MarkPrice(mark_price);
                    if let Err(e) = ctx.data_sender.send(DataEvent::Data(data)) {
                        log::error!("Failed to emit mark price for {instrument_id}: {e}");
                    }
                }

                if ctx.active_index_price_subs.contains(&instrument_id) {
                    let index_price = IndexPriceUpdate::new(instrument_id, price, ts_init, ts_init);
                    let data = NautilusData::IndexPrice(index_price);
                    if let Err(e) = ctx.data_sender.send(DataEvent::Data(data)) {
                        log::error!("Failed to emit index price for {instrument_id}: {e}");
                    }
                }
            }
        }

        Self::handle_markets_trading_data(contents.trading.as_ref(), ctx, ts_init, false);
        Self::handle_markets_trading_data(contents.markets.as_ref(), ctx, ts_init, true);
    }

    fn handle_markets_trading_data(
        trading: Option<
            &std::collections::HashMap<String, crate::websocket::messages::DydxMarketTradingUpdate>,
        >,
        ctx: &WsMessageContext,
        ts_init: nautilus_core::UnixNanos,
        is_snapshot: bool,
    ) {
        let Some(trading_map) = trading else {
            return;
        };

        for (ticker, update) in trading_map {
            let instrument_id = Self::instrument_id_from_ticker(ticker);

            if let Some(status) = &update.status {
                if *status == crate::common::enums::DydxMarketStatus::Unknown {
                    log::warn!("Skipping unmodeled dYdX market status for {instrument_id}");
                } else {
                    let action = MarketStatusAction::from(*status);
                    let is_trading =
                        matches!(status, crate::common::enums::DydxMarketStatus::Active);

                    let instrument_status = InstrumentStatus::new(
                        instrument_id,
                        action,
                        ts_init,
                        ts_init,
                        None,
                        None,
                        Some(is_trading),
                        None,
                        None,
                    );

                    ctx.last_instrument_statuses
                        .insert(instrument_id, instrument_status);

                    if ctx.active_instrument_status_subs.contains(&instrument_id)
                        && let Err(e) =
                            ctx.data_sender
                                .send(DataEvent::Data(NautilusData::InstrumentStatus(
                                    instrument_status,
                                )))
                    {
                        log::error!("Failed to emit instrument status for {instrument_id}: {e}");
                    }
                }
            }

            let is_active = update.status.as_ref().is_none_or(|status| {
                matches!(status, crate::common::enums::DydxMarketStatus::Active)
            });

            if is_active && market_definition_changed(ctx, instrument_id, update) {
                Self::refresh_instrument(Ustr::from(ticker.as_str()), ctx);
            }

            if let Some(ref rate_str) = update.next_funding_rate {
                if let Ok(rate) = Decimal::from_str(rate_str) {
                    if ctx.active_funding_rate_subs.contains(&instrument_id) {
                        let funding_rate = FundingRateUpdate {
                            instrument_id,
                            rate,
                            interval: Some(60),
                            next_funding_ns: None,
                            ts_event: ts_init,
                            ts_init,
                        };

                        if let Err(e) = ctx
                            .data_sender
                            .send(DataEvent::Data(NautilusData::FundingRate(funding_rate)))
                        {
                            log::error!("Failed to emit funding rate for {instrument_id}: {e}");
                        }
                    }
                } else {
                    log::warn!("Failed to parse next_funding_rate for {ticker}: {rate_str}");
                }
            }

            if is_snapshot
                && let Some(ref oracle_price_str) = update.oracle_price
                && let Ok(price) = parse_oracle_price(oracle_price_str)
            {
                if ctx.active_mark_price_subs.contains(&instrument_id) {
                    let mark_price = MarkPriceUpdate::new(instrument_id, price, ts_init, ts_init);
                    let data = NautilusData::MarkPrice(mark_price);

                    if let Err(e) = ctx.data_sender.send(DataEvent::Data(data)) {
                        log::error!("Failed to emit mark price for {instrument_id}: {e}");
                    }
                }

                if ctx.active_index_price_subs.contains(&instrument_id) {
                    let index_price = IndexPriceUpdate::new(instrument_id, price, ts_init, ts_init);
                    let data = NautilusData::IndexPrice(index_price);

                    if let Err(e) = ctx.data_sender.send(DataEvent::Data(data)) {
                        log::error!("Failed to emit index price for {instrument_id}: {e}");
                    }
                }
            }
        }
    }

    fn emit_bar_guarded(bar: Bar, ctx: &WsMessageContext) {
        let current_time_ns = ctx.clock.get_time_ns();
        if bar.ts_event <= current_time_ns {
            ctx.incomplete_bars.remove(&bar.bar_type);
            if let Err(e) = ctx
                .data_sender
                .send(DataEvent::Data(NautilusData::Bar(bar)))
            {
                log::error!("Failed to emit completed bar: {e}");
            }
        } else {
            ctx.incomplete_bars.insert(bar.bar_type, bar);
        }
    }

    fn refresh_instrument(ticker: Ustr, ctx: &WsMessageContext) {
        let refreshes = ctx.instrument_refreshes.clone();
        if !begin_instrument_refresh(&refreshes, ticker, tokio::time::Instant::now()) {
            return;
        }

        let http_client = ctx.http_client.clone();
        let ws_client = ctx.ws_client.clone();
        let data_sender = ctx.data_sender.clone();
        let active_refreshes = refreshes.clone();
        let instrument_refresh_lock = ctx.instrument_refresh_lock.clone();
        let publish_lock = ctx.instrument_publish_lock.clone();
        let cancel = ctx.command_spawner.cancellation_token();
        if let Err(e) = ctx.command_spawner.spawn(async move {
            let Some(_refresh_guard) = cancel
                .run_until_cancelled(instrument_refresh_lock.lock())
                .await
            else {
                return;
            };

            let Some(result) = cancel
                .run_until_cancelled(Box::pin(
                    http_client.fetch_single_instrument(ticker.as_str()),
                ))
                .await
            else {
                return;
            };

            let _publish_guard = publish_lock.lock();

            if cancel.is_cancelled() {
                return;
            }

            match result {
                Ok(Some((instrument, market))) => {
                    http_client
                        .instrument_cache()
                        .insert(instrument.clone(), market);
                    publish_instrument_definition(&ws_client, &data_sender, instrument);
                }
                Ok(None) => log::debug!("dYdX instrument {ticker} not found or inactive"),
                Err(e) => log::warn!("Failed to refresh dYdX instrument {ticker}: {e}"),
            }

            active_refreshes.insert(
                ticker,
                Some(tokio::time::Instant::now() + INSTRUMENT_REFRESH_COOLDOWN),
            );
        }) {
            refreshes.remove(&ticker);
            log::warn!("Skipping dYdX instrument refresh after shutdown began: {e}");
        }
    }

    fn handle_data_message(
        payloads: Vec<NautilusData>,
        data_sender: &EventSender<DataEvent>,
        incomplete_bars: &Arc<DashMap<BarType, Bar>>,
        clock: &'static AtomicTime,
    ) {
        for data in payloads {
            if let NautilusData::Bar(bar) = data {
                Self::handle_bar_message(bar, data_sender, incomplete_bars, clock);
            } else if let Err(e) = data_sender.send(DataEvent::Data(data)) {
                log::error!("Failed to emit data event: {e}");
            }
        }
    }

    fn handle_bar_message(
        bar: Bar,
        data_sender: &EventSender<DataEvent>,
        incomplete_bars: &Arc<DashMap<BarType, Bar>>,
        clock: &'static AtomicTime,
    ) {
        let current_time_ns = clock.get_time_ns();
        let bar_type = bar.bar_type;

        if bar.ts_event <= current_time_ns {
            incomplete_bars.remove(&bar_type);

            if let Err(e) = data_sender.send(DataEvent::Data(NautilusData::Bar(bar))) {
                log::error!("Failed to emit completed bar: {e}");
            }
        } else {
            log::trace!(
                "Caching incomplete bar for {} (ts_event={}, current={})",
                bar_type,
                bar.ts_event,
                current_time_ns
            );
            incomplete_bars.insert(bar_type, bar);
        }
    }

    fn resolve_crossed_order_book(
        book: &mut OrderBook,
        venue_deltas: OrderBookDeltas,
        instrument: &InstrumentAny,
    ) -> anyhow::Result<OrderBookDeltas> {
        let instrument_id = venue_deltas.instrument_id;
        let ts_init = venue_deltas.ts_init;

        // If the input batch is a snapshot, every synthetic and terminator delta must
        // carry F_SNAPSHOT as well so consumers apply the whole batch as one
        // replacement image rather than a snapshot followed by standalone updates.
        let snapshot_flag = RecordFlag::F_SNAPSHOT as u8;
        let is_snapshot_batch = venue_deltas
            .deltas
            .iter()
            .any(|d| d.flags & snapshot_flag != 0);
        let synthetic_flags = if is_snapshot_batch { snapshot_flag } else { 0 };

        book.apply_deltas(&venue_deltas)?;
        let mut all_deltas = venue_deltas.deltas;

        let mut is_crossed = if let (Some(bid_price), Some(ask_price)) =
            (book.best_bid_price(), book.best_ask_price())
        {
            bid_price >= ask_price
        } else {
            false
        };

        while is_crossed {
            log::debug!(
                "Resolving crossed order book for {}: bid={:?} >= ask={:?}",
                instrument_id,
                book.best_bid_price(),
                book.best_ask_price()
            );

            let bid_price = match book.best_bid_price() {
                Some(p) => p,
                None => break,
            };
            let ask_price = match book.best_ask_price() {
                Some(p) => p,
                None => break,
            };
            let bid_size = match book.best_bid_size() {
                Some(s) => s,
                None => break,
            };
            let ask_size = match book.best_ask_size() {
                Some(s) => s,
                None => break,
            };

            let mut temp_deltas = Vec::new();

            if bid_size > ask_size {
                let new_bid_size = Quantity::from_decimal_dp(
                    bid_size.as_decimal() - ask_size.as_decimal(),
                    instrument.size_precision(),
                )?;
                temp_deltas.push(OrderBookDelta::new(
                    instrument_id,
                    BookAction::Update,
                    BookOrder::new(OrderSide::Buy, bid_price, new_bid_size, 0),
                    synthetic_flags,
                    0,
                    ts_init,
                    ts_init,
                ));
                temp_deltas.push(OrderBookDelta::new(
                    instrument_id,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Sell,
                        ask_price,
                        Quantity::zero(instrument.size_precision()),
                        0,
                    ),
                    synthetic_flags,
                    0,
                    ts_init,
                    ts_init,
                ));
            } else if bid_size < ask_size {
                let new_ask_size = Quantity::from_decimal_dp(
                    ask_size.as_decimal() - bid_size.as_decimal(),
                    instrument.size_precision(),
                )?;
                temp_deltas.push(OrderBookDelta::new(
                    instrument_id,
                    BookAction::Update,
                    BookOrder::new(OrderSide::Sell, ask_price, new_ask_size, 0),
                    synthetic_flags,
                    0,
                    ts_init,
                    ts_init,
                ));
                temp_deltas.push(OrderBookDelta::new(
                    instrument_id,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Buy,
                        bid_price,
                        Quantity::zero(instrument.size_precision()),
                        0,
                    ),
                    synthetic_flags,
                    0,
                    ts_init,
                    ts_init,
                ));
            } else {
                temp_deltas.push(OrderBookDelta::new(
                    instrument_id,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Buy,
                        bid_price,
                        Quantity::zero(instrument.size_precision()),
                        0,
                    ),
                    synthetic_flags,
                    0,
                    ts_init,
                    ts_init,
                ));
                temp_deltas.push(OrderBookDelta::new(
                    instrument_id,
                    BookAction::Delete,
                    BookOrder::new(
                        OrderSide::Sell,
                        ask_price,
                        Quantity::zero(instrument.size_precision()),
                        0,
                    ),
                    synthetic_flags,
                    0,
                    ts_init,
                    ts_init,
                ));
            }

            let temp_deltas_obj = OrderBookDeltas::new(instrument_id, temp_deltas);
            book.apply_deltas(&temp_deltas_obj)?;
            all_deltas.extend(temp_deltas_obj.deltas);

            is_crossed = if let (Some(bid_price), Some(ask_price)) =
                (book.best_bid_price(), book.best_ask_price())
            {
                bid_price >= ask_price
            } else {
                false
            };
        }

        // Set F_LAST on the final delta, preserving F_SNAPSHOT when the batch is a
        // snapshot so consumers close the replacement image correctly.
        if let Some(last_delta) = all_deltas.last_mut() {
            last_delta.flags = synthetic_flags | RecordFlag::F_LAST as u8;
        }

        Ok(OrderBookDeltas::new(instrument_id, all_deltas))
    }

    fn handle_deltas_message(
        deltas: OrderBookDeltas,
        data_sender: &EventSender<DataEvent>,
        order_books: &Arc<DashMap<InstrumentId, OrderBook>>,
        last_quotes: &Arc<DashMap<InstrumentId, QuoteTick>>,
        instrument_cache: &Arc<InstrumentCache>,
        active_quote_subs: &Arc<AtomicSet<InstrumentId>>,
        active_delta_subs: &Arc<AtomicSet<InstrumentId>>,
    ) {
        let instrument_id = deltas.instrument_id;

        let instrument = match instrument_cache.get(&instrument_id) {
            Some(inst) => inst,
            None => {
                log::error!("Cannot resolve crossed order book: no instrument for {instrument_id}");
                if active_delta_subs.contains(&instrument_id)
                    && let Err(e) = data_sender.send(DataEvent::Data(NautilusData::from(deltas)))
                {
                    log::error!("Failed to emit order book deltas: {e}");
                }
                return;
            }
        };

        // Always maintain local orderbook -- both subscription types need book state
        let mut book = order_books
            .entry(instrument_id)
            .or_insert_with(|| OrderBook::new(instrument_id, BookType::L2_MBP));

        let resolved_deltas = match Self::resolve_crossed_order_book(&mut book, deltas, &instrument)
        {
            Ok(d) => d,
            Err(e) => {
                log::error!("Failed to resolve crossed order book for {instrument_id}: {e}");
                return;
            }
        };

        if active_quote_subs.contains(&instrument_id) {
            // Edge case: If orderbook is empty after deltas, fall back to last quote
            let quote_opt = if let (Some(bid_price), Some(ask_price)) =
                (book.best_bid_price(), book.best_ask_price())
                && let (Some(bid_size), Some(ask_size)) =
                    (book.best_bid_size(), book.best_ask_size())
            {
                Some(QuoteTick::new(
                    instrument_id,
                    bid_price,
                    ask_price,
                    bid_size,
                    ask_size,
                    resolved_deltas.ts_event,
                    resolved_deltas.ts_init,
                ))
            } else if book.best_bid_price().is_none() && book.best_ask_price().is_none() {
                log::debug!(
                    "Empty orderbook for {instrument_id} after applying deltas, using last quote"
                );
                last_quotes.get(&instrument_id).map(|q| *q)
            } else {
                None
            };

            if let Some(quote) = quote_opt {
                let emit_quote = !matches!(
                    last_quotes.get(&instrument_id),
                    Some(existing) if existing.has_same_bid_ask(&quote)
                );

                if emit_quote {
                    last_quotes.insert(instrument_id, quote);
                    if let Err(e) = data_sender.send(DataEvent::Data(NautilusData::Quote(quote))) {
                        log::error!("Failed to emit quote tick: {e}");
                    }
                }
            } else if book.best_bid_price().is_some() || book.best_ask_price().is_some() {
                log::debug!(
                    "Incomplete top-of-book for {instrument_id} (bid={:?}, ask={:?})",
                    book.best_bid_price(),
                    book.best_ask_price()
                );
            }
        }

        if active_delta_subs.contains(&instrument_id) {
            let data: NautilusData = resolved_deltas.into();
            if let Err(e) = data_sender.send(DataEvent::Data(data)) {
                log::error!("Failed to emit order book deltas event: {e}");
            }
        }
    }
}

fn parse_oracle_price(value: &str) -> anyhow::Result<Price> {
    let decimal = parse_decimal(value, "oracle_price")?;

    // Oracle prices can be finer than trading ticks; keep their scale stable for persistence
    Price::from_decimal_dp(decimal, FIXED_PRECISION).map_err(Into::into)
}

struct WsMessageContext {
    clock: &'static AtomicTime,
    data_sender: EventSender<DataEvent>,
    instrument_cache: Arc<InstrumentCache>,
    order_books: Arc<DashMap<InstrumentId, OrderBook>>,
    last_quotes: Arc<DashMap<InstrumentId, QuoteTick>>,
    ws_client: DydxWebSocketClient,
    http_client: DydxHttpClient,
    active_quote_subs: Arc<AtomicSet<InstrumentId>>,
    active_delta_subs: Arc<AtomicSet<InstrumentId>>,
    active_trade_subs: Arc<AtomicSet<InstrumentId>>,
    active_bar_subs: Arc<AtomicMap<(InstrumentId, String), BarType>>,
    incomplete_bars: Arc<DashMap<BarType, Bar>>,
    bar_type_mappings: Arc<AtomicMap<String, BarType>>,
    active_mark_price_subs: Arc<AtomicSet<InstrumentId>>,
    active_index_price_subs: Arc<AtomicSet<InstrumentId>>,
    active_funding_rate_subs: Arc<AtomicSet<InstrumentId>>,
    active_instrument_status_subs: Arc<AtomicSet<InstrumentId>>,
    last_instrument_statuses: Arc<DashMap<InstrumentId, InstrumentStatus>>,
    bars_timestamp_on_close: bool,
    pending_bars: Arc<DashMap<String, Bar>>,
    instrument_refreshes: Arc<DashMap<Ustr, Option<tokio::time::Instant>>>,
    instrument_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    instrument_publish_lock: Arc<parking_lot::Mutex<()>>,
    command_spawner: TaskSpawner,
}

fn begin_instrument_refresh(
    refreshes: &DashMap<Ustr, Option<tokio::time::Instant>>,
    ticker: Ustr,
    now: tokio::time::Instant,
) -> bool {
    match refreshes.entry(ticker) {
        Entry::Occupied(mut entry) => {
            if entry.get().is_some_and(|available_at| now >= available_at) {
                entry.insert(None);
                true
            } else {
                false
            }
        }
        Entry::Vacant(entry) => {
            entry.insert(None);
            true
        }
    }
}

fn market_definition_changed(
    ctx: &WsMessageContext,
    id: InstrumentId,
    update: &crate::websocket::messages::DydxMarketTradingUpdate,
) -> bool {
    let Some(previous) = ctx.instrument_cache.get_market_params(&id) else {
        return true;
    };

    update
        .clob_pair_id
        .as_ref()
        .and_then(|value| value.parse::<u32>().ok())
        .is_some_and(|id| id != previous.clob_pair_id)
        || update
            .atomic_resolution
            .is_some_and(|value| value != previous.atomic_resolution)
        || update
            .quantum_conversion_exponent
            .is_some_and(|value| value != previous.quantum_conversion_exponent)
        || update
            .step_base_quantums
            .and_then(|value| u64::try_from(value).ok())
            .is_some_and(|value| value != previous.step_base_quantums)
        || update
            .subticks_per_tick
            .and_then(|value| u32::try_from(value).ok())
            .is_some_and(|value| value != previous.subticks_per_tick)
        || update
            .initial_margin_fraction
            .as_ref()
            .and_then(|value| value.parse::<Decimal>().ok())
            .is_some_and(|value| value != previous.initial_margin_fraction)
        || update
            .maintenance_margin_fraction
            .as_ref()
            .and_then(|value| value.parse::<Decimal>().ok())
            .is_some_and(|value| value != previous.maintenance_margin_fraction)
}

fn publish_changed_definitions(
    cache: &InstrumentCache,
    ws_client: &DydxWebSocketClient,
    sender: &EventSender<DataEvent>,
    instruments: &[InstrumentAny],
) {
    for instrument in instruments {
        if cache.update_definition(instrument.clone()) {
            publish_instrument_definition(ws_client, sender, instrument.clone());
        }
    }
}

fn publish_instrument_definition(
    ws_client: &DydxWebSocketClient,
    sender: &EventSender<DataEvent>,
    instrument: InstrumentAny,
) {
    ws_client.cache_instrument(instrument.clone());
    if let Err(e) = sender.send(DataEvent::Data(instrument.into())) {
        log::error!("Failed to send dYdX instrument definition: {e}");
    }
}

#[cfg(test)]
#[path = "../benches"]
pub(crate) mod tests {
    // These routines are exercised by Criterion, not the unit-test harness
    #[allow(dead_code)]
    #[path = "quotes/mod.rs"]
    pub(crate) mod benchmarks;

    use nautilus_common::live::runner::set_data_event_sender;
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        data::{BookOrder, OrderBookDelta, OrderBookDeltas},
        enums::{BookAction, BookType, OrderSide, RecordFlag},
        identifiers::{InstrumentId, Symbol},
        instruments::{CryptoPerpetual, InstrumentAny},
        orderbook::OrderBook,
        types::{Currency, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        common::{consts::DYDX_VENUE, enums::DydxNetwork, testing::load_json_fixture},
        websocket::messages::DydxMarketsContents,
    };

    fn test_instrument() -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new("BTC-USD-PERP"), *DYDX_VENUE);
        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(instrument_id.symbol)
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USD())
                .settlement_currency(Currency::USD())
                .is_inverse(false)
                .price_precision(2)
                .size_precision(8)
                .price_increment(Price::new(0.01, 2))
                .size_increment(Quantity::new(0.00000001, 8))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn seed_book_with_levels(
        instrument_id: InstrumentId,
        bids: &[(f64, f64)],
        asks: &[(f64, f64)],
    ) -> OrderBook {
        let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
        let ts = UnixNanos::default();

        let mut deltas: Vec<OrderBookDelta> = Vec::new();
        deltas.push(OrderBookDelta::clear(instrument_id, 0, ts, ts));
        for (price, size) in bids {
            deltas.push(OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Buy,
                    Price::new(*price, 2),
                    Quantity::new(*size, 8),
                    0,
                ),
                0,
                0,
                ts,
                ts,
            ));
        }

        for (price, size) in asks {
            deltas.push(OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::new(*price, 2),
                    Quantity::new(*size, 8),
                    0,
                ),
                0,
                0,
                ts,
                ts,
            ));
        }

        if let Some(last) = deltas.last_mut() {
            last.flags = RecordFlag::F_LAST as u8;
        }

        book.apply_deltas(&OrderBookDeltas::new(instrument_id, deltas))
            .expect("failed to apply seed deltas");
        book
    }

    fn crossing_bid_deltas(
        instrument_id: InstrumentId,
        bid_price: f64,
        bid_size: f64,
    ) -> OrderBookDeltas {
        let ts = UnixNanos::default();
        let delta = OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Buy,
                Price::new(bid_price, 2),
                Quantity::new(bid_size, 8),
                0,
            ),
            RecordFlag::F_LAST as u8,
            0,
            ts,
            ts,
        );
        OrderBookDeltas::new(instrument_id, vec![delta])
    }

    #[rstest]
    fn test_resolve_crossed_order_book_preserves_decimal_precision() {
        // Book seeded uncrossed: bid at 99.00 / ask at 100.05 size=0.50000000.
        // Venue delta adds a crossing bid at 100.10 size=1.00000001.
        // The reducing side (Buy) must end up at size = 0.50000001 exactly --
        // f64 subtraction of 1.00000001 - 0.5 would round this to 0.50000000 at 8 dp.
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let mut book = seed_book_with_levels(
            instrument_id,
            &[(99.00, 1.00000000)],
            &[(100.05, 0.50000000)],
        );

        let venue_deltas = crossing_bid_deltas(instrument_id, 100.10, 1.00000001);

        let resolved =
            DydxDataClient::resolve_crossed_order_book(&mut book, venue_deltas, &instrument)
                .expect("resolution should succeed");

        // An Update on the Buy side at the crossing price must carry the exact
        // Decimal-subtracted remainder (0.50000001), not the f64-rounded 0.50000000.
        let update = resolved
            .deltas
            .iter()
            .find(|d| {
                d.action == BookAction::Update
                    && d.order.side == Some(OrderSide::Buy)
                    && d.order.price.as_decimal() == dec!(100.10)
            })
            .expect("expected a Buy Update delta from crossed-book resolution");
        assert_eq!(update.order.size.as_decimal(), dec!(0.50000001));

        assert_eq!(
            resolved.deltas.last().unwrap().flags,
            RecordFlag::F_LAST as u8,
        );

        if let (Some(bid), Some(ask)) = (book.best_bid_price(), book.best_ask_price()) {
            assert!(bid < ask, "book still crossed: bid={bid:?} ask={ask:?}");
        }
    }

    fn crossing_snapshot_batch(
        instrument_id: InstrumentId,
        bid_price: f64,
        bid_size: f64,
    ) -> OrderBookDeltas {
        let ts = UnixNanos::default();
        let snapshot = RecordFlag::F_SNAPSHOT as u8;
        let last = RecordFlag::F_LAST as u8;
        let deltas = vec![OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Buy,
                Price::new(bid_price, 2),
                Quantity::new(bid_size, 8),
                0,
            ),
            snapshot | last,
            0,
            ts,
            ts,
        )];
        OrderBookDeltas::new(instrument_id, deltas)
    }

    #[rstest]
    fn test_resolve_crossed_order_book_preserves_snapshot_flags() {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let mut book = seed_book_with_levels(
            instrument_id,
            &[(99.00, 1.00000000)],
            &[(100.05, 0.50000000)],
        );

        let venue_deltas = crossing_snapshot_batch(instrument_id, 100.10, 1.00000001);

        let resolved =
            DydxDataClient::resolve_crossed_order_book(&mut book, venue_deltas, &instrument)
                .expect("resolution should succeed");

        let snapshot = RecordFlag::F_SNAPSHOT as u8;
        let last = RecordFlag::F_LAST as u8;

        for (idx, delta) in resolved.deltas.iter().enumerate() {
            assert!(
                delta.flags & snapshot != 0,
                "delta at index {idx} lost F_SNAPSHOT: flags={:#010b}",
                delta.flags,
            );
        }
        assert_eq!(
            resolved.deltas.last().unwrap().flags,
            snapshot | last,
            "snapshot terminator must be F_SNAPSHOT | F_LAST",
        );
    }

    #[rstest]
    fn test_resolve_crossed_order_book_equal_sizes_removes_both_levels() {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let mut book = seed_book_with_levels(
            instrument_id,
            &[(99.00, 1.00000000)],
            &[(100.05, 1.00000000)],
        );

        let venue_deltas = crossing_bid_deltas(instrument_id, 100.10, 1.00000000);

        let resolved =
            DydxDataClient::resolve_crossed_order_book(&mut book, venue_deltas, &instrument)
                .expect("resolution should succeed");

        let deletes_count = resolved
            .deltas
            .iter()
            .filter(|d| {
                d.action == BookAction::Delete
                    && (d.order.price.as_decimal() == dec!(100.10)
                        || d.order.price.as_decimal() == dec!(100.05))
            })
            .count();
        assert_eq!(deletes_count, 2);
    }

    #[rstest]
    #[case::bid_price(dec!(99.25), dec!(100.05), dec!(1.25), dec!(0.50))]
    #[case::ask_price(dec!(99.00), dec!(99.75), dec!(1.25), dec!(0.50))]
    #[case::bid_size(dec!(99.00), dec!(100.05), dec!(1.75), dec!(0.50))]
    #[case::ask_size(dec!(99.00), dec!(100.05), dec!(1.25), dec!(0.75))]
    fn test_handle_deltas_message_emits_quote_only_on_top_of_book_change(
        #[case] bid_price: Decimal,
        #[case] ask_price: Decimal,
        #[case] bid_size: Decimal,
        #[case] ask_size: Decimal,
    ) {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let instrument_cache = Arc::new(InstrumentCache::new());
        instrument_cache.insert_instrument_only(instrument);
        let order_books = Arc::new(DashMap::new());
        let last_quotes = Arc::new(DashMap::new());
        let active_quote_subs = Arc::new(AtomicSet::new());
        active_quote_subs.insert(instrument_id);
        let active_delta_subs = Arc::new(AtomicSet::new());
        active_delta_subs.insert(instrument_id);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let data_sender: EventSender<DataEvent> = tx.into();
        let ts1 = UnixNanos::new(1_700_000_000_000_000_000);
        let ts2 = UnixNanos::new(1_700_000_000_100_000_000);
        let ts3 = UnixNanos::new(1_700_000_000_200_000_000);
        let ts4 = UnixNanos::new(1_700_000_000_300_000_000);

        // The second message changes depth only; the third changes one top-of-book field
        let messages = [
            book_update_deltas(
                instrument_id,
                &[(dec!(99.00), dec!(1.25)), (dec!(98.50), dec!(2.00))],
                &[(dec!(100.05), dec!(0.50)), (dec!(100.50), dec!(3.00))],
                ts1,
            ),
            book_update_deltas(instrument_id, &[(dec!(98.50), dec!(2.75))], &[], ts2),
            book_update_deltas(
                instrument_id,
                &[(bid_price, bid_size)],
                &[(ask_price, ask_size)],
                ts3,
            ),
            book_update_deltas(
                instrument_id,
                &[(bid_price, bid_size)],
                &[(ask_price, ask_size)],
                ts4,
            ),
        ];
        let expected_deltas = messages.to_vec();

        for deltas in messages {
            DydxDataClient::handle_deltas_message(
                deltas,
                &data_sender,
                &order_books,
                &last_quotes,
                &instrument_cache,
                &active_quote_subs,
                &active_delta_subs,
            );
        }

        let mut quotes = Vec::new();
        let mut book_deltas = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                DataEvent::Data(NautilusData::Quote(quote)) => quotes.push(quote),
                DataEvent::Data(NautilusData::BookDeltas(deltas)) => book_deltas.push(*deltas),
                other => panic!("Unexpected event: {other:?}"),
            }
        }

        let initial = QuoteTick::new(
            instrument_id,
            Price::from_decimal_dp(dec!(99.00), 2).unwrap(),
            Price::from_decimal_dp(dec!(100.05), 2).unwrap(),
            Quantity::from_decimal_dp(dec!(1.25), 8).unwrap(),
            Quantity::from_decimal_dp(dec!(0.50), 8).unwrap(),
            ts1,
            ts1,
        );

        let changed = QuoteTick::new(
            instrument_id,
            Price::from_decimal_dp(bid_price, 2).unwrap(),
            Price::from_decimal_dp(ask_price, 2).unwrap(),
            Quantity::from_decimal_dp(bid_size, 8).unwrap(),
            Quantity::from_decimal_dp(ask_size, 8).unwrap(),
            ts3,
            ts3,
        );

        assert_eq!(quotes, vec![initial, changed]);

        // PartialEq omits batch content and nested order values
        assert_eq!(
            serde_json::to_value(&book_deltas).unwrap(),
            serde_json::to_value(&expected_deltas).unwrap(),
        );
    }

    #[rstest]
    #[case("MARK")]
    #[case("INDEX")]
    #[tokio::test]
    async fn test_request_bars_rejects_reference_candles_before_dispatch(#[case] price_type: &str) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let http = DydxHttpClient::new(None, 10, None, DydxNetwork::Testnet, None).unwrap();
        let ws = DydxWebSocketClient::new_public("ws://127.0.0.1:1".to_string(), None, None);
        let client_id = ClientId::from("DYDX");
        let client =
            DydxDataClient::new(client_id, DydxDataClientConfig::default(), http, ws).unwrap();
        let bar_type =
            BarType::from(format!("BTC-USD-PERP.DYDX-1-MINUTE-{price_type}-EXTERNAL").as_str());

        let request = RequestBars::new(
            bar_type,
            None,
            None,
            None,
            Some(client_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        let error = client.request_bars(request).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "dYdX only supports LAST price type, was {:?}",
                bar_type.spec().price_type
            )
        );
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    #[case::resubscribe(false, false)]
    #[case::resubscribe_after_late_quote(false, true)]
    #[case::reconnect(true, false)]
    #[tokio::test]
    async fn test_quote_subscription_emits_unchanged_initial_quote(
        #[case] reconnect: bool,
        #[case] late_quote: bool,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let http = DydxHttpClient::new(None, 10, None, DydxNetwork::Testnet, None).unwrap();
        let ws = DydxWebSocketClient::new_public("ws://127.0.0.1:1".to_string(), None, None);

        ws.begin_shutdown();

        let client_id = ClientId::from("DYDX");
        let mut client =
            DydxDataClient::new(client_id, DydxDataClientConfig::default(), http, ws).unwrap();
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        client.instrument_cache.insert_instrument_only(instrument);
        let ts1 = UnixNanos::new(1_700_000_000_000_000_000);
        let ts2 = UnixNanos::new(1_700_000_000_100_000_000);
        let ts3 = UnixNanos::new(1_700_000_000_200_000_000);

        let initial = QuoteTick::new(
            instrument_id,
            Price::from("99.00"),
            Price::from("100.05"),
            Quantity::from("1.25000000"),
            Quantity::from("0.50000000"),
            ts1,
            ts1,
        );

        let subscribe = |instrument_id| {
            SubscribeQuotes::new(
                instrument_id,
                Some(client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            )
        };

        let handle = |client: &DydxDataClient, instrument_id, ts| {
            let deltas = book_update_deltas(
                instrument_id,
                &[(dec!(99.00), dec!(1.25))],
                &[(dec!(100.05), dec!(0.50))],
                ts,
            );

            DydxDataClient::handle_deltas_message(
                deltas,
                &client.data_sender,
                &client.order_books,
                &client.last_quotes,
                &client.instrument_cache,
                &client.active_quote_subs,
                &client.active_delta_subs,
            );
        };

        client.subscribe_quotes(subscribe(instrument_id)).unwrap();
        handle(&client, instrument_id, ts1);
        let healthy_id = InstrumentId::from("ETH-USD-PERP.DYDX");

        if reconnect {
            let InstrumentAny::CryptoPerpetual(mut healthy) = test_instrument() else {
                panic!("Expected perpetual instrument");
            };

            healthy.id = healthy_id;
            healthy.raw_symbol = healthy_id.symbol;
            client
                .instrument_cache
                .insert_instrument_only(InstrumentAny::CryptoPerpetual(healthy));
            client.subscribe_quotes(subscribe(healthy_id)).unwrap();
            handle(&client, healthy_id, ts1);

            let ctx = WsMessageContext {
                clock: client.clock,
                data_sender: client.data_sender.clone(),
                instrument_cache: client.instrument_cache.clone(),
                order_books: client.order_books.clone(),
                last_quotes: client.last_quotes.clone(),
                ws_client: client.ws_client.clone(),
                http_client: client.http_client.clone(),
                active_quote_subs: client.active_quote_subs.clone(),
                active_delta_subs: client.active_delta_subs.clone(),
                active_trade_subs: client.active_trade_subs.clone(),
                active_bar_subs: client.active_bar_subs.clone(),
                incomplete_bars: client.incomplete_bars.clone(),
                bar_type_mappings: client.bar_type_mappings.clone(),
                active_mark_price_subs: client.active_mark_price_subs.clone(),
                active_index_price_subs: client.active_index_price_subs.clone(),
                active_funding_rate_subs: client.active_funding_rate_subs.clone(),
                active_instrument_status_subs: client.active_instrument_status_subs.clone(),
                last_instrument_statuses: client.last_instrument_statuses.clone(),
                bars_timestamp_on_close: client.ws_client.bars_timestamp_on_close(),
                pending_bars: Arc::new(DashMap::new()),
                instrument_refreshes: Arc::new(DashMap::new()),
                instrument_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
                instrument_publish_lock: Arc::new(parking_lot::Mutex::new(())),
                command_spawner: client.command_tasks.spawner().unwrap(),
            };

            DydxDataClient::handle_ws_message(
                DydxWsOutputMessage::Reconnected {
                    topics: vec![
                        "v4_orderbook:BTC-USD".to_string(),
                        "v4_trades:ETH-USD".to_string(),
                        "v4_candles:ETH-USD/1MIN".to_string(),
                    ],
                },
                &ctx,
            );

            handle(&client, healthy_id, ts3);
        } else {
            client
                .unsubscribe_quotes(&UnsubscribeQuotes::new(
                    instrument_id,
                    Some(client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap();
            handle(&client, instrument_id, ts2);
            if late_quote {
                client.last_quotes.insert(instrument_id, initial);
            }

            client.subscribe_quotes(subscribe(instrument_id)).unwrap();
        }

        handle(&client, instrument_id, ts3);
        let mut quotes = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                DataEvent::Data(NautilusData::Quote(quote)) => quotes.push(quote),
                other => panic!("Unexpected event: {other:?}"),
            }
        }

        let mut expected = vec![initial];
        if reconnect {
            expected.push(QuoteTick {
                instrument_id: healthy_id,
                ..initial
            });
        }

        expected.push(QuoteTick {
            ts_event: ts3,
            ts_init: ts3,
            ..initial
        });

        let subscription_error = client
            .ws_client
            .subscribe_orderbook(instrument_id)
            .await
            .unwrap_err();

        assert_eq!(quotes, expected);
        assert_eq!(
            subscription_error.to_string(),
            "WebSocket transport error: WebSocket connection pool is closed"
        );
    }

    #[rstest]
    fn test_periodic_refresh_publishes_changed_market_definition_once() {
        use crate::http::{models::PerpetualMarket, parse::parse_instrument_any};

        let markets = load_json_fixture("http_get_perpetual_markets.json");
        let mut market: PerpetualMarket =
            serde_json::from_value(markets["result"]["markets"]["BTC-USD"].clone()).unwrap();
        let original = parse_instrument_any(&market, UnixNanos::from(10)).unwrap();
        let id = original.id();
        let cache = InstrumentCache::new();
        assert!(cache.update_definition(original));

        let ws = DydxWebSocketClient::new_public("ws://127.0.0.1:1".to_string(), None, None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender = tx.into();
        market.tick_size = dec!(0.001);
        market.subticks_per_tick = 2_000;
        let revised = parse_instrument_any(&market, UnixNanos::from(20)).unwrap();

        publish_changed_definitions(&cache, &ws, &sender, std::slice::from_ref(&revised));

        let DataEvent::Data(NautilusData::Instrument(published)) = rx.try_recv().unwrap() else {
            panic!("expected an instrument definition");
        };

        publish_changed_definitions(&cache, &ws, &sender, &[revised]);

        assert_eq!(published.id(), id);
        assert_eq!(published.price_increment(), Price::from("0.001"));
        assert_eq!(
            cache.get_market_params(&id).unwrap().subticks_per_tick,
            2_000
        );
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
    }

    #[rstest]
    fn test_instrument_refresh_deduplicates_and_bounds_retries() {
        let refreshes = DashMap::new();
        let ticker = Ustr::from("BTC-USD");
        let now = tokio::time::Instant::now();
        let next_refresh = now + INSTRUMENT_REFRESH_COOLDOWN;

        assert!(begin_instrument_refresh(&refreshes, ticker, now));
        assert!(!begin_instrument_refresh(&refreshes, ticker, next_refresh));
        refreshes.insert(ticker, Some(next_refresh));
        assert!(!begin_instrument_refresh(&refreshes, ticker, now));
        assert!(begin_instrument_refresh(&refreshes, ticker, next_refresh));
        assert_eq!(*refreshes.get(&ticker).unwrap(), None);
    }

    #[rstest]
    #[case::both(true, true)]
    #[case::mark_only(true, false)]
    #[case::index_only(false, true)]
    #[case::unsubscribed(false, false)]
    #[tokio::test]
    async fn test_oracle_prices_keep_fixed_precision(
        #[case] mark_subscribed: bool,
        #[case] index_subscribed: bool,
        #[values(true, false)] snapshot: bool,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let command_tasks = TaskGroup::new();

        let ctx = WsMessageContext {
            clock: get_atomic_clock_realtime(),
            data_sender: tx.into(),
            instrument_cache: Arc::new(InstrumentCache::new()),
            order_books: Arc::new(DashMap::new()),
            last_quotes: Arc::new(DashMap::new()),
            ws_client: DydxWebSocketClient::new_public("ws://127.0.0.1:1".to_string(), None, None),
            http_client: DydxHttpClient::new(None, 10, None, DydxNetwork::Testnet, None).unwrap(),
            active_quote_subs: Arc::new(AtomicSet::new()),
            active_delta_subs: Arc::new(AtomicSet::new()),
            active_trade_subs: Arc::new(AtomicSet::new()),
            active_bar_subs: Arc::new(AtomicMap::new()),
            incomplete_bars: Arc::new(DashMap::new()),
            bar_type_mappings: Arc::new(AtomicMap::new()),
            active_mark_price_subs: Arc::new(AtomicSet::new()),
            active_index_price_subs: Arc::new(AtomicSet::new()),
            active_funding_rate_subs: Arc::new(AtomicSet::new()),
            active_instrument_status_subs: Arc::new(AtomicSet::new()),
            last_instrument_statuses: Arc::new(DashMap::new()),
            bars_timestamp_on_close: true,
            pending_bars: Arc::new(DashMap::new()),
            instrument_refreshes: Arc::new(DashMap::new()),
            instrument_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            instrument_publish_lock: Arc::new(parking_lot::Mutex::new(())),
            command_spawner: command_tasks.spawner().unwrap(),
        };

        let instrument_id = InstrumentId::from("BTC-USD-PERP.DYDX");
        ctx.instrument_refreshes.insert(Ustr::from("BTC-USD"), None);
        if mark_subscribed {
            ctx.active_mark_price_subs.insert(instrument_id);
        }

        if index_subscribed {
            ctx.active_index_price_subs.insert(instrument_id);
        }

        let (fixture, field) = if snapshot {
            ("ws_markets_subscribed.json", "markets")
        } else {
            ("ws_markets_update.json", "oraclePrices")
        };

        let mut fixture = load_json_fixture(fixture);
        fixture["contents"][field]
            .as_object_mut()
            .unwrap()
            .retain(|ticker, _| ticker == "BTC-USD");

        let mut expected = Vec::new();
        let inputs = [
            "81162.6",
            "81468.36718",
            "81470.1",
            "81471.20431",
            "81468",
            "81468.00000",
            "0.000000001",
        ];

        for (i, value) in inputs.iter().enumerate() {
            fixture["contents"][field]["BTC-USD"]["oraclePrice"] =
                serde_json::Value::String((*value).to_string());
            let contents: DydxMarketsContents =
                serde_json::from_value(fixture["contents"].clone()).unwrap();
            let ts = UnixNanos::new(1_700_000_000_000_000_000 + i as u64 * 1_000_000_000);
            DydxDataClient::handle_markets_message(&contents, &ctx, ts);
            let decimal = Decimal::from_str(value).unwrap();
            if mark_subscribed {
                expected.push((instrument_id, true, decimal, ts, ts));
            }

            if index_subscribed {
                expected.push((instrument_id, false, decimal, ts, ts));
            }
        }

        let mut actual = Vec::new();

        while let Ok(event) = rx.try_recv() {
            let (id, mark, price, ts_event, ts_init) = match event {
                DataEvent::Data(NautilusData::MarkPrice(update)) => (
                    update.instrument_id,
                    true,
                    update.value,
                    update.ts_event,
                    update.ts_init,
                ),
                DataEvent::Data(NautilusData::IndexPrice(update)) => (
                    update.instrument_id,
                    false,
                    update.value,
                    update.ts_event,
                    update.ts_init,
                ),
                other => panic!("Unexpected event: {other:?}"),
            };

            assert_eq!(price.precision, FIXED_PRECISION);
            actual.push((id, mark, price.as_decimal(), ts_event, ts_init));
        }

        assert_eq!(actual, expected);
    }

    fn book_update_deltas(
        instrument_id: InstrumentId,
        bids: &[(Decimal, Decimal)],
        asks: &[(Decimal, Decimal)],
        ts: UnixNanos,
    ) -> OrderBookDeltas {
        let bids = bids.iter().map(|level| (OrderSide::Buy, level));
        let asks = asks.iter().map(|level| (OrderSide::Sell, level));

        let mut deltas: Vec<OrderBookDelta> = bids
            .chain(asks)
            .map(|(side, (price, size))| {
                OrderBookDelta::new(
                    instrument_id,
                    BookAction::Update,
                    BookOrder::new(
                        side,
                        Price::from_decimal_dp(*price, 2).unwrap(),
                        Quantity::from_decimal_dp(*size, 8).unwrap(),
                        0,
                    ),
                    0,
                    0,
                    ts,
                    ts,
                )
            })
            .collect();

        if let Some(last) = deltas.last_mut() {
            last.flags = RecordFlag::F_LAST as u8;
        }

        OrderBookDeltas::new(instrument_id, deltas)
    }
}
