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

//! Live market data client implementation for the Derive adapter.

use std::{
    borrow::Cow,
    num::NonZeroUsize,
    str::FromStr,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use dashmap::DashMap;
use nautilus_common::{
    cache::{InstrumentLookupError, fifo::FifoCache, quote::QuoteCache},
    clients::{DataClient, execute_instrument_subscriptions},
    live::{
        dst::time::{self, Instant},
        runner::get_data_event_sender,
        sender::EventSender,
    },
    messages::{
        DataEvent,
        data::{
            BarsResponse, DataRequestFailed, DataResponse, FundingRatesResponse,
            InstrumentResponse, InstrumentsResponse, OptionChainReferencePriceResponse,
            QuotesResponse, RequestBars, RequestFundingRates, RequestInstrument,
            RequestInstruments, RequestOptionChainReferencePrice, RequestQuotes, RequestTrades,
            SubscribeBookDeltas, SubscribeBookDepth, SubscribeFundingRates, SubscribeIndexPrices,
            SubscribeMarkPrices, SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades,
            TradesResponse, UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeFundingRates,
            UnsubscribeIndexPrices, UnsubscribeMarkPrices, UnsubscribeOptionGreeks,
            UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
    providers::InstrumentProvider,
};
use nautilus_core::{
    AtomicMap, AtomicSet, Params, UnixNanos,
    datetime::{NANOSECONDS_IN_SECOND, datetime_to_unix_nanos},
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControl,
    task::{TaskGroup, TaskGroupGuard},
};
use nautilus_model::{
    data::{Bar, BarType, Data, QuoteTick},
    enums::{AggregationSource, BookType, PriceType},
    identifiers::{ClientId, InstrumentId, TradeId, Venue},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny},
    types::Price,
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;

use crate::{
    book::{recovery::spawn_recovery, sync::BookSyncTracker},
    common::{
        consts::{
            DERIVE_CANDLES_DEFAULT_LIMIT, DERIVE_CANDLES_MAX_PAGES, DERIVE_TRADES_PAGE_SIZE,
            DERIVE_VENUE,
        },
        enums::{
            DeriveInstrumentType, DeriveOrderbookDepth, DeriveOrderbookGroup, DeriveTickerInterval,
        },
        parse::{format_instrument_id, format_venue_symbol, parse_derive_instrument_any},
        retry::http_retry_config,
    },
    config::DeriveDataClientConfig,
    http::{DeriveHttpClient, models::DerivePublicCandle, query::PaginationCursor},
    providers::{
        DeriveInstrumentProvider, fetch_instrument_definitions, normalize_currency,
        parse_instrument_definitions,
    },
    websocket::{
        DEFAULT_ORDERBOOK_DEPTH, DEFAULT_ORDERBOOK_GROUP, DEFAULT_TICKER_INTERVAL,
        DeriveOrderbookMsg, DerivePublicWsData, DeriveTickerMsg, DeriveTradesMsg,
        DeriveWebSocketClient, DeriveWebSocketSubscriptionHandle, DeriveWsError, DeriveWsMessage,
        WsMessageContext, bar_spec_to_derive_period, dispatch::TRADE_DEDUP_CAPACITY,
        orderbook_channel, parse_candle_record, parse_funding_rate,
        parse_funding_rate_history_record, parse_index_price, parse_mark_price,
        parse_option_greeks, parse_orderbook_deltas, parse_orderbook_depth, parse_public_ws_data,
        parse_ticker_quote, parse_ticker_quote_from_rest, parse_trade_tick,
        parse_trade_tick_from_rest, ticker_channel, trades_channel,
    },
};

/// Derive live data client.
#[derive(Debug)]
pub struct DeriveDataClient {
    client_id: ClientId,
    config: DeriveDataClientConfig,
    http_client: DeriveHttpClient,
    provider: DeriveInstrumentProvider,
    ws_client: DeriveWebSocketClient,
    session_established: Arc<AtomicBool>,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    data_sender: EventSender<DataEvent>,
    instrument_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    active_book_delta_channels: Arc<AtomicMap<InstrumentId, String>>,
    active_book_depth_channels: Arc<AtomicMap<InstrumentId, String>>,
    active_ticker_channels: Arc<AtomicMap<InstrumentId, String>>,
    active_quote_subs: Arc<AtomicSet<InstrumentId>>,
    active_trade_subs: Arc<AtomicSet<InstrumentId>>,
    active_mark_subs: Arc<AtomicSet<InstrumentId>>,
    active_index_subs: Arc<AtomicSet<InstrumentId>>,
    active_funding_subs: Arc<AtomicSet<InstrumentId>>,
    active_greeks_subs: Arc<AtomicSet<InstrumentId>>,
    channel_subscriptions: Arc<ChannelSubscriptionRegistry>,
    subscription_lock: Arc<Mutex<()>>,
    book_sync: BookSyncTracker,
    quote_cache: Arc<Mutex<QuoteCache>>,
    trades_emitted: Arc<Mutex<FifoCache<TradeId, TRADE_DEDUP_CAPACITY>>>,
    clock: &'static AtomicTime,
}

impl DeriveDataClient {
    /// Creates a new [`DeriveDataClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if currencies repeat or the HTTP client cannot be initialized.
    pub fn new(client_id: ClientId, config: DeriveDataClientConfig) -> anyhow::Result<Self> {
        config.validate()?;

        let clock = get_atomic_clock_realtime();
        let data_sender = get_data_event_sender();
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let retry_config = http_retry_config(
            config.max_retries,
            config.retry_delay_initial_ms,
            config.retry_delay_max_ms,
        );

        let http_client = DeriveHttpClient::new(
            config.rest_url(),
            Some(config.http_timeout_secs),
            proxy_url.clone(),
            Some(retry_config),
        )?;

        let provider = DeriveInstrumentProvider::with_expired(
            http_client.clone(),
            config
                .currencies
                .iter()
                .filter_map(|currency| normalize_currency(currency).map(ToOwned::to_owned))
                .collect(),
            config.include_expired,
        );
        let book_sync = BookSyncTracker::default();
        let mut ws_client = DeriveWebSocketClient::new(
            Some(config.ws_url()),
            config.environment,
            config.transport_backend,
            proxy_url,
        )
        .with_book_sync(
            book_sync.clone(),
            Duration::from_secs(config.book_snapshot_timeout_secs),
        )
        .with_socket_control(SocketControl::new(
            client_id,
            Some(*DERIVE_VENUE),
            "derive-data-streams",
        ));

        if let Some(secs) = config.ws_timeout_secs {
            ws_client.set_request_timeout(Duration::from_secs(secs));
        }

        ws_client.set_connect_timeout(Duration::from_secs(config.ws_connect_timeout_secs));

        let session_tasks = TaskGroup::new();
        let pending_tasks = TaskGroup::new();

        Ok(Self {
            client_id,
            config,
            http_client,
            provider,
            ws_client,
            session_established: Arc::new(AtomicBool::new(false)),
            cancellation_token: CancellationToken::new(),
            session_tasks,
            pending_tasks,
            shutdown_errors: Vec::new(),
            data_sender,
            instrument_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            instruments: Arc::new(AtomicMap::new()),
            active_book_delta_channels: Arc::new(AtomicMap::new()),
            active_book_depth_channels: Arc::new(AtomicMap::new()),
            active_ticker_channels: Arc::new(AtomicMap::new()),
            active_quote_subs: Arc::new(AtomicSet::new()),
            active_trade_subs: Arc::new(AtomicSet::new()),
            active_mark_subs: Arc::new(AtomicSet::new()),
            active_index_subs: Arc::new(AtomicSet::new()),
            active_funding_subs: Arc::new(AtomicSet::new()),
            active_greeks_subs: Arc::new(AtomicSet::new()),
            channel_subscriptions: Arc::new(ChannelSubscriptionRegistry::default()),
            subscription_lock: Arc::new(Mutex::new(())),
            book_sync,
            quote_cache: Arc::new(Mutex::new(QuoteCache::new())),
            trades_emitted: Arc::new(Mutex::new(FifoCache::new())),
            clock,
        })
    }

    fn spawn_task<F>(&self, description: impl Into<Cow<'static, str>>, fut: F)
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let description = description.into();
        let task_description = description.clone();

        let future = async move {
            if fut.await.is_err() {
                log::warn!("{task_description} failed");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            log::warn!("Skipping Derive {description} after shutdown began: {e}");
        }
    }

    fn abort_pending_tasks(&self) {
        self.pending_tasks.begin_shutdown();
    }

    fn abort_session_tasks(&self) {
        self.session_tasks.begin_shutdown();
        self.ws_client.begin_shutdown();
    }

    async fn join_session_tasks(&self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.session_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Derive data session tasks: {e}"))?;
        Ok(())
    }

    async fn join_pending_tasks(&self) -> anyhow::Result<()> {
        self.pending_tasks.begin_shutdown();
        self.pending_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Derive data tasks: {e}"))?;
        Ok(())
    }

    // The venue drops subscriptions on socket close, and aborted tasks can leave
    // staged entries whose rollback never runs.
    fn clear_subscription_state(&self) {
        let _guard = self.subscription_lock.lock();
        self.channel_subscriptions.clear();
        self.book_sync.clear();
        self.active_book_delta_channels.store(AHashMap::new());
        self.active_book_depth_channels.store(AHashMap::new());
        self.active_ticker_channels.store(AHashMap::new());
        self.active_quote_subs.store(AHashSet::new());
        self.active_trade_subs.store(AHashSet::new());
        self.active_mark_subs.store(AHashSet::new());
        self.active_index_subs.store(AHashSet::new());
        self.active_funding_subs.store(AHashSet::new());
        self.active_greeks_subs.store(AHashSet::new());
        self.quote_cache.lock().clear();
        self.trades_emitted.lock().clear();
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.cancellation_token.cancel();
        self.abort_session_tasks();
        self.abort_pending_tasks();

        if let Err(e) = self.ws_client.disconnect().await {
            self.shutdown_errors
                .push(format!("Derive WebSocket shutdown failed: {e}"));
        }

        let (session_result, pending_result) =
            tokio::join!(self.join_session_tasks(), self.join_pending_tasks());
        self.clear_subscription_state();
        self.channel_subscriptions.clear_transitions();
        self.session_established.store(false, Ordering::Release);

        if let Err(e) = session_result {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = pending_result {
            self.shutdown_errors.push(e.to_string());
        }

        if !self.shutdown_errors.is_empty() {
            anyhow::bail!(std::mem::take(&mut self.shutdown_errors).join("; "));
        }

        Ok(())
    }

    fn spawn_stream_task(
        &self,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<DeriveWsMessage>,
    ) -> anyhow::Result<()> {
        let ctx = WsMessageContext {
            clock: self.clock,
            data_sender: self.data_sender.clone(),
            instruments: Arc::clone(&self.instruments),
            active_book_delta_channels: Arc::clone(&self.active_book_delta_channels),
            active_book_depth_channels: Arc::clone(&self.active_book_depth_channels),
            active_ticker_channels: Arc::clone(&self.active_ticker_channels),
            active_quote_subs: Arc::clone(&self.active_quote_subs),
            active_trade_subs: Arc::clone(&self.active_trade_subs),
            active_mark_subs: Arc::clone(&self.active_mark_subs),
            active_index_subs: Arc::clone(&self.active_index_subs),
            active_funding_subs: Arc::clone(&self.active_funding_subs),
            active_greeks_subs: Arc::clone(&self.active_greeks_subs),
            subscription_lock: Arc::clone(&self.subscription_lock),
            book_sync: self.book_sync.clone(),
            quote_cache: Arc::clone(&self.quote_cache),
            trades_emitted: Arc::clone(&self.trades_emitted),
        };

        let cancellation = self.cancellation_token.clone();
        let session_established = Arc::clone(&self.session_established);

        self.session_tasks.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => {
                        log::debug!("Derive WebSocket data stream task cancelled");
                        break;
                    }
                    maybe_msg = rx.recv() => {
                        match maybe_msg {
                            Some(msg) => {
                                if matches!(&msg, DeriveWsMessage::SessionRecoveryFailed(_)) {
                                    session_established.store(false, Ordering::Release);
                                }
                                Self::handle_ws_message(msg, &ctx);
                            }
                            None => {
                                log::debug!("Derive WebSocket data stream ended");
                                break;
                            }
                        }
                    }
                }
            }

            session_established.store(false, Ordering::Release);

            if !cancellation.is_cancelled() {
                log::warn!("Derive data WebSocket stream ended unexpectedly");
            }
        })?;

        Ok(())
    }

    fn spawn_book_monitor(&self) -> anyhow::Result<()> {
        let tracker = self.book_sync.clone();
        let ws = self.ws_handle();
        let registry = Arc::clone(&self.channel_subscriptions);
        let stale_timeout = Duration::from_secs(self.config.book_stale_threshold_secs);
        let snapshot_timeout = Duration::from_secs(self.config.book_snapshot_timeout_secs);
        let tasks = self.pending_tasks.spawner()?;
        let cancellation = self.cancellation_token.clone();

        self.session_tasks.spawn(async move {
            let mut interval = time::interval(Duration::from_secs(1));

            loop {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => break,
                    _ = interval.tick() => {
                        for (channel, signal, recovery) in tracker.recoveries(stale_timeout, Instant::now()) {
                            signal.log();
                            let transition = registry.transition(&channel);
                            spawn_recovery(
                                channel,
                                signal.instrument_id,
                                recovery,
                                ws.clone(),
                                transition,
                                snapshot_timeout,
                                &tasks,
                            );
                        }
                    }
                }
            }
        })?;

        Ok(())
    }

    fn spawn_instrument_refresh(&self) -> anyhow::Result<()> {
        if let Some(future) = self.instrument_refresh() {
            self.session_tasks.spawn(future)?;
        }

        Ok(())
    }

    fn instrument_refresh(&self) -> Option<impl Future<Output = ()> + Send + 'static> {
        let minutes = self.config.update_instruments_interval_mins;
        let currencies = self.provider.currencies();
        if minutes == 0 || currencies.is_empty() {
            return None;
        }

        let currencies = currencies.to_vec();
        let interval = Duration::from_secs(minutes.saturating_mul(60));
        let cancellation = self.cancellation_token.clone();
        let http_client = self.http_client.clone();
        let include_expired = self.config.include_expired;
        let instrument_refresh_lock = Arc::clone(&self.instrument_refresh_lock);
        let instruments = Arc::clone(&self.instruments);
        let sender = self.data_sender.clone();
        let subscription_lock = Arc::clone(&self.subscription_lock);

        Some(async move {
            loop {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => break,
                    () = time::sleep(interval) => {}
                }

                let _refresh_guard = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return,
                    guard = instrument_refresh_lock.lock() => guard,
                };

                for currency in &currencies {
                    let result = tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return,
                        result = fetch_instrument_definitions(&http_client, Some(currency), include_expired) => result,
                    };

                    match result {
                        Ok(definitions) => {
                            let loaded = parse_instrument_definitions(definitions);
                            cache_instruments(
                                loaded,
                                &instruments,
                                &sender,
                                &cancellation,
                                &subscription_lock,
                                false,
                            );
                        }
                        Err(e) => {
                            log::warn!("Failed to refresh Derive instruments for {currency}: {e}");
                        }
                    }
                }
            }
        })
    }

    fn handle_ws_message(message: DeriveWsMessage, ctx: &WsMessageContext) {
        match message {
            DeriveWsMessage::Subscription(payload) => match parse_public_ws_data(&payload) {
                Ok(data) => Self::handle_public_ws_data(data, ctx),
                Err(e) => {
                    // Include channel and a truncated payload snippet so the
                    // wire shape that broke the parser is actionable from the
                    // log alone.
                    let snippet = truncated_payload_snippet(payload.data.get());
                    log::warn!(
                        "Failed to parse Derive public WS data on channel `{}`: {e}; payload: {snippet}",
                        payload.channel,
                    );
                }
            },
            DeriveWsMessage::BookSubscription {
                payload,
                generation,
            } => {
                let _guard = ctx.subscription_lock.lock();

                if generation.is_cancelled() {
                    return;
                }

                match parse_public_ws_data(&payload) {
                    Ok(DerivePublicWsData::Orderbook(msg)) => {
                        Self::handle_public_book(&msg, ctx, Some(&generation));
                    }
                    Err(e) => {
                        ctx.book_sync.reject_snapshot(
                            payload.channel.as_str(),
                            Arc::new(DeriveWsError::Transport(e.to_string())),
                            Some(&generation),
                        );
                        log::warn!("Failed to parse Derive book snapshot: {e}");
                    }
                    Ok(_) => {}
                }
            }
            DeriveWsMessage::Reconnected => {
                let _guard = ctx.subscription_lock.lock();
                ctx.quote_cache.lock().clear();
                log::info!("Derive WebSocket reconnected");
            }
            DeriveWsMessage::SessionRecoveryFailed(_) => {
                log::error!("Derive WebSocket session recovery failed");
            }
            DeriveWsMessage::Authenticated => log::debug!("Derive WebSocket authenticated"),
        }
    }

    fn handle_public_ws_data(data: DerivePublicWsData, ctx: &WsMessageContext) {
        // Lifecycle mutation takes this lock before QuoteCache, so a feed
        // generation cannot change during cache mutation.
        let _guard = ctx.subscription_lock.lock();
        match data {
            DerivePublicWsData::Orderbook(msg) => Self::handle_public_book(&msg, ctx, None),
            DerivePublicWsData::Trades(msg) => Self::handle_public_trades(&msg, ctx),
            DerivePublicWsData::Ticker(msg) => Self::handle_public_ticker(&msg, ctx),
        }
    }

    fn handle_public_book(
        msg: &DeriveOrderbookMsg,
        ctx: &WsMessageContext,
        generation: Option<&CancellationToken>,
    ) {
        let instrument_id = match msg.data.instrument_id() {
            Ok(instrument_id) => instrument_id,
            Err(e) => {
                log::warn!("Invalid Derive feed instrument: {e:#}");
                return;
            }
        };

        let channel = msg.channel.as_str();
        let deltas_active =
            channel_is_active(&ctx.active_book_delta_channels, instrument_id, channel);
        let depth_active =
            channel_is_active(&ctx.active_book_depth_channels, instrument_id, channel);

        if !deltas_active && !depth_active {
            return;
        }

        let Some(instrument) = ctx.instruments.get_cloned(&instrument_id) else {
            log::warn!("Orderbook message received for unknown instrument {instrument_id}");
            return;
        };

        let ts_init = ctx.clock.get_time_ns();

        let deltas = if deltas_active {
            match parse_orderbook_deltas(
                msg,
                instrument.price_precision(),
                instrument.size_precision(),
                ts_init,
            ) {
                Ok(deltas) => Some(deltas),
                Err(e) => {
                    ctx.book_sync.reject_snapshot(
                        channel,
                        Arc::new(DeriveWsError::Transport(e.to_string())),
                        generation,
                    );

                    log::warn!("Failed to parse Derive book deltas: {e}");
                    return;
                }
            }
        } else {
            None
        };

        let depth = if depth_active {
            match parse_orderbook_depth(
                msg,
                instrument.price_precision(),
                instrument.size_precision(),
                ts_init,
            ) {
                Ok(depth) => Some(depth),
                Err(e) => {
                    ctx.book_sync.reject_snapshot(
                        channel,
                        Arc::new(DeriveWsError::Transport(e.to_string())),
                        generation,
                    );

                    log::warn!("Failed to parse Derive book depth: {e}");
                    return;
                }
            }
        } else {
            None
        };

        if !ctx
            .book_sync
            .record_snapshot(channel, msg.data.timestamp, generation, Instant::now())
        {
            return;
        }

        if let Some(deltas) = deltas {
            Self::send_data(ctx, Data::BookDeltas(Box::new(deltas)));
        }

        if let Some(depth) = depth {
            Self::send_data(ctx, Data::BookDepth(Box::new(depth)));
        }
    }

    fn handle_public_ticker(msg: &DeriveTickerMsg, ctx: &WsMessageContext) {
        let instrument_id = match msg.data.instrument_id() {
            Ok(instrument_id) => instrument_id,
            Err(e) => {
                log::warn!("Invalid Derive feed instrument: {e:#}");
                return;
            }
        };

        if !channel_is_active(
            &ctx.active_ticker_channels,
            instrument_id,
            msg.channel.as_str(),
        ) {
            return;
        }

        let Some(instrument) = ctx.instruments.get_cloned(&instrument_id) else {
            log::warn!("Ticker message received for unknown instrument {instrument_id}");
            return;
        };

        let ts_init = ctx.clock.get_time_ns();
        let price_precision = instrument.price_precision();

        if ctx.active_quote_subs.contains(&instrument_id) {
            let mut quote_cache = ctx.quote_cache.lock();

            match process_ticker_quote(
                msg,
                price_precision,
                instrument.size_precision(),
                ts_init,
                &mut quote_cache,
            ) {
                Ok(Some(quote)) => {
                    Self::send_data(ctx, Data::Quote(quote));
                }
                Ok(None) => {}
                Err(e) => log::warn!("Failed to parse Derive ticker quote: {e}"),
            }
        }

        Self::handle_ticker_prices(msg, ctx, instrument_id, price_precision, ts_init);
        Self::handle_ticker_derivatives(msg, ctx, instrument_id, ts_init);
    }

    fn handle_ticker_prices(
        msg: &DeriveTickerMsg,
        ctx: &WsMessageContext,
        instrument_id: InstrumentId,
        price_precision: u8,
        ts_init: UnixNanos,
    ) {
        if ctx.active_mark_subs.contains(&instrument_id) {
            match parse_mark_price(msg, price_precision, ts_init) {
                Ok(Some(update)) => {
                    Self::send_data(ctx, Data::MarkPrice(update));
                }
                Ok(None) => {}
                Err(e) => log::warn!("Failed to parse Derive mark price: {e}"),
            }
        }

        if ctx.active_index_subs.contains(&instrument_id) {
            match parse_index_price(msg, price_precision, ts_init) {
                Ok(Some(update)) => {
                    Self::send_data(ctx, Data::IndexPrice(update));
                }
                Ok(None) => {}
                Err(e) => log::warn!("Failed to parse Derive index price: {e}"),
            }
        }
    }

    fn handle_ticker_derivatives(
        msg: &DeriveTickerMsg,
        ctx: &WsMessageContext,
        instrument_id: InstrumentId,
        ts_init: UnixNanos,
    ) {
        if ctx.active_funding_subs.contains(&instrument_id) {
            match parse_funding_rate(msg, ts_init) {
                Ok(Some(update)) => {
                    if let Err(e) = ctx
                        .data_sender
                        .send(DataEvent::Data(Data::FundingRate(update)))
                    {
                        log::error!("Failed to send Derive funding rate: {e}");
                    }
                }
                Ok(None) => {}
                Err(e) => log::warn!("Failed to parse Derive funding rate: {e}"),
            }
        }

        if ctx.active_greeks_subs.contains(&instrument_id) {
            match parse_option_greeks(msg, ts_init) {
                Ok(Some(greeks)) => {
                    if let Err(e) = ctx
                        .data_sender
                        .send(DataEvent::Data(Data::OptionGreeks(greeks)))
                    {
                        log::error!("Failed to send Derive option greeks: {e}");
                    }
                }
                Ok(None) => {}
                Err(e) => log::warn!("Failed to parse Derive option greeks: {e}"),
            }
        }
    }

    fn handle_public_trades(msg: &DeriveTradesMsg, ctx: &WsMessageContext) {
        let ts_init = ctx.clock.get_time_ns();

        for trade in &msg.trades {
            let instrument_id = match format_instrument_id(trade.instrument_name) {
                Ok(instrument_id) => instrument_id,
                Err(e) => {
                    log::warn!("Invalid Derive trade instrument: {e:#}");
                    continue;
                }
            };

            if !ctx.active_trade_subs.contains(&instrument_id) {
                continue;
            }

            let Some(instrument) = ctx.instruments.get_cloned(&instrument_id) else {
                log::warn!("Trade message received for unknown instrument {instrument_id}");
                continue;
            };

            match parse_trade_tick(
                trade,
                instrument.price_precision(),
                instrument.size_precision(),
                ts_init,
            ) {
                Ok(tick) => {
                    let mut emitted = ctx.trades_emitted.lock();
                    if emitted.contains(&tick.trade_id) {
                        continue;
                    }

                    if Self::send_data(ctx, Data::Trade(tick)) {
                        emitted.add(tick.trade_id);
                    }
                }
                Err(e) => log::warn!("Failed to parse Derive trade tick: {e}"),
            }
        }
    }

    fn send_data(ctx: &WsMessageContext, data: Data) -> bool {
        match ctx.data_sender.send(DataEvent::Data(data)) {
            Ok(()) => true,
            Err(e) => {
                log::error!("Failed to send Derive data event: {e}");
                false
            }
        }
    }

    fn cache_provider_instruments(&self) {
        let instruments = self
            .provider
            .store()
            .get_all()
            .values()
            .cloned()
            .collect::<Vec<_>>();

        cache_instruments(
            instruments,
            &self.instruments,
            &self.data_sender,
            &self.cancellation_token,
            &self.subscription_lock,
            true,
        );
    }

    fn prepare_subscribe(&self, instrument_id: InstrumentId) -> anyhow::Result<bool> {
        if self.instruments.contains_key(&instrument_id) {
            return Ok(false);
        }

        if !self.config.auto_load_missing_instruments {
            anyhow::bail!(
                "Instrument {instrument_id} not found and `auto_load_missing_instruments` is disabled"
            );
        }

        Ok(true)
    }

    async fn lazy_load_instrument(
        http_client: DeriveHttpClient,
        instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        instrument_id: InstrumentId,
        include_expired: bool,
        instrument_refresh_lock: &tokio::sync::Mutex<()>,
        publication: (&EventSender<DataEvent>, &CancellationToken, &Mutex<()>),
    ) -> anyhow::Result<()> {
        let _refresh_guard = instrument_refresh_lock.lock().await;

        if instruments.contains_key(&instrument_id) {
            return Ok(());
        }

        let currency = currency_from_instrument_id(&instrument_id)?;

        let definitions =
            fetch_instrument_definitions(&http_client, Some(currency), include_expired)
                .await
                .with_context(|| {
                    format!("failed to lazy-load Derive instruments for {currency}")
                })?;

        let loaded = parse_instrument_definitions(definitions);
        let found = loaded
            .iter()
            .any(|instrument| instrument.id() == instrument_id);

        let (sender, cancellation, subscription_lock) = publication;
        cache_instruments(
            loaded,
            &instruments,
            sender,
            cancellation,
            subscription_lock,
            false,
        );

        if !found {
            anyhow::bail!(InstrumentLookupError::not_found(instrument_id));
        }

        Ok(())
    }

    fn ws_handle(&self) -> DeriveWebSocketSubscriptionHandle {
        self.ws_client.subscription_handle()
    }

    fn subscription_lifecycle(&self) -> SubscriptionLifecycle {
        SubscriptionLifecycle {
            registry: Arc::clone(&self.channel_subscriptions),
            lock: Arc::clone(&self.subscription_lock),
            snapshot_timeout: Duration::from_secs(self.config.book_snapshot_timeout_secs),
            dispatch: SubscriptionDispatchState {
                book_sync: self.book_sync.clone(),
                active_book_delta_channels: Arc::clone(&self.active_book_delta_channels),
                active_book_depth_channels: Arc::clone(&self.active_book_depth_channels),
                active_ticker_channels: Arc::clone(&self.active_ticker_channels),
                active_quote_subs: Arc::clone(&self.active_quote_subs),
                active_trade_subs: Arc::clone(&self.active_trade_subs),
                active_mark_subs: Arc::clone(&self.active_mark_subs),
                active_index_subs: Arc::clone(&self.active_index_subs),
                active_funding_subs: Arc::clone(&self.active_funding_subs),
                active_greeks_subs: Arc::clone(&self.active_greeks_subs),
                quote_cache: Arc::clone(&self.quote_cache),
            },
        }
    }

    fn subscribe_channel(
        &self,
        owner: ChannelOwner,
        instrument_id: InstrumentId,
        channel: &str,
        task_name: &'static str,
        label: &'static str,
    ) -> anyhow::Result<()> {
        let lifecycle = self.subscription_lifecycle();
        let request = ChannelRequest::from_channel(channel)?;
        let needs_load = self.prepare_subscribe(instrument_id)?;

        let Some(generation) = lifecycle.activate(owner, Some(channel)) else {
            return Ok(());
        };

        let ws = self.ws_handle();
        let http_client = self.http_client.clone();
        let include_expired = self.config.include_expired;
        let instrument_refresh_lock = Arc::clone(&self.instrument_refresh_lock);
        let instruments = Arc::clone(&self.instruments);
        let sender = self.data_sender.clone();
        let cancellation = self.cancellation_token.clone();
        let subscription_lock = Arc::clone(&self.subscription_lock);

        self.spawn_task(task_name, async move {
            if needs_load
                && let Err(e) = Self::lazy_load_instrument(
                    http_client,
                    instruments,
                    instrument_id,
                    include_expired,
                    &instrument_refresh_lock,
                    (&sender, &cancellation, &subscription_lock),
                )
                .await
            {
                lifecycle.rollback(owner, generation);
                log::error!("Lazy-load failed for {instrument_id} ({label}): {e}");
                return Ok(());
            }

            run_channel_subscribe(lifecycle, owner, generation, request, ws).await
        });

        Ok(())
    }

    fn subscribe_ticker_feed(
        &self,
        instrument_id: InstrumentId,
        params: &Option<Params>,
        feed: TickerFeed,
        label: &'static str,
    ) -> anyhow::Result<()> {
        let owner = ChannelOwner::Ticker {
            instrument_id,
            feed,
        };

        if self.subscription_lifecycle().is_active(owner) {
            return Ok(());
        }

        let channel = match self.active_ticker_channels.get_cloned(&instrument_id) {
            Some(channel) => channel,
            None => {
                let instrument_name = format_venue_symbol(&instrument_id)?.to_string();
                let interval = ticker_interval(params)?;
                ticker_channel(&instrument_name, &interval)
            }
        };

        self.subscribe_channel(
            owner,
            instrument_id,
            &channel,
            "subscribe_ticker_feed",
            label,
        )
    }

    fn unsubscribe_channel_owner(&self, owner: ChannelOwner) {
        let lifecycle = self.subscription_lifecycle();

        let Some(removed) = lifecycle.remove(owner) else {
            return;
        };

        if !removed.channel_empty {
            return;
        }

        let Some(channel) = removed.channel else {
            return;
        };

        if lifecycle.registry.queue_unsubscribe(channel) {
            let ws = self.ws_handle();
            let cancellation = self.cancellation_token.clone();
            self.spawn_task("unsubscribe_channels", async move {
                drain_unsubscribes(lifecycle, ws, cancellation).await
            });
        }
    }
}

