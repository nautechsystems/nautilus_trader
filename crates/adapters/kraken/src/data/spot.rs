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

//! Kraken Spot data client implementation.

use std::{
    collections::VecDeque,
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
use indexmap::{IndexMap, IndexSet};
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
use nautilus_network::websocket::SubscriptionState;
use parking_lot::Mutex;
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    apply_instrument_definitions, instrument_definition_changed, instrument_refresh_interval,
};
use crate::{
    book::sync::{BookSyncTracker, spawn_recovery},
    common::{
        consts::{
            KRAKEN_PAIR_DECIMALS_KEY, KRAKEN_QTY_DECIMALS_KEY, KRAKEN_VENUE,
            KRAKEN_WS_PRECISION_KEY,
        },
        lookup_instrument_in_snapshot,
        parse::{ensure_supported_bar_price_type, normalize_spot_symbol},
    },
    config::KrakenDataClientConfig,
    http::{KrakenSpotHttpClient, spot::client::KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND},
    websocket::{
        error::KrakenWsError,
        spot_v2::{
            client::{KrakenSpotWebSocketClient, PendingInstrumentRequest},
            level_2::{BookRequests, L2BookState, L2Depths, L2ResyncRequest, L2Subscription},
            level_3::{
                BookOrderIdHasher, KrakenL3WsMessage,
                runtime::{L3Sink, L3State, process_l3_message},
            },
            messages::{
                KrakenSpotWsMessage, KrakenWsBookData, KrakenWsInstrumentPair, KrakenWsOhlcData,
                KrakenWsTickerData, KrakenWsTradeData,
            },
            parse::{parse_quote_tick, parse_trade_tick, parse_ws_bar},
        },
    },
};

const INSTRUMENT_RETRY_DELAY_INITIAL: Duration = Duration::from_millis(200);
const INSTRUMENT_RETRY_DELAY_MAX: Duration = Duration::from_secs(5);

/// Last fully confirmed WebSocket wire-precision snapshot for a tokenized pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConfirmedWsPrecision {
    ws_display_price_precision: u8,
    qty_precision: u8,
    qty_increment: Option<Decimal>,
    /// Connection epoch in which both scales were confirmed, or `None` after a new message
    /// handler session invalidates the epoch while keeping the last valid scales for REST refresh.
    epoch: Option<u64>,
}

/// Per-epoch accumulator for partial `instrument` updates before both scales are confirmed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StagedWsPrecision {
    epoch: Option<u64>,
    ws_display_price_precision: Option<u8>,
    qty_precision: Option<u8>,
    qty_increment: Option<Decimal>,
}

/// Wire-precision state reported on the Kraken Spot v2 `instrument` channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WsPairPrecision {
    confirmed: Option<ConfirmedWsPrecision>,
    staged: StagedWsPrecision,
}

impl WsPairPrecision {
    fn is_usable(&self, current_epoch: u64) -> bool {
        self.confirmed
            .is_some_and(|confirmed| confirmed.epoch == Some(current_epoch))
    }

    fn invalidate_epoch(&mut self) {
        if let Some(confirmed) = &mut self.confirmed {
            confirmed.epoch = None;
        }
        self.staged = StagedWsPrecision::default();
    }

    fn try_merge(
        &self,
        pair: &KrakenWsInstrumentPair,
        current_epoch: u64,
        is_snapshot: bool,
    ) -> anyhow::Result<Self> {
        let mut staged = if is_snapshot || self.staged.epoch != Some(current_epoch) {
            StagedWsPrecision {
                epoch: Some(current_epoch),
                ..Default::default()
            }
        } else {
            self.staged
        };

        if let Some(price_precision) = pair.ws_display_price_precision {
            if price_precision > FIXED_PRECISION {
                anyhow::bail!(
                    "Kraken WS display price precision {price_precision} exceeds maximum {FIXED_PRECISION}"
                );
            }

            staged.ws_display_price_precision = Some(price_precision);
        }

        if let Some(qty_precision) = pair.qty_precision {
            if qty_precision > FIXED_PRECISION {
                anyhow::bail!(
                    "Kraken WS quantity precision {qty_precision} exceeds maximum {FIXED_PRECISION}"
                );
            }

            staged.qty_precision = Some(qty_precision);
        }

        if let Some(qty_increment) = pair.qty_increment {
            if qty_increment <= Decimal::ZERO {
                anyhow::bail!("Kraken WS qty_increment {qty_increment} must be positive");
            }

            let normalized_scale = qty_increment.normalize().scale();
            if normalized_scale > u32::from(FIXED_PRECISION) {
                anyhow::bail!(
                    "Kraken WS qty_increment {qty_increment} scale {normalized_scale} exceeds maximum {FIXED_PRECISION}"
                );
            }

            if let Some(qty_precision) = staged.qty_precision
                && normalized_scale > u32::from(qty_precision)
            {
                anyhow::bail!(
                    "Kraken WS qty_increment {qty_increment} exceeds qty_precision {qty_precision}"
                );
            }

            let check_precision = staged.qty_precision.unwrap_or(normalized_scale as u8);
            let qty = Quantity::from_decimal_dp(qty_increment, check_precision)
                .context("Invalid Kraken WS qty_increment")?;

            if !qty.is_positive() {
                anyhow::bail!(
                    "Kraken WS qty_increment {qty_increment} rounds to zero at precision {check_precision}"
                );
            }

            staged.qty_increment = Some(qty_increment);
        } else if let (Some(qty_precision), Some(existing_inc)) =
            (pair.qty_precision, staged.qty_increment)
            && existing_inc.normalize().scale() > u32::from(qty_precision)
        {
            // Clear a same-epoch increment only when a newly narrowed qty_precision makes it
            // unrepresentable; valid same-epoch increments remain preserved across partial updates.
            staged.qty_increment = None;
        }

        let confirmed = if let (Some(ws_display_price_precision), Some(qty_precision)) =
            (staged.ws_display_price_precision, staged.qty_precision)
        {
            Some(ConfirmedWsPrecision {
                ws_display_price_precision,
                qty_precision,
                qty_increment: staged.qty_increment,
                epoch: Some(current_epoch),
            })
        } else {
            self.confirmed
        };

        Ok(Self { confirmed, staged })
    }
}

type WsPairPrecisions = Arc<Mutex<AHashMap<Ustr, WsPairPrecision>>>;
type InstrumentRequest = Arc<Mutex<Option<PendingInstrumentRequest>>>;

#[derive(Debug)]
enum PendingTokenizedMessage {
    Ticker {
        data: KrakenWsTickerData,
        ts_init: UnixNanos,
    },
    Trade {
        data: KrakenWsTradeData,
        ts_init: UnixNanos,
    },
    Book {
        data: KrakenWsBookData,
        is_snapshot: bool,
        latest_request: u64,
        ts_init: UnixNanos,
    },
    Ohlc {
        data: KrakenWsOhlcData,
        ts_init: UnixNanos,
    },
}

#[derive(Debug, Default)]
struct TokenizedFeedState {
    epoch: u64,
    pending: AHashMap<Ustr, VecDeque<PendingTokenizedMessage>>,
    retry_cancel: Option<CancellationToken>,
    retry_delay: Option<Duration>,
}

impl TokenizedFeedState {
    fn has_usable_precision(&self, precisions: &WsPairPrecisions, symbol: &Ustr) -> bool {
        precisions
            .lock()
            .get(symbol)
            .is_some_and(|precision| precision.is_usable(self.epoch))
    }

    fn buffer_message(&mut self, symbol: Ustr, msg: PendingTokenizedMessage) {
        let queue = self.pending.entry(symbol).or_default();

        match &msg {
            PendingTokenizedMessage::Book {
                is_snapshot: true, ..
            } => {
                // A newer book snapshot supersedes any older buffered book frames
                queue.retain(|item| !matches!(item, PendingTokenizedMessage::Book { .. }));
            }
            PendingTokenizedMessage::Book {
                is_snapshot: false,
                latest_request,
                ..
            } => {
                let has_matching_snapshot = queue.iter().any(|item| {
                    matches!(
                        item,
                        PendingTokenizedMessage::Book {
                            is_snapshot: true,
                            latest_request: req,
                            ..
                        } if *req == *latest_request
                    )
                });

                if !has_matching_snapshot {
                    return;
                }
            }
            _ => {}
        }

        queue.push_back(msg);
    }

    fn take_pending(&mut self, symbol: &Ustr) -> Option<VecDeque<PendingTokenizedMessage>> {
        self.pending.remove(symbol)
    }

    fn next_retry_delay(&mut self) -> Duration {
        let delay = self.retry_delay.unwrap_or(INSTRUMENT_RETRY_DELAY_INITIAL);
        self.retry_delay = Some((delay * 2).min(INSTRUMENT_RETRY_DELAY_MAX));
        delay
    }

    fn reset_retry_backoff(&mut self) {
        self.retry_delay = None;
    }

    fn on_reconnect(&mut self) {
        self.epoch += 1;
        self.pending.clear();
        self.cancel_retry();
        self.reset_retry_backoff();
    }

    fn cancel_retry(&mut self) {
        if let Some(cancel) = self.retry_cancel.take() {
            cancel.cancel();
        }
    }
}

#[derive(Debug, Default)]
struct SpotMessageOutcome {
    resyncs: Vec<L2ResyncRequest>,
    retry_instrument_epoch: Option<u64>,
}

