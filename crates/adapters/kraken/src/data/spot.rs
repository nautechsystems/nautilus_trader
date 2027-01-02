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

//! Kraken Spot data client implementation.

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use anyhow::Context;
use async_trait::async_trait;
use futures_util::StreamExt;
use indexmap::IndexMap;
use nautilus_common::{
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    live::{dst::time::Instant, get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent,
        data::{
            BarsResponse, BookResponse, DataResponse, InstrumentResponse, InstrumentsResponse,
            RequestBars, RequestBookSnapshot, RequestInstrument, RequestInstruments, RequestTrades,
            SubscribeBars, SubscribeBookDeltas, SubscribeIndexPrices, SubscribeInstrument,
            SubscribeInstrumentStatus, SubscribeInstruments, SubscribeMarkPrices, SubscribeQuotes,
            SubscribeTrades, TradesResponse, UnsubscribeBars, UnsubscribeBookDeltas,
            UnsubscribeIndexPrices, UnsubscribeInstrumentStatus, UnsubscribeMarkPrices,
            UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
};
use nautilus_core::{
    AtomicMap, Params, UnixNanos,
    datetime::datetime_to_unix_nanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControlFactory,
    book::BookSequenceOutcome,
    task::{TaskGroup, TaskRef, TaskSpawner},
};
use nautilus_model::{
    data::{Bar, Data, OrderBookDeltas},
    enums::{AggregationSource, BookType},
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny, tokenized_asset::TokenizedAsset},
    types::{Price, Quantity, fixed::FIXED_PRECISION},
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    apply_instrument_definitions, held_l2_subscriptions, instrument_definition_changed,
    instrument_refresh_interval, spawn_l2_resyncs,
};
use crate::{
    book::sync::{BookSyncTracker, spawn_recovery},
    common::{
        consts::{
            KRAKEN_PAIR_DECIMALS_KEY, KRAKEN_QTY_DECIMALS_KEY, KRAKEN_VENUE,
            KRAKEN_WS_PRICE_TS_KEY, KRAKEN_WS_QTY_TS_KEY,
        },
        lookup_instrument_in_snapshot,
        parse::ensure_supported_bar_price_type,
    },
    config::KrakenDataClientConfig,
    http::{KrakenSpotHttpClient, spot::client::KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND},
    websocket::{
        error::KrakenWsError,
        spot_v2::{
            client::KrakenSpotWebSocketClient,
            level_2::{BookRequests, L2BookState, L2Depths, L2ResyncRequest, L2Subscription},
            level_3::{
                BookOrderIdHasher, KrakenL3WsMessage,
                runtime::{L3Sink, L3State, process_l3_message},
            },
            messages::{KrakenSpotWsMessage, KrakenWsInstrumentPair},
            parse::{parse_quote_tick, parse_trade_tick, parse_ws_bar},
        },
    },
};

const DEFAULT_INSTRUMENT_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

/// Kraken Spot data client.
///
/// Provides real-time market data from Kraken Spot markets through WebSocket v2.
#[allow(dead_code)]
#[derive(Debug)]
pub struct KrakenSpotDataClient {
    clock: &'static AtomicTime,
    client_id: ClientId,
    config: KrakenDataClientConfig,
    http: KrakenSpotHttpClient,
    ws: KrakenSpotWebSocketClient,
    ws_l3: Option<KrakenSpotWebSocketClient>,
    socket_factory: SocketControlFactory,
    l3_handler_task: Option<TaskRef>,
    l3_admissions: L3Admissions,
    session_established: AtomicBool,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    ws_precisions: Arc<Mutex<AHashMap<Ustr, WsPairPrecision>>>,
    bootstrap_tokenized: Arc<Mutex<AHashMap<Ustr, TokenizedAsset>>>,
    instrument_publish_lock: Arc<Mutex<()>>,
    instrument_snapshot_timeout: Duration,
    data_sender: EventSender<DataEvent>,
}

impl KrakenSpotDataClient {
    /// Creates a new [`KrakenSpotDataClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration validation or client initialization fails.
    pub fn new(client_id: ClientId, config: KrakenDataClientConfig) -> anyhow::Result<Self> {
        config.validate()?;

        let session_tasks = TaskGroup::new();
        let cancellation_token = session_tasks.cancellation_token();
        let command_tasks = TaskGroup::new();
        let socket_factory = SocketControlFactory::new(client_id, Some(*KRAKEN_VENUE));
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let max_requests_per_second = config
            .max_requests_per_second
            .unwrap_or(KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND);

        let http = match (&config.api_key, &config.api_secret) {
            (Some(api_key), Some(api_secret)) => KrakenSpotHttpClient::with_credentials(
                api_key.expose_secret().to_owned(),
                api_secret.expose_secret().to_owned(),
                config.environment,
                config.base_url.clone(),
                config.timeout_secs,
                None,
                None,
                None,
                proxy_url.clone(),
                max_requests_per_second,
            )?,
            _ => KrakenSpotHttpClient::new(
                config.environment,
                config.base_url.clone(),
                config.timeout_secs,
                None,
                None,
                None,
                proxy_url.clone(),
                max_requests_per_second,
            )?,
        };

        let ws =
            KrakenSpotWebSocketClient::new(config.clone(), cancellation_token.clone(), proxy_url)?
                .with_socket_control(socket_factory.control("kraken-spot-data-streams"));

        Ok(Self {
            clock: get_atomic_clock_realtime(),
            client_id,
            config,
            http,
            ws,
            ws_l3: None,
            socket_factory,
            l3_handler_task: None,
            l3_admissions: L3Admissions::default(),
            session_established: AtomicBool::new(false),
            cancellation_token,
            session_tasks,
            command_tasks,
            instruments: Arc::new(AtomicMap::new()),
            ws_precisions: Arc::new(Mutex::new(AHashMap::new())),
            bootstrap_tokenized: Arc::new(Mutex::new(AHashMap::new())),
            instrument_publish_lock: Arc::new(Mutex::new(())),
            instrument_snapshot_timeout: DEFAULT_INSTRUMENT_SNAPSHOT_TIMEOUT,
            data_sender: get_data_event_sender(),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_instrument_snapshot_timeout(&mut self, timeout: Duration) {
        self.instrument_snapshot_timeout = timeout;
    }

    /// Returns the cached instruments.
    #[must_use]
    pub fn instruments(&self) -> Vec<InstrumentAny> {
        self.instruments.load().values().cloned().collect()
    }

    /// Returns a cached instrument by ID.
    #[must_use]
    pub fn get_instrument(&self, instrument_id: &InstrumentId) -> Option<InstrumentAny> {
        self.instruments.load().get(instrument_id).cloned()
    }

    fn spawn_instrument_refresh(&self) -> anyhow::Result<()> {
        let http = self.http.clone();
        let sender = self.data_sender.clone();
        let cache = self.instruments.clone();
        let ws_precisions = self.ws_precisions.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let cancel = self.cancellation_token.clone();

        self.session_tasks.spawn(async move {
            let mut interval = instrument_refresh_interval();

            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {}
                }

                let Some(result) = cancel
                    .run_until_cancelled(Box::pin(http.fetch_instruments(None)))
                    .await
                else {
                    break;
                };

                let _publish_guard = instrument_publish_lock.lock();

                if cancel.is_cancelled() {
                    break;
                }

                match result {
                    Ok(mut snapshot) => {
                        apply_ws_precisions(&mut snapshot.instruments, &ws_precisions);
                        apply_instrument_definitions(
                            |accepted| http.cache_instrument_snapshot(&snapshot, accepted),
                            &cache,
                            &sender,
                            &snapshot.instruments,
                            false,
                        );
                    }
                    Err(e) => log::warn!("Failed to refresh Kraken Spot instruments: {e}"),
                }
            }
        })?;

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
            log::warn!("Skipping Kraken Spot {context} after shutdown began: {e}");
        }
    }

    fn spawn_command<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if let Err(e) = self.command_tasks.spawn(future) {
            log::warn!("Skipping Kraken Spot data command after shutdown began: {e}");
        }
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, command_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.command_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
        );
        self.l3_admissions.lock().clear();
        session_result.context("failed to finish Kraken Spot data session tasks")?;
        command_result.context("failed to finish Kraken Spot data command tasks")?;
        Ok(())
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.command_tasks.is_open() {
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
            self.ws
                .close()
                .await
                .context("failed to close prior Kraken Spot WebSocket")?;

            if let Some(ws_l3) = self.ws_l3.as_mut() {
                ws_l3
                    .close()
                    .await
                    .context("failed to close prior Kraken Spot L3 WebSocket")?;
                self.ws_l3 = None;
                self.l3_handler_task = None;
            }

            self.finish_tasks().await?;
            self.session_tasks
                .start_generation()
                .context("failed to start Kraken Spot data session task generation")?;
            self.command_tasks
                .start_generation()
                .context("failed to start Kraken Spot data command task generation")?;
            self.cancellation_token = self.session_tasks.cancellation_token();
            self.ws = KrakenSpotWebSocketClient::new(
                self.config.clone(),
                self.cancellation_token.clone(),
                self.config
                    .proxy_url
                    .as_ref()
                    .map(|value| value.expose_secret().to_owned()),
            )?
            .with_socket_control(self.socket_factory.control("kraken-spot-data-streams"));
        }

        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        let ws_result = self.ws.close().await;

        let ws_l3_result = if let Some(ws_l3) = self.ws_l3.as_mut() {
            ws_l3.close().await
        } else {
            Ok(())
        };

        if ws_l3_result.is_ok() {
            self.ws_l3 = None;
            self.l3_handler_task = None;
        }

        let tasks_result = self.finish_tasks().await;
        self.bootstrap_tokenized.lock().clear();
        self.ws_precisions.lock().clear();
        self.session_established.store(false, Ordering::Release);
        tasks_result?;
        ws_result?;
        Ok(ws_l3_result?)
    }

    fn subscribe_l3_book(&mut self, cmd: &SubscribeBookDeltas) -> anyhow::Result<()> {
        let instrument_id = cmd.single_instrument_id()?;
        let symbol_ustr = instrument_id.symbol.inner();
        let depth = cmd.depth.map_or(1000, |d| d.get() as u32);

        if !matches!(depth, 10 | 100 | 1000) {
            anyhow::bail!("Invalid L3 depth {depth} for Kraken Spot, valid values: 10, 100, 1000");
        }

        if !self.config.has_api_credentials() {
            anyhow::bail!(
                "L3 order book requires API credentials; configure api_key and api_secret"
            );
        }

        let handler_finished = self
            .l3_handler_task
            .as_ref()
            .is_none_or(TaskRef::is_finished);

        if self.ws_l3.is_none() {
            let ws_l3 = KrakenSpotWebSocketClient::l3(
                self.config.clone(),
                self.cancellation_token.clone(),
                self.config
                    .proxy_url
                    .as_ref()
                    .map(|value| value.expose_secret().to_owned()),
            )?
            .with_socket_control(self.socket_factory.control("kraken-spot-l3-data-streams"));

            self.l3_handler_task = self.spawn_l3_handler_task(ws_l3.clone(), false);
            self.ws_l3 = Some(ws_l3);
        } else if handler_finished && let Some(ws_l3) = self.ws_l3.as_ref() {
            let ws_l3 = ws_l3.clone();
            self.l3_handler_task = self.spawn_l3_handler_task(ws_l3, true);
        }

        let ws_l3 = self
            .ws_l3
            .as_ref()
            .expect("ws_l3 initialized above")
            .clone();

        let cancellation = Arc::new(CancellationToken::new());
        let (admitted, admission) = tokio::sync::oneshot::channel();
        self.l3_admissions
            .lock()
            .entry(instrument_id)
            .or_default()
            .push(L3Admission {
                cancellation: cancellation.clone(),
                admitted: admission,
            });

        let admissions = self.l3_admissions.clone();
        let task_cancellation = cancellation.clone();

        let task = async move {
            let result =
                Self::finish_l3_subscribe(&ws_l3, symbol_ustr, depth, &task_cancellation).await;
            remove_l3_admission(&admissions, instrument_id, &task_cancellation);
            let _ = admitted.send(matches!(&result, Ok(true)));

            if let Err(e) = result {
                log::error!("subscribe L3 book: {e:#}");
            }
        };

        if let Err(e) = self.command_tasks.spawn(task) {
            remove_l3_admission(&self.l3_admissions, instrument_id, &cancellation);
            return Err(anyhow::Error::new(e));
        }

        Ok(())
    }

    async fn finish_l3_subscribe(
        ws_l3: &KrakenSpotWebSocketClient,
        symbol: Ustr,
        depth: u32,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<bool> {
        let ready = async {
            ws_l3
                .wait_until_active(10.0)
                .await
                .context("L3 WebSocket failed to become active")?;
            ws_l3
                .wait_until_authenticated(10.0)
                .await
                .context("L3 WebSocket failed to authenticate")
        };

        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Ok(false),
            result = ready => result?,
        }

        ws_l3
            .subscribe_book_l3_guarded(symbol, depth, Some(cancellation))
            .await
            .map_err(anyhow::Error::new)
    }

    fn spawn_l3_handler_task(
        &self,
        handler_client: KrakenSpotWebSocketClient,
        restart: bool,
    ) -> Option<TaskRef> {
        let data_sender = self.data_sender.clone();
        let instruments = self.instruments.clone();
        let cancellation_token = self.cancellation_token.clone();
        let clock = self.clock;
        let timeout = Duration::from_secs(self.config.book_snapshot_timeout_secs);

        let session_spawner = match self.session_tasks.spawner() {
            Ok(spawner) => spawner,
            Err(e) => {
                log::warn!("Skipping Kraken L3 handler after shutdown began: {e}");
                return None;
            }
        };

        let future = async move {
            let mut handler_client = handler_client;
            if restart && let Err(e) = handler_client.close().await {
                log::error!("Failed to close prior L3 WebSocket generation: {e}");
                return;
            }

            if let Err(e) = handler_client.connect().await {
                log::error!("L3 WebSocket connect failed: {e}");
                return;
            }

            if let Err(e) = handler_client.wait_until_active(10.0).await {
                log::error!("L3 WebSocket failed to become active: {e}");
                return;
            }

            if let Err(e) = handler_client.authenticate().await {
                log::error!("L3 WebSocket authentication failed: {e}");
                return;
            }

            let stream = match handler_client.stream() {
                Ok(s) => s,
                Err(e) => {
                    log::error!("L3 stream() failed: {e}");
                    return;
                }
            };

            tokio::pin!(stream);

            let mut books = L3Books::new(
                handler_client.l3_depths_handle(),
                handler_client.l3_subscriptions(),
                handler_client.book_requests_handle(),
                timeout,
                handler_client.validate_l3_checksum(),
            );

            let mut watchdog = tokio::time::interval(Duration::from_millis(100));
            watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                tokio::select! {
                    () = cancellation_token.cancelled() => break,
                    _ = watchdog.tick() => {
                        for (id, symbol, sub) in books.expired(&instruments, Instant::now()) {
                            Self::spawn_l3_resync(&mut books.sync, id, symbol, sub, &handler_client, &session_spawner, timeout);
                        }
                    }
                    msg = stream.next() => {
                        let Some(msg) = msg else { break };
                        if let Some((id, symbol, sub)) = books.process(
                            msg, &instruments, &data_sender, Instant::now(), clock.get_time_ns(),
                        ) {
                            Self::spawn_l3_resync(&mut books.sync, id, symbol, sub, &handler_client, &session_spawner, timeout);
                        }
                    }
                }
            }
        };

        match self
            .session_tasks
            .spawn_named("kraken-spot-l3-handler", future)
        {
            Ok(task) => Some(task),
            Err(e) => {
                log::warn!("Skipping Kraken L3 handler after shutdown began: {e}");
                None
            }
        }
    }

    fn spawn_l3_resync(
        books: &mut BookSyncTracker,
        id: InstrumentId,
        symbol: Ustr,
        subscription: L2Subscription,
        ws_client: &KrakenSpotWebSocketClient,
        spawner: &TaskSpawner,
        timeout: Duration,
    ) {
        let Some(recovery) = books.get_mut(id).and_then(|book| book.claim()) else {
            return;
        };

        ws_client
            .l3_subscriptions()
            .register_recovery(symbol, subscription.generation, &recovery);
        let ws_client = ws_client.clone();
        spawn_recovery(
            spawner,
            recovery,
            id,
            timeout,
            Duration::ZERO,
            move |cancel, _| {
                let ws_client = ws_client.clone();
                async move {
                    ws_client
                        .recover_l3_book(symbol, subscription.generation, cancel)
                        .await
                }
            },
        );
    }

    fn spawn_message_handler(
        &mut self,
        initial_instrument_snapshot_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> anyhow::Result<()> {
        let stream = self.ws.stream().map_err(|e| anyhow::anyhow!("{e}"))?;
        let data_sender = self.data_sender.clone();
        let http = self.http.clone();
        let instruments = self.instruments.clone();
        let ws_precisions = self.ws_precisions.clone();
        let bootstrap_tokenized = self.bootstrap_tokenized.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let instrument_req_id = self.ws.instrument_req_id_handle();
        let initial_instrument_snapshot_tx = Arc::new(Mutex::new(initial_instrument_snapshot_tx));
        let book_sequence = Arc::new(AtomicU64::new(0));
        let ohlc_buffer: OhlcBuffer = Arc::new(Mutex::new(AHashMap::new()));
        let l2_depths = self.ws.l2_depths_handle();
        let book_requests = self.ws.book_requests_handle();
        let validate_l2_checksum = self.ws.validate_l2_checksum();
        let ws_client = self.ws.clone();
        let snapshot_timeout = Duration::from_secs(self.config.book_snapshot_timeout_secs);
        let session_spawner = self
            .session_tasks
            .spawner()
            .context("failed to acquire a task spawner for Kraken Spot L2 resync")?;
        let cancellation_token = self.cancellation_token.clone();
        let clock = self.clock;

        let future = async move {
            tokio::pin!(stream);
            let mut l2_books =
                L2BookState::new(validate_l2_checksum).with_snapshot_timeout(snapshot_timeout);
            let mut watchdog = tokio::time::interval(Duration::from_millis(100));
            watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                if cancellation_token.is_cancelled() {
                    log::debug!("Spot message handler cancelled");
                    Self::flush_ohlc_buffer(&ohlc_buffer, &data_sender);
                    break;
                }

                let context = SpotMessageContext {
                    sender: &data_sender,
                    http: Some(&http),
                    instruments: &instruments,
                    ws_precisions: &ws_precisions,
                    bootstrap_tokenized: &bootstrap_tokenized,
                    instrument_publish_lock: &instrument_publish_lock,
                    instrument_req_id: &instrument_req_id,
                    initial_instrument_snapshot_tx: &initial_instrument_snapshot_tx,
                    cancellation_token: &cancellation_token,
                    book_sequence: &book_sequence,
                    l2_depths: &l2_depths,
                    book_requests: &book_requests,
                    ohlc_buffer: &ohlc_buffer,
                    clock,
                };

                tokio::select! {
                    () = cancellation_token.cancelled() => {
                        log::debug!("Spot message handler cancelled");
                        Self::flush_ohlc_buffer(&ohlc_buffer, &data_sender);
                        break;
                    }
                    msg = stream.next() => {
                        if cancellation_token.is_cancelled() {
                            log::debug!("Spot message handler cancelled");
                            Self::flush_ohlc_buffer(&ohlc_buffer, &data_sender);
                            break;
                        }

                        match msg {
                            Some(ws_msg) => {
                                let resyncs =
                                    Self::handle_ws_message(ws_msg, &context, &mut l2_books);

                                spawn_l2_resyncs(&session_spawner, &ws_client, &mut l2_books, snapshot_timeout, snapshot_timeout, resyncs);
                            }
                            None => {
                                log::debug!("Spot WebSocket stream ended");
                                Self::flush_ohlc_buffer(&ohlc_buffer, &data_sender);
                                break;
                            }
                        }
                    }
                    _ = watchdog.tick() => {
                        if cancellation_token.is_cancelled() {
                            log::debug!("Spot message handler cancelled");
                            Self::flush_ohlc_buffer(&ohlc_buffer, &data_sender);
                            break;
                        }

                        let resyncs = Self::check_l2_snapshots(&context, &mut l2_books);
                        spawn_l2_resyncs(&session_spawner, &ws_client, &mut l2_books, snapshot_timeout, snapshot_timeout, resyncs);
                    }
                }
            }
        };

        self.session_tasks
            .spawn(future)
            .context("failed to register Kraken Spot message handler")
    }

    async fn await_initial_instrument_snapshot(
        &self,
        rx: tokio::sync::oneshot::Receiver<Result<(), String>>,
    ) -> anyhow::Result<()> {
        tokio::select! {
            biased;
            () = self.cancellation_token.cancelled() => {
                anyhow::bail!(
                    "Kraken Spot data connect cancelled while waiting for initial instrument snapshot"
                );
            }
            result = tokio::time::timeout(self.instrument_snapshot_timeout, rx) => {
                match result {
                    Ok(Ok(Ok(()))) => Ok(()),
                    Ok(Ok(Err(reason))) => {
                        // Treat instrument-channel rejection as non-fatal for regular Spot pairs,
                        // matching fetch_instruments() handling of tokenized_asset REST failures.
                        log::warn!(
                            "Kraken rejected spot instrument subscription ({reason}); \
                             proceeding with REST tokenized asset precisions"
                        );
                        Ok(())
                    }
                    Ok(Err(_)) => {
                        anyhow::bail!(
                            "Spot WebSocket stream ended before initial instrument snapshot arrived"
                        );
                    }
                    Err(_) => {
                        // Non-fatal fallback so regular Spot pairs remain connectable if Kraken's
                        // instrument channel is slow; the subscription stays active so a late
                        // snapshot still updates cached tokenized assets.
                        log::warn!(
                            "Timed out after {:?} waiting for Kraken Spot instrument snapshot; \
                             proceeding with REST tokenized asset precisions",
                            self.instrument_snapshot_timeout
                        );
                        Ok(())
                    }
                }
            }
        }
    }

    fn check_l2_snapshots(
        context: &SpotMessageContext,
        l2_books: &mut L2BookState,
    ) -> Vec<L2ResyncRequest> {
        let now = Instant::now();
        let held = held_l2_subscriptions(context.l2_depths, context.instruments);
        l2_books.overdue_snapshots(now, &held)
    }

    fn flush_ohlc_buffer(ohlc_buffer: &OhlcBuffer, sender: &EventSender<DataEvent>) {
        let mut buffer = ohlc_buffer.lock();
        let bars: Vec<Bar> = buffer.drain().map(|(_, (bar, _))| bar).collect();
        for bar in bars {
            if let Err(e) = sender.send(DataEvent::Data(Data::Bar(bar))) {
                log::error!("Failed to send buffered bar: {e}");
            }
        }
    }

    fn handle_ws_message(
        msg: KrakenSpotWsMessage,
        context: &SpotMessageContext,
        l2_books: &mut L2BookState,
    ) -> Vec<L2ResyncRequest> {
        let mut resyncs = Vec::new();
        let ts_init = context.clock.get_time_ns();

        match msg {
            KrakenSpotWsMessage::Ticker(tickers) => {
                let instruments = context.instruments.load();

                for ticker in &tickers {
                    let Some(instrument) =
                        lookup_instrument_in_snapshot(&instruments, ticker.symbol.as_str())
                    else {
                        log::warn!("No instrument for symbol: {}", ticker.symbol);
                        continue;
                    };

                    match parse_quote_tick(ticker, instrument, ts_init) {
                        Ok(quote) => {
                            if let Err(e) = context.sender.send(DataEvent::Data(Data::Quote(quote)))
                            {
                                log::error!("Failed to send quote: {e}");
                            }
                        }
                        Err(e) => log::error!("Failed to parse quote tick: {e}"),
                    }
                }
            }
            KrakenSpotWsMessage::Trade(trades) => {
                let instruments = context.instruments.load();

                for trade in &trades {
                    let Some(instrument) =
                        lookup_instrument_in_snapshot(&instruments, trade.symbol.as_str())
                    else {
                        log::warn!("No instrument for symbol: {}", trade.symbol);
                        continue;
                    };

                    match parse_trade_tick(trade, instrument, ts_init) {
                        Ok(tick) => {
                            if let Err(e) = context.sender.send(DataEvent::Data(Data::Trade(tick)))
                            {
                                log::error!("Failed to send trade: {e}");
                            }
                        }
                        Err(e) => log::error!("Failed to parse trade tick: {e}"),
                    }
                }
            }
            KrakenSpotWsMessage::Book { data, is_snapshot } => {
                let instruments = context.instruments.load();

                for book in &data {
                    let Some(instrument) =
                        lookup_instrument_in_snapshot(&instruments, book.symbol.as_str())
                    else {
                        log::warn!("No instrument for symbol: {}", book.symbol);
                        continue;
                    };

                    let sequence = context.book_sequence.load(Ordering::Relaxed);

                    match l2_books.process_book(
                        book,
                        instrument,
                        sequence,
                        is_snapshot,
                        context.l2_depths,
                        ts_init,
                    ) {
                        Ok(outcome) => {
                            if let Some(batch) = outcome.deltas {
                                Self::publish_l2_book(context, book.symbol.as_str(), batch);
                            }

                            // Keep the latest recovery request for each instrument in the message
                            if let Some(request) = outcome.resync {
                                match resyncs.iter_mut().find(|r: &&mut L2ResyncRequest| {
                                    r.instrument_id == request.instrument_id
                                }) {
                                    Some(existing) => *existing = request,
                                    None => resyncs.push(request),
                                }
                            }
                        }
                        Err(e) => log::error!("Failed to parse book deltas: {e}"),
                    }
                }
            }
            KrakenSpotWsMessage::Ohlc(ohlc_data) => {
                let mut buffer = context.ohlc_buffer.lock();

                let instruments = context.instruments.load();

                for ohlc in &ohlc_data {
                    let Some(instrument) =
                        lookup_instrument_in_snapshot(&instruments, ohlc.symbol.as_str())
                    else {
                        log::warn!("No instrument for symbol: {}", ohlc.symbol);
                        continue;
                    };

                    match parse_ws_bar(ohlc, instrument, ts_init) {
                        Ok(new_bar) => {
                            let key: (Ustr, u32) = (ohlc.symbol, ohlc.interval);
                            let new_interval_begin = UnixNanos::from(
                                u64::try_from(ohlc.interval_begin.as_nanosecond()).unwrap_or(0),
                            );

                            if let Some((buffered_bar, buffered_begin)) = buffer.get(&key)
                                && new_interval_begin != *buffered_begin
                                && let Err(e) = context
                                    .sender
                                    .send(DataEvent::Data(Data::Bar(*buffered_bar)))
                            {
                                log::error!("Failed to send bar: {e}");
                            }

                            buffer.insert(key, (new_bar, new_interval_begin));
                        }
                        Err(e) => log::error!("Failed to parse bar: {e}"),
                    }
                }
            }
            KrakenSpotWsMessage::Instrument { pairs, is_snapshot } => {
                resyncs.extend(Self::handle_instrument_pairs(
                    context,
                    l2_books,
                    &pairs,
                    is_snapshot,
                    ts_init,
                ));
            }
            KrakenSpotWsMessage::Execution { .. } => {}
            KrakenSpotWsMessage::OrderResponse(_) => {}
            KrakenSpotWsMessage::L3Snapshot(_) => {}
            KrakenSpotWsMessage::L3Update(_) => {}
            KrakenSpotWsMessage::DerivativesTicker(_) => {}
            KrakenSpotWsMessage::SubscriptionAck {
                req_id,
                symbol,
                success,
                error,
            } => {
                // Only a `book` subscribe is on record, and only its first answer: any other
                // answer, a second one to the same id and a failed unsubscribe the venue reports
                // under the subscribe method all match nothing and are left to their log line.
                let request = req_id.and_then(|req_id| {
                    let request = context.book_requests.lock().remove(&req_id);
                    request.map(|request| (req_id, request.symbol))
                });

                match request {
                    Some((req_id, request)) if success => {
                        Self::handle_book_confirmation(context, l2_books, req_id, request);
                    }
                    Some((req_id, request)) => {
                        resyncs.extend(Self::handle_book_rejection(
                            context,
                            l2_books,
                            req_id,
                            request,
                            symbol,
                            error.as_deref(),
                        ));
                    }
                    None => {
                        if !success
                            && req_id.is_some_and(|id| {
                                id != 0 && id == context.instrument_req_id.load(Ordering::Acquire)
                            })
                            && let Some(tx) = context.initial_instrument_snapshot_tx.lock().take()
                        {
                            let _ = tx
                                .send(Err(error.unwrap_or_else(|| "no reason given".to_string())));
                        }
                    }
                }
            }
            KrakenSpotWsMessage::Reconnected => {
                l2_books.reset_after_reconnect(Instant::now());
                log::info!("Spot WebSocket reconnected");
            }
        }

        resyncs
    }

    fn handle_instrument_pairs(
        context: &SpotMessageContext,
        l2_books: &mut L2BookState,
        pairs: &[KrakenWsInstrumentPair],
        is_snapshot: bool,
        ts_init: UnixNanos,
    ) -> Vec<L2ResyncRequest> {
        let mut resyncs = Vec::new();
        let _publish_guard = context.instrument_publish_lock.lock();

        if context.cancellation_token.is_cancelled() {
            return resyncs;
        }

        let current = context.instruments.load();
        let bootstrap_tokenized = context.bootstrap_tokenized.lock();
        let mut ws_precisions = context.ws_precisions.lock();
        let mut updated = Vec::new();
        let now = Instant::now();

        for pair in pairs {
            let previous = lookup_instrument_in_snapshot(&current, pair.symbol.as_str());
            let (base_asset, is_published) =
                if let Some(asset) = bootstrap_tokenized.get(&pair.symbol) {
                    (asset, false)
                } else {
                    match previous {
                        Some(InstrumentAny::TokenizedAsset(asset)) => (asset, true),
                        _ => continue,
                    }
                };

            let existing = ws_precisions.get(&pair.symbol).copied().unwrap_or_default();
            let candidate = match merge_ws_precision(existing, pair, ts_init) {
                Ok(candidate) => candidate,
                Err(reason) => {
                    log::warn!(
                        "Ignoring invalid Kraken WS precision for {}: {reason}",
                        pair.symbol
                    );
                    continue;
                }
            };

            let mut asset = base_asset.clone();
            match apply_tokenized_precision(&mut asset, candidate) {
                Ok(changed) => {
                    ws_precisions.insert(pair.symbol, candidate);

                    if is_published
                        && changed
                        && let Some(previous) = previous
                    {
                        // Preserve the REST snapshot's ts_init so an overlapping REST refresh
                        // carrying a changed order tick is not rejected as stale.
                        asset.ts_init = previous.ts_init();
                        asset.ts_event = ts_init.max(previous.ts_event());
                        let next = InstrumentAny::TokenizedAsset(asset);

                        if instrument_definition_changed(previous, &next) {
                            if let Some(subscription) =
                                context.l2_depths.subscription(pair.symbol.as_str())
                                && let Some(resync) = l2_books.resync_if_active(
                                    next.id(),
                                    subscription,
                                    now,
                                    "tokenized instrument precision updated",
                                )
                            {
                                resyncs.push(resync);
                            }

                            updated.push(next);
                        }
                    }
                }
                Err(e) => log::warn!(
                    "Ignoring invalid Kraken WS precision for {}: {e}",
                    pair.symbol
                ),
            }
        }

        drop(ws_precisions);
        drop(bootstrap_tokenized);

        // Signal connect() once the initial snapshot's validated ws_precisions are committed.
        // Keep bootstrap_tokenized populated until connect() publishes under instrument_publish_lock
        // so frames arriving just after timeout or right after the initial snapshot are not lost.
        if is_snapshot && let Some(tx) = context.initial_instrument_snapshot_tx.lock().take() {
            let _ = tx.send(Ok(()));
        }

        if updated.is_empty() {
            return resyncs;
        }

        context.instruments.rcu(|map| {
            for instrument in &updated {
                map.insert(instrument.id(), instrument.clone());
            }
        });

        if let Some(http) = context.http {
            http.cache_instruments(&updated);
        }

        Self::rescale_ohlc_buffer_for_instruments(context.ohlc_buffer, &updated);

        for instrument in &updated {
            if let Err(e) = context
                .sender
                .send(DataEvent::Data(instrument.clone().into()))
            {
                log::error!("Failed to send updated tokenized instrument: {e}");
            }
        }

        resyncs
    }

    fn rescale_ohlc_buffer_for_instruments(ohlc_buffer: &OhlcBuffer, updated: &[InstrumentAny]) {
        let mut buffer = ohlc_buffer.lock();
        if buffer.is_empty() {
            return;
        }

        let by_id: AHashMap<InstrumentId, &InstrumentAny> = updated
            .iter()
            .map(|instrument| (instrument.id(), instrument))
            .collect();

        buffer.retain(|_, (bar, _)| {
            let Some(instrument) = by_id.get(&bar.bar_type.instrument_id()) else {
                return true;
            };

            let price_precision = instrument.price_precision();
            let size_precision = instrument.size_precision();

            if bar.open.precision == price_precision && bar.volume.precision == size_precision {
                return true;
            }

            let rescaled = (|| -> anyhow::Result<Bar> {
                let open = rescale_price_exact(bar.open, price_precision)?;
                let high = rescale_price_exact(bar.high, price_precision)?;
                let low = rescale_price_exact(bar.low, price_precision)?;
                let close = rescale_price_exact(bar.close, price_precision)?;
                let volume = rescale_quantity_exact(bar.volume, size_precision)?;
                Bar::new_checked(
                    bar.bar_type,
                    open,
                    high,
                    low,
                    close,
                    volume,
                    bar.ts_event,
                    bar.ts_init,
                )
            })();

            match rescaled {
                Ok(updated_bar) => {
                    *bar = updated_bar;
                    true
                }
                Err(e) => {
                    log::warn!(
                        "Dropping buffered bar for {} after precision update: {e}",
                        bar.bar_type.instrument_id()
                    );
                    false
                }
            }
        });
    }

    fn publish_l2_book(
        context: &SpotMessageContext<'_>,
        symbol: &str,
        (deltas, next_sequence, subscription): (OrderBookDeltas, u64, L2Subscription),
    ) {
        let error = context
            .l2_depths
            .with_current_request(symbol, subscription.latest_request, |_| {
                context
                    .book_sequence
                    .store(next_sequence, Ordering::Relaxed);
                context
                    .sender
                    .send(DataEvent::Data(Data::BookDeltas(Box::new(deltas))))
                    .err()
                    .map(|e| e.to_string())
            })
            .flatten();

        if let Some(e) = error {
            log::error!("Failed to send deltas: {e}");
        }
    }

    fn handle_book_confirmation(
        context: &SpotMessageContext,
        l2_books: &mut L2BookState,
        req_id: u64,
        request_symbol: Ustr,
    ) {
        let Some(subscription) = context.l2_depths.confirm_recovery(request_symbol, req_id) else {
            return;
        };

        let instruments = context.instruments.load();

        if let Some(instrument) =
            lookup_instrument_in_snapshot(&instruments, request_symbol.as_str())
        {
            l2_books.start_stream(instrument.id(), subscription, Instant::now());
        }
    }

    fn handle_book_rejection(
        context: &SpotMessageContext,
        l2_books: &mut L2BookState,
        req_id: u64,
        request_symbol: Ustr,
        symbol: Option<Ustr>,
        error: Option<&str>,
    ) -> Option<L2ResyncRequest> {
        let instruments = context.instruments.load();
        let instrument = lookup_instrument_in_snapshot(&instruments, request_symbol.as_str())?;
        let symbol = symbol.unwrap_or(request_symbol);
        let reason = error.unwrap_or("no reason given");
        context
            .l2_depths
            .with_current_request(request_symbol.as_str(), req_id, |subscription| {
                log::warn!("Kraken rejected the L2 book subscription for {symbol}: {reason}");
                l2_books.reject_subscription(instrument.id(), subscription, Instant::now(), reason)
            })
            .flatten()
    }
}

