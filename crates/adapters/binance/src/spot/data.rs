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

//! Live market data client implementation for the Binance Spot adapter.

use std::{
    num::NonZeroUsize,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use futures_util::{StreamExt, pin_mut};
use nautilus_common::{
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    live::{runner::get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent,
        data::{
            BarsResponse, BookResponse, CustomDataResponse, DataResponse, InstrumentResponse,
            InstrumentsResponse, RequestBars, RequestBookSnapshot, RequestCustomData,
            RequestInstrument, RequestInstruments, RequestTrades, SubscribeBars,
            SubscribeBookDeltas, SubscribeBookDepth, SubscribeCustomData, SubscribeInstrument,
            SubscribeInstruments, SubscribeQuotes, SubscribeTrades, TradesResponse,
            UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeCustomData,
            UnsubscribeInstrument, UnsubscribeInstruments, UnsubscribeQuotes, UnsubscribeTrades,
            subscribe::SubscribeInstrumentStatus, unsubscribe::UnsubscribeInstrumentStatus,
        },
    },
};
use nautilus_core::{
    AtomicMap, Params,
    datetime::datetime_to_unix_nanos,
    nanos::UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControlFactory,
    task::{TaskGroup, TaskGroupGuard, TaskSpawner},
};
use nautilus_model::{
    data::{
        BookOrder, CustomData, Data, DataType, OrderBookDelta, OrderBookDeltas, QuoteTick,
        depth::DEPTH10_LEN,
    },
    enums::{
        AggregationSource, BookAction, BookType, MarketStatusAction, OrderSide, PriceType,
        RecordFlag,
    },
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
    types::{Price, Quantity},
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::{
    book::{
        BinanceBookError,
        pacing::{SnapshotPacer, SnapshotPermit},
        recovery::spawn_recovery,
        sync::{BookSyncTracker, DepthSequencing, DepthSnapshot, DepthUpdate},
    },
    common::{
        bar::{binance_bar_data_type, binance_bars_to_custom_data, parse_binance_bar_type},
        consts::{
            BINANCE_PARTIAL_BOOK_DEPTH,
            BINANCE_SPOT_REQUEST_WEIGHT_PER_MINUTE as SNAPSHOT_WEIGHT_PER_MINUTE,
            BINANCE_SPOT_SBE_WS_DEMO_URL, BINANCE_SPOT_SBE_WS_TESTNET_URL, BINANCE_SPOT_SBE_WS_URL,
            BINANCE_VENUE, BINANCE_WS_HEARTBEAT_SECS,
        },
        credential::resolve_credentials,
        enums::{BinanceEnvironment, BinanceProductType},
        http_weights::depth_weight_spot as depth_request_weight,
        parse::{
            bar_spec_to_binance_interval, parse_micros_or_init, parse_millis_or_init,
            quote_to_l1_deltas,
        },
        status::{InstrumentStatusCache, publish_refreshed_instruments},
        urls::{get_http_base_url_with_us, get_ws_base_url_with_us},
        websocket::{chain_command, send_book_snapshot},
    },
    config::{BinanceDataClientConfig, BinanceSpotMarketDataMode},
    data_types::register_binance_custom_data,
    spot::{
        http::{BinanceDepth, BinanceSpotHttpError, DepthParams, client::BinanceSpotHttpClient},
        websocket::{
            public_json::{
                BinanceSpotPublicJsonWebSocketClient,
                messages::BinanceSpotPublicWsMessage,
                parse::{
                    parse_book_ticker as parse_json_book_ticker,
                    parse_depth_diff as parse_json_depth_diff,
                    parse_depth_snapshot as parse_json_depth_snapshot,
                    parse_kline as parse_json_kline, parse_ticker as parse_json_ticker,
                    parse_trade as parse_json_trade,
                },
            },
            streams::{
                client::BinanceSpotWebSocketClient,
                messages::BinanceSpotWsMessage,
                parse::{
                    parse_bbo_event, parse_depth_diff, parse_depth_snapshot, parse_trades_event,
                },
            },
        },
    },
};

const BOOK_DEPTHS_JSON: [usize; 3] = [5, 10, 20];

// Venue maximum, so seeded books are as deep as REST allows, at the top request weight of 250
const SNAPSHOT_DEPTH: u32 = 5000;

/// Binance Spot data client for SBE market data.
#[derive(Debug)]
pub struct BinanceSpotDataClient {
    clock: &'static AtomicTime,
    client_id: ClientId,
    config: BinanceDataClientConfig,
    http_client: BinanceSpotHttpClient,
    ws_client: SpotWsClient,
    spot_market_data_mode: BinanceSpotMarketDataMode,
    session_established: AtomicBool,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    data_sender: EventSender<DataEvent>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    status_cache: Arc<InstrumentStatusCache<MarketStatusAction>>,
    instrument_update_lock: Arc<tokio::sync::Mutex<()>>,
    instrument_publish_lock: Arc<parking_lot::Mutex<()>>,
    book_sync: BookSyncTracker,
    book_subscriptions: Arc<AtomicMap<InstrumentId, String>>,
    book_deltas: AHashSet<InstrumentId>,
    book_depths: Arc<AtomicMap<InstrumentId, usize>>,
    l1_book_subscriptions: Arc<AtomicMap<InstrumentId, u32>>,
    quote_refs: Arc<AtomicMap<InstrumentId, u32>>,
    ticker_refs: Arc<AtomicMap<InstrumentId, u32>>,
    book_command_tail: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl BinanceSpotDataClient {
    /// Creates a new [`BinanceSpotDataClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the client fails to initialize.
    pub fn new(client_id: ClientId, config: BinanceDataClientConfig) -> anyhow::Result<Self> {
        config.validate()?;
        let clock = get_atomic_clock_realtime();
        let spot_market_data_mode = config.spot_market_data_mode;
        let base_url_http = config.base_url_http.clone().or_else(|| {
            config.us.then(|| {
                get_http_base_url_with_us(config.product_type, config.environment, true).to_string()
            })
        });
        let api_key = config
            .api_key
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        let api_secret = config
            .api_secret
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let http_client = BinanceSpotHttpClient::new_with_json_responses(
            config.environment,
            clock,
            api_key.clone(),
            api_secret.clone(),
            base_url_http,
            Some(config.recv_window_ms),
            None, // timeout_secs
            proxy_url.clone(),
            config.us,
        )?
        .with_retry_config(config.retry_config());

        let creds = if spot_market_data_mode == BinanceSpotMarketDataMode::Sbe {
            resolve_credentials(api_key, api_secret, config.environment, config.product_type)
                .inspect_err(|e| {
                    log::warn!(
                        "Failed to resolve Binance API credentials ({e}). \
                     Spot SBE WebSocket streams require an Ed25519 API key. \
                     Set the appropriate env vars for your environment, \
                     or provide api_key/api_secret in the data client config"
                    );
                })
                .ok()
        } else {
            None
        };

        let socket_factory = SocketControlFactory::new(client_id, Some(*BINANCE_VENUE));
        let ws_client = match spot_market_data_mode {
            // SBE streams require Ed25519 authentication
            BinanceSpotMarketDataMode::Sbe => SpotWsClient::Sbe(
                BinanceSpotWebSocketClient::new(
                    Some(resolve_spot_sbe_ws_url(
                        config.base_url_ws.clone(),
                        config.environment,
                    )),
                    creds.as_ref().map(|(k, _)| k.clone()),
                    creds.as_ref().map(|(_, s)| s.clone()),
                    Some(BINANCE_WS_HEARTBEAT_SECS),
                    config.transport_backend,
                )?
                .with_proxy(proxy_url)
                .with_socket_control(socket_factory, "binance-spot-sbe-data-streams"),
            ),
            BinanceSpotMarketDataMode::Json => SpotWsClient::JsonPublic(
                BinanceSpotPublicJsonWebSocketClient::new(
                    Some(resolve_spot_json_ws_url(
                        config.base_url_ws.clone(),
                        config.environment,
                        config.us,
                    )),
                    Some(BINANCE_WS_HEARTBEAT_SECS),
                    config.transport_backend,
                )
                .with_proxy(proxy_url)
                .with_socket_control(socket_factory, "binance-spot-json-data-streams"),
            ),
        };
        let data_sender = get_data_event_sender();
        let snapshot_pacer = Arc::new(SnapshotPacer::new(SNAPSHOT_WEIGHT_PER_MINUTE));
        let book_sync =
            BookSyncTracker::new(DepthSequencing::Spot, data_sender.clone(), snapshot_pacer);

        log::debug!("Configured Spot market data mode: {spot_market_data_mode:?}");

        let session_tasks = TaskGroup::new();
        let command_tasks = TaskGroup::new();

        Ok(Self {
            clock,
            client_id,
            config,
            http_client,
            ws_client,
            spot_market_data_mode,
            session_established: AtomicBool::new(false),
            cancellation_token: session_tasks.cancellation_token(),
            session_tasks,
            command_tasks,
            shutdown_errors: Vec::new(),
            data_sender,
            instruments: Arc::new(AtomicMap::new()),
            status_cache: Arc::new(InstrumentStatusCache::new()),
            instrument_update_lock: Arc::new(tokio::sync::Mutex::new(())),
            instrument_publish_lock: Arc::new(parking_lot::Mutex::new(())),
            book_sync,
            book_subscriptions: Arc::new(AtomicMap::new()),
            book_deltas: AHashSet::new(),
            book_depths: Arc::new(AtomicMap::new()),
            l1_book_subscriptions: Arc::new(AtomicMap::new()),
            quote_refs: Arc::new(AtomicMap::new()),
            ticker_refs: Arc::new(AtomicMap::new()),
            book_command_tail: Mutex::new(None),
        })
    }

    fn venue(&self) -> Venue {
        *BINANCE_VENUE
    }

    fn send_data(sender: &EventSender<DataEvent>, data: Data) {
        if let Err(e) = sender.send(DataEvent::Data(data)) {
            log::error!("Failed to emit data event: {e}");
        }
    }

    fn apply_requested_instruments(
        cache: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        instruments: &[InstrumentAny],
        ws: &SpotWsClient,
        sender: &EventSender<DataEvent>,
        publish: bool,
    ) {
        if !publish {
            return;
        }

        let previous = cache.load();
        upsert_instruments(cache, instruments);
        ws.cache_instruments(instruments);
        for instrument in instruments {
            if previous
                .get(&instrument.id())
                .is_none_or(|cached| !cached.same_definition(instrument))
            {
                Self::send_data(sender, instrument.clone().into());
            }
        }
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
            log::warn!("Skipping Binance Spot {context} after shutdown began: {e}");
        }
    }

    fn spawn_command<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Err(e) = self.command_tasks.spawn(future) {
            log::warn!("Skipping Binance Spot data command after shutdown began: {e}");
        }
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
            errors.push(format!(
                "failed to finish Binance Spot data session tasks: {e}"
            ));
        }

        if let Err(e) = command_result {
            errors.push(format!(
                "failed to finish Binance Spot data command tasks: {e}"
            ));
        }

        if !errors.is_empty() {
            anyhow::bail!(errors.join("; "));
        }
        Ok(())
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.command_tasks.is_open() {
            self.teardown_partial_connect().await?;
            self.session_tasks
                .start_generation()
                .context("failed to start Binance Spot data session task generation")?;
            self.command_tasks
                .start_generation()
                .context("failed to start Binance Spot data command task generation")?;
            self.cancellation_token = self.session_tasks.cancellation_token();
        }
        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.ws_client.begin_shutdown();
        if let Err(e) = self.ws_client.close().await {
            self.shutdown_errors
                .push(format!("WebSocket close failed: {e}"));
        }

        if let Err(e) = self.finish_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        self.session_established.store(false, Ordering::Release);

        if !self.shutdown_errors.is_empty() {
            let errors = std::mem::take(&mut self.shutdown_errors);
            anyhow::bail!("Binance Spot data teardown failed: {}", errors.join("; "));
        }
        Ok(())
    }

    fn instrument_status_poll(&self) -> Option<impl Future<Output = ()> + Send + 'static> {
        let poll_secs = self.config.instrument_status_poll_secs;
        if poll_secs == 0 {
            return None;
        }

        let http = self.http_client.clone();
        let poll_sender = self.data_sender.clone();
        let poll_instruments = self.instruments.clone();
        let poll_status_cache = self.status_cache.clone();
        let poll_update_lock = self.instrument_update_lock.clone();
        let poll_cancel = self.cancellation_token.clone();
        let clock = self.clock;
        let us = self.config.us;

        Some(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(poll_secs));
            interval.tick().await; // Skip first immediate tick

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let _guard = poll_update_lock.lock().await;

                        match http.request_symbol_statuses(us).await {
                            Ok(statuses) => {
                                let inst_guard = poll_instruments.load();
                                let new_statuses = statuses
                                    .into_iter()
                                    .filter(|(instrument_id, _)| {
                                        inst_guard.contains_key(instrument_id)
                                    })
                                    .collect();
                                drop(inst_guard);

                                poll_status_cache.update(&new_statuses, &poll_sender, clock);
                            }
                            Err(e) => {
                                log::warn!("Instrument status poll failed: {e}");
                            }
                        }
                    }
                    () = poll_cancel.cancelled() => {
                        log::debug!("Instrument status polling task cancelled");
                        break;
                    }
                }
            }
        })
    }

    fn instrument_refresh(
        &self,
        mut previous_non_trading: Option<AHashSet<InstrumentId>>,
    ) -> Option<impl Future<Output = ()> + Send + 'static> {
        let refresh_mins = self.config.update_instruments_interval_mins;
        if refresh_mins == 0 {
            return None;
        }

        let http = self.http_client.clone();
        let provider = self.config.instrument_provider.clone();
        let us = self.config.us;
        let instruments = self.instruments.clone();
        let statuses = self.status_cache.clone();
        let update_lock = self.instrument_update_lock.clone();
        let publish_lock = self.instrument_publish_lock.clone();
        let ws = self.ws_client.clone();
        let sender = self.data_sender.clone();
        let clock = self.clock;
        let cancel = self.cancellation_token.clone();

        Some(async move {
            let mut interval =
                tokio::time::interval(Duration::from_secs(refresh_mins.saturating_mul(60)));
            interval.tick().await;

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if let Err(e) = Self::refresh_instrument_cache(
                            &http,
                            &provider,
                            us,
                            &instruments,
                            &statuses,
                            &update_lock,
                            (&publish_lock, &cancel),
                            &ws,
                            &sender,
                            clock,
                            &mut previous_non_trading,
                        ).await {
                            log::warn!("Binance Spot instrument refresh failed: {e}");
                        }
                    }
                    () = cancel.cancelled() => {
                        log::debug!("Binance Spot instrument refresh task cancelled");
                        break;
                    }
                }
            }
        })
    }

    #[expect(clippy::too_many_arguments)]
    async fn refresh_instrument_cache(
        http: &BinanceSpotHttpClient,
        provider: &crate::config::BinanceInstrumentProviderConfig,
        us: bool,
        instruments_cache: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        status_cache: &InstrumentStatusCache<MarketStatusAction>,
        instrument_update_lock: &tokio::sync::Mutex<()>,
        publication: (&parking_lot::Mutex<()>, &CancellationToken),
        ws: &SpotWsClient,
        sender: &EventSender<DataEvent>,
        clock: &'static AtomicTime,
        previous_non_trading: &mut Option<AHashSet<InstrumentId>>,
    ) -> anyhow::Result<()> {
        let (publish_lock, cancel) = publication;

        let Some(_update_guard) = cancel
            .run_until_cancelled(instrument_update_lock.lock())
            .await
        else {
            return Ok(());
        };

        let previous = Arc::clone(&instruments_cache.load());

        let Some(result) = cancel
            .run_until_cancelled(Box::pin(http.request_instruments_with_statuses(
                provider,
                us,
                &previous,
                publication,
            )))
            .await
        else {
            return Ok(());
        };

        let _publish_guard = publish_lock.lock();

        if cancel.is_cancelled() {
            return Ok(());
        }

        let (instruments, venue_statuses) =
            result.context("failed to request Binance Spot instruments and statuses")?;

        let instrument_map = instruments
            .iter()
            .map(|instrument| (instrument.id(), instrument.clone()))
            .collect::<AHashMap<_, _>>();
        let status_map = venue_statuses
            .into_iter()
            .filter(|(instrument_id, _)| instrument_map.contains_key(instrument_id))
            .collect::<AHashMap<_, _>>();

        instruments_cache.store(instrument_map);
        ws.replace_instruments(&instruments);

        if previous_non_trading.is_some() {
            status_cache.update(&status_map, sender, clock);
        } else {
            status_cache.seed(status_map.clone());
        }

        publish_refreshed_instruments(
            &instruments,
            &previous,
            &status_map,
            previous_non_trading,
            sender,
        );

        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn handle_ws_message(
        msg: BinanceSpotWsMessage,
        data_sender: &EventSender<DataEvent>,
        instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        ws_instruments: &Arc<AtomicMap<Ustr, InstrumentAny>>,
        book_sync: &BookSyncTracker,
        l1_book_subscriptions: &Arc<AtomicMap<InstrumentId, u32>>,
        book_depths: &AtomicMap<InstrumentId, usize>,
        http_client: &BinanceSpotHttpClient,
        snapshot_timeout: Duration,
        clock: &'static AtomicTime,
        command_spawner: &TaskSpawner,
    ) {
        let ts_init = clock.get_time_ns();

        match msg {
            BinanceSpotWsMessage::Trades(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    match parse_trades_event(event, instrument, ts_init) {
                        Ok(trades) => {
                            for data in trades {
                                Self::send_data(data_sender, data);
                            }
                        }
                        Err(e) => log::warn!("Failed to parse Spot SBE trades: {e}"),
                    }
                }
            }
            BinanceSpotWsMessage::BestBidAsk(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    match parse_bbo_event(event, instrument, ts_init) {
                        Ok(quote) => Self::send_top_of_book(
                            data_sender,
                            l1_book_subscriptions,
                            quote,
                            event.book_update_id as u64,
                        ),
                        Err(e) => log::warn!("Failed to parse Spot SBE best bid/ask: {e}"),
                    }
                }
            }
            BinanceSpotWsMessage::DepthSnapshot(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    match parse_depth_snapshot(event, instrument, ts_init) {
                        Ok(deltas) => {
                            send_book_snapshot(data_sender, book_depths, deltas);
                        }
                        Err(e) => log::warn!("Failed to parse Spot SBE depth snapshot: {e}"),
                    }
                }
            }
            BinanceSpotWsMessage::DepthDiff(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    match parse_depth_diff(event, instrument, ts_init) {
                        Ok(deltas) => {
                            let update = DepthUpdate {
                                first_update_id: event.first_book_update_id as u64,
                                final_update_id: event.last_book_update_id as u64,
                                prev_final_update_id: None,
                                ts_event: deltas.as_ref().map_or_else(
                                    || {
                                        parse_micros_or_init(
                                            event.event_time_us,
                                            "Spot SBE depth diff event time",
                                            ts_init,
                                        )
                                    },
                                    |deltas| deltas.ts_event,
                                ),
                                deltas,
                            };

                            Self::route_depth_diff(
                                instrument.id(),
                                update,
                                book_sync,
                                instruments,
                                http_client,
                                snapshot_timeout,
                                clock,
                                command_spawner,
                            );
                        }
                        Err(e) => log::warn!("Failed to parse Spot SBE depth update: {e}"),
                    }
                }
            }
            BinanceSpotWsMessage::ServerShutdown(ref msg) => {
                log::warn!(
                    "Binance server shutdown notice (event_time={}); disconnect expected within ~10 minutes",
                    msg.event_time,
                );
            }
            BinanceSpotWsMessage::RawBinary(data) => {
                log::debug!("Unhandled binary message: {} bytes", data.len());
            }
            BinanceSpotWsMessage::RawJson(value) => {
                log::debug!("Unhandled JSON message: {value:?}");
            }
            BinanceSpotWsMessage::Error(e) => {
                log::warn!("Binance WebSocket error: code={}, msg={}", e.code, e.msg);
            }
            BinanceSpotWsMessage::Reconnected => {
                log::info!("WebSocket reconnected, rebuilding order book snapshots");
                book_sync.reset_on_reconnect();
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn handle_public_json_ws_message(
        msg: BinanceSpotPublicWsMessage,
        data_sender: &EventSender<DataEvent>,
        instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        ws_instruments: &Arc<AtomicMap<Ustr, InstrumentAny>>,
        book_sync: &BookSyncTracker,
        l1_book_subscriptions: &Arc<AtomicMap<InstrumentId, u32>>,
        book_depths: &AtomicMap<InstrumentId, usize>,
        http_client: &BinanceSpotHttpClient,
        snapshot_timeout: Duration,
        clock: &'static AtomicTime,
        command_spawner: &TaskSpawner,
    ) {
        let ts_init = clock.get_time_ns();

        match msg {
            BinanceSpotPublicWsMessage::Trade(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    match parse_json_trade(event, instrument, ts_init) {
                        Ok(trade) => Self::send_data(data_sender, Data::Trade(trade)),
                        Err(e) => log::warn!("Failed to parse Spot JSON trade: {e}"),
                    }
                }
            }
            BinanceSpotPublicWsMessage::BookTicker(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    match parse_json_book_ticker(event, instrument, ts_init) {
                        Ok(quote) => Self::send_top_of_book(
                            data_sender,
                            l1_book_subscriptions,
                            quote,
                            event.book_update_id,
                        ),
                        Err(e) => log::warn!("Failed to parse Spot JSON book ticker: {e}"),
                    }
                }
            }
            BinanceSpotPublicWsMessage::DepthSnapshot(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    let deltas = parse_json_depth_snapshot(event, instrument, ts_init);
                    send_book_snapshot(data_sender, book_depths, deltas);
                }
            }
            BinanceSpotPublicWsMessage::DepthDiff(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    // A dropped diff surfaces as a sequence gap on the next one
                    match parse_json_depth_diff(event, instrument, ts_init) {
                        Ok(deltas) => {
                            let update = DepthUpdate {
                                first_update_id: event.first_update_id,
                                final_update_id: event.final_update_id,
                                prev_final_update_id: None,
                                ts_event: deltas.as_ref().map_or_else(
                                    || {
                                        parse_millis_or_init(
                                            event.event_time,
                                            "Spot JSON depth event time",
                                            ts_init,
                                        )
                                    },
                                    |deltas| deltas.ts_event,
                                ),
                                deltas,
                            };

                            Self::route_depth_diff(
                                instrument.id(),
                                update,
                                book_sync,
                                instruments,
                                http_client,
                                snapshot_timeout,
                                clock,
                                command_spawner,
                            );
                        }
                        Err(e) => log::warn!("Failed to parse Spot JSON depth update: {e}"),
                    }
                }
            }
            BinanceSpotPublicWsMessage::Kline(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    match parse_json_kline(event, instrument, ts_init) {
                        Ok(Some(bar)) => {
                            Self::send_data(data_sender, Data::Bar(bar.bar()));
                            let data_type = binance_bar_data_type(bar.bar_type);
                            Self::send_data(
                                data_sender,
                                Data::Custom(CustomData::new(Arc::new(bar), data_type)),
                            );
                        }
                        Ok(None) => {} // Kline not closed yet
                        Err(e) => log::warn!("Failed to parse Spot JSON kline: {e}"),
                    }
                }
            }
            BinanceSpotPublicWsMessage::Ticker(ref event) => {
                let symbol = event.symbol;
                let cache = ws_instruments.load();
                if let Some(instrument) = cache.get(&symbol) {
                    match parse_json_ticker(event, instrument, ts_init) {
                        Ok(ticker) => {
                            let data_type = spot_ticker_data_type(instrument.id());
                            Self::send_data(
                                data_sender,
                                Data::Custom(CustomData::new(Arc::new(ticker), data_type)),
                            );
                        }
                        Err(e) => log::warn!("Failed to parse Spot JSON ticker: {e}"),
                    }
                }
            }
            BinanceSpotPublicWsMessage::ServerShutdown(ref msg) => {
                log::warn!(
                    "Binance Spot JSON server shutdown notice (event_time={}); disconnect expected within ~10 minutes",
                    msg.event_time,
                );
            }
            BinanceSpotPublicWsMessage::RawJson(value) => {
                log::debug!("Unhandled Spot JSON message: {value:?}");
            }
            BinanceSpotPublicWsMessage::Error(e) => {
                log::warn!("Spot JSON WebSocket error: code={}, msg={}", e.code, e.msg);
            }
            BinanceSpotPublicWsMessage::Reconnected => {
                log::info!("Spot JSON WebSocket reconnected, rebuilding order book snapshots");
                book_sync.reset_on_reconnect();
            }
        }
    }

    fn send_top_of_book(
        data_sender: &EventSender<DataEvent>,
        l1_book_subscriptions: &Arc<AtomicMap<InstrumentId, u32>>,
        quote: QuoteTick,
        sequence: u64,
    ) {
        Self::send_data(data_sender, Data::Quote(quote));
        if l1_book_subscriptions.contains_key(&quote.instrument_id) {
            let deltas = quote_to_l1_deltas(quote, sequence);
            Self::send_data(data_sender, Data::BookDeltas(Box::new(deltas)));
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "book recovery requires the full subscription and command ownership context"
    )]
    fn route_depth_diff(
        instrument_id: InstrumentId,
        update: DepthUpdate,
        book_sync: &BookSyncTracker,
        instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        http_client: &BinanceSpotHttpClient,
        snapshot_timeout: Duration,
        clock: &'static AtomicTime,
        command_spawner: &TaskSpawner,
    ) {
        let Some(recovery) = book_sync.handle_update(instrument_id, update) else {
            return;
        };

        let http = http_client.clone();
        let instruments = instruments.clone();

        spawn_recovery(
            instrument_id,
            recovery,
            book_sync.clone(),
            move |permit| {
                Self::fetch_depth_snapshot(
                    http.clone(),
                    instruments.clone(),
                    instrument_id,
                    clock,
                    permit,
                )
            },
            depth_request_weight(SNAPSHOT_DEPTH),
            snapshot_timeout,
            command_spawner,
        );
    }

    fn quote_stream_suffix(&self) -> &'static str {
        match self.spot_market_data_mode {
            BinanceSpotMarketDataMode::Sbe => "bestBidAsk",
            BinanceSpotMarketDataMode::Json => "bookTicker",
        }
    }

    fn required_instrument_id_metadata(data_type: &DataType) -> anyhow::Result<InstrumentId> {
        let raw = data_type
            .metadata()
            .as_ref()
            .and_then(|metadata| metadata.get("instrument_id"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .context("custom data subscription requires `instrument_id` metadata")?;
        InstrumentId::from_str(raw)
            .with_context(|| format!("invalid instrument_id metadata `{raw}`"))
    }

    async fn fetch_depth_snapshot(
        http: BinanceSpotHttpClient,
        instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        instrument_id: InstrumentId,
        clock: &'static AtomicTime,
        permit: SnapshotPermit,
    ) -> Result<DepthSnapshot, BinanceBookError> {
        let params = DepthParams {
            symbol: instrument_id.symbol.as_str().to_uppercase(),
            limit: Some(SNAPSHOT_DEPTH),
        };

        let depth = http
            .inner()
            .depth_paced(&params, permit)
            .await
            .map_err(|e| depth_snapshot_error(instrument_id, &e))?;

        let ts_init = clock.get_time_ns();

        let (price_precision, size_precision) = instruments
            .load()
            .get(&instrument_id)
            .map(|instrument| (instrument.price_precision(), instrument.size_precision()))
            .ok_or_else(|| {
                BinanceBookError::Permanent(format!("no instrument cached for {instrument_id}"))
            })?;

        let deltas = parse_spot_depth_snapshot(
            &depth,
            instrument_id,
            price_precision,
            size_precision,
            ts_init,
        )
        .map_err(|e| {
            BinanceBookError::Retryable(format!(
                "failed to parse depth snapshot for {instrument_id}: {e}"
            ))
        })?;

        Ok(DepthSnapshot {
            last_update_id: depth.last_update_id as u64,
            deltas,
            has_event_time: false,
        })
    }
}

fn spot_ticker_data_type(instrument_id: InstrumentId) -> DataType {
    let metadata = Params::new(
        [(
            "instrument_id".to_string(),
            serde_json::Value::String(instrument_id.to_string()),
        )]
        .into(),
    );
    DataType::new(
        "BinanceSpotTicker",
        Some(metadata),
        Some(instrument_id.to_string()),
    )
}

fn upsert_instruments(
    cache: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    instruments: &[InstrumentAny],
) {
    if instruments.is_empty() {
        return;
    }

    cache.rcu(|cache| {
        for instrument in instruments {
            cache.insert(instrument.id(), instrument.clone());
        }
    });
}

fn parse_spot_depth_snapshot(
    depth: &BinanceDepth,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderBookDeltas> {
    let sequence = depth.last_update_id as u64;

    let total_levels = depth.bids.len() + depth.asks.len();
    let mut deltas = Vec::with_capacity(total_levels + 1);

    // REST snapshots carry no event time, so book sync can use a buffered diff's timestamp
    deltas.push(OrderBookDelta::clear(
        instrument_id,
        sequence,
        ts_init,
        ts_init,
    ));

    for (side, levels) in [
        (OrderSide::Buy, &depth.bids),
        (OrderSide::Sell, &depth.asks),
    ] {
        for level in levels {
            let price = Price::from_mantissa_exponent_checked(
                level.price_mantissa,
                depth.price_exponent,
                price_precision,
            )?;
            let size = Quantity::from_mantissa_exponent_checked(
                level.qty_mantissa as u64,
                depth.qty_exponent,
                size_precision,
            )?;
            let order = BookOrder::new(side, price, size, 0);

            deltas.push(OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                order,
                RecordFlag::F_SNAPSHOT as u8,
                sequence,
                ts_init,
                ts_init,
            ));
        }
    }

    if let Some(delta) = deltas.last_mut() {
        delta.flags |= RecordFlag::F_LAST as u8;
    }

    Ok(OrderBookDeltas::new(instrument_id, deltas))
}

// The HTTP client has already spent its own retries, so an exhausted budget stays retryable
fn depth_snapshot_error(instrument_id: InstrumentId, e: &BinanceSpotHttpError) -> BinanceBookError {
    let message = format!("depth snapshot request for {instrument_id} failed: {e}");

    if e.is_retryable() || matches!(e, BinanceSpotHttpError::RetryBudgetExceeded(_)) {
        BinanceBookError::Retryable(message)
    } else {
        BinanceBookError::Permanent(message)
    }
}

#[async_trait::async_trait(?Send)]
impl DataClient for BinanceSpotDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(self.venue())
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Started: client_id={}, product_type={:?}, environment={:?}",
            self.client_id,
            self.config.product_type,
            self.config.environment,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!("Stopping {id}", id = self.client_id);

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
        log::debug!("Resetting {id}", id = self.client_id);

        {
            let _guard = self.instrument_publish_lock.lock();
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
        }

        self.ws_client.begin_shutdown();
        self.session_established.store(false, Ordering::Relaxed);

        self.book_subscriptions.store(AHashMap::new());
        self.book_deltas.clear();
        self.book_depths.store(AHashMap::new());
        self.l1_book_subscriptions.store(AHashMap::new());
        self.quote_refs.store(AHashMap::new());
        self.ticker_refs.store(AHashMap::new());
        self.book_sync.clear();

        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing {id}", id = self.client_id);
        self.stop()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_connected() && self.session_tasks.is_open() && self.command_tasks.is_open() {
            return Ok(());
        }

        register_binance_custom_data();

        if self.spot_market_data_mode == BinanceSpotMarketDataMode::Sbe
            && !self.ws_client.has_credentials()
        {
            anyhow::bail!(
                "Binance Spot market data mode SBE requires Ed25519 API credentials. \
                 Set the appropriate env vars for your environment, \
                 or provide api_key/api_secret in the data client config"
            );
        }

        self.prepare_task_groups().await?;
        let ws_client = self.ws_client.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.command_tasks], move || {
                ws_client.begin_shutdown();
            });

        let mut previous_non_trading = None;
        Self::refresh_instrument_cache(
            &self.http_client,
            &self.config.instrument_provider,
            self.config.us,
            &self.instruments,
            &self.status_cache,
            &self.instrument_update_lock,
            (&self.instrument_publish_lock, &self.cancellation_token),
            &self.ws_client,
            &self.data_sender,
            self.clock,
            &mut previous_non_trading,
        )
        .await?;

        let session_result = async {
            match &mut self.ws_client {
                SpotWsClient::Sbe(ws_client) => {
                    log::info!("Connecting to Binance Spot SBE WebSocket...");
                    ws_client.connect().await.map_err(|e| {
                        anyhow::anyhow!("failed to connect Binance Spot SBE WebSocket: {e}")
                    })?;

                    log::info!("Binance Spot SBE WebSocket connected");
                    let stream = ws_client.stream();
                    let sender = self.data_sender.clone();
                    let insts = self.instruments.clone();
                    let ws_insts = ws_client.instruments_cache();
                    let book_sync = self.book_sync.clone();
                    let l1_book_subs = self.l1_book_subscriptions.clone();
                    let book_depths = self.book_depths.clone();
                    let http = self.http_client.clone();
                    let snapshot_timeout =
                        Duration::from_secs(self.config.book_snapshot_timeout_secs);
                    let clock = self.clock;
                    let cancel = self.cancellation_token.clone();
                    let command_spawner = self
                        .command_tasks
                        .spawner()
                        .context("Binance Spot command task admission is closed")?;

                    let future = async move {
                        pin_mut!(stream);

                        loop {
                            tokio::select! {
                                Some(message) = stream.next() => {
                                    Self::handle_ws_message(
                                        message,
                                        &sender,
                                        &insts,
                                        &ws_insts,
                                        &book_sync,
                                        &l1_book_subs,
                                        &book_depths,
                                        &http,
                                        snapshot_timeout,
                                        clock,
                                        &command_spawner,
                                    );
                                }
                                () = cancel.cancelled() => {
                                    log::debug!("Spot SBE WebSocket stream task cancelled");
                                    break;
                                }
                            }
                        }
                    };
                    self.session_tasks
                        .spawn(future)
                        .context("failed to register Binance Spot SBE stream task")?;
                }
                SpotWsClient::JsonPublic(ws_client) => {
                    log::info!("Connecting to Binance Spot public JSON WebSocket...");
                    ws_client.connect().await.map_err(|e| {
                        anyhow::anyhow!("failed to connect Binance Spot public JSON WebSocket: {e}")
                    })?;

                    log::info!("Binance Spot public JSON WebSocket connected");
                    let stream = ws_client.stream();
                    let sender = self.data_sender.clone();
                    let insts = self.instruments.clone();
                    let ws_insts = ws_client.instruments_cache();
                    let book_sync = self.book_sync.clone();
                    let l1_book_subs = self.l1_book_subscriptions.clone();
                    let book_depths = self.book_depths.clone();
                    let http = self.http_client.clone();
                    let snapshot_timeout =
                        Duration::from_secs(self.config.book_snapshot_timeout_secs);
                    let clock = self.clock;
                    let cancel = self.cancellation_token.clone();
                    let command_spawner = self
                        .command_tasks
                        .spawner()
                        .context("Binance Spot command task admission is closed")?;

                    let future = async move {
                        pin_mut!(stream);

                        loop {
                            tokio::select! {
                                Some(message) = stream.next() => {
                                    Self::handle_public_json_ws_message(
                                        message,
                                        &sender,
                                        &insts,
                                        &ws_insts,
                                        &book_sync,
                                        &l1_book_subs,
                                        &book_depths,
                                        &http,
                                        snapshot_timeout,
                                        clock,
                                        &command_spawner,
                                    );
                                }
                                () = cancel.cancelled() => {
                                    log::debug!("Spot JSON WebSocket stream task cancelled");
                                    break;
                                }
                            }
                        }
                    };
                    self.session_tasks
                        .spawn(future)
                        .context("failed to register Binance Spot JSON stream task")?;
                }
            }

            if let Some(future) = self.instrument_status_poll() {
                self.session_tasks
                    .spawn(future)
                    .context("failed to register Binance Spot status polling task")?;
                log::debug!(
                    "Instrument status polling started: interval={}s",
                    self.config.instrument_status_poll_secs
                );
            }

            if let Some(future) = self.instrument_refresh(previous_non_trading) {
                self.session_tasks
                    .spawn(future)
                    .context("failed to register Binance Spot instrument refresh task")?;
                log::debug!(
                    "Instrument refresh started: interval={}m",
                    self.config.update_instruments_interval_mins
                );
            }

            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Binance Spot data startup teardown failed: {teardown_error}"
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
        self.teardown_partial_connect().await?;

        self.book_subscriptions.store(AHashMap::new());
        self.book_deltas.clear();
        self.book_depths.store(AHashMap::new());
        self.l1_book_subscriptions.store(AHashMap::new());
        self.quote_refs.store(AHashMap::new());
        self.ticker_refs.store(AHashMap::new());
        self.book_sync.clear();

        self.session_established.store(false, Ordering::Release);
        log::info!("Disconnected: client_id={}", self.client_id);
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Relaxed)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    fn subscribe(&mut self, cmd: SubscribeCustomData) -> anyhow::Result<()> {
        if cmd.data_type.type_name() != "BinanceSpotTicker" {
            log::warn!(
                "Unsupported custom data subscription: {}",
                cmd.data_type.type_name()
            );
            return Ok(());
        }
        anyhow::ensure!(
            self.spot_market_data_mode == BinanceSpotMarketDataMode::Json,
            "Binance Spot 24-hour ticker custom data requires JSON market-data mode"
        );
        let instrument_id = Self::required_instrument_id_metadata(&cmd.data_type)?;
        anyhow::ensure!(
            instrument_id.venue == self.venue(),
            "Spot ticker requires a BINANCE instrument"
        );
        let should_subscribe = {
            let previous = self
                .ticker_refs
                .load()
                .get(&instrument_id)
                .copied()
                .unwrap_or(0);
            self.ticker_refs
                .rcu(|refs| *refs.entry(instrument_id).or_insert(0) += 1);
            previous == 0
        };

        if should_subscribe {
            let ws = self.ws_client.clone();
            let stream = format!("{}@ticker", instrument_id.symbol.as_str().to_lowercase());
            self.spawn_ws(
                async move {
                    ws.subscribe(vec![stream])
                        .await
                        .context("ticker subscription")
                },
                "ticker subscription",
            );
        }
        Ok(())
    }

    fn subscribe_instruments(&mut self, _cmd: SubscribeInstruments) -> anyhow::Result<()> {
        log::debug!("subscribe_instruments: Binance instruments are fetched via HTTP on connect");
        Ok(())
    }

    fn subscribe_instrument(&mut self, _cmd: SubscribeInstrument) -> anyhow::Result<()> {
        log::debug!("subscribe_instrument: Binance instruments are fetched via HTTP on connect");
        Ok(())
    }

    fn unsubscribe_instruments(&mut self, _cmd: &UnsubscribeInstruments) -> anyhow::Result<()> {
        Ok(())
    }

    fn unsubscribe_instrument(&mut self, _cmd: &UnsubscribeInstrument) -> anyhow::Result<()> {
        Ok(())
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.subscribe_book(&cmd.with_instrument_ids(instrument_id))?;
            self.book_deltas.insert(instrument_id);
            Ok(())
        })
    }

    fn subscribe_book_depth(&mut self, cmd: SubscribeBookDepth) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            anyhow::ensure!(
                cmd.book_type == BookType::L2_MBP,
                "Binance native depth snapshots require L2_MBP"
            );
            let depth = cmd.depth.map_or(DEPTH10_LEN, NonZeroUsize::get);
            anyhow::ensure!(
                depth <= BINANCE_PARTIAL_BOOK_DEPTH,
                "Binance native depth snapshots support at most {BINANCE_PARTIAL_BOOK_DEPTH} levels"
            );

            let request = SubscribeBookDeltas::new(
                instrument_id,
                cmd.book_type,
                cmd.client_id,
                cmd.venue,
                cmd.command_id,
                cmd.ts_init,
                NonZeroUsize::new(BINANCE_PARTIAL_BOOK_DEPTH),
                cmd.managed,
                cmd.correlation_id,
                cmd.params.clone(),
            );

            if let Some(active) = self.book_depths.get_cloned(&instrument_id) {
                anyhow::ensure!(
                    active == depth,
                    "Binance snapshot depth cannot change while subscribed"
                );
                return self.subscribe_book(&request);
            }

            self.book_depths.insert(instrument_id, depth);
            if let Err(e) = self.subscribe_book(&request) {
                self.book_depths.remove(&instrument_id);
                return Err(e);
            }

            Ok(())
        })
    }

    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.subscribe_top_of_book(instrument_id);
            Ok(())
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.ws_client.clone();

            let stream = format!("{}@trade", instrument_id.symbol.as_str().to_lowercase());

            self.spawn_ws(
                async move {
                    ws.subscribe(vec![stream])
                        .await
                        .context("trades subscription")
                },
                "trade subscription",
            );

            Ok(())
        })
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            anyhow::ensure!(
                self.spot_market_data_mode == BinanceSpotMarketDataMode::Json,
                "Binance Spot kline subscriptions require JSON market-data mode"
            );
            let ws = self.ws_client.clone();
            let interval = bar_spec_to_binance_interval(bar_type.spec())?;

            let stream = format!(
                "{}@kline_{}",
                bar_type.instrument_id().symbol.as_str().to_lowercase(),
                interval.as_str()
            );

            self.spawn_ws(
                async move {
                    ws.subscribe(vec![stream])
                        .await
                        .context("bars subscription")
                },
                "bar subscription",
            );

            Ok(())
        })
    }

    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!(
                "subscribe_instrument_status: {instrument_id} (status changes detected via periodic exchange info polling)",
            );

            self.status_cache
                .replay(instrument_id, &self.data_sender, self.clock);

            Ok(())
        })
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.book_deltas.remove(&instrument_id);
            if !self.book_depths.contains_key(&instrument_id) {
                self.unsubscribe_book(&cmd.with_instrument_ids(instrument_id))?;
            }

            Ok(())
        })
    }

    fn unsubscribe_book_depth(&mut self, cmd: &UnsubscribeBookDepth) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.book_depths.remove(&instrument_id);
            if !self.book_deltas.contains(&instrument_id) {
                let request = UnsubscribeBookDeltas::new(
                    instrument_id,
                    cmd.client_id,
                    cmd.venue,
                    cmd.command_id,
                    cmd.ts_init,
                    cmd.correlation_id,
                    cmd.params.clone(),
                );
                self.unsubscribe_book(&request)?;
            }

            Ok(())
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.unsubscribe_top_of_book(instrument_id);
            Ok(())
        })
    }

    fn unsubscribe(&mut self, cmd: &UnsubscribeCustomData) -> anyhow::Result<()> {
        if cmd.data_type.type_name() != "BinanceSpotTicker" {
            log::warn!(
                "Unsupported custom data unsubscription: {}",
                cmd.data_type.type_name()
            );
            return Ok(());
        }
        let instrument_id = Self::required_instrument_id_metadata(&cmd.data_type)?;
        let should_unsubscribe = match self.ticker_refs.load().get(&instrument_id).copied() {
            Some(1) => {
                self.ticker_refs.remove(&instrument_id);
                true
            }
            Some(count) if count > 1 => {
                self.ticker_refs.rcu(|refs| {
                    if let Some(existing) = refs.get_mut(&instrument_id) {
                        *existing -= 1;
                    }
                });
                false
            }
            _ => false,
        };

        if should_unsubscribe {
            let ws = self.ws_client.clone();
            let stream = format!("{}@ticker", instrument_id.symbol.as_str().to_lowercase());
            self.spawn_ws(
                async move {
                    ws.unsubscribe(vec![stream])
                        .await
                        .context("ticker unsubscribe")
                },
                "ticker unsubscribe",
            );
        }
        Ok(())
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.ws_client.clone();

            let stream = format!("{}@trade", instrument_id.symbol.as_str().to_lowercase());

            self.spawn_ws(
                async move {
                    ws.unsubscribe(vec![stream])
                        .await
                        .context("trades unsubscribe")
                },
                "trade unsubscribe",
            );

            Ok(())
        })
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            let ws = self.ws_client.clone();
            let interval = bar_spec_to_binance_interval(bar_type.spec())?;

            let stream = format!(
                "{}@kline_{}",
                bar_type.instrument_id().symbol.as_str().to_lowercase(),
                interval.as_str()
            );

            self.spawn_ws(
                async move {
                    ws.unsubscribe(vec![stream])
                        .await
                        .context("bars unsubscribe")
                },
                "bar unsubscribe",
            );

            Ok(())
        })
    }

    fn unsubscribe_instrument_status(
        &mut self,
        cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!("unsubscribe_instrument_status: {instrument_id}",);
            Ok(())
        })
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        let http = self.http_client.clone();
        let ws = self.ws_client.clone();
        let sender = self.data_sender.clone();
        let instrument_update_lock = self.instrument_update_lock.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let cancel = self.command_tasks.cancellation_token();
        let instruments_cache = self.instruments.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let venue = self.venue();
        let start = request.start;
        let end = request.end;
        let publish = start.is_none() && end.is_none();
        let params = request.params;
        let clock = self.clock;
        let provider = self.config.instrument_provider.clone();
        let us = self.config.us;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        self.spawn_command(async move {
            let Some(_update_guard) = cancel
                .run_until_cancelled(instrument_update_lock.lock())
                .await
            else {
                return;
            };

            let Some(result) = cancel
                .run_until_cancelled(Box::pin(http.request_instruments_in_generation(
                    &provider,
                    us,
                    &instrument_publish_lock,
                    &cancel,
                    publish,
                )))
                .await
            else {
                return;
            };

            let _publish_guard = instrument_publish_lock.lock();

            if cancel.is_cancelled() {
                return;
            }

            match result {
                Ok(instruments) => {
                    Self::apply_requested_instruments(
                        &instruments_cache,
                        &instruments,
                        &ws,
                        &sender,
                        publish,
                    );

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
                Err(e) => log::error!("Instruments request failed: {e:?}"),
            }
        });

        Ok(())
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let ws = self.ws_client.clone();
        let sender = self.data_sender.clone();
        let instrument_update_lock = self.instrument_update_lock.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let cancel = self.command_tasks.cancellation_token();
        let instruments = self.instruments.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let start = request.start;
        let end = request.end;
        let publish = start.is_none() && end.is_none();
        let params = request.params;
        let clock = self.clock;
        let provider = self.config.instrument_provider.clone();
        let us = self.config.us;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        self.spawn_command(async move {
            let Some(_update_guard) = cancel
                .run_until_cancelled(instrument_update_lock.lock())
                .await
            else {
                return;
            };

            let Some(result) = cancel
                .run_until_cancelled(Box::pin(http.request_instruments_in_generation(
                    &provider,
                    us,
                    &instrument_publish_lock,
                    &cancel,
                    publish,
                )))
                .await
            else {
                return;
            };

            let _publish_guard = instrument_publish_lock.lock();

            if cancel.is_cancelled() {
                return;
            }

            match result {
                Ok(all_instruments) => {
                    Self::apply_requested_instruments(
                        &instruments,
                        &all_instruments,
                        &ws,
                        &sender,
                        publish,
                    );

                    let instrument = all_instruments
                        .into_iter()
                        .find(|i| i.id() == instrument_id);

                    if let Some(instrument) = instrument {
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
                            log::error!("Failed to send instrument response: {e}");
                        }
                    } else {
                        log::error!("Instrument not found: {instrument_id}");
                    }
                }
                Err(e) => log::error!("Instrument request failed: {e:?}"),
            }
        });

        Ok(())
    }

    fn request_data(&self, request: RequestCustomData) -> anyhow::Result<()> {
        if request.data_type.type_name() != "BinanceBar" {
            log::warn!(
                "Unsupported custom data request: {}",
                request.data_type.type_name()
            );
            return Ok(());
        }
        let bar_type = parse_binance_bar_type(&request.data_type)?;
        anyhow::ensure!(
            bar_type.aggregation_source() == AggregationSource::External,
            "historical BinanceBar requests require EXTERNAL aggregation"
        );
        anyhow::ensure!(
            bar_type.spec().price_type == PriceType::Last,
            "historical BinanceBar requests require LAST price type"
        );
        anyhow::ensure!(
            bar_type.spec().is_time_aggregated(),
            "historical BinanceBar requests require time aggregation"
        );
        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let request_id = request.request_id;
        let client_id = request.client_id;
        let data_type = request.data_type;
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|value| value.get() as u32);
        let params = request.params;
        let clock = self.clock;
        let venue = self.venue();
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);

        self.spawn_command(async move {
            match http.request_binance_bars(bar_type, start, end, limit).await {
                Ok(bars) => {
                    let response = DataResponse::Data(CustomDataResponse::new(
                        request_id,
                        client_id,
                        Some(venue),
                        data_type,
                        binance_bars_to_custom_data(bar_type, bars),
                        start_nanos,
                        end_nanos,
                        clock.get_time_ns(),
                        params,
                    ));

                    if let Err(e) = sender.send(DataEvent::Response(response)) {
                        log::error!("Failed to send BinanceBar response: {e}");
                    }
                }
                Err(e) => log::error!("BinanceBar request failed for {bar_type}: {e:?}"),
            }
        });
        Ok(())
    }

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let limit = request.limit.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let start = request.start;
        let end = request.end;
        anyhow::ensure!(
            limit.is_none_or(|value| value <= 1000),
            "Binance Spot trade limit must not exceed 1000"
        );

        self.spawn_command(async move {
            let result = if start.is_some() || end.is_some() {
                http.request_agg_trades(instrument_id, start, end, limit)
                    .await
            } else {
                http.request_trades(instrument_id, limit).await
            };

            match result.context("failed to request trades from Binance") {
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
                Err(e) => log::error!("Trade request failed: {e:?}"),
            }
        });

        Ok(())
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;

        let http = self.http_client.clone();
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
        anyhow::ensure!(
            bar_type.aggregation_source() == AggregationSource::External,
            "Binance historical bars require EXTERNAL aggregation"
        );
        anyhow::ensure!(
            bar_type.spec().price_type == PriceType::Last,
            "Binance historical bars require LAST price type"
        );
        anyhow::ensure!(
            bar_type.spec().is_time_aggregated(),
            "Binance historical bars require time aggregation"
        );

        self.spawn_command(async move {
            let result = http.request_bars(bar_type, start, end, limit).await;

            match result.context("failed to request bars from Binance") {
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
                Err(e) => log::error!("Bar request failed: {e:?}"),
            }
        });

        Ok(())
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let depth = request.depth.map(|value| value.get() as u32);
        anyhow::ensure!(
            depth.is_none_or(|value| (1..=5000).contains(&value)),
            "Binance Spot order-book depth must be between 1 and 5000"
        );
        let http = self.http_client.clone();
        let book_sync = self.book_sync.clone();
        let sender = self.data_sender.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;

        self.spawn_command(async move {
            // The venue applies a 100-level limit when none is given
            let weight = depth_request_weight(depth.unwrap_or(100));
            let permit = book_sync.pacer().acquire(weight).await;

            match http
                .request_book_snapshot_with_permit(instrument_id, depth, Some(permit))
                .await
            {
                Ok(book) => {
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
                Err(e) => log::error!("Book snapshot request failed for {instrument_id}: {e:?}"),
            }
        });
        Ok(())
    }
}

