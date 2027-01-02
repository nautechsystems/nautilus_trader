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

//! Live market data client implementation for the Bybit adapter.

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
use dashmap::DashMap;
use futures_util::{StreamExt, pin_mut};
use nautilus_common::{
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    live::{dst::time::Instant, runner::get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent,
        data::{
            BarsResponse, BookResponse, DataRequestFailed, DataResponse, FundingRatesResponse,
            InstrumentResponse, InstrumentsResponse, OptionChainReferencePriceResponse,
            RequestBars, RequestBookSnapshot, RequestFundingRates, RequestInstrument,
            RequestInstruments, RequestOptionChainReferencePrice, RequestTrades, SubscribeBars,
            SubscribeBookDeltas, SubscribeCustomData, SubscribeFundingRates, SubscribeIndexPrices,
            SubscribeInstrument, SubscribeInstrumentStatus, SubscribeInstruments,
            SubscribeMarkPrices, SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades,
            TradesResponse, UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeCustomData,
            UnsubscribeFundingRates, UnsubscribeIndexPrices, UnsubscribeInstrument,
            UnsubscribeInstrumentStatus, UnsubscribeInstruments, UnsubscribeMarkPrices,
            UnsubscribeOptionGreeks, UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
};
use nautilus_core::{
    AtomicMap, AtomicSet, UUID4, UnixNanos,
    datetime::datetime_to_unix_nanos,
    string::secret::SecretString,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControlFactory,
    task::{TaskGroup, TaskGroupGuard, TaskSpawner},
};
use nautilus_model::{
    data::{BarType, CustomData, Data, DataType, QuoteTick},
    enums::{BookType, MarketStatusAction},
    identifiers::{ClientId, InstrumentId, Symbol, Venue},
    instruments::{Instrument, InstrumentAny},
    orderbook::book::OrderBook,
};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::{
    book::{
        BookSequenceOutcome,
        recovery::{
            BookSubscriptions, reset_on_reconnect, spawn_subscription_task, start_recovery,
        },
        sync::BookSyncTracker,
    },
    common::{
        consts::{
            BYBIT_BOOK_DEPTHS, BYBIT_DEFAULT_ORDERBOOK_DEPTH, BYBIT_OPTION_BOOK_DEPTHS,
            BYBIT_OPTION_DEFAULT_ORDERBOOK_DEPTH, BYBIT_QUOTE_DEPTH, BYBIT_VENUE,
        },
        credential::credential_env_vars,
        enums::BybitProductType,
        instruments::{economics_differ, option_price_grid_differ},
        parse::{
            INSTRUMENT_TAGS_KEY, ensure_supported_historical_bar_price_type, extract_raw_symbol,
            live_bar_type_to_bybit_interval, make_bybit_symbol,
        },
        status::{diff_and_emit_statuses, emit_status},
    },
    config::{BybitDataClientConfig, diagnostic_credential},
    data_types::register_bybit_custom_data,
    http::client::{BybitHttpClient, CollectionMode, FundingHistory, finish_bars},
    websocket::{
        client::{BookSubscription, BybitWebSocketClient},
        error::BybitWsError,
        messages::{
            BybitWsMessage, BybitWsOrderbookDepthMsg, BybitWsTickerLinear, BybitWsTickerLinearMsg,
        },
        parse::{
            parse_kline_topic, parse_millis_i64, parse_orderbook_deltas, parse_orderbook_quote,
            parse_orderbook_topic, parse_ticker_linear_funding, parse_ticker_linear_index_price,
            parse_ticker_linear_mark_price, parse_ticker_option_greeks,
            parse_ticker_option_index_price, parse_ticker_option_mark_price,
            parse_ticker_option_quote, parse_ws_kline_bar, parse_ws_liquidation,
            parse_ws_trade_tick,
        },
    },
};

/// Live market data client for Bybit.
#[derive(Debug)]
pub struct BybitDataClient {
    client_id: ClientId,
    config: BybitDataClientConfig,
    http_client: BybitHttpClient,
    ws_clients: Vec<BybitWebSocketClient>,
    session_established: AtomicBool,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    data_sender: EventSender<DataEvent>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    instrument_publish_lock: Arc<parking_lot::Mutex<AHashMap<InstrumentId, UnixNanos>>>,
    book_subscriptions: Arc<BookSubscriptions>,
    book_sync: BookSyncTracker,
    quote_subs: Arc<QuoteSubscriptions>,
    last_quotes: Arc<DashMap<InstrumentId, QuoteTick>>,
    funding_delivered: Arc<AtomicSet<InstrumentId>>,
    ticker_subs: Arc<AtomicMap<InstrumentId, AHashSet<&'static str>>>,
    trade_subs: Arc<AtomicSet<InstrumentId>>,
    option_greeks_subs: Arc<AtomicSet<InstrumentId>>,
    liquidation_subs: Arc<AtomicMap<InstrumentId, Arc<DataType>>>,
    instrument_status_subs: Arc<AtomicSet<InstrumentId>>,
    status_cache: Arc<AtomicMap<InstrumentId, MarketStatusAction>>,
    instrument_subs: Arc<AtomicSet<InstrumentId>>,
    subscribe_all_instruments: Arc<AtomicBool>,
    clock: &'static AtomicTime,
}

impl Drop for BybitDataClient {
    fn drop(&mut self) {
        let _publish_guard = self.instrument_publish_lock.lock();
        self.session_tasks.abort();
        self.command_tasks.abort();
    }
}

impl BybitDataClient {
    /// Creates a new [`BybitDataClient`] instance.
    ///
    /// Omitted credentials resolve from the environment variables selected by
    /// `config.environment`. An explicit value takes precedence over the matching
    /// variable. A missing key or secret leaves the client without credentials.
    /// Public market-data requests stay unsigned.
    ///
    /// # Errors
    ///
    /// Returns an error if the client fails to initialize.
    pub fn new(client_id: ClientId, config: BybitDataClientConfig) -> anyhow::Result<Self> {
        config.validate()?;

        let clock = get_atomic_clock_realtime();
        let data_sender = get_data_event_sender();
        let socket_factory = SocketControlFactory::new(client_id, Some(*BYBIT_VENUE));
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let (key_var, secret_var) = credential_env_vars(config.environment);
        let api_key = diagnostic_credential(config.api_key.as_ref(), key_var);
        let api_secret = diagnostic_credential(config.api_secret.as_ref(), secret_var);
        let http_client =
            if let (Some(api_key), Some(api_secret)) = (api_key.clone(), api_secret.clone()) {
                BybitHttpClient::with_credentials(
                    api_key.into_inner(),
                    api_secret.into_inner(),
                    Some(config.http_base_url()),
                    config.http_timeout_secs,
                    config.max_retries,
                    config.retry_delay_initial_ms,
                    config.retry_delay_max_ms,
                    config.recv_window_ms,
                    proxy_url.clone(),
                )?
            } else {
                BybitHttpClient::new(
                    Some(config.http_base_url()),
                    config.http_timeout_secs,
                    config.max_retries,
                    config.retry_delay_initial_ms,
                    config.retry_delay_max_ms,
                    config.recv_window_ms,
                    proxy_url.clone(),
                )?
                .redact_secret_origin(
                    api_key.as_ref().map(SecretString::expose_secret),
                    api_secret.as_ref().map(SecretString::expose_secret),
                )?
            };

        let ws_clients: Vec<BybitWebSocketClient> = config
            .effective_product_types()
            .iter()
            .map(|product_type| {
                BybitWebSocketClient::new_public_with(
                    *product_type,
                    config.environment,
                    Some(config.ws_public_url_for(*product_type)),
                    config.heartbeat_interval_secs,
                    config.transport_backend,
                    proxy_url.clone(),
                )
                .redact_secret_origin(
                    api_key.as_ref().map(SecretString::expose_secret),
                    api_secret.as_ref().map(SecretString::expose_secret),
                )
                .with_socket_control(
                    socket_factory.control(format!("bybit-{}-data-streams", product_type.as_str())),
                )
            })
            .collect();

        let session_tasks = TaskGroup::new();
        let command_tasks = TaskGroup::new();

        Ok(Self {
            client_id,
            config,
            http_client,
            ws_clients,
            session_established: AtomicBool::new(false),
            cancellation_token: session_tasks.cancellation_token(),
            session_tasks,
            command_tasks,
            shutdown_errors: Vec::new(),
            data_sender,
            instruments: Arc::new(AtomicMap::new()),
            instrument_publish_lock: Arc::new(parking_lot::Mutex::new(AHashMap::new())),
            book_subscriptions: Arc::new(AtomicMap::new()),
            book_sync: BookSyncTracker::default(),
            quote_subs: Arc::new(AtomicMap::new()),
            last_quotes: Arc::new(DashMap::new()),
            funding_delivered: Arc::new(AtomicSet::new()),
            ticker_subs: Arc::new(AtomicMap::new()),
            trade_subs: Arc::new(AtomicSet::new()),
            option_greeks_subs: Arc::new(AtomicSet::new()),
            liquidation_subs: Arc::new(AtomicMap::new()),
            instrument_status_subs: Arc::new(AtomicSet::new()),
            status_cache: Arc::new(AtomicMap::new()),
            instrument_subs: Arc::new(AtomicSet::new()),
            subscribe_all_instruments: Arc::new(AtomicBool::new(false)),
            clock,
        })
    }

    fn venue(&self) -> Venue {
        *BYBIT_VENUE
    }

    fn get_ws_client_for_product(
        &self,
        product_type: BybitProductType,
    ) -> anyhow::Result<&BybitWebSocketClient> {
        self.ws_clients
            .iter()
            .find(|ws| ws.product_type() == Some(product_type))
            .with_context(|| format!("No Bybit WebSocket client configured for {product_type:?}"))
    }

    fn get_product_type_for_instrument(instrument_id: InstrumentId) -> BybitProductType {
        BybitProductType::from_suffix(instrument_id.symbol.as_str())
            .unwrap_or(BybitProductType::Linear)
    }

    fn spawn_request<F>(
        &self,
        description: &'static str,
        request_id: UUID4,
        publish: bool,
        request: impl FnOnce(CancellationToken, Arc<RequestCompletion>) -> F + Send + 'static,
    ) -> anyhow::Result<()>
    where
        F: Future<Output = Result<DataResponse, RequestFailure>> + Send + 'static,
    {
        let tasks = self.command_tasks.spawner()?;
        let cancel = tasks.cancellation_token();

        // Retain ownership until submission decides whether a dropped task owes a completion
        let completion = Arc::new(RequestCompletion {
            request_id,
            description,
            sender: self.data_sender.clone(),
            admitted: AtomicBool::new(false),
            completed: AtomicBool::new(false),
            partial: parking_lot::Mutex::new(None),
        });

        let task_completion = Arc::clone(&completion);

        let publication = publish.then(|| {
            (
                self.http_client.clone(),
                self.instruments.clone(),
                self.instrument_publish_lock.clone(),
                self.clock,
            )
        });

        tasks.spawn(async move {
            let result = request(cancel.clone(), Arc::clone(&task_completion)).await;
            let mut guard = publication.as_ref().map(|(_, _, lock, _)| lock.lock());

            let result = if cancel.is_cancelled() {
                match result {
                    Ok(response) => Err(RequestFailure {
                        error: anyhow::anyhow!("Bybit {description} cancelled"),
                        response: partial_collection(response),
                    }),
                    failed => failed,
                }
            } else {
                if let (Some((http, cache, _, clock)), Some(guard)) = (&publication, guard.as_mut())
                {
                    let response = match &result {
                        Ok(response) => Some(response),
                        Err(e) => e.response.as_deref(),
                    };
                    let instruments = match response {
                        Some(DataResponse::Instruments(response)) => response.data.as_slice(),
                        Some(DataResponse::Instrument(response)) => {
                            std::slice::from_ref(&response.data)
                        }
                        _ => &[],
                    };

                    apply_instrument_definitions(
                        http,
                        cache,
                        &task_completion.sender,
                        instruments,
                        guard,
                        false,
                        clock,
                    );
                }

                result
            };

            task_completion.complete(result);
        })?;

        completion.admitted.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, command_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.command_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
        );
        let mut errors = Vec::new();
        if let Err(e) = session_result {
            errors.push(format!("failed to finish Bybit data session tasks: {e}"));
        }

        if let Err(e) = command_result {
            errors.push(format!("failed to finish Bybit data command tasks: {e}"));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(errors.join("; "))
        }
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.command_tasks.is_open() {
            self.teardown_partial_connect().await?;
            self.session_tasks
                .start_generation()
                .context("failed to start Bybit data session task generation")?;
            self.command_tasks
                .start_generation()
                .context("failed to start Bybit data command task generation")?;
            self.cancellation_token = self.session_tasks.cancellation_token();
        }
        Ok(())
    }

    fn spawn_ws<F>(&self, fut: F, context: &'static str)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let future = async move {
            if let Err(e) = fut.await {
                log::error!("{context}: {e:?}");
            }
        };

        if let Err(e) = self.command_tasks.spawn(future) {
            log::warn!("Skipping Bybit {context} after shutdown began: {e}");
        }
    }

    fn spawn_instrument_polling(
        &self,
        product_types: &[BybitProductType],
        poll_interval: Option<Duration>,
        refresh_interval: Option<Duration>,
    ) -> anyhow::Result<()> {
        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let instruments = self.instruments.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let status_cache = self.status_cache.clone();
        let status_subs = self.instrument_status_subs.clone();
        let instrument_subs = self.instrument_subs.clone();
        let subscribe_all_instruments = self.subscribe_all_instruments.clone();
        let cancel = self.cancellation_token.clone();
        let clock = self.clock;
        let product_types = product_types.to_vec();

        let future = async move {
            let mut poll = poll_interval.map(instrument_interval);
            let mut refresh = refresh_interval.map(instrument_interval);

            loop {
                let refresh_all = tokio::select! {
                    () = instrument_tick(&mut refresh) => true,
                    () = instrument_tick(&mut poll) => false,
                    () = cancel.cancelled() => break,
                };

                let want_instruments = refresh_all
                    || subscribe_all_instruments.load(Ordering::Relaxed)
                    || !instrument_subs.is_empty();
                let want_statuses = poll_interval.is_some() && !status_subs.is_empty();
                if !want_instruments && !want_statuses {
                    continue;
                }

                let mut all_statuses = AHashMap::new();

                if want_instruments {
                    for &pt in &product_types {
                        let result = tokio::select! {
                            biased;
                            () = cancel.cancelled() => return,
                            result = Box::pin(http.fetch_instruments_with_statuses(pt)) => result,
                        };

                        match result {
                            Ok((fetched, statuses)) => {
                                let mut publish_guard = instrument_publish_lock.lock();

                                if cancel.is_cancelled() {
                                    return;
                                }

                                apply_instrument_definitions(
                                    &http,
                                    &instruments,
                                    &sender,
                                    &fetched,
                                    &mut publish_guard,
                                    false,
                                    clock,
                                );

                                all_statuses.extend(statuses);
                            }
                            Err(e) => {
                                log::warn!("Bybit instrument poll failed for {pt:?}: {e}");
                            }
                        }
                    }
                } else {
                    for &pt in &product_types {
                        match http.request_instrument_statuses(pt).await {
                            Ok(new_statuses) => all_statuses.extend(new_statuses),
                            Err(e) => {
                                log::warn!("Bybit instrument status poll failed for {pt:?}: {e}");
                            }
                        }
                    }
                }

                if want_statuses {
                    let _publish_guard = instrument_publish_lock.lock();

                    if cancel.is_cancelled() {
                        break;
                    }

                    let ts = clock.get_time_ns();
                    let mut cache = (**status_cache.load()).clone();
                    let subs_guard = status_subs.load();
                    let instruments = instruments.load();
                    all_statuses
                        .retain(|id, _| subs_guard.contains(id) || instruments.contains_key(id));
                    diff_and_emit_statuses(
                        &all_statuses,
                        &mut cache,
                        Some(&subs_guard),
                        &sender,
                        ts,
                        ts,
                    );
                    status_cache.store(cache);
                }
            }
        };

        self.session_tasks
            .spawn(future)
            .context("failed to register Bybit instrument polling task")?;
        log::debug!(
            "Instrument polling started: poll={poll_interval:?}, refresh={refresh_interval:?}"
        );
        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        {
            let _publish_guard = self.instrument_publish_lock.lock();
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
        }

        for ws_client in &self.ws_clients {
            ws_client.begin_shutdown();
        }

        for ws_client in &mut self.ws_clients {
            if let Err(e) = ws_client.close().await {
                self.shutdown_errors.push(e.to_string());
            }
        }

        if let Err(e) = self.finish_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        self.session_established.store(false, Ordering::Release);

        if self.shutdown_errors.is_empty() {
            self.clear_stream_subscriptions();
            Ok(())
        } else {
            self.quote_subs.store(AHashMap::new());
            let errors = std::mem::take(&mut self.shutdown_errors);
            anyhow::bail!("Bybit data shutdown failed: {}", errors.join("; "))
        }
    }

    fn clear_stream_subscriptions(&self) {
        self.book_subscriptions.store(AHashMap::new());
        self.book_sync.clear();
        self.quote_subs.store(AHashMap::new());
        self.last_quotes.clear();
        self.funding_delivered.store(AHashSet::new());
        self.ticker_subs.store(AHashMap::new());
        self.trade_subs.store(AHashSet::new());
        self.option_greeks_subs.store(AHashSet::new());
        self.liquidation_subs.store(AHashMap::new());
    }
}

fn send_data(sender: &EventSender<DataEvent>, data: Data) {
    if let Err(e) = sender.send(DataEvent::Data(data)) {
        log::error!("Failed to emit data event: {e}");
    }
}

fn validate_orderbook_depth(depth: u32, product_type: BybitProductType) -> anyhow::Result<()> {
    let valid_depths: &[u32] = if product_type == BybitProductType::Option {
        &BYBIT_OPTION_BOOK_DEPTHS
    } else {
        &BYBIT_BOOK_DEPTHS
    };

    if !valid_depths.contains(&depth) {
        anyhow::bail!("invalid depth {depth}; valid values are {valid_depths:?}");
    }

    Ok(())
}

fn liquidation_instrument_id(data_type: &DataType, venue: Venue) -> anyhow::Result<InstrumentId> {
    let instrument_id = data_type
        .instrument_id()?
        .context("BybitLiquidation requires `instrument_id` metadata")?;

    if instrument_id.venue != venue {
        anyhow::bail!("BybitLiquidation requires a {venue} instrument, received {instrument_id}");
    }

    Ok(instrument_id)
}

fn liquidation_product_type(instrument_id: InstrumentId) -> anyhow::Result<BybitProductType> {
    match BybitProductType::from_suffix(instrument_id.symbol.as_str()) {
        Some(product_type @ (BybitProductType::Linear | BybitProductType::Inverse)) => {
            Ok(product_type)
        }
        Some(product_type) => {
            anyhow::bail!("Liquidations not available for {product_type:?} instruments")
        }
        None => anyhow::bail!(
            "Liquidations require a -LINEAR or -INVERSE instrument, received {instrument_id}"
        ),
    }
}

// Pointer identity distinguishes a subscription from a later registration for the same instrument
fn remove_owned_subscription<T>(
    subs: &AtomicMap<InstrumentId, Arc<T>>,
    instrument_id: InstrumentId,
    owned: &Arc<T>,
) -> bool {
    let mut removed = false;

    subs.rcu(|map| {
        removed = map
            .get(&instrument_id)
            .is_some_and(|current| Arc::ptr_eq(current, owned));

        if removed {
            map.remove(&instrument_id);
        }
    });

    removed
}

/// Cached funding state per symbol: (`funding_rate`, `next_funding_time`, `funding_interval_hour`).
type FundingCacheEntry = (Option<String>, Option<String>, Option<String>);

#[expect(clippy::too_many_arguments)]
fn handle_ws_message(
    message: &BybitWsMessage,
    data_sender: &EventSender<DataEvent>,
    instruments: &AHashMap<InstrumentId, InstrumentAny>,
    product_type: Option<BybitProductType>,
    trade_subs: &Arc<AtomicSet<InstrumentId>>,
    ticker_subs: &Arc<AtomicMap<InstrumentId, AHashSet<&'static str>>>,
    quote_subs: &Arc<QuoteSubscriptions>,
    book_subscriptions: &Arc<BookSubscriptions>,
    book_sync: &BookSyncTracker,
    ws_client: &BybitWebSocketClient,
    option_greeks_subs: &Arc<AtomicSet<InstrumentId>>,
    liquidation_subs: &Arc<AtomicMap<InstrumentId, Arc<DataType>>>,
    bar_types_cache: &Arc<AtomicMap<String, BarType>>,
    bars_timestamp_on_close: bool,
    last_quotes: &DashMap<InstrumentId, QuoteTick>,
    funding_delivered: &AtomicSet<InstrumentId>,
    funding_cache: &mut AHashMap<Ustr, FundingCacheEntry>,
    snapshot_timeout: Duration,
    tasks: &TaskSpawner,
    clock: &AtomicTime,
) {
    let ts_init = clock.get_time_ns();
    let resolve = |raw_symbol: &Ustr| -> Option<&InstrumentAny> {
        let key = product_type.map_or(*raw_symbol, |pt| make_bybit_symbol(raw_symbol, pt));
        instruments.get(&InstrumentId::new(Symbol::from(key), *BYBIT_VENUE))
    };

    match message {
        BybitWsMessage::Orderbook(msg) => {
            let Some(instrument) = resolve(&msg.data.s) else {
                log::warn!("Unknown symbol in orderbook update: {}", msg.data.s);
                return;
            };
            let instrument_id = instrument.id();

            let Ok((depth, symbol)) = parse_orderbook_topic(msg.topic.as_str()) else {
                log::warn!("Invalid orderbook topic: {}", msg.topic);
                return;
            };

            if symbol != msg.data.s.as_str() {
                log::warn!(
                    "Orderbook topic symbol does not match payload: {}",
                    msg.topic
                );
                return;
            }

            if book_subscriptions
                .load()
                .get(&instrument_id)
                .is_some_and(|book| book.depth == depth)
            {
                handle_orderbook_deltas(
                    msg,
                    instrument,
                    data_sender,
                    book_subscriptions,
                    book_sync,
                    ws_client,
                    snapshot_timeout,
                    tasks,
                    ts_init,
                );
            }

            if depth == BYBIT_QUOTE_DEPTH && quote_subs.contains_key(&instrument_id) {
                match parse_orderbook_quote(msg, instrument, ts_init) {
                    Ok(quote) => {
                        send_data(data_sender, Data::Quote(quote));
                    }
                    Err(e) => log::error!("Failed to parse orderbook quote: {e}"),
                }
            }
        }
        BybitWsMessage::Trade(msg) => {
            for trade in &msg.data {
                let Some(instrument) = resolve(&trade.s) else {
                    continue;
                };
                let instrument_id = instrument.id();
                if !trade_subs.contains(&instrument_id) {
                    continue;
                }

                match parse_ws_trade_tick(trade, instrument, ts_init) {
                    Ok(tick) => send_data(data_sender, Data::Trade(tick)),
                    Err(e) => log::error!("Failed to parse trade tick: {e}"),
                }
            }
        }
        BybitWsMessage::Liquidation(msg) => {
            let subs = liquidation_subs.load();

            for liquidation in &msg.data {
                let Some(instrument) = resolve(&liquidation.s) else {
                    continue;
                };

                // Emit on the subscribed data type so the message bus topic matches the subscriber
                let Some(data_type) = subs.get(&instrument.id()) else {
                    continue;
                };

                match parse_ws_liquidation(liquidation, instrument, ts_init) {
                    Ok(liquidation) => {
                        let custom =
                            CustomData::new(Arc::new(liquidation), DataType::clone(data_type));
                        send_data(data_sender, Data::Custom(custom));
                    }
                    Err(e) => log::error!("Failed to parse liquidation: {e}"),
                }
            }
        }
        BybitWsMessage::Kline(msg) => {
            let Ok((_, raw_symbol)) = parse_kline_topic(msg.topic.as_str()) else {
                log::warn!("Invalid kline topic: {}", msg.topic);
                return;
            };
            let ustr_symbol = Ustr::from(raw_symbol);
            let Some(instrument) = resolve(&ustr_symbol) else {
                log::warn!("Unknown symbol in kline update: {raw_symbol}");
                return;
            };
            let topic_key = msg.topic.as_str();
            let Some(bar_type) = bar_types_cache.load().get(topic_key).copied() else {
                log::debug!("No bar type cached for kline topic: {topic_key}");
                return;
            };

            for kline in &msg.data {
                if !kline.confirm {
                    continue;
                }

                match parse_ws_kline_bar(
                    kline,
                    instrument,
                    bar_type,
                    bars_timestamp_on_close,
                    ts_init,
                ) {
                    Ok(bar) => send_data(data_sender, Data::Bar(bar)),
                    Err(e) => log::error!("Failed to parse kline bar: {e}"),
                }
            }
        }
        BybitWsMessage::TickerLinear(msg) => {
            let Some(instrument) = resolve(&msg.data.symbol) else {
                log::warn!("Unknown symbol in ticker update: {}", msg.data.symbol);
                return;
            };
            let instrument_id = instrument.id();
            let subs = ticker_subs.load();
            let sub_set = subs.get(&instrument_id);

            let ts_event = match parse_millis_i64(msg.ts, "ticker.ts") {
                Ok(ts) => ts,
                Err(e) => {
                    log::error!("Failed to parse ticker timestamp: {e}");
                    return;
                }
            };

            if matches!(
                instrument,
                InstrumentAny::CryptoPerpetual(_) | InstrumentAny::PerpetualContract(_)
            ) {
                let changed = update_funding_cache(funding_cache, msg);
                if changed && funding_delivered.contains(&instrument_id) {
                    funding_delivered.remove(&instrument_id);
                }

                if sub_set.is_some_and(|s| s.contains("funding"))
                    && !funding_delivered.contains(&instrument_id)
                {
                    emit_funding_rate(
                        data_sender,
                        funding_cache,
                        funding_delivered,
                        &msg.data,
                        instrument_id,
                        changed,
                        ts_event,
                        ts_init,
                    );
                }
            }

            if sub_set.is_some_and(|s| s.contains("mark_prices")) && msg.data.mark_price.is_some() {
                match parse_ticker_linear_mark_price(&msg.data, instrument, ts_event, ts_init) {
                    Ok(update) => send_data(data_sender, Data::MarkPrice(update)),
                    Err(e) => log::debug!("Skipping mark price update: {e}"),
                }
            }

            if sub_set.is_some_and(|s| s.contains("index_prices")) && msg.data.index_price.is_some()
            {
                match parse_ticker_linear_index_price(&msg.data, instrument, ts_event, ts_init) {
                    Ok(update) => send_data(data_sender, Data::IndexPrice(update)),
                    Err(e) => log::debug!("Skipping index price update: {e}"),
                }
            }
        }
        BybitWsMessage::TickerOption(msg) => {
            let Some(instrument) = resolve(&msg.data.symbol) else {
                log::warn!(
                    "Unknown symbol in option ticker update: {}",
                    msg.data.symbol
                );
                return;
            };
            let instrument_id = instrument.id();
            let subs = ticker_subs.load();
            let sub_set = subs.get(&instrument_id);

            if sub_set.is_some_and(|s| s.contains("quotes")) {
                match parse_ticker_option_quote(msg, instrument, ts_init) {
                    Ok(quote) => {
                        let last = last_quotes.get(&instrument_id).map(|quote| *quote);
                        if last.is_none_or(|q| !q.has_same_bid_ask(&quote)) {
                            last_quotes.insert(instrument_id, quote);
                            send_data(data_sender, Data::Quote(quote));
                        }
                    }
                    Err(e) => log::error!("Failed to parse ticker option quote: {e}"),
                }
            }

            if sub_set.is_some_and(|s| s.contains("mark_prices")) {
                match parse_ticker_option_mark_price(msg, instrument, ts_init) {
                    Ok(update) => send_data(data_sender, Data::MarkPrice(update)),
                    Err(e) => log::error!("Failed to parse ticker option mark price: {e}"),
                }
            }

            if sub_set.is_some_and(|s| s.contains("index_prices")) {
                match parse_ticker_option_index_price(msg, instrument, ts_init) {
                    Ok(update) => send_data(data_sender, Data::IndexPrice(update)),
                    Err(e) => log::error!("Failed to parse ticker option index price: {e}"),
                }
            }

            if option_greeks_subs.contains(&instrument_id) {
                match parse_ticker_option_greeks(msg, instrument, ts_init) {
                    Ok(greeks) => {
                        if let Err(e) =
                            data_sender.send(DataEvent::Data(Data::OptionGreeks(greeks)))
                        {
                            log::error!("Failed to send option greeks: {e}");
                        }
                    }
                    Err(e) => log::error!("Failed to parse option greeks: {e}"),
                }
            }
        }
        BybitWsMessage::Reconnected => {
            reset_option_quotes(last_quotes, product_type);
            funding_cache.clear();
            log::info!("WebSocket reconnected, cleared caches");

            if let Some(product_type) = product_type {
                reset_on_reconnect(
                    product_type,
                    book_subscriptions,
                    book_sync,
                    ws_client,
                    snapshot_timeout,
                    tasks,
                );
            }
        }
        BybitWsMessage::Error(e) => {
            log::warn!(
                "Bybit WebSocket error: code={} message={}",
                e.code,
                e.message
            );
        }
        BybitWsMessage::Auth(_)
        | BybitWsMessage::OrderResponse(_)
        | BybitWsMessage::OrderNotSent { .. }
        | BybitWsMessage::AccountOrder(_)
        | BybitWsMessage::AccountExecution(_)
        | BybitWsMessage::AccountExecutionFast(_)
        | BybitWsMessage::AccountWallet(_)
        | BybitWsMessage::AccountPosition(_) => {}
    }
}