#[async_trait(?Send)]
impl DataClient for KrakenSpotDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(*KRAKEN_VENUE)
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Starting Spot data client: client_id={}, environment={:?}",
            self.client_id,
            self.config.environment
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!("Stopping Spot data client: {}", self.client_id);
        let _publish_guard = self.instrument_publish_lock.lock();
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.ws.begin_shutdown();
        self.session_established.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::info!("Resetting Spot data client: {}", self.client_id);
        let _publish_guard = self.instrument_publish_lock.lock();
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.ws.begin_shutdown();
        self.session_established.store(false, Ordering::Relaxed);

        self.instruments.store(ahash::AHashMap::new());
        self.ws_precisions.lock().clear();
        self.bootstrap_tokenized.lock().clear();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing Spot data client: {}", self.client_id);
        self.stop()
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::SeqCst)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_connected() && self.session_tasks.is_open() && self.command_tasks.is_open() {
            return Ok(());
        }

        self.prepare_task_groups().await?;
        self.ws_precisions.lock().clear();
        self.bootstrap_tokenized.lock().clear();

        let mut snapshot = self
            .http
            .fetch_instruments(None)
            .await
            .context("Failed to load spot instruments")?;

        let bootstrap_tokenized: AHashMap<Ustr, TokenizedAsset> = snapshot
            .instruments
            .iter()
            .filter_map(|instrument| match instrument {
                InstrumentAny::TokenizedAsset(asset) => {
                    Some((asset.id.symbol.inner(), asset.clone()))
                }
                _ => None,
            })
            .collect();
        let has_tokenized = !bootstrap_tokenized.is_empty();
        *self.bootstrap_tokenized.lock() = bootstrap_tokenized;

        let session_result = async {
            self.ws
                .connect()
                .await
                .context("Failed to connect spot WebSocket")?;
            self.ws
                .wait_until_active(10.0)
                .await
                .context("Spot WebSocket failed to become active")?;

            let initial_snapshot_rx = if has_tokenized {
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.spawn_message_handler(Some(tx))?;
                Some(rx)
            } else {
                self.spawn_message_handler(None)?;
                None
            };

            if let Some(rx) = initial_snapshot_rx {
                self.ws
                    .subscribe_instruments()
                    .await
                    .context("Failed to subscribe to spot instrument channel")?;
                self.await_initial_instrument_snapshot(rx).await?;

                if !self.ws.is_active() {
                    anyhow::bail!(
                        "Spot WebSocket is no longer active after waiting for instrument snapshot"
                    );
                }
            }

            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Kraken Spot data startup teardown failed: {teardown_error}"
                )));
            }

            return Err(e);
        }

        {
            let _publish_guard = self.instrument_publish_lock.lock();
            apply_ws_precisions(&mut snapshot.instruments, &self.ws_precisions);
            apply_instrument_definitions(
                |accepted| self.http.cache_instrument_snapshot(&snapshot, accepted),
                &self.instruments,
                &self.data_sender,
                &snapshot.instruments,
                true,
            );
            self.bootstrap_tokenized.lock().clear();
        }

        if let Err(e) = self.spawn_instrument_refresh() {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Kraken Spot data startup teardown failed: {teardown_error}"
                )));
            }

            return Err(e);
        }

        self.session_established.store(true, Ordering::Release);
        log::info!("Connected: client_id={}, product_type=Spot", self.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.teardown_partial_connect().await?;
        self.session_established.store(false, Ordering::Relaxed);

        log::info!("Disconnected: client_id={}", self.client_id);
        Ok(())
    }

    fn subscribe_instruments(&mut self, _cmd: SubscribeInstruments) -> anyhow::Result<()> {
        log::debug!("subscribe_instruments: Kraken Spot instruments refresh periodically");
        Ok(())
    }

    fn subscribe_instrument(&mut self, _cmd: SubscribeInstrument) -> anyhow::Result<()> {
        log::debug!("subscribe_instrument: Kraken Spot instruments refresh periodically");
        Ok(())
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            let depth = cmd.depth;

            match cmd.book_type {
                BookType::L2_MBP => {}
                BookType::L3_MBO => return self.subscribe_l3_book(&cmd),
                other => {
                    log::warn!("Unsupported BookType {other:?} for Kraken Spot, skipping");
                    return Ok(());
                }
            }

            if let Some(d) = depth {
                let d_val = d.get();

                if !matches!(d_val, 10 | 25 | 100 | 500 | 1000) {
                    log::warn!(
                        "Invalid depth {d_val} for Kraken Spot, valid: 10, 25, 100, 500, 1000"
                    );
                    return Ok(());
                }
            }

            let ws = self.ws.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_book(instrument_id, depth.map(|d| d.get() as u32))
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
                "subscribe book",
            );

            Ok(())
        })
    }

    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.ws.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_quotes(instrument_id)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
                "subscribe quotes",
            );

            Ok(())
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.ws.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_trades(instrument_id)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
                "subscribe trades",
            );

            Ok(())
        })
    }

    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::warn!("Mark price subscription not supported for Spot instrument {instrument_id}");
            Ok(())
        })
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::warn!(
                "Index price subscription not supported for Spot instrument {instrument_id}"
            );
            Ok(())
        })
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            ensure_supported_bar_price_type(bar_type)?;

            if bar_type.aggregation_source() != AggregationSource::External {
                log::warn!("Cannot subscribe to {bar_type} bars: only EXTERNAL bars supported");
                return Ok(());
            }

            if !bar_type.spec().is_time_aggregated() {
                log::warn!("Cannot subscribe to {bar_type} bars: only time-based bars supported");
                return Ok(());
            }

            let ws = self.ws.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_bars(bar_type)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
                "subscribe bars",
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
                "subscribe_instrument_status: {instrument_id} (status changes detected via periodic instrument polling)",
            );
            Ok(())
        })
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let admission = self
                .l3_admissions
                .lock()
                .get_mut(&instrument_id)
                .and_then(Vec::pop);

            if let Some(ws_l3) = self
                .ws_l3
                .as_ref()
                .filter(|ws| {
                    admission.is_some()
                        || ws.subscriptions_contains(&format!("level3:{}", instrument_id.symbol))
                })
                .cloned()
            {
                if let Some(admission) = &admission {
                    admission.cancellation.cancel();
                }

                self.spawn_ws(
                    async move {
                        if let Some(admission) = admission
                            && !admission.admitted.await.unwrap_or(false)
                        {
                            return Ok(());
                        }

                        ws_l3
                            .unsubscribe_book_l3(instrument_id.symbol.inner())
                            .await
                            .map_err(anyhow::Error::new)
                    },
                    "unsubscribe l3 book",
                );

                return Ok(());
            }

            let ws = self.ws.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_book(instrument_id)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
                "unsubscribe book",
            );

            Ok(())
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.ws.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_quotes(instrument_id)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
                "unsubscribe quotes",
            );

            Ok(())
        })
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.ws.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_trades(instrument_id)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
                "unsubscribe trades",
            );

            Ok(())
        })
    }

    fn unsubscribe_mark_prices(&mut self, _cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        Ok(())
    }

    fn unsubscribe_index_prices(&mut self, _cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        Ok(())
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            let ws = self.ws.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_bars(bar_type)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
                "unsubscribe bars",
            );

            Ok(())
        })
    }

    fn unsubscribe_instrument_status(
        &mut self,
        _cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        let http = self.http.clone();
        let sender = self.data_sender.clone();
        let instruments_cache = self.instruments.clone();
        let ws_precisions = self.ws_precisions.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let cancel = self.command_tasks.cancellation_token();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let venue = *KRAKEN_VENUE;
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let params = request.params;
        let clock = self.clock;

        self.spawn_command(async move {
            let Some(result) = cancel
                .run_until_cancelled(Box::pin(http.fetch_instruments(None)))
                .await
            else {
                return;
            };

            match result {
                Ok(mut snapshot) => {
                    let _publish_guard = instrument_publish_lock.lock();

                    if cancel.is_cancelled() {
                        return;
                    }

                    apply_ws_precisions(&mut snapshot.instruments, &ws_precisions);

                    if publish {
                        apply_instrument_definitions(
                            |accepted| http.cache_instrument_snapshot(&snapshot, accepted),
                            &instruments_cache,
                            &sender,
                            &snapshot.instruments,
                            false,
                        );
                    }

                    let response = DataResponse::Instruments(InstrumentsResponse::new(
                        request_id,
                        client_id,
                        venue,
                        snapshot.instruments,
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

        let http = self.http.clone();
        let sender = self.data_sender.clone();
        let instruments = self.instruments.clone();
        let ws_precisions = self.ws_precisions.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let cancel = self.command_tasks.cancellation_token();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let params = request.params;
        let clock = self.clock;

        self.spawn_command(async move {
            let Some(result) = cancel
                .run_until_cancelled(Box::pin(http.fetch_instruments(None)))
                .await
            else {
                return;
            };

            match result {
                Ok(mut snapshot) => {
                    let _publish_guard = instrument_publish_lock.lock();

                    if cancel.is_cancelled() {
                        return;
                    }

                    apply_ws_precisions(&mut snapshot.instruments, &ws_precisions);

                    if publish {
                        apply_instrument_definitions(
                            |accepted| http.cache_instrument_snapshot(&snapshot, accepted),
                            &instruments,
                            &sender,
                            &snapshot.instruments,
                            false,
                        );
                    }

                    let instrument = snapshot
                        .instruments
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

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http.clone();
        let sender = self.data_sender.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u64);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        self.spawn_command(async move {
            match http.request_trades(instrument_id, start, end, limit).await {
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
                Err(e) => log::error!("Trades request failed: {e:?}"),
            }
        });

        Ok(())
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;
        ensure_supported_bar_price_type(bar_type)?;

        let http = self.http.clone();
        let sender = self.data_sender.clone();
        let start = request.start;
        let end = request.end;
        let limit = request.limit.map(|n| n.get() as u64);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        self.spawn_command(async move {
            match http.request_bars(bar_type, start, end, limit).await {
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
                Err(e) => log::error!("Bars request failed: {e:?}"),
            }
        });

        Ok(())
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http.clone();
        let sender = self.data_sender.clone();
        let depth = request.depth.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;

        self.spawn_command(async move {
            match http.request_book_snapshot(instrument_id, depth).await {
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
                Err(e) => log::error!("Book snapshot request failed: {e:?}"),
            }
        });

        Ok(())
    }
}

type OhlcBufferKey = (Ustr, u32);
type OhlcBuffer = Arc<Mutex<AHashMap<OhlcBufferKey, (Bar, UnixNanos)>>>;

type L3Admissions = Arc<Mutex<AHashMap<InstrumentId, Vec<L3Admission>>>>;

#[derive(Debug)]
struct L3Admission {
    cancellation: Arc<CancellationToken>,
    admitted: tokio::sync::oneshot::Receiver<bool>,
}

fn remove_l3_admission(
    admissions: &L3Admissions,
    id: InstrumentId,
    cancellation: &Arc<CancellationToken>,
) {
    let mut admissions = admissions.lock();
    if let Some(attempts) = admissions.get_mut(&id) {
        attempts.retain(|attempt| !Arc::ptr_eq(&attempt.cancellation, cancellation));

        if attempts.is_empty() {
            admissions.remove(&id);
        }
    }
}

struct L3Books {
    depths: Arc<Mutex<AHashMap<String, u32>>>,
    subscriptions: L2Depths,
    requests: BookRequests,
    states: AHashMap<String, L3State>,
    live_requests: AHashMap<InstrumentId, u64>,
    sync: BookSyncTracker,
    hasher: BookOrderIdHasher,
    validate_checksum: bool,
}

type L3Recovery = (InstrumentId, Ustr, L2Subscription);

impl L3Books {
    fn new(
        depths: Arc<Mutex<AHashMap<String, u32>>>,
        subscriptions: L2Depths,
        requests: BookRequests,
        timeout: Duration,
        validate_checksum: bool,
    ) -> Self {
        Self {
            depths,
            subscriptions,
            requests,
            states: AHashMap::new(),
            live_requests: AHashMap::new(),
            sync: BookSyncTracker::new(timeout),
            hasher: BookOrderIdHasher::new(),
            validate_checksum,
        }
    }

    fn expired(
        &mut self,
        instruments: &AtomicMap<InstrumentId, InstrumentAny>,
        now: Instant,
    ) -> Vec<L3Recovery> {
        let instruments = instruments.load();
        let held: AHashMap<_, _> = self
            .subscriptions
            .held()
            .into_iter()
            .filter_map(|(symbol, sub)| {
                let instrument = lookup_instrument_in_snapshot(&instruments, &symbol)?;
                Some((instrument.id(), (Ustr::from(&symbol), sub)))
            })
            .collect();

        self.sync.retain(|id| held.contains_key(&id));
        self.live_requests.retain(|id, _| held.contains_key(id));

        for (symbol, state) in &mut self.states {
            if self.subscriptions.subscription(symbol).is_none() {
                // The data engine keeps the cached book across a resubscribe
                state.await_snapshot();
                state.open_orders.shrink_to_fit();
            }
        }

        for (&id, (_, sub)) in &held {
            self.sync.track(id, sub.generation, now);
        }

        self.sync
            .expired(now)
            .into_iter()
            .map(|id| {
                let (symbol, sub) = held[&id];
                (id, symbol, sub)
            })
            .collect()
    }

    fn process(
        &mut self,
        msg: KrakenSpotWsMessage,
        instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        sender: &EventSender<DataEvent>,
        now: Instant,
        ts_init: UnixNanos,
    ) -> Option<L3Recovery> {
        let (msg, symbol, position, is_snapshot) = match msg {
            KrakenSpotWsMessage::L3Snapshot(snap) => {
                let symbol = Ustr::from(&snap.symbol);
                let position = i64::try_from(snap.timestamp.as_nanosecond()).ok()?;
                (KrakenL3WsMessage::Snapshot(snap), symbol, position, true)
            }
            KrakenSpotWsMessage::L3Update(update) => {
                let symbol = Ustr::from(&update.symbol);
                let position = i64::try_from(update.timestamp.as_nanosecond()).ok()?;
                (KrakenL3WsMessage::Update(update), symbol, position, false)
            }
            KrakenSpotWsMessage::Reconnected => {
                log::info!("L3 WebSocket reconnected");

                for state in self.states.values_mut() {
                    state.await_snapshot();
                }

                self.live_requests.clear();
                self.sync.reset_on_reconnect(now);
                return None;
            }
            KrakenSpotWsMessage::SubscriptionAck {
                req_id: Some(req_id),
                success,
                error,
                ..
            } => {
                return self.confirm(instruments, req_id, success, error, now);
            }
            _ => return None,
        };

        let sub = self.subscriptions.subscription(symbol.as_str())?;
        let instrument_snapshot = instruments.load();
        let instrument = lookup_instrument_in_snapshot(&instrument_snapshot, symbol.as_str())?;
        let id = instrument.id();
        let book = self.sync.track(id, sub.generation, now);

        if self.live_requests.get(&id) != Some(&sub.latest_request) {
            return None;
        }

        match book.position() {
            Some(previous) if position < *previous => return None,
            None if !is_snapshot => {
                return (book.gap() == BookSequenceOutcome::Recover).then_some((id, symbol, sub));
            }
            _ => {}
        }

        let mut sink = BufferedBookDeltas(None);

        if let Some(request) = process_l3_message(
            msg,
            &mut sink,
            instruments,
            &self.depths,
            &mut self.states,
            &self.hasher,
            self.validate_checksum,
            ts_init,
        ) {
            return self
                .subscriptions
                .with_current_request(symbol.as_str(), sub.latest_request, |_| {
                    log::warn!(
                        "Invalid Kraken Spot L3 book for {} at depth {}: {}",
                        request.symbol,
                        request.depth,
                        request.reason
                    );
                    book.reject(KrakenWsError::InvalidMessage(request.reason.to_owned()));
                    (book.gap() == BookSequenceOutcome::Recover).then_some((id, symbol, sub))
                })
                .flatten();
        }

        let deltas = sink.0?;

        let publish = |accepted| {
            if accepted
                && let Err(e) = sender.send(DataEvent::Data(Data::BookDeltas(Box::new(deltas))))
            {
                log::error!("Failed to send L3 deltas: {e}");
            }

            accepted
        };

        if is_snapshot {
            self.subscriptions
                .accept_snapshot(symbol.as_str(), sub.latest_request, || {
                    publish(book.accept_snapshot(position, now))
                });
        } else {
            self.subscriptions
                .with_current_request(symbol.as_str(), sub.latest_request, |_| {
                    publish(book.advance(position, now))
                });
        }

        None
    }

    fn confirm(
        &mut self,
        instruments: &AtomicMap<InstrumentId, InstrumentAny>,
        req_id: u64,
        success: bool,
        error: Option<String>,
        now: Instant,
    ) -> Option<L3Recovery> {
        let symbol = self.requests.lock().remove(&req_id)?.symbol;
        let instruments = instruments.load();
        let instrument = lookup_instrument_in_snapshot(&instruments, symbol.as_str())?;
        let id = instrument.id();

        if success {
            let sub = self.subscriptions.confirm_recovery(symbol, req_id)?;
            self.sync.track(id, sub.generation, now);

            if self.live_requests.insert(id, req_id) != Some(req_id)
                && let Some(state) = self.states.get_mut(symbol.as_str())
            {
                state.await_snapshot();
            }

            return None;
        }

        self.subscriptions
            .with_current_request(symbol.as_str(), req_id, |sub| {
                self.live_requests.remove(&id);

                if let Some(state) = self.states.get_mut(symbol.as_str()) {
                    state.await_snapshot();
                }

                let book = self.sync.track(id, sub.generation, now);
                let reason = error.unwrap_or_else(|| "Subscription rejected".into());
                book.reject(KrakenWsError::SubscriptionError(reason));
                (book.gap() == BookSequenceOutcome::Recover).then_some((id, symbol, sub))
            })
            .flatten()
    }
}

struct BufferedBookDeltas(Option<OrderBookDeltas>);

impl L3Sink for BufferedBookDeltas {
    fn emit_deltas(&mut self, deltas: OrderBookDeltas) {
        self.0 = Some(deltas);
    }
}

#[cfg(test)]
struct DataEventSink<'a> {
    sender: &'a EventSender<DataEvent>,
}

#[cfg(test)]
impl L3Sink for DataEventSink<'_> {
    fn emit_deltas(&mut self, deltas: OrderBookDeltas) {
        if let Err(e) = self
            .sender
            .send(DataEvent::Data(Data::BookDeltas(Box::new(deltas))))
        {
            log::error!("Failed to send L3 deltas: {e}");
        }
    }
}

fn rescale_price_exact(price: Price, target_precision: u8) -> anyhow::Result<Price> {
    let orig = price.as_decimal();
    let rescaled = Price::from_decimal_dp(orig, target_precision)?;
    if rescaled.as_decimal() != orig {
        anyhow::bail!("cannot represent price {orig} exactly at precision {target_precision}");
    }
    Ok(rescaled)
}

fn rescale_quantity_exact(qty: Quantity, target_precision: u8) -> anyhow::Result<Quantity> {
    let orig = qty.as_decimal();
    let rescaled = Quantity::from_decimal_dp(orig, target_precision)?;
    if rescaled.as_decimal() != orig {
        anyhow::bail!("cannot represent quantity {orig} exactly at precision {target_precision}");
    }
    Ok(rescaled)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WsPairPrecision {
    ws_display_price_precision: Option<u8>,
    price_precision: Option<u8>,
    qty_precision: Option<u8>,
    qty_increment: Option<Decimal>,
    price_ts_event: Option<UnixNanos>,
    qty_ts_event: Option<UnixNanos>,
}

impl WsPairPrecision {
    fn effective_price_precision(self) -> Option<u8> {
        self.ws_display_price_precision.or(self.price_precision)
    }
}

fn merge_ws_precision(
    current: WsPairPrecision,
    pair: &KrakenWsInstrumentPair,
    ts_event: UnixNanos,
) -> Result<WsPairPrecision, String> {
    let mut next = current;
    let mut price_updated = false;
    let mut qty_updated = false;

    if let Some(price_dp) = pair.ws_display_price_precision {
        if price_dp > FIXED_PRECISION {
            return Err(format!(
                "WS display price precision {price_dp} exceeds maximum {FIXED_PRECISION}"
            ));
        }
        next.ws_display_price_precision = Some(price_dp);
        price_updated = true;
    }

    if let Some(price_dp) = pair.price_precision {
        if price_dp > FIXED_PRECISION {
            return Err(format!(
                "WS price precision {price_dp} exceeds maximum {FIXED_PRECISION}"
            ));
        }
        next.price_precision = Some(price_dp);
        price_updated = true;
    }

    if let Some(qty_dp) = pair.qty_precision {
        if qty_dp > FIXED_PRECISION {
            return Err(format!(
                "WS quantity precision {qty_dp} exceeds maximum {FIXED_PRECISION}"
            ));
        }
        next.qty_precision = Some(qty_dp);
        qty_updated = true;
    }

    if let Some(qty_inc) = pair.qty_increment {
        if qty_inc <= Decimal::ZERO {
            return Err(format!("non-positive WS qty_increment {qty_inc}"));
        }
        next.qty_increment = Some(qty_inc);
        qty_updated = true;
    }

    // Ensure a partial update (for example a qty_precision decrease that omits qty_increment)
    // cannot retain an incompatible qty_increment that would fail on a subsequent REST refresh.
    if let (Some(qty_dp), Some(qty_inc)) = (next.qty_precision, next.qty_increment)
        && qty_inc.normalize().scale() > u32::from(qty_dp)
    {
        return Err(format!(
            "WS qty_increment {qty_inc} exceeds qty_precision {qty_dp}"
        ));
    }

    let price_changed = price_updated
        && (current.price_ts_event.is_none()
            || next.effective_price_precision() != current.effective_price_precision());
    let qty_changed = qty_updated
        && (current.qty_ts_event.is_none()
            || next.qty_precision != current.qty_precision
            || next.qty_increment != current.qty_increment);

    if price_changed {
        next.price_ts_event = Some(match next.price_ts_event {
            None => ts_event,
            Some(prev) => ts_event.max(UnixNanos::from(prev.as_u64().saturating_add(1))),
        });
    }

    if qty_changed {
        next.qty_ts_event = Some(match next.qty_ts_event {
            None => ts_event,
            Some(prev) => ts_event.max(UnixNanos::from(prev.as_u64().saturating_add(1))),
        });
    }

    Ok(next)
}

fn apply_ws_precisions(
    instruments: &mut [InstrumentAny],
    ws_precisions: &Mutex<AHashMap<Ustr, WsPairPrecision>>,
) {
    let precisions = ws_precisions.lock();
    if precisions.is_empty() {
        return;
    }

    for instrument in instruments {
        let InstrumentAny::TokenizedAsset(asset) = instrument else {
            continue;
        };

        let Some(precision) = precisions.get(&asset.id.symbol.inner()).copied() else {
            continue;
        };

        if let Err(e) = apply_tokenized_precision(asset, precision) {
            log::warn!("Ignoring invalid Kraken WS precision for {}: {e}", asset.id);
        }
    }
}

fn apply_tokenized_precision(
    asset: &mut TokenizedAsset,
    precision: WsPairPrecision,
) -> anyhow::Result<bool> {
    let effective_price_precision = precision.effective_price_precision();
    if effective_price_precision.is_none()
        && precision.qty_precision.is_none()
        && precision.qty_increment.is_none()
    {
        return Ok(false);
    }

    let mut updated_info: IndexMap<String, serde_json::Value> = asset
        .info
        .iter()
        .flat_map(Params::borrowed_entries)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut new_price_precision = asset.price_precision;
    let mut new_price_increment = asset.price_increment;

    if let Some(ws_price_precision) = effective_price_precision {
        if ws_price_precision > FIXED_PRECISION {
            anyhow::bail!(
                "Kraken WS display price precision {ws_price_precision} for {} exceeds maximum {FIXED_PRECISION}",
                asset.id
            );
        }

        let tick_decimal = asset.price_increment.as_decimal().normalize();
        let tick_precision = u8::try_from(tick_decimal.scale())
            .context("Invalid tokenized asset price_increment scale")?;

        // Raise `price_precision` to Kraken's WS display scale (never below the tick precision)
        // so quotes, trades, bars, book deltas, and fills match the instrument definition while
        // keeping `price_increment` at the REST tick value. Record `KRAKEN_PAIR_DECIMALS_KEY`
        // whenever Kraken's wire display scale differs so L2 checksums hash at wire scale.
        new_price_precision = ws_price_precision.max(tick_precision);
        new_price_increment = Price::from_decimal_dp(tick_decimal, new_price_precision)?;

        if ws_price_precision == new_price_precision {
            updated_info.shift_remove(KRAKEN_PAIR_DECIMALS_KEY);
        } else {
            updated_info.insert(
                KRAKEN_PAIR_DECIMALS_KEY.to_string(),
                serde_json::Value::from(u64::from(ws_price_precision)),
            );
        }

        updated_info.insert(
            KRAKEN_WS_PRICE_TS_KEY.to_string(),
            serde_json::Value::from(precision.price_ts_event.unwrap_or_default().as_u64()),
        );
    }

    let mut new_size_precision = asset.size_precision;
    let mut new_size_increment = asset.size_increment;

    if precision.qty_precision.is_some() || precision.qty_increment.is_some() {
        let qty_precision = precision.qty_precision.unwrap_or(asset.size_precision);
        if qty_precision > FIXED_PRECISION {
            anyhow::bail!(
                "Kraken WS quantity precision {qty_precision} for {} exceeds maximum {FIXED_PRECISION}",
                asset.id
            );
        }

        // Keep `size_precision` at least as fine as REST `lot_decimals` so historical
        // `TradesHistory` fills retain exact quantities, while storing Kraken's WS wire scale
        // under `KRAKEN_QTY_DECIMALS_KEY` for L2 checksums.
        new_size_precision = asset.size_precision.max(qty_precision);
        let default_increment =
            Decimal::try_new(1, u32::from(qty_precision)).context("Invalid WS qty_precision")?;
        let candidate_increment = precision.qty_increment.unwrap_or(default_increment);
        if candidate_increment <= Decimal::ZERO {
            anyhow::bail!(
                "Kraken WS qty_increment {candidate_increment} for {} must be positive",
                asset.id
            );
        }

        let normalized_scale = candidate_increment.normalize().scale();
        if precision.qty_precision.is_some() && normalized_scale > u32::from(qty_precision) {
            anyhow::bail!(
                "Kraken WS qty_increment {candidate_increment} for {} exceeds qty_precision {qty_precision}",
                asset.id
            );
        }

        if normalized_scale > u32::from(new_size_precision) {
            anyhow::bail!(
                "Kraken WS qty_increment {candidate_increment} for {} exceeds size_precision {new_size_precision}",
                asset.id
            );
        }

        new_size_increment = Quantity::from_decimal_dp(candidate_increment, new_size_precision)?;

        if precision.qty_precision.is_some() {
            if qty_precision == new_size_precision {
                updated_info.shift_remove(KRAKEN_QTY_DECIMALS_KEY);
            } else {
                updated_info.insert(
                    KRAKEN_QTY_DECIMALS_KEY.to_string(),
                    serde_json::Value::from(u64::from(qty_precision)),
                );
            }
        }

        updated_info.insert(
            KRAKEN_WS_QTY_TS_KEY.to_string(),
            serde_json::Value::from(precision.qty_ts_event.unwrap_or_default().as_u64()),
        );
    }

    let new_info = if updated_info.is_empty() {
        None
    } else {
        Some(Params::new(updated_info))
    };

    let changed = asset.price_precision != new_price_precision
        || asset.price_increment != new_price_increment
        || asset.size_precision != new_size_precision
        || asset.size_increment != new_size_increment
        || asset.info != new_info;

    if changed {
        asset.price_precision = new_price_precision;
        asset.price_increment = new_price_increment;
        asset.size_precision = new_size_precision;
        asset.size_increment = new_size_increment;
        asset.info = new_info;
    }

    Ok(changed)
}

type InitialInstrumentSnapshotTx =
    Arc<Mutex<Option<tokio::sync::oneshot::Sender<Result<(), String>>>>>;

struct SpotMessageContext<'a> {
    sender: &'a EventSender<DataEvent>,
    http: Option<&'a KrakenSpotHttpClient>,
    instruments: &'a Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    ws_precisions: &'a Arc<Mutex<AHashMap<Ustr, WsPairPrecision>>>,
    bootstrap_tokenized: &'a Arc<Mutex<AHashMap<Ustr, TokenizedAsset>>>,
    instrument_publish_lock: &'a Arc<Mutex<()>>,
    instrument_req_id: &'a Arc<AtomicU64>,
    initial_instrument_snapshot_tx: &'a InitialInstrumentSnapshotTx,
    cancellation_token: &'a CancellationToken,
    book_sequence: &'a Arc<AtomicU64>,
    l2_depths: &'a L2Depths,
    book_requests: &'a BookRequests,
    ohlc_buffer: &'a OhlcBuffer,
    clock: &'static AtomicTime,
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, routing::post};
    use futures_util::StreamExt;
    use nautilus_common::{live::runner::set_data_event_sender, messages::DataEvent};
    use nautilus_core::{UUID4, string::secret::SecretString};
    use nautilus_model::{
        enums::{BookAction, RecordFlag},
        identifiers::Symbol,
        instruments::{InstrumentAny, currency_pair::CurrencyPair},
        types::{Currency, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        common::consts::KRAKEN_CLIENT_ID,
        config::KrakenDataClientConfig,
        websocket::spot_v2::{
            level_2::BookRequest,
            level_3::messages::KrakenL3Snapshot,
            messages::{KrakenWsBookData, KrakenWsBookLevel},
        },
    };

    fn setup_test_env() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        set_data_event_sender(sender);
    }

    #[rstest]
    #[tokio::test]
    async fn test_l3_final_unsubscribe_before_initial_authentication() {
        setup_test_env();
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let websocket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = l3_test_config(&http, &websocket);
        let requested = Arc::new(tokio::sync::Notify::new());
        let release_auth = Arc::new(tokio::sync::Notify::new());

        let auth = Router::new().route(
            "/0/private/GetWebSocketsToken",
            post({
                let requested = requested.clone();
                let release_auth = release_auth.clone();
                move || {
                    let requested = requested.clone();
                    let release_auth = release_auth.clone();

                    async move {
                        requested.notify_one();
                        release_auth.notified().await;
                        Json(
                            json!({"error": [], "result": {"token": "test-token", "expires": 900}}),
                        )
                    }
                }
            }),
        );

        let auth = tokio::spawn(async move { axum::serve(http, auth).await.unwrap() });
        let (sent, mut frames) = tokio::sync::mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let (tcp, _) = websocket.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(frame)) = socket.next().await {
                if frame.is_text() {
                    sent.send(serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap())
                        .unwrap();
                }
            }
        });

        let mut client = KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        let retired = InstrumentId::from("BTC/USD.KRAKEN");
        let active = InstrumentId::from("ETH/USD.KRAKEN");
        client
            .subscribe_book_deltas(l3_test_subscription(retired))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), requested.notified())
            .await
            .unwrap();
        client
            .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
                retired,
                Some(*KRAKEN_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        client
            .subscribe_book_deltas(l3_test_subscription(active))
            .unwrap();
        release_auth.notify_one();

        let first = tokio::time::timeout(Duration::from_secs(3), frames.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first["method"], "subscribe");
        assert_eq!(first["params"]["symbol"], json!(["ETH/USD"]));
        assert_eq!(first["params"]["channel"], "level3");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), frames.recv())
                .await
                .is_err()
        );
        assert!(client.l3_admissions.lock().is_empty());

        client.disconnect().await.unwrap();
        server.await.unwrap();
        auth.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_l3_reconnect_retries_failed_refresh_with_snapshot_deadline_disabled() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;

        tokio::time::timeout(Duration::from_secs(8), async {
            let (sender, mut data) = tokio::sync::mpsc::unbounded_channel();
            set_data_event_sender(sender);
            let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let websocket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let config = l3_test_config(&http, &websocket);
            let auth_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls = auth_calls.clone();
            let auth = Router::new().route("/0/private/GetWebSocketsToken", post(move || {
                let call = calls.fetch_add(1, Ordering::Relaxed);
                async move {
                    if call == 1 {
                        return Json(json!({"error": ["EAPI:Invalid key"]}));
                    }

                    Json(json!({"error": [], "result": {"token": format!("token-{call}"), "expires": 900}}))
                }
            }));

            let auth = tokio::spawn(async move { axum::serve(http, auth).await.unwrap() });
            let (cut_first, first_cut) = tokio::sync::oneshot::channel();
            let (cut_second, second_cut) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                for (connection, cut) in [Some(first_cut), Some(second_cut), None].into_iter().enumerate() {
                    let (tcp, _) = websocket.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    if connection != 1 {
                        let frame = socket.next().await.unwrap().unwrap();
                        let subscribe: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                        assert_eq!(subscribe["method"], "subscribe");
                        assert_eq!(subscribe["params"]["symbol"], json!(["BTC/USD"]));
                        assert_eq!(subscribe["params"]["token"], format!("token-{connection}"));
                        let ack = json!({"method":"subscribe", "success":true, "req_id":subscribe["req_id"]});
                        socket.send(Message::text(ack.to_string())).await.unwrap();
                        let snapshot = json!({"channel":"level3", "type":"snapshot", "data":[{
                            "symbol":"BTC/USD", "bids":[], "asks":[], "checksum":0,
                            "timestamp": format!("2024-01-01T00:00:0{connection}Z"),
                        }]});
                        socket.send(Message::text(snapshot.to_string())).await.unwrap();
                    }

                    if let Some(cut) = cut {
                        cut.await.unwrap();
                    } else {
                        let _ = socket.next().await;
                    }
                }
            });

            let mut client = KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
            let instrument = make_instrument();
            let id = instrument.id();
            client.instruments.insert(id, instrument);
            client.subscribe_book_deltas(l3_test_subscription(id)).unwrap();
            let DataEvent::Data(Data::BookDeltas(first)) = data.recv().await.unwrap() else { panic!("expected initial snapshot") };
            assert_eq!(first.instrument_id, id);
            assert_eq!(first.sequence, 0);
            cut_first.send(()).unwrap();

            let ws_l3 = client.ws_l3.as_ref().unwrap();
            while ws_l3.auth_token().await.is_some() {
                tokio::task::yield_now().await;
            }

            assert_eq!(auth_calls.load(Ordering::Relaxed), 2);
            assert!(data.try_recv().is_err());
            cut_second.send(()).unwrap();

            let DataEvent::Data(Data::BookDeltas(replayed)) = data.recv().await.unwrap() else { panic!("expected replayed snapshot") };
            assert_eq!(replayed.instrument_id, id);
            assert_eq!(replayed.sequence, 1);
            assert!(RecordFlag::F_SNAPSHOT.matches(replayed.flags));
            assert_eq!(auth_calls.load(Ordering::Relaxed), 3);
            client.disconnect().await.unwrap();
            server.await.unwrap();
            auth.abort();
        }).await.expect("L3 snapshot arrives after authentication recovers");
    }

    fn l3_test_config(
        http: &tokio::net::TcpListener,
        websocket: &tokio::net::TcpListener,
    ) -> KrakenDataClientConfig {
        KrakenDataClientConfig {
            base_url: Some(format!("http://{}", http.local_addr().unwrap())),
            ws_l3_url: Some(format!("ws://{}", websocket.local_addr().unwrap())),
            api_key: Some(SecretString::from("test-api-key")),
            api_secret: Some(SecretString::from("dGVzdF9hcGlfc2VjcmV0")),
            timeout_secs: 3,
            book_snapshot_timeout_secs: 0,
            ..Default::default()
        }
    }

    fn l3_test_subscription(id: InstrumentId) -> SubscribeBookDeltas {
        SubscribeBookDeltas::new(
            id,
            BookType::L3_MBO,
            Some(*KRAKEN_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            std::num::NonZeroUsize::new(10),
            true,
            None,
            None,
        )
    }

    #[tokio::test]
    async fn test_l3_recovery_allows_slow_token_refresh_and_unblocks_new_subscriptions() {
        let auth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let config = KrakenDataClientConfig {
            base_url: Some(format!("http://{}", auth_listener.local_addr().unwrap())),
            ws_l3_url: Some(format!("ws://{}", ws_listener.local_addr().unwrap())),
            api_key: Some(SecretString::from("test-api-key")),
            api_secret: Some(SecretString::from("dGVzdF9hcGlfc2VjcmV0")),
            timeout_secs: 3,
            ..Default::default()
        };

        let timeout = Duration::from_millis(20);
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let auth = Router::new().route(
            "/0/private/GetWebSocketsToken",
            post(move || {
                let request = requests.fetch_add(1, Ordering::Relaxed);
                async move {
                    if request == 0 {
                        Json(json!({"error": ["EAPI:Invalid key"]}))
                    } else {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        Json(
                            json!({"error": [], "result": {"token": "test-token", "expires": 900}}),
                        )
                    }
                }
            }),
        );

        let auth_server =
            tokio::spawn(async move { axum::serve(auth_listener, auth).await.unwrap() });
        let (observed, mut frames) = tokio::sync::mpsc::unbounded_channel();

        let ws_server = tokio::spawn(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(frame)) = socket.next().await {
                if frame.is_text() {
                    let message: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    observed.send(message).unwrap();
                }
            }
        });

        let mut ws_client =
            KrakenSpotWebSocketClient::l3(config, CancellationToken::new(), None).unwrap();
        ws_client.connect().await.unwrap();
        assert!(ws_client.authenticate().await.is_err());
        assert!(!ws_client.is_authenticated());

        let id = InstrumentId::from("BTC/USD.KRAKEN");
        let symbol = id.symbol.inner();
        let held = ws_client.l3_subscriptions();
        let generation = held.insert(symbol.as_str(), 10, 1);
        let subscription = held.subscription(symbol.as_str()).unwrap();
        let mut books = BookSyncTracker::new(timeout);
        books.track(id, generation, Instant::now());
        let tasks = TaskGroup::new();
        KrakenSpotDataClient::spawn_l3_resync(
            &mut books,
            id,
            symbol,
            subscription,
            &ws_client,
            &tasks.spawner().unwrap(),
            timeout,
        );

        for method in ["unsubscribe", "subscribe"] {
            let message = tokio::time::timeout(Duration::from_secs(3), frames.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(message["method"], method);
            assert_eq!(message["params"]["symbol"], json!(["BTC/USD"]));
            assert_eq!(message["params"]["token"], "test-token");
        }

        ws_client.wait_until_authenticated(0.1).await.unwrap();
        ws_client
            .subscribe_book_l3(Ustr::from("ETH/USD"), 10)
            .await
            .unwrap();
        let message = tokio::time::timeout(Duration::from_secs(3), frames.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message["method"], "subscribe");
        assert_eq!(message["params"]["symbol"], json!(["ETH/USD"]));
        assert_eq!(message["params"]["token"], "test-token");

        books.clear();
        ws_client.close().await.unwrap();
        ws_server.await.unwrap();
        auth_server.abort();
    }

    fn make_instrument() -> InstrumentAny {
        make_instrument_for("BTC/USD")
    }

    fn make_instrument_for(symbol: &str) -> InstrumentAny {
        let (base, quote) = symbol.split_once('/').expect("a base/quote symbol");
        InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(InstrumentId::from(format!("{symbol}.KRAKEN").as_str()))
                .raw_symbol(Symbol::from(symbol))
                .base_currency(Currency::from(base))
                .quote_currency(Currency::from(quote))
                .price_precision(1)
                .size_precision(8)
                .price_increment(Price::from("0.1"))
                .size_increment(Quantity::from("0.00000001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    #[rstest]
    fn test_spot_data_client_new() {
        setup_test_env();
        let config = KrakenDataClientConfig::default();
        let client = KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config);
        assert!(client.is_ok());

        let client = client.unwrap();
        assert_eq!(client.client_id(), *KRAKEN_CLIENT_ID);
        assert_eq!(client.venue(), Some(*KRAKEN_VENUE));
        assert!(!client.is_connected());
        assert!(client.is_disconnected());
        assert!(client.instruments().is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_teardown_clears_l3_client_and_handler_task() {
        setup_test_env();
        let config = KrakenDataClientConfig::default();
        let mut client = KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config.clone()).unwrap();
        let cancellation = client.session_tasks.cancellation_token();
        let task = client
            .session_tasks
            .spawn_named("kraken-spot-l3-handler", async move {
                cancellation.cancelled().await;
            })
            .unwrap();

        client.l3_handler_task = Some(task.clone());
        client.ws_l3 = Some(
            KrakenSpotWebSocketClient::l3(config, client.cancellation_token.clone(), None).unwrap(),
        );

        client.teardown_partial_connect().await.unwrap();

        assert!(client.ws_l3.is_none());
        assert!(client.l3_handler_task.is_none());
        assert!(task.is_finished());
    }

    #[rstest]
    fn test_l3_replay_accepts_snapshot_after_current_acknowledgement() {
        let instruments = Arc::new(AtomicMap::new());
        let instrument = make_instrument();
        let id = instrument.id();
        instruments.insert(id, instrument);
        let symbol = Ustr::from("BTC/USD");
        let depths = Arc::new(Mutex::new(AHashMap::from([(symbol.to_string(), 10)])));
        let held = L2Depths::default();
        let requests = BookRequests::default();
        let now = Instant::now();
        let ts = UnixNanos::new(1_704_067_200_000_000_000);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        let sender = sender.into();
        let mut books = L3Books::new(depths, held.clone(), requests.clone(), Duration::ZERO, true);
        let generation = held.insert(symbol.as_str(), 10, 41);
        let recovery = books.sync.track(id, generation, now).claim().unwrap();
        held.register_recovery(symbol, generation, &recovery);
        assert!(recovery.begin_replacement());
        requests.lock().insert(41, BookRequest::new(symbol));

        let snap = || {
            KrakenSpotWsMessage::L3Snapshot(serde_json::from_str(
            r#"{"symbol":"BTC/USD","bids":[],"asks":[],"checksum":0,"timestamp":"2024-01-01T00:00:00Z"}"#,
        ).unwrap())
        };

        let ack = |req_id| KrakenSpotWsMessage::SubscriptionAck {
            req_id: Some(req_id),
            symbol: Some(symbol),
            success: true,
            error: None,
        };

        assert_eq!(books.process(ack(41), &instruments, &sender, now, ts), None);
        assert!(!recovery.gate.lock().is_closed());
        held.retire_requests(42);
        assert_eq!(books.process(snap(), &instruments, &sender, now, ts), None);
        assert!(receiver.try_recv().is_err());
        assert!(!recovery.is_accepted());

        assert!(recovery.begin_replacement());
        held.begin_resync(symbol.as_str(), generation, 1, 43)
            .unwrap();
        requests.lock().insert(43, BookRequest::new(symbol));

        for frame in [KrakenSpotWsMessage::Reconnected, ack(41), snap()] {
            assert_eq!(books.process(frame, &instruments, &sender, now, ts), None);
        }

        assert!(receiver.try_recv().is_err());
        assert!(!recovery.is_accepted());
        assert!(recovery.gate.lock().is_closed());

        assert_eq!(books.process(ack(43), &instruments, &sender, now, ts), None);
        assert!(!recovery.gate.lock().is_closed());
        assert_eq!(books.process(snap(), &instruments, &sender, now, ts), None);

        let DataEvent::Data(Data::BookDeltas(deltas)) = receiver.try_recv().unwrap() else {
            panic!("expected an L3 snapshot");
        };

        assert_eq!(deltas.instrument_id, id);
        assert_eq!(deltas.deltas.len(), 1);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert!(RecordFlag::F_SNAPSHOT.matches(deltas.flags));
        assert!(recovery.is_accepted());
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_l3_snapshot_checksum_mismatch_suppresses_output_and_requests_resync() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        let instruments = Arc::new(AtomicMap::new());
        let instrument = make_instrument();
        instruments.insert(instrument.id(), instrument);

        let depths = Arc::new(Mutex::new(AHashMap::new()));
        depths.lock().insert("BTC/USD".to_string(), 1000);

        let snapshot: KrakenL3Snapshot = serde_json::from_str(
            r#"{
                "symbol": "BTC/USD",
                "bids": [{
                    "order_id": "order-bid-1",
                    "limit_price": 4199.0,
                    "order_qty": 3.00000000,
                    "timestamp": "2024-01-01T00:00:00Z"
                }],
                "asks": [{
                    "order_id": "order-ask-1",
                    "limit_price": 4200.0,
                    "order_qty": 0.01000000,
                    "timestamp": "2024-01-01T00:00:00Z"
                }],
                "checksum": 1,
                "timestamp": "2024-01-01T00:00:00Z"
            }"#,
        )
        .unwrap();

        let mut states = AHashMap::new();
        let hasher = BookOrderIdHasher::new();

        let mut sink = DataEventSink {
            sender: &sender.into(),
        };

        let request = process_l3_message(
            KrakenL3WsMessage::Snapshot(snapshot),
            &mut sink,
            &instruments,
            &depths,
            &mut states,
            &hasher,
            true,
            get_atomic_clock_realtime().get_time_ns(),
        )
        .expect("expected resync request");

        assert_eq!(request.symbol, "BTC/USD");
        assert_eq!(request.depth, 1000);
        assert_eq!(request.reason, "snapshot checksum mismatch");

        assert!(states["BTC/USD"].awaiting_snapshot);
        assert!(states["BTC/USD"].open_orders.is_empty());
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_l3_snapshot_sequence_continues_after_unsubscribe() {
        let instrument = make_instrument();
        let id = instrument.id();
        let instruments = Arc::new(AtomicMap::new());
        instruments.insert(id, instrument);
        let symbol = Ustr::from("BTC/USD");
        let depths = Arc::new(Mutex::new(AHashMap::from([(symbol.to_string(), 10)])));
        let held = L2Depths::default();
        let requests = BookRequests::default();
        let now = Instant::now();
        let ts = UnixNanos::new(1_704_067_200_000_000_000);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();

        let mut books = L3Books::new(
            depths,
            held.clone(),
            requests.clone(),
            Duration::ZERO,
            false,
        );

        let snap = r#"{"symbol":"BTC/USD","bids":[{"order_id":"bid-1","limit_price":100.0,"order_qty":1.0,"timestamp":"2024-01-01T00:00:00Z"}],"asks":[],"checksum":0,"timestamp":"2024-01-01T00:00:00Z"}"#;

        for (req_id, expected_sequence) in [(41, 1), (42, 3)] {
            held.insert(symbol.as_str(), 10, req_id);
            requests.lock().insert(req_id, BookRequest::new(symbol));

            let ack = KrakenSpotWsMessage::SubscriptionAck {
                req_id: Some(req_id),
                symbol: Some(symbol),
                success: true,
                error: None,
            };

            assert_eq!(books.process(ack, &instruments, &sender, now, ts), None);

            let snapshot = KrakenSpotWsMessage::L3Snapshot(serde_json::from_str(snap).unwrap());
            assert_eq!(
                books.process(snapshot, &instruments, &sender, now, ts),
                None
            );

            let DataEvent::Data(Data::BookDeltas(deltas)) = receiver.try_recv().unwrap() else {
                panic!("expected an L3 snapshot");
            };

            assert_eq!(deltas.instrument_id, id);
            assert_eq!(deltas.deltas.len(), 2);
            assert_eq!(deltas.sequence, expected_sequence);

            held.remove(symbol.as_str());
            assert!(books.expired(&instruments, now).is_empty());
            assert!(books.states[symbol.as_str()].open_orders.is_empty());
        }
    }

    const BTC: &str = "BTC/USD";

    struct L2Harness {
        sender: EventSender<DataEvent>,
        receiver: tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        ws_precisions: Arc<Mutex<AHashMap<Ustr, WsPairPrecision>>>,
        bootstrap_tokenized: Arc<Mutex<AHashMap<Ustr, TokenizedAsset>>>,
        instrument_publish_lock: Arc<Mutex<()>>,
        instrument_req_id: Arc<AtomicU64>,
        initial_instrument_snapshot_tx: InitialInstrumentSnapshotTx,
        cancellation_token: CancellationToken,
        book_sequence: Arc<AtomicU64>,
        l2_depths: L2Depths,
        book_requests: BookRequests,
        ohlc_buffer: OhlcBuffer,
        clock: &'static AtomicTime,
        l2_books: L2BookState,
    }

    impl L2Harness {
        fn new(validate_checksum: bool) -> Self {
            let start = UnixNanos::new(1_700_000_000_000_000_000);
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
            let instruments = Arc::new(AtomicMap::new());
            let btc = make_instrument();
            instruments.insert(btc.id(), btc);

            Self {
                sender: sender.into(),
                receiver,
                instruments,
                ws_precisions: Arc::new(Mutex::new(AHashMap::new())),
                bootstrap_tokenized: Arc::new(Mutex::new(AHashMap::new())),
                instrument_publish_lock: Arc::new(Mutex::new(())),
                instrument_req_id: Arc::new(AtomicU64::new(0)),
                initial_instrument_snapshot_tx: Arc::new(Mutex::new(None)),
                cancellation_token: CancellationToken::new(),
                book_sequence: Arc::new(AtomicU64::new(0)),
                l2_depths: L2Depths::default(),
                book_requests: Arc::new(Mutex::new(AHashMap::new())),
                ohlc_buffer: Arc::new(Mutex::new(AHashMap::new())),
                clock: Box::leak(Box::new(AtomicTime::new(false, start))),
                l2_books: L2BookState::new(validate_checksum),
            }
        }

        fn handle(&mut self, msg: KrakenSpotWsMessage) -> Vec<L2ResyncRequest> {
            let context = SpotMessageContext {
                sender: &self.sender,
                http: None,
                instruments: &self.instruments,
                ws_precisions: &self.ws_precisions,
                bootstrap_tokenized: &self.bootstrap_tokenized,
                instrument_publish_lock: &self.instrument_publish_lock,
                instrument_req_id: &self.instrument_req_id,
                initial_instrument_snapshot_tx: &self.initial_instrument_snapshot_tx,
                cancellation_token: &self.cancellation_token,
                book_sequence: &self.book_sequence,
                l2_depths: &self.l2_depths,
                book_requests: &self.book_requests,
                ohlc_buffer: &self.ohlc_buffer,
                clock: self.clock,
            };

            KrakenSpotDataClient::handle_ws_message(msg, &context, &mut self.l2_books)
        }

        fn record(&self, request: u64) {
            self.book_requests
                .lock()
                .insert(request, BookRequest::new(Ustr::from(BTC)));
        }

        /// Sends a BTC/USD `book` subscribe at `depth` as `request`, as `subscribe_book` does.
        fn subscribe(&self, depth: u32, request: u64) {
            self.l2_depths.insert(BTC, depth, request);
            self.record(request);
        }

        /// The venue's answer to `request`: a confirmation, or a rejection naming the pair.
        fn answer(&mut self, request: u64, error: Option<&str>) -> Vec<L2ResyncRequest> {
            self.handle(KrakenSpotWsMessage::SubscriptionAck {
                req_id: Some(request),
                symbol: error.map(|_| Ustr::from(BTC)),
                success: error.is_none(),
                error: error.map(str::to_string),
            })
        }

        /// The book deltas emitted since the last call.
        fn events(&mut self) -> Vec<OrderBookDeltas> {
            let mut events = Vec::new();

            while let Ok(event) = self.receiver.try_recv() {
                let DataEvent::Data(Data::BookDeltas(deltas)) = event else {
                    panic!("expected a deltas event");
                };

                events.push(*deltas);
            }

            events
        }
    }

    /// One BTC/USD level a side.
    fn btc_book(checksum: Option<u32>) -> KrakenWsBookData {
        KrakenWsBookData {
            symbol: Ustr::from(BTC),
            bids: Some(vec![book_level(dec!(100), Decimal::ONE)]),
            asks: Some(vec![book_level(dec!(101), Decimal::ONE)]),
            checksum,
            timestamp: "2024-01-01T00:00:00Z".parse().unwrap(),
        }
    }

    #[rstest]
    fn test_spot_l2_turnover_discards_an_incremental_prepared_before_unsubscribe() {
        let mut harness = L2Harness::new(false);
        harness.subscribe(10, 1);
        harness.answer(1, None);
        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![btc_book(None)],
            is_snapshot: true,
        });

        assert_eq!(harness.events().len(), 1);

        let instrument = make_instrument();
        let mut incremental = btc_book(None);
        incremental.bids = Some(vec![book_level(dec!(100), dec!(2))]);
        incremental.asks = None;
        let sequence = harness.book_sequence.load(Ordering::Relaxed);
        let batch = harness
            .l2_books
            .process_book(
                &incremental,
                &instrument,
                sequence,
                false,
                &harness.l2_depths,
                harness.clock.get_time_ns(),
            )
            .unwrap()
            .deltas
            .unwrap();

        harness.l2_depths.remove(BTC);
        harness.subscribe(10, 2);

        let context = SpotMessageContext {
            sender: &harness.sender,
            http: None,
            instruments: &harness.instruments,
            ws_precisions: &harness.ws_precisions,
            bootstrap_tokenized: &harness.bootstrap_tokenized,
            instrument_publish_lock: &harness.instrument_publish_lock,
            instrument_req_id: &harness.instrument_req_id,
            initial_instrument_snapshot_tx: &harness.initial_instrument_snapshot_tx,
            cancellation_token: &harness.cancellation_token,
            book_sequence: &harness.book_sequence,
            l2_depths: &harness.l2_depths,
            book_requests: &harness.book_requests,
            ohlc_buffer: &harness.ohlc_buffer,
            clock: harness.clock,
        };

        KrakenSpotDataClient::publish_l2_book(&context, BTC, batch);

        assert_eq!(harness.book_sequence.load(Ordering::Relaxed), sequence);
        assert!(harness.events().is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_spot_l2_valid_snapshot_satisfies_earlier_recovery_request() {
        setup_test_env();
        let client =
            KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, KrakenDataClientConfig::default())
                .unwrap();
        let mut harness = L2Harness::new(true);
        harness.subscribe(10, 1);
        harness.answer(1, None);
        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![btc_book(None)],
            is_snapshot: true,
        });

        let requests = harness.handle(KrakenSpotWsMessage::Book {
            data: vec![btc_book(Some(0)), btc_book(None)],
            is_snapshot: true,
        });

        assert_eq!(requests.len(), 1);
        let id = requests[0].instrument_id;
        let previous = *harness
            .l2_books
            .sync
            .get_mut(id)
            .unwrap()
            .position()
            .unwrap();

        spawn_l2_resyncs(
            &client.session_tasks.spawner().unwrap(),
            &client.ws,
            &mut harness.l2_books,
            Duration::from_secs(1),
            Duration::from_secs(1),
            requests,
        );

        assert_eq!(
            harness.l2_books.sync.get_mut(id).unwrap().position(),
            Some(&previous)
        );
        assert_eq!(harness.events().len(), 2);
    }

    /// Every instrument in a message that mismatches gets one resync request, carrying the epoch of
    /// its last accepted snapshot.
    #[rstest]
    fn test_l2_routes_only_current_subscribe_responses() {
        let mut harness = L2Harness::new(false);
        harness.subscribe(10, 1);
        harness.answer(1, None);
        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![btc_book(None)],
            is_snapshot: true,
        });

        assert_eq!(harness.events().len(), 1);

        let id = InstrumentId::from("BTC/USD.KRAKEN");
        let previous = harness.l2_depths.subscription(BTC).unwrap();
        let recovery = harness.l2_books.sync.get_mut(id).unwrap().claim().unwrap();
        harness
            .l2_depths
            .register_recovery(Ustr::from(BTC), previous.generation, &recovery);
        assert!(recovery.begin_replacement());

        harness.handle(KrakenSpotWsMessage::Reconnected);
        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![btc_book(None)],
            is_snapshot: true,
        });

        assert!(harness.events().is_empty());

        harness.l2_depths.retire_requests(3);
        let previous = harness.l2_depths.subscription(BTC).unwrap();
        harness
            .l2_depths
            .begin_resync(BTC, previous.generation, previous.snapshot_epoch, 2)
            .unwrap();
        harness.record(2);
        harness.answer(1, None);
        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![btc_book(None)],
            is_snapshot: true,
        });

        assert!(harness.events().is_empty());
        assert!(recovery.gate.lock().is_closed());

        harness.answer(2, None);
        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![btc_book(None)],
            is_snapshot: true,
        });

        assert_eq!(harness.events().len(), 1);
        assert!(recovery.is_accepted());
    }

    #[rstest]
    fn test_l2_update_prunes_levels_beyond_subscribed_depth() {
        let mut harness = L2Harness::new(false);
        harness.subscribe(10, 1);
        harness.answer(1, None);

        let snapshot = KrakenWsBookData {
            symbol: Ustr::from("BTC/USD"),
            bids: Some(
                (0..10)
                    .map(|i| book_level(Decimal::from(100 - i), Decimal::ONE))
                    .collect(),
            ),
            asks: Some(
                (0..10)
                    .map(|i| book_level(Decimal::from(101 + i), Decimal::ONE))
                    .collect(),
            ),
            checksum: Some(0),
            timestamp: "2024-01-01T00:00:00Z".parse().unwrap(),
        };

        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![snapshot],
            is_snapshot: true,
        });

        let DataEvent::Data(Data::BookDeltas(snapshot_deltas)) = harness
            .receiver
            .try_recv()
            .expect("expected snapshot deltas")
        else {
            panic!("expected snapshot deltas");
        };

        assert_eq!(snapshot_deltas.deltas.len(), 21);
        assert_eq!(snapshot_deltas.deltas[0].action, BookAction::Clear);
        assert!(RecordFlag::F_LAST.matches(snapshot_deltas.deltas.last().unwrap().flags));

        let bid_update = KrakenWsBookData {
            symbol: Ustr::from("BTC/USD"),
            bids: Some(vec![book_level(dec!(100.5), Decimal::ONE)]),
            asks: Some(vec![]),
            checksum: Some(0),
            timestamp: "2024-01-01T00:00:01Z".parse().unwrap(),
        };

        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![bid_update],
            is_snapshot: false,
        });

        let DataEvent::Data(Data::BookDeltas(bid_update_deltas)) = harness
            .receiver
            .try_recv()
            .expect("expected bid update deltas")
        else {
            panic!("expected bid update deltas");
        };

        assert_eq!(bid_update_deltas.deltas.len(), 2);
        assert_eq!(bid_update_deltas.deltas[0].action, BookAction::Update);
        assert_eq!(bid_update_deltas.deltas[1].action, BookAction::Delete);
        assert_eq!(bid_update_deltas.deltas[1].order.price, Price::from("91.0"));
        assert!(RecordFlag::F_LAST.matches(bid_update_deltas.deltas[1].flags));

        let ask_update = KrakenWsBookData {
            symbol: Ustr::from("BTC/USD"),
            bids: Some(vec![]),
            asks: Some(vec![book_level(dec!(100.6), Decimal::ONE)]),
            checksum: Some(0),
            timestamp: "2024-01-01T00:00:02Z".parse().unwrap(),
        };

        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![ask_update],
            is_snapshot: false,
        });

        let DataEvent::Data(Data::BookDeltas(ask_update_deltas)) = harness
            .receiver
            .try_recv()
            .expect("expected ask update deltas")
        else {
            panic!("expected ask update deltas");
        };

        assert_eq!(ask_update_deltas.deltas.len(), 2);
        assert_eq!(ask_update_deltas.deltas[0].action, BookAction::Update);
        assert_eq!(ask_update_deltas.deltas[1].action, BookAction::Delete);
        assert_eq!(
            ask_update_deltas.deltas[1].order.price,
            Price::from("110.0")
        );
        assert!(RecordFlag::F_LAST.matches(ask_update_deltas.deltas[1].flags));

        let book = harness
            .l2_books
            .books
            .get(&make_instrument().id())
            .expect("expected shadow book");
        assert_eq!(book.bids(None).count(), 10);
        assert_eq!(book.asks(None).count(), 10);
        assert_eq!(book.best_bid_price(), Some(Price::from("100.5")));
        assert_eq!(book.best_ask_price(), Some(Price::from("100.6")));
        assert!(harness.receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_spot_data_client_start_stop() {
        setup_test_env();
        let config = KrakenDataClientConfig::default();
        let mut client = KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();

        assert!(client.start().is_ok());
        assert!(client.stop().is_ok());
        assert!(client.is_disconnected());
    }

    fn book_level(price: Decimal, qty: Decimal) -> KrakenWsBookLevel {
        KrakenWsBookLevel { price, qty }
    }

    fn make_spyx_tokenized() -> TokenizedAsset {
        use nautilus_model::enums::{AssetClass, CurrencyType};

        TokenizedAsset::builder()
            .instrument_id(InstrumentId::from("SPYx/USD.KRAKEN"))
            .raw_symbol(Symbol::new("SPYxUSD"))
            .asset_class(AssetClass::Equity)
            .base_currency(Currency::new("SPYx", 8, 0, "SPYx", CurrencyType::Crypto))
            .quote_currency(Currency::USD())
            .price_precision(2)
            .size_precision(8)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00000001"))
            .ts_event(UnixNanos::new(1_700_000_000_000_000_000))
            .ts_init(UnixNanos::new(1_700_000_000_000_000_000))
            .build()
            .unwrap()
    }

    fn spyx_asset_pairs_router() -> Router {
        use axum::{extract::Query, routing::get};
        use serde_json::json;

        Router::new().route(
            "/0/public/AssetPairs",
            get(
                move |Query(params): Query<std::collections::HashMap<String, String>>| async move {
                    if params.get("aclass_base").map(String::as_str) == Some("tokenized_asset") {
                        return Json(json!({
                            "error": [],
                            "result": {
                                "SPYxUSD": {
                                    "altname": "SPYxUSD",
                                    "wsname": "SPYx/USD",
                                    "aclass_base": "tokenized_asset",
                                    "base": "SPYx",
                                    "aclass_quote": "currency",
                                    "quote": "ZUSD",
                                    "pair_decimals": 2,
                                    "cost_decimals": 5,
                                    "lot_decimals": 8,
                                    "lot_multiplier": 1,
                                    "leverage_buy": [],
                                    "leverage_sell": [],
                                    "fees": [[0, 0.25]],
                                    "fees_maker": [[0, 0.10]],
                                    "fee_volume_currency": "ZUSD",
                                    "margin_call": 80,
                                    "margin_stop": 40,
                                    "ordermin": "0.001",
                                    "tick_size": "0.01",
                                    "status": "online"
                                }
                            }
                        }));
                    }

                    Json(json!({
                        "error": [],
                        "result": {
                            "XXBTZUSD": {
                                "altname": "XBTUSD",
                                "wsname": "XBT/USD",
                                "aclass_base": "currency",
                                "base": "XXBT",
                                "aclass_quote": "currency",
                                "quote": "ZUSD",
                                "pair_decimals": 1,
                                "cost_decimals": 5,
                                "lot_decimals": 8,
                                "lot_multiplier": 1,
                                "leverage_buy": [],
                                "leverage_sell": [],
                                "fees": [[0, 0.25]],
                                "fees_maker": [[0, 0.10]],
                                "fee_volume_currency": "ZUSD",
                                "margin_call": 80,
                                "margin_stop": 40,
                                "ordermin": "0.0001",
                                "tick_size": "0.1",
                                "status": "online"
                            }
                        }
                    }))
                },
            ),
        )
    }

    #[rstest]
    #[tokio::test]
    async fn test_connect_bootstraps_tokenized_ws_precision_before_publishing() {
        use futures_util::SinkExt;
        use nautilus_common::live::runner::replace_data_event_sender;
        use nautilus_model::{data::BookOrder, enums::OrderSide, orderbook::OrderBook};
        use serde_json::{Value, json};
        use tokio_tungstenite::tungstenite::Message;

        use crate::websocket::spot_v2::level_2::compute_checksum;

        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let http_server = tokio::spawn(async move {
            axum::serve(http_listener, spyx_asset_pairs_router())
                .await
                .unwrap();
        });

        let spyx_id = InstrumentId::from("SPYx/USD.KRAKEN");
        let mut expected_book = OrderBook::new(spyx_id, BookType::L2_MBP);
        let ts = UnixNanos::new(1_700_000_000_000_000_000);
        expected_book.add(
            BookOrder::new(
                OrderSide::Buy,
                Price::from("729.04123"),
                Quantity::from("1.25000000"),
                1,
            ),
            0,
            1,
            ts,
        );
        expected_book.add(
            BookOrder::new(
                OrderSide::Sell,
                Price::from("729.05456"),
                Quantity::from("2.50000000"),
                2,
            ),
            0,
            2,
            ts,
        );
        let mut checksum_buf = String::new();
        let mut checksum_scratch = String::new();
        let expected_checksum = compute_checksum(
            &expected_book,
            5,
            6,
            &mut checksum_buf,
            &mut checksum_scratch,
        );

        let ws_server = tokio::spawn(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();

            while let Some(Ok(frame)) = socket.next().await {
                if !frame.is_text() {
                    continue;
                }

                let req: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                let channel = req["params"]["channel"].as_str().unwrap_or("");
                let req_id = req["req_id"].as_u64().unwrap();

                if channel == "instrument" {
                    assert_eq!(req["params"]["include_tokenized_assets"], json!(true));
                    assert_eq!(req["params"]["snapshot"], json!(true));

                    let ack = json!({
                        "method": "subscribe",
                        "req_id": req_id,
                        "success": true,
                        "result": {"channel": "instrument", "snapshot": true}
                    });
                    socket.send(Message::text(ack.to_string())).await.unwrap();

                    let snapshot = json!({
                        "channel": "instrument",
                        "type": "snapshot",
                        "data": {
                            "assets": [],
                            "pairs": [{
                                "symbol": "SPYx/USD",
                                "price_precision": 2,
                                "ws_display_price_precision": 5,
                                "qty_precision": 6,
                                "qty_increment": 0.000001
                            }]
                        }
                    });
                    socket
                        .send(Message::text(snapshot.to_string()))
                        .await
                        .unwrap();
                } else if channel == "book" {
                    let ack = json!({
                        "method": "subscribe",
                        "req_id": req_id,
                        "success": true,
                        "result": {"channel": "book", "symbol": "SPYx/USD", "depth": 10}
                    });
                    socket.send(Message::text(ack.to_string())).await.unwrap();

                    let book_snap = json!({
                        "channel": "book",
                        "type": "snapshot",
                        "data": [{
                            "symbol": "SPYx/USD",
                            "bids": [{"price": 729.04123, "qty": 1.25}],
                            "asks": [{"price": 729.05456, "qty": 2.5}],
                            "checksum": expected_checksum,
                            "timestamp": "2024-01-01T00:00:00.000000Z"
                        }]
                    });
                    socket
                        .send(Message::text(book_snap.to_string()))
                        .await
                        .unwrap();
                }
            }
        });

        let config = KrakenDataClientConfig {
            base_url: Some(format!("http://{http_addr}")),
            ws_public_url: Some(format!("ws://{ws_addr}")),
            ..KrakenDataClientConfig::default()
        };
        let mut client = KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        client.connect().await.unwrap();

        let mut published_spyx = Vec::new();

        while let Ok(event) = events.try_recv() {
            if let DataEvent::Data(Data::Instrument(inst)) = event
                && inst.id() == spyx_id
            {
                published_spyx.push(inst);
            }
        }

        // Published exactly once, already carrying the 5dp/6dp WS metadata before connect() returns.
        assert_eq!(published_spyx.len(), 1);
        assert_eq!(published_spyx[0].price_precision(), 5);
        assert_eq!(published_spyx[0].price_increment(), Price::from("0.01000"));
        assert_eq!(published_spyx[0].size_precision(), 8);
        assert_eq!(
            published_spyx[0].size_increment(),
            Quantity::from("0.00000100")
        );
        let info = published_spyx[0].info().expect("tokenized metadata");
        assert_eq!(info.get(KRAKEN_QTY_DECIMALS_KEY), Some(&json!(6)));
        assert!(info.get(KRAKEN_WS_PRICE_TS_KEY).is_some());
        assert!(info.get(KRAKEN_WS_QTY_TS_KEY).is_some());

        // Subscribe to L2 book and confirm 5dp/6dp snapshot passes checksum validation directly.
        client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                spyx_id,
                BookType::L2_MBP,
                Some(*KRAKEN_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                std::num::NonZeroUsize::new(10),
                false,
                None,
                None,
            ))
            .unwrap();

        let book_event = tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap();
        let DataEvent::Data(Data::BookDeltas(deltas)) = book_event else {
            panic!("expected L2 book deltas, received: {book_event:?}");
        };
        assert_eq!(deltas.instrument_id, spyx_id);
        assert!(
            deltas
                .deltas
                .iter()
                .any(|d| d.order.price == Price::from("729.04123"))
        );

        client.disconnect().await.unwrap();
        ws_server.abort();
        http_server.abort();
    }

    #[rstest]
    fn test_bootstrap_handoff_preserves_snapshot_after_timeout_and_update_after_snapshot() {
        // Window 1: snapshot arrives after await_initial_instrument_snapshot timed out (rx dropped)
        // but before connect() acquires instrument_publish_lock and publishes self.instruments.
        let mut harness = L2Harness::new(false);
        let spyx = make_spyx_tokenized();
        harness
            .bootstrap_tokenized
            .lock()
            .insert(Ustr::from("SPYx/USD"), spyx.clone());

        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        *harness.initial_instrument_snapshot_tx.lock() = Some(tx);

        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(5),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000001)),
            }],
            is_snapshot: true,
        });

        let mut publish_batch = vec![InstrumentAny::TokenizedAsset(spyx.clone())];
        apply_ws_precisions(&mut publish_batch, &harness.ws_precisions);
        assert_eq!(publish_batch[0].price_precision(), 5);
        assert_eq!(publish_batch[0].price_increment(), Price::from("0.01000"));
        assert_eq!(
            publish_batch[0].size_increment(),
            Quantity::from("0.00000100")
        );

        // Window 2: initial snapshot signals connect(), then a follow-up update arrives before
        // connect() acquires instrument_publish_lock and publishes self.instruments.
        let mut harness2 = L2Harness::new(false);
        harness2
            .bootstrap_tokenized
            .lock()
            .insert(Ustr::from("SPYx/USD"), spyx.clone());
        let (tx2, mut rx2) = tokio::sync::oneshot::channel();
        *harness2.initial_instrument_snapshot_tx.lock() = Some(tx2);

        harness2.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(5),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000001)),
            }],
            is_snapshot: true,
        });
        assert!(matches!(rx2.try_recv(), Ok(Ok(()))));

        // Immediate update before connect() publishes upgrades display precision to 6dp.
        harness2.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: None,
                ws_display_price_precision: Some(6),
                qty_precision: None,
                qty_increment: None,
            }],
            is_snapshot: false,
        });

        let mut publish_batch2 = vec![InstrumentAny::TokenizedAsset(spyx)];
        apply_ws_precisions(&mut publish_batch2, &harness2.ws_precisions);
        assert_eq!(publish_batch2[0].price_precision(), 6);
        assert_eq!(publish_batch2[0].price_increment(), Price::from("0.010000"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_connect_tokenized_snapshot_timeout_falls_back_and_recovers_late() {
        use futures_util::SinkExt;
        use nautilus_common::live::runner::replace_data_event_sender;
        use serde_json::{Value, json};
        use tokio_tungstenite::tungstenite::Message;

        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let http_server = tokio::spawn(async move {
            axum::serve(http_listener, spyx_asset_pairs_router())
                .await
                .unwrap();
        });

        let (release_late_snapshot, late_snapshot_rx) = tokio::sync::oneshot::channel::<()>();

        let ws_server = tokio::spawn(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();

            if let Some(Ok(frame)) = socket.next().await {
                let req: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(req["params"]["channel"], "instrument");
                let ack = json!({
                    "method": "subscribe",
                    "req_id": req["req_id"],
                    "success": true,
                    "result": {"channel": "instrument", "snapshot": true}
                });
                socket.send(Message::text(ack.to_string())).await.unwrap();

                let _ = late_snapshot_rx.await;
                let snapshot = json!({
                    "channel": "instrument",
                    "type": "snapshot",
                    "data": {
                        "assets": [],
                        "pairs": [{
                            "symbol": "SPYx/USD",
                            "price_precision": 2,
                            "ws_display_price_precision": 5,
                            "qty_precision": 6,
                            "qty_increment": 0.000001
                        }]
                    }
                });
                socket
                    .send(Message::text(snapshot.to_string()))
                    .await
                    .unwrap();
            }

            let _ = socket.next().await;
        });

        let config = KrakenDataClientConfig {
            base_url: Some(format!("http://{http_addr}")),
            ws_public_url: Some(format!("ws://{ws_addr}")),
            ..KrakenDataClientConfig::default()
        };
        let mut client = KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        client.set_instrument_snapshot_timeout(Duration::from_millis(50));
        client.connect().await.unwrap();

        let spyx_id = InstrumentId::from("SPYx/USD.KRAKEN");
        assert_eq!(
            client.get_instrument(&spyx_id).unwrap().price_precision(),
            2
        );

        // Drain initial REST publish events, then release the late WS instrument snapshot.
        while events.try_recv().is_ok() {}
        let _ = release_late_snapshot.send(());

        let updated = tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap();
        let DataEvent::Data(Data::Instrument(inst)) = updated else {
            panic!("expected updated tokenized instrument, received: {updated:?}");
        };
        assert_eq!(inst.id(), spyx_id);
        assert_eq!(inst.price_precision(), 5);
        assert_eq!(
            client.get_instrument(&spyx_id).unwrap().price_precision(),
            5
        );

        client.disconnect().await.unwrap();
        ws_server.abort();
        http_server.abort();
    }

    #[rstest]
    fn test_tokenized_mid_session_precision_update_resyncs_active_l2_book_and_rest_refresh() {
        let mut harness = L2Harness::new(false);
        let spyx = InstrumentAny::TokenizedAsset(make_spyx_tokenized());
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        harness.l2_depths.insert("SPYx/USD", 10, 1);
        harness
            .book_requests
            .lock()
            .insert(1, BookRequest::new(Ustr::from("SPYx/USD")));
        harness.handle(KrakenSpotWsMessage::SubscriptionAck {
            req_id: Some(1),
            symbol: None,
            success: true,
            error: None,
        });
        harness.handle(KrakenSpotWsMessage::Book {
            data: vec![KrakenWsBookData {
                symbol: Ustr::from("SPYx/USD"),
                bids: Some(vec![book_level(dec!(729.04), dec!(1.0))]),
                asks: Some(vec![book_level(dec!(729.05), dec!(1.0))]),
                checksum: None,
                timestamp: "2024-01-01T00:00:00Z".parse().unwrap(),
            }],
            is_snapshot: true,
        });
        let _ = harness.events();

        let resyncs = harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(5),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000001)),
            }],
            is_snapshot: false,
        });

        assert_eq!(resyncs.len(), 1);
        assert_eq!(resyncs[0].instrument_id, spyx_id);

        // Fresh REST snapshot merged with ws_precisions retains the WS-confirmed 5dp/6dp scales.
        let mut rest_refresh = vec![InstrumentAny::TokenizedAsset(make_spyx_tokenized())];
        apply_ws_precisions(&mut rest_refresh, &harness.ws_precisions);
        assert_eq!(rest_refresh[0].price_precision(), 5);
        assert_eq!(rest_refresh[0].price_increment(), Price::from("0.01000"));
        assert_eq!(
            rest_refresh[0]
                .info()
                .and_then(|m| m.get(KRAKEN_QTY_DECIMALS_KEY)),
            Some(&serde_json::json!(6))
        );
    }

    #[rstest]
    fn test_rejected_qty_increment_does_not_poison_ws_precisions_on_rest_refresh() {
        let mut harness = L2Harness::new(false);
        let spyx = InstrumentAny::TokenizedAsset(make_spyx_tokenized());
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        // First confirm valid WS precisions (5dp price, 6dp qty, 0.000001 qty_increment).
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(5),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000001)),
            }],
            is_snapshot: false,
        });
        assert_eq!(
            harness
                .instruments
                .load()
                .get(&spyx_id)
                .unwrap()
                .price_precision(),
            5
        );

        // Now send a malformed qty_increment whose scale (9) exceeds size_precision (8).
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: None,
                ws_display_price_precision: None,
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000000001)),
            }],
            is_snapshot: false,
        });

        // A subsequent REST refresh must still apply the previously confirmed valid WS precision
        // rather than reverting to the 2-decimal REST default.
        let mut rest_refresh = vec![InstrumentAny::TokenizedAsset(make_spyx_tokenized())];
        apply_ws_precisions(&mut rest_refresh, &harness.ws_precisions);
        assert_eq!(rest_refresh[0].price_precision(), 5);
        assert_eq!(rest_refresh[0].price_increment(), Price::from("0.01000"));
        assert_eq!(
            rest_refresh[0].size_increment(),
            Quantity::from("0.00000100")
        );
    }

    #[rstest]
    fn test_partial_qty_precision_decrease_omitting_increment_rejects_incompatible_increment() {
        let mut harness = L2Harness::new(false);
        let mut spyx = make_spyx_tokenized();
        spyx.size_precision = 4;
        spyx.size_increment = Quantity::from("0.0001");
        let spyx_id = spyx.id();
        harness
            .instruments
            .insert(spyx_id, InstrumentAny::TokenizedAsset(spyx.clone()));

        // First expand size precision to 6 with qty_increment = 0.000001.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: None,
                ws_display_price_precision: Some(5),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000001)),
            }],
            is_snapshot: false,
        });
        assert_eq!(
            harness
                .instruments
                .load()
                .get(&spyx_id)
                .unwrap()
                .size_precision(),
            6
        );

        // Now send a partial decrease to qty_precision=2 omitting qty_increment. Retaining
        // 0.000001 (scale 6) is incompatible with qty_precision=2 and REST lot_decimals=4, so
        // it must be rejected before committing to ws_precisions.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: None,
                ws_display_price_precision: None,
                qty_precision: Some(2),
                qty_increment: None,
            }],
            is_snapshot: false,
        });

        let mut rest_refresh = vec![InstrumentAny::TokenizedAsset(spyx.clone())];
        apply_ws_precisions(&mut rest_refresh, &harness.ws_precisions);
        assert_eq!(rest_refresh[0].size_precision(), 6);
        assert_eq!(rest_refresh[0].size_increment(), Quantity::from("0.000001"));

        // A compatible partial decrease (e.g. qty_increment=0.001, then qty_precision 6 -> 4
        // omitting qty_increment) succeeds both live and on the next REST refresh.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: None,
                ws_display_price_precision: None,
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.001)),
            }],
            is_snapshot: false,
        });
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: None,
                ws_display_price_precision: None,
                qty_precision: Some(4),
                qty_increment: None,
            }],
            is_snapshot: false,
        });

        let mut rest_refresh2 = vec![InstrumentAny::TokenizedAsset(spyx)];
        apply_ws_precisions(&mut rest_refresh2, &harness.ws_precisions);
        assert_eq!(rest_refresh2[0].size_precision(), 4);
        assert_eq!(rest_refresh2[0].size_increment(), Quantity::from("0.0010"));
    }

    #[rstest]
    fn test_partial_ws_precision_update_preserves_display_scale_and_omitted_qty_increment() {
        let mut harness = L2Harness::new(false);
        let spyx = InstrumentAny::TokenizedAsset(make_spyx_tokenized());
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        // Confirm 5dp display scale and a non-unit qty_increment of 0.000005.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(5),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000005)),
            }],
            is_snapshot: false,
        });

        // A partial update with only price_precision=2 and qty_precision=6 (omitting
        // ws_display_price_precision and qty_increment) must preserve both confirmed values.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: None,
                qty_precision: Some(6),
                qty_increment: None,
            }],
            is_snapshot: false,
        });

        let loaded = harness.instruments.load();
        let current = loaded.get(&spyx_id).unwrap();
        assert_eq!(current.price_precision(), 5);
        assert_eq!(current.price_increment(), Price::from("0.01000"));
        assert_eq!(current.size_increment(), Quantity::from("0.00000500"));
    }

    #[rstest]
    fn test_ws_precision_update_allows_overlapping_rest_refresh_with_changed_tick() {
        let mut harness = L2Harness::new(false);
        let mut initial = make_spyx_tokenized();
        initial.ts_init = UnixNanos::new(100);
        initial.ts_event = UnixNanos::new(100);
        let spyx_id = initial.id();
        harness
            .instruments
            .insert(spyx_id, InstrumentAny::TokenizedAsset(initial));

        // WS precision update arrives at t=1_700_000_000_000_000_000 while a REST refresh started
        // earlier at t=150 (with a new order tick of 0.05) is still in flight.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(5),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000001)),
            }],
            is_snapshot: false,
        });

        // Now the overlapping REST refresh (ts_init=150, new tick=0.05) finishes and runs
        // through apply_ws_precisions + apply_instrument_definitions.
        let mut refreshed = make_spyx_tokenized();
        refreshed.price_increment = Price::from("0.05");
        refreshed.ts_init = UnixNanos::new(150);
        refreshed.ts_event = UnixNanos::new(150);
        let mut batch = vec![InstrumentAny::TokenizedAsset(refreshed)];
        apply_ws_precisions(&mut batch, &harness.ws_precisions);
        apply_instrument_definitions(|_| {}, &harness.instruments, &harness.sender, &batch, false);

        let loaded = harness.instruments.load();
        let updated = loaded.get(&spyx_id).unwrap();
        assert_eq!(updated.price_precision(), 5);
        assert_eq!(updated.price_increment(), Price::from("0.05000"));
        assert_eq!(updated.ts_init(), UnixNanos::new(150));
    }

    #[rstest]
    fn test_precision_update_rescales_buffered_ohlc_bar() {
        use crate::websocket::spot_v2::messages::KrakenWsOhlcData;

        let mut harness = L2Harness::new(false);
        let spyx = InstrumentAny::TokenizedAsset(make_spyx_tokenized());
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        // Buffer an in-progress bar while the instrument is still at 2-decimal REST precision.
        harness.handle(KrakenSpotWsMessage::Ohlc(vec![KrakenWsOhlcData {
            symbol: Ustr::from("SPYx/USD"),
            interval: 1,
            interval_begin: "2024-01-01T00:00:00Z".parse().unwrap(),
            open: dec!(729.04),
            high: dec!(729.10),
            low: dec!(729.00),
            close: dec!(729.05),
            volume: dec!(1.5),
            vwap: dec!(729.04),
            trades: 3,
        }]));

        // Late WS instrument precision update raises SPYx/USD to 5 decimals.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(5),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000001)),
            }],
            is_snapshot: false,
        });

        // Drain the published instrument update, then advance to the next OHLC interval so the
        // buffered bar flushes. Its prices must match the updated 5-decimal instrument precision.
        while harness.receiver.try_recv().is_ok() {}
        harness.handle(KrakenSpotWsMessage::Ohlc(vec![KrakenWsOhlcData {
            symbol: Ustr::from("SPYx/USD"),
            interval: 1,
            interval_begin: "2024-01-01T00:01:00Z".parse().unwrap(),
            open: dec!(729.05123),
            high: dec!(729.10123),
            low: dec!(729.00123),
            close: dec!(729.08123),
            volume: dec!(2.0),
            vwap: dec!(729.06),
            trades: 4,
        }]));

        let event = harness.receiver.try_recv().unwrap();
        let DataEvent::Data(Data::Bar(bar)) = event else {
            panic!("expected flushed bar, received: {event:?}");
        };
        assert_eq!(bar.open.precision, 5);
        assert_eq!(bar.high.precision, 5);
        assert_eq!(bar.low.precision, 5);
        assert_eq!(bar.close.precision, 5);
        assert_eq!(bar.open, Price::from("729.04000"));
        assert_eq!(bar.close, Price::from("729.05000"));
    }

    #[rstest]
    fn test_precision_decrease_drops_inexact_buffered_ohlc_bar_and_keeps_exact() {
        use crate::websocket::spot_v2::messages::KrakenWsOhlcData;

        let mut harness = L2Harness::new(false);
        let spyx = InstrumentAny::TokenizedAsset(make_spyx_tokenized());
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        // Start at 5-decimal display precision.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(5),
                qty_precision: None,
                qty_increment: None,
            }],
            is_snapshot: false,
        });

        while harness.receiver.try_recv().is_ok() {}

        // Buffer two bars: 1-min bar has an inexact 5dp price (729.04123), 5-min bar is exact at 2dp.
        harness.handle(KrakenSpotWsMessage::Ohlc(vec![
            KrakenWsOhlcData {
                symbol: Ustr::from("SPYx/USD"),
                interval: 1,
                interval_begin: "2024-01-01T00:00:00Z".parse().unwrap(),
                open: dec!(729.04123),
                high: dec!(729.10000),
                low: dec!(729.00000),
                close: dec!(729.05000),
                volume: dec!(1.5),
                vwap: dec!(729.04),
                trades: 3,
            },
            KrakenWsOhlcData {
                symbol: Ustr::from("SPYx/USD"),
                interval: 5,
                interval_begin: "2024-01-01T00:00:00Z".parse().unwrap(),
                open: dec!(729.04000),
                high: dec!(729.10000),
                low: dec!(729.00000),
                close: dec!(729.05000),
                volume: dec!(1.5),
                vwap: dec!(729.04),
                trades: 3,
            },
        ]));

        // Decrease display precision from 5 -> 2.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(2),
                qty_precision: None,
                qty_increment: None,
            }],
            is_snapshot: false,
        });

        while harness.receiver.try_recv().is_ok() {}

        // Flush remaining buffered bars: the inexact 1-min bar (729.04123) must have been dropped
        // instead of silently rounded to 729.04, while the exact 5-min bar is kept at 2dp.
        KrakenSpotDataClient::flush_ohlc_buffer(&harness.ohlc_buffer, &harness.sender);

        let event = harness
            .receiver
            .try_recv()
            .expect("expected exact 5-min bar to remain buffered");
        let DataEvent::Data(Data::Bar(bar)) = event else {
            panic!("expected flushed bar, received: {event:?}");
        };
        assert_eq!(bar.bar_type.spec().step.get(), 5);
        assert_eq!(bar.open.precision, 2);
        assert_eq!(bar.open, Price::from("729.04"));
        assert!(harness.receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_unchanged_ws_instrument_snapshot_does_not_republish_and_same_ns_change_advances_ts() {
        let mut harness = L2Harness::new(false);
        let spyx = make_spyx_tokenized();
        let spyx_id = spyx.id();
        harness
            .instruments
            .insert(spyx_id, InstrumentAny::TokenizedAsset(spyx.clone()));

        // Initial WS precision confirmation publishes once.
        let pair_5dp = KrakenWsInstrumentPair {
            symbol: Ustr::from("SPYx/USD"),
            price_precision: Some(2),
            ws_display_price_precision: Some(5),
            qty_precision: Some(6),
            qty_increment: Some(dec!(0.000001)),
        };
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![pair_5dp.clone()],
            is_snapshot: true,
        });
        assert!(matches!(
            harness.receiver.try_recv(),
            Ok(DataEvent::Data(Data::Instrument(_)))
        ));
        let first_price_ts = harness
            .instruments
            .load()
            .get(&spyx_id)
            .unwrap()
            .info()
            .and_then(|i| i.get(KRAKEN_WS_PRICE_TS_KEY))
            .and_then(serde_json::Value::as_u64)
            .unwrap();

        // Identical reconnect WS snapshot must not bump timestamps or republish.
        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![pair_5dp],
            is_snapshot: true,
        });
        assert!(harness.receiver.try_recv().is_err());
        let same_price_ts = harness
            .instruments
            .load()
            .get(&spyx_id)
            .unwrap()
            .info()
            .and_then(|i| i.get(KRAKEN_WS_PRICE_TS_KEY))
            .and_then(serde_json::Value::as_u64)
            .unwrap();
        assert_eq!(same_price_ts, first_price_ts);

        // A real precision change at the same nanosecond must strictly advance price_ts_event.
        let existing = *harness
            .ws_precisions
            .lock()
            .get(&Ustr::from("SPYx/USD"))
            .unwrap();
        let ts_same = existing.price_ts_event.unwrap();
        let changed = merge_ws_precision(
            existing,
            &KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(6),
                qty_precision: None,
                qty_increment: None,
            },
            ts_same,
        )
        .unwrap();
        assert!(changed.price_ts_event.unwrap() > ts_same);

        // During a reconnect bootstrap (when self.instruments still holds the prior session's
        // definition while bootstrap_tokenized holds the new REST snapshot), incoming frames must
        // validate against bootstrap_tokenized and defer publishing to connect().
        let mut new_session_spyx = spyx;
        new_session_spyx.price_increment = Price::from("0.05");
        harness
            .bootstrap_tokenized
            .lock()
            .insert(Ustr::from("SPYx/USD"), new_session_spyx.clone());
        harness.ws_precisions.lock().clear();

        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(6),
                qty_precision: None,
                qty_increment: None,
            }],
            is_snapshot: true,
        });
        assert!(harness.receiver.try_recv().is_err());

        let mut publish_batch = vec![InstrumentAny::TokenizedAsset(new_session_spyx)];
        apply_ws_precisions(&mut publish_batch, &harness.ws_precisions);
        assert_eq!(publish_batch[0].price_precision(), 6);
        assert_eq!(publish_batch[0].price_increment(), Price::from("0.050000"));
    }

    #[rstest]
    fn test_queued_instrument_update_suppressed_after_cancellation() {
        let mut harness = L2Harness::new(false);
        let spyx = InstrumentAny::TokenizedAsset(make_spyx_tokenized());
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        harness.cancellation_token.cancel();

        harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: Ustr::from("SPYx/USD"),
                price_precision: Some(2),
                ws_display_price_precision: Some(5),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000001)),
            }],
            is_snapshot: false,
        });

        assert!(harness.receiver.try_recv().is_err());
        assert_eq!(
            harness
                .instruments
                .load()
                .get(&spyx_id)
                .unwrap()
                .price_precision(),
            2
        );
        assert!(harness.ws_precisions.lock().is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_connect_rejected_instrument_subscription_falls_back_to_rest() {
        use futures_util::SinkExt;
        use nautilus_common::live::runner::replace_data_event_sender;
        use serde_json::{Value, json};
        use tokio_tungstenite::tungstenite::Message;

        let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let http_server = tokio::spawn(async move {
            axum::serve(http_listener, spyx_asset_pairs_router())
                .await
                .unwrap();
        });

        let ws_server = tokio::spawn(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();

            if let Some(Ok(frame)) = socket.next().await {
                let req: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(req["params"]["channel"], "instrument");
                let ack = json!({
                    "method": "subscribe",
                    "req_id": req["req_id"],
                    "success": false,
                    "error": "Channel instrument unavailable"
                });
                socket.send(Message::text(ack.to_string())).await.unwrap();
            }

            let _ = socket.next().await;
        });

        let config = KrakenDataClientConfig {
            base_url: Some(format!("http://{http_addr}")),
            ws_public_url: Some(format!("ws://{ws_addr}")),
            ..KrakenDataClientConfig::default()
        };
        let mut client = KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        // Long timeout proves rejection resolves promptly instead of waiting for timeout.
        client.set_instrument_snapshot_timeout(Duration::from_secs(10));
        tokio::time::timeout(Duration::from_secs(3), client.connect())
            .await
            .expect("connect should not wait for full timeout after rejection")
            .unwrap();

        let spyx_id = InstrumentId::from("SPYx/USD.KRAKEN");
        assert_eq!(
            client.get_instrument(&spyx_id).unwrap().price_precision(),
            2
        );

        client.disconnect().await.unwrap();
        ws_server.abort();
        http_server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_connect_fails_when_transport_inactive_after_snapshot_wait() {
        use nautilus_common::live::runner::replace_data_event_sender;

        let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let http_server = tokio::spawn(async move {
            axum::serve(http_listener, spyx_asset_pairs_router())
                .await
                .unwrap();
        });

        // Accept the first socket, receive the instrument subscribe, then immediately close the
        // socket and stop accepting so the client transitions to reconnecting during snapshot wait.
        let ws_server = tokio::spawn(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = socket.next().await;
            drop(socket);
            drop(ws_listener);
        });

        let config = KrakenDataClientConfig {
            base_url: Some(format!("http://{http_addr}")),
            ws_public_url: Some(format!("ws://{ws_addr}")),
            ..KrakenDataClientConfig::default()
        };
        let mut client = KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap();
        client.set_instrument_snapshot_timeout(Duration::from_millis(250));

        let err = client
            .connect()
            .await
            .expect_err("connect must fail when the transport is no longer active after wait");
        assert!(
            err.to_string().contains("no longer active")
                || err.to_string().contains("stream ended"),
            "unexpected connect error: {err:#}"
        );
        assert!(!client.is_connected());

        ws_server.abort();
        http_server.abort();
    }
}