impl BinanceSpotDataClient {
    fn subscribe_book(&self, cmd: &SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            if cmd.book_type == BookType::L1_MBP {
                anyhow::ensure!(
                    cmd.depth.is_none_or(|depth| depth.get() == 1),
                    "Binance Spot L1_MBP supports depth 1 only"
                );
                anyhow::ensure!(
                    !self.book_subscriptions.contains_key(&instrument_id),
                    "cannot subscribe L1_MBP and L2_MBP for the same Binance Spot instrument"
                );
                self.l1_book_subscriptions.rcu(|subscriptions| {
                    *subscriptions.entry(instrument_id).or_insert(0) += 1;
                });

                self.subscribe_top_of_book(instrument_id);
                return Ok(());
            }

            if cmd.book_type != BookType::L2_MBP {
                anyhow::bail!("Binance Spot supports L1_MBP and L2_MBP order book subscriptions");
            }

            anyhow::ensure!(
                !self.l1_book_subscriptions.contains_key(&instrument_id),
                "cannot subscribe L1_MBP and L2_MBP for the same Binance Spot instrument"
            );
            let ws = self.ws_client.clone();
            let symbol_lower = instrument_id.symbol.as_str().to_lowercase();
            let stream = self.depth_stream(
                &symbol_lower,
                cmd.depth.map(|d| d.get()),
                cmd.params.as_ref(),
            )?;

            if let Some(existing) = self.book_subscriptions.load().get(&instrument_id) {
                anyhow::ensure!(
                    existing == &stream,
                    "unsubscribe before changing Binance Spot book depth or update_speed"
                );
                return Ok(());
            }

            if self.spot_market_data_mode == BinanceSpotMarketDataMode::Json
                && let Some(depth) = cmd.depth
            {
                // Explicit depth requests use partial-book streams. Full-depth JSON
                // subscriptions fall through to the REST snapshot + @depth diff path.
                let depth = depth.get();

                if !BOOK_DEPTHS_JSON.contains(&depth) {
                    anyhow::bail!(
                        "Invalid depth {depth} for Binance Spot JSON order book. \
                        Valid values: {BOOK_DEPTHS_JSON:?}"
                    );
                }

                self.book_subscriptions
                    .insert(instrument_id, stream.clone());
                self.spawn_ws(
                    chain_command(&self.book_command_tail, async move {
                        ws.subscribe(vec![stream])
                            .await
                            .context("book deltas subscription")
                    }),
                    "order book subscription",
                );

                return Ok(());
            }

            match cmd.depth.map(|d| d.get()) {
                // Partial book streams are self-contained snapshots.
                Some(depth) => {
                    anyhow::ensure!(
                        depth == 20,
                        "Binance Spot SBE partial books support depth 20 only; use JSON market data for other depths"
                    );
                    self.book_subscriptions
                        .insert(instrument_id, stream.clone());
                    self.spawn_ws(
                        chain_command(&self.book_command_tail, async move {
                            ws.subscribe(vec![stream])
                                .await
                                .context("book deltas subscription")
                        }),
                        "order book subscription",
                    );
                }
                // Full book diffs are seeded by a REST snapshot and replayed.
                None => {
                    self.book_subscriptions
                        .insert(instrument_id, stream.clone());

                    // Resync from the next diff, cancelling any recovery from a prior subscription
                    self.book_sync.subscribe(instrument_id);
                    self.spawn_ws(
                        chain_command(&self.book_command_tail, async move {
                            ws.subscribe(vec![stream])
                                .await
                                .context("book deltas subscription")
                        }),
                        "order book subscription",
                    );
                }
            }

            Ok(())
        })
    }

    fn unsubscribe_book(&self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if let Some(count) = self
                .l1_book_subscriptions
                .load()
                .get(&instrument_id)
                .copied()
            {
                if count == 1 {
                    self.l1_book_subscriptions.remove(&instrument_id);
                } else {
                    self.l1_book_subscriptions.rcu(|subscriptions| {
                        if let Some(existing) = subscriptions.get_mut(&instrument_id) {
                            *existing -= 1;
                        }
                    });
                }

                self.unsubscribe_top_of_book(instrument_id);
                return Ok(());
            }

            let ws = self.ws_client.clone();

            // Stop book sync so an in-flight snapshot cannot emit after unsubscribe
            let stream = self.book_subscriptions.load().get(&instrument_id).cloned();
            self.book_subscriptions.remove(&instrument_id);
            self.book_sync.remove(instrument_id);

            let Some(stream) = stream else {
                return Ok(());
            };

            self.spawn_ws(
                chain_command(&self.book_command_tail, async move {
                    ws.unsubscribe(vec![stream])
                        .await
                        .context("book deltas unsubscribe")
                }),
                "order book unsubscribe",
            );

            Ok(())
        })
    }

    fn depth_stream(
        &self,
        symbol: &str,
        depth: Option<usize>,
        params: Option<&Params>,
    ) -> anyhow::Result<String> {
        let mut stream = match depth {
            Some(depth) => format!("{symbol}@depth{depth}"),
            None => format!("{symbol}@depth"),
        };

        if self.spot_market_data_mode == BinanceSpotMarketDataMode::Json {
            let speed = params.and_then(|p| p.get("update_speed"));
            if let Some(speed) = speed {
                anyhow::ensure!(
                    matches!(speed.as_u64(), Some(100 | 1000)),
                    "Binance Spot JSON update_speed must be 100 or 1000, was {speed}"
                );
            }

            if speed.is_none_or(|speed| speed.as_u64() == Some(100)) {
                stream.push_str("@100ms");
            }
        }

        Ok(stream)
    }

    fn subscribe_top_of_book(&self, instrument_id: InstrumentId) {
        let should_subscribe = {
            let previous = self
                .quote_refs
                .load()
                .get(&instrument_id)
                .copied()
                .unwrap_or(0);
            self.quote_refs.rcu(|refs| {
                *refs.entry(instrument_id).or_insert(0) += 1;
            });
            previous == 0
        };

        if should_subscribe {
            let ws = self.ws_client.clone();
            let suffix = self.quote_stream_suffix();
            let stream = format!("{}@{suffix}", instrument_id.symbol.as_str().to_lowercase());
            self.spawn_ws(
                async move {
                    ws.subscribe(vec![stream])
                        .await
                        .context("top-of-book subscription")
                },
                "top-of-book subscription",
            );
        }
    }

    fn unsubscribe_top_of_book(&self, instrument_id: InstrumentId) {
        let should_unsubscribe = match self.quote_refs.load().get(&instrument_id).copied() {
            Some(1) => {
                self.quote_refs.remove(&instrument_id);
                true
            }
            Some(count) if count > 1 => {
                self.quote_refs.rcu(|refs| {
                    if let Some(existing) = refs.get_mut(&instrument_id) {
                        *existing -= 1;
                    }
                });
                false
            }
            _ => false,
        };

        if should_unsubscribe {
            let ws = self.ws_client.clone();
            let suffix = self.quote_stream_suffix();
            let stream = format!("{}@{suffix}", instrument_id.symbol.as_str().to_lowercase());
            self.spawn_ws(
                async move {
                    ws.unsubscribe(vec![stream])
                        .await
                        .context("top-of-book unsubscribe")
                },
                "top-of-book unsubscribe",
            );
        }
    }
}