// Tracks funding without any consumer, since demand can return without a new snapshot
fn update_funding_cache(
    funding_cache: &mut AHashMap<Ustr, FundingCacheEntry>,
    msg: &BybitWsTickerLinearMsg,
) -> bool {
    let snapshot = msg.msg_type == "snapshot";
    let (rate, next_time, interval) = funding_cache.entry(msg.data.symbol).or_default();
    let mut changed = false;

    for (cached, field) in [
        (rate, &msg.data.funding_rate),
        (next_time, &msg.data.next_funding_time),
        (interval, &msg.data.funding_interval_hour),
    ] {
        if (snapshot || field.is_some()) && cached != field {
            cached.clone_from(field);
            changed = true;
        }
    }

    changed
}

#[expect(clippy::too_many_arguments)]
fn emit_funding_rate(
    data_sender: &EventSender<DataEvent>,
    funding_cache: &AHashMap<Ustr, FundingCacheEntry>,
    funding_delivered: &AtomicSet<InstrumentId>,
    data: &BybitWsTickerLinear,
    instrument_id: InstrumentId,
    changed: bool,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) {
    let Some((Some(rate), next_time, interval)) = funding_cache.get(&data.symbol) else {
        return;
    };

    let mut merged = data.clone();
    merged.funding_rate = Some(rate.clone());
    merged.next_funding_time.clone_from(next_time);
    merged.funding_interval_hour.clone_from(interval);

    match parse_ticker_linear_funding(&merged, instrument_id, ts_event, ts_init) {
        Ok(update) => {
            // Record before sending so new demand during delivery cannot miss the rate
            funding_delivered.insert(instrument_id);
            send_data(data_sender, Data::FundingRate(update));
        }
        Err(e) if changed => log::error!("Failed to parse ticker linear funding: {e}"),
        Err(e) => log::debug!("Cached ticker linear funding is still invalid: {e}"),
    }
}

#[expect(clippy::too_many_arguments)]
fn handle_orderbook_deltas(
    msg: &BybitWsOrderbookDepthMsg,
    instrument: &InstrumentAny,
    data_sender: &EventSender<DataEvent>,
    book_subscriptions: &BookSubscriptions,
    book_sync: &BookSyncTracker,
    ws_client: &BybitWebSocketClient,
    snapshot_timeout: Duration,
    tasks: &TaskSpawner,
    ts_init: UnixNanos,
) {
    let instrument_id = instrument.id();

    let outcome = if msg.msg_type.eq_ignore_ascii_case("snapshot") {
        handle_orderbook_snapshot(msg, instrument, data_sender, book_sync, ts_init)
    } else {
        handle_orderbook_delta(msg, instrument, data_sender, book_sync, ts_init)
    };

    if outcome == BookSequenceOutcome::Recover {
        start_recovery(
            instrument_id,
            book_subscriptions,
            book_sync,
            ws_client,
            snapshot_timeout,
            tasks,
        );
    }
}

fn handle_orderbook_snapshot(
    msg: &BybitWsOrderbookDepthMsg,
    instrument: &InstrumentAny,
    data_sender: &EventSender<DataEvent>,
    book_sync: &BookSyncTracker,
    ts_init: UnixNanos,
) -> BookSequenceOutcome {
    let instrument_id = instrument.id();

    let snapshot = book_sync.accept_snapshot(instrument_id, || {
        let deltas = parse_orderbook_deltas(msg, instrument, ts_init).map_err(|e| {
            log::error!("Failed to parse orderbook snapshot for {instrument_id}: {e}");
            BybitWsError::Json(e.to_string())
        })?;

        // Parsing validates the update ID even when the snapshot has no levels
        let update_id = msg.data.u.cast_unsigned();
        Ok((update_id, deltas))
    });

    match snapshot {
        Ok(deltas) => {
            send_data(data_sender, Data::BookDeltas(Box::new(deltas)));
            BookSequenceOutcome::Accept
        }
        Err(outcome) => outcome,
    }
}

fn handle_orderbook_delta(
    msg: &BybitWsOrderbookDepthMsg,
    instrument: &InstrumentAny,
    data_sender: &EventSender<DataEvent>,
    book_sync: &BookSyncTracker,
    ts_init: UnixNanos,
) -> BookSequenceOutcome {
    let instrument_id = instrument.id();

    let update_id = match u64::try_from(msg.data.u) {
        Ok(update_id) => update_id,
        Err(e) => {
            log::error!(
                "Invalid orderbook update ID {} for {instrument_id}: {e}",
                msg.data.u
            );
            return BookSequenceOutcome::Recover;
        }
    };

    // A delta without levels still advances the update ID
    let outcome = book_sync.validate_delta(instrument_id, update_id, Instant::now());
    if outcome != BookSequenceOutcome::Accept || (msg.data.b.is_empty() && msg.data.a.is_empty()) {
        return outcome;
    }

    match parse_orderbook_deltas(msg, instrument, ts_init) {
        Ok(deltas) => {
            send_data(data_sender, Data::BookDeltas(Box::new(deltas)));
            BookSequenceOutcome::Accept
        }
        Err(e) => {
            log::error!("Failed to parse orderbook deltas for {instrument_id}: {e}");
            BookSequenceOutcome::Recover
        }
    }
}

fn apply_instrument_definitions(
    http: &BybitHttpClient,
    cache: &AtomicMap<InstrumentId, InstrumentAny>,
    sender: &EventSender<DataEvent>,
    instruments: &[InstrumentAny],
    option_price_confirmations: &mut AHashMap<InstrumentId, UnixNanos>,
    publish_unchanged: bool,
    clock: &AtomicTime,
) {
    let current = cache.load();
    let mut accepted = Vec::new();
    let mut changed = Vec::new();

    if !option_price_confirmations.is_empty() {
        let now = clock.get_time_ns();
        option_price_confirmations.retain(|id, _| {
            current
                .get(id)
                .is_some_and(|i| i.expiration_ns().is_none_or(|expiry| expiry > now))
        });
    }

    for instrument in instruments {
        let id = instrument.id();
        let previous = current.get(&id);
        if previous.is_some_and(|previous| previous.ts_init() > instrument.ts_init()) {
            continue;
        }

        let confirm = option_price_confirmations
            .get(&id)
            .is_some_and(|published_at| instrument.ts_init() > *published_at);
        if publish_unchanged
            || confirm
            || previous.is_none_or(|previous| {
                economics_differ(previous, instrument)
                    || previous
                        .info()
                        .and_then(|info| info.get(INSTRUMENT_TAGS_KEY))
                        != instrument
                            .info()
                            .and_then(|info| info.get(INSTRUMENT_TAGS_KEY))
            })
        {
            changed.push(instrument);
        }

        accepted.push(instrument.clone());
    }

    if accepted.is_empty() {
        return;
    }

    http.cache_instruments(&accepted);
    cache.rcu(|map| {
        for instrument in &accepted {
            map.insert(instrument.id(), instrument.clone());
        }
    });

    for instrument in changed {
        send_data(sender, instrument.clone().into());
        update_option_price_confirmation(
            option_price_confirmations,
            current.get(&instrument.id()),
            instrument,
            clock,
        );
    }
}

fn update_option_price_confirmation(
    confirmations: &mut AHashMap<InstrumentId, UnixNanos>,
    previous: Option<&InstrumentAny>,
    instrument: &InstrumentAny,
    clock: &AtomicTime,
) {
    // Execution can reject the first publication if its bootstrap request started later.
    let id = instrument.id();

    if previous.is_some_and(|prev| option_price_grid_differ(prev, instrument)) {
        let published_at = clock.get_time_ns();
        if instrument
            .expiration_ns()
            .is_none_or(|expiry| expiry > published_at)
        {
            confirmations.insert(id, published_at);
            return;
        }
    }

    if confirmations
        .get(&id)
        .is_some_and(|published_at| instrument.ts_init() > *published_at)
    {
        confirmations.remove(&id);
    }
}

fn instrument_interval(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

async fn instrument_tick(interval: &mut Option<tokio::time::Interval>) {
    if let Some(interval) = interval {
        interval.tick().await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn reset_option_quotes(
    last_quotes: &DashMap<InstrumentId, QuoteTick>,
    product_type: Option<BybitProductType>,
) {
    if product_type == Some(BybitProductType::Option) {
        last_quotes.clear();
    }
}

#[async_trait::async_trait(?Send)]
impl DataClient for BybitDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(self.venue())
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Started: client_id={}, product_types={:?}, environment={:?}, proxy_url={:?}",
            self.client_id,
            self.config.product_types,
            self.config.environment,
            self.config.proxy_url,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!("Stopping {id}", id = self.client_id);
        let _publish_guard = self.instrument_publish_lock.lock();
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.quote_subs.store(AHashMap::new());

        for ws_client in &self.ws_clients {
            ws_client.begin_shutdown();
        }
        self.session_established.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::debug!("Resetting {id}", id = self.client_id);
        let mut publish_guard = self.instrument_publish_lock.lock();
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        publish_guard.clear();

        for ws_client in &self.ws_clients {
            ws_client.begin_shutdown();
        }
        self.session_established.store(false, Ordering::Relaxed);
        self.clear_stream_subscriptions();
        self.instrument_status_subs.store(AHashSet::new());
        self.status_cache.store(AHashMap::new());
        self.instrument_subs.store(AHashSet::new());
        self.subscribe_all_instruments
            .store(false, Ordering::Relaxed);
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing {id}", id = self.client_id);
        self.stop()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.session_established.load(Ordering::Relaxed)
            && self.session_tasks.is_open()
            && self.command_tasks.is_open()
        {
            return Ok(());
        }

        register_bybit_custom_data();

        self.prepare_task_groups().await?;
        self.last_quotes.clear();
        let ws_clients = self.ws_clients.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.command_tasks], move || {
                for ws_client in ws_clients {
                    ws_client.begin_shutdown();
                }
            });

        let product_types = self.config.effective_product_types().to_vec();

        let mut all_instruments = Vec::new();

        for product_type in &product_types {
            let fetched = self
                .http_client
                .fetch_instruments(*product_type, None, None)
                .await
                .with_context(|| {
                    format!("failed to request Bybit instruments for {product_type:?}")
                })?;

            all_instruments.extend(fetched);
        }

        {
            let mut publish_guard = self.instrument_publish_lock.lock();
            apply_instrument_definitions(
                &self.http_client,
                &self.instruments,
                &self.data_sender,
                &all_instruments,
                &mut publish_guard,
                true,
                self.clock,
            );
        }

        // Seed instrument status cache from initial fetch
        if self
            .config
            .instrument_poll_interval_secs
            .is_some_and(|s| s > 0)
        {
            // Collect all statuses first (without holding the lock across await)
            let mut collected_statuses = Vec::new();

            for product_type in &product_types {
                match self
                    .http_client
                    .request_instrument_statuses(*product_type)
                    .await
                {
                    Ok(statuses) => collected_statuses.push(statuses),
                    Err(e) => {
                        log::warn!(
                            "Failed to seed instrument status cache for {product_type:?}: {e}"
                        );
                    }
                }
            }

            let inst_guard = self.instruments.load();
            let mut status_map = AHashMap::new();

            for statuses in collected_statuses {
                for (id, action) in statuses {
                    if inst_guard.contains_key(&id) {
                        status_map.insert(id, action);
                    }
                }
            }
            log::debug!(
                "Seeded instrument status cache with {} entries",
                status_map.len()
            );
            self.status_cache.store(status_map);
        }

        let session_result = async {
            for ws_client in &mut self.ws_clients {
                ws_client
                    .connect()
                    .await
                    .context("failed to connect Bybit WebSocket")?;
                ws_client
                    .wait_until_active(10.0)
                    .await
                    .context("WebSocket did not become active")?;

                let stream = ws_client.stream();
                let product_type = ws_client.product_type();
                let sender = self.data_sender.clone();
                let trade_subs = self.trade_subs.clone();
                let ticker_subs = self.ticker_subs.clone();
                let quote_subs = self.quote_subs.clone();
                let last_quotes = self.last_quotes.clone();
                let funding_delivered = self.funding_delivered.clone();
                let book_subscriptions = self.book_subscriptions.clone();
                let book_sync = self.book_sync.clone();
                let snapshot_timeout = Duration::from_secs(self.config.book_snapshot_timeout_secs);
                let tasks = self
                    .command_tasks
                    .spawner()
                    .context("Bybit data command task admission is closed")?;
                let option_greeks_subs = self.option_greeks_subs.clone();
                let liquidation_subs = self.liquidation_subs.clone();
                let bar_types_cache = ws_client.bar_types_cache().clone();
                let bars_timestamp_on_close = self.config.bars_timestamp_on_close;
                let instruments = self.instruments.clone();
                let clock = self.clock;
                let cancel = self.cancellation_token.clone();
                let ws_client = ws_client.clone();

                let future = async move {
                    let mut funding_cache: AHashMap<Ustr, FundingCacheEntry> = AHashMap::new();

                    pin_mut!(stream);

                    loop {
                        tokio::select! {
                            Some(message) = stream.next() => {
                                handle_ws_message(
                                    &message,
                                    &sender,
                                    &instruments.load(),
                                    product_type,
                                    &trade_subs,
                                    &ticker_subs,
                                    &quote_subs,
                                    &book_subscriptions,
                                    &book_sync,
                                    &ws_client,
                                    &option_greeks_subs,
                                    &liquidation_subs,
                                    &bar_types_cache,
                                    bars_timestamp_on_close,
                                    &last_quotes,
                                    &funding_delivered,
                                    &mut funding_cache,
                                    snapshot_timeout,
                                    &tasks,
                                    clock,
                                );
                            }
                            () = cancel.cancelled() => {
                                log::debug!("WebSocket stream task cancelled");
                                break;
                            }
                        }
                    }
                };
                self.session_tasks
                    .spawn(future)
                    .context("failed to register Bybit WebSocket stream task")?;
            }

            let poll_interval = self
                .config
                .instrument_poll_interval_secs
                .filter(|&secs| secs > 0)
                .map(Duration::from_secs);
            let refresh_interval = self
                .config
                .update_instruments_interval_mins
                .filter(|&mins| mins > 0)
                .map(|mins| Duration::from_secs(mins.saturating_mul(60)));

            if poll_interval.is_some() || refresh_interval.is_some() {
                self.spawn_instrument_polling(&product_types, poll_interval, refresh_interval)?;
            }

            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Bybit data startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        setup_guard.disarm();
        self.session_established.store(true, Ordering::Release);
        log::info!("Connected: client_id={}", self.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        {
            let _publish_guard = self.instrument_publish_lock.lock();
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
        }

        for ws_client in &self.ws_clients {
            ws_client.begin_shutdown();
        }

        for ws_client in &mut self.ws_clients {
            if let Err(e) = ws_client.close().await {
                self.shutdown_errors.push(e.to_string());
            }
        }

        if let Err(e) = self.finish_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        self.clear_stream_subscriptions();
        self.instrument_status_subs.store(AHashSet::new());
        self.status_cache.store(AHashMap::new());
        self.instrument_subs.store(AHashSet::new());
        self.subscribe_all_instruments
            .store(false, Ordering::Relaxed);
        self.session_established.store(false, Ordering::Release);
        log::info!("Disconnected: client_id={}", self.client_id);

        if self.shutdown_errors.is_empty() {
            Ok(())
        } else {
            let errors = std::mem::take(&mut self.shutdown_errors);
            anyhow::bail!("Bybit data shutdown failed: {}", errors.join("; "))
        }
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Relaxed)
            && self.ws_clients.iter().all(BybitWebSocketClient::is_active)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    fn subscribe(&mut self, cmd: SubscribeCustomData) -> anyhow::Result<()> {
        let data_type = cmd.data_type.type_name();
        if data_type != "BybitLiquidation" {
            log::warn!("Unsupported custom data subscription: {data_type}");
            return Ok(());
        }

        let instrument_id = liquidation_instrument_id(&cmd.data_type, self.venue())?;
        let product_type = liquidation_product_type(instrument_id)?;

        let ws = self.get_ws_client_for_product(product_type)?.clone();

        if let Some(subscribed) = self.liquidation_subs.get_cloned(&instrument_id) {
            anyhow::ensure!(
                *subscribed == cmd.data_type,
                "Already subscribed to liquidations for {instrument_id} as {subscribed}"
            );
            return Ok(());
        }

        let subscription = Arc::new(cmd.data_type);
        self.liquidation_subs
            .insert(instrument_id, Arc::clone(&subscription));
        let liquidation_subs = Arc::clone(&self.liquidation_subs);

        self.spawn_ws(
            async move {
                if let Err(e) = ws.subscribe_liquidations(instrument_id).await {
                    // An unsubscribe that already removed this entry also released its reference
                    if remove_owned_subscription(&liquidation_subs, instrument_id, &subscription)
                        && let Err(e) = ws.unsubscribe_liquidations(instrument_id).await
                    {
                        log::warn!(
                            "Failed to unsubscribe after liquidation subscription error: {e}"
                        );
                    }

                    return Err(e).context("liquidations subscription");
                }

                Ok(())
            },
            "liquidation subscription",
        );

        Ok(())
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            if cmd.book_type != BookType::L2_MBP {
                anyhow::bail!("Bybit only supports L2_MBP order book deltas");
            }

            let product_type = Self::get_product_type_for_instrument(instrument_id);
            let default_depth = if product_type == BybitProductType::Option {
                BYBIT_OPTION_DEFAULT_ORDERBOOK_DEPTH
            } else {
                BYBIT_DEFAULT_ORDERBOOK_DEPTH
            };

            let depth = cmd.depth.map_or(default_depth, |d| d.get() as u32);

            validate_orderbook_depth(depth, product_type)?;

            let ws_client = self.get_ws_client_for_product(product_type)?.clone();

            if let Some(book) = self.book_subscriptions.load().get(&instrument_id) {
                let subscribed_depth = book.depth;
                anyhow::ensure!(
                    subscribed_depth == depth,
                    "Already subscribed to book depth {subscribed_depth} for {instrument_id}"
                );
                return Ok(());
            }

            let tasks = match self.command_tasks.spawner() {
                Ok(tasks) => tasks,
                Err(e) => {
                    log::warn!("Skipping Bybit data command after shutdown began: {e}");
                    return Ok(());
                }
            };

            spawn_subscription_task(
                instrument_id,
                depth,
                Arc::clone(&self.book_subscriptions),
                self.book_sync.clone(),
                ws_client,
                Duration::from_secs(self.config.book_snapshot_timeout_secs),
                &tasks,
            );

            Ok(())
        })
    }

    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.subscribe_quotes_member(instrument_id)
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.update_trade_subscription(instrument_id, true)
        })
    }

    fn subscribe_funding_rates(&mut self, cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let product_type = Self::get_product_type_for_instrument(instrument_id);
            if product_type == BybitProductType::Spot || product_type == BybitProductType::Option {
                anyhow::bail!("Funding rates not available for {product_type:?} instruments");
            }

            let guard = self.instruments.load();
            if let Some(instrument) = guard.get(&instrument_id)
                && !matches!(
                    instrument,
                    InstrumentAny::CryptoPerpetual(_) | InstrumentAny::PerpetualContract(_)
                )
            {
                anyhow::bail!("Funding rates only available for perpetuals, not {instrument_id}");
            }

            let ws_client = self.get_ws_client_for_product(product_type)?;
            self.update_ticker_subscription(ws_client, instrument_id, "funding", true)
        })
    }

    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let product_type = Self::get_product_type_for_instrument(instrument_id);
            if product_type == BybitProductType::Spot {
                anyhow::bail!("Mark prices not available for Spot instruments");
            }

            let ws_client = self.get_ws_client_for_product(product_type)?;
            self.update_ticker_subscription(ws_client, instrument_id, "mark_prices", true)
        })
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let product_type = Self::get_product_type_for_instrument(instrument_id);
            if product_type == BybitProductType::Spot {
                anyhow::bail!("Index prices not available for Spot instruments");
            }

            let ws_client = self.get_ws_client_for_product(product_type)?;
            self.update_ticker_subscription(ws_client, instrument_id, "index_prices", true)
        })
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            self.update_bar_subscription(bar_type, true)
        })
    }

    fn unsubscribe(&mut self, cmd: &UnsubscribeCustomData) -> anyhow::Result<()> {
        let data_type = cmd.data_type.type_name();
        if data_type != "BybitLiquidation" {
            log::warn!("Unsupported custom data unsubscription: {data_type}");
            return Ok(());
        }

        let instrument_id = liquidation_instrument_id(&cmd.data_type, self.venue())?;

        let Some(subscription) = self
            .liquidation_subs
            .get_cloned(&instrument_id)
            .filter(|subscribed| **subscribed == cmd.data_type)
        else {
            return Ok(());
        };

        let product_type = liquidation_product_type(instrument_id)?;

        let ws = self.get_ws_client_for_product(product_type)?.clone();

        // A failed subscribe may have removed the entry and released its reference already
        if !remove_owned_subscription(&self.liquidation_subs, instrument_id, &subscription) {
            return Ok(());
        }

        self.spawn_ws(
            async move {
                ws.unsubscribe_liquidations(instrument_id)
                    .await
                    .context("liquidations unsubscribe")
            },
            "liquidation unsubscribe",
        );

        Ok(())
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let product_type = Self::get_product_type_for_instrument(instrument_id);
            let ws = self.get_ws_client_for_product(product_type)?;

            let Some(book) = self.book_subscriptions.get_cloned(&instrument_id) else {
                return Ok(());
            };

            let ws = ws.clone();
            self.book_subscriptions.remove(&instrument_id);
            self.book_sync.remove(instrument_id);
            self.spawn_ws(
                async move {
                    ws.unsubscribe_book(instrument_id, &book)
                        .await
                        .context("orderbook unsubscribe")
                },
                "order book unsubscribe",
            );

            Ok(())
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_quotes_member(instrument_id)
        })
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.update_trade_subscription(instrument_id, false)
        })
    }

    fn unsubscribe_funding_rates(&mut self, cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let product_type = Self::get_product_type_for_instrument(instrument_id);

            let ws_client = self.get_ws_client_for_product(product_type)?;
            self.update_ticker_subscription(ws_client, instrument_id, "funding", false)
        })
    }

    fn unsubscribe_mark_prices(&mut self, cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let product_type = Self::get_product_type_for_instrument(instrument_id);

            let ws_client = self.get_ws_client_for_product(product_type)?;
            self.update_ticker_subscription(ws_client, instrument_id, "mark_prices", false)
        })
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let product_type = Self::get_product_type_for_instrument(instrument_id);

            let ws_client = self.get_ws_client_for_product(product_type)?;
            self.update_ticker_subscription(ws_client, instrument_id, "index_prices", false)
        })
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            self.update_bar_subscription(bar_type, false)
        })
    }

    fn subscribe_option_greeks(&mut self, cmd: SubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let product_type = BybitProductType::from_suffix(instrument_id.symbol.as_str())
                .unwrap_or(BybitProductType::Option);
            let ws = self.get_ws_client_for_product(product_type)?;
            self.update_ticker_subscription(ws, instrument_id, "option_greeks", true)
        })
    }

    fn unsubscribe_option_greeks(&mut self, cmd: &UnsubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let product_type = BybitProductType::from_suffix(instrument_id.symbol.as_str())
                .unwrap_or(BybitProductType::Option);
            let ws = self.get_ws_client_for_product(product_type)?;
            self.update_ticker_subscription(ws, instrument_id, "option_greeks", false)
        })
    }

    fn subscribe_instruments(&mut self, cmd: SubscribeInstruments) -> anyhow::Result<()> {
        log::debug!(
            "subscribe_instruments: {venue} (definition updates detected via periodic instrument info polling)",
            venue = cmd.venue,
        );
        self.subscribe_all_instruments
            .store(true, Ordering::Relaxed);
        Ok(())
    }

    fn subscribe_instrument(&mut self, cmd: SubscribeInstrument) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!(
                "subscribe_instrument: {instrument_id} (definition updates detected via periodic instrument info polling)",
            );
            self.instrument_subs.insert(instrument_id);
            Ok(())
        })
    }

    fn unsubscribe_instruments(&mut self, cmd: &UnsubscribeInstruments) -> anyhow::Result<()> {
        log::debug!("unsubscribe_instruments: {venue}", venue = cmd.venue);
        self.subscribe_all_instruments
            .store(false, Ordering::Relaxed);
        Ok(())
    }

    fn unsubscribe_instrument(&mut self, cmd: &UnsubscribeInstrument) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!("unsubscribe_instrument: {instrument_id}");
            self.instrument_subs.remove(&instrument_id);
            Ok(())
        })
    }

    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!(
                "subscribe_instrument_status: {instrument_id} (status changes detected via periodic instrument info polling)",
            );
            self.instrument_status_subs.insert(instrument_id);

            if let Some(action) = self.status_cache.load().get(&instrument_id).copied() {
                let ts = self.clock.get_time_ns();
                emit_status(&self.data_sender, instrument_id, action, ts, ts);
            }

            Ok(())
        })
    }

    fn unsubscribe_instrument_status(
        &mut self,
        cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!("unsubscribe_instrument_status: {instrument_id}",);
            self.instrument_status_subs.remove(&instrument_id);
            Ok(())
        })
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        let http = self.http_client.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let venue = self.venue();
        let start = request.start;
        let end = request.end;
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        let publish = start.is_none() && end.is_none();

        let product_types = self.config.effective_product_types().to_vec();

        self.spawn_request(
            "instrument collection request",
            request_id,
            publish,
            move |cancel, completion| async move {
                let mut collection =
                    RequestCollection::new(completion, move |result, instruments| {
                        collection_response(result, instruments, |instruments| {
                            DataResponse::Instruments(InstrumentsResponse::new(
                                request_id,
                                client_id,
                                venue,
                                instruments,
                                start_nanos,
                                end_nanos,
                                clock.get_time_ns(),
                                params,
                            ))
                        })
                    });

                let result = async {
                    for product_type in product_types {
                        http.collect_instruments(
                            product_type,
                            None,
                            None,
                            CollectionMode::DataRequest(&cancel),
                            &mut collection.data,
                        )
                        .await
                        .with_context(|| {
                            format!("failed to fetch Bybit instruments for {product_type:?}")
                        })?;
                    }

                    Ok(())
                }
                .await;

                collection.finish(result)
            },
        )
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let start = request.start;
        let end = request.end;
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        let publish = start.is_none() && end.is_none();

        let product_type = BybitProductType::from_suffix(instrument_id.symbol.as_str())
            .unwrap_or(BybitProductType::Linear);
        let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str()).to_string();

        self.spawn_request(
            "instrument request",
            request_id,
            publish,
            move |cancel, _| async move {
                let mut instruments = Vec::new();
                http.collect_instruments(
                    product_type,
                    Some(raw_symbol),
                    None,
                    CollectionMode::DataRequest(&cancel),
                    &mut instruments,
                )
                .await
                .with_context(|| format!("failed to fetch Bybit instrument {instrument_id}"))?;

                let instrument = instruments
                    .into_iter()
                    .find(|instrument| instrument.id() == instrument_id)
                    .with_context(|| format!("Bybit instrument not found: {instrument_id}"))?;

                Ok(DataResponse::Instrument(Box::new(InstrumentResponse::new(
                    request_id,
                    client_id,
                    instrument_id,
                    instrument,
                    start_nanos,
                    end_nanos,
                    clock.get_time_ns(),
                    params,
                ))))
            },
        )
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let depth = request
            .depth
            .map(|depth| u32::try_from(depth.get()).unwrap_or(u32::MAX));
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;

        let product_type = BybitProductType::from_suffix(instrument_id.symbol.as_str())
            .unwrap_or(BybitProductType::Linear);

        self.spawn_request(
            "book snapshot request",
            request_id,
            false,
            move |cancel, _| async move {
                let deltas = cancel
                    .run_until_cancelled(http.request_orderbook_snapshot(
                        product_type,
                        instrument_id,
                        depth,
                    ))
                    .await
                    .context("Bybit book snapshot request cancelled")?
                    .with_context(|| {
                        format!("failed to request Bybit book snapshot for {instrument_id}")
                    })?;

                let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
                book.apply_deltas(&deltas).with_context(|| {
                    format!("failed to apply Bybit book snapshot for {instrument_id}")
                })?;

                Ok(DataResponse::Book(BookResponse::new(
                    request_id,
                    client_id,
                    instrument_id,
                    book,
                    None,
                    None,
                    clock.get_time_ns(),
                    params,
                )))
            },
        )
    }

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        let product_type = BybitProductType::from_suffix(instrument_id.symbol.as_str())
            .unwrap_or(BybitProductType::Linear);

        self.spawn_request(
            "trade request",
            request_id,
            false,
            move |cancel, _| async move {
                let mut trades = Vec::new();
                let result = http
                    .collect_trades(
                        product_type,
                        instrument_id,
                        limit,
                        CollectionMode::DataRequest(&cancel),
                        &mut trades,
                    )
                    .await
                    .with_context(|| format!("failed to request Bybit trades for {instrument_id}"));

                collection_response(result, trades, |trades| {
                    DataResponse::Trades(TradesResponse::new(
                        request_id,
                        client_id,
                        instrument_id,
                        trades,
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ))
                })
            },
        )
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;
        ensure_supported_historical_bar_price_type(bar_type)?;

        let http = self.http_client.clone();
        let bars_timestamp_on_close = self.config.bars_timestamp_on_close;
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        let instrument_id = bar_type.instrument_id();
        let product_type = BybitProductType::from_suffix(instrument_id.symbol.as_str())
            .unwrap_or(BybitProductType::Linear);

        self.spawn_request(
            "bar request",
            request_id,
            false,
            move |cancel, completion| async move {
                let mut collection = RequestCollection::new(completion, move |result, bars| {
                    collection_response(result, finish_bars(bars, limit), |bars| {
                        DataResponse::Bars(BarsResponse::new(
                            request_id,
                            client_id,
                            bar_type,
                            bars,
                            start_nanos,
                            end_nanos,
                            clock.get_time_ns(),
                            params,
                        ))
                    })
                });

                let result = http
                    .collect_bars(
                        product_type,
                        bar_type,
                        (start, end),
                        limit,
                        bars_timestamp_on_close,
                        CollectionMode::DataRequest(&cancel),
                        &mut collection.data,
                    )
                    .await
                    .with_context(|| format!("failed to request Bybit bars for {bar_type}"));

                collection.finish(result)
            },
        )
    }

    fn request_funding_rates(&self, request: RequestFundingRates) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        let product_type = BybitProductType::from_suffix(instrument_id.symbol.as_str())
            .unwrap_or(BybitProductType::Linear);

        if product_type == BybitProductType::Spot || product_type == BybitProductType::Option {
            anyhow::bail!("Funding rates not available for {product_type} instruments");
        }

        self.spawn_request(
            "funding rate request",
            request_id,
            false,
            move |cancel, completion| async move {
                let mut collection =
                    RequestCollection::new(completion, move |result, history: FundingHistory| {
                        let (rates, result) = history.finish(result, limit);
                        collection_response(result, rates, |rates| {
                            DataResponse::FundingRates(FundingRatesResponse::new(
                                request_id,
                                client_id,
                                instrument_id,
                                rates,
                                start_nanos,
                                end_nanos,
                                clock.get_time_ns(),
                                params,
                            ))
                        })
                    });

                let result = http
                    .collect_funding_rates(
                        product_type,
                        instrument_id,
                        (start, end),
                        limit,
                        CollectionMode::DataRequest(&cancel),
                        &mut collection.data,
                    )
                    .await
                    .with_context(|| {
                        format!("failed to request Bybit funding rates for {instrument_id}")
                    });

                collection.finish(result)
            },
        )
    }

    fn request_option_chain_reference_price(
        &self,
        request: RequestOptionChainReferencePrice,
    ) -> anyhow::Result<()> {
        let series_id = request.series_id;
        let instrument_id = request.instrument_id;
        anyhow::ensure!(
            series_id.venue == *BYBIT_VENUE,
            "invalid Bybit option series venue for {series_id}"
        );
        anyhow::ensure!(
            instrument_id.venue == *BYBIT_VENUE,
            "invalid Bybit option instrument venue for {instrument_id}"
        );
        let raw_symbol = instrument_id
            .symbol
            .inner()
            .as_str()
            .strip_suffix(BybitProductType::Option.suffix())
            .filter(|symbol| !symbol.is_empty())
            .with_context(|| format!("invalid Bybit option symbol for {instrument_id}"))?;
        let http_client = self.http_client.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id());
        let params = request.params;
        let clock = self.clock;

        self.spawn_request(
            "option-chain reference price request",
            request_id,
            false,
            move |cancel, _| async move {
                let price = cancel
                    .run_until_cancelled(
                        http_client.request_option_chain_reference_price(raw_symbol),
                    )
                    .await
                    .context("Bybit option-chain reference price request cancelled")?
                    .with_context(|| {
                        format!("Bybit option-chain reference price request failed for {series_id}")
                    })?;

                Ok(DataResponse::OptionChainReferencePrice(
                    OptionChainReferencePriceResponse::new(
                        request_id,
                        client_id,
                        series_id,
                        price,
                        clock.get_time_ns(),
                        params,
                    ),
                ))
            },
        )
    }
}