#[async_trait(?Send)]
impl DataClient for DeriveDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(*DERIVE_VENUE)
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!("Starting Derive data client: {}", self.client_id);
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!("Stopping Derive data client: {}", self.client_id);
        self.cancellation_token.cancel();
        let _guard = self.subscription_lock.lock();
        self.abort_session_tasks();
        self.abort_pending_tasks();
        self.book_sync.clear();
        self.session_established.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::info!("Resetting Derive data client: {}", self.client_id);
        self.cancellation_token.cancel();

        self.abort_session_tasks();
        self.abort_pending_tasks();
        self.session_established.store(false, Ordering::Relaxed);

        // Leave the cancellation token cancelled; connect() refreshes it
        // (and tears down the inner WS client) on the next lifecycle start.
        {
            let _guard = self.subscription_lock.lock();
            self.instruments.store(AHashMap::new());
        }

        self.clear_subscription_state();
        self.provider.store_mut().clear();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing Derive data client: {}", self.client_id);
        self.stop()
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::SeqCst)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_connected()
            && !self.cancellation_token.is_cancelled()
            && self.session_tasks.is_open()
            && self.pending_tasks.is_open()
        {
            return Ok(());
        }

        // Completes the async teardown deferred by sync reset()/stop().
        if self.cancellation_token.is_cancelled()
            || !self.session_tasks.is_open()
            || !self.pending_tasks.is_open()
            || !self.session_tasks.is_empty()
        {
            self.teardown_partial_connect().await?;
            self.cancellation_token = CancellationToken::new();
            self.session_tasks.start_generation().map_err(|e| {
                anyhow::anyhow!("Failed to start Derive data session generation: {e}")
            })?;

            self.pending_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Derive data task generation: {e}"))?;
        }

        let cancellation_token = self.cancellation_token.clone();
        let ws_shutdown = self.ws_client.shutdown_handle();

        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                cancellation_token.cancel();
                ws_shutdown.begin_shutdown();
            });

        if !self.config.currencies.is_empty() {
            let _refresh_guard = self.instrument_refresh_lock.lock().await;
            self.provider
                .load_all(None)
                .await
                .context("failed to load Derive instruments")?;
            self.cache_provider_instruments();
        }

        self.ws_client
            .connect()
            .await
            .context("failed to connect Derive WebSocket")?;
        let session_result = self
            .ws_client
            .take_event_receiver()
            .ok_or_else(|| anyhow::anyhow!("Derive WebSocket event receiver not initialized"))
            .and_then(|rx| self.spawn_stream_task(rx))
            .and_then(|()| self.spawn_book_monitor())
            .and_then(|()| self.spawn_instrument_refresh());

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Derive data startup teardown failed: {teardown_error}"
                )));
            }

            return Err(e);
        }

        self.session_established.store(true, Ordering::Release);
        setup_guard.disarm();
        log::info!(
            "Connected Derive data client ({:?})",
            self.config.environment
        );
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.teardown_partial_connect().await?;
        log::info!("Disconnected Derive data client");
        Ok(())
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            if cmd.book_type != BookType::L2_MBP {
                anyhow::bail!("Derive only supports L2_MBP order book deltas");
            }

            let owner = ChannelOwner::BookDeltas(instrument_id);
            if self.subscription_lifecycle().is_active(owner) {
                return Ok(());
            }

            let instrument_name = format_venue_symbol(&instrument_id)?.to_string();
            let group = orderbook_group(&cmd.params)?;
            let depth = orderbook_depth(cmd.depth.map(|d| d.get()), &cmd.params)?;
            let channel = orderbook_channel(&instrument_name, &group, &depth);

            self.subscribe_channel(
                owner,
                instrument_id,
                &channel,
                "subscribe_book_deltas",
                "book deltas",
            )
        })
    }

    fn subscribe_book_depth(&mut self, cmd: SubscribeBookDepth) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            if cmd.book_type != BookType::L2_MBP {
                anyhow::bail!("Derive only supports L2_MBP order book depth");
            }

            let owner = ChannelOwner::BookDepth(instrument_id);
            if self.subscription_lifecycle().is_active(owner) {
                return Ok(());
            }

            let instrument_name = format_venue_symbol(&instrument_id)?.to_string();
            let group = orderbook_group(&cmd.params)?;
            let depth = DeriveOrderbookDepth::D10.to_string();
            let channel = orderbook_channel(&instrument_name, &group, &depth);

            self.subscribe_channel(
                owner,
                instrument_id,
                &channel,
                "subscribe_book_depth",
                "book depth",
            )
        })
    }

    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            self.subscribe_ticker_feed(instrument_id, &cmd.params, TickerFeed::Quote, "quotes")
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let owner = ChannelOwner::Trades(instrument_id);
            let lifecycle = self.subscription_lifecycle();
            if lifecycle.is_active(owner) {
                return Ok(());
            }

            let needs_load = self.prepare_subscribe(instrument_id)?;

            let Some(generation) = lifecycle.activate(owner, None) else {
                return Ok(());
            };

            let ws = self.ws_handle();
            let http_client = self.http_client.clone();
            let include_expired = self.config.include_expired;
            let instrument_refresh_lock = Arc::clone(&self.instrument_refresh_lock);
            let instruments = Arc::clone(&self.instruments);
            let sender = self.data_sender.clone();
            let cancellation = self.cancellation_token.clone();
            let subscription_lock = Arc::clone(&self.subscription_lock);

            self.spawn_task("subscribe_trades", async move {
                if needs_load
                    && let Err(e) = Self::lazy_load_instrument(
                        http_client,
                        Arc::clone(&instruments),
                        instrument_id,
                        include_expired,
                        &instrument_refresh_lock,
                        (&sender, &cancellation, &subscription_lock),
                    )
                    .await
                {
                    lifecycle.rollback(owner, generation);
                    log::error!("Lazy-load failed for {instrument_id} (trades): {e}");
                    return Ok(());
                }

                if !lifecycle.is_current(owner, generation) {
                    return Ok(());
                }

                let Some(instrument) = instruments.get_cloned(&instrument_id) else {
                    lifecycle.rollback(owner, generation);
                    log::error!("Instrument {instrument_id} not found for Derive trades");
                    return Ok(());
                };

                let channel = match trade_channel(&instrument) {
                    Ok(channel) => channel,
                    Err(e) => {
                        lifecycle.rollback(owner, generation);
                        log::error!("Failed to resolve Derive trades channel: {e}");
                        return Ok(());
                    }
                };

                let request = match ChannelRequest::from_channel(&channel) {
                    Ok(request) => request,
                    Err(e) => {
                        lifecycle.rollback(owner, generation);
                        log::error!("Invalid Derive trades channel `{channel}`: {e}");
                        return Ok(());
                    }
                };

                if !lifecycle.attach_channel(owner, generation, channel) {
                    return Ok(());
                }

                run_channel_subscribe(lifecycle, owner, generation, request, ws).await
            });

            Ok(())
        })
    }

    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            self.subscribe_ticker_feed(instrument_id, &cmd.params, TickerFeed::Mark, "mark prices")
        })
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            self.subscribe_ticker_feed(
                instrument_id,
                &cmd.params,
                TickerFeed::Index,
                "index prices",
            )
        })
    }

    fn subscribe_funding_rates(&mut self, cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            self.subscribe_ticker_feed(
                instrument_id,
                &cmd.params,
                TickerFeed::Funding,
                "funding rates",
            )
        })
    }

    fn subscribe_option_greeks(&mut self, cmd: SubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            self.subscribe_ticker_feed(
                instrument_id,
                &cmd.params,
                TickerFeed::Greeks,
                "option greeks",
            )
        })
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_channel_owner(ChannelOwner::BookDeltas(instrument_id));
            Ok(())
        })
    }

    fn unsubscribe_book_depth(&mut self, cmd: &UnsubscribeBookDepth) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_channel_owner(ChannelOwner::BookDepth(instrument_id));
            Ok(())
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_channel_owner(ChannelOwner::Ticker {
                instrument_id,
                feed: TickerFeed::Quote,
            });

            Ok(())
        })
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_channel_owner(ChannelOwner::Trades(instrument_id));
            Ok(())
        })
    }

    fn unsubscribe_mark_prices(&mut self, cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_channel_owner(ChannelOwner::Ticker {
                instrument_id,
                feed: TickerFeed::Mark,
            });

            Ok(())
        })
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_channel_owner(ChannelOwner::Ticker {
                instrument_id,
                feed: TickerFeed::Index,
            });

            Ok(())
        })
    }

    fn unsubscribe_funding_rates(&mut self, cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_channel_owner(ChannelOwner::Ticker {
                instrument_id,
                feed: TickerFeed::Funding,
            });

            Ok(())
        })
    }

    fn unsubscribe_option_greeks(&mut self, cmd: &UnsubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_channel_owner(ChannelOwner::Ticker {
                instrument_id,
                feed: TickerFeed::Greeks,
            });

            Ok(())
        })
    }

    fn request_quotes(&self, request: RequestQuotes) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        // No historical quote endpoint; `public/get_ticker` returns only the current snapshot
        let instrument = self
            .instruments
            .get_cloned(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let venue_symbol = format_venue_symbol(&instrument_id)?.to_string();
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();

        let tasks = self.pending_tasks.spawner()?;
        let cancelled = tasks.cancellation_token();
        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let clock = self.clock;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let request_id = request.request_id;
        let params = request.params;
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);

        let fetch_quotes = async move {
            let ticker = http_client.get_ticker(&venue_symbol).await.map_err(|e| {
                anyhow::anyhow!(
                    "Failed to fetch Derive ticker for {instrument_id}: {}",
                    e.redacted_message()
                )
            })?;

            let quote = parse_ticker_quote_from_rest(
                &ticker,
                price_precision,
                size_precision,
                clock.get_time_ns(),
            )
            .with_context(|| format!("Failed to parse Derive ticker for {instrument_id}"))?;

            let within_start = start_nanos.is_none_or(|nanos| quote.ts_event >= nanos);
            let within_end = end_nanos.is_none_or(|nanos| quote.ts_event <= nanos);
            let quotes = if within_start && within_end {
                vec![quote]
            } else {
                Vec::new()
            };

            Ok(DataResponse::Quotes(QuotesResponse::new(
                request_id,
                client_id,
                instrument_id,
                quotes,
                start_nanos,
                end_nanos,
                clock.get_time_ns(),
                params,
            )))
        };

        tasks.spawn(async move {
            let result = tokio::select! {
                biased;
                () = cancelled.cancelled() => Err(anyhow::anyhow!("Derive quote request for {instrument_id} cancelled")),
                result = fetch_quotes => result,
            };

            let event = match result {
                Ok(response) => DataEvent::Response(response),
                Err(e) => DataEvent::RequestFailed(DataRequestFailed {
                    request_id,
                    reason: format!("{e:#}"),
                    response: None,
                }),
            };

            if let Err(e) = sender.send(event) {
                log::error!("Failed to complete Derive quote request {request_id}: {e}");
            }
        })?;

        Ok(())
    }

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;
        let instrument = self
            .instruments
            .get_cloned(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let venue_symbol = format_venue_symbol(&instrument_id)?.to_string();
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();

        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let clock = self.clock;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let request_id = request.request_id;
        let params = request.params;
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(NonZeroUsize::get);
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        let from_timestamp = start.map(|dt| dt.as_millisecond());

        let to_timestamp = Some(match end {
            Some(dt) => dt.as_millisecond(),
            None => i64::try_from(clock.get_time_ms())
                .context("Derive current time exceeds i64 milliseconds")?,
        });

        self.spawn_task("request_trades", async move {
            // Hold page_size constant across requests: the venue paginates by
            // offset = (page - 1) * page_size, so shrinking page_size mid-walk
            // would skip and duplicate trades.
            let page_size = limit.map_or(DERIVE_TRADES_PAGE_SIZE, |cap| {
                cap.min(DERIVE_TRADES_PAGE_SIZE as usize) as u32
            });

            let mut trades = Vec::new();
            let mut seen_trade_ids = AHashSet::new();
            let mut pages = PaginationCursor::new_public();

            loop {
                let result = match http_client
                    .get_trade_history(
                        &venue_symbol,
                        from_timestamp,
                        to_timestamp,
                        pages.page(),
                        page_size,
                    )
                    .await
                {
                    Ok(result) => result,
                    Err(e) => {
                        log::error!("Failed to fetch Derive trades for {instrument_id}: {e:?}");
                        return Ok(());
                    }
                };

                let row_ids: Vec<String> = result
                    .trades
                    .iter()
                    .map(|trade| {
                        format!(
                            "{}:{:?}:{:?}",
                            trade.trade_id, trade.liquidity_role, trade.subaccount_id
                        )
                    })
                    .collect();

                let more =
                    match pages.advance(&result.pagination, row_ids.iter().map(String::as_str)) {
                        Ok(more) => more,
                        Err(e) => {
                            log::error!("Failed to collect Derive trades for {instrument_id}: {e}");
                            return Ok(());
                        }
                    };

                for trade in &result.trades {
                    match parse_trade_tick_from_rest(
                        trade,
                        price_precision,
                        size_precision,
                        UnixNanos::default(),
                    ) {
                        Ok(mut tick) => {
                            // The data engine trims responses on `ts_init`
                            tick.ts_init = tick.ts_event;

                            let within_start =
                                start_nanos.is_none_or(|nanos| tick.ts_event >= nanos);
                            let within_end = end_nanos.is_none_or(|nanos| tick.ts_event <= nanos);
                            if within_start && within_end && seen_trade_ids.insert(tick.trade_id) {
                                trades.push(tick);
                            }
                        }
                        Err(e) => log::warn!(
                            "Failed to parse Derive trade {} for {instrument_id}: {e}",
                            trade.trade_id,
                        ),
                    }
                }

                if let Some(cap) = limit
                    && trades.len() >= cap
                {
                    break;
                }

                if !more {
                    break;
                }
            }

            trades.sort_by_key(|trade| trade.ts_event);
            if let Some(cap) = limit
                && trades.len() > cap
            {
                trades.drain(..trades.len() - cap);
            }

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
                log::error!("Failed to send Derive trades response: {e}");
            }

            Ok(())
        });

        Ok(())
    }

    fn request_funding_rates(&self, request: RequestFundingRates) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;
        let instrument = self
            .instruments
            .get_cloned(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        anyhow::ensure!(
            matches!(instrument, InstrumentAny::CryptoPerpetual(_)),
            "Funding rates are only available for Derive perpetual instruments (got {instrument_id})",
        );
        let venue_symbol = format_venue_symbol(&instrument_id)?.to_string();

        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let clock = self.clock;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let request_id = request.request_id;
        let params = request.params;
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(NonZeroUsize::get);
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        let start_ms = start.map(|dt| dt.as_millisecond());
        // Derive leaves out the sample at `end` unless `end_timestamp` is a second past it
        let end_ms = end.map(|dt| dt.as_millisecond() + 1_000);

        self.spawn_task("request_funding_rates", async move {
            let result = match http_client
                .get_funding_rate_history(&venue_symbol, start_ms, end_ms, None)
                .await
            {
                Ok(result) => result,
                Err(e) => {
                    log::error!(
                        "Failed to fetch Derive funding rate history for {instrument_id}: {e:?}",
                    );
                    return Ok(());
                }
            };

            let mut updates = Vec::with_capacity(result.funding_rate_history.len());
            for record in &result.funding_rate_history {
                match parse_funding_rate_history_record(
                    record,
                    instrument_id,
                    None,
                    UnixNanos::default(),
                ) {
                    Ok(mut update) => {
                        // The data engine trims responses on `ts_init`
                        update.ts_init = update.ts_event;

                        let within_start = start_nanos.is_none_or(|nanos| update.ts_event >= nanos);
                        let within_end = end_nanos.is_none_or(|nanos| update.ts_event <= nanos);
                        if within_start && within_end {
                            updates.push(update);
                        }
                    }
                    Err(e) => log::warn!(
                        "Failed to parse Derive funding rate record for {instrument_id} at {}: {e}",
                        record.timestamp,
                    ),
                }
            }

            updates.sort_by_key(|update| update.ts_event);
            if let Some(cap) = limit
                && updates.len() > cap
            {
                updates.drain(..updates.len() - cap);
            }

            let response = DataResponse::FundingRates(FundingRatesResponse::new(
                request_id,
                client_id,
                instrument_id,
                updates,
                start_nanos,
                end_nanos,
                clock.get_time_ns(),
                params,
            ));

            if let Err(e) = sender.send(DataEvent::Response(response)) {
                log::error!("Failed to send Derive funding rates response: {e}");
            }

            Ok(())
        });

        Ok(())
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;

        anyhow::ensure!(
            bar_type.aggregation_source() == AggregationSource::External,
            "Derive only supports EXTERNAL aggregation source (got {bar_type})",
        );
        let spec = bar_type.spec();
        anyhow::ensure!(
            spec.price_type == PriceType::Last,
            "Derive candles are trade-based; only PriceType::Last is supported (got {bar_type})",
        );

        let instrument_id = bar_type.instrument_id();
        let instrument = self
            .instruments
            .get_cloned(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let venue_symbol = format_venue_symbol(&instrument_id)?.to_string();
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();

        let period = bar_spec_to_derive_period(spec.aggregation, spec.step.get() as u64)
            .with_context(|| format!("unsupported Derive bar spec for {bar_type}"))?;

        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let clock = self.clock;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let request_id = request.request_id;
        let params = request.params;
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(NonZeroUsize::get);
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        // The venue requires both bounds in UNIX seconds. Default end to now and
        // start to 1000 buckets before end, or more for a larger `limit`, bounded by the epoch.
        let request_time = clock.get_time_ns();
        let now_secs = (request_time.as_u64() / NANOSECONDS_IN_SECOND) as i64;
        let end_ts = end.map_or(now_secs, |dt| dt.as_second());

        // The data engine trims on `ts_init`, the close, while Derive selects candles on their
        // bucket start, so the first bucket is one period before `start`
        let start_ts = start.map_or_else(
            || {
                // Beyond `limit` and the forming bucket, so that a missing candle does not cost
                // an older one
                let buckets = limit.map_or(DERIVE_CANDLES_DEFAULT_LIMIT, |cap| {
                    cap.saturating_add(1).max(DERIVE_CANDLES_DEFAULT_LIMIT)
                });
                let buckets = i64::try_from(buckets).unwrap_or(i64::MAX);
                let span = i64::from(period).saturating_mul(buckets);
                end_ts.min(now_secs).saturating_sub(span).max(0)
            },
            |dt| dt.as_second().saturating_sub(i64::from(period)).max(0),
        );

        let fetch = CandleFetchRequest {
            http_client,
            venue_symbol,
            bar_type,
            price_precision,
            size_precision,
            period,
            start_ts,
            end_ts,
            limit,
            earliest_close: start_nanos.unwrap_or_default(),
            // A close after now marks a candle which is still forming
            latest_close: end_nanos.map_or(request_time, |end| end.min(request_time)),
        };

        self.spawn_task("request_bars", async move {
            let Some(bars) = fetch.collect_bars().await else {
                return Ok(());
            };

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
                log::error!("Failed to send Derive bars response: {e}");
            }

            Ok(())
        });

        Ok(())
    }

    fn request_option_chain_reference_price(
        &self,
        request: RequestOptionChainReferencePrice,
    ) -> anyhow::Result<()> {
        let series_id = request.series_id;
        let instrument_id = request.instrument_id;
        let instrument = self
            .instruments
            .get_cloned(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        anyhow::ensure!(
            matches!(instrument, InstrumentAny::CryptoOption(_)),
            "Derive option-chain reference prices require an option instrument (got {instrument_id})",
        );
        let venue_symbol = format_venue_symbol(&instrument_id)?.to_string();

        let http_client = self.http_client.clone();
        let sender = self.data_sender.clone();
        let clock = self.clock;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let request_id = request.request_id;
        let params = request.params;

        self.spawn_task("request_option_chain_reference_price", async move {
            let price = match http_client.get_ticker(&venue_symbol).await {
                Ok(ticker) => match ticker.option_pricing.as_ref() {
                    Some(pricing) if pricing.forward_price > Decimal::ZERO => {
                        match Price::from_decimal(pricing.forward_price) {
                            Ok(price) => Some(price),
                            Err(e) => {
                                log::warn!(
                                    "Invalid Derive option-chain reference price for {instrument_id}: {e}"
                                );
                                None
                            }
                        }
                    }
                    None => {
                        log::warn!(
                            "Derive ticker for {instrument_id} has no option pricing reference"
                        );
                        None
                    }
                    Some(_) => None,
                },
                Err(e) => {
                    log::error!(
                        "Option-chain reference price request failed for {series_id}: {e:?}"
                    );
                    None
                }
            };

            let response = DataResponse::OptionChainReferencePrice(
                OptionChainReferencePriceResponse::new(
                    request_id,
                    client_id,
                    series_id,
                    price,
                    clock.get_time_ns(),
                    params,
                ),
            );

            if let Err(e) = sender.send(DataEvent::Response(response)) {
                log::error!("Failed to send option-chain reference price response: {e}");
            }

            Ok(())
        });

        Ok(())
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        let currencies = self.provider.currencies();
        let currencies = if currencies.is_empty() {
            vec![None]
        } else {
            currencies.iter().cloned().map(Some).collect()
        };

        let http_client = self.http_client.clone();
        let include_expired = self.config.include_expired;
        let instruments_cache = Arc::clone(&self.instruments);
        let instrument_refresh_lock = Arc::clone(&self.instrument_refresh_lock);
        let subscription_lock = Arc::clone(&self.subscription_lock);
        let cancellation = self.cancellation_token.clone();
        let sender = self.data_sender.clone();
        let clock = self.clock;
        let venue = self.venue().unwrap_or(*DERIVE_VENUE);
        let client_id = request.client_id.unwrap_or(self.client_id);
        let request_id = request.request_id;
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let params = request.params;

        self.spawn_task("request_instruments", async move {
            let _refresh_guard = instrument_refresh_lock.lock().await;

            let mut all_instruments = Vec::new();
            let mut fetch_error = None;

            for currency in currencies {
                let result = fetch_instrument_definitions(
                    &http_client,
                    currency.as_deref(),
                    include_expired,
                )
                .await;

                match (currency, result) {
                    (_, Ok(definitions)) => {
                        all_instruments.extend(parse_instrument_definitions(definitions));
                    }
                    (Some(currency), Err(e)) => {
                        log::error!(
                            "Failed to fetch Derive instruments for {currency}: {}",
                            e.redacted_message()
                        );
                    }
                    (None, Err(e)) => {
                        fetch_error = Some(e);
                        break;
                    }
                }
            }

            let _guard = subscription_lock.lock();

            if cancellation.is_cancelled() {
                return Ok(());
            }

            if let Some(e) = fetch_error {
                let failure = DataRequestFailed {
                    request_id,
                    reason: format!(
                        "Failed to fetch Derive instruments for all currencies: {}",
                        e.redacted_message()
                    ),
                    response: None,
                };

                if let Err(e) = sender.send(DataEvent::RequestFailed(failure)) {
                    log::error!("Failed to send Derive instruments request failure: {e}");
                }

                return Ok(());
            }

            if publish {
                instruments_cache.rcu(|cache| {
                    for instrument in &all_instruments {
                        cache.insert(instrument.id(), instrument.clone());
                    }
                });

                publish_active_instruments(&all_instruments, &sender, clock.get_time_ns());
            }

            let response = DataResponse::Instruments(InstrumentsResponse::new(
                request_id,
                client_id,
                venue,
                all_instruments,
                start_nanos,
                end_nanos,
                clock.get_time_ns(),
                params,
            ));

            if let Err(e) = sender.send(DataEvent::Response(response)) {
                log::error!("Failed to send Derive instruments response: {e}");
            }

            Ok(())
        });

        Ok(())
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let venue_symbol = format_venue_symbol(&instrument_id)?.to_string();

        let http_client = self.http_client.clone();
        let instruments_cache = Arc::clone(&self.instruments);
        let instrument_refresh_lock = Arc::clone(&self.instrument_refresh_lock);
        let subscription_lock = Arc::clone(&self.subscription_lock);
        let cancellation = self.cancellation_token.clone();
        let sender = self.data_sender.clone();
        let clock = self.clock;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let request_id = request.request_id;
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let params = request.params;

        self.spawn_task("request_instrument", async move {
            let _refresh_guard = instrument_refresh_lock.lock().await;

            let definition = match http_client.get_instrument(&venue_symbol).await {
                Ok(definition) => definition,
                Err(e) => {
                    log::error!("Failed to fetch Derive instrument {instrument_id}: {e:?}");
                    return Ok(());
                }
            };

            let ts_init = clock.get_time_ns();
            let instrument = match parse_derive_instrument_any(&definition, ts_init) {
                Ok(Some(instrument)) => instrument,
                Ok(None) => {
                    log::warn!(
                        "Derive instrument {instrument_id} resolved to an unsupported type ({:?})",
                        definition.instrument_type,
                    );
                    return Ok(());
                }
                Err(e) => {
                    log::error!("Failed to parse Derive instrument {instrument_id}: {e}");
                    return Ok(());
                }
            };

            let _guard = subscription_lock.lock();

            if cancellation.is_cancelled() {
                return Ok(());
            }

            if publish {
                cache_instrument(&instruments_cache, &instrument);
                publish_active_instruments(std::slice::from_ref(&instrument), &sender, ts_init);
            }

            let response = DataResponse::Instrument(Box::new(InstrumentResponse::new(
                request_id,
                client_id,
                instrument.id(),
                instrument,
                start_nanos,
                end_nanos,
                clock.get_time_ns(),
                params,
            )));

            if let Err(e) = sender.send(DataEvent::Response(response)) {
                log::error!("Failed to send Derive instrument response: {e}");
            }

            Ok(())
        });

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TickerFeed {
    Quote,
    Mark,
    Index,
    Funding,
    Greeks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ChannelOwner {
    BookDeltas(InstrumentId),
    BookDepth(InstrumentId),
    Ticker {
        instrument_id: InstrumentId,
        feed: TickerFeed,
    },
    Trades(InstrumentId),
}

#[derive(Debug)]
struct OwnedChannel {
    generation: u64,
    channel: Option<String>,
}

#[derive(Debug, Default)]
struct ChannelSubscriptionState {
    next_generation: u64,
    owners: AHashMap<ChannelOwner, OwnedChannel>,
    channels: AHashMap<String, AHashSet<ChannelOwner>>,
}

#[derive(Debug, Default)]
struct ChannelSubscriptionRegistry {
    state: Mutex<ChannelSubscriptionState>,
    transitions: DashMap<String, Weak<tokio::sync::Mutex<()>>>,
    pending_unsubscribes: Mutex<Option<Vec<String>>>,
}

const TRANSITION_GC_THRESHOLD: usize = 256;

#[derive(Debug)]
struct RemovedSubscription {
    channel: Option<String>,
    channel_empty: bool,
}

#[derive(Clone, Debug)]
struct SubscriptionDispatchState {
    book_sync: BookSyncTracker,
    active_book_delta_channels: Arc<AtomicMap<InstrumentId, String>>,
    active_book_depth_channels: Arc<AtomicMap<InstrumentId, String>>,
    active_ticker_channels: Arc<AtomicMap<InstrumentId, String>>,
    active_quote_subs: Arc<AtomicSet<InstrumentId>>,
    active_trade_subs: Arc<AtomicSet<InstrumentId>>,
    active_mark_subs: Arc<AtomicSet<InstrumentId>>,
    active_index_subs: Arc<AtomicSet<InstrumentId>>,
    active_funding_subs: Arc<AtomicSet<InstrumentId>>,
    active_greeks_subs: Arc<AtomicSet<InstrumentId>>,
    quote_cache: Arc<Mutex<QuoteCache>>,
}

#[derive(Clone, Debug)]
struct SubscriptionLifecycle {
    snapshot_timeout: Duration,
    registry: Arc<ChannelSubscriptionRegistry>,
    lock: Arc<Mutex<()>>,
    dispatch: SubscriptionDispatchState,
}

#[derive(Debug)]
enum ChannelRequest {
    Orderbook {
        channel: String,
        instrument_name: String,
        group: String,
        depth: String,
    },
    Ticker {
        channel: String,
        instrument_name: String,
        interval: String,
    },
    Trades {
        channel: String,
        instrument_type: String,
        currency: String,
    },
}

async fn run_channel_subscribe(
    lifecycle: SubscriptionLifecycle,
    owner: ChannelOwner,
    generation: u64,
    request: ChannelRequest,
    ws: DeriveWebSocketSubscriptionHandle,
) -> anyhow::Result<()> {
    let channel = request.channel().to_string();
    let transition = lifecycle.registry.transition(&channel);
    let _guard = transition.lock().await;

    if !lifecycle.is_current_channel(owner, generation, &channel) {
        return Ok(());
    }

    let book_pending = lifecycle
        .dispatch
        .book_sync
        .write(&channel)
        .is_some_and(|write| write.gate.lock().is_closed());

    if ws.has_subscription(&channel) && !book_pending {
        return Ok(());
    }

    let result = if matches!(&request, ChannelRequest::Orderbook { .. }) {
        ws.subscribe_book_gated(channel.clone()).await
    } else {
        request.subscribe(&ws).await
    };

    if let Err(e) = result {
        lifecycle.rollback(owner, generation);
        log::error!(
            "Failed to subscribe to Derive channel `{channel}`: {}",
            e.redacted_message()
        );

        let cleanup_error = match request.unsubscribe(&ws).await {
            Ok(()) => None,
            Err(cleanup_error) => {
                log::error!(
                    "Failed to clean up uncertain Derive channel `{channel}`: {}",
                    cleanup_error.redacted_message(),
                );
                Some(cleanup_error)
            }
        };

        if retain_channel_for_reconnect(
            &ws,
            &channel,
            lifecycle.has_owners(&channel),
            cleanup_error.as_ref(),
        ) {
            log::error!(
                "Derive channel `{channel}` remains uncertain and will replay on reconnect",
            );
        }

        return Ok(());
    }

    lifecycle
        .dispatch
        .book_sync
        .subscription_written(&channel, lifecycle.snapshot_timeout);

    Ok(())
}

async fn drain_unsubscribes(
    lifecycle: SubscriptionLifecycle,
    ws: DeriveWebSocketSubscriptionHandle,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    while let Some(mut pending) = lifecycle.registry.next_unsubscribes() {
        pending.sort_unstable();
        pending.dedup();

        let mut guards = Vec::with_capacity(pending.len());
        let mut channels = Vec::with_capacity(pending.len());
        for channel in pending {
            let guard = lifecycle.registry.transition(&channel).lock_owned().await;
            guards.push(guard);
            channels.push(channel);
        }

        tokio::select! {
            biased;
            () = cancellation.cancelled() => break,
            result = ws.unsubscribe_ownerless_channels(&mut channels, |channel| lifecycle.has_owners(channel)) => {
                if let Err(e) = result
                    && !cancellation.is_cancelled()
                {
                    log::error!("Failed to unsubscribe from Derive channels {channels:?}: {e}");
                    for channel in channels {
                        ws.forget_subscription(&channel);
                    }
                }
            }
        }
    }

    Ok(())
}

impl SubscriptionLifecycle {
    fn is_active(&self, owner: ChannelOwner) -> bool {
        let _guard = self.lock.lock();
        self.registry.state.lock().owners.contains_key(&owner)
    }

    fn activate(&self, owner: ChannelOwner, channel: Option<&str>) -> Option<u64> {
        let _guard = self.lock.lock();
        let mut state = self.registry.state.lock();
        let generation = state.activate(owner, channel)?;
        self.dispatch.activate(owner, channel);

        if let ChannelOwner::BookDeltas(instrument_id) | ChannelOwner::BookDepth(instrument_id) =
            owner
        {
            self.dispatch
                .book_sync
                .record_subscription(channel.expect("book channel present"), instrument_id);
        }

        Some(generation)
    }

    fn attach_channel(&self, owner: ChannelOwner, generation: u64, channel: String) -> bool {
        let _guard = self.lock.lock();
        self.registry
            .state
            .lock()
            .attach_channel(owner, generation, channel)
    }

    fn is_current(&self, owner: ChannelOwner, generation: u64) -> bool {
        let _guard = self.lock.lock();
        self.registry.state.lock().is_current(owner, generation)
    }

    fn is_current_channel(&self, owner: ChannelOwner, generation: u64, channel: &str) -> bool {
        let _guard = self.lock.lock();
        self.registry
            .state
            .lock()
            .is_current_channel(owner, generation, channel)
    }

    fn rollback(&self, owner: ChannelOwner, generation: u64) -> bool {
        let _guard = self.lock.lock();
        let mut state = self.registry.state.lock();

        let Some(removed) = state.remove_if_generation(owner, generation) else {
            return false;
        };

        self.dispatch.deactivate(owner, &removed);
        true
    }

    fn remove(&self, owner: ChannelOwner) -> Option<RemovedSubscription> {
        let _guard = self.lock.lock();
        let mut state = self.registry.state.lock();
        let removed = state.remove(owner)?;
        self.dispatch.deactivate(owner, &removed);
        Some(removed)
    }

    fn has_owners(&self, channel: &str) -> bool {
        let _guard = self.lock.lock();
        self.registry.state.lock().has_owners(channel)
    }
}

impl SubscriptionDispatchState {
    fn activate(&self, owner: ChannelOwner, channel: Option<&str>) {
        match owner {
            ChannelOwner::BookDeltas(instrument_id) => {
                self.active_book_delta_channels.insert(
                    instrument_id,
                    channel.expect("book channel present").to_string(),
                );
            }
            ChannelOwner::BookDepth(instrument_id) => {
                self.active_book_depth_channels.insert(
                    instrument_id,
                    channel.expect("book channel present").to_string(),
                );
            }
            ChannelOwner::Ticker {
                instrument_id,
                feed,
            } => {
                self.active_ticker_channels.insert(
                    instrument_id,
                    channel.expect("ticker channel present").to_string(),
                );
                self.ticker_subscriptions(feed).insert(instrument_id);
            }
            ChannelOwner::Trades(instrument_id) => {
                self.active_trade_subs.insert(instrument_id);
            }
        }
    }

    fn deactivate(&self, owner: ChannelOwner, removed: &RemovedSubscription) {
        match owner {
            ChannelOwner::BookDeltas(instrument_id) => {
                self.active_book_delta_channels.remove(&instrument_id);
            }
            ChannelOwner::BookDepth(instrument_id) => {
                self.active_book_depth_channels.remove(&instrument_id);
            }
            ChannelOwner::Ticker {
                instrument_id,
                feed,
            } => {
                self.ticker_subscriptions(feed).remove(&instrument_id);
                if feed == TickerFeed::Quote {
                    self.quote_cache.lock().remove(&instrument_id);
                }

                if removed.channel_empty {
                    self.active_ticker_channels.remove(&instrument_id);
                }
            }
            ChannelOwner::Trades(instrument_id) => {
                self.active_trade_subs.remove(&instrument_id);
            }
        }

        if removed.channel_empty
            && let Some(channel) = &removed.channel
        {
            self.book_sync.remove(channel);
        }
    }

    fn ticker_subscriptions(&self, feed: TickerFeed) -> &AtomicSet<InstrumentId> {
        match feed {
            TickerFeed::Quote => &self.active_quote_subs,
            TickerFeed::Mark => &self.active_mark_subs,
            TickerFeed::Index => &self.active_index_subs,
            TickerFeed::Funding => &self.active_funding_subs,
            TickerFeed::Greeks => &self.active_greeks_subs,
        }
    }
}

impl ChannelSubscriptionRegistry {
    fn queue_unsubscribe(&self, channel: String) -> bool {
        let mut pending = self.pending_unsubscribes.lock();
        match pending.as_mut() {
            Some(channels) => {
                channels.push(channel);
                false
            }
            None => {
                *pending = Some(vec![channel]);
                true
            }
        }
    }

    fn next_unsubscribes(&self) -> Option<Vec<String>> {
        let mut pending = self.pending_unsubscribes.lock();
        let channels = pending.as_mut()?;
        if channels.is_empty() {
            *pending = None;
            return None;
        }

        Some(std::mem::take(channels))
    }

    fn transition(&self, channel: &str) -> Arc<tokio::sync::Mutex<()>> {
        if self.transitions.len() >= TRANSITION_GC_THRESHOLD {
            self.transitions
                .retain(|_, transition| transition.strong_count() > 0);
        }

        let mut entry = self.transitions.entry(channel.to_string()).or_default();
        if let Some(transition) = entry.value().upgrade() {
            return transition;
        }

        let transition = Arc::new(tokio::sync::Mutex::new(()));
        *entry.value_mut() = Arc::downgrade(&transition);
        transition
    }

    fn clear(&self) {
        *self.pending_unsubscribes.lock() = None;
        let mut state = self.state.lock();
        let next_generation = state.next_generation;

        *state = ChannelSubscriptionState {
            next_generation,
            ..Default::default()
        };
    }

    fn clear_transitions(&self) {
        self.transitions.clear();
    }
}

impl ChannelSubscriptionState {
    fn activate(&mut self, owner: ChannelOwner, channel: Option<&str>) -> Option<u64> {
        if self.owners.contains_key(&owner) {
            return None;
        }

        self.next_generation = self
            .next_generation
            .checked_add(1)
            .expect("subscription generation overflow");
        let generation = self.next_generation;

        if let Some(channel) = channel {
            self.channels
                .entry(channel.to_string())
                .or_default()
                .insert(owner);
        }

        self.owners.insert(
            owner,
            OwnedChannel {
                generation,
                channel: channel.map(ToOwned::to_owned),
            },
        );

        Some(generation)
    }

    fn attach_channel(&mut self, owner: ChannelOwner, generation: u64, channel: String) -> bool {
        let Some(owned) = self.owners.get_mut(&owner) else {
            return false;
        };

        if owned.generation != generation {
            return false;
        }

        if let Some(active_channel) = &owned.channel {
            return active_channel == &channel;
        }

        owned.channel = Some(channel.clone());
        self.channels.entry(channel).or_default().insert(owner);
        true
    }

    fn is_current(&self, owner: ChannelOwner, generation: u64) -> bool {
        self.owners
            .get(&owner)
            .is_some_and(|owned| owned.generation == generation)
    }

    fn is_current_channel(&self, owner: ChannelOwner, generation: u64, channel: &str) -> bool {
        self.owners.get(&owner).is_some_and(|owned| {
            owned.generation == generation && owned.channel.as_deref() == Some(channel)
        })
    }

    fn remove_if_generation(
        &mut self,
        owner: ChannelOwner,
        generation: u64,
    ) -> Option<RemovedSubscription> {
        if !self.is_current(owner, generation) {
            return None;
        }

        self.remove(owner)
    }

    fn remove(&mut self, owner: ChannelOwner) -> Option<RemovedSubscription> {
        let owned = self.owners.remove(&owner)?;

        let channel_empty = owned.channel.as_ref().is_some_and(|channel| {
            let Some(owners) = self.channels.get_mut(channel) else {
                return true;
            };

            owners.remove(&owner);
            owners.is_empty()
        });

        if channel_empty && let Some(channel) = &owned.channel {
            self.channels.remove(channel);
        }

        Some(RemovedSubscription {
            channel: owned.channel,
            channel_empty,
        })
    }

    fn has_owners(&self, channel: &str) -> bool {
        self.channels
            .get(channel)
            .is_some_and(|owners| !owners.is_empty())
    }
}

impl ChannelRequest {
    fn from_channel(channel: &str) -> anyhow::Result<Self> {
        if channel.starts_with("orderbook.") {
            let (instrument_name, group, depth) = orderbook_channel_parts(channel)?;
            return Ok(Self::Orderbook {
                channel: channel.to_string(),
                instrument_name,
                group,
                depth,
            });
        }

        if channel.starts_with("ticker_slim.") || channel.starts_with("ticker.") {
            let (instrument_name, interval) = ticker_channel_parts(channel)?;
            return Ok(Self::Ticker {
                channel: channel.to_string(),
                instrument_name,
                interval,
            });
        }

        if let Some((instrument_type, currency)) = channel
            .strip_prefix("trades.")
            .and_then(|value| value.split_once('.'))
        {
            return Ok(Self::Trades {
                channel: channel.to_string(),
                instrument_type: instrument_type.to_string(),
                currency: currency.to_string(),
            });
        }

        anyhow::bail!("invalid Derive subscription channel `{channel}`")
    }

    fn channel(&self) -> &str {
        match self {
            Self::Orderbook { channel, .. }
            | Self::Ticker { channel, .. }
            | Self::Trades { channel, .. } => channel,
        }
    }

    async fn subscribe(&self, ws: &DeriveWebSocketSubscriptionHandle) -> Result<(), DeriveWsError> {
        match self {
            Self::Orderbook {
                instrument_name,
                group,
                depth,
                ..
            } => {
                ws.subscribe_orderbook(instrument_name, group, depth)
                    .await?;
            }
            Self::Ticker {
                instrument_name,
                interval,
                ..
            } => ws.subscribe_ticker(instrument_name, interval).await?,
            Self::Trades {
                instrument_type,
                currency,
                ..
            } => ws.subscribe_trades(instrument_type, currency).await?,
        }

        Ok(())
    }

    async fn unsubscribe(
        &self,
        ws: &DeriveWebSocketSubscriptionHandle,
    ) -> Result<(), DeriveWsError> {
        match self {
            Self::Orderbook {
                instrument_name,
                group,
                depth,
                ..
            } => {
                ws.unsubscribe_orderbook(instrument_name, group, depth)
                    .await?;
            }
            Self::Ticker {
                instrument_name,
                interval,
                ..
            } => ws.unsubscribe_ticker(instrument_name, interval).await?,
            Self::Trades {
                instrument_type,
                currency,
                ..
            } => ws.unsubscribe_trades(instrument_type, currency).await?,
        }

        Ok(())
    }
}

fn retain_channel_for_reconnect(
    ws: &DeriveWebSocketSubscriptionHandle,
    channel: &str,
    has_surviving_owner: bool,
    cleanup_error: Option<&DeriveWsError>,
) -> bool {
    let replay = has_surviving_owner
        && cleanup_error.is_some_and(|e| {
            matches!(
                e,
                DeriveWsError::Transport(_)
                    | DeriveWsError::RequestCancelled { .. }
                    | DeriveWsError::Timeout { .. }
                    | DeriveWsError::NotConnected
            )
        });

    if replay {
        ws.remember_subscription(channel);
    } else {
        ws.forget_subscription(channel);
    }

    replay
}

struct CandleFetchRequest {
    http_client: DeriveHttpClient,
    venue_symbol: String,
    bar_type: BarType,
    price_precision: u8,
    size_precision: u8,
    period: u32,
    start_ts: i64,
    end_ts: i64,
    limit: Option<usize>,
    earliest_close: UnixNanos,
    latest_close: UnixNanos,
}

impl CandleFetchRequest {
    async fn collect_bars(&self) -> Option<Vec<Bar>> {
        // Venue caps each call at 5000 candles; walk backwards by shrinking
        // `current_end` to one second before each page's earliest bucket.
        let mut seen_timestamps: AHashSet<i64> = AHashSet::new();
        let mut pages: Vec<Vec<Bar>> = Vec::new();
        let mut total_bars = 0_usize;
        let mut current_end = self.end_ts;
        let mut page_count = 0;
        loop {
            page_count += 1;

            let mut records = match self
                .http_client
                .get_candles(&self.venue_symbol, self.start_ts, current_end, self.period)
                .await
            {
                Ok(records) => records,
                Err(e) => {
                    log::error!(
                        "Failed to fetch Derive candles for {}: {e:?}",
                        self.bar_type
                    );
                    return None;
                }
            };

            records.sort_by_key(|r| r.timestamp_bucket);

            let Some(first) = records.first() else {
                break;
            };

            let earliest = first.timestamp_bucket;

            if !records
                .iter()
                .any(|r| !seen_timestamps.contains(&r.timestamp_bucket))
            {
                break;
            }

            let page_bars = self.parse_page(&records, &mut seen_timestamps);
            total_bars += page_bars.len();
            pages.push(page_bars);

            if self.limit.is_some_and(|cap| total_bars >= cap) || earliest <= self.start_ts {
                break;
            }

            current_end = earliest - 1;

            if page_count >= DERIVE_CANDLES_MAX_PAGES {
                log::warn!(
                    "Derive bars pagination hit safety cap of {DERIVE_CANDLES_MAX_PAGES} pages for {}",
                    self.bar_type,
                );
                break;
            }
        }

        let mut bars: Vec<Bar> = Vec::with_capacity(total_bars);
        for page in pages.into_iter().rev() {
            bars.extend(page);
        }

        if let Some(cap) = self.limit
            && bars.len() > cap
        {
            let drop_count = bars.len() - cap;
            bars.drain(..drop_count);
        }

        Some(bars)
    }

    fn parse_page(
        &self,
        records: &[DerivePublicCandle],
        seen_timestamps: &mut AHashSet<i64>,
    ) -> Vec<Bar> {
        let mut page_bars = Vec::with_capacity(records.len());

        for record in records {
            let bucket = record.timestamp_bucket;
            if seen_timestamps.contains(&bucket) {
                continue;
            }

            let bar = match parse_candle_record(
                record,
                self.bar_type,
                self.price_precision,
                self.size_precision,
                UnixNanos::default(),
            ) {
                // The data engine trims responses on `ts_init`, and `ts_event` is the close
                Ok(mut bar) => {
                    bar.ts_init = bar.ts_event;
                    bar
                }
                Err(e) => {
                    log::warn!(
                        "Failed to parse Derive candle for {} at {bucket}: {e}",
                        self.bar_type,
                    );
                    continue;
                }
            };

            seen_timestamps.insert(bucket);

            // Apply the bounds before `limit`, so that it counts only rows which stay
            if bar.ts_event >= self.earliest_close && bar.ts_event <= self.latest_close {
                page_bars.push(bar);
            }
        }

        page_bars
    }
}

fn publish_active_instruments(
    instruments: &[InstrumentAny],
    sender: &EventSender<DataEvent>,
    now: UnixNanos,
) {
    for instrument in instruments {
        if instrument.expiration_ns().is_none_or(|expiry| expiry > now)
            && let Err(e) = sender.send(DataEvent::Data(instrument.clone().into()))
        {
            log::warn!("Failed to send Derive instrument: {e}");
        }
    }
}

fn cache_instruments(
    mut loaded: Vec<InstrumentAny>,
    instruments: &AtomicMap<InstrumentId, InstrumentAny>,
    sender: &EventSender<DataEvent>,
    cancellation: &CancellationToken,
    subscription_lock: &Mutex<()>,
    publish_unchanged: bool,
) {
    loaded.sort_by_key(|instrument| instrument.id());
    let _guard = subscription_lock.lock();

    if cancellation.is_cancelled() {
        return;
    }

    let previous = instruments.load();
    instruments.rcu(|cache| {
        for instrument in &loaded {
            cache.insert(instrument.id(), instrument.clone());
        }
    });

    for instrument in loaded {
        if (publish_unchanged
            || previous
                .get(&instrument.id())
                .is_none_or(|cached| !same_instrument_definition(cached, &instrument)))
            && let Err(e) = sender.send(DataEvent::Data(instrument.into()))
        {
            log::warn!("Failed to send Derive instrument: {e}");
        }
    }
}

fn same_instrument_definition(previous: &InstrumentAny, current: &InstrumentAny) -> bool {
    let (InstrumentAny::CryptoPerpetual(previous), InstrumentAny::CryptoPerpetual(current)) =
        (previous, current)
    else {
        return previous.same_definition(current);
    };

    let normalize = |instrument: &CryptoPerpetual| {
        let mut instrument = instrument.clone();
        if let Some(info) = instrument.info.take() {
            let entries = info.borrowed_entries().map(|(key, value)| {
                let mut value = value.clone();

                if key == "perp_details"
                    && let Some(details) = value.as_object_mut()
                {
                    details.remove("funding_rate");
                    details.remove("aggregate_funding");
                }

                (key.clone(), value)
            });

            instrument.info = Some(Params::new(entries.collect()));
        }

        InstrumentAny::CryptoPerpetual(instrument)
    };

    normalize(previous).same_definition(&normalize(current))
}

fn cache_instrument(
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    instrument: &InstrumentAny,
) {
    instruments.insert(instrument.id(), instrument.clone());
}

fn process_ticker_quote(
    msg: &DeriveTickerMsg,
    price_precision: u8,
    size_precision: u8,
    ts_init: UnixNanos,
    quote_cache: &mut QuoteCache,
) -> anyhow::Result<Option<QuoteTick>> {
    let quote = parse_ticker_quote(msg, price_precision, size_precision, ts_init)?;
    if quote.bid_price.is_zero()
        || quote.ask_price.is_zero()
        || quote.bid_size.is_zero()
        || quote.ask_size.is_zero()
    {
        // Tickers are complete snapshots; a zero side withdraws cached liquidity
        quote_cache.remove(&quote.instrument_id);

        log::debug!(
            "Skipping Derive ticker quote with an empty side for {}",
            msg.data.instrument_name(),
        );
        return Ok(None);
    }

    quote_cache.insert(quote.instrument_id, quote);
    Ok(Some(quote))
}

fn channel_is_active(
    channels: &AtomicMap<InstrumentId, String>,
    instrument_id: InstrumentId,
    channel: &str,
) -> bool {
    channels
        .get_cloned(&instrument_id)
        .is_some_and(|active_channel| active_channel == channel)
}

fn orderbook_channel_parts(channel: &str) -> anyhow::Result<(String, String, String)> {
    let rest = channel
        .strip_prefix("orderbook.")
        .ok_or_else(|| anyhow::anyhow!("invalid Derive orderbook channel `{channel}`"))?;
    let mut parts = rest.rsplitn(3, '.');
    let depth = parts
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid Derive orderbook channel `{channel}`"))?;
    let group = parts
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid Derive orderbook channel `{channel}`"))?;
    let instrument_name = parts
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid Derive orderbook channel `{channel}`"))?;

    Ok((
        instrument_name.to_string(),
        group.to_string(),
        depth.to_string(),
    ))
}

fn ticker_channel_parts(channel: &str) -> anyhow::Result<(String, String)> {
    let rest = channel
        .strip_prefix("ticker_slim.")
        .or_else(|| channel.strip_prefix("ticker."))
        .ok_or_else(|| anyhow::anyhow!("invalid Derive ticker channel `{channel}`"))?;
    let (instrument_name, interval) = rest
        .rsplit_once('.')
        .ok_or_else(|| anyhow::anyhow!("invalid Derive ticker channel `{channel}`"))?;
    anyhow::ensure!(
        !instrument_name.is_empty() && !interval.is_empty(),
        "invalid Derive ticker channel `{channel}`"
    );

    Ok((instrument_name.to_string(), interval.to_string()))
}

fn orderbook_group(params: &Option<Params>) -> anyhow::Result<String> {
    let group = params
        .as_ref()
        .and_then(|p| {
            p.get_str("group")
                .map(ToOwned::to_owned)
                .or_else(|| p.get_u64("group").map(|value| value.to_string()))
        })
        .unwrap_or_else(|| DEFAULT_ORDERBOOK_GROUP.to_string());

    DeriveOrderbookGroup::from_str(&group)
        .with_context(|| format!("invalid Derive orderbook group `{group}`"))?;
    Ok(group)
}

fn orderbook_depth(depth: Option<usize>, params: &Option<Params>) -> anyhow::Result<String> {
    let depth = depth
        .map(|value| value.to_string())
        .or_else(|| {
            params.as_ref().and_then(|p| {
                p.get_str("depth")
                    .map(ToOwned::to_owned)
                    .or_else(|| p.get_u64("depth").map(|value| value.to_string()))
            })
        })
        .unwrap_or_else(|| DEFAULT_ORDERBOOK_DEPTH.to_string());

    DeriveOrderbookDepth::from_str(&depth)
        .with_context(|| format!("invalid Derive orderbook depth `{depth}`"))?;
    Ok(depth)
}

fn ticker_interval(params: &Option<Params>) -> anyhow::Result<String> {
    let interval = params
        .as_ref()
        .and_then(|p| {
            p.get_str("interval")
                .map(ToOwned::to_owned)
                .or_else(|| p.get_u64("interval").map(|value| value.to_string()))
        })
        .unwrap_or_else(|| DEFAULT_TICKER_INTERVAL.to_string());

    DeriveTickerInterval::from_str(&interval)
        .with_context(|| format!("invalid Derive ticker interval `{interval}`"))?;
    Ok(interval)
}

fn trade_channel(instrument: &InstrumentAny) -> anyhow::Result<String> {
    let instrument_type = derive_instrument_type(instrument)?.to_string();
    let instrument_id = instrument.id();
    let currency = currency_from_instrument_id(&instrument_id)?;
    Ok(trades_channel(&instrument_type, currency))
}

fn derive_instrument_type(instrument: &InstrumentAny) -> anyhow::Result<DeriveInstrumentType> {
    match instrument {
        InstrumentAny::CryptoPerpetual(_) => Ok(DeriveInstrumentType::Perp),
        InstrumentAny::CryptoOption(_) => Ok(DeriveInstrumentType::Option),
        InstrumentAny::CurrencyPair(_) => Ok(DeriveInstrumentType::Erc20),
        other => anyhow::bail!("unsupported Derive instrument type for trades: {other:?}"),
    }
}

fn currency_from_instrument_id(instrument_id: &InstrumentId) -> anyhow::Result<&str> {
    anyhow::ensure!(
        instrument_id.venue == *DERIVE_VENUE,
        "instrument ID `{instrument_id}` is not for venue {}",
        DERIVE_VENUE.as_str(),
    );

    instrument_id
        .symbol
        .as_str()
        .split_once('-')
        .and_then(|(currency, _)| (!currency.is_empty()).then_some(currency))
        .ok_or_else(|| anyhow::anyhow!("cannot derive currency from {instrument_id}"))
}

// Caps the rendered JSON at ~512 bytes for log grep-ability and backs the
// slice off to a UTF-8 char boundary so a multi-byte codepoint near the cap
// can never produce a panicking slice.
fn truncated_payload_snippet(raw: &str) -> String {
    const MAX_LEN: usize = 512;

    if raw.len() <= MAX_LEN {
        return raw.to_string();
    }

    let end = raw.floor_char_boundary(MAX_LEN);
    format!("{}...(truncated)", &raw[..end])
}

#[cfg(test)]
#[path = "../tests/integration/data_client.rs"]
mod data_client_tests;

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use nautilus_common::{live::runner::replace_data_event_sender, testing::wait_until_async};
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        enums::AggressorSide,
        identifiers::InstrumentId,
        types::{Price, Quantity},
    };
    use nautilus_network::websocket::TransportBackend;
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        client_logging,
        common::{
            consts::DERIVE_CLIENT_ID, enums::DeriveEnvironment, parse::parse_derive_instrument_any,
            urls,
        },
        http::models::DeriveInstrument,
        websocket::{DeriveWsFrame, WsSubscriptionPayload, parse_orderbook_msg, parse_ticker_msg},
    };

    fn data_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
    }

    fn load_json(filename: &str) -> Value {
        let content = std::fs::read_to_string(data_path().join(filename))
            .unwrap_or_else(|_| panic!("failed to read {filename}"));
        serde_json::from_str(&content).expect("invalid json")
    }

    #[tokio::test]
    async fn test_instrument_refresh_caches_new_timestamp_without_republishing() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let client =
            DeriveDataClient::new(*DERIVE_CLIENT_ID, DeriveDataClientConfig::default()).unwrap();
        let original = perp_instrument();
        let id = original.id();
        client.instruments.insert(id, original);
        let mut definition = load_json("perps/instrument_eth.json");
        definition["perp_details"]["funding_rate"] = json!("0.01");
        definition["perp_details"]["aggregate_funding"] = json!("0.02");
        let refreshed = parse_derive_instrument_any(
            &serde_json::from_value(definition).unwrap(),
            UnixNanos::from(2),
        )
        .unwrap()
        .unwrap();

        cache_instruments(
            vec![refreshed],
            &client.instruments,
            &client.data_sender,
            &client.cancellation_token,
            &client.subscription_lock,
            false,
        );

        let cached = client.instruments.get_cloned(&id).unwrap();
        assert_eq!(cached.ts_init(), UnixNanos::from(2));
        assert_eq!(
            cached.info().unwrap().get("perp_details").unwrap()["aggregate_funding"],
            json!("0.02"),
        );
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    #[case::stop("stop")]
    #[case::reset("reset")]
    #[case::dispose("dispose")]
    #[tokio::test]
    async fn test_cache_instruments_rejects_completion_after_shutdown(#[case] shutdown: &str) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let mut client =
            DeriveDataClient::new(*DERIVE_CLIENT_ID, DeriveDataClientConfig::default()).unwrap();
        let original = perp_instrument();
        let instrument_id = original.id();
        client.instruments.insert(instrument_id, original.clone());
        let mut definition: DeriveInstrument =
            serde_json::from_value(load_json("perps/instrument_eth.json")).unwrap();
        definition.amount_step = dec!(0.007);
        let refreshed = parse_derive_instrument_any(&definition, UnixNanos::from(751))
            .unwrap()
            .unwrap();
        let cancellation = client.cancellation_token.clone();
        match shutdown {
            "stop" => client.stop().unwrap(),
            "reset" => client.reset().unwrap(),
            "dispose" => client.dispose().unwrap(),
            _ => unreachable!(),
        }

        cache_instruments(
            vec![refreshed],
            &client.instruments,
            &client.data_sender,
            &cancellation,
            &client.subscription_lock,
            false,
        );

        let expected = (shutdown != "reset").then_some(original);
        assert_eq!(client.instruments.get_cloned(&instrument_id), expected);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_data_task_log_omits_provider_error() {
        let _capture = client_logging::capture_logs().await;
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let client =
            DeriveDataClient::new(*DERIVE_CLIENT_ID, DeriveDataClientConfig::default()).unwrap();
        client.spawn_task("Synthetic subscription", async {
            anyhow::bail!("SYN-secret-provider-error")
        });

        wait_until_async(
            || async {
                client_logging::messages().iter().any(|(level, message)| {
                    *level == log::Level::Warn && message == "Synthetic subscription failed"
                })
            },
            Duration::from_secs(2),
        )
        .await;

        client.join_pending_tasks().await.unwrap();
        let messages = client_logging::messages();
        assert!(messages.contains(&(
            log::Level::Warn,
            "Synthetic subscription failed".to_string()
        )));
        assert!(
            !messages
                .iter()
                .any(|(_, message)| message.contains("SYN-secret"))
        );
    }

    #[tokio::test]
    async fn test_session_failure_log_omits_provider_reason() {
        let _capture = client_logging::capture_logs().await;
        let (ctx, _receiver) = make_ctx(None);
        DeriveDataClient::handle_ws_message(
            DeriveWsMessage::SessionRecoveryFailed("SYN-secret-provider-reason".to_string()),
            &ctx,
        );
        assert_eq!(
            client_logging::messages()
                .into_iter()
                .filter(|(_, message)| {
                    message.starts_with("Derive WebSocket session recovery failed")
                })
                .collect::<Vec<_>>(),
            vec![(
                log::Level::Error,
                "Derive WebSocket session recovery failed".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn test_public_stream_closure_marks_disconnected() {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let client =
            DeriveDataClient::new(*DERIVE_CLIENT_ID, DeriveDataClientConfig::default()).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.session_established.store(true, Ordering::Release);
        client.spawn_stream_task(rx).unwrap();
        assert!(client.is_connected());
        drop(tx);
        client.session_tasks.begin_shutdown();
        client
            .session_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(1))
            .await
            .unwrap();
        assert!(!client.is_connected());
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    fn test_truncated_payload_snippet_short_payload_is_unchanged() {
        let short = json!({"ok": true}).to_string();
        assert_eq!(truncated_payload_snippet(&short), r#"{"ok":true}"#);
    }

    #[rstest]
    fn test_truncated_payload_snippet_truncates_long_ascii_payload() {
        let big = json!({"msg": "x".repeat(1024)}).to_string();
        assert_eq!(
            truncated_payload_snippet(&big),
            format!("{}...(truncated)", &big[..512]),
        );
    }

    #[rstest]
    fn test_truncated_payload_snippet_handles_multibyte_at_boundary() {
        // Construct a payload where MAX_LEN (512) lands *inside* a UTF-8
        // codepoint. `{"a":"x` is 7 bytes (odd-aligned), each 'e' with acute
        // accent (U+00E9) is 2 bytes, and 7 + 252*2 = 511, so byte 512 falls
        // inside the 253rd accented char. Under the old fixed-byte slice
        // `&raw[..512]` would panic with "byte index 512 is not a char
        // boundary"; with the backoff it must return a valid `String`
        // strictly shorter than 512 bytes for the body.
        let value: String = format!("x{}", "\u{00E9}".repeat(1024));
        let big = json!({"a": value});
        let raw = big.to_string();
        assert!(
            !raw.is_char_boundary(512),
            "test premise: 512 must be mid-codepoint",
        );

        assert_eq!(
            truncated_payload_snippet(&raw),
            format!("{}...(truncated)", &raw[..511]),
        );
    }

    fn subscription_payload(channel: &str, data: &Value) -> WsSubscriptionPayload {
        let frame = json!({
            "jsonrpc": "2.0",
            "method": "subscription",
            "params": {
                "channel": channel,
                "data": data
            }
        });

        match DeriveWsFrame::parse(&frame.to_string()).unwrap() {
            DeriveWsFrame::Subscription(payload) => payload,
            other => panic!("expected subscription frame, was {other:?}"),
        }
    }

    fn make_ctx(
        instrument: Option<InstrumentAny>,
    ) -> (
        WsMessageContext,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        let (data_sender, data_rx) = tokio::sync::mpsc::unbounded_channel();
        let instruments = Arc::new(AtomicMap::new());
        if let Some(instrument) = instrument {
            cache_instrument(&instruments, &instrument);
        }

        (
            WsMessageContext {
                clock: get_atomic_clock_realtime(),
                data_sender: data_sender.into(),
                instruments,
                active_book_delta_channels: Arc::new(AtomicMap::new()),
                active_book_depth_channels: Arc::new(AtomicMap::new()),
                active_ticker_channels: Arc::new(AtomicMap::new()),
                active_quote_subs: Arc::new(AtomicSet::new()),
                active_trade_subs: Arc::new(AtomicSet::new()),
                active_mark_subs: Arc::new(AtomicSet::new()),
                active_index_subs: Arc::new(AtomicSet::new()),
                active_funding_subs: Arc::new(AtomicSet::new()),
                active_greeks_subs: Arc::new(AtomicSet::new()),
                subscription_lock: Arc::new(Mutex::new(())),
                book_sync: {
                    let tracker = BookSyncTracker::default();
                    let id = InstrumentId::from("ETH-PERP.DERIVE");
                    tracker.record_subscription("orderbook.ETH-PERP.1.10", id);
                    tracker
                        .write("orderbook.ETH-PERP.1.10")
                        .unwrap()
                        .gate
                        .open();
                    tracker
                },
                quote_cache: Arc::new(Mutex::new(QuoteCache::new())),
                trades_emitted: Arc::new(Mutex::new(FifoCache::new())),
            },
            data_rx,
        )
    }

    fn perp_instrument() -> InstrumentAny {
        parse_derive_instrument_any(&perp_definition("ETH-PERP", "ETH"), UnixNanos::from(1))
            .unwrap()
            .unwrap()
    }

    fn btc_perp_instrument() -> InstrumentAny {
        parse_derive_instrument_any(&perp_definition("BTC-PERP", "BTC"), UnixNanos::from(1))
            .unwrap()
            .unwrap()
    }

    fn perp_definition(name: &str, currency: &str) -> DeriveInstrument {
        let mut value = load_json("perps/instrument_eth.json");
        value["base_currency"] = json!(currency);
        value["instrument_name"] = json!(name);
        value["perp_details"]["index"] = json!(format!("{currency}-USD"));

        serde_json::from_value(value).unwrap()
    }

    fn option_instrument() -> InstrumentAny {
        let definition: DeriveInstrument =
            serde_json::from_value(load_json("options/instrument_eth.json")).unwrap();
        parse_derive_instrument_any(&definition, UnixNanos::from(1))
            .unwrap()
            .unwrap()
    }

    fn spot_instrument() -> InstrumentAny {
        let definition: DeriveInstrument =
            serde_json::from_value(load_json("spot/instrument_eth.json")).unwrap();
        parse_derive_instrument_any(&definition, UnixNanos::from(1))
            .unwrap()
            .unwrap()
    }

    fn ticker_json(timestamp: i64) -> Value {
        let mut value = load_json("perps/ws_ticker_eth.json");
        value["timestamp"] = json!(timestamp);
        value
    }

    fn option_ticker_json(timestamp: i64) -> Value {
        let mut value = load_json("options/http_ticker_eth_snapshot.json");
        value["timestamp"] = json!(timestamp);
        value
    }

    fn spot_ticker_slim_json() -> Value {
        load_json("spot/ws_ticker_slim_eth.json")
    }

    fn orderbook_json() -> Value {
        load_json("perps/ws_orderbook_eth.json")
    }

    fn trade_json(instrument_name: &str, trade_id: &str) -> Value {
        let mut value = load_json("perps/ws_trade_eth.json");
        value["instrument_name"] = json!(instrument_name);
        value["trade_id"] = json!(trade_id);
        value
    }

    #[rstest]
    fn test_handle_ticker_subscription_emits_quote_with_instrument_precision() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        ctx.active_ticker_channels
            .insert(instrument_id, "ticker_slim.ETH-PERP.1000".to_string());
        ctx.active_quote_subs.insert(instrument_id);
        let payload = subscription_payload(
            "ticker_slim.ETH-PERP.1000",
            &json!({
                "timestamp": 1_700_000_000_010_i64,
                "instrument_ticker": ticker_json(1_700_000_000_000)
            }),
        );

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        match rx.try_recv().unwrap() {
            DataEvent::Data(Data::Quote(quote)) => {
                assert_eq!(quote.instrument_id, instrument_id);
                assert_eq!(quote.bid_price, Price::from("3500.00"));
                assert_eq!(quote.ask_price, Price::from("3501.00"));
                assert_eq!(quote.bid_size, Quantity::from("1.000"));
                assert_eq!(quote.ask_size, Quantity::from("2.000"));
                assert_eq!(quote.bid_price.precision, 2);
                assert_eq!(quote.bid_size.precision, 3);
            }
            other => panic!("expected quote data event, was {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_ticker_partial_quote_without_cache_emits_no_quote() {
        let instrument = spot_instrument();
        let instrument_id = instrument.id();
        let channel = "ticker_slim.ETH-USDC.1000";
        let (ctx, mut rx) = make_ctx(Some(instrument));
        install_ticker(&ctx, instrument_id, channel);
        ctx.active_quote_subs.insert(instrument_id);
        let payload = subscription_payload(channel, &spot_ticker_slim_json());

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_handle_ticker_empty_side_clears_cached_quote() {
        let instrument = spot_instrument();
        let instrument_id = instrument.id();
        let channel = "ticker_slim.ETH-USDC.1000";
        let (ctx, mut rx) = make_ctx(Some(instrument));

        let cached_quote = QuoteTick::new(
            instrument_id,
            Price::from("0.1"),
            Price::from("0.3"),
            Quantity::from("10.00"),
            Quantity::from("20.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        ctx.quote_cache.lock().insert(instrument_id, cached_quote);
        install_ticker(&ctx, instrument_id, channel);
        ctx.active_quote_subs.insert(instrument_id);
        let payload = subscription_payload(channel, &spot_ticker_slim_json());

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        assert!(rx.try_recv().is_err());
        assert_eq!(ctx.quote_cache.lock().get(&instrument_id), None);
    }

    #[rstest]
    #[case::bid_price("0", "0.4", "45", "67")]
    #[case::bid_size("0.2", "0.4", "0", "67")]
    #[case::ask_price("0.2", "0", "45", "67")]
    #[case::ask_size("0.2", "0.4", "45", "0")]
    #[case::both_empty("0", "0", "0", "0")]
    fn test_process_ticker_empty_sides_and_recovery(
        #[case] bid_price: &str,
        #[case] ask_price: &str,
        #[case] bid_size: &str,
        #[case] ask_size: &str,
        #[values(false, true)] populated: bool,
        #[values(false, true)] slim: bool,
    ) {
        let (instrument, channel, mut data) = if slim {
            (
                spot_instrument(),
                "ticker_slim.ETH-USDC.1000",
                spot_ticker_slim_json(),
            )
        } else {
            (perp_instrument(), "ticker.ETH-PERP.1000", ticker_json(1234))
        };

        let instrument_id = instrument.id();
        let mut quote_cache = QuoteCache::new();
        let ts_init = UnixNanos::from(9_876_543_210);

        let expected = QuoteTick::new(
            instrument_id,
            Price::from_decimal_dp(dec!(0.2), instrument.price_precision()).unwrap(),
            Price::from_decimal_dp(dec!(0.4), instrument.price_precision()).unwrap(),
            Quantity::from_decimal_dp(dec!(45), instrument.size_precision()).unwrap(),
            Quantity::from_decimal_dp(dec!(67), instrument.size_precision()).unwrap(),
            UnixNanos::from(1_238_000_000),
            ts_init,
        );

        let unrelated_quote = QuoteTick {
            instrument_id: InstrumentId::from("BTC-PERP.DERIVE"),
            ..expected
        };

        quote_cache.insert(unrelated_quote.instrument_id, unrelated_quote);
        if populated {
            quote_cache.insert(instrument_id, expected);
        }

        let keys = if slim {
            ["b", "a", "B", "A"]
        } else {
            [
                "best_bid_price",
                "best_ask_price",
                "best_bid_amount",
                "best_ask_amount",
            ]
        };

        for (values, timestamp, expected_result) in [
            ([bid_price, ask_price, bid_size, ask_size], 1235, None),
            (["0.6", "0", "89", "0"], 1236, None),
            (["0", "0.8", "0", "91"], 1237, None),
            (["0.2", "0.4", "45", "67"], 1238, Some(expected)),
        ] {
            data["timestamp"] = json!(timestamp);
            let snapshot = if slim {
                &mut data["instrument_ticker"]
            } else {
                &mut data
            };

            for (key, value) in keys.into_iter().zip(values) {
                snapshot[key] = json!(value);
            }

            let payload = subscription_payload(channel, &data);
            let msg = parse_ticker_msg(&payload).unwrap();
            let result = process_ticker_quote(
                &msg,
                instrument.price_precision(),
                instrument.size_precision(),
                ts_init,
                &mut quote_cache,
            )
            .unwrap();

            assert_eq!(result, expected_result);
            assert_eq!(quote_cache.get(&instrument_id), expected_result.as_ref());
            assert_eq!(
                quote_cache.get(&unrelated_quote.instrument_id),
                Some(&unrelated_quote)
            );
        }
    }

    #[rstest]
    #[case::testnet_spot(DeriveEnvironment::Testnet, "ETH-USDC")]
    #[case::testnet_perp(DeriveEnvironment::Testnet, "ETH-PERP")]
    #[case::mainnet_spot(DeriveEnvironment::Mainnet, "ETH-USDC")]
    #[case::mainnet_perp(DeriveEnvironment::Mainnet, "ETH-PERP")]
    #[tokio::test]
    #[ignore = "requires Derive public network access; mainnet requires an isolated NZ route"]
    async fn test_live_ticker_complete_snapshots(
        #[case] environment: DeriveEnvironment,
        #[case] instrument_name: &str,
    ) {
        let http =
            DeriveHttpClient::new(urls::rest_url(environment), Some(15), None, None).unwrap();
        let definition = http.get_instrument(instrument_name).await.unwrap();
        let instrument = parse_derive_instrument_any(&definition, UnixNanos::from(1))
            .unwrap()
            .unwrap();
        let instrument_id = instrument.id();
        let mut ws_client =
            DeriveWebSocketClient::new(None, environment, TransportBackend::default(), None);
        ws_client.connect().await.unwrap();
        let mut events = ws_client.take_event_receiver().unwrap();
        let validation = async {
            ws_client
                .subscribe_ticker(instrument_name, "1000")
                .await
                .unwrap();
            let mut quote_cache = QuoteCache::new();

            let seed = QuoteTick::new(
                instrument_id,
                Price::from("0.1"),
                Price::from("0.3"),
                Quantity::from("10.00"),
                Quantity::from("20.00"),
                UnixNanos::from(1),
                UnixNanos::from(1),
            );

            quote_cache.insert(instrument_id, seed);
            let mut published = 0;
            let mut suppressed = 0;

            for _ in 0..3 {
                let payload = loop {
                    if let DeriveWsMessage::Subscription(payload) = events.recv().await.unwrap() {
                        break payload;
                    }
                };

                let msg = parse_ticker_msg(&payload).unwrap();
                let ts_init = UnixNanos::from(9_876_543_210);
                let expected = parse_ticker_quote(
                    &msg,
                    instrument.price_precision(),
                    instrument.size_precision(),
                    ts_init,
                )
                .unwrap();
                let result = process_ticker_quote(
                    &msg,
                    instrument.price_precision(),
                    instrument.size_precision(),
                    ts_init,
                    &mut quote_cache,
                )
                .unwrap();

                if expected.bid_price.is_zero()
                    || expected.ask_price.is_zero()
                    || expected.bid_size.is_zero()
                    || expected.ask_size.is_zero()
                {
                    assert_eq!(result, None);
                    assert_eq!(quote_cache.get(&instrument_id), None);
                    suppressed += 1;
                } else {
                    assert_eq!(result, Some(expected));
                    assert_eq!(quote_cache.get(&instrument_id), Some(&expected));
                    assert_eq!(expected.instrument_id, instrument_id);
                    assert_eq!(
                        expected.ts_event,
                        UnixNanos::from(msg.data.timestamp() as u64 * 1_000_000)
                    );
                    assert_eq!(expected.ts_init, ts_init);
                    published += 1;
                }
            }

            ws_client
                .unsubscribe_ticker(instrument_name, "1000")
                .await
                .unwrap();
            (published, suppressed)
        };

        let result = tokio::time::timeout(Duration::from_secs(30), validation).await;
        tokio::time::timeout(Duration::from_secs(5), ws_client.disconnect())
            .await
            .expect("ticker validation shutdown exceeds five seconds")
            .unwrap();
        let (published, suppressed) = result.expect("ticker validation exceeds 30 seconds");
        println!(
            "Derive {environment:?} {instrument_name}: {published} complete quotes, {suppressed} empty snapshots suppressed; unsubscribed and disconnected"
        );
    }

    #[rstest]
    fn test_handle_reconnected_clears_quote_cache() {
        let instrument = spot_instrument();
        let instrument_id = instrument.id();
        let channel = "ticker_slim.ETH-USDC.1000";
        let (ctx, mut rx) = make_ctx(Some(instrument));

        let cached_quote = QuoteTick::new(
            instrument_id,
            Price::from("0.1"),
            Price::from("0.3"),
            Quantity::from("10.00"),
            Quantity::from("20.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        ctx.quote_cache.lock().insert(instrument_id, cached_quote);
        install_ticker(&ctx, instrument_id, channel);
        ctx.active_quote_subs.insert(instrument_id);

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Reconnected, &ctx);

        assert_eq!(ctx.quote_cache.lock().get(&instrument_id), None);

        let payload = subscription_payload(channel, &spot_ticker_slim_json());
        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_session_recovery_failure_marks_client_disconnected() {
        let _capture = client_logging::capture_logs().await;
        let (data_tx, _data_rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(data_tx);

        let config = DeriveDataClientConfig {
            environment: DeriveEnvironment::Mainnet,
            ..Default::default()
        };

        let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();
        let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();
        client.session_established.store(true, Ordering::Release);
        client.spawn_stream_task(ws_rx).unwrap();

        ws_tx
            .send(DeriveWsMessage::SessionRecoveryFailed(
                "subscription replay failed".to_string(),
            ))
            .unwrap();
        wait_until_async(|| async { !client.is_connected() }, Duration::from_secs(2)).await;

        assert!(!client.is_connected());

        client.cancellation_token.cancel();
        client.join_session_tasks().await.unwrap();
    }

    #[rstest]
    fn test_handle_orderbook_subscription_emits_snapshot_deltas() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        ctx.active_book_delta_channels
            .insert(instrument_id, "orderbook.ETH-PERP.1.10".to_string());
        let payload = subscription_payload("orderbook.ETH-PERP.1.10", &orderbook_json());

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        match rx.try_recv().unwrap() {
            DataEvent::Data(Data::BookDeltas(deltas)) => {
                assert_eq!(deltas.instrument_id, instrument_id);
                assert_eq!(deltas.deltas.len(), 3);
                assert_eq!(deltas.deltas[1].order.price, Price::from("3500.00"));
                assert_eq!(deltas.deltas[1].order.size, Quantity::from("1.000"));
                assert_eq!(deltas.deltas[2].order.price, Price::from("3501.00"));
                assert_eq!(deltas.deltas[2].order.size, Quantity::from("2.000"));
            }
            other => panic!("expected deltas data event, was {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_orderbook_subscription_emits_for_depth_subscription() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        ctx.active_book_depth_channels
            .insert(instrument_id, "orderbook.ETH-PERP.1.10".to_string());
        let payload = subscription_payload("orderbook.ETH-PERP.1.10", &orderbook_json());

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        match rx.try_recv().unwrap() {
            DataEvent::Data(Data::BookDepth(depth)) => {
                assert_eq!(depth.instrument_id, instrument_id);
                assert_eq!(depth.bids[0].price, Price::from("3500.00"));
                assert_eq!(depth.bids[0].size, Quantity::from("1.000"));
                assert_eq!(depth.asks[0].price, Price::from("3501.00"));
                assert_eq!(depth.asks[0].size, Quantity::from("2.000"));
            }
            other => panic!("expected depth data event, was {other:?}"),
        }
    }

    #[rstest]
    #[case::null_price(0, Value::Null)]
    #[case::empty_price(0, json!(""))]
    #[case::null_amount(1, Value::Null)]
    #[case::empty_amount(1, json!(""))]
    fn test_orderbook_missing_numeric_values_preserve_recovery_and_watermark(
        #[case] field: usize,
        #[case] value: Value,
        #[values("bids", "asks")] side: &str,
        #[values(false, true)] depth: bool,
    ) {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        let channel = "orderbook.ETH-PERP.1.10";

        let channels = if depth {
            &ctx.active_book_depth_channels
        } else {
            &ctx.active_book_delta_channels
        };

        channels.insert(instrument_id, channel.to_string());

        let assert_snapshot = |event, msg: &DeriveOrderbookMsg| match event {
            DataEvent::Data(Data::BookDeltas(deltas)) if !depth => {
                let expected =
                    parse_orderbook_deltas(msg, price_precision, size_precision, deltas.ts_init)
                        .unwrap();
                assert_eq!(*deltas, expected);
            }
            DataEvent::Data(Data::BookDepth(snapshot)) if depth => {
                let expected =
                    parse_orderbook_depth(msg, price_precision, size_precision, snapshot.ts_init)
                        .unwrap();
                assert_eq!(*snapshot, expected);
            }
            other => panic!("expected book data event, was {other:?}"),
        };

        let initial = orderbook_json();
        let timestamp = initial["timestamp"].as_i64().unwrap();
        let write = ctx.book_sync.write(channel).unwrap();
        let payload = subscription_payload(channel, &initial);
        let msg = parse_orderbook_msg(&payload).unwrap();
        DeriveDataClient::handle_ws_message(
            DeriveWsMessage::BookSubscription {
                payload,
                generation: write.generation.clone(),
            },
            &ctx,
        );

        assert_snapshot(rx.try_recv().unwrap(), &msg);

        let mut malformed = initial.clone();
        malformed["timestamp"] = json!(timestamp + 2);
        malformed[side][0][field] = value;
        let payload = subscription_payload(channel, &malformed);
        DeriveDataClient::handle_ws_message(
            DeriveWsMessage::BookSubscription {
                payload,
                generation: write.generation,
            },
            &ctx,
        );

        assert!(rx.try_recv().is_err());
        let recoveries = ctx.book_sync.recoveries(Duration::ZERO, Instant::now());
        assert_eq!(recoveries.len(), 1);
        let recovery = &recoveries[0].2;
        let write = ctx
            .book_sync
            .begin_recovery_write(channel, recovery, recovery.gate.clone())
            .unwrap();
        write.gate.open();
        let payload = subscription_payload(channel, &malformed);
        DeriveDataClient::handle_ws_message(
            DeriveWsMessage::BookSubscription {
                payload,
                generation: write.generation.clone(),
            },
            &ctx,
        );

        assert!(rx.try_recv().is_err());
        assert!(recovery.is_running());
        assert!(!recovery.is_accepted());

        let mut valid = initial;
        valid["timestamp"] = json!(timestamp + 1);
        let payload = subscription_payload(channel, &valid);
        let msg = parse_orderbook_msg(&payload).unwrap();
        DeriveDataClient::handle_ws_message(
            DeriveWsMessage::BookSubscription {
                payload,
                generation: write.generation,
            },
            &ctx,
        );

        assert_snapshot(rx.try_recv().unwrap(), &msg);
        assert!(recovery.is_accepted());
        assert!(!recovery.is_running());
        assert!(rx.try_recv().is_err());
        assert!(
            ctx.book_sync
                .recoveries(Duration::ZERO, Instant::now())
                .is_empty()
        );
    }

    #[rstest]
    fn test_orderbook_frame_ignored_for_inactive_channel() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        ctx.active_book_delta_channels
            .insert(instrument_id, "orderbook.ETH-PERP.1.20".to_string());
        let payload = subscription_payload("orderbook.ETH-PERP.1.10", &orderbook_json());

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_handle_trades_subscription_filters_and_emits_active_instrument() {
        let instrument = perp_instrument();
        let other = btc_perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        cache_instrument(&ctx.instruments, &other);
        ctx.active_trade_subs.insert(instrument_id);
        let payload = subscription_payload(
            "trades.perp.ETH",
            &json!([
                trade_json("ETH-PERP", "trade-1"),
                trade_json("BTC-PERP", "trade-2")
            ]),
        );

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        match rx.try_recv().unwrap() {
            DataEvent::Data(Data::Trade(trade)) => {
                assert_eq!(trade.instrument_id, instrument_id);
                assert_eq!(trade.trade_id.to_string(), "trade-1");
                assert_eq!(trade.price, Price::from("3500.00"));
                assert_eq!(trade.size, Quantity::from("1.000"));
            }
            other => panic!("expected trade data event, was {other:?}"),
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_public_trade_replay_after_failed_delivery() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (mut ctx, rx) = make_ctx(Some(instrument));
        ctx.clock = Box::leak(Box::new(AtomicTime::new(false, UnixNanos::from(42))));
        ctx.active_trade_subs.insert(instrument_id);
        drop(rx);
        let payload = subscription_payload(
            "trades.perp.ETH",
            &json!([trade_json("ETH-PERP", "delivery-replay")]),
        );
        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload.clone()), &ctx);
        let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.data_sender = sender.into();

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload.clone()), &ctx);
        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        let DataEvent::Data(Data::Trade(trade)) =
            rx.try_recv().expect("undelivered trade must replay")
        else {
            panic!("expected trade data event");
        };

        assert_eq!(trade.instrument_id, instrument_id);
        assert_eq!(trade.trade_id, TradeId::from("delivery-replay"));
        assert_eq!(trade.price, Price::from("3500.00"));
        assert_eq!(trade.size, Quantity::from("1.000"));
        assert_eq!(trade.aggressor_side, AggressorSide::Buy);
        assert_eq!(trade.ts_event, UnixNanos::from(1_700_000_000_001_000_000));
        assert_eq!(trade.ts_init, UnixNanos::from(42));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_public_trades_continue_after_invalid_id() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        ctx.active_trade_subs.insert(instrument_id);
        let payload = subscription_payload(
            "trades.perp.ETH",
            &json!([
                trade_json("ETH-PERP", "1234567890123456789012345678901234567"),
                trade_json("ETH-PERP", "valid-first")
            ]),
        );

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);
        let first_event = rx
            .try_recv()
            .expect("valid row in the same frame must emit");
        assert!(rx.try_recv().is_err());
        let payload = subscription_payload(
            "trades.perp.ETH",
            &json!([
                trade_json("ETH-PERP", "valid-first"),
                trade_json("ETH-PERP", "valid-next")
            ]),
        );
        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        for (event, expected_id) in [
            (first_event, "valid-first"),
            (rx.try_recv().unwrap(), "valid-next"),
        ] {
            let DataEvent::Data(Data::Trade(trade)) = event else {
                panic!("expected trade data event");
            };

            assert_eq!(trade.instrument_id, instrument_id);
            assert_eq!(trade.trade_id.to_string(), expected_id);
            assert_eq!(trade.price, Price::from("3500.00"));
            assert_eq!(trade.size, Quantity::from("1.000"));
            assert_eq!(trade.aggressor_side, AggressorSide::Buy);
            assert_eq!(trade.ts_event, UnixNanos::from(1_700_000_000_001_000_000));
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case("perps/http_public_trades_result_eth_paired_maker_first.json")]
    #[case("perps/http_public_trades_result_eth_paired_taker_first.json")]
    fn test_v3_public_paired_rows_deduplicate_across_frames(#[case] filename: &str) {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        ctx.active_trade_subs.insert(instrument_id);
        let rows = load_json(filename)["trades"].as_array().unwrap().clone();
        for row in &rows {
            let payload = subscription_payload("trades.perp.ETH", &json!([row]));
            DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);
        }

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Reconnected, &ctx);
        let payload = subscription_payload("trades.perp.ETH", &json!(rows));
        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        match rx.try_recv().unwrap() {
            DataEvent::Data(Data::Trade(trade)) => {
                assert_eq!(trade.instrument_id, instrument_id);
                assert_eq!(trade.aggressor_side, AggressorSide::Buy);
                assert_eq!(trade.trade_id, TradeId::new("pub-pair-1"));
                assert_eq!(trade.price, Price::from("3500.00"));
                assert_eq!(trade.size, Quantity::from("0.250"));
                assert_eq!(trade.ts_event, UnixNanos::from(1_700_000_000_000_000_000));
            }
            other => panic!("expected trade data event, was {other:?}"),
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_handle_subscription_without_cached_instrument_emits_no_event() {
        let (ctx, mut rx) = make_ctx(None);
        let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
        ctx.active_ticker_channels
            .insert(instrument_id, "ticker_slim.ETH-PERP.1000".to_string());
        ctx.active_quote_subs.insert(instrument_id);
        let payload =
            subscription_payload("ticker_slim.ETH-PERP.1000", &ticker_json(1_700_000_000_000));

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ticker_frame_ignored_without_quote_subscription() {
        let instrument = perp_instrument();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        let payload =
            subscription_payload("ticker_slim.ETH-PERP.1000", &ticker_json(1_700_000_000_000));

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ticker_frame_ignored_for_inactive_channel() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        ctx.active_ticker_channels
            .insert(instrument_id, "ticker_slim.ETH-PERP.100".to_string());
        ctx.active_quote_subs.insert(instrument_id);
        let payload =
            subscription_payload("ticker_slim.ETH-PERP.1000", &ticker_json(1_700_000_000_000));

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_trade_channel_uses_instrument_type_and_currency() {
        let instrument = perp_instrument();

        assert_eq!(trade_channel(&instrument).unwrap(), "trades.perp.ETH");
    }

    #[rstest]
    fn test_trade_channel_uses_erc20_for_spot() {
        let instrument = spot_instrument();

        assert_eq!(
            derive_instrument_type(&instrument).unwrap(),
            DeriveInstrumentType::Erc20
        );
        assert_eq!(trade_channel(&instrument).unwrap(), "trades.erc20.ETH");
    }

    #[rstest]
    fn test_param_defaults_match_derive_public_channels() {
        assert_eq!(orderbook_group(&None).unwrap(), DEFAULT_ORDERBOOK_GROUP);
        assert_eq!(
            orderbook_depth(None, &None).unwrap(),
            DEFAULT_ORDERBOOK_DEPTH
        );
        assert_eq!(ticker_interval(&None).unwrap(), DEFAULT_TICKER_INTERVAL);
    }

    #[rstest]
    fn test_orderbook_channel_parts_splits_from_right() {
        assert_eq!(
            orderbook_channel_parts("orderbook.ETH.TEST-PERP.10.100").unwrap(),
            (
                "ETH.TEST-PERP".to_string(),
                "10".to_string(),
                "100".to_string()
            )
        );
    }

    #[rstest]
    fn test_ticker_channel_parts_splits_from_right() {
        assert_eq!(
            ticker_channel_parts("ticker_slim.ETH.TEST-PERP.1000").unwrap(),
            ("ETH.TEST-PERP".to_string(), "1000".to_string())
        );
    }

    #[rstest]
    fn test_ticker_channel_parts_accepts_legacy_ticker_channel() {
        assert_eq!(
            ticker_channel_parts("ticker.ETH.TEST-PERP.1000").unwrap(),
            ("ETH.TEST-PERP".to_string(), "1000".to_string())
        );
    }

    #[rstest]
    fn test_stale_generation_rollback_preserves_resubscription() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(tx);

        let client = DeriveDataClient::new(
            *DERIVE_CLIENT_ID,
            DeriveDataClientConfig {
                environment: DeriveEnvironment::Mainnet,
                ..Default::default()
            },
        )
        .unwrap();

        let lifecycle = client.subscription_lifecycle();
        let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

        let owner = ChannelOwner::Ticker {
            instrument_id,
            feed: TickerFeed::Quote,
        };

        let channel = "ticker_slim.ETH-PERP.1000".to_string();

        let first_generation = lifecycle.activate(owner, Some(&channel)).unwrap();
        lifecycle.remove(owner).unwrap();
        let second_generation = lifecycle.activate(owner, Some(&channel)).unwrap();

        assert!(!lifecycle.rollback(owner, first_generation));
        assert!(lifecycle.is_current_channel(owner, second_generation, &channel));
        assert!(client.active_quote_subs.contains(&instrument_id));
        assert!(channel_is_active(
            &client.active_ticker_channels,
            instrument_id,
            &channel,
        ));
    }

    #[rstest]
    fn test_subscription_registry_clear_does_not_reuse_generation() {
        let registry = ChannelSubscriptionRegistry::default();
        let owner = ChannelOwner::Trades(InstrumentId::from("ETH-20260627-3500-C.DERIVE"));
        let first_generation = registry.state.lock().activate(owner, None).unwrap();

        registry.clear();
        let second_generation = registry.state.lock().activate(owner, None).unwrap();

        assert!(second_generation > first_generation);
    }

    #[rstest]
    fn test_subscription_registry_clear_preserves_inflight_transition() {
        let registry = ChannelSubscriptionRegistry::default();
        let first = registry.transition("ticker_slim.ETH-PERP.1000");

        registry.clear();
        let second = registry.transition("ticker_slim.ETH-PERP.1000");

        assert!(Arc::ptr_eq(&first, &second));
    }

    #[rstest]
    fn test_subscription_transition_registry_collects_inactive_channels() {
        let registry = ChannelSubscriptionRegistry::default();
        let live = registry.transition("ticker_slim.ETH-PERP.1000");
        for index in 0..TRANSITION_GC_THRESHOLD + 16 {
            drop(registry.transition(&format!("ticker_slim.ETH-OPTION-{index}.1000")));
        }

        let same_live = registry.transition("ticker_slim.ETH-PERP.1000");

        assert!(Arc::ptr_eq(&live, &same_live));
        assert!(registry.transitions.len() < TRANSITION_GC_THRESHOLD);
    }

    #[rstest]
    fn test_ambiguous_cleanup_retains_survivor_for_reconnect() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(tx);

        let client = DeriveDataClient::new(
            *DERIVE_CLIENT_ID,
            DeriveDataClientConfig {
                environment: DeriveEnvironment::Mainnet,
                ..Default::default()
            },
        )
        .unwrap();

        let lifecycle = client.subscription_lifecycle();
        let instrument_id = InstrumentId::from("ETH-20260627-3600-C.DERIVE");
        let owner = ChannelOwner::Trades(instrument_id);
        lifecycle.activate(owner, Some("trades.option.ETH"));

        let error = DeriveWsError::Timeout {
            method: "unsubscribe".to_string(),
        };

        let ws = client.ws_handle();

        let retained = retain_channel_for_reconnect(&ws, "trades.option.ETH", true, Some(&error));

        assert!(retained);
        assert!(lifecycle.is_active(owner));
        assert!(client.active_trade_subs.contains(&instrument_id));
        assert!(ws.has_subscription("trades.option.ETH"));
    }

    #[rstest]
    fn test_explicit_cleanup_rejection_preserves_surviving_channel_owner() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(tx);

        let client = DeriveDataClient::new(
            *DERIVE_CLIENT_ID,
            DeriveDataClientConfig {
                environment: DeriveEnvironment::Mainnet,
                ..Default::default()
            },
        )
        .unwrap();

        let lifecycle = client.subscription_lifecycle();
        let instrument_id = InstrumentId::from("ETH-20260627-3600-C.DERIVE");
        let owner = ChannelOwner::Trades(instrument_id);
        lifecycle.activate(owner, Some("trades.option.ETH"));

        let error = DeriveWsError::JsonRpc {
            code: -32603,
            message: "not subscribed".to_string(),
            data: None,
        };

        let ws = client.ws_handle();
        ws.remember_subscription("trades.option.ETH");

        let retained = retain_channel_for_reconnect(&ws, "trades.option.ETH", true, Some(&error));

        assert!(!retained);
        assert!(lifecycle.is_active(owner));
        assert!(client.active_trade_subs.contains(&instrument_id));
        assert!(!ws.has_subscription("trades.option.ETH"));
    }

    #[rstest]
    fn test_ambiguous_cleanup_without_survivor_is_not_replayed() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(tx);

        let client = DeriveDataClient::new(
            *DERIVE_CLIENT_ID,
            DeriveDataClientConfig {
                environment: DeriveEnvironment::Mainnet,
                ..Default::default()
            },
        )
        .unwrap();

        let ws = client.ws_handle();
        ws.remember_subscription("trades.option.ETH");

        let error = DeriveWsError::Timeout {
            method: "unsubscribe".to_string(),
        };

        let retained = retain_channel_for_reconnect(&ws, "trades.option.ETH", false, Some(&error));

        assert!(!retained);
        assert!(!ws.has_subscription("trades.option.ETH"));
    }

    #[rstest]
    fn test_unsubscribe_quotes_prunes_cached_quote() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(tx);

        let mut client = DeriveDataClient::new(
            *DERIVE_CLIENT_ID,
            DeriveDataClientConfig {
                environment: DeriveEnvironment::Mainnet,
                ..Default::default()
            },
        )
        .unwrap();

        let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

        let owner = ChannelOwner::Ticker {
            instrument_id,
            feed: TickerFeed::Quote,
        };

        client
            .subscription_lifecycle()
            .activate(owner, Some("ticker_slim.ETH-PERP.1000"));
        client.quote_cache.lock().insert(
            instrument_id,
            QuoteTick::new(
                instrument_id,
                Price::from("3500.00"),
                Price::from("3501.00"),
                Quantity::from("1.000"),
                Quantity::from("2.000"),
                UnixNanos::from(1),
                UnixNanos::from(1),
            ),
        );

        let command = UnsubscribeQuotes::new(
            instrument_id,
            Some(*DERIVE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        client.unsubscribe_quotes(&command).unwrap();

        assert!(!client.quote_cache.lock().contains(&instrument_id));
    }

    #[rstest]
    #[tokio::test]
    async fn test_unsubscribe_trades_uses_recorded_channel_without_cached_instrument() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(tx);

        let mut client = DeriveDataClient::new(
            *DERIVE_CLIENT_ID,
            DeriveDataClientConfig {
                environment: DeriveEnvironment::Mainnet,
                ..Default::default()
            },
        )
        .unwrap();

        let instrument_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");
        let owner = ChannelOwner::Trades(instrument_id);
        let lifecycle = client.subscription_lifecycle();
        let generation = lifecycle.activate(owner, None).unwrap();
        assert!(lifecycle.attach_channel(owner, generation, "trades.option.ETH".to_string(),));

        let command = UnsubscribeTrades::new(
            instrument_id,
            Some(*DERIVE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        client.unsubscribe_trades(&command).unwrap();
        wait_until_async(
            || {
                let registry = Arc::clone(&client.channel_subscriptions);
                async move { registry.transitions.contains_key("trades.option.ETH") }
            },
            Duration::from_secs(1),
        )
        .await;

        assert!(!lifecycle.is_active(owner));
        assert!(!client.active_trade_subs.contains(&instrument_id));
    }

    #[rstest]
    fn test_attach_channel_rejects_stale_generation_and_mismatched_channel() {
        let mut state = ChannelSubscriptionState::default();
        let owner = ChannelOwner::Trades(InstrumentId::from("ETH-PERP.DERIVE"));
        let generation = state.activate(owner, None).unwrap();

        assert!(!state.attach_channel(owner, generation + 1, "trades.perp.ETH".to_string()));
        assert!(state.attach_channel(owner, generation, "trades.perp.ETH".to_string()));
        assert!(state.attach_channel(owner, generation, "trades.perp.ETH".to_string()));
        assert!(!state.attach_channel(owner, generation, "trades.option.ETH".to_string()));
    }

    fn perp_ticker_payload(instrument_id: InstrumentId) -> WsSubscriptionPayload {
        let channel = "ticker_slim.ETH-PERP.1000";
        let payload = subscription_payload(
            channel,
            &json!({
                "timestamp": 1_700_000_000_010_i64,
                "instrument_ticker": ticker_json(1_700_000_000_000)
            }),
        );
        assert_eq!(payload.channel, channel);
        let _ = instrument_id;
        payload
    }

    fn install_ticker(ctx: &WsMessageContext, instrument_id: InstrumentId, channel: &str) {
        ctx.active_ticker_channels
            .insert(instrument_id, channel.to_string());
    }

    #[rstest]
    fn test_ticker_emits_mark_price_when_mark_subscribed() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        install_ticker(&ctx, instrument_id, "ticker_slim.ETH-PERP.1000");
        ctx.active_mark_subs.insert(instrument_id);

        DeriveDataClient::handle_ws_message(
            DeriveWsMessage::Subscription(perp_ticker_payload(instrument_id)),
            &ctx,
        );

        match rx.try_recv().unwrap() {
            DataEvent::Data(Data::MarkPrice(mark)) => {
                assert_eq!(mark.instrument_id, instrument_id);
                assert_eq!(mark.value, Price::from("3500.50"));
            }
            other => panic!("expected MarkPriceUpdate, was {other:?}"),
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ticker_emits_index_price_when_index_subscribed() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        install_ticker(&ctx, instrument_id, "ticker_slim.ETH-PERP.1000");
        ctx.active_index_subs.insert(instrument_id);

        DeriveDataClient::handle_ws_message(
            DeriveWsMessage::Subscription(perp_ticker_payload(instrument_id)),
            &ctx,
        );

        match rx.try_recv().unwrap() {
            DataEvent::Data(Data::IndexPrice(index)) => {
                assert_eq!(index.instrument_id, instrument_id);
                assert_eq!(index.value, Price::from("3500.00"));
            }
            other => panic!("expected IndexPriceUpdate, was {other:?}"),
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ticker_emits_funding_rate_for_perp_when_subscribed() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        install_ticker(&ctx, instrument_id, "ticker_slim.ETH-PERP.1000");
        ctx.active_funding_subs.insert(instrument_id);

        DeriveDataClient::handle_ws_message(
            DeriveWsMessage::Subscription(perp_ticker_payload(instrument_id)),
            &ctx,
        );

        match rx.try_recv().unwrap() {
            DataEvent::Data(Data::FundingRate(update)) => {
                assert_eq!(update.instrument_id, instrument_id);
                assert_eq!(update.rate, "0.0002".parse().unwrap());
            }
            other => panic!("expected FundingRateUpdate, was {other:?}"),
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ticker_skips_funding_rate_when_not_perp() {
        let instrument = option_instrument();
        let instrument_id = instrument.id();
        let channel = format!("ticker_slim.{}.1000", instrument_id.symbol.as_str());
        let (ctx, mut rx) = make_ctx(Some(instrument));
        install_ticker(&ctx, instrument_id, &channel);
        ctx.active_funding_subs.insert(instrument_id);

        let mut option_data = option_ticker_json(1_700_000_000_000);
        option_data["instrument_name"] = json!(instrument_id.symbol.as_str());
        let payload = subscription_payload(
            &channel,
            &json!({
                "timestamp": 1_700_000_000_010_i64,
                "instrument_ticker": option_data
            }),
        );

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ticker_emits_option_greeks_when_subscribed() {
        let instrument = option_instrument();
        let instrument_id = instrument.id();
        let channel = format!("ticker_slim.{}.1000", instrument_id.symbol.as_str());
        let (ctx, mut rx) = make_ctx(Some(instrument));
        install_ticker(&ctx, instrument_id, &channel);
        ctx.active_greeks_subs.insert(instrument_id);

        let mut option_data = option_ticker_json(1_700_000_000_000);
        option_data["instrument_name"] = json!(instrument_id.symbol.as_str());
        let payload = subscription_payload(
            &channel,
            &json!({
                "timestamp": 1_700_000_000_010_i64,
                "instrument_ticker": option_data
            }),
        );

        DeriveDataClient::handle_ws_message(DeriveWsMessage::Subscription(payload), &ctx);

        match rx.try_recv().unwrap() {
            DataEvent::Data(Data::OptionGreeks(greeks)) => {
                assert_eq!(greeks.instrument_id, instrument_id);
                assert!((greeks.greeks.delta - 0.55).abs() < 1e-9);
                assert!((greeks.greeks.gamma - 0.0008).abs() < 1e-9);
                assert!((greeks.greeks.vega - 4.5).abs() < 1e-9);
                assert!((greeks.greeks.theta + 2.1).abs() < 1e-9);
                assert!((greeks.greeks.rho - 1.2).abs() < 1e-9);
                assert_eq!(greeks.mark_iv, Some(0.60));
                assert_eq!(greeks.bid_iv, Some(0.58));
                assert_eq!(greeks.ask_iv, Some(0.62));
                assert_eq!(greeks.underlying_price, Some(3505.0));
                assert_eq!(greeks.open_interest, Some(1000.0));
            }
            other => panic!("expected OptionGreeks, was {other:?}"),
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ticker_emits_all_subscribed_feeds_in_one_frame() {
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        let (ctx, mut rx) = make_ctx(Some(instrument));
        install_ticker(&ctx, instrument_id, "ticker_slim.ETH-PERP.1000");
        ctx.active_quote_subs.insert(instrument_id);
        ctx.active_mark_subs.insert(instrument_id);
        ctx.active_index_subs.insert(instrument_id);
        ctx.active_funding_subs.insert(instrument_id);

        DeriveDataClient::handle_ws_message(
            DeriveWsMessage::Subscription(perp_ticker_payload(instrument_id)),
            &ctx,
        );

        let mut quote = None;
        let mut mark = None;
        let mut index = None;
        let mut funding = None;

        while let Ok(event) = rx.try_recv() {
            match event {
                DataEvent::Data(Data::Quote(q)) => {
                    assert!(quote.replace(q).is_none(), "duplicate Quote emission");
                }
                DataEvent::Data(Data::MarkPrice(m)) => {
                    assert!(
                        mark.replace(m).is_none(),
                        "duplicate MarkPriceUpdate emission"
                    );
                }
                DataEvent::Data(Data::IndexPrice(i)) => {
                    assert!(
                        index.replace(i).is_none(),
                        "duplicate IndexPriceUpdate emission"
                    );
                }
                DataEvent::Data(Data::FundingRate(f)) => {
                    assert!(
                        funding.replace(f).is_none(),
                        "duplicate FundingRate emission"
                    );
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }

        let quote = quote.expect("Quote event missing");
        let mark = mark.expect("MarkPriceUpdate missing");
        let index = index.expect("IndexPriceUpdate missing");
        let funding = funding.expect("FundingRateUpdate missing");

        assert_eq!(quote.instrument_id, instrument_id);
        assert_eq!(quote.bid_price, Price::from("3500.00"));
        assert_eq!(quote.ask_price, Price::from("3501.00"));
        assert_eq!(mark.instrument_id, instrument_id);
        assert_eq!(mark.value, Price::from("3500.50"));
        assert_eq!(index.instrument_id, instrument_id);
        assert_eq!(index.value, Price::from("3500.00"));
        assert_eq!(funding.instrument_id, instrument_id);
        assert_eq!(funding.rate, "0.0002".parse().unwrap());
    }

    #[rstest]
    fn test_reset_clears_all_subscription_state() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(tx);

        let config = DeriveDataClientConfig {
            environment: DeriveEnvironment::Mainnet,
            ..Default::default()
        };

        let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        cache_instrument(&client.instruments, &instrument);

        client
            .active_book_delta_channels
            .insert(instrument_id, "orderbook.ETH-PERP.1.10".to_string());
        client
            .active_book_depth_channels
            .insert(instrument_id, "orderbook.ETH-PERP.1.10".to_string());
        client
            .active_ticker_channels
            .insert(instrument_id, "ticker_slim.ETH-PERP.1000".to_string());
        client.active_quote_subs.insert(instrument_id);
        client.active_trade_subs.insert(instrument_id);
        client
            .channel_subscriptions
            .state
            .lock()
            .activate(ChannelOwner::Trades(instrument_id), Some("trades.perp.ETH"));
        client.channel_subscriptions.transition("trades.perp.ETH");
        client.active_mark_subs.insert(instrument_id);
        client.active_index_subs.insert(instrument_id);
        client.active_funding_subs.insert(instrument_id);
        client.active_greeks_subs.insert(instrument_id);

        client.reset().unwrap();

        assert!(!client.instruments.contains_key(&instrument_id));
        assert!(
            !client
                .active_book_delta_channels
                .contains_key(&instrument_id)
        );
        assert!(
            !client
                .active_book_depth_channels
                .contains_key(&instrument_id)
        );
        assert!(!client.active_ticker_channels.contains_key(&instrument_id));
        assert!(!client.active_quote_subs.contains(&instrument_id));
        assert!(!client.active_trade_subs.contains(&instrument_id));
        assert!(client.channel_subscriptions.state.lock().owners.is_empty());

        // Sync reset cannot await canceled tasks, so their channel locks stay
        // stable until the next async teardown joins them.
        assert_eq!(client.channel_subscriptions.transitions.len(), 1);
        assert!(!client.active_mark_subs.contains(&instrument_id));
        assert!(!client.active_index_subs.contains(&instrument_id));
        assert!(!client.active_funding_subs.contains(&instrument_id));
        assert!(!client.active_greeks_subs.contains(&instrument_id));
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn test_disconnect_clears_subscription_state() {
        // Regression: aborting in-flight subscribe tasks during disconnect()
        // skips their on-error rollback, so any `active_*` entries staged
        // before spawn would leak across reconnect and silently suppress
        // the next subscribe. disconnect() must clear the same local
        // subscription maps that reset() does.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(tx);

        let config = DeriveDataClientConfig {
            environment: DeriveEnvironment::Mainnet,
            ..Default::default()
        };

        let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();
        let instrument = perp_instrument();
        let instrument_id = instrument.id();
        cache_instrument(&client.instruments, &instrument);

        client
            .active_book_delta_channels
            .insert(instrument_id, "orderbook.ETH-PERP.1.10".to_string());
        client
            .active_book_depth_channels
            .insert(instrument_id, "orderbook.ETH-PERP.1.10".to_string());
        client
            .active_ticker_channels
            .insert(instrument_id, "ticker_slim.ETH-PERP.1000".to_string());
        client.active_quote_subs.insert(instrument_id);
        client.active_trade_subs.insert(instrument_id);
        client
            .channel_subscriptions
            .state
            .lock()
            .activate(ChannelOwner::Trades(instrument_id), Some("trades.perp.ETH"));
        client.channel_subscriptions.transition("trades.perp.ETH");
        client.active_mark_subs.insert(instrument_id);
        client.active_index_subs.insert(instrument_id);
        client.active_funding_subs.insert(instrument_id);
        client.active_greeks_subs.insert(instrument_id);
        client.session_established.store(true, Ordering::Relaxed);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (drop_tx, mut drop_rx) = tokio::sync::oneshot::channel::<()>();
        client
            .pending_tasks
            .spawn(async move {
                let _drop_tx = drop_tx;
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
            })
            .unwrap();

        started_rx.await.unwrap();

        client.disconnect().await.unwrap();

        // Instrument cache must survive disconnect (reset() is the path
        // that wipes it); only the subscription maps are cleared.
        assert!(client.instruments.contains_key(&instrument_id));
        assert!(
            !client
                .active_book_delta_channels
                .contains_key(&instrument_id)
        );
        assert!(
            !client
                .active_book_depth_channels
                .contains_key(&instrument_id)
        );
        assert!(!client.active_ticker_channels.contains_key(&instrument_id));
        assert!(!client.active_quote_subs.contains(&instrument_id));
        assert!(!client.active_trade_subs.contains(&instrument_id));
        assert!(client.channel_subscriptions.state.lock().owners.is_empty());
        assert!(client.channel_subscriptions.transitions.is_empty());
        assert!(!client.active_mark_subs.contains(&instrument_id));
        assert!(!client.active_index_subs.contains(&instrument_id));
        assert!(!client.active_funding_subs.contains(&instrument_id));
        assert!(!client.active_greeks_subs.contains(&instrument_id));
        assert!(!client.is_connected());
        assert_eq!(
            drop_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed),
        );
    }

    #[tokio::test]
    async fn test_task_group_unregisters_finished_tasks_before_drain() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        replace_data_event_sender(tx);

        let config = DeriveDataClientConfig {
            environment: DeriveEnvironment::Mainnet,
            ..Default::default()
        };

        let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();
        for _ in 0..100 {
            client.spawn_task("test_noop", async { Ok(()) });
        }

        wait_until_async(
            || async { client.pending_tasks.all_finished() },
            Duration::from_secs(2),
        )
        .await;

        assert!(client.pending_tasks.is_empty());
        client.pending_tasks.begin_shutdown();
        client
            .pending_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .unwrap();
        assert!(client.pending_tasks.is_empty());
    }
}