#[derive(Debug, Default)]
struct InstrumentPairsOutcome {
    ready_symbols: Vec<Ustr>,
    updated_instruments: Vec<InstrumentId>,
}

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
    ws_precisions: WsPairPrecisions,
    instrument_publish_lock: Arc<Mutex<()>>,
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
            instrument_publish_lock: Arc::new(Mutex::new(())),
            data_sender: get_data_event_sender(),
        })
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
                        let precisions = ws_precisions.lock();
                        apply_ws_precisions(&mut snapshot.instruments, &precisions);
                        drop(precisions);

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
        {
            let _publish_guard = self.instrument_publish_lock.lock();
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
        }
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

    fn spawn_message_handler(&mut self) -> anyhow::Result<()> {
        let stream = self.ws.stream().map_err(|e| anyhow::anyhow!("{e}"))?;

        for precision in self.ws_precisions.lock().values_mut() {
            precision.invalidate_epoch();
        }
        let data_sender = self.data_sender.clone();
        let instruments = self.instruments.clone();
        let http = self.http.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let ws_precisions = self.ws_precisions.clone();
        let book_sequence = Arc::new(AtomicU64::new(0));
        let ohlc_buffer: OhlcBuffer = Arc::new(Mutex::new(AHashMap::new()));
        let l2_depths = self.ws.l2_depths_handle();
        let book_requests = self.ws.book_requests_handle();
        let instrument_request = self.ws.instrument_request_handle();
        let subscriptions = self.ws.subscriptions_handle();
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
            let mut tokenized_feed = TokenizedFeedState::default();
            let mut watchdog = tokio::time::interval(Duration::from_millis(100));
            watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                let context = SpotMessageContext {
                    sender: &data_sender,
                    instruments: &instruments,
                    http: Some(&http),
                    instrument_publish_lock: &instrument_publish_lock,
                    cancellation_token: &cancellation_token,
                    ws_precisions: &ws_precisions,
                    book_sequence: &book_sequence,
                    l2_depths: &l2_depths,
                    book_requests: &book_requests,
                    instrument_request: &instrument_request,
                    subscriptions: Some(&subscriptions),
                    ohlc_buffer: &ohlc_buffer,
                    clock,
                };

                tokio::select! {
                    biased;
                    () = cancellation_token.cancelled() => {
                        log::debug!("Spot message handler cancelled");
                        tokenized_feed.cancel_retry();
                        Self::flush_ohlc_buffer(&ohlc_buffer, &data_sender);
                        break;
                    }
                    _ = watchdog.tick() => {
                        let resyncs =
                            Self::check_l2_snapshots(&context, &mut l2_books, &tokenized_feed);
                        Self::spawn_l2_resyncs(&session_spawner, &ws_client, &mut l2_books, snapshot_timeout, resyncs);
                    }
                    msg = stream.next() => {
                        match msg {
                            Some(ws_msg) => {
                                let outcome = Self::handle_ws_message(
                                    ws_msg,
                                    &context,
                                    &mut l2_books,
                                    &mut tokenized_feed,
                                );

                                if let Some(expected_epoch) = outcome.retry_instrument_epoch {
                                    Self::spawn_instrument_subscription_retry(
                                        &session_spawner,
                                        &ws_client,
                                        &cancellation_token,
                                        &mut tokenized_feed,
                                        expected_epoch,
                                    );
                                }

                                Self::spawn_l2_resyncs(
                                    &session_spawner,
                                    &ws_client,
                                    &mut l2_books,
                                    snapshot_timeout,
                                    outcome.resyncs,
                                );
                            }
                            None => {
                                log::debug!("Spot WebSocket stream ended");
                                tokenized_feed.cancel_retry();
                                Self::flush_ohlc_buffer(&ohlc_buffer, &data_sender);
                                break;
                            }
                        }
                    }
                }
            }
        };

        self.session_tasks
            .spawn(future)
            .context("failed to register Kraken Spot message handler")
    }

    fn spawn_instrument_subscription_retry(
        spawner: &TaskSpawner,
        ws_client: &KrakenSpotWebSocketClient,
        session_cancel: &CancellationToken,
        tokenized_feed: &mut TokenizedFeedState,
        expected_epoch: u64,
    ) {
        tokenized_feed.cancel_retry();
        let retry_cancel = CancellationToken::new();
        tokenized_feed.retry_cancel = Some(retry_cancel.clone());
        let initial_delay = tokenized_feed.next_retry_delay();

        let ws_client = ws_client.clone();
        let session_cancel = session_cancel.clone();

        let result = spawner.spawn(async move {
            let mut delay = initial_delay;

            loop {
                tokio::select! {
                    biased;
                    () = session_cancel.cancelled() => return,
                    () = retry_cancel.cancelled() => return,
                    () = tokio::time::sleep(delay) => {}
                }

                if session_cancel.is_cancelled() || retry_cancel.is_cancelled() {
                    return;
                }

                match ws_client
                    .resubscribe_instruments(true, expected_epoch)
                    .await
                {
                    Ok(true) => {
                        log::info!("Retried Kraken Spot instrument subscription");
                        return;
                    }
                    Ok(false) => {
                        log::debug!(
                            "Stopped Kraken Spot instrument retry for superseded epoch {expected_epoch}"
                        );
                        return;
                    }
                    Err(e) => {
                        log::warn!("Failed to retry Kraken Spot instrument subscription: {e}");
                        delay = (delay * 2).min(INSTRUMENT_RETRY_DELAY_MAX);
                    }
                }
            }
        });

        if let Err(e) = result {
            log::debug!("Skipping Kraken Spot instrument retry after shutdown began: {e}");
        }
    }

    fn spawn_l2_resyncs(
        spawner: &TaskSpawner,
        ws_client: &KrakenSpotWebSocketClient,
        books: &mut L2BookState,
        timeout: Duration,
        requests: Vec<L2ResyncRequest>,
    ) {
        for request in requests {
            let id = request.instrument_id;

            let Some(recovery) = books
                .sync
                .get_mut(id)
                .filter(|book| book.position().is_none())
                .and_then(|book| book.claim())
            else {
                continue;
            };

            ws_client.register_l2_recovery(id, request.generation, &recovery);
            let ws_client = ws_client.clone();
            spawn_recovery(spawner, recovery, id, timeout, timeout, move |cancel, _| {
                let ws_client = ws_client.clone();
                async move {
                    ws_client
                        .recover_l2_book(id, request.generation, cancel)
                        .await
                }
            });
        }
    }

    fn check_l2_snapshots(
        context: &SpotMessageContext,
        l2_books: &mut L2BookState,
        tokenized_feed: &TokenizedFeedState,
    ) -> Vec<L2ResyncRequest> {
        let now = Instant::now();
        let held = Self::held_l2_subscriptions(context);
        let instruments = context.instruments.load();

        for &id in held.keys() {
            if let Some(InstrumentAny::TokenizedAsset(asset)) = instruments.get(&id) {
                let symbol = Ustr::from(&normalize_spot_symbol(asset.id.symbol.as_str()));
                if !tokenized_feed.has_usable_precision(context.ws_precisions, &symbol) {
                    l2_books.defer_snapshot_deadline(id, now);
                }
            }
        }

        l2_books.overdue_snapshots(now, &held)
    }

    fn held_l2_subscriptions(
        context: &SpotMessageContext,
    ) -> AHashMap<InstrumentId, L2Subscription> {
        let instruments = context.instruments.load();
        context
            .l2_depths
            .held()
            .into_iter()
            .filter_map(|(symbol, subscription)| {
                lookup_instrument_in_snapshot(&instruments, &symbol)
                    .map(|instrument| (instrument.id(), subscription))
            })
            .collect()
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
        tokenized_feed: &mut TokenizedFeedState,
    ) -> SpotMessageOutcome {
        let mut outcome = SpotMessageOutcome::default();
        if context.cancellation_token.is_cancelled() {
            return outcome;
        }

        let ts_init = context.clock.get_time_ns();

        match msg {
            KrakenSpotWsMessage::Ticker(tickers) => {
                let instruments = context.instruments.load();

                for ticker in tickers {
                    let Some(instrument) =
                        lookup_instrument_in_snapshot(&instruments, ticker.symbol.as_str())
                    else {
                        log::warn!("No instrument for symbol: {}", ticker.symbol);
                        continue;
                    };

                    if Self::should_wait_for_tokenized_precision(
                        instrument,
                        context.ws_precisions,
                        tokenized_feed,
                    ) {
                        let symbol = Ustr::from(&normalize_spot_symbol(ticker.symbol.as_str()));
                        tokenized_feed.buffer_message(
                            symbol,
                            PendingTokenizedMessage::Ticker {
                                data: ticker,
                                ts_init,
                            },
                        );
                        continue;
                    }

                    Self::emit_ticker(&ticker, instrument, context, ts_init);
                }
            }
            KrakenSpotWsMessage::Trade(trades) => {
                let instruments = context.instruments.load();

                for trade in trades {
                    let Some(instrument) =
                        lookup_instrument_in_snapshot(&instruments, trade.symbol.as_str())
                    else {
                        log::warn!("No instrument for symbol: {}", trade.symbol);
                        continue;
                    };

                    if Self::should_wait_for_tokenized_precision(
                        instrument,
                        context.ws_precisions,
                        tokenized_feed,
                    ) {
                        let symbol = Ustr::from(&normalize_spot_symbol(trade.symbol.as_str()));
                        tokenized_feed.buffer_message(
                            symbol,
                            PendingTokenizedMessage::Trade {
                                data: trade,
                                ts_init,
                            },
                        );
                        continue;
                    }

                    Self::emit_trade(&trade, instrument, context, ts_init);
                }
            }
            KrakenSpotWsMessage::Book { data, is_snapshot } => {
                let instruments = context.instruments.load();

                for book in data {
                    let Some(instrument) =
                        lookup_instrument_in_snapshot(&instruments, book.symbol.as_str())
                    else {
                        log::warn!("No instrument for symbol: {}", book.symbol);
                        continue;
                    };

                    if Self::should_wait_for_tokenized_precision(
                        instrument,
                        context.ws_precisions,
                        tokenized_feed,
                    ) {
                        if let Some(sub) = context.l2_depths.subscription(book.symbol.as_str())
                            && l2_books.is_live_request(instrument.id(), sub.latest_request)
                        {
                            let symbol = Ustr::from(&normalize_spot_symbol(book.symbol.as_str()));
                            tokenized_feed.buffer_message(
                                symbol,
                                PendingTokenizedMessage::Book {
                                    data: book,
                                    is_snapshot,
                                    latest_request: sub.latest_request,
                                    ts_init,
                                },
                            );
                        }
                        continue;
                    }

                    Self::process_l2_book_message(
                        &book,
                        instrument,
                        is_snapshot,
                        context,
                        l2_books,
                        ts_init,
                        &mut outcome.resyncs,
                    );
                }
            }
            KrakenSpotWsMessage::Ohlc(ohlc_data) => {
                let instruments = context.instruments.load();

                for ohlc in ohlc_data {
                    let Some(instrument) =
                        lookup_instrument_in_snapshot(&instruments, ohlc.symbol.as_str())
                    else {
                        log::warn!("No instrument for symbol: {}", ohlc.symbol);
                        continue;
                    };

                    if Self::should_wait_for_tokenized_precision(
                        instrument,
                        context.ws_precisions,
                        tokenized_feed,
                    ) {
                        let symbol = Ustr::from(&normalize_spot_symbol(ohlc.symbol.as_str()));
                        tokenized_feed.buffer_message(
                            symbol,
                            PendingTokenizedMessage::Ohlc {
                                data: ohlc,
                                ts_init,
                            },
                        );
                        continue;
                    }

                    Self::emit_ohlc(&ohlc, instrument, context, ts_init);
                }
            }
            KrakenSpotWsMessage::Instrument { pairs, is_snapshot } => {
                tokenized_feed.cancel_retry();
                tokenized_feed.reset_retry_backoff();
                let pairs_outcome = Self::handle_instrument_pairs(
                    &pairs,
                    is_snapshot,
                    context,
                    tokenized_feed.epoch,
                    ts_init,
                );
                let now = Instant::now();

                for instrument_id in pairs_outcome.updated_instruments {
                    let ws_symbol = normalize_spot_symbol(instrument_id.symbol.as_str());

                    if let Some(subscription) = context.l2_depths.subscription(ws_symbol.as_str())
                        && let Some(resync) = l2_books.resync_if_active(
                            instrument_id,
                            subscription,
                            now,
                            "instrument precision updated",
                        )
                    {
                        outcome.resyncs.push(resync);
                    }
                }

                Self::replay_pending_tokenized(
                    &pairs_outcome.ready_symbols,
                    context,
                    l2_books,
                    tokenized_feed,
                    &mut outcome.resyncs,
                );
            }
            KrakenSpotWsMessage::Execution { .. } => {}
            KrakenSpotWsMessage::OrderResponse(_) => {}
            KrakenSpotWsMessage::L3Snapshot(_) => {}
            KrakenSpotWsMessage::L3Update(_) => {}
            KrakenSpotWsMessage::SubscriptionAck {
                req_id,
                symbol,
                success,
                error,
            } => {
                if let Some(ack_req_id) = req_id {
                    let mut instrument_req = context.instrument_request.lock();

                    if let Some(pending) = *instrument_req
                        && pending.req_id == ack_req_id
                    {
                        *instrument_req = None;
                        drop(instrument_req);

                        if success {
                            tokenized_feed.cancel_retry();
                            tokenized_feed.reset_retry_backoff();
                            log::debug!("Kraken Spot instrument subscription confirmed");
                        } else {
                            let reason = error.as_deref().unwrap_or("no reason given");
                            log::warn!(
                                "Kraken rejected the Spot instrument subscription: {reason}"
                            );
                            outcome.retry_instrument_epoch = Some(pending.epoch);
                        }

                        return outcome;
                    }
                }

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
                        outcome.resyncs.extend(Self::handle_book_rejection(
                            context,
                            l2_books,
                            req_id,
                            request,
                            symbol,
                            error.as_deref(),
                        ));
                    }
                    None => {}
                }
            }
            KrakenSpotWsMessage::Reconnected => {
                l2_books.reset_after_reconnect(Instant::now());
                tokenized_feed.on_reconnect();
                log::info!("Spot WebSocket reconnected");
            }
        }

        outcome
    }

    fn should_wait_for_tokenized_precision(
        instrument: &InstrumentAny,
        ws_precisions: &WsPairPrecisions,
        tokenized_feed: &TokenizedFeedState,
    ) -> bool {
        let InstrumentAny::TokenizedAsset(asset) = instrument else {
            return false;
        };

        let symbol = Ustr::from(&normalize_spot_symbol(asset.id.symbol.as_str()));
        !tokenized_feed.has_usable_precision(ws_precisions, &symbol)
    }

    fn emit_ticker(
        ticker: &KrakenWsTickerData,
        instrument: &InstrumentAny,
        context: &SpotMessageContext<'_>,
        ts_init: UnixNanos,
    ) {
        match parse_quote_tick(ticker, instrument, ts_init) {
            Ok(quote) => {
                if let Err(e) = context.sender.send(DataEvent::Data(Data::Quote(quote))) {
                    log::error!("Failed to send quote: {e}");
                }
            }
            Err(e) => log::error!("Failed to parse quote tick: {e}"),
        }
    }

    fn emit_trade(
        trade: &KrakenWsTradeData,
        instrument: &InstrumentAny,
        context: &SpotMessageContext<'_>,
        ts_init: UnixNanos,
    ) {
        match parse_trade_tick(trade, instrument, ts_init) {
            Ok(tick) => {
                if let Err(e) = context.sender.send(DataEvent::Data(Data::Trade(tick))) {
                    log::error!("Failed to send trade: {e}");
                }
            }
            Err(e) => log::error!("Failed to parse trade tick: {e}"),
        }
    }

    fn emit_ohlc(
        ohlc: &KrakenWsOhlcData,
        instrument: &InstrumentAny,
        context: &SpotMessageContext<'_>,
        ts_init: UnixNanos,
    ) {
        let mut buffer = context.ohlc_buffer.lock();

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

    fn process_l2_book_message(
        book: &KrakenWsBookData,
        instrument: &InstrumentAny,
        is_snapshot: bool,
        context: &SpotMessageContext<'_>,
        l2_books: &mut L2BookState,
        ts_init: UnixNanos,
        resyncs: &mut Vec<L2ResyncRequest>,
    ) {
        let sequence = context.book_sequence.load(Ordering::Relaxed);

        match l2_books.process_book(
            book,
            instrument,
            sequence,
            is_snapshot,
            context.l2_depths,
            ts_init,
        ) {
            Ok(book_outcome) => {
                if let Some(batch) = book_outcome.deltas {
                    Self::publish_l2_book(context, book.symbol.as_str(), batch);
                }

                // Keep the latest recovery request for each instrument in the message
                if let Some(request) = book_outcome.resync {
                    match resyncs
                        .iter_mut()
                        .find(|r: &&mut L2ResyncRequest| r.instrument_id == request.instrument_id)
                    {
                        Some(existing) => *existing = request,
                        None => resyncs.push(request),
                    }
                }
            }
            Err(e) => log::error!("Failed to parse book deltas: {e}"),
        }
    }

    fn has_active_subscription(context: &SpotMessageContext<'_>, topics: &[String]) -> bool {
        let Some(subscriptions) = context.subscriptions else {
            return true;
        };

        let active = subscriptions.all_topics();
        topics
            .iter()
            .any(|topic| active.iter().any(|held| held == topic))
    }

    fn replay_pending_tokenized(
        ready_symbols: &[Ustr],
        context: &SpotMessageContext<'_>,
        l2_books: &mut L2BookState,
        tokenized_feed: &mut TokenizedFeedState,
        resyncs: &mut Vec<L2ResyncRequest>,
    ) {
        if ready_symbols.is_empty() || context.cancellation_token.is_cancelled() {
            return;
        }

        let instruments = context.instruments.load();

        for symbol in ready_symbols {
            let Some(pending) = tokenized_feed.take_pending(symbol) else {
                continue;
            };

            let Some(instrument) = lookup_instrument_in_snapshot(&instruments, symbol.as_str())
            else {
                continue;
            };

            for item in pending {
                match item {
                    PendingTokenizedMessage::Ticker { data, ts_init } => {
                        let topics = [
                            format!("quotes:{}", data.symbol),
                            format!("ticker:{}", data.symbol),
                        ];

                        if Self::has_active_subscription(context, &topics) {
                            Self::emit_ticker(&data, instrument, context, ts_init);
                        }
                    }
                    PendingTokenizedMessage::Trade { data, ts_init } => {
                        let topics = [format!("trade:{}", data.symbol)];

                        if Self::has_active_subscription(context, &topics) {
                            Self::emit_trade(&data, instrument, context, ts_init);
                        }
                    }
                    PendingTokenizedMessage::Book {
                        data,
                        is_snapshot,
                        latest_request,
                        ts_init,
                    } => {
                        if context
                            .l2_depths
                            .subscription(data.symbol.as_str())
                            .is_some_and(|sub| sub.latest_request == latest_request)
                        {
                            Self::process_l2_book_message(
                                &data,
                                instrument,
                                is_snapshot,
                                context,
                                l2_books,
                                ts_init,
                                resyncs,
                            );
                        }
                    }
                    PendingTokenizedMessage::Ohlc { data, ts_init } => {
                        let topics = [format!("ohlc:{}:{}", data.symbol, data.interval)];

                        if Self::has_active_subscription(context, &topics) {
                            Self::emit_ohlc(&data, instrument, context, ts_init);
                        }
                    }
                }
            }
        }
    }

    fn handle_instrument_pairs(
        pairs: &[KrakenWsInstrumentPair],
        is_snapshot: bool,
        context: &SpotMessageContext<'_>,
        current_epoch: u64,
        ts_init: UnixNanos,
    ) -> InstrumentPairsOutcome {
        let _publish_guard = context.instrument_publish_lock.lock();
        if context.cancellation_token.is_cancelled() {
            return InstrumentPairsOutcome::default();
        }

        let current = context.instruments.load();
        let mut precisions = context.ws_precisions.lock();
        let mut ready_symbols = IndexSet::new();
        let mut updated_by_id: IndexMap<InstrumentId, InstrumentAny> = IndexMap::new();

        for pair in pairs {
            let symbol = Ustr::from(&normalize_spot_symbol(pair.symbol.as_str()));
            let existing_precision = precisions.get(&symbol).copied().unwrap_or_default();

            let candidate_precision =
                match existing_precision.try_merge(pair, current_epoch, is_snapshot) {
                    Ok(merged) => merged,
                    Err(e) => {
                        log::warn!("Rejecting invalid WS precision update for {symbol}: {e}");
                        continue;
                    }
                };

            match lookup_instrument_in_snapshot(&current, symbol.as_str()) {
                Some(InstrumentAny::TokenizedAsset(cached_asset)) => {
                    if candidate_precision.is_usable(current_epoch)
                        && let Some(confirmed) = candidate_precision.confirmed
                    {
                        let base_asset = match updated_by_id.get(&cached_asset.id) {
                            Some(InstrumentAny::TokenizedAsset(asset)) => asset,
                            _ => cached_asset,
                        };

                        let mut candidate_asset = base_asset.clone();

                        match apply_tokenized_precision(&mut candidate_asset, confirmed) {
                            Ok(_) => {
                                precisions.insert(symbol, candidate_precision);
                                ready_symbols.insert(symbol);

                                let candidate_any = InstrumentAny::TokenizedAsset(candidate_asset);

                                if instrument_definition_changed(
                                    &InstrumentAny::TokenizedAsset(cached_asset.clone()),
                                    &candidate_any,
                                ) {
                                    if let InstrumentAny::TokenizedAsset(mut updated_asset) =
                                        candidate_any
                                    {
                                        let receipt_ts = ts_init.max(cached_asset.ts_init);
                                        updated_asset.ts_event = receipt_ts;
                                        updated_asset.ts_init = receipt_ts;
                                        updated_by_id.insert(
                                            updated_asset.id,
                                            InstrumentAny::TokenizedAsset(updated_asset),
                                        );
                                    }
                                } else {
                                    updated_by_id.shift_remove(&cached_asset.id);
                                }
                            }
                            Err(e) => {
                                log::warn!(
                                    "Rejecting WS precision update for {}: {e}",
                                    cached_asset.id
                                );
                            }
                        }
                    } else {
                        precisions.insert(symbol, candidate_precision);
                    }
                }
                None => {
                    // REST snapshot not published yet; retain validated metadata for connect()
                    precisions.insert(symbol, candidate_precision);

                    if candidate_precision.is_usable(current_epoch) {
                        ready_symbols.insert(symbol);
                    }
                }
                Some(_) => {}
            }
        }

        drop(precisions);

        let updated_instruments: Vec<InstrumentAny> = updated_by_id.into_values().collect();
        let mut updated_ids = Vec::with_capacity(updated_instruments.len());

        if !updated_instruments.is_empty() {
            context.instruments.rcu(|map| {
                for instrument in &updated_instruments {
                    map.insert(instrument.id(), instrument.clone());
                }
            });

            if let Some(http) = context.http {
                http.cache_instruments(&updated_instruments);
            }

            rescale_buffered_ohlc(context.ohlc_buffer, &updated_instruments);

            for instrument in updated_instruments {
                updated_ids.push(instrument.id());

                if let Err(e) = context.sender.send(DataEvent::Data(instrument.into())) {
                    log::error!("Failed to send instrument: {e}");
                }
            }
        }

        InstrumentPairsOutcome {
            ready_symbols: ready_symbols.into_iter().collect(),
            updated_instruments: updated_ids,
        }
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

        let mut snapshot = self
            .http
            .fetch_instruments(None)
            .await
            .context("Failed to load spot instruments")?;

        let session_result = async {
            self.ws
                .connect()
                .await
                .context("Failed to connect spot WebSocket")?;
            self.ws
                .wait_until_active(10.0)
                .await
                .context("Spot WebSocket failed to become active")?;

            self.spawn_message_handler()?;
            self.ws
                .subscribe_instruments(true)
                .await
                .context("Failed to subscribe to Kraken Spot instrument channel")?;
            self.spawn_instrument_refresh()?;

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
            let precisions = self.ws_precisions.lock();
            apply_ws_precisions(&mut snapshot.instruments, &precisions);
            drop(precisions);

            apply_instrument_definitions(
                |accepted| self.http.cache_instrument_snapshot(&snapshot, accepted),
                &self.instruments,
                &self.data_sender,
                &snapshot.instruments,
                true,
            );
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

                    let precisions = ws_precisions.lock();
                    apply_ws_precisions(&mut snapshot.instruments, &precisions);
                    drop(precisions);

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

                    let precisions = ws_precisions.lock();
                    apply_ws_precisions(&mut snapshot.instruments, &precisions);
                    drop(precisions);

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

fn rescale_buffered_ohlc(ohlc_buffer: &OhlcBuffer, updated_instruments: &[InstrumentAny]) {
    let mut buffer = ohlc_buffer.lock();
    if buffer.is_empty() {
        return;
    }

    for instrument in updated_instruments {
        let ws_symbol = Ustr::from(&normalize_spot_symbol(instrument.id().symbol.as_str()));
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();

        for ((bar_symbol, _), (bar, _)) in buffer.iter_mut() {
            if *bar_symbol != ws_symbol
                || (bar.open.precision == price_precision && bar.volume.precision == size_precision)
            {
                continue;
            }

            if let (Ok(open), Ok(high), Ok(low), Ok(close), Ok(volume)) = (
                Price::from_decimal_dp(bar.open.as_decimal(), price_precision),
                Price::from_decimal_dp(bar.high.as_decimal(), price_precision),
                Price::from_decimal_dp(bar.low.as_decimal(), price_precision),
                Price::from_decimal_dp(bar.close.as_decimal(), price_precision),
                Quantity::from_decimal_dp(bar.volume.as_decimal(), size_precision),
            ) {
                *bar = Bar::new(
                    bar.bar_type,
                    open,
                    high,
                    low,
                    close,
                    volume,
                    bar.ts_event,
                    bar.ts_init,
                );
            }
        }
    }
}

fn apply_ws_precisions(
    instruments: &mut [InstrumentAny],
    precisions: &AHashMap<Ustr, WsPairPrecision>,
) {
    if precisions.is_empty() {
        return;
    }

    for instrument in instruments {
        let InstrumentAny::TokenizedAsset(asset) = instrument else {
            continue;
        };

        let symbol = Ustr::from(&normalize_spot_symbol(asset.id.symbol.as_str()));
        let Some(confirmed) = precisions.get(&symbol).and_then(|entry| entry.confirmed) else {
            continue;
        };

        if let Err(e) = apply_tokenized_precision(asset, confirmed) {
            log::warn!("Failed to apply WS precision for {}: {e}", asset.id);
        }
    }
}

fn apply_tokenized_precision(
    asset: &mut TokenizedAsset,
    precision: ConfirmedWsPrecision,
) -> anyhow::Result<bool> {
    let mut updated_info: IndexMap<String, serde_json::Value> = asset
        .info
        .iter()
        .flat_map(Params::borrowed_entries)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let tick_decimal = asset.price_increment.as_decimal().normalize();
    let tick_precision = u8::try_from(tick_decimal.scale())
        .context("Invalid tokenized asset price_increment scale")?;

    // Raise `asset.price_precision` to Kraken's WS display scale (never below the tick's own
    // precision) so published quotes, trades, bars, book deltas, and fills match the instrument
    // definition. Keep `price_increment` at the REST tick value (e.g. `0.01`), and record
    // `KRAKEN_PAIR_DECIMALS_KEY` when Kraken's display scale differs (for example if it drops
    // below the tick precision) so L2 checksums continue validating at the wire scale.
    let ws_price_precision = precision.ws_display_price_precision;
    if ws_price_precision > FIXED_PRECISION {
        anyhow::bail!(
            "Kraken WS display price precision {ws_price_precision} for {} exceeds maximum {FIXED_PRECISION}",
            asset.id
        );
    }

    let new_price_precision = ws_price_precision.max(tick_precision);
    let new_price_increment = Price::from_decimal_dp(tick_decimal, new_price_precision)?;

    if ws_price_precision == new_price_precision {
        updated_info.shift_remove(KRAKEN_PAIR_DECIMALS_KEY);
    } else {
        updated_info.insert(
            KRAKEN_PAIR_DECIMALS_KEY.to_string(),
            serde_json::Value::from(u64::from(ws_price_precision)),
        );
    }

    // Keep `asset.size_precision` at least as fine as REST `lot_decimals` so existing
    // `TradesHistory` fills retain their exact quantities, while storing Kraken's WS quantity
    // wire scale under `KRAKEN_QTY_DECIMALS_KEY` for L2 checksums.
    let qty_precision = precision.qty_precision;
    if qty_precision > FIXED_PRECISION {
        anyhow::bail!(
            "Kraken WS quantity precision {qty_precision} for {} exceeds maximum {FIXED_PRECISION}",
            asset.id
        );
    }

    let new_size_precision = asset.size_precision.max(qty_precision);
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
    if normalized_scale > u32::from(new_size_precision) {
        anyhow::bail!(
            "Kraken WS qty_increment {candidate_increment} for {} exceeds size_precision {new_size_precision}",
            asset.id
        );
    }

    let new_size_increment = Quantity::from_decimal_dp(candidate_increment, new_size_precision)?;
    if !new_size_increment.is_positive() {
        anyhow::bail!(
            "Kraken WS qty_increment {candidate_increment} for {} rounds to zero at precision {new_size_precision}",
            asset.id
        );
    }

    if qty_precision == new_size_precision {
        updated_info.shift_remove(KRAKEN_QTY_DECIMALS_KEY);
    } else {
        updated_info.insert(
            KRAKEN_QTY_DECIMALS_KEY.to_string(),
            serde_json::Value::from(u64::from(qty_precision)),
        );
    }

    updated_info.insert(
        KRAKEN_WS_PRECISION_KEY.to_string(),
        serde_json::Value::Bool(true),
    );

    let new_info = Some(Params::new(updated_info));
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

struct SpotMessageContext<'a> {
    sender: &'a EventSender<DataEvent>,
    instruments: &'a Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    http: Option<&'a KrakenSpotHttpClient>,
    instrument_publish_lock: &'a Arc<Mutex<()>>,
    cancellation_token: &'a CancellationToken,
    ws_precisions: &'a WsPairPrecisions,
    book_sequence: &'a Arc<AtomicU64>,
    l2_depths: &'a L2Depths,
    book_requests: &'a BookRequests,
    instrument_request: &'a InstrumentRequest,
    subscriptions: Option<&'a SubscriptionState>,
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
        enums::{AssetClass, BookAction, CurrencyType, OrderSide, RecordFlag},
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
        http: Option<KrakenSpotHttpClient>,
        instrument_publish_lock: Arc<Mutex<()>>,
        cancellation_token: CancellationToken,
        ws_precisions: WsPairPrecisions,
        book_sequence: Arc<AtomicU64>,
        l2_depths: L2Depths,
        book_requests: BookRequests,
        instrument_request: InstrumentRequest,
        subscriptions: Option<SubscriptionState>,
        ohlc_buffer: OhlcBuffer,
        clock: &'static AtomicTime,
        l2_books: L2BookState,
        tokenized_feed: TokenizedFeedState,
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
                http: None,
                instrument_publish_lock: Arc::new(Mutex::new(())),
                cancellation_token: CancellationToken::new(),
                ws_precisions: Arc::new(Mutex::new(AHashMap::new())),
                book_sequence: Arc::new(AtomicU64::new(0)),
                l2_depths: L2Depths::default(),
                book_requests: Arc::new(Mutex::new(AHashMap::new())),
                instrument_request: Arc::new(Mutex::new(None)),
                subscriptions: None,
                ohlc_buffer: Arc::new(Mutex::new(AHashMap::new())),
                clock: Box::leak(Box::new(AtomicTime::new(false, start))),
                l2_books: L2BookState::new(validate_checksum),
                tokenized_feed: TokenizedFeedState::default(),
            }
        }

        fn handle_outcome(&mut self, msg: KrakenSpotWsMessage) -> SpotMessageOutcome {
            let context = SpotMessageContext {
                sender: &self.sender,
                instruments: &self.instruments,
                http: self.http.as_ref(),
                instrument_publish_lock: &self.instrument_publish_lock,
                cancellation_token: &self.cancellation_token,
                ws_precisions: &self.ws_precisions,
                book_sequence: &self.book_sequence,
                l2_depths: &self.l2_depths,
                book_requests: &self.book_requests,
                instrument_request: &self.instrument_request,
                subscriptions: self.subscriptions.as_ref(),
                ohlc_buffer: &self.ohlc_buffer,
                clock: self.clock,
            };

            KrakenSpotDataClient::handle_ws_message(
                msg,
                &context,
                &mut self.l2_books,
                &mut self.tokenized_feed,
            )
        }

        fn handle(&mut self, msg: KrakenSpotWsMessage) -> Vec<L2ResyncRequest> {
            self.handle_outcome(msg).resyncs
        }

        fn check_snapshots(&mut self) -> Vec<L2ResyncRequest> {
            let context = SpotMessageContext {
                sender: &self.sender,
                instruments: &self.instruments,
                http: self.http.as_ref(),
                instrument_publish_lock: &self.instrument_publish_lock,
                cancellation_token: &self.cancellation_token,
                ws_precisions: &self.ws_precisions,
                book_sequence: &self.book_sequence,
                l2_depths: &self.l2_depths,
                book_requests: &self.book_requests,
                instrument_request: &self.instrument_request,
                subscriptions: self.subscriptions.as_ref(),
                ohlc_buffer: &self.ohlc_buffer,
                clock: self.clock,
            };

            KrakenSpotDataClient::check_l2_snapshots(
                &context,
                &mut self.l2_books,
                &self.tokenized_feed,
            )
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
            instruments: &harness.instruments,
            http: None,
            instrument_publish_lock: &harness.instrument_publish_lock,
            cancellation_token: &harness.cancellation_token,
            ws_precisions: &harness.ws_precisions,
            book_sequence: &harness.book_sequence,
            l2_depths: &harness.l2_depths,
            book_requests: &harness.book_requests,
            instrument_request: &harness.instrument_request,
            subscriptions: None,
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

        KrakenSpotDataClient::spawn_l2_resyncs(
            &client.session_tasks.spawner().unwrap(),
            &client.ws,
            &mut harness.l2_books,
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

    fn make_tokenized_spyx_at(pair_decimals_info: Option<u64>, ts: UnixNanos) -> InstrumentAny {
        let info = pair_decimals_info.map(|scale| {
            let mut map = IndexMap::new();
            map.insert(
                KRAKEN_PAIR_DECIMALS_KEY.to_string(),
                serde_json::Value::from(scale),
            );
            Params::new(map)
        });

        InstrumentAny::TokenizedAsset(
            TokenizedAsset::builder()
                .instrument_id(InstrumentId::from("SPYx/USD.KRAKEN"))
                .raw_symbol(Symbol::new("SPYxUSD"))
                .asset_class(AssetClass::Equity)
                .base_currency(crate::common::parse::get_currency("SPYx"))
                .quote_currency(Currency::USD())
                .price_precision(2)
                .size_precision(8)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.00000001"))
                .maybe_info(info)
                .ts_event(ts)
                .ts_init(ts)
                .build()
                .unwrap(),
        )
    }

    fn make_tokenized_spyx(pair_decimals_info: Option<u64>) -> InstrumentAny {
        make_tokenized_spyx_at(pair_decimals_info, UnixNanos::default())
    }

    fn wire_checksum_for_level(
        ask_price: Decimal,
        ask_qty: Decimal,
        bid_price: Decimal,
        bid_qty: Decimal,
        price_scale: u8,
        qty_scale: u8,
    ) -> u32 {
        use crate::websocket::spot_v2::checksum::{crc32_ieee, push_scaled};

        let mut buf = String::new();
        let mut scratch = String::new();
        push_scaled(&mut buf, &mut scratch, ask_price, price_scale);
        push_scaled(&mut buf, &mut scratch, ask_qty, qty_scale);
        push_scaled(&mut buf, &mut scratch, bid_price, price_scale);
        push_scaled(&mut buf, &mut scratch, bid_qty, qty_scale);
        crc32_ieee(buf.as_bytes())
    }

    fn subscribe_spyx_book(harness: &mut L2Harness, req_id: u64) {
        let spyx_symbol = Ustr::from("SPYx/USD");
        harness.l2_depths.insert(spyx_symbol.as_str(), 10, req_id);
        harness
            .book_requests
            .lock()
            .insert(req_id, BookRequest::new(spyx_symbol));
        assert!(
            harness
                .handle(KrakenSpotWsMessage::SubscriptionAck {
                    req_id: Some(req_id),
                    symbol: None,
                    success: true,
                    error: None,
                })
                .is_empty()
        );
    }

    #[rstest]
    fn test_tokenized_asset_preserves_order_tick_and_eight_decimal_fills() {
        use nautilus_model::identifiers::AccountId;

        use crate::{
            common::{
                enums::{KrakenOrderSide, KrakenOrderType},
                parse::parse_fill_report,
            },
            http::models::SpotTrade,
            websocket::spot_v2::messages::{KrakenWsOhlcData, KrakenWsTradeData},
        };

        let mut harness = L2Harness::new(true);
        let spyx = make_tokenized_spyx(Some(3));
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        // Regular CurrencyPair whose `pair_decimals` (5) is finer than its tick (0.0001 / 4dp)
        let mut req_info = IndexMap::new();
        req_info.insert(KRAKEN_PAIR_DECIMALS_KEY.to_string(), serde_json::json!(5));
        let req = InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(InstrumentId::from("REQ/USD.KRAKEN"))
                .raw_symbol(Symbol::new("REQUSD"))
                .base_currency(Currency::new("REQ", 8, 0, "REQ", CurrencyType::Crypto))
                .quote_currency(Currency::USD())
                .price_precision(4)
                .size_precision(8)
                .price_increment(Price::from("0.0001"))
                .size_increment(Quantity::from("0.00000001"))
                .info(Params::new(req_info))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );
        harness.instruments.insert(req.id(), req);

        let btc_before = harness
            .instruments
            .load()
            .get(&make_instrument().id())
            .cloned()
            .unwrap();

        let spyx_symbol = Ustr::from("SPYx/USD");
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![
                        KrakenWsInstrumentPair {
                            symbol: spyx_symbol,
                            price_precision: Some(2),
                            ws_display_price_precision: Some(5),
                            qty_precision: Some(6),
                            qty_increment: Some(dec!(0.000001)),
                        },
                        KrakenWsInstrumentPair {
                            symbol: Ustr::from(BTC),
                            price_precision: Some(1),
                            ws_display_price_precision: Some(5),
                            qty_precision: Some(4),
                            qty_increment: Some(dec!(0.0001)),
                        },
                    ],
                    is_snapshot: true,
                })
                .is_empty()
        );

        let DataEvent::Data(Data::Instrument(updated_spyx)) = harness
            .receiver
            .try_recv()
            .expect("expected updated tokenized instrument")
        else {
            panic!("expected Data::Instrument");
        };
        assert!(harness.receiver.try_recv().is_err());

        // Instrument raises price_precision to wire display scale (5) while keeping the 0.01 tick
        // and REST 8-decimal size precision for historical TradesHistory fills
        assert_eq!(updated_spyx.id(), spyx_id);
        assert_eq!(updated_spyx.price_precision(), 5);
        assert_eq!(updated_spyx.price_increment(), Price::from("0.01"));
        assert_eq!(updated_spyx.price_increment().as_decimal(), dec!(0.01));
        assert_eq!(updated_spyx.size_precision(), 8);
        assert_eq!(updated_spyx.size_increment(), Quantity::from("0.00000100"));
        assert_eq!(
            updated_spyx
                .info()
                .and_then(|info| info.get(KRAKEN_PAIR_DECIMALS_KEY)),
            None
        );
        assert_eq!(
            updated_spyx
                .info()
                .and_then(|info| info.get(KRAKEN_QTY_DECIMALS_KEY))
                .and_then(Value::as_u64),
            Some(6)
        );

        // Order tick alignment via try_normalize_price accepts 0.01 multiples and rejects off-tick
        assert!(
            updated_spyx
                .try_normalize_price(Price::from("729.04000"))
                .is_ok()
        );
        assert!(
            updated_spyx
                .try_normalize_price(Price::from("729.04058"))
                .is_err()
        );

        // TradesHistory fill retains BOTH full 5-decimal price and exact 8-decimal quantity
        let trade: SpotTrade = serde_json::from_value(json!({
            "ordertxid": "OABCDE-12345-FGHIJ",
            "postxid": "TKH2SE-M7IF5-CFI7LT",
            "pair": "SPYxUSD",
            "time": 1_700_000_000.0,
            "type": "buy",
            "ordertype": "limit",
            "price": "729.04123",
            "cost": "90.00",
            "fee": "0.09",
            "vol": "0.12345678",
            "margin": "0.0",
            "misc": "",
            "trade_id": 1,
            "maker": true
        }))
        .unwrap();
        let fill = parse_fill_report(
            "T-SPYX-1",
            &trade,
            &updated_spyx,
            AccountId::from("KRAKEN-001"),
            UnixNanos::new(1_700_000_000_000_000_000),
        )
        .unwrap();
        assert_eq!(fill.last_qty, Quantity::from("0.12345678"));
        assert_eq!(fill.last_px, Price::from("729.04123"));
        assert_eq!(fill.last_px.precision, updated_spyx.price_precision());

        // Five-decimal quote matches instrument price_precision (5) so sandbox/matching accept it
        let bid_price = dec!(729.04058);
        let bid_qty = dec!(12.345678);
        let ask_price = dec!(729.05123);
        let ask_qty = dec!(4.500000);
        harness.handle(KrakenSpotWsMessage::Ticker(vec![KrakenWsTickerData {
            symbol: spyx_symbol,
            bid: bid_price,
            bid_qty,
            ask: ask_price,
            ask_qty,
            last: bid_price,
            volume: dec!(100.0),
            vwap: bid_price,
            low: dec!(720.0),
            high: dec!(730.0),
            change: dec!(1.0),
            change_pct: dec!(0.1),
            timestamp: "2024-01-01T00:00:02Z".parse().unwrap(),
        }]));

        let DataEvent::Data(Data::Quote(quote)) =
            harness.receiver.try_recv().expect("expected QuoteTick")
        else {
            panic!("expected QuoteTick");
        };
        assert_eq!(quote.bid_price, Price::from("729.04058"));
        assert_eq!(quote.ask_price, Price::from("729.05123"));
        assert_eq!(quote.bid_price.precision, updated_spyx.price_precision());
        assert_eq!(quote.ask_price.precision, updated_spyx.price_precision());
        assert_eq!(quote.bid_size.as_decimal(), bid_qty);

        // Regular pair with finer pair_decimals (REQ/USD: tick 4dp, pair_decimals 5dp) keeps its
        // 4-decimal instrument precision on quotes, trades, and bars
        let req_symbol = Ustr::from("REQ/USD");
        harness.handle(KrakenSpotWsMessage::Ticker(vec![KrakenWsTickerData {
            symbol: req_symbol,
            bid: dec!(0.12345),
            bid_qty: dec!(10.0),
            ask: dec!(0.12355),
            ask_qty: dec!(10.0),
            last: dec!(0.12345),
            volume: dec!(100.0),
            vwap: dec!(0.12345),
            low: dec!(0.12000),
            high: dec!(0.13000),
            change: dec!(0.001),
            change_pct: dec!(0.8),
            timestamp: "2024-01-01T00:00:02Z".parse().unwrap(),
        }]));
        let DataEvent::Data(Data::Quote(req_quote)) =
            harness.receiver.try_recv().expect("expected REQ QuoteTick")
        else {
            panic!("expected QuoteTick");
        };
        assert_eq!(req_quote.bid_price.precision, 4);
        assert_eq!(req_quote.ask_price.precision, 4);

        harness.handle(KrakenSpotWsMessage::Trade(vec![KrakenWsTradeData {
            symbol: req_symbol,
            side: KrakenOrderSide::Buy,
            price: dec!(0.12345),
            qty: dec!(10.0),
            ord_type: KrakenOrderType::Limit,
            trade_id: 42,
            timestamp: "2024-01-01T00:00:03Z".parse().unwrap(),
        }]));
        let DataEvent::Data(Data::Trade(req_trade)) =
            harness.receiver.try_recv().expect("expected REQ TradeTick")
        else {
            panic!("expected TradeTick");
        };
        assert_eq!(req_trade.price.precision, 4);

        harness.handle(KrakenSpotWsMessage::Ohlc(vec![
            KrakenWsOhlcData {
                symbol: req_symbol,
                open: dec!(0.12345),
                high: dec!(0.12355),
                low: dec!(0.12335),
                close: dec!(0.12345),
                trades: 3,
                volume: dec!(10.0),
                vwap: dec!(0.12345),
                interval_begin: "2024-01-01T00:00:00Z".parse().unwrap(),
                interval: 1,
            },
            KrakenWsOhlcData {
                symbol: req_symbol,
                open: dec!(0.12355),
                high: dec!(0.12365),
                low: dec!(0.12345),
                close: dec!(0.12355),
                trades: 2,
                volume: dec!(5.0),
                vwap: dec!(0.12355),
                interval_begin: "2024-01-01T00:01:00Z".parse().unwrap(),
                interval: 1,
            },
        ]));
        let DataEvent::Data(Data::Bar(req_bar)) =
            harness.receiver.try_recv().expect("expected REQ Bar")
        else {
            panic!("expected Bar");
        };
        assert_eq!(req_bar.open.precision, 4);
        assert_eq!(req_bar.close.precision, 4);

        // Regular CurrencyPair BTC/USD is unchanged
        let btc_after = harness
            .instruments
            .load()
            .get(&make_instrument().id())
            .cloned()
            .unwrap();
        assert_eq!(btc_after.price_precision(), btc_before.price_precision());
        assert_eq!(btc_after.size_precision(), btc_before.size_precision());
        assert_eq!(btc_after.info(), btc_before.info());
    }

    #[rstest]
    fn test_tokenized_feed_waits_for_delayed_or_rejected_instrument_and_reconnect_decreasing_scale()
    {
        let mut harness = L2Harness::new(true);
        let spyx = make_tokenized_spyx(Some(3));
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        let spyx_symbol = Ustr::from("SPYx/USD");
        let bid_price = dec!(729.04058);
        let bid_qty = dec!(12.345678);
        let ask_price = dec!(729.05123);
        let ask_qty = dec!(4.500000);
        let checksum_5_6 = wire_checksum_for_level(ask_price, ask_qty, bid_price, bid_qty, 5, 6);

        // Simulate rejected initial `instrument` subscription
        *harness.instrument_request.lock() = Some(PendingInstrumentRequest {
            epoch: 0,
            req_id: 90,
        });
        let reject_outcome = harness.handle_outcome(KrakenSpotWsMessage::SubscriptionAck {
            req_id: Some(90),
            symbol: None,
            success: false,
            error: Some("Rate limit exceeded".to_string()),
        });
        assert_eq!(reject_outcome.retry_instrument_epoch, Some(0));
        assert_eq!(*harness.instrument_request.lock(), None);

        // Book snapshot and 5-decimal quote arrive while instrument metadata is still missing
        subscribe_spyx_book(&mut harness, 1);
        let snapshot_5_6 = KrakenWsBookData {
            symbol: spyx_symbol,
            bids: Some(vec![book_level(bid_price, bid_qty)]),
            asks: Some(vec![book_level(ask_price, ask_qty)]),
            checksum: Some(checksum_5_6),
            timestamp: "2024-01-01T00:00:01Z".parse().unwrap(),
        };
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Book {
                    data: vec![snapshot_5_6],
                    is_snapshot: true,
                })
                .is_empty()
        );
        harness.handle(KrakenSpotWsMessage::Ticker(vec![KrakenWsTickerData {
            symbol: spyx_symbol,
            bid: bid_price,
            bid_qty,
            ask: ask_price,
            ask_qty,
            last: bid_price,
            volume: dec!(100.0),
            vwap: bid_price,
            low: dec!(720.0),
            high: dec!(730.0),
            change: dec!(1.0),
            change_pct: dec!(0.1),
            timestamp: "2024-01-01T00:00:01Z".parse().unwrap(),
        }]));

        // Tokenized feed waits: nothing published, no checksum failure, watchdog defers deadline
        assert!(!harness.l2_books.books.contains_key(&spyx_id));
        assert!(harness.receiver.try_recv().is_err());
        assert!(harness.check_snapshots().is_empty());

        // Retry succeeds and delayed instrument snapshot arrives with a custom qty_increment
        *harness.instrument_request.lock() = Some(PendingInstrumentRequest {
            epoch: 0,
            req_id: 91,
        });
        let confirm_outcome = harness.handle_outcome(KrakenSpotWsMessage::SubscriptionAck {
            req_id: Some(91),
            symbol: None,
            success: true,
            error: None,
        });
        assert_eq!(confirm_outcome.retry_instrument_epoch, None);

        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: Some(2),
                        ws_display_price_precision: Some(5),
                        qty_precision: Some(6),
                        qty_increment: Some(dec!(0.00005)),
                    }],
                    is_snapshot: true,
                })
                .is_empty()
        );

        // Updated instrument emitted, then buffered book snapshot validates, then buffered 5dp quote
        let DataEvent::Data(Data::Instrument(initial_5dp)) =
            harness.receiver.try_recv().expect("instrument event")
        else {
            panic!("expected Data::Instrument");
        };
        assert_eq!(initial_5dp.size_increment(), Quantity::from("0.00005000"));
        let DataEvent::Data(Data::BookDeltas(deltas)) =
            harness.receiver.try_recv().expect("buffered book deltas")
        else {
            panic!("expected BookDeltas");
        };
        let bid_delta = deltas
            .deltas
            .iter()
            .find(|d| d.order.side == Some(OrderSide::Buy))
            .expect("expected bid delta");
        assert_eq!(bid_delta.order.price, Price::from("729.04058"));
        assert_eq!(bid_delta.order.size.as_decimal(), bid_qty);

        let DataEvent::Data(Data::Quote(quote)) =
            harness.receiver.try_recv().expect("buffered quote")
        else {
            panic!("expected QuoteTick");
        };
        assert_eq!(quote.bid_price, Price::from("729.04058"));
        assert!(harness.receiver.try_recv().is_err());

        // Reconnect: book snapshot arrives FIRST with a DECREASED display scale (3 instead of 5)
        harness.handle(KrakenSpotWsMessage::Reconnected);
        subscribe_spyx_book(&mut harness, 2);

        let bid_3dp = dec!(729.041);
        let ask_3dp = dec!(729.052);
        let checksum_3_6 = wire_checksum_for_level(ask_3dp, ask_qty, bid_3dp, bid_qty, 3, 6);
        let snapshot_3_6 = KrakenWsBookData {
            symbol: spyx_symbol,
            bids: Some(vec![book_level(bid_3dp, bid_qty)]),
            asks: Some(vec![book_level(ask_3dp, ask_qty)]),
            checksum: Some(checksum_3_6),
            timestamp: "2024-01-01T00:01:00Z".parse().unwrap(),
        };

        // Arrives before epoch-1 instrument snapshot -> buffered, not rejected against stale 5dp
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Book {
                    data: vec![snapshot_3_6],
                    is_snapshot: true,
                })
                .is_empty()
        );
        assert!(!harness.l2_books.books.contains_key(&spyx_id));
        assert!(harness.receiver.try_recv().is_err());

        // Status-only update in epoch 1 omits both scales -> must NOT release buffered data
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: None,
                        ws_display_price_precision: None,
                        qty_precision: None,
                        qty_increment: None,
                    }],
                    is_snapshot: false,
                })
                .is_empty()
        );
        assert!(!harness.l2_books.books.contains_key(&spyx_id));
        assert!(harness.receiver.try_recv().is_err());

        // Single-field update in epoch 1 confirms price only -> must NOT release buffered data
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: None,
                        ws_display_price_precision: Some(3),
                        qty_precision: None,
                        qty_increment: None,
                    }],
                    is_snapshot: false,
                })
                .is_empty()
        );
        assert!(!harness.l2_books.books.contains_key(&spyx_id));
        assert!(harness.receiver.try_recv().is_err());

        // Epoch-1 reconnect snapshot confirms both scales and omits qty_increment -> drops the
        // stale epoch-0 custom qty_increment (0.00005 -> default 0.000001) and replays the book
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: Some(2),
                        ws_display_price_precision: Some(3),
                        qty_precision: Some(6),
                        qty_increment: None,
                    }],
                    is_snapshot: true,
                })
                .is_empty()
        );

        let DataEvent::Data(Data::Instrument(updated_3dp)) =
            harness.receiver.try_recv().expect("updated 3dp instrument")
        else {
            panic!("expected Data::Instrument");
        };
        assert_eq!(updated_3dp.price_precision(), 3);
        assert_eq!(updated_3dp.price_increment(), Price::from("0.01"));
        assert_eq!(updated_3dp.size_increment(), Quantity::from("0.00000100"));
        assert_eq!(
            updated_3dp
                .info()
                .and_then(|info| info.get(KRAKEN_PAIR_DECIMALS_KEY)),
            None
        );
        let DataEvent::Data(Data::BookDeltas(deltas_3dp)) = harness
            .receiver
            .try_recv()
            .expect("replayed 3dp book deltas")
        else {
            panic!("expected BookDeltas");
        };
        assert_eq!(deltas_3dp.instrument_id, spyx_id);
        assert!(harness.l2_books.books.contains_key(&spyx_id));

        // Display scale decreases further below REST tick precision (3 -> 1) mid-session:
        // instrument price_precision clamps at tick precision (2), checksum uses scale 1,
        // and the active L2 shadow book is invalidated and scheduled for resync
        let mid_session_resyncs = harness.handle(KrakenSpotWsMessage::Instrument {
            pairs: vec![KrakenWsInstrumentPair {
                symbol: spyx_symbol,
                price_precision: Some(2),
                ws_display_price_precision: Some(1),
                qty_precision: Some(6),
                qty_increment: Some(dec!(0.000001)),
            }],
            is_snapshot: false,
        });
        assert_eq!(mid_session_resyncs.len(), 1);
        assert_eq!(mid_session_resyncs[0].instrument_id, spyx_id);
        assert!(!harness.l2_books.books.contains_key(&spyx_id));

        let DataEvent::Data(Data::Instrument(updated_1dp)) =
            harness.receiver.try_recv().expect("updated 1dp instrument")
        else {
            panic!("expected Data::Instrument");
        };
        assert_eq!(updated_1dp.price_precision(), 2);
        assert_eq!(updated_1dp.price_increment(), Price::from("0.01"));
        assert_eq!(
            updated_1dp
                .info()
                .and_then(|info| info.get(KRAKEN_PAIR_DECIMALS_KEY))
                .and_then(Value::as_u64),
            Some(1)
        );

        // Incremental updates arriving before the resync snapshot are suppressed
        let bid_1dp = dec!(729.0);
        let ask_1dp = dec!(729.1);
        let checksum_1_6 = wire_checksum_for_level(ask_1dp, ask_qty, bid_1dp, bid_qty, 1, 6);
        let pre_resync_update = KrakenWsBookData {
            symbol: spyx_symbol,
            bids: Some(vec![book_level(bid_1dp, bid_qty)]),
            asks: Some(vec![book_level(ask_1dp, ask_qty)]),
            checksum: Some(checksum_1_6),
            timestamp: "2024-01-01T00:01:30Z".parse().unwrap(),
        };
        assert!(
            !harness
                .handle(KrakenSpotWsMessage::Book {
                    data: vec![pre_resync_update],
                    is_snapshot: false,
                })
                .is_empty()
        );
        assert!(harness.receiver.try_recv().is_err());

        let snapshot_1_6 = KrakenWsBookData {
            symbol: spyx_symbol,
            bids: Some(vec![book_level(bid_1dp, bid_qty)]),
            asks: Some(vec![book_level(ask_1dp, ask_qty)]),
            checksum: Some(checksum_1_6),
            timestamp: "2024-01-01T00:02:00Z".parse().unwrap(),
        };
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Book {
                    data: vec![snapshot_1_6],
                    is_snapshot: true,
                })
                .is_empty()
        );
        assert!(matches!(
            harness.receiver.try_recv().expect("1dp book deltas"),
            DataEvent::Data(Data::BookDeltas(_))
        ));
        assert!(harness.l2_books.books.contains_key(&spyx_id));

        // No-op instrument update leaves the active L2 book intact without resyncing
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: Some(2),
                        ws_display_price_precision: Some(1),
                        qty_precision: Some(6),
                        qty_increment: Some(dec!(0.000001)),
                    }],
                    is_snapshot: false,
                })
                .is_empty()
        );
        assert!(harness.l2_books.books.contains_key(&spyx_id));
        assert!(harness.receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_tokenized_pending_queue_unbounded_unsubscribe_and_retry_backoff() {
        use crate::{
            common::enums::{KrakenOrderSide, KrakenOrderType},
            websocket::spot_v2::messages::KrakenWsTradeData,
        };

        let mut harness = L2Harness::new(true);
        let spyx = make_tokenized_spyx(Some(3));
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        let subscriptions = SubscriptionState::new(':');
        subscriptions.mark_subscribe("quotes:SPYx/USD");
        subscriptions.confirm_subscribe("quotes:SPYx/USD");
        subscriptions.mark_subscribe("trade:SPYx/USD");
        subscriptions.confirm_subscribe("trade:SPYx/USD");
        harness.subscriptions = Some(subscriptions.clone());

        let spyx_symbol = Ustr::from("SPYx/USD");

        // Retry backoff increases exponentially across consecutive rejections and resets on confirm
        assert_eq!(
            harness.tokenized_feed.next_retry_delay(),
            Duration::from_millis(200)
        );
        assert_eq!(
            harness.tokenized_feed.next_retry_delay(),
            Duration::from_millis(400)
        );
        assert_eq!(
            harness.tokenized_feed.next_retry_delay(),
            Duration::from_millis(800)
        );
        assert_eq!(
            harness.tokenized_feed.next_retry_delay(),
            Duration::from_millis(1600)
        );
        assert_eq!(
            harness.tokenized_feed.next_retry_delay(),
            Duration::from_millis(3200)
        );
        assert_eq!(
            harness.tokenized_feed.next_retry_delay(),
            Duration::from_secs(5)
        );
        assert_eq!(
            harness.tokenized_feed.next_retry_delay(),
            Duration::from_secs(5)
        );

        // Buffer 300 trades (> 256) and 1 quote while waiting for instrument metadata
        for i in 0..300_i64 {
            harness.handle(KrakenSpotWsMessage::Trade(vec![KrakenWsTradeData {
                symbol: spyx_symbol,
                side: KrakenOrderSide::Buy,
                price: dec!(729.04000) + Decimal::new(i, 5),
                qty: dec!(1.000000),
                ord_type: KrakenOrderType::Limit,
                trade_id: i + 1,
                timestamp: "2024-01-01T00:00:01Z".parse().unwrap(),
            }]));
        }

        harness.handle(KrakenSpotWsMessage::Ticker(vec![KrakenWsTickerData {
            symbol: spyx_symbol,
            bid: dec!(729.04058),
            bid_qty: dec!(1.0),
            ask: dec!(729.05123),
            ask_qty: dec!(1.0),
            last: dec!(729.04058),
            volume: dec!(10.0),
            vwap: dec!(729.04058),
            low: dec!(720.0),
            high: dec!(730.0),
            change: dec!(1.0),
            change_pct: dec!(0.1),
            timestamp: "2024-01-01T00:00:02Z".parse().unwrap(),
        }]));

        // Unsubscribe quotes before metadata arrives: buffered quote must NOT publish
        subscriptions.mark_unsubscribe("quotes:SPYx/USD");
        subscriptions.confirm_unsubscribe("quotes:SPYx/USD");

        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: Some(2),
                        ws_display_price_precision: Some(5),
                        qty_precision: Some(6),
                        qty_increment: Some(dec!(0.000001)),
                    }],
                    is_snapshot: true,
                })
                .is_empty()
        );

        // Retry backoff reset when Instrument message arrived
        assert_eq!(
            harness.tokenized_feed.next_retry_delay(),
            Duration::from_millis(200)
        );

        assert!(matches!(
            harness.receiver.try_recv().expect("instrument event"),
            DataEvent::Data(Data::Instrument(_))
        ));

        let mut received_trades = 0_u64;

        while let Ok(event) = harness.receiver.try_recv() {
            match event {
                DataEvent::Data(Data::Trade(trade)) => {
                    received_trades += 1;
                    assert_eq!(trade.trade_id.as_str(), received_trades.to_string());
                    assert_eq!(trade.price.precision, 5);
                }
                DataEvent::Data(Data::Quote(_)) => {
                    panic!("unsubscribed buffered quote must not publish");
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }

        assert_eq!(received_trades, 300);
    }

    #[rstest]
    fn test_tokenized_instrument_update_uses_receipt_timestamp_and_guards_shutdown() {
        let mut harness = L2Harness::new(true);
        let http = KrakenSpotHttpClient::default();
        let initial_ts = UnixNanos::new(1_700_000_000_000_000_100);
        let consumer_rest_ts = UnixNanos::new(1_700_000_000_000_000_200);
        let receipt_ts = UnixNanos::new(1_700_000_000_000_000_300);

        let spyx = make_tokenized_spyx_at(Some(3), initial_ts);
        let spyx_id = spyx.id();
        http.cache_instrument(spyx.clone());
        harness.instruments.insert(spyx_id, spyx);
        harness.http = Some(http.clone());

        harness.clock.set_time(receipt_ts);
        let spyx_symbol = Ustr::from("SPYx/USD");
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: Some(2),
                        ws_display_price_precision: Some(5),
                        qty_precision: Some(6),
                        qty_increment: Some(dec!(0.000001)),
                    }],
                    is_snapshot: true,
                })
                .is_empty()
        );

        let DataEvent::Data(Data::Instrument(updated)) =
            harness.receiver.try_recv().expect("expected Instrument")
        else {
            panic!("expected Data::Instrument");
        };
        // Receipt timestamp advances past a newer REST snapshot held by downstream consumers
        assert_eq!(updated.ts_event(), receipt_ts);
        assert_eq!(updated.ts_init(), receipt_ts);
        assert!(updated.ts_init() > consumer_rest_ts);

        // Queued update from a stopped session leaves local cache, HTTP cache, and ws_precisions untouched
        let instruments_before = harness.instruments.load().get(&spyx_id).cloned().unwrap();
        let http_before = http.get_cached_instrument(&spyx_symbol).unwrap();
        let precisions_before = harness.ws_precisions.lock().clone();

        harness.cancellation_token.cancel();
        harness
            .clock
            .set_time(UnixNanos::new(1_700_000_000_000_000_400));
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: Some(2),
                        ws_display_price_precision: Some(4),
                        qty_precision: Some(5),
                        qty_increment: Some(dec!(0.00001)),
                    }],
                    is_snapshot: false,
                })
                .is_empty()
        );

        assert!(harness.receiver.try_recv().is_err());
        assert_eq!(
            harness.instruments.load().get(&spyx_id).cloned().unwrap(),
            instruments_before
        );
        assert_eq!(
            http.get_cached_instrument(&spyx_symbol).unwrap(),
            http_before
        );
        assert_eq!(*harness.ws_precisions.lock(), precisions_before);
    }

    #[rstest]
    fn test_tokenized_partial_and_rejected_updates_preserve_valid_state_through_rest_refresh() {
        let mut harness = L2Harness::new(true);
        let spyx = make_tokenized_spyx(Some(3));
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        let spyx_symbol = Ustr::from("SPYx/USD");

        // Initial valid snapshot with non-unit qty_increment 0.00005
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: Some(2),
                        ws_display_price_precision: Some(5),
                        qty_precision: Some(6),
                        qty_increment: Some(dec!(0.00005)),
                    }],
                    is_snapshot: true,
                })
                .is_empty()
        );
        let _ = harness.receiver.try_recv().expect("initial instrument");

        // Partial update 1: changes display scale to 4, omits qty fields -> preserves 0.00005
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: None,
                        ws_display_price_precision: Some(4),
                        qty_precision: None,
                        qty_increment: None,
                    }],
                    is_snapshot: false,
                })
                .is_empty()
        );
        let DataEvent::Data(Data::Instrument(after_partial_1)) =
            harness.receiver.try_recv().expect("partial 1 instrument")
        else {
            panic!("expected Data::Instrument");
        };
        assert_eq!(after_partial_1.price_precision(), 4);
        assert_eq!(after_partial_1.price_increment(), Price::from("0.01"));
        assert_eq!(
            after_partial_1.size_increment(),
            Quantity::from("0.00005000")
        );
        assert_eq!(
            after_partial_1
                .info()
                .and_then(|info| info.get(KRAKEN_PAIR_DECIMALS_KEY)),
            None
        );
        assert_eq!(
            after_partial_1
                .info()
                .and_then(|info| info.get(KRAKEN_QTY_DECIMALS_KEY))
                .and_then(Value::as_u64),
            Some(6)
        );

        // Partial update 2: narrows qty_precision to 5 without qty_increment -> 0.00005 still valid!
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: None,
                        ws_display_price_precision: None,
                        qty_precision: Some(5),
                        qty_increment: None,
                    }],
                    is_snapshot: false,
                })
                .is_empty()
        );
        let DataEvent::Data(Data::Instrument(after_partial_2)) =
            harness.receiver.try_recv().expect("partial 2 instrument")
        else {
            panic!("expected Data::Instrument");
        };
        assert_eq!(after_partial_2.price_precision(), 4);
        assert_eq!(
            after_partial_2.size_increment(),
            Quantity::from("0.00005000")
        );
        assert_eq!(
            after_partial_2
                .info()
                .and_then(|info| info.get(KRAKEN_QTY_DECIMALS_KEY))
                .and_then(Value::as_u64),
            Some(5)
        );

        // REST refresh preserves both the partial update scale (4/5) and valid increment (0.00005)
        let mut refreshed_after_partial = vec![make_tokenized_spyx(Some(3))];
        {
            let precisions = harness.ws_precisions.lock();
            apply_ws_precisions(&mut refreshed_after_partial, &precisions);
        }
        assert_eq!(refreshed_after_partial[0].price_precision(), 4);
        assert_eq!(
            refreshed_after_partial[0].price_increment(),
            Price::from("0.01")
        );
        assert_eq!(refreshed_after_partial[0].size_precision(), 8);
        assert_eq!(
            refreshed_after_partial[0].size_increment(),
            Quantity::from("0.00005000")
        );
        assert_eq!(
            refreshed_after_partial[0]
                .info()
                .and_then(|info| info.get(KRAKEN_PAIR_DECIMALS_KEY)),
            None
        );
        assert_eq!(
            refreshed_after_partial[0]
                .info()
                .and_then(|info| info.get(KRAKEN_QTY_DECIMALS_KEY))
                .and_then(Value::as_u64),
            Some(5)
        );

        // Rejected updates (zero increment, negative increment, finer-than-qty_precision increment,
        // or out-of-range precision) leave last valid definition untouched
        let rejected_updates = [
            KrakenWsInstrumentPair {
                symbol: spyx_symbol,
                price_precision: None,
                ws_display_price_precision: Some(3),
                qty_precision: None,
                qty_increment: Some(Decimal::ZERO),
            },
            KrakenWsInstrumentPair {
                symbol: spyx_symbol,
                price_precision: None,
                ws_display_price_precision: Some(3),
                qty_precision: None,
                qty_increment: Some(dec!(-0.00001)),
            },
            KrakenWsInstrumentPair {
                symbol: spyx_symbol,
                price_precision: None,
                ws_display_price_precision: Some(3),
                qty_precision: None,
                qty_increment: Some(dec!(0.000001)), // scale 6 > qty_precision 5
            },
            KrakenWsInstrumentPair {
                symbol: spyx_symbol,
                price_precision: None,
                ws_display_price_precision: Some(FIXED_PRECISION + 1),
                qty_precision: Some(4),
                qty_increment: Some(dec!(0.0001)),
            },
            KrakenWsInstrumentPair {
                symbol: spyx_symbol,
                price_precision: None,
                ws_display_price_precision: Some(3),
                qty_precision: Some(FIXED_PRECISION + 1),
                qty_increment: None,
            },
        ];

        for invalid_pair in rejected_updates {
            assert!(
                harness
                    .handle(KrakenSpotWsMessage::Instrument {
                        pairs: vec![invalid_pair],
                        is_snapshot: false,
                    })
                    .is_empty()
            );
            assert!(harness.receiver.try_recv().is_err());

            let cached = harness.instruments.load().get(&spyx_id).cloned().unwrap();
            assert_eq!(cached.price_precision(), 4);
            assert_eq!(cached.size_increment(), Quantity::from("0.00005000"));
            assert_eq!(
                cached
                    .info()
                    .and_then(|info| info.get(KRAKEN_PAIR_DECIMALS_KEY)),
                None
            );
            assert_eq!(
                cached
                    .info()
                    .and_then(|info| info.get(KRAKEN_QTY_DECIMALS_KEY))
                    .and_then(Value::as_u64),
                Some(5)
            );
        }

        // Subsequent REST refresh after rejected updates still keeps the last valid definition
        let mut refreshed_after_reject = vec![make_tokenized_spyx(Some(3))];
        {
            let precisions = harness.ws_precisions.lock();
            apply_ws_precisions(&mut refreshed_after_reject, &precisions);
        }
        assert_eq!(refreshed_after_reject[0].price_precision(), 4);
        assert_eq!(
            refreshed_after_reject[0].size_increment(),
            Quantity::from("0.00005000")
        );
        assert_eq!(
            refreshed_after_reject[0]
                .info()
                .and_then(|info| info.get(KRAKEN_PAIR_DECIMALS_KEY)),
            None
        );
        assert_eq!(
            refreshed_after_reject[0]
                .info()
                .and_then(|info| info.get(KRAKEN_QTY_DECIMALS_KEY))
                .and_then(Value::as_u64),
            Some(5)
        );
    }

    #[rstest]
    fn test_tokenized_rest_refresh_ignores_unconfirmed_staged_epoch_and_rescales_buffered_ohlc() {
        let mut harness = L2Harness::new(true);
        let spyx = make_tokenized_spyx(Some(3));
        let spyx_id = spyx.id();
        harness.instruments.insert(spyx_id, spyx);

        let spyx_symbol = Ustr::from("SPYx/USD");

        // Epoch 0 confirms 5dp price and 6dp qty
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: Some(2),
                        ws_display_price_precision: Some(5),
                        qty_precision: Some(6),
                        qty_increment: Some(dec!(0.000001)),
                    }],
                    is_snapshot: true,
                })
                .is_empty()
        );
        let DataEvent::Data(Data::Instrument(initial_inst)) =
            harness.receiver.try_recv().expect("initial 5dp instrument")
        else {
            panic!("expected Data::Instrument");
        };
        assert_eq!(initial_inst.price_precision(), 5);
        assert_eq!(
            initial_inst
                .info()
                .and_then(|info| info.get(KRAKEN_WS_PRECISION_KEY))
                .and_then(Value::as_bool),
            Some(true)
        );

        // Buffer an in-progress 1m OHLC bar at 5dp
        harness.handle(KrakenSpotWsMessage::Ohlc(vec![KrakenWsOhlcData {
            symbol: spyx_symbol,
            open: dec!(729.01000),
            high: dec!(729.05123),
            low: dec!(729.00000),
            close: dec!(729.04058),
            vwap: dec!(729.03000),
            trades: 5,
            volume: dec!(10.500000),
            interval_begin: "2024-01-01T12:00:00Z".parse().unwrap(),
            interval: 1,
        }]));
        assert!(harness.receiver.try_recv().is_err());

        // Reconnect to epoch 1, then receive a single-field partial update (price=3, qty=None)
        harness.handle(KrakenSpotWsMessage::Reconnected);
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: None,
                        ws_display_price_precision: Some(3),
                        qty_precision: None,
                        qty_increment: None,
                    }],
                    is_snapshot: false,
                })
                .is_empty()
        );
        assert!(harness.receiver.try_recv().is_err());

        // A concurrent REST refresh before epoch 1 confirms qty_precision must retain 5dp
        // rather than leaking the unconfirmed staged 3dp scale
        let mut rest_refresh = vec![make_tokenized_spyx(Some(3))];
        {
            let precisions = harness.ws_precisions.lock();
            apply_ws_precisions(&mut rest_refresh, &precisions);
        }
        assert_eq!(rest_refresh[0].price_precision(), 5);

        // Epoch 1 confirms both scales at 4dp: instrument updates and buffered OHLC bar rescales
        assert!(
            harness
                .handle(KrakenSpotWsMessage::Instrument {
                    pairs: vec![KrakenWsInstrumentPair {
                        symbol: spyx_symbol,
                        price_precision: Some(2),
                        ws_display_price_precision: Some(4),
                        qty_precision: Some(6),
                        qty_increment: Some(dec!(0.000001)),
                    }],
                    is_snapshot: true,
                })
                .is_empty()
        );
        let DataEvent::Data(Data::Instrument(updated_4dp)) =
            harness.receiver.try_recv().expect("updated 4dp instrument")
        else {
            panic!("expected Data::Instrument");
        };
        assert_eq!(updated_4dp.price_precision(), 4);

        // Next 1m interval closes and flushes the previously buffered 12:00 bar at 4dp
        harness.handle(KrakenSpotWsMessage::Ohlc(vec![KrakenWsOhlcData {
            symbol: spyx_symbol,
            open: dec!(729.0406),
            high: dec!(729.0600),
            low: dec!(729.0400),
            close: dec!(729.0500),
            vwap: dec!(729.0450),
            trades: 2,
            volume: dec!(3.000000),
            interval_begin: "2024-01-01T12:01:00Z".parse().unwrap(),
            interval: 1,
        }]));
        let DataEvent::Data(Data::Bar(closed_bar)) =
            harness.receiver.try_recv().expect("closed 12:00 bar")
        else {
            panic!("expected Data::Bar");
        };
        assert_eq!(closed_bar.open.precision, 4);
        assert_eq!(closed_bar.high, Price::from("729.0512"));
        assert_eq!(closed_bar.close, Price::from("729.0406"));
        assert_eq!(closed_bar.volume, Quantity::from("10.50000000"));
    }
}