struct RequestFailure {
    error: anyhow::Error,
    response: Option<Box<DataResponse>>,
}

impl From<anyhow::Error> for RequestFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            response: None,
        }
    }
}

struct RequestCompletion {
    request_id: UUID4,
    description: &'static str,
    sender: EventSender<DataEvent>,
    admitted: AtomicBool,
    completed: AtomicBool,
    partial: parking_lot::Mutex<Option<Box<DataResponse>>>,
}

impl RequestCompletion {
    fn cancellation_error(&self) -> anyhow::Error {
        anyhow::anyhow!("Bybit {} cancelled before completion", self.description)
    }

    fn complete(&self, result: Result<DataResponse, RequestFailure>) {
        self.completed.store(true, Ordering::Relaxed);

        let event = match result {
            Ok(response) => DataEvent::Response(response),
            Err(failure) => DataEvent::RequestFailed(DataRequestFailed {
                request_id: self.request_id,
                reason: format!("{:#}", failure.error),
                response: failure.response.map(|response| *response),
            }),
        };

        if let Err(e) = self.sender.send(event) {
            log::error!(
                "Failed to complete Bybit {} {}: {e}",
                self.description,
                self.request_id
            );
        }
    }
}

impl Drop for RequestCompletion {
    fn drop(&mut self) {
        if *self.admitted.get_mut() && !*self.completed.get_mut() {
            let response = self.partial.get_mut().take();
            self.complete(Err(RequestFailure {
                error: self.cancellation_error(),
                response,
            }));
        }
    }
}

struct RequestCollection<T, F>
where
    T: Default,
    F: FnOnce(anyhow::Result<()>, T) -> Result<DataResponse, RequestFailure>,
{
    data: T,
    completion: Arc<RequestCompletion>,
    respond: Option<F>,
}

impl<T, F> RequestCollection<T, F>
where
    T: Default,
    F: FnOnce(anyhow::Result<()>, T) -> Result<DataResponse, RequestFailure>,
{
    fn new(completion: Arc<RequestCompletion>, respond: F) -> Self {
        Self {
            data: T::default(),
            completion,
            respond: Some(respond),
        }
    }

    fn finish(mut self, result: anyhow::Result<()>) -> Result<DataResponse, RequestFailure> {
        let respond = self
            .respond
            .take()
            .expect("request collection responds once");
        respond(result, std::mem::take(&mut self.data))
    }
}

impl<T, F> Drop for RequestCollection<T, F>
where
    T: Default,
    F: FnOnce(anyhow::Result<()>, T) -> Result<DataResponse, RequestFailure>,
{
    fn drop(&mut self) {
        if let Some(respond) = self.respond.take()
            && let Err(failure) = respond(
                Err(self.completion.cancellation_error()),
                std::mem::take(&mut self.data),
            )
        {
            *self.completion.partial.lock() = failure.response;
        }
    }
}

fn partial_collection(response: DataResponse) -> Option<Box<DataResponse>> {
    let nonempty = match &response {
        DataResponse::Instruments(response) => !response.data.is_empty(),
        DataResponse::Trades(response) => !response.data.is_empty(),
        DataResponse::Bars(response) => !response.data.is_empty(),
        DataResponse::FundingRates(response) => !response.data.is_empty(),
        _ => false,
    };

    nonempty.then(|| Box::new(response))
}

fn collection_response<T>(
    result: anyhow::Result<()>,
    rows: Vec<T>,
    response: impl FnOnce(Vec<T>) -> DataResponse,
) -> Result<DataResponse, RequestFailure> {
    match result {
        Ok(()) => Ok(response(rows)),
        Err(e) => Err(RequestFailure {
            error: e,
            response: (!rows.is_empty()).then(|| Box::new(response(rows))),
        }),
    }
}

type QuoteSubscriptions = AtomicMap<InstrumentId, Arc<QuoteSubscription>>;

#[derive(Debug)]
struct QuoteSubscription {
    book: BookSubscription,
    cancel: CancellationToken,
}

impl QuoteSubscription {
    fn new(cancel: CancellationToken) -> Self {
        Self {
            book: BookSubscription::new(BYBIT_QUOTE_DEPTH),
            cancel,
        }
    }
}

impl BybitDataClient {
    fn subscribe_quotes_member(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        let product_type = Self::get_product_type_for_instrument(instrument_id);
        let ws_client = self.get_ws_client_for_product(product_type)?;
        if product_type == BybitProductType::Option {
            return self.update_ticker_subscription(ws_client, instrument_id, "quotes", true);
        }

        self.subscribe_orderbook_quote(instrument_id, ws_client.clone());
        Ok(())
    }

    fn subscribe_orderbook_quote(
        &self,
        instrument_id: InstrumentId,
        ws_client: BybitWebSocketClient,
    ) {
        if self.quote_subs.contains_key(&instrument_id) {
            return;
        }

        let tasks = match self.command_tasks.spawner() {
            Ok(tasks) => tasks,
            Err(e) => {
                log::warn!("Skipping Bybit quote subscription after shutdown began: {e}");
                return;
            }
        };

        let quote = QuoteSubscription::new(tasks.cancellation_token());
        let quote = Arc::new(quote);

        self.quote_subs.insert(instrument_id, Arc::clone(&quote));
        let quote_subs = Arc::clone(&self.quote_subs);

        let task = async move {
            if let Err(e) = ws_client
                .subscribe_quote(instrument_id, &quote.book, &quote.cancel)
                .await
            {
                remove_owned_subscription(&quote_subs, instrument_id, &quote);
                log::error!("Order book quote subscription failed for {instrument_id}: {e}");
            }
        };

        if let Err(e) = tasks.spawn(task) {
            self.quote_subs.remove(&instrument_id);
            log::warn!("Skipping Bybit quote subscription after shutdown began: {e}");
        }
    }

    fn unsubscribe_quotes_member(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        let product_type = Self::get_product_type_for_instrument(instrument_id);
        let ws_client = self.get_ws_client_for_product(product_type)?;
        if product_type == BybitProductType::Option {
            return self.update_ticker_subscription(ws_client, instrument_id, "quotes", false);
        }

        let Some(quote) = self.quote_subs.get_cloned(&instrument_id) else {
            return Ok(());
        };

        quote.cancel.cancel();
        self.quote_subs.remove(&instrument_id);
        let ws_client = ws_client.clone();
        self.spawn_ws(
            async move {
                ws_client
                    .unsubscribe_book(instrument_id, &quote.book)
                    .await
                    .context("orderbook unsubscribe for quotes")
            },
            "quote unsubscribe (orderbook)",
        );

        Ok(())
    }

    fn ensure_subscription_admission(&self, subscribe: bool) -> anyhow::Result<()> {
        anyhow::ensure!(
            !subscribe || self.command_tasks.is_open(),
            "Bybit data command task admission is closed"
        );
        Ok(())
    }

    fn update_trade_subscription(
        &self,
        instrument_id: InstrumentId,
        subscribe: bool,
    ) -> anyhow::Result<()> {
        let product_type = Self::get_product_type_for_instrument(instrument_id);
        let ws_client = self.get_ws_client_for_product(product_type)?;
        self.ensure_subscription_admission(subscribe)?;

        if product_type == BybitProductType::Option
            && self.trade_subs.contains(&instrument_id) == subscribe
        {
            return Ok(());
        }

        ws_client.queue_trade_subscription(instrument_id, subscribe, |active| {
            if active {
                self.trade_subs.insert(instrument_id);
            } else {
                self.trade_subs.remove(&instrument_id);
            }
        })?;

        Ok(())
    }

    fn update_bar_subscription(&self, bar_type: BarType, subscribe: bool) -> anyhow::Result<()> {
        let interval = live_bar_type_to_bybit_interval(bar_type, None)?;
        let product_type = Self::get_product_type_for_instrument(bar_type.instrument_id());
        let ws_client = self.get_ws_client_for_product(product_type)?;
        self.ensure_subscription_admission(subscribe)?;
        ws_client.queue_bar_subscription(bar_type, interval, subscribe)?;
        Ok(())
    }

    fn update_ticker_subscription(
        &self,
        ws_client: &BybitWebSocketClient,
        instrument_id: InstrumentId,
        consumer: &'static str,
        subscribe: bool,
    ) -> anyhow::Result<()> {
        self.ensure_subscription_admission(subscribe)?;

        let subs = self.ticker_subs.load();
        let consumers = subs.get(&instrument_id);
        let change_reference = if subscribe {
            consumers.is_none()
        } else {
            consumers.is_some_and(|consumers| consumers.len() == 1 && consumers.contains(consumer))
        };

        let is_member = || {
            self.ticker_subs
                .load()
                .get(&instrument_id)
                .is_some_and(|consumers| consumers.contains(consumer))
        };

        let publish = |active| {
            match (consumer, active) {
                ("quotes", _) => {
                    self.last_quotes.remove(&instrument_id);
                }
                ("funding", _) if active != is_member() => {
                    self.funding_delivered.remove(&instrument_id);
                }
                ("option_greeks", true) => {
                    self.option_greeks_subs.insert(instrument_id);
                }
                ("option_greeks", false) => {
                    self.option_greeks_subs.remove(&instrument_id);
                }
                _ => {}
            }

            self.ticker_subs.rcu(|subs| {
                if active {
                    subs.entry(instrument_id).or_default().insert(consumer);
                } else if let Some(consumers) = subs.get_mut(&instrument_id) {
                    consumers.remove(consumer);

                    if consumers.is_empty() {
                        subs.remove(&instrument_id);
                    }
                }
            });
        };

        if change_reference {
            ws_client.queue_ticker_subscription(instrument_id, subscribe, publish)?;

            // Another instrument ID can hold the same topic, which then needs no command
            if is_member() != subscribe {
                publish(subscribe);
            }
        } else {
            if subscribe && ws_client.product_type() != Some(BybitProductType::Option) {
                ws_client.ensure_subscription_admission()?;
            }

            publish(subscribe);
        }

        Ok(())
    }
}

#[cfg(test)]
#[path = "../benches"]
pub(crate) mod tests {
    // These routines are exercised by Criterion, not the unit-test harness
    #[allow(dead_code)]
    #[path = "quotes/mod.rs"]
    pub(crate) mod benchmarks;

    use std::{num::NonZeroUsize, process::Command, sync::Arc, time::Duration};

    use ahash::{AHashMap, AHashSet};
    use dashmap::DashMap;
    use futures_util::StreamExt;
    use nautilus_common::{
        clients::DataClient,
        live::{dst::time::Instant, runner::set_data_event_sender},
        messages::{
            DataEvent,
            data::{
                DataResponse, InstrumentsResponse, SubscribeBars, SubscribeBookDeltas,
                SubscribeCustomData, SubscribeFundingRates, SubscribeIndexPrices,
                SubscribeMarkPrices, SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades,
                SubscriptionError, UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeCustomData,
                UnsubscribeFundingRates, UnsubscribeIndexPrices, UnsubscribeMarkPrices,
                UnsubscribeOptionGreeks, UnsubscribeQuotes, UnsubscribeTrades,
            },
        },
        testing::wait_until_async,
    };
    use nautilus_core::{
        AtomicMap, AtomicSet, Params, UUID4, UnixNanos,
        time::{AtomicTime, get_atomic_clock_realtime},
    };
    use nautilus_live::{
        book::snapshot::SnapshotGate,
        task::{TaskGroup, TaskSpawner},
    };
    use nautilus_model::{
        data::{BarType, CustomData, Data, DataType, MarkPriceUpdate, QuoteTick},
        enums::{AggressorSide, BookAction, BookType, PositionSide},
        identifiers::InstrumentId,
        instruments::{Instrument, InstrumentAny},
        types::{Price, Quantity},
    };
    #[cfg(feature = "python")]
    use pyo3::types::{PyAnyMethods, PyDictMethods};
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use serde_json::{Value, json};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::WebSocketStream;
    use tokio_util::sync::CancellationToken;
    use ustr::Ustr;

    use super::{
        BybitDataClient, BybitHttpClient, FundingCacheEntry, QuoteSubscription, QuoteSubscriptions,
        apply_instrument_definitions, handle_orderbook_deltas, handle_ws_message,
        remove_owned_subscription, validate_orderbook_depth,
    };
    use crate::{
        book::{recovery::BookSubscriptions, sync::BookSyncTracker},
        common::{
            consts::{BYBIT_CLIENT_ID, BYBIT_VENUE},
            credential::Credential,
            enums::{BybitEnvironment, BybitProductType, BybitSymbolType},
            parse::{parse_inverse_instrument, parse_linear_instrument, parse_option_instrument},
            rate_limit::BYBIT_OPTION_SUBSCRIPTION_LIMIT,
            testing::{eth_option_definition, load_test_json},
        },
        config::BybitDataClientConfig,
        data_types::BybitLiquidation,
        http::models::{
            BybitInstrumentInverseResponse, BybitInstrumentLinearResponse,
            BybitInstrumentOptionResponse,
        },
        websocket::{
            client::{
                BookSubscription, BybitWebSocketClient,
                tests::{
                    accept_option_socket, await_option_responses, book_command_channel,
                    option_response, option_subscription_state, receive_option_request,
                    send_option_frame,
                },
            },
            handler::HandlerCommand,
            messages::{
                BybitWsKlineMsg, BybitWsLiquidationMsg, BybitWsMessage, BybitWsOrderbookDepthMsg,
                BybitWsTickerLinearMsg, BybitWsTickerOptionMsg, BybitWsTradeMsg,
            },
        },
    };