#[derive(Clone, Debug)]
enum SpotWsClient {
    Sbe(BinanceSpotWebSocketClient),
    JsonPublic(BinanceSpotPublicJsonWebSocketClient),
}

impl SpotWsClient {
    fn has_credentials(&self) -> bool {
        match self {
            Self::Sbe(client) => client.has_credentials(),
            Self::JsonPublic(_) => true, // Public JSON streams require no credentials
        }
    }

    fn cache_instruments(&self, instruments: &[InstrumentAny]) {
        match self {
            Self::Sbe(client) => client.cache_instruments(instruments),
            Self::JsonPublic(client) => client.cache_instruments(instruments),
        }
    }

    fn replace_instruments(&self, instruments: &[InstrumentAny]) {
        match self {
            Self::Sbe(client) => client.replace_instruments(instruments),
            Self::JsonPublic(client) => client.replace_instruments(instruments),
        }
    }

    async fn subscribe(&self, streams: Vec<String>) -> anyhow::Result<()> {
        match self {
            Self::Sbe(client) => client.subscribe(streams).await.map_err(Into::into),
            Self::JsonPublic(client) => client.subscribe(streams).await,
        }
    }

    async fn unsubscribe(&self, streams: Vec<String>) -> anyhow::Result<()> {
        match self {
            Self::Sbe(client) => client.unsubscribe(streams).await.map_err(Into::into),
            Self::JsonPublic(client) => client.unsubscribe(streams).await,
        }
    }