    fn linear_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        parse_linear_instrument(instrument, ts, ts).unwrap()
    }

    #[rstest]
    #[case::empty(false)]
    #[case::partial(true)]
    #[tokio::test]
    async fn test_forced_request_drop_completes_admitted_work(#[case] retain: bool) {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(sender);
        let client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let request_id = UUID4::new();
        let instrument = linear_instrument();
        let expected_id = instrument.id();
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        let (entered, started) = tokio::sync::oneshot::channel();
        client
            .spawn_request(
                "instrument collection request",
                request_id,
                true,
                move |_, completion| async move {
                    let mut collection =
                        super::RequestCollection::new(completion, move |result, instruments| {
                            super::collection_response(result, instruments, |instruments| {
                                DataResponse::Instruments(InstrumentsResponse::new(
                                    request_id,
                                    *BYBIT_CLIENT_ID,
                                    *BYBIT_VENUE,
                                    instruments,
                                    None,
                                    None,
                                    ts,
                                    None,
                                ))
                            })
                        });

                    if retain {
                        collection.data.push(instrument);
                    }

                    entered.send(()).unwrap();
                    collection.finish(std::future::pending().await)
                },
            )
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), started)
            .await
            .unwrap()
            .unwrap();
        drop(client);

        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected a failed request, received {event:?}");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(
            failure.reason,
            "Bybit instrument collection request cancelled before completion"
        );

        if retain {
            let Some(DataResponse::Instruments(response)) = failure.response else {
                panic!("expected the completed portion of the instrument collection");
            };

            assert_eq!(response.correlation_id, request_id);
            assert_eq!(
                response.data.iter().map(Instrument::id).collect::<Vec<_>>(),
                [expected_id]
            );
        } else {
            assert!(failure.response.is_none());
        }

        assert!(events.try_recv().is_err());
    }

    #[rstest]
    #[case::success(None, "Bybit instruments request cancelled")]
    #[case::partial(Some("later page failed"), "later page failed")]
    #[tokio::test]
    async fn test_cancelled_instrument_publication_retains_completed_collection(
        #[case] collection_error: Option<&'static str>,
        #[case] failure_message: &str,
    ) {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(sender);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let instrument = linear_instrument();
        let request_id = UUID4::new();
        let ts = UnixNanos::new(1_700_000_000_000_000_000);

        let response = InstrumentsResponse::new(
            request_id,
            *BYBIT_CLIENT_ID,
            *BYBIT_VENUE,
            vec![instrument.clone()],
            None,
            None,
            ts,
            None,
        );

        client
            .spawn_request(
                "instruments request",
                request_id,
                true,
                move |cancel, _| async move {
                    cancel.cancel();
                    let response = DataResponse::Instruments(response);

                    match collection_error {
                        Some(error) => Err(super::RequestFailure {
                            error: anyhow::anyhow!(error),
                            response: Some(Box::new(response)),
                        }),
                        None => Ok(response),
                    }
                },
            )
            .unwrap();

        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        client.disconnect().await.unwrap();

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected a failed request, received {event:?}");
        };

        let Some(DataResponse::Instruments(response)) = failure.response else {
            panic!("expected the validated definitions in the failure response");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, failure_message);
        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.data, [instrument]);
        assert!(client.instruments.load().is_empty());
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    #[case::changed(json!({"tags": ["ST"]}), json!({"tags": ["newTag", "ST"]}), true)]
    #[case::empty_added(json!({}), json!({"tags": []}), true)]
    #[case::removed(json!({"tags": ["ST"]}), json!({}), true)]
    #[case::unchanged(
        json!({"tags": ["ST"], "full_name": "Before"}),
        json!({"tags": ["ST"], "full_name": "After"}),
        false,
    )]
    #[tokio::test]
    async fn test_instrument_refresh_publishes_changed_tags(
        #[case] previous_info: Value,
        #[case] next_info: Value,
        #[case] publishes: bool,
    ) {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let http = BybitHttpClient::new(None, 1, 0, 1000, 10_000, 5_000, None).unwrap();
        let cache = AtomicMap::new();
        let base = linear_instrument();
        let id = base.id();
        let next_ts = UnixNanos::new(base.ts_init().as_u64() + 1);
        let next_info: Params = serde_json::from_value(next_info).unwrap();
        let previous_info: Params = serde_json::from_value(previous_info).unwrap();

        for (ts, info) in [
            (base.ts_init(), previous_info),
            (next_ts, next_info.clone()),
        ] {
            let mut instrument = base.clone();

            let InstrumentAny::CryptoPerpetual(definition) = &mut instrument else {
                panic!("expected a linear perpetual instrument");
            };

            definition.ts_init = ts;
            definition.info = Some(info);
            apply_instrument_definitions(
                &http,
                &cache,
                &sender,
                &[instrument],
                &mut AHashMap::new(),
                false,
                get_atomic_clock_realtime(),
            );
        }

        let DataEvent::Data(Data::Instrument(initial)) = events.try_recv().unwrap() else {
            panic!("expected the initial instrument definition");
        };

        let refreshed = match events.try_recv() {
            Ok(DataEvent::Data(Data::Instrument(instrument))) => Some(instrument),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => None,
            other => panic!("unexpected refresh event: {other:?}"),
        };

        assert_eq!(initial.id(), id);
        assert_eq!(
            refreshed.as_deref().map(|definition| (
                definition.id(),
                definition.ts_init(),
                definition.info()
            )),
            publishes.then_some((id, next_ts, Some(&next_info))),
        );
        assert_eq!(
            events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );

        for cached in [
            cache.get_cloned(&id).unwrap(),
            http.get_instrument(&id.symbol.inner()).unwrap(),
        ] {
            assert_eq!(cached.ts_init(), next_ts);
            assert_eq!(cached.info(), Some(&next_info));
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_stale_instrument_update_keeps_newer_parser_definitions() {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(sender);
        let client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let instrument = linear_instrument();
        let id = instrument.id();
        let expected_increment = instrument.price_increment();
        let mut unchanged = instrument.clone();

        let InstrumentAny::CryptoPerpetual(definition) = &mut unchanged else {
            panic!("expected a linear perpetual instrument");
        };

        definition.ts_init = UnixNanos::new(instrument.ts_init().as_u64() + 2);
        let accepted_at = definition.ts_init;
        let mut stale = instrument.clone();

        let InstrumentAny::CryptoPerpetual(definition) = &mut stale else {
            panic!("expected a linear perpetual instrument");
        };

        definition.ts_init = UnixNanos::new(instrument.ts_init().as_u64() + 1);
        definition.price_precision = 2;
        definition.price_increment = Price::from("0.05");

        for incoming in [instrument, unchanged, stale] {
            apply_instrument_definitions(
                &client.http_client,
                &client.instruments,
                &client.data_sender,
                &[incoming],
                &mut client.instrument_publish_lock.lock(),
                false,
                client.clock,
            );
        }

        let DataEvent::Data(Data::Instrument(published)) = events.try_recv().unwrap() else {
            panic!("expected a live instrument definition");
        };

        assert_eq!(published.id(), id);
        assert_eq!(published.price_increment(), expected_increment);
        assert_eq!(
            events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        for cached in [
            client.instruments.get_cloned(&id).unwrap(),
            client
                .http_client
                .get_instrument(&id.symbol.inner())
                .unwrap(),
        ] {
            assert_eq!(cached.ts_init(), accepted_at);
            assert_eq!(cached.price_increment(), expected_increment);
        }
    }

    #[rstest]
    #[case::stepped(true)]
    #[case::scalar_fallback(false)]
    fn test_option_price_step_boundaries_refresh_parser_caches(#[case] stepped: bool) {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let http = BybitHttpClient::new(None, 1, 0, 1000, 10_000, 5_000, None).unwrap();
        let execution = BybitHttpClient::new(None, 1, 0, 1000, 10_000, 5_000, None).unwrap();
        let cache = AtomicMap::new();
        let mut confirmations = AHashMap::new();
        let clock = AtomicTime::new(false, 0.into());
        let mut previous = eth_option_definition();
        let mut changed = previous.clone();
        if stepped {
            let steps = changed.price_filter.tick_size_step.as_mut().unwrap();
            steps[0].max = "4".to_string();
            steps[1].min = "4".to_string();
        } else {
            previous.price_filter.tick_size_step = None;
            changed.price_filter.tick_size_step = None;
            previous.price_filter.scalar.tick_size = "0.01".to_string();
        }

        let mut apply = |request_start, publication_time, definition| {
            clock.set_time(UnixNanos::new(publication_time));
            let ts = UnixNanos::new(request_start);
            let instrument = parse_option_instrument(definition, ts, ts).unwrap();
            apply_instrument_definitions(
                &http,
                &cache,
                &sender,
                &[instrument],
                &mut confirmations,
                false,
                &clock,
            );
        };

        apply(1, 1, &previous);

        let DataEvent::Data(Data::Instrument(initial)) = events.try_recv().unwrap() else {
            panic!("expected the initial instrument definition");
        };

        let instrument_id = initial.id();
        let bootstrap = UnixNanos::new(5);
        let bootstrap = parse_option_instrument(&previous, bootstrap, bootstrap).unwrap();
        execution.cache_instruments(&[bootstrap]);

        apply(2, 10, &changed);

        let DataEvent::Data(Data::Instrument(refreshed)) = events.try_recv().unwrap() else {
            panic!("expected the changed option instrument definition");
        };

        execution.cache_execution_instrument(&refreshed);
        let price = Some(Price::from("4.79"));
        let product = BybitProductType::Option;
        execution
            .validate_order_price(product, instrument_id, price)
            .unwrap();

        assert_eq!(refreshed.id(), instrument_id);
        assert_eq!(refreshed.ts_init(), UnixNanos::new(2));

        if stepped {
            let steps = refreshed.info().unwrap().get("tick_size_steps").unwrap();
            assert_eq!(refreshed.price_precision(), initial.price_precision());
            assert_eq!(refreshed.price_increment(), initial.price_increment());
            assert_eq!(steps[0]["max"], "4");
            assert_eq!(steps[1]["min"], "4");
        } else {
            assert_eq!(refreshed.price_precision(), 1);
            assert_eq!(refreshed.price_increment(), Price::from("0.1"));
            assert!(refreshed.info().is_none());
        }

        apply(1, 11, &previous);
        apply(3, 12, &changed);
        apply(10, 13, &changed);
        assert_eq!(
            events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        apply(11, 14, &changed);

        let DataEvent::Data(Data::Instrument(confirmed)) = events.try_recv().unwrap() else {
            panic!("expected the option price band confirmation");
        };

        execution.cache_execution_instrument(&confirmed);
        assert_eq!(confirmed.info(), refreshed.info());
        assert_eq!(confirmed.ts_init(), UnixNanos::new(11));
        assert_eq!(
            execution
                .validate_order_price(product, instrument_id, price)
                .unwrap_err()
                .to_string(),
            "Bybit option price 4.79 must be a multiple of tick size 0.1"
        );

        apply(12, 15, &changed);
        apply(4, 16, &previous);
        assert_eq!(
            events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(confirmations.is_empty());

        let stale = parse_option_instrument(&previous, 3.into(), 3.into()).unwrap();
        http.cache_instruments(&[stale]);

        for cached in [
            cache.get_cloned(&instrument_id).unwrap(),
            http.get_instrument(&instrument_id.symbol.inner()).unwrap(),
        ] {
            assert_eq!(cached.ts_init(), UnixNanos::new(12));
            assert_eq!(cached.info(), refreshed.info());
        }
    }

    #[rstest]
    #[case::expired(true)]
    #[case::removed(false)]
    fn test_option_price_confirmation_expires_with_definition(#[case] expired: bool) {
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let http = BybitHttpClient::new(None, 1, 0, 1000, 10_000, 5_000, None).unwrap();
        let cache = AtomicMap::new();
        let definition = eth_option_definition();
        let previous = parse_option_instrument(&definition, 1.into(), 1.into()).unwrap();
        let instrument_id = previous.id();
        let mut confirmations = AHashMap::from_iter([(instrument_id, 1.into())]);

        let now = if expired {
            let expiration = previous.expiration_ns().unwrap();
            cache.insert(instrument_id, previous);
            expiration
        } else {
            2.into()
        };

        let current = parse_option_instrument(&definition, now, now).unwrap();

        apply_instrument_definitions(
            &http,
            &cache,
            &sender,
            &[current],
            &mut confirmations,
            false,
            &AtomicTime::new(false, now),
        );

        assert!(confirmations.is_empty());
    }

    fn tradfi_linear_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let mut instrument = response.result.list[0].clone();
        instrument.symbol_type = Some(BybitSymbolType::Stock);
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        parse_linear_instrument(&instrument, ts, ts).unwrap()
    }

    fn linear_instruments() -> Vec<InstrumentAny> {
        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        response
            .result
            .list
            .iter()
            .map(|instrument| parse_linear_instrument(instrument, ts, ts).unwrap())
            .collect()
    }

    fn option_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_option.json");
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        parse_option_instrument(instrument, ts, ts).unwrap()
    }

    async fn connect_option_data_client() -> (
        BybitDataClient,
        TcpListener,
        WebSocketStream<TcpStream>,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        let (tx, events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let mut client = BybitDataClient::new(
            *BYBIT_CLIENT_ID,
            BybitDataClientConfig {
                product_types: vec![BybitProductType::Option],
                base_url_ws_public: Some(format!("ws://{}", listener.local_addr().unwrap())),
                ..Default::default()
            },
        )
        .unwrap();

        let (connected, socket) = tokio::join!(
            client.ws_clients[0].connect(),
            accept_option_socket(&listener)
        );
        connected.unwrap();
        (client, listener, socket, events)
    }

    fn build_instruments(instruments: &[InstrumentAny]) -> AHashMap<InstrumentId, InstrumentAny> {
        let mut map = AHashMap::new();
        for inst in instruments {
            map.insert(inst.id(), inst.clone());
        }
        map
    }

    #[expect(clippy::type_complexity)]
    fn empty_subs() -> (
        Arc<AtomicSet<InstrumentId>>,
        Arc<AtomicMap<InstrumentId, AHashSet<&'static str>>>,
        Arc<QuoteSubscriptions>,
        Arc<BookSubscriptions>,
        Arc<AtomicSet<InstrumentId>>,
        Arc<AtomicMap<String, BarType>>,
    ) {
        (
            Arc::new(AtomicSet::new()),
            Arc::new(AtomicMap::new()),
            Arc::new(AtomicMap::new()),
            Arc::new(AtomicMap::new()),
            Arc::new(AtomicSet::new()),
            Arc::new(AtomicMap::new()),
        )
    }

    fn book_context() -> (BookSyncTracker, BybitWebSocketClient, TaskSpawner) {
        let tasks = TaskGroup::new().spawner().unwrap();
        let ws_client = BybitWebSocketClient::new_public(None, 20);
        (BookSyncTracker::default(), ws_client, tasks)
    }

    fn liquidation_data_type(instrument_id: InstrumentId, identifier: Option<&str>) -> DataType {
        let metadata = Params::new(
            [(
                "instrument_id".to_string(),
                serde_json::Value::String(instrument_id.to_string()),
            )]
            .into(),
        );

        DataType::new(
            "BybitLiquidation",
            Some(metadata),
            identifier.map(ToString::to_string),
        )
    }

    fn subscribe_custom_data(data_type: DataType) -> SubscribeCustomData {
        SubscribeCustomData::new(
            Some(*BYBIT_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )
    }

    fn unsubscribe_custom_data(data_type: DataType) -> UnsubscribeCustomData {
        UnsubscribeCustomData::new(
            Some(*BYBIT_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )
    }

    fn handle_liquidation_message(
        msg: BybitWsLiquidationMsg,
        instruments: &AHashMap<InstrumentId, InstrumentAny>,
        liquidation_subs: &Arc<AtomicMap<InstrumentId, Arc<DataType>>>,
        ts_init: UnixNanos,
    ) -> Vec<CustomData> {
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut funding_cache = AHashMap::new();
        let clock = AtomicTime::new(false, ts_init);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        handle_ws_message(
            &BybitWsMessage::Liquidation(msg),
            &tx.into(),
            instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            liquidation_subs,
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            &clock,
        );

        let mut events = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                DataEvent::Data(Data::Custom(custom)) => events.push(custom),
                other => panic!("Expected custom data event, found {other:?}"),
            }
        }

        events
    }

    fn as_liquidation(custom: &CustomData) -> &BybitLiquidation {
        custom
            .data
            .as_any()
            .downcast_ref::<BybitLiquidation>()
            .expect("expected BybitLiquidation")
    }

    #[tokio::test]
    async fn data_client_redacts_override_when_only_the_key_is_configured() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = BybitDataClientConfig {
            api_key: Some("secret99".into()),
            base_url_http: Some("https://secret99.example.com/v5".to_string()),
            base_url_ws_public: Some("wss://secret99.example.com/v5/public/linear".to_string()),
            product_types: vec![BybitProductType::Linear],
            ..Default::default()
        };

        let client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
        let debug = format!("{client:?}");

        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("secret99"), "{debug}");
    }

    #[tokio::test]
    async fn test_reopening_task_groups_retires_pending_book_subscription() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let ws_client = &client.ws_clients[0];
        let (mut commands, _, _) = book_command_channel(ws_client).await;
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");

        let subscribe = SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        );

        client.subscribe_book_deltas(subscribe).unwrap();

        let HandlerCommand::SubscribeBook { completion, .. } =
            tokio::time::timeout(Duration::from_secs(2), commands.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("Expected the pending book write");
        };

        assert!(client.book_subscriptions.contains_key(&instrument_id));

        client.stop().unwrap();
        client.prepare_task_groups().await.unwrap();

        assert!(completion.is_closed());
        assert!(!client.book_subscriptions.contains_key(&instrument_id));
    }

    #[rstest]
    #[case::quotes_first("option_greeks")]
    #[case::greeks_first("quotes")]
    #[case::mark_prices_last("mark_prices")]
    #[case::index_prices_last("index_prices")]
    #[tokio::test]
    async fn test_option_ticker_registration_and_retirement(#[case] surviving: &str) {
        let (mut client, listener, mut socket, _events) = connect_option_data_client().await;
        let mut output = Box::pin(client.ws_clients[0].stream());
        let ws_client = client.ws_clients[0].clone();
        let (subscriptions, subscription_guard) = option_subscription_state(&ws_client);
        let instrument_id = InstrumentId::from("BTC-26MAR27-45000-C-USDT-OPTION.BYBIT");
        let topic = "tickers.BTC-26MAR27-45000-C-USDT";

        let quote = SubscribeQuotes::new(
            instrument_id,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let release_quote = UnsubscribeQuotes::new(
            instrument_id,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let greeks = SubscribeOptionGreeks::new(
            instrument_id,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let release_greeks = UnsubscribeOptionGreeks::new(
            instrument_id,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        // Holding the async guard makes task-based admission unable to keep pace with retirement
        let guard = subscription_guard.lock().await;
        client.subscribe_quotes(quote.clone()).unwrap();
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        let initial = receive_option_request(&mut socket, "subscribe", topic).await;
        client.unsubscribe_quotes(&release_quote).unwrap();
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), [topic]);
        client.subscribe_quotes(quote).unwrap();
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(subscriptions.pending_subscribe_topics(), [topic]);
        drop(guard);

        send_option_frame(&mut socket, option_response(&[topic], &[])).await;
        let retire = receive_option_request(&mut socket, "unsubscribe", topic).await;
        send_option_frame(&mut socket, option_response(&[topic], &[])).await;
        let replacement = receive_option_request(&mut socket, "subscribe", topic).await;
        assert_ne!(retire, replacement);
        assert_ne!(initial, replacement);
        send_option_frame(&mut socket, option_response(&[topic], &[])).await;
        await_option_responses(&mut socket, &mut output).await;

        client.subscribe_option_greeks(greeks).unwrap();
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(
            client.ticker_subs.get_cloned(&instrument_id),
            Some(AHashSet::from_iter(["quotes", "option_greeks"]))
        );

        match surviving {
            "mark_prices" => client
                .subscribe_mark_prices(SubscribeMarkPrices::new(
                    instrument_id,
                    Some(*BYBIT_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap(),
            "index_prices" => client
                .subscribe_index_prices(SubscribeIndexPrices::new(
                    instrument_id,
                    Some(*BYBIT_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap(),
            _ => {}
        }

        if surviving != "quotes" {
            client.unsubscribe_quotes(&release_quote).unwrap();
        }

        if surviving != "option_greeks" {
            client.unsubscribe_option_greeks(&release_greeks).unwrap();
        }

        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(subscriptions.all_topics(), [topic]);
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(
            client.ticker_subs.get_cloned(&instrument_id),
            Some(AHashSet::from_iter([surviving]))
        );
        assert_eq!(
            client.option_greeks_subs.contains(&instrument_id),
            surviving == "option_greeks"
        );

        socket.close(None).await.unwrap();
        let mut socket = accept_option_socket(&listener).await;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), output.next())
                .await
                .unwrap(),
            Some(BybitWsMessage::Reconnected)
        ));
        let replay = receive_option_request(&mut socket, "subscribe", topic).await;
        assert_ne!(replacement, replay);
        send_option_frame(&mut socket, option_response(&[topic], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(ws_client.subscription_count(), 1);

        match surviving {
            "option_greeks" => client.unsubscribe_option_greeks(&release_greeks).unwrap(),
            "quotes" => client.unsubscribe_quotes(&release_quote).unwrap(),
            "mark_prices" => client
                .unsubscribe_mark_prices(&UnsubscribeMarkPrices::new(
                    instrument_id,
                    Some(*BYBIT_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap(),
            "index_prices" => client
                .unsubscribe_index_prices(&UnsubscribeIndexPrices::new(
                    instrument_id,
                    Some(*BYBIT_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap(),
            other => panic!("Unexpected ticker consumer {other}"),
        }

        receive_option_request(&mut socket, "unsubscribe", topic).await;
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), [topic]);
        assert_eq!(client.ticker_subs.get_cloned(&instrument_id), None);
        assert!(!client.option_greeks_subs.contains(&instrument_id));

        socket.close(None).await.unwrap();
        let mut socket = accept_option_socket(&listener).await;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), output.next())
                .await
                .unwrap(),
            Some(BybitWsMessage::Reconnected)
        ));
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert!(subscriptions.all_topics().is_empty());
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());

        let control = InstrumentId::from("ETH-26MAR27-1400-C-USDT-OPTION.BYBIT");
        ws_client.subscribe_ticker(control).await.unwrap();
        receive_option_request(&mut socket, "subscribe", "tickers.ETH-26MAR27-1400-C-USDT").await;
        client.ws_clients[0].close().await.unwrap();
    }

    #[tokio::test]
    async fn test_option_ticker_registration_after_capacity_frees() {
        let (mut client, _listener, mut socket, mut events) = connect_option_data_client().await;
        let mut output = Box::pin(client.ws_clients[0].stream());
        let ws_client = client.ws_clients[0].clone();
        let (subscriptions, _) = option_subscription_state(&ws_client);
        let instrument = option_instrument();
        let instrument_id = instrument.id();
        let topic = "tickers.ETH-26JUN26-16000-P";
        let existing = InstrumentId::from("FIXTURE-1-OPTION.BYBIT");
        let retired = "tickers.FIXTURE-0";
        let pending = "tickers.FIXTURE-2";

        for i in 0..BYBIT_OPTION_SUBSCRIPTION_LIMIT {
            let occupied = format!("tickers.FIXTURE-{i}");
            subscriptions.add_reference(&occupied);
            subscriptions.mark_subscribe(&occupied);

            if occupied != pending {
                subscriptions.confirm_subscribe(&occupied);
            }
        }

        let batch = SubscribeQuotes::new(
            [existing, instrument_id],
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let refused = client.subscribe_quotes(batch.clone()).unwrap_err();
        let acceptance = refused.downcast_ref::<SubscriptionError>().unwrap();
        assert_eq!(acceptance.instrument_ids_accepted, [existing]);
        let expected_error = format!(
            "Client error: Option WebSocket subscription limit is {BYBIT_OPTION_SUBSCRIPTION_LIMIT} arguments per connection, requested {}",
            BYBIT_OPTION_SUBSCRIPTION_LIMIT + 1,
        );
        assert_eq!(acceptance.source.to_string(), expected_error);
        assert_eq!(subscriptions.get_reference_count("tickers.FIXTURE-1"), 2);
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert_eq!(client.ticker_subs.get_cloned(&instrument_id), None);

        ws_client
            .unsubscribe(vec![retired.to_string()])
            .await
            .unwrap();
        receive_option_request(&mut socket, "unsubscribe", retired).await;
        let subscribe = batch.with_instrument_ids(instrument_id);
        let before_ack = client.subscribe_quotes(subscribe.clone()).unwrap_err();
        assert_eq!(before_ack.to_string(), expected_error);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), [retired]);
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert_eq!(client.ticker_subs.get_cloned(&instrument_id), None);

        send_option_frame(&mut socket, option_response(&[retired], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(subscriptions.pending_subscribe_topics(), [pending]);
        assert_eq!(
            ws_client.subscription_count(),
            BYBIT_OPTION_SUBSCRIPTION_LIMIT - 2
        );

        client.subscribe_quotes(subscribe).unwrap();
        receive_option_request(&mut socket, "subscribe", topic).await;
        send_option_frame(&mut socket, option_response(&[topic], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(
            ws_client.subscription_count(),
            BYBIT_OPTION_SUBSCRIPTION_LIMIT - 1
        );

        let mut ticker: Value =
            serde_json::from_str(&load_test_json("ws_ticker_option.json")).unwrap();
        ticker["topic"] = json!(topic);
        ticker["data"]["symbol"] = json!(instrument.raw_symbol().as_str());
        ticker["data"]["bidPrice"] = json!("9");
        ticker["data"]["bidSize"] = json!("2");
        ticker["data"]["askSize"] = json!("5");
        send_option_frame(&mut socket, ticker).await;
        let message = tokio::time::timeout(Duration::from_secs(5), output.next())
            .await
            .unwrap()
            .unwrap();
        let ts_init = UnixNanos::new(1_700_000_000_000_000_000);
        handle_ws_message(
            &message,
            &client.data_sender,
            &build_instruments(&[instrument]),
            Some(BybitProductType::Option),
            &client.trade_subs,
            &client.ticker_subs,
            &client.quote_subs,
            &client.book_subscriptions,
            &client.book_sync,
            &ws_client,
            &client.option_greeks_subs,
            &client.liquidation_subs,
            ws_client.bar_types_cache(),
            true,
            &client.last_quotes,
            &client.funding_delivered,
            &mut AHashMap::new(),
            Duration::ZERO,
            &client.command_tasks.spawner().unwrap(),
            &AtomicTime::new(false, ts_init),
        );

        let DataEvent::Data(Data::Quote(quote)) = events.try_recv().unwrap() else {
            panic!("Expected option quote after capacity became available");
        };

        assert_eq!(
            quote,
            QuoteTick::new(
                instrument_id,
                Price::from("9.0"),
                Price::from("10.0"),
                Quantity::from("2"),
                Quantity::from("5"),
                UnixNanos::new(1_672_917_511_074_000_000),
                ts_init,
            )
        );
        events.try_recv().unwrap_err();

        client
            .unsubscribe_quotes(&UnsubscribeQuotes::new(
                existing,
                Some(*BYBIT_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        assert_eq!(subscriptions.get_reference_count("tickers.FIXTURE-1"), 1);
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(
            ws_client.subscription_count(),
            BYBIT_OPTION_SUBSCRIPTION_LIMIT - 1
        );
        client.ws_clients[0].close().await.unwrap();
    }

    #[rstest]
    #[case::receiver_closed(false)]
    #[case::shutdown(true)]
    #[tokio::test]
    async fn test_option_ticker_retirement_without_handler(#[case] stopped: bool) {
        let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let mut client = BybitDataClient::new(
            *BYBIT_CLIENT_ID,
            BybitDataClientConfig {
                product_types: vec![BybitProductType::Option],
                ..Default::default()
            },
        )
        .unwrap();

        let instrument_id = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");
        let topic = "tickers.ETH-26JUN26-16000-P";
        let (mut commands, _, subscriptions) = book_command_channel(&client.ws_clients[0]).await;

        client.subscribe_quotes_member(instrument_id).unwrap();

        let HandlerCommand::SendOptionSubscriptions { topics } = commands.try_recv().unwrap()
        else {
            panic!("Expected the ticker subscription wake");
        };

        assert_eq!(topics, [topic]);
        subscriptions.confirm_subscribe(topic);

        if stopped {
            client.stop().unwrap();
        } else {
            commands.close();
        }

        client.unsubscribe_quotes_member(instrument_id).unwrap();
        let error = client.subscribe_quotes_member(instrument_id).unwrap_err();

        let expected = if stopped {
            "Bybit data command task admission is closed"
        } else {
            "WebSocket send error: Failed to send subscribe command: channel closed"
        };

        assert_eq!(error.to_string(), expected);
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert!(subscriptions.all_topics().is_empty());
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(client.ticker_subs.get_cloned(&instrument_id), None);
        commands.try_recv().unwrap_err();
    }

    #[tokio::test]
    async fn test_failed_book_subscription_releases_registration() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let config = BybitDataClientConfig {
            product_types: vec![BybitProductType::Option],
            ..Default::default()
        };
        let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
        let ws = client.ws_clients[0].clone();
        let topics = (0..BYBIT_OPTION_SUBSCRIPTION_LIMIT)
            .map(|index| format!("tickers.OPTION-{index}"))
            .collect();

        // The disconnected command channel rejects the send after registering these topics
        ws.subscribe(topics).await.unwrap_err();
        let instrument_id = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");
        let expected_error = format!(
            "Client error: Option WebSocket subscription limit is {BYBIT_OPTION_SUBSCRIPTION_LIMIT} arguments per connection, requested {}",
            BYBIT_OPTION_SUBSCRIPTION_LIMIT + 1,
        );
        assert_eq!(
            ws.subscribe_orderbook(instrument_id, 25)
                .await
                .unwrap_err()
                .to_string(),
            expected_error,
        );
        client
            .instruments
            .insert(instrument_id, option_instrument());
        let command = SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        );

        for _ in 0..2 {
            client.subscribe_book_deltas(command.clone()).unwrap();
            wait_until_async(
                || async { !client.book_subscriptions.contains_key(&instrument_id) },
                Duration::from_secs(2),
            )
            .await;
            assert!(!client.book_subscriptions.contains_key(&instrument_id));
            assert_eq!(
                ws.subscribe_orderbook(instrument_id, 25)
                    .await
                    .unwrap_err()
                    .to_string(),
                expected_error,
            );
        }
    }

    #[tokio::test]
    async fn test_failed_book_subscription_releases_transport_reference() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let ws = client.ws_clients[0].clone();
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                instrument_id,
                BookType::L2_MBP,
                Some(*BYBIT_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                false,
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { !client.book_subscriptions.contains_key(&instrument_id) },
            Duration::from_secs(2),
        )
        .await;

        let error = ws.subscribe_orderbook(instrument_id, 50).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "WebSocket send error: Failed to send subscribe command: channel closed",
        );
        assert!(!client.book_subscriptions.contains_key(&instrument_id));
    }

    #[tokio::test]
    async fn test_failed_book_cleanup_preserves_same_depth_replacement() {
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = BybitDataClientConfig {
            product_types: vec![BybitProductType::Linear, BybitProductType::Spot],
            book_snapshot_timeout_secs: 0,
            ..Default::default()
        };

        let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let instruments = build_instruments(&[instrument]);
        let topic = "orderbook.50.BTCUSDT";
        let ws = client
            .get_ws_client_for_product(BybitProductType::Linear)
            .unwrap()
            .clone();
        let spot_ws = client
            .get_ws_client_for_product(BybitProductType::Spot)
            .unwrap();
        let (_spot_commands, _, spot_subscriptions) = book_command_channel(spot_ws).await;
        spot_ws
            .subscribe_orderbook(InstrumentId::from("BTCUSDT-SPOT.BYBIT"), 50)
            .await
            .unwrap();
        let (mut commands, sender, subscriptions) = book_command_channel(&ws).await;

        let subscribe = SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        );

        client.subscribe_book_deltas(subscribe.clone()).unwrap();
        let retired = client
            .book_subscriptions
            .get_cloned(&instrument_id)
            .unwrap();
        let deadline = Duration::from_secs(2);

        let Some(HandlerCommand::SubscribeBook { completion, .. }) =
            tokio::time::timeout(deadline, commands.recv())
                .await
                .unwrap()
        else {
            panic!("Expected the initial book subscribe");
        };

        assert_eq!(subscriptions.get_reference_count(topic), 1);

        // Failure removes the old reference while the command write remains blocked
        let blocked = sender.write().await;
        drop(completion);
        wait_until_async(
            || async { subscriptions.pending_unsubscribe_topics() == [topic] },
            deadline,
        )
        .await;
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        client
            .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
                instrument_id,
                Some(*BYBIT_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        client.subscribe_book_deltas(subscribe).unwrap();
        let replacement = client
            .book_subscriptions
            .get_cloned(&instrument_id)
            .unwrap();
        drop(blocked);

        let Some(HandlerCommand::Unsubscribe { topics }) =
            tokio::time::timeout(deadline, commands.recv())
                .await
                .unwrap()
        else {
            panic!("Expected the failed book unsubscribe");
        };

        assert_eq!(topics.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&topics[0]).unwrap()["args"],
            json!([topic])
        );

        let Some(HandlerCommand::SubscribeBook {
            payload,
            gate,
            completion,
        }) = tokio::time::timeout(deadline, commands.recv())
            .await
            .unwrap()
        else {
            panic!("Expected the replacement book subscribe");
        };

        assert_eq!(
            serde_json::from_str::<Value>(&payload).unwrap()["args"],
            json!([topic])
        );
        gate.open();
        completion.send(Ok(())).unwrap();
        wait_until_async(|| async { client.command_tasks.all_finished() }, deadline).await;

        // A queued unsubscribe can reach the socket after the replacement registers
        ws.unsubscribe_book(instrument_id, &retired).await.unwrap();

        handle_ws_message(
            &BybitWsMessage::Orderbook(orderbook_msg("snapshot", 123_456_789, true)),
            &client.data_sender,
            &instruments,
            Some(BybitProductType::Linear),
            &client.trade_subs,
            &client.ticker_subs,
            &client.quote_subs,
            &client.book_subscriptions,
            &client.book_sync,
            &ws,
            &client.option_greeks_subs,
            &client.liquidation_subs,
            ws.bar_types_cache(),
            true,
            &client.last_quotes,
            &client.funding_delivered,
            &mut AHashMap::new(),
            Duration::ZERO,
            &client.command_tasks.spawner().unwrap(),
            get_atomic_clock_realtime(),
        );

        let DataEvent::Data(Data::BookDeltas(deltas)) = events
            .try_recv()
            .expect("Replacement book snapshot must publish after failed cleanup")
        else {
            panic!("Expected the replacement book snapshot");
        };

        assert_eq!(deltas.instrument_id, instrument_id);
        assert_eq!(deltas.sequence, 987_654_321);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        events.try_recv().unwrap_err();

        let current = client
            .book_subscriptions
            .get_cloned(&instrument_id)
            .unwrap();
        assert!(!Arc::ptr_eq(&retired, &replacement));
        assert!(Arc::ptr_eq(&current, &replacement));
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(subscriptions.all_topics(), [topic]);
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(spot_subscriptions.get_reference_count(topic), 1);
        assert_eq!(spot_subscriptions.all_topics(), [topic]);
        commands.try_recv().unwrap_err();
    }

    #[tokio::test]
    async fn test_failed_liquidation_subscription_releases_registration() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let ws = client.ws_clients[0].clone();
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let command = subscribe_custom_data(liquidation_data_type(instrument_id, None));

        // The disconnected command channel rejects each send, so a retry must subscribe again
        for _ in 0..2 {
            client.subscribe(command.clone()).unwrap();
            wait_until_async(
                || async { !client.liquidation_subs.contains_key(&instrument_id) },
                Duration::from_secs(2),
            )
            .await;
        }

        let error = ws.subscribe_liquidations(instrument_id).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "WebSocket send error: Failed to send subscribe command: channel closed",
        );
        assert!(!client.liquidation_subs.contains_key(&instrument_id));
    }

    #[rstest]
    #[case::unshared(false)]
    #[case::shared_topic(true)]
    #[tokio::test]
    async fn test_failed_quote_subscription_releases_registration(#[case] topic_active: bool) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let ws_client = client.ws_clients[0].clone();
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let topic = "orderbook.1.BTCUSDT";
        let (commands, _, subscriptions) = book_command_channel(&ws_client).await;

        if topic_active {
            ws_client
                .subscribe_orderbook(instrument_id, 1)
                .await
                .unwrap();
            subscriptions.confirm_subscribe(topic);
        }

        drop(commands);

        let command = SubscribeQuotes::new(
            instrument_id,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        // The disconnected command channel rejects each send, so a retry must subscribe again
        for _ in 0..2 {
            client.subscribe_quotes(command.clone()).unwrap();
            wait_until_async(
                || async { client.command_tasks.all_finished() },
                Duration::from_secs(2),
            )
            .await;
        }

        assert!(!client.quote_subs.contains_key(&instrument_id));

        let expected = if topic_active {
            vec![topic]
        } else {
            Vec::new()
        };

        assert_eq!(
            subscriptions.get_reference_count(topic),
            usize::from(topic_active)
        );
        assert_eq!(subscriptions.all_topics(), expected);
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
    }

    #[tokio::test]
    async fn test_delayed_quote_failure_keeps_replacement() {
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let instruments = build_instruments(&[instrument]);
        let ws_client = &client.ws_clients[0];
        let topic = "orderbook.1.BTCUSDT";

        let failed = QuoteSubscription::new(CancellationToken::new());
        let failed = Arc::new(failed);

        client.quote_subs.insert(instrument_id, Arc::clone(&failed));

        // Hold back the old task's failure cleanup until a replacement owns the topic
        let error = ws_client
            .subscribe_quote(instrument_id, &failed.book, &failed.cancel)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "WebSocket send error: Failed to send subscribe command: channel closed",
        );

        let (mut commands, _, subscriptions) = book_command_channel(ws_client).await;
        client.unsubscribe_quotes_member(instrument_id).unwrap();
        client.subscribe_quotes_member(instrument_id).unwrap();
        let replacement = client.quote_subs.get_cloned(&instrument_id).unwrap();
        client.subscribe_quotes_member(instrument_id).unwrap();
        let deadline = Duration::from_secs(2);
        wait_until_async(|| async { client.command_tasks.all_finished() }, deadline).await;

        let HandlerCommand::Subscribe { topics } = commands.try_recv().unwrap() else {
            panic!("Expected the replacement quote subscribe");
        };

        assert_eq!(topics.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&topics[0]).unwrap()["args"],
            json!([topic]),
        );
        subscriptions.confirm_subscribe(topic);
        assert!(!remove_owned_subscription(
            &client.quote_subs,
            instrument_id,
            &failed
        ));
        ws_client
            .unsubscribe_book(instrument_id, &failed.book)
            .await
            .unwrap();

        let fixture = load_test_json("ws_orderbook_snapshot.json");
        let message = BybitWsMessage::Orderbook(serde_json::from_str(&fixture).unwrap());
        let tasks = client.command_tasks.spawner().unwrap();
        let ts_init = UnixNanos::new(1_709_891_680_000_000_000);
        let clock = AtomicTime::new(false, ts_init);

        let publish = || {
            handle_ws_message(
                &message,
                &client.data_sender,
                &instruments,
                Some(BybitProductType::Linear),
                &client.trade_subs,
                &client.ticker_subs,
                &client.quote_subs,
                &client.book_subscriptions,
                &client.book_sync,
                ws_client,
                &client.option_greeks_subs,
                &client.liquidation_subs,
                ws_client.bar_types_cache(),
                true,
                &client.last_quotes,
                &client.funding_delivered,
                &mut AHashMap::new(),
                Duration::ZERO,
                &tasks,
                &clock,
            );
        };

        publish();

        let DataEvent::Data(Data::Quote(quote)) = events.try_recv().unwrap() else {
            panic!("Expected the replacement quote");
        };

        let current = client.quote_subs.get_cloned(&instrument_id).unwrap();
        assert!(failed.cancel.is_cancelled());
        assert!(!Arc::ptr_eq(&failed, &replacement));
        assert!(Arc::ptr_eq(&current, &replacement));
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(subscriptions.all_topics(), [topic]);
        assert_eq!(
            quote,
            QuoteTick::new(
                instrument_id,
                Price::from("27450.00"),
                Price::from("27451.00"),
                Quantity::from("0.500"),
                Quantity::from("0.750"),
                UnixNanos::new(1_709_891_679_000_000_000),
                ts_init,
            ),
        );
        commands.try_recv().unwrap_err();
        events.try_recv().unwrap_err();

        client.unsubscribe_quotes_member(instrument_id).unwrap();
        wait_until_async(|| async { client.command_tasks.all_finished() }, deadline).await;
        publish();

        let HandlerCommand::Unsubscribe { topics } = commands.try_recv().unwrap() else {
            panic!("Expected the final quote unsubscribe");
        };

        assert_eq!(topics.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&topics[0]).unwrap()["args"],
            json!([topic]),
        );
        subscriptions.confirm_unsubscribe(topic);

        assert!(replacement.cancel.is_cancelled());
        assert!(!client.quote_subs.contains_key(&instrument_id));
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert!(subscriptions.is_empty());
        events.try_recv().unwrap_err();
        commands.try_recv().unwrap_err();
    }

    #[tokio::test]
    async fn test_quote_release_leaves_other_product_active() {
        let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = BybitDataClientConfig {
            product_types: vec![BybitProductType::Linear, BybitProductType::Spot],
            ..Default::default()
        };

        let client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
        let linear = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let spot = InstrumentId::from("BTCUSDT-SPOT.BYBIT");
        let topic = "orderbook.1.BTCUSDT";
        let linear_ws_client = client
            .get_ws_client_for_product(BybitProductType::Linear)
            .unwrap();
        let spot_ws_client = client
            .get_ws_client_for_product(BybitProductType::Spot)
            .unwrap();
        let (mut linear_commands, _, linear_subscriptions) =
            book_command_channel(linear_ws_client).await;
        let (mut spot_commands, _, spot_subscriptions) = book_command_channel(spot_ws_client).await;

        client.subscribe_quotes_member(linear).unwrap();
        client.subscribe_quotes_member(spot).unwrap();
        let deadline = Duration::from_secs(2);
        wait_until_async(|| async { client.command_tasks.all_finished() }, deadline).await;
        assert!(matches!(
            linear_commands.try_recv().unwrap(),
            HandlerCommand::Subscribe { .. }
        ));
        assert!(matches!(
            spot_commands.try_recv().unwrap(),
            HandlerCommand::Subscribe { .. }
        ));

        client.unsubscribe_quotes_member(linear).unwrap();
        wait_until_async(|| async { client.command_tasks.all_finished() }, deadline).await;

        assert!(matches!(
            linear_commands.try_recv().unwrap(),
            HandlerCommand::Unsubscribe { .. }
        ));
        assert!(!client.quote_subs.contains_key(&linear));
        assert!(client.quote_subs.contains_key(&spot));
        assert_eq!(linear_subscriptions.get_reference_count(topic), 0);
        assert!(linear_subscriptions.all_topics().is_empty());
        assert_eq!(spot_subscriptions.get_reference_count(topic), 1);
        assert_eq!(spot_subscriptions.all_topics(), [topic]);
        spot_commands.try_recv().unwrap_err();
    }

    #[tokio::test]
    async fn test_stop_retires_quotes_and_refuses_new_registrations() {
        let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let ws_client = &client.ws_clients[0];
        let (mut commands, _, subscriptions) = book_command_channel(ws_client).await;
        let topic = "orderbook.1.BTCUSDT";

        client.subscribe_quotes_member(instrument_id).unwrap();
        let quote = client.quote_subs.get_cloned(&instrument_id).unwrap();
        let deadline = Duration::from_secs(2);
        wait_until_async(|| async { client.command_tasks.all_finished() }, deadline).await;
        assert!(matches!(
            commands.try_recv().unwrap(),
            HandlerCommand::Subscribe { .. }
        ));
        assert_eq!(subscriptions.get_reference_count(topic), 1);

        client.stop().unwrap();
        client.subscribe_quotes_member(instrument_id).unwrap();

        assert!(quote.cancel.is_cancelled());
        assert!(client.quote_subs.is_empty());
        commands.try_recv().unwrap_err();
    }

    #[rstest]
    fn test_liquidation_subscription_keeps_first_data_type() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let data_type = liquidation_data_type(instrument_id, None);
        let other_data_type = liquidation_data_type(instrument_id, Some("other"));
        let subscription = Arc::new(data_type.clone());
        client
            .liquidation_subs
            .insert(instrument_id, Arc::clone(&subscription));

        let error = client
            .subscribe(subscribe_custom_data(other_data_type.clone()))
            .unwrap_err();
        client
            .unsubscribe(&unsubscribe_custom_data(other_data_type))
            .unwrap();
        client
            .subscribe(subscribe_custom_data(data_type.clone()))
            .unwrap();

        assert_eq!(
            error.to_string(),
            format!(
                "Already subscribed to liquidations for BTCUSDT-LINEAR.BYBIT as {}",
                data_type.topic()
            ),
        );
        assert!(
            client
                .liquidation_subs
                .get_cloned(&instrument_id)
                .is_some_and(|current| Arc::ptr_eq(&current, &subscription))
        );
    }

    #[rstest]
    fn test_remove_owned_liquidation_sub_removes_own_entry() {
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let owned = Arc::new(liquidation_data_type(instrument_id, None));
        let subs = AtomicMap::new();
        subs.insert(instrument_id, Arc::clone(&owned));

        let removed = remove_owned_subscription(&subs, instrument_id, &owned);

        assert!(removed);
        assert!(subs.is_empty());
    }

    #[rstest]
    fn test_remove_owned_liquidation_sub_skips_entry_removed_by_unsubscribe() {
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let owned = Arc::new(liquidation_data_type(instrument_id, None));
        let subs = AtomicMap::new();

        let removed = remove_owned_subscription(&subs, instrument_id, &owned);

        assert!(!removed);
        assert!(subs.is_empty());
    }

    #[rstest]
    #[case::identical_data_type(None)]
    #[case::other_data_type(Some("other"))]
    fn test_remove_owned_liquidation_sub_keeps_later_subscription(
        #[case] identifier: Option<&str>,
    ) {
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let owned = Arc::new(liquidation_data_type(instrument_id, None));
        let later = Arc::new(liquidation_data_type(instrument_id, identifier));
        let subs = AtomicMap::new();
        subs.insert(instrument_id, Arc::clone(&later));

        let removed = remove_owned_subscription(&subs, instrument_id, &owned);

        assert!(!removed);
        assert_eq!(subs.len(), 1);
        assert!(
            subs.get_cloned(&instrument_id)
                .is_some_and(|current| Arc::ptr_eq(&current, &later))
        );
    }

    #[rstest]
    #[case::linear_1(BybitProductType::Linear, 1)]
    #[case::linear_50(BybitProductType::Linear, 50)]
    #[case::linear_200(BybitProductType::Linear, 200)]
    #[case::linear_1000(BybitProductType::Linear, 1000)]
    #[case::inverse_1(BybitProductType::Inverse, 1)]
    #[case::inverse_50(BybitProductType::Inverse, 50)]
    #[case::inverse_200(BybitProductType::Inverse, 200)]
    #[case::inverse_1000(BybitProductType::Inverse, 1000)]
    #[case::spot_1(BybitProductType::Spot, 1)]
    #[case::spot_50(BybitProductType::Spot, 50)]
    #[case::spot_200(BybitProductType::Spot, 200)]
    #[case::spot_1000(BybitProductType::Spot, 1000)]
    #[case::option_25(BybitProductType::Option, 25)]
    #[case::option_100(BybitProductType::Option, 100)]
    fn test_validate_orderbook_depth_accepts_supported(
        #[case] product_type: BybitProductType,
        #[case] depth: u32,
    ) {
        assert!(validate_orderbook_depth(depth, product_type).is_ok());
    }

    #[rstest]
    #[case::linear_25(BybitProductType::Linear, 25, "[1, 50, 200, 1000]")]
    #[case::inverse_100(BybitProductType::Inverse, 100, "[1, 50, 200, 1000]")]
    #[case::spot_500(BybitProductType::Spot, 500, "[1, 50, 200, 1000]")]
    #[case::option_1(BybitProductType::Option, 1, "[25, 100]")]
    #[case::option_50(BybitProductType::Option, 50, "[25, 100]")]
    #[case::option_200(BybitProductType::Option, 200, "[25, 100]")]
    #[case::option_1000(BybitProductType::Option, 1000, "[25, 100]")]
    #[case::option_500(BybitProductType::Option, 500, "[25, 100]")]
    fn test_validate_orderbook_depth_rejects_unsupported(
        #[case] product_type: BybitProductType,
        #[case] depth: u32,
        #[case] valid_depths: &str,
    ) {
        let e = validate_orderbook_depth(depth, product_type).unwrap_err();

        assert_eq!(
            e.to_string(),
            format!("invalid depth {depth}; valid values are {valid_depths}")
        );
    }

    #[tokio::test]
    async fn test_option_book_subscription_rejects_invalid_depth_before_registration() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = BybitDataClientConfig {
            product_types: vec![BybitProductType::Option],
            ..Default::default()
        };

        let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
        let instrument_id = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");
        client
            .instruments
            .insert(instrument_id, option_instrument());

        let command = SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(50),
            false,
            None,
            None,
        );

        let e = client.subscribe_book_deltas(command).unwrap_err();

        assert_eq!(
            e.to_string(),
            "invalid depth 50; valid values are [25, 100]"
        );
        assert!(!client.book_subscriptions.contains_key(&instrument_id));
    }

    #[rstest]
    #[case::open(false, true, Some(1_672_324_800_000_000_000))]
    #[case::close(true, true, Some(1_672_325_100_000_000_000))]
    #[case::unconfirmed_open(false, false, None)]
    #[case::unconfirmed_close(true, false, None)]
    fn test_handle_kline_bar_timestamp(
        #[case] on_close: bool,
        #[case] confirmed: bool,
        #[case] expected: Option<u64>,
    ) {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();
        let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
        bar_types.insert("kline.5.BTCUSDT".to_string(), bar_type);
        let mut msg: BybitWsKlineMsg =
            serde_json::from_str(&load_test_json("ws_kline.json")).unwrap();
        msg.data[0].confirm = confirmed;

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        handle_ws_message(
            &BybitWsMessage::Kline(msg),
            &tx.into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            on_close,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        if let Some(expected) = expected {
            let DataEvent::Data(Data::Bar(bar)) = rx.try_recv().unwrap() else {
                panic!("Expected bar event");
            };
            assert_eq!(bar.bar_type, bar_type);
            assert_eq!(bar.ts_event, UnixNanos::from(expected));
        }
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_handle_trade_message_emits_trade_tick() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();
        trade_subs.insert(instrument.id());

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_public_trade.json");
        let msg: BybitWsTradeMsg = serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::Trade(msg);

        handle_ws_message(
            &ws_msg,
            &tx.into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        let event = rx.try_recv().unwrap();
        match event {
            DataEvent::Data(Data::Trade(tick)) => {
                assert_eq!(tick.instrument_id, instrument.id());
                assert_eq!(tick.price, instrument.make_price(27451.00));
                assert_eq!(tick.size, instrument.make_qty(0.010, None));
                assert_eq!(tick.aggressor_side, AggressorSide::Buy);
            }
            other => panic!("Expected Trade data event, found {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_trade_message_unknown_symbol_no_event() {
        let instruments = AHashMap::new();
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_public_trade.json");
        let msg: BybitWsTradeMsg = serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::Trade(msg);

        handle_ws_message(
            &ws_msg,
            &tx.into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        rx.try_recv().unwrap_err();
    }

    #[rstest]
    #[case::metadata_only(None)]
    #[case::with_identifier(Some("bybit-liquidations"))]
    fn test_handle_liquidation_message_emits_subscribed_data_type(
        #[case] identifier: Option<&str>,
    ) {
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let instruments = build_instruments(&[instrument]);
        let data_type = liquidation_data_type(instrument_id, identifier);
        let liquidation_subs = Arc::new(AtomicMap::new());
        liquidation_subs.insert(instrument_id, Arc::new(data_type.clone()));
        let ts_init = UnixNanos::new(1_739_502_303_500_000_000);
        let msg: BybitWsLiquidationMsg =
            serde_json::from_str(&load_test_json("ws_all_liquidation.json")).unwrap();

        let events = handle_liquidation_message(msg, &instruments, &liquidation_subs, ts_init);

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data_type, data_type);
        assert_eq!(events[0].data_type.topic(), data_type.topic());
        assert_eq!(events[0].data_type.identifier(), identifier);
        assert_eq!(events[1].data_type, data_type);
        assert_eq!(
            as_liquidation(&events[0]),
            &BybitLiquidation::new(
                instrument_id,
                PositionSide::Long,
                Price::from("96250.5"),
                Quantity::from("0.015"),
                UnixNanos::new(1_739_502_302_929_000_000),
                ts_init,
            ),
        );
        assert_eq!(
            as_liquidation(&events[1]),
            &BybitLiquidation::new(
                instrument_id,
                PositionSide::Short,
                Price::from("97410.0"),
                Quantity::from("1.250"),
                UnixNanos::new(1_739_502_303_011_000_000),
                ts_init,
            ),
        );
    }

    #[rstest]
    #[case::unsubscribed_instrument("ETHUSDT")]
    #[case::uncached_symbol("SOLUSDT")]
    fn test_handle_liquidation_message_skips_element(#[case] skipped_symbol: &str) {
        let instruments = linear_instruments();
        let instrument_id = instruments[0].id();
        let instruments = build_instruments(&instruments);
        let data_type = liquidation_data_type(instrument_id, None);
        let liquidation_subs = Arc::new(AtomicMap::new());
        liquidation_subs.insert(instrument_id, Arc::new(data_type.clone()));
        let ts_init = UnixNanos::new(1_739_502_303_500_000_000);
        let mut value: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_all_liquidation.json")).unwrap();
        value["data"][1]["s"] = serde_json::json!(skipped_symbol);
        let msg: BybitWsLiquidationMsg = serde_json::from_value(value).unwrap();

        let events = handle_liquidation_message(msg, &instruments, &liquidation_subs, ts_init);

        assert_eq!(instruments.len(), 2);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data_type, data_type);
        assert_eq!(
            as_liquidation(&events[0]),
            &BybitLiquidation::new(
                instrument_id,
                PositionSide::Long,
                Price::from("96250.5"),
                Quantity::from("0.015"),
                UnixNanos::new(1_739_502_302_929_000_000),
                ts_init,
            ),
        );
    }

    #[rstest]
    fn test_handle_liquidation_message_skips_invalid_element() {
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let instruments = build_instruments(&[instrument]);
        let data_type = liquidation_data_type(instrument_id, None);
        let liquidation_subs = Arc::new(AtomicMap::new());
        liquidation_subs.insert(instrument_id, Arc::new(data_type.clone()));
        let ts_init = UnixNanos::new(1_739_502_303_500_000_000);
        let mut value: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_all_liquidation.json")).unwrap();
        value["data"][0]["S"] = serde_json::json!("");
        let msg: BybitWsLiquidationMsg = serde_json::from_value(value).unwrap();

        let events = handle_liquidation_message(msg, &instruments, &liquidation_subs, ts_init);

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data_type, data_type);
        assert_eq!(
            as_liquidation(&events[0]),
            &BybitLiquidation::new(
                instrument_id,
                PositionSide::Short,
                Price::from("97410.0"),
                Quantity::from("1.250"),
                UnixNanos::new(1_739_502_303_011_000_000),
                ts_init,
            ),
        );
    }

    #[rstest]
    fn test_handle_liquidation_message_without_subscription_no_event() {
        let instrument = linear_instrument();
        let instruments = build_instruments(&[instrument]);
        let liquidation_subs = Arc::new(AtomicMap::new());
        let msg: BybitWsLiquidationMsg =
            serde_json::from_str(&load_test_json("ws_all_liquidation.json")).unwrap();

        let events = handle_liquidation_message(
            msg,
            &instruments,
            &liquidation_subs,
            UnixNanos::new(1_739_502_303_500_000_000),
        );

        assert!(events.is_empty());
    }

    #[rstest]
    #[case::shared_depth_one("orderbook.1.BTCUSDT", 1, "snapshot", true, true)]
    #[case::depth_one_with_deeper_book("orderbook.1.BTCUSDT", 50, "snapshot", false, true)]
    #[case::deeper_snapshot("orderbook.50.BTCUSDT", 50, "snapshot", true, false)]
    #[case::deeper_deletion("orderbook.50.BTCUSDT", 50, "delta", true, false)]
    #[case::unsubscribed_depth("orderbook.200.BTCUSDT", 50, "delta", false, false)]
    #[case::invalid_topic("orderbook.invalid.BTCUSDT", 1, "snapshot", false, false)]
    #[case::wrong_symbol("orderbook.1.ETHUSDT", 1, "snapshot", false, false)]
    fn test_handle_orderbook_routes_by_depth(
        #[case] topic: &str,
        #[case] book_depth: u32,
        #[case] msg_type: &str,
        #[case] expect_book: bool,
        #[case] expect_quote: bool,
    ) {
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let instruments = build_instruments(&[instrument]);
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();
        book_subscriptions.insert(instrument_id, Arc::new(BookSubscription::new(book_depth)));
        book_sync.record_subscription(instrument_id, Instant::now(), SnapshotGate::default());

        // The delta fixture follows the snapshot fixture's update ID
        let synced = book_sync.accept_snapshot(instrument_id, || Ok((123_456_789, ())));
        assert_eq!(synced, Ok(()));

        let quote = QuoteSubscription::new(CancellationToken::new());

        quote_subs.insert(instrument_id, Arc::new(quote));

        let mut funding_cache = AHashMap::new();
        let ts_init = UnixNanos::new(1_709_891_680_000_000_000);
        let clock = AtomicTime::new(false, ts_init);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let fixture = if msg_type == "snapshot" {
            "ws_orderbook_snapshot.json"
        } else {
            "ws_orderbook_delta.json"
        };
        let mut msg: BybitWsOrderbookDepthMsg =
            serde_json::from_str(&load_test_json(fixture)).unwrap();
        msg.topic = topic.into();

        handle_ws_message(
            &BybitWsMessage::Orderbook(msg),
            &tx.into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            &clock,
        );

        if expect_book {
            let DataEvent::Data(Data::BookDeltas(deltas)) = rx.try_recv().unwrap() else {
                panic!("Expected book deltas");
            };
            assert_eq!(deltas.instrument_id, instrument_id);
            assert_eq!(
                deltas.deltas[0].action == BookAction::Clear,
                msg_type == "snapshot"
            );

            if msg_type == "delta" {
                assert_eq!(deltas.deltas.len(), 2);
                assert_eq!(deltas.deltas[1].action, BookAction::Delete);
                assert_eq!(deltas.deltas[1].order.size, Quantity::from("0.000"));
            }
        }

        if expect_quote {
            let expected = QuoteTick::new(
                instrument_id,
                Price::from("27450.00"),
                Price::from("27451.00"),
                Quantity::from("0.500"),
                Quantity::from("0.750"),
                UnixNanos::new(1_709_891_679_000_000_000),
                ts_init,
            );
            let DataEvent::Data(Data::Quote(quote)) = rx.try_recv().unwrap() else {
                panic!("Expected quote");
            };
            assert_eq!(quote, expected);
        }

        rx.try_recv().unwrap_err();
    }

    fn orderbook_msg(msg_type: &str, update_id: i64, levels: bool) -> BybitWsOrderbookDepthMsg {
        let fixture = if msg_type == "snapshot" {
            "ws_orderbook_snapshot.json"
        } else {
            "ws_orderbook_delta.json"
        };

        let mut msg: BybitWsOrderbookDepthMsg =
            serde_json::from_str(&load_test_json(fixture)).unwrap();
        msg.topic = "orderbook.50.BTCUSDT".into();
        msg.data.u = update_id;

        if !levels {
            msg.data.b.clear();
            msg.data.a.clear();
        }

        msg
    }

    #[rstest]
    fn test_handle_orderbook_delta_without_levels_advances_book() {
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let (_, _, _, book_subscriptions, _, _) = empty_subs();
        let (book_sync, ws_client, tasks) = book_context();
        book_subscriptions.insert(instrument_id, Arc::new(BookSubscription::new(50)));
        book_sync.record_subscription(instrument_id, Instant::now(), SnapshotGate::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender = tx.into();
        let ts_init = UnixNanos::new(1);

        for msg in [
            orderbook_msg("snapshot", 100, true),
            orderbook_msg("delta", 101, false),
            orderbook_msg("delta", 102, true),
        ] {
            handle_orderbook_deltas(
                &msg,
                &instrument,
                &sender,
                &book_subscriptions,
                &book_sync,
                &ws_client,
                Duration::ZERO,
                &tasks,
                ts_init,
            );
        }

        let mut emitted = Vec::new();

        while let Ok(DataEvent::Data(Data::BookDeltas(deltas))) = rx.try_recv() {
            emitted.push(deltas.deltas[0].action);
        }

        assert_eq!(emitted, [BookAction::Clear, BookAction::Update]);
    }

    #[rstest]
    #[case::invalid_price(0, "invalid", true)]
    #[case::invalid_size(1, "invalid", false)]
    #[case::zero_size(1, "0", true)]
    #[tokio::test]
    async fn test_rejected_orderbook_snapshot_keeps_recovery(
        #[case] field: usize,
        #[case] value: &str,
        #[case] replacement_has_levels: bool,
    ) {
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let (_, _, _, book_subscriptions, _, _) = empty_subs();
        let book_sync = BookSyncTracker::default();
        let ws_client = BybitWebSocketClient::new_public(None, 20);
        let tasks = TaskGroup::new();
        let spawner = tasks.spawner().unwrap();
        book_subscriptions.insert(instrument_id, Arc::new(BookSubscription::new(50)));
        book_sync.record_subscription(instrument_id, Instant::now(), SnapshotGate::default());
        let recovery = book_sync.claim_recovery(instrument_id).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender = tx.into();

        let handle = |msg: &BybitWsOrderbookDepthMsg| {
            handle_orderbook_deltas(
                msg,
                &instrument,
                &sender,
                &book_subscriptions,
                &book_sync,
                &ws_client,
                Duration::from_secs(10),
                &spawner,
                UnixNanos::new(1),
            );
        };

        let mut invalid = orderbook_msg("snapshot", 200, true);
        invalid.data.a[0][field] = value.to_string();

        handle(&invalid);
        handle(&orderbook_msg("delta", 201, true));

        assert!(recovery.is_running(), "invalid image completed recovery");
        assert!(book_sync.claim_recovery(instrument_id).is_none());
        rx.try_recv().unwrap_err();

        handle(&orderbook_msg("snapshot", 1, replacement_has_levels));
        handle(&orderbook_msg("delta", 2, true));

        assert!(recovery.is_accepted());

        let DataEvent::Data(Data::BookDeltas(snapshot)) = rx.try_recv().unwrap() else {
            panic!("Expected a replacement snapshot");
        };

        let DataEvent::Data(Data::BookDeltas(delta)) = rx.try_recv().unwrap() else {
            panic!("Expected an incremental update");
        };

        assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
        assert_eq!(
            snapshot.deltas.len(),
            if replacement_has_levels { 5 } else { 1 },
        );
        assert_eq!(delta.deltas[0].action, BookAction::Update);
        assert_eq!(delta.deltas[0].order.order_id, 2);
        assert_eq!(delta.deltas[1].action, BookAction::Delete);
        rx.try_recv().unwrap_err();
        tasks.begin_shutdown();
    }

    #[rstest]
    #[case::gap("delta", 102, "27450.00")]
    #[case::malformed_delta("delta", 101, "not-a-price")]
    #[case::negative_update_id("delta", -1, "27450.00")]
    #[case::malformed_snapshot("snapshot", 200, "not-a-price")]
    #[tokio::test]
    async fn test_handle_orderbook_fault_suppresses_output_and_claims_recovery(
        #[case] msg_type: &str,
        #[case] update_id: i64,
        #[case] bid_price: &str,
    ) {
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let (_, _, _, book_subscriptions, _, _) = empty_subs();
        let book_sync = BookSyncTracker::default();
        let ws_client = BybitWebSocketClient::new_public(None, 20);
        let tasks = TaskGroup::new();
        let spawner = tasks.spawner().unwrap();
        book_subscriptions.insert(instrument_id, Arc::new(BookSubscription::new(50)));
        book_sync.record_subscription(instrument_id, Instant::now(), SnapshotGate::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender = tx.into();
        let mut fault = orderbook_msg(msg_type, update_id, true);
        fault.data.b[0][0] = bid_price.to_string();

        for msg in [orderbook_msg("snapshot", 100, true), fault] {
            handle_orderbook_deltas(
                &msg,
                &instrument,
                &sender,
                &book_subscriptions,
                &book_sync,
                &ws_client,
                Duration::from_secs(1),
                &spawner,
                UnixNanos::new(1),
            );
        }

        let DataEvent::Data(Data::BookDeltas(snapshot)) = rx.try_recv().unwrap() else {
            panic!("Expected book snapshot");
        };

        assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
        rx.try_recv().unwrap_err();
        assert!(book_sync.claim_recovery(instrument_id).is_none());
        tasks.begin_shutdown();
    }

    #[tokio::test]
    async fn test_handle_reconnected_resyncs_books_of_reconnected_socket() {
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let book_sync = BookSyncTracker::default();
        let ws_client = BybitWebSocketClient::new_public(None, 20);
        let tasks = TaskGroup::new();
        let spawner = tasks.spawner().unwrap();
        book_subscriptions.insert(instrument_id, Arc::new(BookSubscription::new(50)));
        book_sync.record_subscription(instrument_id, Instant::now(), SnapshotGate::default());
        let synced = book_sync.accept_snapshot(instrument_id, || Ok((100, ())));
        assert_eq!(synced, Ok(()));

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender = tx.into();
        let snapshot_timeout = Duration::from_secs(10);

        // The update follows the book's position, so only the reconnect can suppress it
        for message in [
            BybitWsMessage::Reconnected,
            BybitWsMessage::Orderbook(orderbook_msg("delta", 101, true)),
        ] {
            handle_ws_message(
                &message,
                &sender,
                &instruments,
                Some(BybitProductType::Linear),
                &trade_subs,
                &ticker_subs,
                &quote_subs,
                &book_subscriptions,
                &book_sync,
                &ws_client,
                &greeks_subs,
                &Arc::new(AtomicMap::new()),
                &bar_types,
                true,
                &DashMap::new(),
                &AtomicSet::new(),
                &mut funding_cache,
                snapshot_timeout,
                &spawner,
                clock,
            );
        }

        let deadline = Instant::now() + snapshot_timeout;
        let recoveries = book_sync.claim_expired_snapshot_recoveries(
            &book_subscriptions,
            BybitProductType::Linear,
            deadline,
        );

        rx.try_recv().unwrap_err();
        assert_eq!(recoveries.len(), 1);
        let (id, depth, recovery) = &recoveries[0];
        assert_eq!((*id, *depth), (instrument_id, 50));
        assert!(recovery.is_running());
        tasks.begin_shutdown();
    }

    #[rstest]
    #[case::unsubscribe(false)]
    #[case::reset(true)]
    #[tokio::test]
    async fn test_book_removal_cancels_running_recovery(#[case] reset: bool) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        client
            .book_subscriptions
            .insert(instrument_id, Arc::new(BookSubscription::new(50)));
        client.book_sync.record_subscription(
            instrument_id,
            Instant::now(),
            SnapshotGate::default(),
        );
        let recovery = client.book_sync.claim_recovery(instrument_id).unwrap();

        if reset {
            client.reset().unwrap();
        } else {
            let command = UnsubscribeBookDeltas::new(
                instrument_id,
                Some(*BYBIT_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            );
            client.unsubscribe_book_deltas(&command).unwrap();
        }

        assert!(recovery.cancellation.is_cancelled());
        assert!(!client.book_subscriptions.contains_key(&instrument_id));
    }

    #[tokio::test]
    async fn test_option_trade_registration_after_capacity_frees() {
        let (mut client, _listener, mut socket, _events) = connect_option_data_client().await;
        let mut output = Box::pin(client.ws_clients[0].stream());
        let ws_client = client.ws_clients[0].clone();
        let (subscriptions, _) = option_subscription_state(&ws_client);
        let first = InstrumentId::from("BTC-26MAR27-45000-C-OPTION.BYBIT");
        let second = InstrumentId::from("BTC-26MAR27-46000-C-OPTION.BYBIT");
        let third = InstrumentId::from("BTC-26MAR27-47000-C-OPTION.BYBIT");
        let refused = InstrumentId::from("ETH-26MAR27-1600-C-OPTION.BYBIT");
        let trade_topic = "publicTrade.BTC";
        let refused_topic = "publicTrade.ETH";
        let retired = "tickers.TRADE-FIXTURE-0";

        for index in 0..BYBIT_OPTION_SUBSCRIPTION_LIMIT - 1 {
            let topic = format!("tickers.TRADE-FIXTURE-{index}");
            subscriptions.add_reference(&topic);
            subscriptions.mark_subscribe(&topic);
            subscriptions.confirm_subscribe(&topic);
        }

        let batch = SubscribeTrades::new(
            [second, refused, third],
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        client
            .subscribe_trades(batch.with_instrument_ids(first))
            .unwrap();
        receive_option_request(&mut socket, "subscribe", trade_topic).await;
        send_option_frame(&mut socket, option_response(&[trade_topic], &[])).await;
        await_option_responses(&mut socket, &mut output).await;

        let error = client.subscribe_trades(batch.clone()).unwrap_err();
        let acceptance = error.downcast_ref::<SubscriptionError>().unwrap();
        assert_eq!(acceptance.instrument_ids_accepted, [second, third]);
        let expected_error = format!(
            "Client error: Option WebSocket subscription limit is {BYBIT_OPTION_SUBSCRIPTION_LIMIT} arguments per connection, requested {}",
            BYBIT_OPTION_SUBSCRIPTION_LIMIT + 1,
        );
        assert_eq!(acceptance.source.to_string(), expected_error);
        assert_eq!(subscriptions.get_reference_count(trade_topic), 3);
        assert_eq!(subscriptions.get_reference_count(refused_topic), 0);
        assert_eq!(
            *client.trade_subs.load().as_ref(),
            AHashSet::from([first, second, third])
        );
        assert_eq!(
            *ws_client.trade_subs().load().as_ref(),
            AHashSet::from([first, second, third])
        );
        assert!(
            !subscriptions
                .all_topics()
                .iter()
                .any(|topic| topic == refused_topic)
        );

        ws_client
            .unsubscribe(vec![retired.to_string()])
            .await
            .unwrap();
        receive_option_request(&mut socket, "unsubscribe", retired).await;
        let subscribe = batch.with_instrument_ids(refused);
        let error = client.subscribe_trades(subscribe.clone()).unwrap_err();
        let acceptance = error.downcast_ref::<SubscriptionError>().unwrap();
        assert!(acceptance.instrument_ids_accepted.is_empty());
        assert_eq!(acceptance.source.to_string(), expected_error);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), [retired]);
        assert_eq!(subscriptions.get_reference_count(refused_topic), 0);
        assert!(!client.trade_subs.contains(&refused));
        assert!(!ws_client.trade_subs().contains(&refused));

        send_option_frame(&mut socket, option_response(&[retired], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(
            ws_client.subscription_count(),
            BYBIT_OPTION_SUBSCRIPTION_LIMIT - 1
        );

        client.subscribe_trades(subscribe).unwrap();
        receive_option_request(&mut socket, "subscribe", refused_topic).await;
        send_option_frame(&mut socket, option_response(&[refused_topic], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(subscriptions.get_reference_count(trade_topic), 3);
        assert_eq!(subscriptions.get_reference_count(refused_topic), 1);
        assert_eq!(
            ws_client.subscription_count(),
            BYBIT_OPTION_SUBSCRIPTION_LIMIT
        );
        assert!(client.trade_subs.contains(&refused));
        assert!(ws_client.trade_subs().contains(&refused));
        client.ws_clients[0].close().await.unwrap();
    }

    #[tokio::test]
    async fn test_option_trade_registration_and_retirement_are_synchronous() {
        let (mut client, listener, mut socket, _events) = connect_option_data_client().await;
        let mut output = Box::pin(client.ws_clients[0].stream());
        let ws_client = client.ws_clients[0].clone();
        let (subscriptions, subscription_guard) = option_subscription_state(&ws_client);
        let first = InstrumentId::from("BTC-26MAR27-45000-C-OPTION.BYBIT");
        let second = InstrumentId::from("BTC-26MAR27-46000-C-OPTION.BYBIT");
        let unregistered = InstrumentId::from("BTC-26MAR27-47000-C-OPTION.BYBIT");
        let topic = "publicTrade.BTC";

        let subscribe = SubscribeTrades::new(
            [first, second],
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let release = UnsubscribeTrades::new(
            [first, unregistered],
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let guard = subscription_guard.lock().await;
        client.subscribe_trades(subscribe.clone()).unwrap();
        client
            .subscribe_trades(subscribe.with_instrument_ids(second))
            .unwrap();
        assert_eq!(subscriptions.get_reference_count(topic), 2);

        client.unsubscribe_trades(&release).unwrap();
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(subscriptions.pending_subscribe_topics(), [topic]);
        assert_eq!(*client.trade_subs.load().as_ref(), AHashSet::from([second]));
        assert_eq!(
            *ws_client.trade_subs().load().as_ref(),
            AHashSet::from([second])
        );

        client
            .unsubscribe_trades(&release.with_instrument_ids(second))
            .unwrap();
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), [topic]);
        assert!(client.trade_subs.is_empty());
        assert!(ws_client.trade_subs().is_empty());
        drop(guard);

        receive_option_request(&mut socket, "subscribe", topic).await;
        send_option_frame(&mut socket, option_response(&[topic], &[])).await;
        receive_option_request(&mut socket, "unsubscribe", topic).await;
        send_option_frame(&mut socket, option_response(&[topic], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert!(subscriptions.all_topics().is_empty());
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(subscriptions.get_reference_count(topic), 0);

        socket.close(None).await.unwrap();
        let mut socket = accept_option_socket(&listener).await;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), output.next())
                .await
                .unwrap(),
            Some(BybitWsMessage::Reconnected)
        ));

        let control_topic = "tickers.BTC-26MAR27-45000-C";
        client
            .subscribe_quotes(SubscribeQuotes::new(
                first,
                Some(*BYBIT_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        receive_option_request(&mut socket, "subscribe", control_topic).await;
        send_option_frame(&mut socket, option_response(&[control_topic], &[])).await;
        await_option_responses(&mut socket, &mut output).await;
        assert_eq!(subscriptions.all_topics(), [control_topic]);
        client.ws_clients[0].close().await.unwrap();
    }

    #[tokio::test]
    async fn test_reset_clears_trade_subscriptions() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let instrument_id = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");
        client.trade_subs.insert(instrument_id);

        client.reset().unwrap();

        assert!(!client.trade_subs.contains(&instrument_id));
    }

    fn trade_and_bar_subscriptions() -> (SubscribeTrades, SubscribeBars) {
        let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");

        let trade = SubscribeTrades::new(
            bar_type.instrument_id(),
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let bars = SubscribeBars::new(
            bar_type,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        (trade, bars)
    }

    #[rstest]
    #[case::reset(true)]
    #[case::closed_sender(false)]
    #[tokio::test]
    async fn test_trade_and_bar_subscription_refusal_leaves_no_state(#[case] reset: bool) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let ws_client = client.ws_clients[0].clone();
        let (mut commands, _, subscriptions) = book_command_channel(&ws_client).await;
        let (trade, bars) = trade_and_bar_subscriptions();

        if reset {
            client.reset().unwrap();
        } else {
            commands.close();
        }

        let trades = client.subscribe_trades(trade);
        let bars = client.subscribe_bars(bars);

        let expected = if reset {
            "Bybit data command task admission is closed"
        } else {
            "WebSocket send error: Failed to send subscribe command: channel closed"
        };

        for result in [trades, bars] {
            let refusal = result.unwrap_err().downcast::<SubscriptionError>().unwrap();
            assert_eq!(refusal.source.to_string(), expected);
            assert_eq!(refusal.instrument_ids_accepted, []);
            assert_eq!(refusal.bar_types_accepted, []);
        }

        assert!(client.trade_subs.is_empty());
        assert!(ws_client.trade_subs().is_empty());
        assert!(ws_client.bar_types_cache().is_empty());
        assert_eq!(subscriptions.get_reference_count("publicTrade.BTCUSDT"), 0);
        assert_eq!(subscriptions.get_reference_count("kline.5.BTCUSDT"), 0);
        assert!(subscriptions.all_topics().is_empty());
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert!(commands.is_empty());
        assert!(client.command_tasks.is_empty());
    }

    #[tokio::test]
    async fn test_trade_filter_at_handler_wake() {
        use std::task::{Context, Wake, Waker};

        struct TradeWake {
            instrument_id: InstrumentId,
            trade_subs: Arc<AtomicSet<InstrumentId>>,
            snapshots: std::sync::mpsc::Sender<bool>,
        }

        impl Wake for TradeWake {
            fn wake(self: Arc<Self>) {
                self.snapshots
                    .send(self.trade_subs.contains(&self.instrument_id))
                    .unwrap();
            }
        }

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let (mut commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let (tx, rx) = std::sync::mpsc::channel();

        let waker = Waker::from(Arc::new(TradeWake {
            instrument_id,
            trade_subs: Arc::clone(&client.trade_subs),
            snapshots: tx,
        }));

        let mut cx = Context::from_waker(&waker);

        for (subscribe, op) in [(true, "subscribe"), (false, "unsubscribe")] {
            assert!(commands.poll_recv(&mut cx).is_pending());
            client
                .update_trade_subscription(instrument_id, subscribe)
                .unwrap();
            assert_eq!(rx.try_recv().unwrap(), subscribe);
            assert_subscription_commands(&mut commands, op, ["publicTrade.BTCUSDT"]);
        }

        assert!(commands.is_empty());
    }

    #[rstest]
    #[case::active(false)]
    #[case::shutdown(true)]
    #[tokio::test]
    async fn test_trade_and_bar_release_before_confirmation(#[case] shutdown: bool) {
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let ws_client = client.ws_clients[0].clone();
        let (mut commands, _, subscriptions) = book_command_channel(&ws_client).await;
        let (_, guard) = option_subscription_state(&ws_client);
        let _guard = guard.lock().await;
        let (trades, bars) = trade_and_bar_subscriptions();
        let instrument_id = trades.instrument_ids[0];
        let bar_type = bars.bar_types[0];

        let release_trades = UnsubscribeTrades::new(
            instrument_id,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let release_bars = UnsubscribeBars::new(
            bar_type,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let topics = ["publicTrade.BTCUSDT", "kline.5.BTCUSDT"];
        let tasks = client.command_tasks.spawner().unwrap();
        let instruments = build_instruments(&[linear_instrument()]);
        let trade = serde_json::from_str(&load_test_json("ws_public_trade.json")).unwrap();
        let mut kline: BybitWsKlineMsg =
            serde_json::from_str(&load_test_json("ws_kline.json")).unwrap();
        kline.data[0].confirm = true;
        let frames = [BybitWsMessage::Trade(trade), BybitWsMessage::Kline(kline)];
        let dispatch = |client: &BybitDataClient| {
            for message in &frames {
                handle_ws_message(
                    message,
                    &client.data_sender,
                    &instruments,
                    ws_client.product_type(),
                    &client.trade_subs,
                    &client.ticker_subs,
                    &client.quote_subs,
                    &client.book_subscriptions,
                    &client.book_sync,
                    &ws_client,
                    &client.option_greeks_subs,
                    &client.liquidation_subs,
                    ws_client.bar_types_cache(),
                    true,
                    &client.last_quotes,
                    &client.funding_delivered,
                    &mut AHashMap::new(),
                    Duration::ZERO,
                    &tasks,
                    client.clock,
                );
            }
        };

        client.subscribe_trades(trades.clone()).unwrap();
        client.subscribe_bars(bars.clone()).unwrap();

        if shutdown {
            client.stop().unwrap();
        }

        client.unsubscribe_trades(&release_trades).unwrap();
        client.unsubscribe_bars(&release_bars).unwrap();

        assert_subscription_commands(&mut commands, "subscribe", topics);

        if !shutdown {
            assert_subscription_commands(&mut commands, "unsubscribe", topics);
        }

        assert!(commands.is_empty());
        assert!(client.command_tasks.is_empty());
        assert!(client.trade_subs.is_empty());
        assert!(ws_client.trade_subs().is_empty());
        assert!(ws_client.bar_types_cache().is_empty());

        for topic in topics {
            assert_eq!(subscriptions.get_reference_count(topic), 0);
            subscriptions.confirm_subscribe(topic);
            subscriptions.mark_failure(topic);
        }

        let mut pending = subscriptions.pending_unsubscribe_topics();
        pending.sort_unstable();

        if shutdown {
            assert!(pending.is_empty());
        } else {
            assert_eq!(pending, [topics[1], topics[0]]);
        }

        assert!(subscriptions.reset_after_reconnect().is_empty());
        dispatch(&client);
        assert!(events.is_empty());

        if !shutdown {
            client.subscribe_trades(trades.clone()).unwrap();
            client.subscribe_bars(bars.clone()).unwrap();
            client.subscribe_trades(trades).unwrap();
            client.subscribe_bars(bars).unwrap();
            client.unsubscribe_trades(&release_trades).unwrap();
            client.unsubscribe_bars(&release_bars).unwrap();

            for topic in topics {
                subscriptions.confirm_unsubscribe(topic);
                assert_eq!(subscriptions.get_reference_count(topic), 1);
            }

            assert_subscription_commands(&mut commands, "subscribe", topics);
            assert!(commands.is_empty());
            dispatch(&client);

            let DataEvent::Data(Data::Trade(tick)) = events.try_recv().unwrap() else {
                panic!("Expected a trade after resubscribe");
            };

            let DataEvent::Data(Data::Bar(bar)) = events.try_recv().unwrap() else {
                panic!("Expected a bar after resubscribe");
            };

            assert_eq!(tick.instrument_id, instrument_id);
            assert_eq!(bar.bar_type, bar_type);
            assert!(events.is_empty());
        }
    }

    fn assert_subscription_commands<const N: usize>(
        commands: &mut tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
        op: &str,
        topics: [&str; N],
    ) {
        for topic in topics {
            let command = commands.try_recv().unwrap();
            let payloads = match command {
                HandlerCommand::Subscribe { topics } if op == "subscribe" => topics,
                HandlerCommand::Unsubscribe { topics } if op == "unsubscribe" => topics,
                _ => panic!("Expected {op} for {topic}"),
            };

            assert_eq!(payloads.len(), 1);
            let request: Value = serde_json::from_str(&payloads[0]).unwrap();
            assert_eq!(request, json!({"op": op, "args": [topic], "req_id": topic}));
        }
    }

    #[tokio::test]
    async fn test_trade_command_accepts_only_members_with_an_open_sender() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = BybitDataClientConfig {
            product_types: vec![BybitProductType::Linear, BybitProductType::Spot],
            ..Default::default()
        };

        let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
        let (mut commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let first = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let refused = InstrumentId::from("BTCUSDT-SPOT.BYBIT");
        let last = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let (trades, _) = trade_and_bar_subscriptions();
        let command = trades.with_instrument_ids([first, refused, last]);

        let error = client.subscribe_trades(command).unwrap_err();
        let partial = error.downcast_ref::<SubscriptionError>().unwrap();

        assert_eq!(partial.instrument_ids_accepted, [first, last]);
        assert_eq!(partial.bar_types_accepted, []);
        assert_eq!(
            *client.trade_subs.load().as_ref(),
            AHashSet::from([first, last])
        );
        assert_subscription_commands(
            &mut commands,
            "subscribe",
            ["publicTrade.ETHUSDT", "publicTrade.BTCUSDT"],
        );
        assert!(commands.is_empty());
        assert!(client.ws_clients[1].trade_subs().is_empty());
    }

    #[rstest]
    #[case::subscribe(true)]
    #[case::unsubscribe(false)]
    #[tokio::test]
    async fn test_trade_command_rejects_unconfigured_product_before_dispatch(
        #[case] subscribe: bool,
    ) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let mut client = BybitDataClient::new(
            *BYBIT_CLIENT_ID,
            BybitDataClientConfig {
                product_types: vec![BybitProductType::Linear],
                ..Default::default()
            },
        )
        .unwrap();

        let instrument_id = InstrumentId::from("BTCUSD-INVERSE.BYBIT");
        let ws = client
            .get_ws_client_for_product(BybitProductType::Linear)
            .unwrap()
            .clone();

        let result = if subscribe {
            client.subscribe_trades(SubscribeTrades::new(
                instrument_id,
                Some(*BYBIT_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
        } else {
            client.trade_subs.insert(instrument_id);
            ws.trade_subs().insert(instrument_id);
            client.unsubscribe_trades(&UnsubscribeTrades::new(
                instrument_id,
                Some(*BYBIT_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
        };

        assert_eq!(
            result.unwrap_err().root_cause().to_string(),
            "No Bybit WebSocket client configured for Inverse",
        );
        assert!(client.command_tasks.is_empty());
        assert_eq!(client.trade_subs.contains(&instrument_id), !subscribe);
        assert_eq!(ws.trade_subs().contains(&instrument_id), !subscribe);
    }

    fn inverse_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_inverse.json");
        let response: BybitInstrumentInverseResponse = serde_json::from_str(&json).unwrap();
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        parse_inverse_instrument(&response.result.list[0], ts, ts).unwrap()
    }

    fn ticker_client(
        product_type: BybitProductType,
    ) -> (
        BybitDataClient,
        InstrumentAny,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) {
        let (tx, events) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = BybitDataClientConfig {
            product_types: vec![product_type],
            ..Default::default()
        };

        let client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();

        let instrument = match product_type {
            BybitProductType::Inverse => inverse_instrument(),
            _ => linear_instrument(),
        };

        (client, instrument, events)
    }

    fn update_ticker_consumer(
        client: &mut BybitDataClient,
        consumer: &str,
        instrument_ids: &[InstrumentId],
        subscribe: bool,
    ) -> anyhow::Result<()> {
        let ids = instrument_ids.to_vec();
        let client_id = Some(*BYBIT_CLIENT_ID);
        let command_id = UUID4::new();
        let ts = UnixNanos::default();

        match (consumer, subscribe) {
            ("mark_prices", true) => client.subscribe_mark_prices(SubscribeMarkPrices::new(
                ids, client_id, None, command_id, ts, None, None,
            )),
            ("mark_prices", false) => client.unsubscribe_mark_prices(&UnsubscribeMarkPrices::new(
                ids, client_id, None, command_id, ts, None, None,
            )),
            ("index_prices", true) => client.subscribe_index_prices(SubscribeIndexPrices::new(
                ids, client_id, None, command_id, ts, None, None,
            )),
            ("index_prices", false) => client.unsubscribe_index_prices(
                &UnsubscribeIndexPrices::new(ids, client_id, None, command_id, ts, None, None),
            ),
            ("funding", true) => client.subscribe_funding_rates(SubscribeFundingRates::new(
                ids, client_id, None, command_id, ts, None, None,
            )),
            ("funding", false) => client.unsubscribe_funding_rates(&UnsubscribeFundingRates::new(
                ids, client_id, None, command_id, ts, None, None,
            )),
            ("option_greeks", true) => client.subscribe_option_greeks(SubscribeOptionGreeks::new(
                ids, client_id, None, command_id, ts, None, None,
            )),
            ("option_greeks", false) => client.unsubscribe_option_greeks(
                &UnsubscribeOptionGreeks::new(ids, client_id, None, command_id, ts, None, None),
            ),
            _ => anyhow::bail!("Unexpected ticker consumer {consumer}"),
        }
    }

    fn ticker_frame(instrument: &InstrumentAny, msg_type: &str, fields: &Value) -> BybitWsMessage {
        let raw_symbol = instrument.raw_symbol();
        let mut data = fields.clone();
        data["symbol"] = json!(raw_symbol);

        let frame = json!({
            "topic": format!("tickers.{raw_symbol}"),
            "type": msg_type,
            "data": data,
            "cs": 24_987_956_059_i64,
            "ts": 1_673_272_861_686_i64,
        });

        BybitWsMessage::TickerLinear(serde_json::from_value(frame).unwrap())
    }

    fn ticker_snapshot(instrument: &InstrumentAny) -> BybitWsMessage {
        let json = load_test_json("ws_ticker_linear.json");
        let frame: Value = serde_json::from_str(&json).unwrap();
        ticker_frame(instrument, "snapshot", &frame["data"])
    }

    fn handle_ticker(
        client: &BybitDataClient,
        instrument: &InstrumentAny,
        message: &BybitWsMessage,
        funding_cache: &mut AHashMap<Ustr, FundingCacheEntry>,
    ) {
        let ws_client = &client.ws_clients[0];

        handle_ws_message(
            message,
            &client.data_sender,
            &build_instruments(std::slice::from_ref(instrument)),
            ws_client.product_type(),
            &client.trade_subs,
            &client.ticker_subs,
            &client.quote_subs,
            &client.book_subscriptions,
            &client.book_sync,
            ws_client,
            &client.option_greeks_subs,
            &client.liquidation_subs,
            ws_client.bar_types_cache(),
            true,
            &client.last_quotes,
            &client.funding_delivered,
            funding_cache,
            Duration::ZERO,
            &client.command_tasks.spawner().unwrap(),
            client.clock,
        );
    }

    fn assert_ticker_event(event: DataEvent, consumer: &str, instrument_id: InstrumentId) {
        match (event, consumer) {
            (DataEvent::Data(Data::MarkPrice(update)), "mark_prices") => {
                assert_eq!(update.instrument_id, instrument_id);
                assert_eq!(update.value.as_decimal(), dec!(17217.3));
            }
            (DataEvent::Data(Data::IndexPrice(update)), "index_prices") => {
                assert_eq!(update.instrument_id, instrument_id);
                assert_eq!(update.value.as_decimal(), dec!(17227.4));
            }
            (DataEvent::Data(Data::FundingRate(update)), "funding") => {
                assert_eq!(update.instrument_id, instrument_id);
                assert_eq!(update.rate, dec!(-0.000212));
                assert_eq!(update.interval, Some(480));
                assert_eq!(
                    update.next_funding_ns,
                    Some(UnixNanos::from(1_673_280_000_000_000_000))
                );
            }
            (event, _) => panic!("Expected {consumer}, was {event:?}"),
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_ticker_subscription_refusal_leaves_no_state(
        #[values(BybitProductType::Linear, BybitProductType::Inverse)]
        product_type: BybitProductType,
        #[values("mark_prices", "index_prices", "funding")] consumer: &str,
        #[values(true, false)] reset: bool,
    ) {
        let (mut client, instrument, _events) = ticker_client(product_type);
        let instrument_id = instrument.id();
        let topic = format!("tickers.{}", instrument.raw_symbol());
        let (mut commands, _, subscriptions) = book_command_channel(&client.ws_clients[0]).await;

        if reset {
            client.reset().unwrap();
        } else {
            commands.close();
        }

        let error =
            update_ticker_consumer(&mut client, consumer, &[instrument_id], true).unwrap_err();
        let refusal = error.downcast::<SubscriptionError>().unwrap();

        let expected = if reset {
            "Bybit data command task admission is closed"
        } else {
            "WebSocket send error: Failed to send subscribe command: channel closed"
        };

        assert_eq!(refusal.source.to_string(), expected);
        assert_eq!(refusal.instrument_ids_accepted, []);
        assert!(client.ticker_subs.is_empty());
        assert_eq!(subscriptions.get_reference_count(&topic), 0);
        assert!(subscriptions.is_empty());
        assert!(commands.is_empty());
        assert!(client.command_tasks.is_empty());

        update_ticker_consumer(&mut client, consumer, &[instrument_id], false).unwrap();
        assert!(client.ticker_subs.is_empty());
        assert!(subscriptions.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_ticker_release_before_confirmation(
        #[values(BybitProductType::Linear, BybitProductType::Inverse)]
        product_type: BybitProductType,
        #[values("mark_prices", "index_prices", "funding")] consumer: &str,
        #[values(true, false)] ack_before_renewal: bool,
    ) {
        let (mut client, instrument, mut events) = ticker_client(product_type);
        let ids = [instrument.id()];
        let topic = format!("tickers.{}", instrument.raw_symbol());
        let topic = topic.as_str();
        let (mut commands, _, subscriptions) = book_command_channel(&client.ws_clients[0]).await;
        let snapshot = ticker_snapshot(&instrument);
        let mut funding_cache = AHashMap::new();

        update_ticker_consumer(&mut client, consumer, &ids, true).unwrap();
        assert_eq!(subscriptions.pending_subscribe_topics(), [topic]);
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert_ticker_event(events.try_recv().unwrap(), consumer, ids[0]);

        update_ticker_consumer(&mut client, consumer, &ids, false).unwrap();
        assert_subscription_commands(&mut commands, "subscribe", [topic]);
        assert_subscription_commands(&mut commands, "unsubscribe", [topic]);
        assert!(commands.is_empty());
        assert!(client.command_tasks.is_empty());
        assert!(client.ticker_subs.is_empty());
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert_eq!(subscriptions.pending_unsubscribe_topics(), [topic]);

        if ack_before_renewal {
            subscriptions.confirm_subscribe(topic);
            assert!(subscriptions.all_topics().is_empty());
        }

        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert!(events.is_empty());

        update_ticker_consumer(&mut client, consumer, &ids, true).unwrap();
        assert_subscription_commands(&mut commands, "subscribe", [topic]);
        assert!(commands.is_empty());

        if !ack_before_renewal {
            subscriptions.confirm_subscribe(topic);
        }

        subscriptions.confirm_unsubscribe(topic);
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        assert_eq!(subscriptions.all_topics(), [topic]);
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert_ticker_event(events.try_recv().unwrap(), consumer, ids[0]);
        assert!(events.is_empty());

        update_ticker_consumer(&mut client, consumer, &ids, false).unwrap();
        assert_subscription_commands(&mut commands, "unsubscribe", [topic]);
        assert!(subscriptions.reset_after_reconnect().is_empty());
        assert!(subscriptions.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_ticker_release_after_shutdown(
        #[values("mark_prices", "index_prices", "funding")] consumer: &str,
    ) {
        let (mut client, instrument, _events) = ticker_client(BybitProductType::Linear);
        let ids = [instrument.id()];
        let (mut commands, _, subscriptions) = book_command_channel(&client.ws_clients[0]).await;
        update_ticker_consumer(&mut client, consumer, &ids, true).unwrap();
        client.stop().unwrap();

        update_ticker_consumer(&mut client, consumer, &ids, false).unwrap();
        assert_subscription_commands(&mut commands, "subscribe", ["tickers.BTCUSDT"]);
        assert!(commands.is_empty());
        assert!(client.ticker_subs.is_empty());
        assert_eq!(subscriptions.get_reference_count("tickers.BTCUSDT"), 0);
        assert!(subscriptions.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_ticker_consumers_share_one_registration(
        #[values(BybitProductType::Linear, BybitProductType::Inverse)]
        product_type: BybitProductType,
        #[values("mark_prices", "index_prices", "funding")] surviving: &str,
    ) {
        let consumers = ["mark_prices", "index_prices", "funding"];
        let (mut client, instrument, mut events) = ticker_client(product_type);
        let ids = [instrument.id()];
        let topic = format!("tickers.{}", instrument.raw_symbol());
        let topic = topic.as_str();
        let (mut commands, _, subscriptions) = book_command_channel(&client.ws_clients[0]).await;
        let snapshot = ticker_snapshot(&instrument);
        let mut funding_cache = AHashMap::new();

        for consumer in consumers {
            update_ticker_consumer(&mut client, consumer, &ids, true).unwrap();
            update_ticker_consumer(&mut client, consumer, &ids, true).unwrap();
        }

        assert_subscription_commands(&mut commands, "subscribe", [topic]);
        assert!(commands.is_empty());
        assert_eq!(subscriptions.get_reference_count(topic), 1);
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert_eq!(events.len(), 3);

        while events.try_recv().is_ok() {}

        for consumer in consumers {
            if consumer != surviving {
                update_ticker_consumer(&mut client, consumer, &ids, false).unwrap();
                update_ticker_consumer(&mut client, consumer, &ids, false).unwrap();
            }
        }

        assert!(commands.is_empty());
        assert_eq!(subscriptions.reset_after_reconnect(), [topic]);
        assert_eq!(
            client.ticker_subs.get_cloned(&ids[0]),
            Some(AHashSet::from_iter([surviving]))
        );

        for message in [&BybitWsMessage::Reconnected, &snapshot] {
            handle_ticker(&client, &instrument, message, &mut funding_cache);
        }

        assert_ticker_event(events.try_recv().unwrap(), surviving, ids[0]);
        assert!(events.is_empty());

        update_ticker_consumer(&mut client, surviving, &ids, false).unwrap();
        update_ticker_consumer(&mut client, surviving, &ids, false).unwrap();
        assert_subscription_commands(&mut commands, "unsubscribe", [topic]);
        assert!(commands.is_empty());
        assert!(client.ticker_subs.is_empty());
        assert_eq!(subscriptions.get_reference_count(topic), 0);
        assert!(subscriptions.reset_after_reconnect().is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_ticker_consumer_cannot_join_closed_registration(
        #[values(BybitProductType::Linear, BybitProductType::Inverse)]
        product_type: BybitProductType,
        #[values("mark_prices", "index_prices", "funding")] joining: &str,
    ) {
        let (mut client, instrument, _events) = ticker_client(product_type);
        let ids = [instrument.id()];
        let topic = format!("tickers.{}", instrument.raw_symbol());
        let (mut commands, _, subscriptions) = book_command_channel(&client.ws_clients[0]).await;

        let holder = if joining == "mark_prices" {
            "index_prices"
        } else {
            "mark_prices"
        };

        update_ticker_consumer(&mut client, holder, &ids, true).unwrap();
        commands.close();

        let error = update_ticker_consumer(&mut client, joining, &ids, true).unwrap_err();
        let refusal = error.downcast::<SubscriptionError>().unwrap();
        assert_eq!(
            refusal.source.to_string(),
            "WebSocket send error: Failed to send subscribe command: channel closed"
        );
        assert_eq!(refusal.instrument_ids_accepted, []);
        assert_eq!(
            client.ticker_subs.get_cloned(&ids[0]),
            Some(AHashSet::from_iter([holder]))
        );
        assert_eq!(subscriptions.get_reference_count(&topic), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn test_ticker_demand_follows_greeks_release(
        #[values(BybitProductType::Linear, BybitProductType::Inverse)]
        product_type: BybitProductType,
        #[values("mark_prices", "index_prices", "funding")] consumer: &str,
    ) {
        let (mut client, instrument, mut events) = ticker_client(product_type);
        let ids = [instrument.id()];
        let topic = format!("tickers.{}", instrument.raw_symbol());
        let topic = topic.as_str();
        let (mut commands, _, subscriptions) = book_command_channel(&client.ws_clients[0]).await;

        update_ticker_consumer(&mut client, "option_greeks", &ids, true).unwrap();
        assert!(client.option_greeks_subs.contains(&ids[0]));
        update_ticker_consumer(&mut client, "option_greeks", &ids, false).unwrap();
        assert!(client.option_greeks_subs.is_empty());
        update_ticker_consumer(&mut client, consumer, &ids, true).unwrap();

        assert_subscription_commands(&mut commands, "subscribe", [topic]);
        assert_subscription_commands(&mut commands, "unsubscribe", [topic]);
        assert_subscription_commands(&mut commands, "subscribe", [topic]);
        assert!(commands.is_empty());
        assert!(client.command_tasks.is_empty());
        assert_eq!(subscriptions.get_reference_count(topic), 1);

        let snapshot = ticker_snapshot(&instrument);
        handle_ticker(&client, &instrument, &snapshot, &mut AHashMap::new());
        assert_ticker_event(events.try_recv().unwrap(), consumer, ids[0]);
        assert!(events.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_ticker_consumers_with_one_topic_keep_their_own_filters(
        #[values("mark_prices", "index_prices", "funding")] consumer: &str,
    ) {
        let (mut client, instrument, mut events) = ticker_client(BybitProductType::Linear);
        let id = instrument.id();
        let id_without_suffix = InstrumentId::from("BTCUSDT.BYBIT");
        let topic = "tickers.BTCUSDT";
        let (mut commands, _, subscriptions) = book_command_channel(&client.ws_clients[0]).await;

        update_ticker_consumer(&mut client, consumer, &[id_without_suffix], true).unwrap();
        update_ticker_consumer(&mut client, consumer, &[id], true).unwrap();
        assert_subscription_commands(&mut commands, "subscribe", [topic]);
        assert!(commands.is_empty());
        assert_eq!(subscriptions.get_reference_count(topic), 2);

        let snapshot = ticker_snapshot(&instrument);
        handle_ticker(&client, &instrument, &snapshot, &mut AHashMap::new());
        assert_ticker_event(events.try_recv().unwrap(), consumer, id);

        update_ticker_consumer(&mut client, consumer, &[id], false).unwrap();
        assert!(commands.is_empty());
        assert!(!client.ticker_subs.contains_key(&id));
        assert!(client.ticker_subs.contains_key(&id_without_suffix));
        assert_eq!(subscriptions.get_reference_count(topic), 1);

        update_ticker_consumer(&mut client, consumer, &[id_without_suffix], false).unwrap();
        assert_subscription_commands(&mut commands, "unsubscribe", [topic]);
        assert!(commands.is_empty());
        assert!(client.ticker_subs.is_empty());
        assert!(subscriptions.reset_after_reconnect().is_empty());
    }

    #[rstest]
    #[case::mark_prices("mark_prices")]
    #[case::index_prices("index_prices")]
    #[tokio::test]
    async fn test_funding_joins_active_ticker_registration(#[case] holder: &str) {
        let (mut client, instrument, mut events) = ticker_client(BybitProductType::Linear);
        let ids = [instrument.id()];
        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let mut funding_cache = AHashMap::new();

        update_ticker_consumer(&mut client, holder, &ids, true).unwrap();
        let snapshot = ticker_snapshot(&instrument);
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert_ticker_event(events.try_recv().unwrap(), holder, ids[0]);

        // The shared registration sends no new snapshot, only a delta without funding fields
        let delta = ticker_frame(&instrument, "delta", &json!({"lastPrice": "17216.50"}));

        for _ in 0..2 {
            update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
            handle_ticker(&client, &instrument, &delta, &mut funding_cache);
            assert_ticker_event(events.try_recv().unwrap(), "funding", ids[0]);
            handle_ticker(&client, &instrument, &delta, &mut funding_cache);
            assert!(events.is_empty());
            update_ticker_consumer(&mut client, "funding", &ids, false).unwrap();
        }
    }

    #[rstest]
    #[case::rate_only(json!({"fundingRate": "0.0001"}), dec!(0.0001), 1_673_280_000_000_000_000)]
    #[case::next_time_only(
        json!({"nextFundingTime": "1673308800000"}),
        dec!(-0.000212),
        1_673_308_800_000_000_000
    )]
    #[tokio::test]
    async fn test_funding_delta_keeps_omitted_fields(
        #[case] fields: Value,
        #[case] rate: Decimal,
        #[case] next_funding_ns: u64,
    ) {
        let (mut client, instrument, mut events) = ticker_client(BybitProductType::Linear);
        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let mut funding_cache = AHashMap::new();
        update_ticker_consumer(&mut client, "funding", &[instrument.id()], true).unwrap();
        let snapshot = ticker_snapshot(&instrument);
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert_ticker_event(events.try_recv().unwrap(), "funding", instrument.id());

        let delta = ticker_frame(&instrument, "delta", &fields);
        handle_ticker(&client, &instrument, &delta, &mut funding_cache);

        let DataEvent::Data(Data::FundingRate(update)) = events.try_recv().unwrap() else {
            panic!("Expected a funding rate after a changed field");
        };

        assert_eq!(update.rate, rate);
        assert_eq!(update.interval, Some(480));
        assert_eq!(
            update.next_funding_ns,
            Some(UnixNanos::from(next_funding_ns))
        );
        assert!(events.is_empty());
    }

    #[rstest]
    #[case::joins_invalid_snapshot(false)]
    #[case::follows_delivered_rate(true)]
    #[tokio::test]
    async fn test_funding_delivers_after_invalid_field_is_corrected(#[case] delivered: bool) {
        let (mut client, instrument, mut events) = ticker_client(BybitProductType::Linear);
        let ids = [instrument.id()];
        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let mut funding_cache = AHashMap::new();
        let invalid = json!({"fundingRate": "0.0001", "fundingIntervalHour": "invalid"});

        if delivered {
            update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
            let snapshot = ticker_snapshot(&instrument);
            handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
            assert_ticker_event(events.try_recv().unwrap(), "funding", ids[0]);
            let frame = ticker_frame(&instrument, "delta", &invalid);
            handle_ticker(&client, &instrument, &frame, &mut funding_cache);
        } else {
            update_ticker_consumer(&mut client, "mark_prices", &ids, true).unwrap();
            let frame = ticker_frame(&instrument, "snapshot", &invalid);
            handle_ticker(&client, &instrument, &frame, &mut funding_cache);
            update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
        }

        let unrelated = ticker_frame(&instrument, "delta", &json!({"lastPrice": "17216.50"}));
        handle_ticker(&client, &instrument, &unrelated, &mut funding_cache);
        assert!(events.is_empty());

        let fields = json!({"fundingRate": "0.0001", "fundingIntervalHour": "4"});
        let corrected = ticker_frame(&instrument, "delta", &fields);
        handle_ticker(&client, &instrument, &corrected, &mut funding_cache);

        let DataEvent::Data(Data::FundingRate(update)) = events.try_recv().unwrap() else {
            panic!("Expected a funding rate after the corrected field");
        };

        assert_eq!(update.rate, dec!(0.0001));
        assert_eq!(update.interval, Some(240));
        handle_ticker(&client, &instrument, &corrected, &mut funding_cache);
        assert!(events.is_empty());
    }

    #[rstest]
    #[case::topic_held_by_another_id(true)]
    #[case::topic_released_and_renewed(false)]
    #[tokio::test]
    async fn test_funding_renewal_delivers_rate_changed_without_demand(#[case] held: bool) {
        let (mut client, instrument, mut events) = ticker_client(BybitProductType::Linear);
        let ids = [instrument.id()];
        let id_without_suffix = InstrumentId::from("BTCUSDT.BYBIT");
        let (mut commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let mut funding_cache = AHashMap::new();

        if held {
            let ids = [id_without_suffix];
            update_ticker_consumer(&mut client, "mark_prices", &ids, true).unwrap();
        }

        update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
        let snapshot = ticker_snapshot(&instrument);
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert_ticker_event(events.try_recv().unwrap(), "funding", ids[0]);
        update_ticker_consumer(&mut client, "funding", &ids, false).unwrap();

        let fields = json!({
            "fundingRate": "0.0001",
            "nextFundingTime": "1673308800000",
            "fundingIntervalHour": "4",
        });

        let changed = ticker_frame(&instrument, "delta", &fields);
        handle_ticker(&client, &instrument, &changed, &mut funding_cache);
        assert!(events.is_empty());

        update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
        let unrelated = ticker_frame(&instrument, "delta", &json!({"lastPrice": "17216.50"}));
        handle_ticker(&client, &instrument, &unrelated, &mut funding_cache);

        let DataEvent::Data(Data::FundingRate(update)) = events.try_recv().unwrap() else {
            panic!("Expected a funding rate after renewed demand");
        };

        assert_eq!(update.instrument_id, ids[0]);
        assert_eq!(update.rate, dec!(0.0001));
        assert_eq!(update.interval, Some(240));
        assert_eq!(
            update.next_funding_ns,
            Some(UnixNanos::from(1_673_308_800_000_000_000))
        );
        assert!(events.is_empty());

        assert_subscription_commands(&mut commands, "subscribe", ["tickers.BTCUSDT"]);

        if !held {
            assert_subscription_commands(&mut commands, "unsubscribe", ["tickers.BTCUSDT"]);
            assert_subscription_commands(&mut commands, "subscribe", ["tickers.BTCUSDT"]);
        }

        assert!(commands.is_empty());
    }

    // Rate, interval in minutes, and next funding time in nanoseconds
    const FUNDING_SNAPSHOT: (Decimal, u16, u64) = (dec!(-0.000212), 480, 1_673_280_000_000_000_000);
    const FUNDING_RATE_CHANGED: (Decimal, u16, u64) =
        (dec!(0.0001), 480, 1_673_280_000_000_000_000);
    const FUNDING_RATE_CHANGED_AGAIN: (Decimal, u16, u64) =
        (dec!(0.0002), 480, 1_673_280_000_000_000_000);
    const FUNDING_NEXT_TIME_CHANGED: (Decimal, u16, u64) =
        (dec!(-0.000212), 480, 1_673_308_800_000_000_000);
    const FUNDING_INTERVAL_CHANGED: (Decimal, u16, u64) =
        (dec!(-0.000212), 240, 1_673_280_000_000_000_000);

    // `restore_mark` is the write left by a frame that read the filter before the release
    #[rstest]
    #[case::unchanged(&["unchanged"], &[])]
    #[case::changed(&["changed", "unchanged"], &[FUNDING_RATE_CHANGED])]
    #[case::changed_twice(
        &["changed", "changed_again", "unchanged"],
        &[FUNDING_RATE_CHANGED, FUNDING_RATE_CHANGED_AGAIN]
    )]
    #[case::same_value(&["changed", "changed", "unchanged"], &[FUNDING_RATE_CHANGED])]
    #[case::renewed(&["release", "renew", "unchanged", "unchanged"], &[FUNDING_SNAPSHOT])]
    #[case::renewed_then_changed(
        &["release", "renew", "changed", "unchanged"],
        &[FUNDING_RATE_CHANGED]
    )]
    #[case::changed_while_released(
        &["release", "changed", "renew", "unchanged", "unchanged"],
        &[FUNDING_RATE_CHANGED]
    )]
    #[case::unchanged_while_released(
        &["release", "unchanged", "renew", "unchanged", "unchanged"],
        &[FUNDING_SNAPSHOT]
    )]
    #[case::changed_twice_while_released(
        &["release", "changed", "changed_again", "renew", "unchanged"],
        &[FUNDING_RATE_CHANGED_AGAIN]
    )]
    #[case::changed_on_both_sides_of_renewal(
        &["release", "changed", "renew", "changed_again", "unchanged"],
        &[FUNDING_RATE_CHANGED_AGAIN]
    )]
    #[case::mark_restored_before_renewal(
        &["release", "restore_mark", "renew", "unchanged", "unchanged"],
        &[FUNDING_SNAPSHOT]
    )]
    #[case::mark_restored_then_changed_during_renewal(
        &["release", "restore_mark", "changed", "publish_filter", "unchanged", "unchanged"],
        &[FUNDING_RATE_CHANGED]
    )]
    #[case::mark_restored_then_changed_after_renewal(
        &["release", "restore_mark", "publish_filter", "changed", "unchanged"],
        &[FUNDING_RATE_CHANGED]
    )]
    #[case::next_time_changed(
        &["next_time_changed", "next_time_changed", "unchanged"],
        &[FUNDING_NEXT_TIME_CHANGED]
    )]
    #[case::next_time_changed_while_released(
        &["release", "next_time_changed", "renew", "unchanged", "unchanged"],
        &[FUNDING_NEXT_TIME_CHANGED]
    )]
    #[case::next_time_changed_after_mark_restored(
        &["release", "restore_mark", "next_time_changed", "publish_filter", "unchanged"],
        &[FUNDING_NEXT_TIME_CHANGED]
    )]
    #[case::interval_changed(
        &["interval_changed", "interval_changed", "unchanged"],
        &[FUNDING_INTERVAL_CHANGED]
    )]
    #[case::interval_changed_while_released(
        &["release", "interval_changed", "renew", "unchanged", "unchanged"],
        &[FUNDING_INTERVAL_CHANGED]
    )]
    #[case::interval_changed_after_mark_restored(
        &["release", "restore_mark", "interval_changed", "publish_filter", "unchanged"],
        &[FUNDING_INTERVAL_CHANGED]
    )]
    #[tokio::test]
    async fn test_funding_delivery_orderings(
        #[values(BybitProductType::Linear, BybitProductType::Inverse)]
        product_type: BybitProductType,
        #[case] steps: &[&str],
        #[case] expected: &[(Decimal, u16, u64)],
    ) {
        let (mut client, instrument, mut events) = ticker_client(product_type);
        let ids = [instrument.id()];
        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let mut funding_cache = AHashMap::new();
        update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
        let snapshot = ticker_snapshot(&instrument);
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert_ticker_event(events.try_recv().unwrap(), "funding", ids[0]);

        for step in steps {
            let fields = match *step {
                "release" | "renew" => {
                    let subscribe = *step == "renew";
                    update_ticker_consumer(&mut client, "funding", &ids, subscribe).unwrap();
                    continue;
                }
                "restore_mark" => {
                    client.funding_delivered.insert(ids[0]);
                    continue;
                }
                "publish_filter" => {
                    let consumers = AHashSet::from_iter(["funding"]);
                    client.ticker_subs.insert(ids[0], consumers);
                    continue;
                }
                "unchanged" => json!({"lastPrice": "17216.50"}),
                "changed" => json!({"fundingRate": "0.0001"}),
                "changed_again" => json!({"fundingRate": "0.0002"}),
                "next_time_changed" => json!({"nextFundingTime": "1673308800000"}),
                "interval_changed" => json!({"fundingIntervalHour": "4"}),
                _ => panic!("Unexpected step {step}"),
            };

            let frame = ticker_frame(&instrument, "delta", &fields);
            handle_ticker(&client, &instrument, &frame, &mut funding_cache);
        }

        let mut updates = Vec::new();

        while let Ok(event) = events.try_recv() {
            let DataEvent::Data(Data::FundingRate(update)) = event else {
                panic!("Expected only funding rates, was {event:?}");
            };

            assert_eq!(update.instrument_id, ids[0]);
            updates.push((
                update.rate,
                update.interval.unwrap(),
                update.next_funding_ns.unwrap().as_u64(),
            ));
        }

        assert_eq!(updates, expected);
    }

    #[tokio::test]
    async fn test_funding_from_closed_connection_is_not_delivered() {
        let (mut client, instrument, mut events) = ticker_client(BybitProductType::Linear);
        let ids = [instrument.id()];
        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let mut funding_cache = AHashMap::new();
        let snapshot = ticker_snapshot(&instrument);
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();

        let reconnected = BybitWsMessage::Reconnected;
        handle_ticker(&client, &instrument, &reconnected, &mut funding_cache);
        let unrelated = ticker_frame(&instrument, "delta", &json!({"lastPrice": "17216.50"}));
        handle_ticker(&client, &instrument, &unrelated, &mut funding_cache);
        assert!(events.is_empty());

        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert_ticker_event(events.try_recv().unwrap(), "funding", ids[0]);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn test_funding_repeated_subscribe_keeps_deduplication() {
        let (mut client, instrument, mut events) = ticker_client(BybitProductType::Linear);
        let ids = [instrument.id()];
        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let mut funding_cache = AHashMap::new();
        update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
        let snapshot = ticker_snapshot(&instrument);
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert_ticker_event(events.try_recv().unwrap(), "funding", ids[0]);

        update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
        handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn test_funding_delivers_snapshot_after_renewed_demand() {
        let (mut client, instrument, mut events) = ticker_client(BybitProductType::Linear);
        let ids = [instrument.id()];
        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let mut funding_cache = AHashMap::new();

        update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
        let snapshot = ticker_snapshot(&instrument);
        for _ in 0..2 {
            handle_ticker(&client, &instrument, &snapshot, &mut funding_cache);
            assert_ticker_event(events.try_recv().unwrap(), "funding", ids[0]);
            assert!(events.is_empty());
            update_ticker_consumer(&mut client, "funding", &ids, false).unwrap();
            update_ticker_consumer(&mut client, "funding", &ids, true).unwrap();
        }

        let renewed = ticker_frame(&instrument, "snapshot", &json!({"fundingRate": "0.0001"}));
        handle_ticker(&client, &instrument, &renewed, &mut funding_cache);

        let DataEvent::Data(Data::FundingRate(update)) = events.try_recv().unwrap() else {
            panic!("Expected a funding rate after renewed demand");
        };

        assert_eq!(update.rate, dec!(0.0001));
        assert_eq!(update.interval, None);
        assert_eq!(update.next_funding_ns, None);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn test_ticker_command_accepts_only_members_with_an_open_sender() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = BybitDataClientConfig {
            product_types: vec![BybitProductType::Linear, BybitProductType::Inverse],
            ..Default::default()
        };

        let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
        let (mut commands, _, _) = book_command_channel(&client.ws_clients[0]).await;

        let ids = [
            InstrumentId::from("ETHUSDT-LINEAR.BYBIT"),
            InstrumentId::from("BTCUSD-INVERSE.BYBIT"),
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
        ];

        let accepted = [ids[0], ids[2]];
        let topics = ["tickers.ETHUSDT", "tickers.BTCUSDT"];

        for consumer in ["mark_prices", "index_prices", "funding"] {
            let error = update_ticker_consumer(&mut client, consumer, &ids, true).unwrap_err();
            let partial = error.downcast_ref::<SubscriptionError>().unwrap();
            assert_eq!(partial.instrument_ids_accepted, accepted);
            assert_eq!(client.ticker_subs.len(), 2);
            assert!(!client.ticker_subs.contains_key(&ids[1]));

            update_ticker_consumer(&mut client, consumer, &ids, false).unwrap();
            assert!(client.ticker_subs.is_empty());
            assert_subscription_commands(&mut commands, "subscribe", topics);
            assert_subscription_commands(&mut commands, "unsubscribe", topics);
            assert!(commands.is_empty());
        }

        assert!(client.command_tasks.is_empty());
    }

    #[rstest]
    fn test_handle_orderbook_message_no_sub_no_event() {
        let instrument = linear_instrument();
        let instruments = build_instruments(&[instrument]);
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_orderbook_snapshot.json");
        let msg: BybitWsOrderbookDepthMsg = serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::Orderbook(msg);

        handle_ws_message(
            &ws_msg,
            &tx.into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        rx.try_recv().unwrap_err();
    }

    #[rstest]
    fn test_handle_ticker_linear_does_not_emit_quote() {
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let instruments = build_instruments(&[instrument]);
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut subs = AHashSet::new();
        subs.insert("quotes");
        ticker_subs.insert(instrument_id, subs);

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_ticker_linear.json");
        let msg: BybitWsTickerLinearMsg = serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::TickerLinear(msg);

        handle_ws_message(
            &ws_msg,
            &tx.into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        rx.try_recv().unwrap_err();
    }

    #[rstest]
    #[case::crypto_perpetual(linear_instrument())]
    #[case::perpetual_contract(tradfi_linear_instrument())]
    fn test_handle_ticker_linear_funding_dedup(#[case] instrument: InstrumentAny) {
        let instrument_id = instrument.id();
        let instruments = build_instruments(&[instrument]);
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut subs = AHashSet::new();
        subs.insert("funding");
        ticker_subs.insert(instrument_id, subs);

        let funding_delivered = AtomicSet::new();
        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_ticker_linear.json");
        let msg: BybitWsTickerLinearMsg = serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::TickerLinear(msg.clone());

        handle_ws_message(
            &ws_msg,
            &tx.clone().into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &funding_delivered,
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        let event = rx.try_recv().unwrap();
        assert!(matches!(event, DataEvent::Data(Data::FundingRate(_))));

        // Send same message again, funding unchanged so should be deduped
        let ws_msg2 = BybitWsMessage::TickerLinear(msg);
        handle_ws_message(
            &ws_msg2,
            &tx.into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &funding_delivered,
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        rx.try_recv().unwrap_err();
    }

    #[rstest]
    #[case::crypto_perpetual(linear_instrument())]
    #[case::perpetual_contract(tradfi_linear_instrument())]
    #[tokio::test]
    async fn test_subscribe_funding_rates_accepts_perpetuals(#[case] instrument: InstrumentAny) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client = BybitDataClient::new(
            *BYBIT_CLIENT_ID,
            BybitDataClientConfig {
                product_types: vec![BybitProductType::Linear],
                ..Default::default()
            },
        )
        .unwrap();

        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;
        let instrument_id = instrument.id();
        client.instruments.insert(instrument_id, instrument);

        let command = SubscribeFundingRates::new(
            instrument_id,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );
        client.subscribe_funding_rates(command).unwrap();

        let subs = client.ticker_subs.get_cloned(&instrument_id).unwrap();
        assert!(subs.contains("funding"));
    }

    #[rstest]
    #[case::price(
        "BTCUSDT-LINEAR.BYBIT-1-MINUTE-INDEX-EXTERNAL",
        "Invalid bar type: Bybit bars only support LAST price type, received INDEX"
    )]
    #[case::interval(
        "BTCUSDT-LINEAR.BYBIT-2-MINUTE-LAST-EXTERNAL",
        "Bybit only supports minute intervals 1, 3, 5, 15, 30 (use HOUR for >= 60)"
    )]
    #[case::source(
        "BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-INTERNAL",
        "Invalid bar type: Bybit bars only support EXTERNAL aggregation source, received INTERNAL"
    )]
    #[case::option(
        "BTC-27MAR26-70000-P-OPTION.BYBIT-1-MINUTE-LAST-EXTERNAL",
        "Bybit does not support kline/bar data for options"
    )]
    #[case::unconfigured(
        "BTCUSD-INVERSE.BYBIT-1-MINUTE-LAST-EXTERNAL",
        "No Bybit WebSocket client configured for Inverse"
    )]
    #[tokio::test]
    async fn test_live_bar_subscription_rejects_before_dispatch(
        #[case] bar_type: &str,
        #[case] reason: &str,
    ) {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(sender);
        let mut client =
            BybitDataClient::new(*BYBIT_CLIENT_ID, BybitDataClientConfig::default()).unwrap();
        let bar_type = BarType::from(bar_type);

        let subscribe = SubscribeBars::new(
            bar_type,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let unsubscribe = UnsubscribeBars::new(
            bar_type,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let subscribe_result = client.subscribe_bars(subscribe);
        let unsubscribe_result = client.unsubscribe_bars(&unsubscribe);
        for result in [subscribe_result, unsubscribe_result] {
            let error = result.unwrap_err().downcast::<SubscriptionError>().unwrap();
            assert_eq!(error.source.to_string(), reason);
            assert_eq!(error.bar_types_accepted, []);
            assert_eq!(error.instrument_ids_accepted, []);
        }

        assert!(client.command_tasks.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_subscribe_funding_rates_rejects_unconfigured_product_without_recording_intent() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let mut client = BybitDataClient::new(
            *BYBIT_CLIENT_ID,
            BybitDataClientConfig {
                product_types: vec![BybitProductType::Linear],
                ..Default::default()
            },
        )
        .unwrap();

        let instrument_id = InstrumentId::from("BTCUSD-INVERSE.BYBIT");

        let command = SubscribeFundingRates::new(
            instrument_id,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let error = client.subscribe_funding_rates(command).unwrap_err();

        assert_eq!(
            error.root_cause().to_string(),
            "No Bybit WebSocket client configured for Inverse",
        );
        assert!(!client.ticker_subs.contains_key(&instrument_id));
    }

    #[tokio::test]
    async fn test_funding_rate_list_continues_after_invalid_instrument() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let mut client = BybitDataClient::new(
            *BYBIT_CLIENT_ID,
            BybitDataClientConfig {
                product_types: vec![BybitProductType::Linear, BybitProductType::Option],
                ..Default::default()
            },
        )
        .unwrap();

        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;

        let invalid = option_instrument();
        let first = linear_instruments().pop().unwrap();
        let last = tradfi_linear_instrument();
        let ids = [invalid.id(), first.id(), last.id()];
        for instrument in [invalid, first, last] {
            client.instruments.insert(instrument.id(), instrument);
        }

        let command = SubscribeFundingRates::new(
            ids,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::from(17),
            Some(UUID4::new()),
            None,
        );
        let error = client.subscribe_funding_rates(command).unwrap_err();
        let partial = error.downcast_ref::<SubscriptionError>().unwrap();
        assert_eq!(partial.instrument_ids_accepted, vec![ids[1], ids[2]]);
        assert_eq!(partial.bar_types_accepted, Vec::<BarType>::new());
        assert!(!client.ticker_subs.contains_key(&ids[0]));

        for id in &ids[1..] {
            assert_eq!(
                client.ticker_subs.get_cloned(id).unwrap(),
                AHashSet::from_iter(["funding"])
            );
        }

        client
            .unsubscribe_funding_rates(&UnsubscribeFundingRates::new(
                [ids[1], ids[2]],
                Some(*BYBIT_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(23),
                None,
                None,
            ))
            .unwrap();
        assert!(client.ticker_subs.is_empty());
        client.disconnect().await.unwrap();
    }

    #[rstest]
    fn test_handle_ticker_linear_mark_and_index_prices() {
        let instrument = linear_instrument();
        let instrument_id = instrument.id();
        let instruments = build_instruments(&[instrument]);
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut subs = AHashSet::new();
        subs.insert("mark_prices");
        subs.insert("index_prices");
        ticker_subs.insert(instrument_id, subs);

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_ticker_linear.json");
        let msg: BybitWsTickerLinearMsg = serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::TickerLinear(msg);

        handle_ws_message(
            &ws_msg,
            &tx.into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        let event1 = rx.try_recv().unwrap();
        assert!(matches!(event1, DataEvent::Data(Data::MarkPrice(_))));

        let event2 = rx.try_recv().unwrap();
        assert!(matches!(event2, DataEvent::Data(Data::IndexPrice(_))));
    }

    #[rstest]
    #[case::option(BybitProductType::Option, true)]
    #[case::linear(BybitProductType::Linear, false)]
    fn test_handle_reconnected_clears_caches(
        #[case] product_type: BybitProductType,
        #[case] clear_option_quotes: bool,
    ) {
        let instruments = AHashMap::new();
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();

        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");

        let option_quote = QuoteTick::new(
            instrument_id,
            Price::from("100.00"),
            Price::from("101.00"),
            Quantity::from("1.0"),
            Quantity::from("1.0"),
            UnixNanos::default(),
            UnixNanos::default(),
        );
        funding_cache.insert(
            Ustr::from("BTCUSDT"),
            (
                Some("-0.001".to_string()),
                Some("1000".to_string()),
                Some("8".to_string()),
            ),
        );

        let last_quotes = DashMap::new();
        last_quotes.insert(instrument_id, option_quote);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        handle_ws_message(
            &BybitWsMessage::Reconnected,
            &tx.into(),
            &instruments,
            Some(product_type),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &last_quotes,
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        assert!(funding_cache.is_empty());
        assert_eq!(
            last_quotes.get(&instrument_id).map(|quote| *quote),
            if clear_option_quotes {
                None
            } else {
                Some(option_quote)
            },
        );
    }

    #[rstest]
    fn test_handle_ticker_option_greeks() {
        // Use the option instrument but key it by the ticker fixture symbol
        // (fixture instrument is ETH-26JUN26-16000-P, ticker fixture is BTC-6JAN23-17500-C)
        let instrument = option_instrument();
        let instrument_id = instrument.id();

        // Key the instrument by the fixture ticker symbol with OPTION suffix
        let ticker_key = InstrumentId::from("BTC-6JAN23-17500-C-OPTION.BYBIT");
        let mut instruments = AHashMap::new();
        instruments.insert(ticker_key, instrument);

        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();

        let (book_sync, ws_client, tasks) = book_context();
        greeks_subs.insert(instrument_id);

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_ticker_option.json");
        let msg: BybitWsTickerOptionMsg = serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::TickerOption(msg);

        handle_ws_message(
            &ws_msg,
            &tx.into(),
            &instruments,
            Some(BybitProductType::Option),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        let event = rx.try_recv().unwrap();
        assert!(matches!(event, DataEvent::Data(Data::OptionGreeks(_))));
    }

    #[rstest]
    #[case::bid_price("9.5", "10", "2", "5")]
    #[case::ask_price("9", "11", "2", "5")]
    #[case::bid_size("9", "10", "3", "5")]
    #[case::ask_size("9", "10", "2", "6")]
    fn test_handle_ticker_option_quote_dedup(
        #[case] bid_price: &str,
        #[case] ask_price: &str,
        #[case] bid_size: &str,
        #[case] ask_size: &str,
    ) {
        // Key the option instrument by the fixture ticker symbol with OPTION suffix
        let instrument = option_instrument();
        let instrument_id = instrument.id();
        let mut instruments = AHashMap::new();
        instruments.insert(
            InstrumentId::from("BTC-6JAN23-17500-C-OPTION.BYBIT"),
            instrument.clone(),
        );

        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut subs = AHashSet::new();
        subs.insert("quotes");
        subs.insert("mark_prices");
        ticker_subs.insert(instrument_id, subs);

        let last_quotes = DashMap::new();
        let mut funding_cache = AHashMap::new();
        let ts1 = UnixNanos::new(1_672_917_511_100_000_000);
        let ts2 = UnixNanos::new(1_672_917_511_200_000_000);
        let ts3 = UnixNanos::new(1_672_917_511_300_000_000);
        let ts4 = UnixNanos::new(1_672_917_511_400_000_000);
        let clock = AtomicTime::new(false, ts1);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_ticker_option.json");
        let mut msg: BybitWsTickerOptionMsg = serde_json::from_str(&json).unwrap();

        msg.data.bid_price = "9".to_string();
        msg.data.bid_size = "2".to_string();
        msg.data.ask_size = "5".to_string();
        msg.data.mark_price = "7.8".to_string();

        // The second ticker repeats the top of book; the third changes one field
        let mut unchanged = msg.clone();
        unchanged.ts += 100;
        let mut changed = msg.clone();
        changed.ts += 200;
        changed.data.bid_price = bid_price.to_string();
        changed.data.ask_price = ask_price.to_string();
        changed.data.bid_size = bid_size.to_string();
        changed.data.ask_size = ask_size.to_string();
        changed.data.mark_price = "8.2".to_string();
        let mut repeated = changed.clone();
        repeated.ts += 100;

        for (ts_init, msg) in [
            (ts1, msg),
            (ts2, unchanged),
            (ts3, changed),
            (ts4, repeated),
        ] {
            clock.set_time(ts_init);
            handle_ws_message(
                &BybitWsMessage::TickerOption(msg),
                &tx.clone().into(),
                &instruments,
                Some(BybitProductType::Option),
                &trade_subs,
                &ticker_subs,
                &quote_subs,
                &book_subscriptions,
                &book_sync,
                &ws_client,
                &greeks_subs,
                &Arc::new(AtomicMap::new()),
                &bar_types,
                true,
                &last_quotes,
                &AtomicSet::new(),
                &mut funding_cache,
                Duration::ZERO,
                &tasks,
                &clock,
            );
        }

        let mut quotes = Vec::new();
        let mut mark_prices = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                DataEvent::Data(Data::Quote(quote)) => quotes.push(quote),
                DataEvent::Data(Data::MarkPrice(mark)) => mark_prices.push(mark),
                other => panic!("Unexpected event: {other:?}"),
            }
        }

        let price = |value: &str| {
            Price::from_decimal_dp(value.parse().unwrap(), instrument.price_precision()).unwrap()
        };

        let size = |value: &str| {
            Quantity::from_decimal_dp(value.parse().unwrap(), instrument.size_precision()).unwrap()
        };

        let initial = QuoteTick::new(
            instrument_id,
            price("9"),
            price("10"),
            size("2"),
            size("5"),
            UnixNanos::new(1_672_917_511_074_000_000),
            ts1,
        );

        let changed = QuoteTick::new(
            instrument_id,
            price(bid_price),
            price(ask_price),
            size(bid_size),
            size(ask_size),
            UnixNanos::new(1_672_917_511_274_000_000),
            ts3,
        );

        let expected_marks = [
            ("7.8", 1_672_917_511_074_000_000, ts1),
            ("7.8", 1_672_917_511_174_000_000, ts2),
            ("8.2", 1_672_917_511_274_000_000, ts3),
            ("8.2", 1_672_917_511_374_000_000, ts4),
        ]
        .map(|(value, ts_event, ts_init)| {
            MarkPriceUpdate::new(
                instrument_id,
                price(value),
                UnixNanos::new(ts_event),
                ts_init,
            )
        });

        assert_eq!(quotes, vec![initial, changed]);
        assert_eq!(mark_prices, expected_marks);
    }

    #[rstest]
    #[case::resubscribe(false, false)]
    #[case::resubscribe_after_late_quote(false, true)]
    #[case::reconnect(true, false)]
    #[tokio::test]
    async fn test_option_quote_subscription_emits_unchanged_initial_quote(
        #[case] reconnect: bool,
        #[case] late_quote: bool,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let mut client = BybitDataClient::new(
            *BYBIT_CLIENT_ID,
            BybitDataClientConfig {
                product_types: vec![BybitProductType::Option],
                ..Default::default()
            },
        )
        .unwrap();

        let (_commands, _, _) = book_command_channel(&client.ws_clients[0]).await;

        let instrument = option_instrument();
        let instrument_id = instrument.id();
        client.instruments.insert(instrument_id, instrument.clone());
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let ts1 = UnixNanos::new(1_700_000_000_000_000_000);
        let ts2 = UnixNanos::new(1_700_000_000_100_000_000);
        let ts3 = UnixNanos::new(1_700_000_000_200_000_000);
        let clock = AtomicTime::new(false, ts1);
        let mut msg: BybitWsTickerOptionMsg =
            serde_json::from_str(&load_test_json("ws_ticker_option.json")).unwrap();
        msg.data.symbol = instrument.raw_symbol().inner();
        msg.data.bid_price = "9".to_string();
        msg.data.ask_price = "10".to_string();
        msg.data.bid_size = "2".to_string();
        msg.data.ask_size = "5".to_string();

        let initial = QuoteTick::new(
            instrument_id,
            Price::from("9.0"),
            Price::from("10.0"),
            Quantity::from("2"),
            Quantity::from("5"),
            UnixNanos::new(1_672_917_511_074_000_000),
            ts1,
        );

        let subscribe = || {
            SubscribeQuotes::new(
                instrument_id,
                Some(*BYBIT_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            )
        };

        let handle = |client: &BybitDataClient, message: &BybitWsMessage| {
            let ws = client
                .get_ws_client_for_product(BybitProductType::Option)
                .unwrap();
            handle_ws_message(
                message,
                &client.data_sender,
                &instruments,
                Some(BybitProductType::Option),
                &client.trade_subs,
                &client.ticker_subs,
                &client.quote_subs,
                &client.book_subscriptions,
                &client.book_sync,
                ws,
                &client.option_greeks_subs,
                &client.liquidation_subs,
                ws.bar_types_cache(),
                true,
                &client.last_quotes,
                &client.funding_delivered,
                &mut AHashMap::new(),
                Duration::ZERO,
                &client.command_tasks.spawner().unwrap(),
                &clock,
            );
        };

        client.subscribe_quotes(subscribe()).unwrap();
        handle(&client, &BybitWsMessage::TickerOption(msg.clone()));
        if reconnect {
            handle(&client, &BybitWsMessage::Reconnected);
        } else {
            client
                .unsubscribe_quotes(&UnsubscribeQuotes::new(
                    instrument_id,
                    Some(*BYBIT_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap();
            clock.set_time(ts2);
            msg.ts += 100;
            handle(&client, &BybitWsMessage::TickerOption(msg.clone()));
            if late_quote {
                client.last_quotes.insert(instrument_id, initial);
            }

            client.subscribe_quotes(subscribe()).unwrap();
        }

        clock.set_time(ts3);
        msg.ts = 1_672_917_511_274;
        handle(&client, &BybitWsMessage::TickerOption(msg));
        let mut quotes = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                DataEvent::Data(Data::Quote(quote)) => quotes.push(quote),
                other => panic!("Unexpected event: {other:?}"),
            }
        }

        assert_eq!(
            quotes,
            vec![
                initial,
                QuoteTick {
                    ts_event: UnixNanos::new(1_672_917_511_274_000_000),
                    ts_init: ts3,
                    ..initial
                }
            ]
        );
    }

    #[rstest]
    fn test_handle_execution_message_ignored_by_data() {
        let instruments = AHashMap::new();
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_account_order.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let ws_msg = BybitWsMessage::AccountOrder(msg);

        handle_ws_message(
            &ws_msg,
            &tx.into(),
            &instruments,
            None,
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        rx.try_recv().unwrap_err();
    }

    #[rstest]
    fn test_instrument_resolution_with_product_type() {
        let instrument = linear_instrument();

        let mut map = AHashMap::new();
        map.insert(instrument.id(), instrument.clone());

        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();

        let (book_sync, ws_client, tasks) = book_context();
        trade_subs.insert(instrument.id());

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_public_trade.json");
        let msg: BybitWsTradeMsg = serde_json::from_str(&json).unwrap();

        // With None product_type, raw symbol "BTCUSDT" does not match "BTCUSDT-LINEAR"
        handle_ws_message(
            &BybitWsMessage::Trade(msg.clone()),
            &tx.clone().into(),
            &map,
            None,
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );
        rx.try_recv().unwrap_err();

        // With product_type=Linear, "BTCUSDT" -> "BTCUSDT-LINEAR" matches
        handle_ws_message(
            &BybitWsMessage::Trade(msg),
            &tx.into(),
            &map,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );

        let event = rx.try_recv().unwrap();
        assert!(matches!(event, DataEvent::Data(Data::Trade(_))));
    }

    #[rstest]
    fn test_handle_trade_filters_by_subscription() {
        let instrument = linear_instrument();
        let instruments = build_instruments(std::slice::from_ref(&instrument));
        let (trade_subs, ticker_subs, quote_subs, book_subscriptions, greeks_subs, bar_types) =
            empty_subs();
        let (book_sync, ws_client, tasks) = book_context();

        let mut funding_cache = AHashMap::new();
        let clock = get_atomic_clock_realtime();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let json = load_test_json("ws_public_trade.json");
        let msg: BybitWsTradeMsg = serde_json::from_str(&json).unwrap();

        // Without subscription, trade should be filtered out
        handle_ws_message(
            &BybitWsMessage::Trade(msg.clone()),
            &tx.clone().into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );
        rx.try_recv().unwrap_err();

        // With subscription, trade should be emitted
        trade_subs.insert(instrument.id());
        handle_ws_message(
            &BybitWsMessage::Trade(msg),
            &tx.into(),
            &instruments,
            Some(BybitProductType::Linear),
            &trade_subs,
            &ticker_subs,
            &quote_subs,
            &book_subscriptions,
            &book_sync,
            &ws_client,
            &greeks_subs,
            &Arc::new(AtomicMap::new()),
            &bar_types,
            true,
            &DashMap::new(),
            &AtomicSet::new(),
            &mut funding_cache,
            Duration::ZERO,
            &tasks,
            clock,
        );
        let event = rx.try_recv().unwrap();
        assert!(matches!(event, DataEvent::Data(Data::Trade(_))));
    }

    const CREDENTIAL_CASE_VAR: &str = "BYBIT_DATA_CREDENTIAL_CASE";
    const CREDENTIAL_CHILD: &str = "data::tests::test_data_client_credentials_child";
    const CREDENTIAL_ENV_VARS: [&str; 6] = [
        "BYBIT_API_KEY",
        "BYBIT_API_SECRET",
        "BYBIT_DEMO_API_KEY",
        "BYBIT_DEMO_API_SECRET",
        "BYBIT_TESTNET_API_KEY",
        "BYBIT_TESTNET_API_SECRET",
    ];
    const MAINNET_KEY: &str = "mainnet-data-key";
    const MAINNET_SECRET: &str = "mainnet-data-secret";
    const DEMO_KEY: &str = "demo-data-key";
    const DEMO_SECRET: &str = "demo-data-secret";
    const TESTNET_KEY: &str = "testnet-data-key";
    const TESTNET_SECRET: &str = "testnet-data-secret";
    const CONFIG_KEY: &str = "config-data-key";
    const CONFIG_SECRET: &str = "config-data-secret";

    #[rstest]
    fn test_data_client_resolves_credentials_from_selected_environment() {
        // Credential variables are process-global, so each case runs alone
        let all_env = [
            ("BYBIT_API_KEY", MAINNET_KEY),
            ("BYBIT_API_SECRET", MAINNET_SECRET),
            ("BYBIT_DEMO_API_KEY", DEMO_KEY),
            ("BYBIT_DEMO_API_SECRET", DEMO_SECRET),
            ("BYBIT_TESTNET_API_KEY", TESTNET_KEY),
            ("BYBIT_TESTNET_API_SECRET", TESTNET_SECRET),
        ];
        let cases: &[(&str, &[(&str, &str)])] = &[
            ("explicit_without_env", &[]),
            ("explicit_precedes_env", &all_env),
            ("mainnet_env", &all_env),
            ("demo_env", &all_env),
            ("testnet_env", &all_env),
            ("absent", &[]),
            ("partial_key_only", &[("BYBIT_API_KEY", MAINNET_KEY)]),
            (
                "partial_secret_only",
                &[("BYBIT_API_SECRET", MAINNET_SECRET)],
            ),
            (
                "demo_ignores_mainnet",
                &[
                    ("BYBIT_API_KEY", MAINNET_KEY),
                    ("BYBIT_API_SECRET", MAINNET_SECRET),
                ],
            ),
            (
                "explicit_key_with_env_secret",
                &[("BYBIT_API_SECRET", MAINNET_SECRET)],
            ),
            (
                "debug_redacts_env_host",
                &[("BYBIT_DEMO_API_KEY", DEMO_KEY)],
            ),
        ];

        for (case, env) in cases {
            assert_credential_case(case, env);
        }
    }

    #[rstest]
    #[ignore = "runs only in an isolated child process"]
    fn test_data_client_credentials_child() {
        let Ok(case) = std::env::var(CREDENTIAL_CASE_VAR) else {
            return;
        };

        match case.as_str() {
            "explicit_without_env" => assert_credential(
                &client(
                    BybitEnvironment::Mainnet,
                    Some(CONFIG_KEY),
                    Some(CONFIG_SECRET),
                ),
                CONFIG_KEY,
                CONFIG_SECRET,
            ),
            "explicit_precedes_env" => assert_credential(
                &client(
                    BybitEnvironment::Mainnet,
                    Some(CONFIG_KEY),
                    Some(CONFIG_SECRET),
                ),
                CONFIG_KEY,
                CONFIG_SECRET,
            ),
            "mainnet_env" => assert_credential(
                &client(BybitEnvironment::Mainnet, None, None),
                MAINNET_KEY,
                MAINNET_SECRET,
            ),
            "demo_env" => assert_credential(
                &client(BybitEnvironment::Demo, None, None),
                DEMO_KEY,
                DEMO_SECRET,
            ),
            "testnet_env" => assert_credential(
                &client(BybitEnvironment::Testnet, None, None),
                TESTNET_KEY,
                TESTNET_SECRET,
            ),
            "absent" => assert_public(&client(BybitEnvironment::Mainnet, None, None)),
            "partial_key_only" | "partial_secret_only" => {
                assert_public(&client(BybitEnvironment::Mainnet, None, None));
            }
            "demo_ignores_mainnet" => assert_public(&client(BybitEnvironment::Demo, None, None)),
            "explicit_key_with_env_secret" => assert_credential(
                &client(BybitEnvironment::Mainnet, Some(CONFIG_KEY), None),
                CONFIG_KEY,
                MAINNET_SECRET,
            ),
            "debug_redacts_env_host" => {
                let config = BybitDataClientConfig {
                    environment: BybitEnvironment::Demo,
                    base_url_ws_public: Some(format!("wss://{DEMO_KEY}.example.com/public")),
                    ..Default::default()
                };

                let debug = format!("{config:?}");

                assert!(
                    debug.contains("base_url_ws_public: Some(\"<redacted>\")"),
                    "{debug}"
                );
                assert!(!debug.contains(DEMO_KEY), "{debug}");
            }
            #[cfg(feature = "python")]
            "python_explicit" => assert_credential(
                &python_client(
                    BybitEnvironment::Mainnet,
                    Some(CONFIG_KEY),
                    Some(CONFIG_SECRET),
                ),
                CONFIG_KEY,
                CONFIG_SECRET,
            ),
            #[cfg(feature = "python")]
            "python_testnet_env" => assert_credential(
                &python_client(BybitEnvironment::Testnet, None, None),
                TESTNET_KEY,
                TESTNET_SECRET,
            ),
            #[cfg(feature = "python")]
            "python_absent" => assert_public(&python_client(BybitEnvironment::Demo, None, None)),
            #[cfg(feature = "python")]
            "python_demo_ignores_mainnet" => {
                assert_public(&python_client(BybitEnvironment::Demo, None, None));
            }
            other => panic!("unknown credential case {other}"),
        }
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_python_data_config_resolves_credentials_from_selected_environment() {
        let mainnet_env = [
            ("BYBIT_API_KEY", MAINNET_KEY),
            ("BYBIT_API_SECRET", MAINNET_SECRET),
        ];
        let testnet_env = [
            ("BYBIT_TESTNET_API_KEY", TESTNET_KEY),
            ("BYBIT_TESTNET_API_SECRET", TESTNET_SECRET),
        ];
        let cases: &[(&str, &[(&str, &str)])] = &[
            ("python_explicit", &mainnet_env),
            ("python_testnet_env", &testnet_env),
            ("python_absent", &[]),
            ("python_demo_ignores_mainnet", &mainnet_env),
        ];

        for (case, env) in cases {
            assert_credential_case(case, env);
        }
    }

    fn assert_credential_case(case: &str, env: &[(&str, &str)]) {
        let mut command =
            Command::new(std::env::current_exe().expect("test executable must exist"));
        command
            .arg(CREDENTIAL_CHILD)
            .arg("--exact")
            .arg("--ignored")
            .arg("--test-threads=1")
            .env(CREDENTIAL_CASE_VAR, case);

        for name in CREDENTIAL_ENV_VARS {
            command.env_remove(name);
        }

        for (name, value) in env {
            command.env(name, value);
        }

        let output = command.output().expect("isolated credential test must run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "credential case {case} failed\nstdout:\n{stdout}\nstderr:\n{stderr}",
        );
        assert!(
            stdout.contains("1 passed"),
            "credential case {case} did not run the child test\nstdout:\n{stdout}\nstderr:\n{stderr}",
        );
    }

    #[cfg(feature = "python")]
    fn python_client(
        environment: BybitEnvironment,
        api_key: Option<&str>,
        api_secret: Option<&str>,
    ) -> BybitDataClient {
        pyo3::Python::initialize();

        let config = pyo3::Python::attach(|py| {
            let module = pyo3::types::PyModule::new(py, "bybit").expect("Bybit module");
            crate::python::bybit(py, &module).expect("Bybit Python module should register");
            let cls = module
                .getattr("BybitDataClientConfig")
                .expect("BybitDataClientConfig");
            let kwargs = pyo3::types::PyDict::new(py);
            kwargs
                .set_item("environment", environment)
                .expect("environment");
            kwargs
                .set_item("product_types", vec![BybitProductType::Linear])
                .expect("product types");

            if let Some(key) = api_key {
                kwargs.set_item("api_key", key).expect("api key");
            }

            if let Some(secret) = api_secret {
                kwargs.set_item("api_secret", secret).expect("api secret");
            }

            let obj = cls
                .call((), Some(&kwargs))
                .expect("Python data config should build");
            obj.extract().expect("Python data config should extract")
        });

        build_client(config)
    }

    fn client(
        environment: BybitEnvironment,
        api_key: Option<&str>,
        api_secret: Option<&str>,
    ) -> BybitDataClient {
        build_client(BybitDataClientConfig {
            environment,
            api_key: api_key.map(Into::into),
            api_secret: api_secret.map(Into::into),
            product_types: vec![BybitProductType::Linear],
            ..Default::default()
        })
    }

    fn build_client(config: BybitDataClientConfig) -> BybitDataClient {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(sender);
        BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap()
    }

    fn assert_credential(client: &BybitDataClient, key: &str, secret: &str) {
        let credential = client
            .http_client
            .credential()
            .expect("data client should store a complete credential pair");
        let expected = Credential::new(key, secret);

        assert_eq!(credential.api_key(), key);
        assert_eq!(
            credential.sign_with_payload("1700000000000", 5_000, Some("category=linear")),
            expected.sign_with_payload("1700000000000", 5_000, Some("category=linear")),
        );
        assert!(client.ws_clients.iter().all(|ws| ws.credential().is_none()));
    }

    fn assert_public(client: &BybitDataClient) {
        assert!(client.http_client.credential().is_none());
        assert!(client.ws_clients.iter().all(|ws| ws.credential().is_none()));
    }
}