    async fn close(&mut self) -> anyhow::Result<()> {
        match self {
            Self::Sbe(client) => client.close().await.map_err(Into::into),
            Self::JsonPublic(client) => client.close().await,
        }
    }

    fn begin_shutdown(&self) {
        match self {
            Self::Sbe(client) => client.begin_shutdown(),
            Self::JsonPublic(client) => client.begin_shutdown(),
        }
    }
}

fn resolve_spot_sbe_ws_url(base_url_ws: Option<String>, environment: BinanceEnvironment) -> String {
    base_url_ws.unwrap_or_else(|| {
        match environment {
            BinanceEnvironment::Live => BINANCE_SPOT_SBE_WS_URL,
            BinanceEnvironment::Testnet => BINANCE_SPOT_SBE_WS_TESTNET_URL,
            BinanceEnvironment::Demo => BINANCE_SPOT_SBE_WS_DEMO_URL,
        }
        .to_string()
    })
}

fn resolve_spot_json_ws_url(
    base_url_ws: Option<String>,
    environment: BinanceEnvironment,
    us: bool,
) -> String {
    let default_url =
        get_ws_base_url_with_us(BinanceProductType::Spot, environment, us).to_string();

    match base_url_ws {
        Some(url) if looks_like_spot_sbe_ws_url(&url) => {
            log::warn!(
                "Spot JSON market-data mode received an SBE WebSocket URL override (`{url}`); \
                 using Spot JSON WebSocket default for {environment:?}: {default_url}",
            );
            default_url
        }
        Some(url) => url,
        None => default_url,
    }
}

fn looks_like_spot_sbe_ws_url(base_url: &str) -> bool {
    let without_scheme = base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest);
    let host = without_scheme
        .split(['/', ':'])
        .next()
        .unwrap_or(without_scheme);
    host.starts_with("stream-sbe") || host.starts_with("demo-stream-sbe")
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU32, sync::Arc, time::Duration};

    use nautilus_common::{
        live::{runner::replace_data_event_sender, sender::EventSender},
        messages::DataEvent,
        testing::wait_until_async,
    };
    use nautilus_core::{AtomicMap, nanos::UnixNanos, time::AtomicTime};
    use nautilus_live::{book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS, task::TaskGroup};
    use nautilus_model::{
        data::Data,
        enums::{BookAction, RecordFlag},
        identifiers::InstrumentId,
        instruments::{Instrument, InstrumentAny, stubs::currency_pair_btcusdt},
    };
    use nautilus_network::{
        http::HttpClient,
        ratelimiter::{RateLimiter, quota::Quota},
    };
    use parking_lot::Mutex;
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::{
        BinanceBookError, BinanceDepth, BinanceEnvironment, BinanceSpotDataClient,
        BinanceSpotHttpError, BinanceSpotMarketDataMode, SNAPSHOT_DEPTH,
        SNAPSHOT_WEIGHT_PER_MINUTE, depth_request_weight, depth_snapshot_error,
        parse_spot_depth_snapshot, resolve_spot_json_ws_url, resolve_spot_sbe_ws_url,
    };
    use crate::{
        book::{
            pacing::SnapshotPacer,
            sync::{BookSyncTracker, DepthSequencing},
        },
        common::{
            consts::{
                BINANCE_CLIENT_ID, BINANCE_SPOT_REQUEST_WEIGHT_PER_MINUTE,
                BINANCE_SPOT_SBE_WS_DEMO_URL, BINANCE_SPOT_SBE_WS_TESTNET_URL,
                BINANCE_SPOT_SBE_WS_URL, BINANCE_SPOT_WS_URL,
            },
            websocket::chain_command,
        },
        config::BinanceDataClientConfig,
        spot::{
            http::{BinancePriceLevel, BinanceSpotHttpClient},
            sbe::stream::{
                BestBidAskStreamEvent, DepthDiffStreamEvent, DepthSnapshotStreamEvent, PriceLevel,
                Trade, TradesStreamEvent,
            },
            websocket::streams::messages::BinanceSpotWsMessage,
        },
    };

    #[tokio::test(start_paused = true)]
    async fn full_depth_snapshot_pacing_prevents_http_admission_timeouts() {
        let pacer = Arc::new(SnapshotPacer::new(SNAPSHOT_WEIGHT_PER_MINUTE));
        let quota = Quota::per_minute(BINANCE_SPOT_REQUEST_WEIGHT_PER_MINUTE);
        let request_key = Ustr::from("snapshot");

        let limiter = Arc::new(RateLimiter::new_with_quota(
            None,
            vec![(request_key, quota)],
        ));
        let client = HttpClient::builder()
            .rate_limiters(vec![limiter])
            .build()
            .unwrap();
        let weight = depth_request_weight(SNAPSHOT_DEPTH);
        let mut snapshots = tokio::task::JoinSet::new();

        for _ in 0..6 {
            let pacer = pacer.clone();
            let client = client.clone();

            snapshots.spawn(async move {
                let permit = pacer.acquire(weight).await;
                tokio::time::timeout(
                    Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
                    async move {
                        let keys = vec![request_key; weight as usize];
                        client.await_rate_limits(Some(&keys)).await.unwrap();
                        permit.commit();
                    },
                )
                .await
                .is_ok()
            });
        }

        let mut admitted = Vec::new();
        while let Some(snapshot) = snapshots.join_next().await {
            admitted.push(snapshot.unwrap());
        }

        assert_eq!(admitted, vec![true; 6]);
    }

    #[rstest]
    #[case::trades("trades")]
    #[case::bbo("bbo")]
    #[case::snapshot("snapshot")]
    #[case::diff("diff")]
    fn handle_ws_message_rejects_invalid_sbe_then_processes_valid_bbo(#[case] kind: &str) {
        let ts_init = UnixNanos::from(1_800_000_000_000_000_000_u64);
        let clock = Box::leak(Box::new(AtomicTime::new(false, ts_init)));
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let instruments = Arc::new(AtomicMap::new());
        instruments.insert(instrument.id(), instrument.clone());
        let ws_instruments = Arc::new(AtomicMap::new());
        ws_instruments.insert(Ustr::from("BTCUSDT"), instrument);
        let l1_book_subscriptions = Arc::new(AtomicMap::<InstrumentId, u32>::new());
        let http_client = BinanceSpotHttpClient::new(
            BinanceEnvironment::Testnet,
            clock,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = EventSender::from(sender);
        let pacer = SnapshotPacer::new(NonZeroU32::new(60_000).unwrap());
        let book_sync =
            BookSyncTracker::new(DepthSequencing::Spot, sender.clone(), Arc::new(pacer));
        let event_time_us = 1_700_000_000_000_000;
        let message = BinanceSpotWsMessage::BestBidAsk(BestBidAskStreamEvent {
            event_time_us,
            book_update_id: 123,
            price_exponent: -2,
            qty_exponent: -4,
            bid_price_mantissa: 12_345,
            bid_qty_mantissa: 25_000,
            ask_price_mantissa: 12_350,
            ask_qty_mantissa: 30_000,
            symbol: Ustr::from("BTCUSDT"),
        });
        let command_tasks = TaskGroup::new();
        let command_spawner = command_tasks.spawner().unwrap();

        let invalid_level = PriceLevel {
            price_mantissa: i64::MAX,
            qty_mantissa: 1,
        };

        let invalid = match kind {
            "trades" => BinanceSpotWsMessage::Trades(TradesStreamEvent {
                event_time_us,
                transact_time_us: event_time_us,
                price_exponent: 0,
                qty_exponent: 0,
                trades: vec![
                    Trade {
                        id: 1,
                        price_mantissa: 1,
                        qty_mantissa: 1,
                        is_buyer_maker: false,
                    },
                    Trade {
                        id: 2,
                        price_mantissa: i64::MAX,
                        qty_mantissa: 1,
                        is_buyer_maker: true,
                    },
                ],
                symbol: Ustr::from("BTCUSDT"),
            }),
            "bbo" => BinanceSpotWsMessage::BestBidAsk(BestBidAskStreamEvent {
                event_time_us,
                book_update_id: 122,
                price_exponent: 0,
                qty_exponent: 0,
                bid_price_mantissa: i64::MAX,
                bid_qty_mantissa: 1,
                ask_price_mantissa: 1,
                ask_qty_mantissa: 1,
                symbol: Ustr::from("BTCUSDT"),
            }),
            "snapshot" => BinanceSpotWsMessage::DepthSnapshot(DepthSnapshotStreamEvent {
                event_time_us,
                book_update_id: 122,
                price_exponent: 0,
                qty_exponent: 0,
                bids: vec![invalid_level],
                asks: vec![],
                symbol: Ustr::from("BTCUSDT"),
            }),
            "diff" => BinanceSpotWsMessage::DepthDiff(DepthDiffStreamEvent {
                event_time_us,
                first_book_update_id: 121,
                last_book_update_id: 122,
                price_exponent: 0,
                qty_exponent: 0,
                bids: vec![invalid_level],
                asks: vec![],
                symbol: Ustr::from("BTCUSDT"),
            }),
            _ => unreachable!(),
        };

        BinanceSpotDataClient::handle_ws_message(
            invalid,
            &sender,
            &instruments,
            &ws_instruments,
            &book_sync,
            &l1_book_subscriptions,
            &AtomicMap::new(),
            &http_client,
            Duration::from_secs(10),
            clock,
            &command_spawner,
        );
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        BinanceSpotDataClient::handle_ws_message(
            message,
            &sender,
            &instruments,
            &ws_instruments,
            &book_sync,
            &l1_book_subscriptions,
            &AtomicMap::new(),
            &http_client,
            Duration::from_secs(10),
            clock,
            &command_spawner,
        );

        let DataEvent::Data(Data::Quote(quote)) = receiver.try_recv().unwrap() else {
            panic!("expected quote data event");
        };

        assert_eq!(quote.instrument_id, InstrumentId::from("BTCUSDT.BINANCE"));
        assert_eq!(quote.bid_price.as_decimal(), dec!(123.45));
        assert_eq!(quote.ask_price.as_decimal(), dec!(123.50));
        assert_eq!(quote.bid_size.as_decimal(), dec!(2.5));
        assert_eq!(quote.ask_size.as_decimal(), dec!(3.0));
        assert_eq!(quote.ts_event, UnixNanos::from_micros(event_time_us as u64));
        assert_eq!(quote.ts_init, ts_init);
    }

    #[rstest]
    #[tokio::test]
    async fn chained_book_commands_run_in_issue_order() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = BinanceDataClientConfig {
            spot_market_data_mode: BinanceSpotMarketDataMode::Json,
            ..Default::default()
        };

        let client = BinanceSpotDataClient::new(*BINANCE_CLIENT_ID, config).unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let unsubscribe = Arc::clone(&order);
        let subscribe = Arc::clone(&order);

        client.spawn_ws(
            chain_command(&client.book_command_tail, async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                unsubscribe.lock().push("unsubscribe");
                Ok(())
            }),
            "order book unsubscribe",
        );

        client.spawn_ws(
            chain_command(&client.book_command_tail, async move {
                subscribe.lock().push("subscribe");
                Ok(())
            }),
            "order book subscription",
        );

        wait_until_async(
            || {
                let finished = order.lock().len() == 2;
                async move { finished }
            },
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(*order.lock(), vec!["unsubscribe", "subscribe"]);
    }

    #[rstest]
    fn parse_spot_depth_snapshot_sets_sequence_and_last_flag() {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let depth = depth_snapshot(
            vec![price_level(10_000, 1_000)],
            vec![price_level(10_100, 2_000)],
        );

        let deltas =
            parse_spot_depth_snapshot(&depth, instrument_id, 2, 3, UnixNanos::from(2)).unwrap();

        assert_eq!(deltas.deltas.len(), 3);
        assert_eq!(deltas.deltas[0].sequence, 123);
        assert_eq!(deltas.deltas[1].sequence, 123);
        assert_eq!(deltas.deltas[2].sequence, 123);
        assert_eq!(deltas.ts_event, UnixNanos::from(2));
        assert_eq!(deltas.ts_init, UnixNanos::from(2));
        assert_eq!(deltas.deltas[1].order.price.as_decimal(), dec!(100.00));
        assert_eq!(deltas.deltas[1].order.size.as_decimal(), dec!(1.000));
        assert_eq!(deltas.deltas[1].flags, RecordFlag::F_SNAPSHOT as u8);
        assert_eq!(
            deltas.deltas[2].flags,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        );
    }

    #[rstest]
    fn parse_spot_depth_snapshot_sets_last_flag_for_bid_only_snapshot() {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let depth = depth_snapshot(vec![price_level(10_000, 1_000)], vec![]);

        let deltas =
            parse_spot_depth_snapshot(&depth, instrument_id, 2, 3, UnixNanos::from(2)).unwrap();

        assert_eq!(deltas.deltas.len(), 2);
        assert_eq!(
            deltas.deltas[1].flags,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        );
    }

    #[rstest]
    fn parse_spot_depth_snapshot_returns_clear_only_for_empty_book() {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let depth = depth_snapshot(vec![], vec![]);

        let deltas =
            parse_spot_depth_snapshot(&depth, instrument_id, 2, 3, UnixNanos::from(2)).unwrap();

        assert_eq!(deltas.deltas.len(), 1);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert_eq!(deltas.deltas[0].sequence, 123);
        assert_eq!(
            deltas.deltas[0].flags,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        );
    }

    #[rstest]
    fn parse_spot_depth_snapshot_rejects_out_of_range_price() {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let depth = BinanceDepth {
            last_update_id: 123,
            price_exponent: 100,
            qty_exponent: -3,
            bids: vec![price_level(i64::MAX, 1_000)],
            asks: vec![],
        };

        let result = parse_spot_depth_snapshot(&depth, instrument_id, 2, 3, UnixNanos::from(2));

        assert!(result.is_err());
    }

    #[rstest]
    fn parse_spot_depth_snapshot_rejects_out_of_range_quantity() {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let depth = BinanceDepth {
            last_update_id: 123,
            price_exponent: -2,
            qty_exponent: 100,
            bids: vec![price_level(10_000, i64::MAX)],
            asks: vec![],
        };

        let result = parse_spot_depth_snapshot(&depth, instrument_id, 2, 3, UnixNanos::from(2));

        assert!(result.is_err());
    }

    fn depth_snapshot(bids: Vec<BinancePriceLevel>, asks: Vec<BinancePriceLevel>) -> BinanceDepth {
        BinanceDepth {
            last_update_id: 123,
            price_exponent: -2,
            qty_exponent: -3,
            bids,
            asks,
        }
    }

    fn price_level(price_mantissa: i64, qty_mantissa: i64) -> BinancePriceLevel {
        BinancePriceLevel {
            price_mantissa,
            qty_mantissa,
        }
    }

    #[rstest]
    fn test_spot_market_data_mode_default_is_sbe() {
        assert_eq!(
            BinanceSpotMarketDataMode::default(),
            BinanceSpotMarketDataMode::Sbe
        );
    }

    #[rstest]
    #[case::live(BinanceEnvironment::Live, "wss://stream-sbe.binance.com")]
    #[case::testnet(BinanceEnvironment::Testnet, "wss://stream-sbe.testnet.binance.vision")]
    #[case::demo(BinanceEnvironment::Demo, "wss://demo-stream-sbe.binance.com")]
    fn test_new_sbe_client_uses_environment_url(
        #[case] environment: BinanceEnvironment,
        #[case] expected_origin: &str,
    ) {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = BinanceDataClientConfig {
            environment,
            api_key: Some("test-api-key".into()),
            api_secret: Some(
                "MC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g".into(),
            ),
            ..Default::default()
        };

        let client = BinanceSpotDataClient::new(*BINANCE_CLIENT_ID, config).unwrap();
        let debug = format!("{:?}", client.ws_client);

        assert!(
            debug.contains(&format!("url: {expected_origin:?}")),
            "unexpected client: {debug}"
        );
    }

    #[rstest]
    #[case::live(BinanceEnvironment::Live, BINANCE_SPOT_SBE_WS_URL)]
    #[case::testnet(BinanceEnvironment::Testnet, BINANCE_SPOT_SBE_WS_TESTNET_URL)]
    #[case::demo(BinanceEnvironment::Demo, BINANCE_SPOT_SBE_WS_DEMO_URL)]
    fn test_resolve_spot_sbe_ws_url_uses_environment_default(
        #[case] environment: BinanceEnvironment,
        #[case] expected: &str,
    ) {
        assert_eq!(resolve_spot_sbe_ws_url(None, environment), expected);
    }

    #[rstest]
    fn test_resolve_spot_sbe_ws_url_preserves_override() {
        let expected = "wss://example.com/ws";

        assert_eq!(
            resolve_spot_sbe_ws_url(Some(expected.to_string()), BinanceEnvironment::Testnet),
            expected
        );
    }

    #[rstest]
    fn test_resolve_spot_json_ws_url_uses_environment_default_without_override() {
        assert_eq!(
            resolve_spot_json_ws_url(None, BinanceEnvironment::Live, false),
            BINANCE_SPOT_WS_URL.to_string()
        );
    }

    #[rstest]
    fn test_resolve_spot_json_ws_url_rewrites_sbe_override_to_spot_default() {
        assert_eq!(
            resolve_spot_json_ws_url(
                Some("wss://stream-sbe.binance.com/ws".to_string()),
                BinanceEnvironment::Live,
                false,
            ),
            BINANCE_SPOT_WS_URL.to_string()
        );
    }

    #[rstest]
    fn test_resolve_spot_json_ws_url_preserves_non_sbe_override() {
        let custom = "wss://example.com/ws".to_string();
        assert_eq!(
            resolve_spot_json_ws_url(Some(custom.clone()), BinanceEnvironment::Live, false),
            custom
        );
    }

    #[rstest]
    fn test_resolve_spot_json_ws_url_uses_binance_us_default() {
        assert_eq!(
            resolve_spot_json_ws_url(None, BinanceEnvironment::Live, true),
            "wss://stream.binance.us:9443/ws"
        );
    }

    #[rstest]
    #[case::smallest(1, 5)]
    #[case::tier_one_max(100, 5)]
    #[case::tier_two_min(101, 25)]
    #[case::tier_two_max(500, 25)]
    #[case::tier_three_min(501, 50)]
    #[case::tier_three_max(1000, 50)]
    #[case::tier_four_min(1001, 250)]
    #[case::largest(5000, 250)]
    fn depth_request_weight_follows_venue_tiers(#[case] limit: u32, #[case] expected: u32) {
        assert_eq!(depth_request_weight(limit), expected);
    }

    #[rstest]
    #[case::network(BinanceSpotHttpError::NetworkError("connection reset".to_string()), true)]
    #[case::server_error(
        BinanceSpotHttpError::UnexpectedStatus {
            status: 503,
            body: String::new(),
            retry_after: None,
        },
        true
    )]
    #[case::rate_limited(
        BinanceSpotHttpError::BinanceError {
            code: -1003,
            message: "Too many requests".to_string(),
            status: 429,
            retry_after: None,
        },
        true
    )]
    #[case::retry_budget_exceeded(
        BinanceSpotHttpError::RetryBudgetExceeded("elapsed budget exhausted".to_string()),
        true
    )]
    #[case::invalid_symbol(
        BinanceSpotHttpError::BinanceError {
            code: -1121,
            message: "Invalid symbol.".to_string(),
            status: 400,
            retry_after: None,
        },
        false
    )]
    fn depth_snapshot_error_retries_transient_failures(
        #[case] error: BinanceSpotHttpError,
        #[case] retryable: bool,
    ) {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let message = format!("depth snapshot request for {instrument_id} failed: {error}");

        let classified = depth_snapshot_error(instrument_id, &error);

        let expected = if retryable {
            BinanceBookError::Retryable(message)
        } else {
            BinanceBookError::Permanent(message)
        };

        assert_eq!(classified, expected);
    }
}

#[cfg(test)]
#[path = "../../tests/integration/spot/data_client.rs"]
mod data_client_tests;
