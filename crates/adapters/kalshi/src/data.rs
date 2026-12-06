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

//! Live Kalshi data client.

pub(crate) mod parse;

mod history;
mod lifecycle;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    future::Future,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use nautilus_common::{
    cache::{Cache, CacheView},
    clients::{DataClient, execute_instrument_subscriptions},
    live::{dst::time, sender::EventSender},
    messages::{DataEvent, data::*},
};
use nautilus_core::{
    Params, UUID4,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::task::{TaskGroup, TaskGroupGuard, TaskSpawner};
use nautilus_model::{
    data::Data,
    enums::BookType,
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{BinaryOption, Instrument, InstrumentAny},
    orderbook::OrderBook,
};
use tokio_util::sync::CancellationToken;

use self::lifecycle::LifecycleTracker;
pub use self::parse::{quote, trade};
use crate::{
    book::{BookSyncTracker, Levels},
    common::{consts::KALSHI_VENUE, parse::parse_ticker},
    config::KalshiDataClientConfig,
    http::{client::KalshiHttpClient, error::KalshiHttpError},
    providers::{KalshiInstrumentProvider, request_bounds},
    websocket::{
        client::{KalshiWebSocketClient, KalshiWsEvent},
        messages::{KalshiChannel, KalshiDataMessage, KalshiSubscription, KalshiWsMessage},
    },
};

const TASK_GRACE: Duration = Duration::from_secs(5);
const TASK_FORCE: Duration = Duration::from_secs(2);
const REFRESH_RETRY_DELAYS_MS: [u64; 4] = [250, 500, 1_000, 2_000];

/// Streams selected binary markets as exact YES-priced L2 books, quotes, trades, status, and closes.
///
/// Connection publishes fresh definitions for every selected market before streaming. Subscriptions
/// are reference counted independently for books, quotes, and trades, and survive stop or disconnect.
/// Book, quote, and trade channels each share one wire subscription across the selected markets.
/// Per-market demand controls delivery; the wire subscription ends when its last reference is released.
/// Reset clears demand; disposal permanently closes admission. Ticker quotes require both prices
/// and positive sizes in the same message. Incomplete and empty sides are not carried forward.
#[derive(Debug)]
pub struct KalshiDataClient {
    clock: &'static AtomicTime,
    cache: CacheView,
    client_id: ClientId,
    config: KalshiDataClientConfig,
    provider: Arc<KalshiInstrumentProvider>,
    ws_client: Option<KalshiWebSocketClient>,
    connected: Arc<AtomicBool>,
    disposed: bool,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    sender: EventSender<DataEvent>,
    instruments: Vec<InstrumentId>,
    context: Arc<Mutex<HashMap<InstrumentId, BinaryOption>>>,
    demand: Arc<Mutex<HashMap<InstrumentId, Demand>>>,
    lifecycle: Arc<LifecycleTracker>,
    books: BookSyncTracker,
}

#[allow(
    clippy::missing_panics_doc,
    reason = "client state mutex poisoning is not expected"
)]
impl KalshiDataClient {
    /// Creates a disconnected client for a nonempty set of distinct native markets.
    ///
    /// The sender accepts the engine dispatch sender or a standalone Tokio sender converted with
    /// `into()`. Only selected markets can stream; explicit instrument requests remain fresh and
    /// preserve their original filters and correlation IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration is invalid, markets are empty, repeated, or foreign,
    /// or HTTP transport setup fails.
    pub fn new(
        client_id: ClientId,
        config: KalshiDataClientConfig,
        instruments: Vec<InstrumentId>,
        sender: EventSender<DataEvent>,
    ) -> anyhow::Result<Self> {
        config.validate()?;
        anyhow::ensure!(
            !instruments.is_empty(),
            "bootstrap markets must not be empty"
        );
        let mut selected = std::collections::HashSet::new();

        for id in &instruments {
            parse_ticker(*id)?;
            anyhow::ensure!(selected.insert(*id), "duplicate bootstrap market");
        }

        let http = KalshiHttpClient::new(&config)?;
        let clock = get_atomic_clock_realtime();
        let provider = KalshiInstrumentProvider::new(http, clock, sender.clone());

        let books = BookSyncTracker::new(
            &instruments,
            Duration::from_secs(config.book_snapshot_timeout_secs),
        );

        Ok(Self {
            clock,
            cache: Rc::new(RefCell::new(Cache::default())).into(),
            client_id,
            config,
            provider: Arc::new(provider),
            ws_client: None,
            connected: Arc::new(AtomicBool::new(false)),
            disposed: false,
            session_tasks: TaskGroup::new(),
            command_tasks: TaskGroup::new(),
            sender,
            instruments,
            context: Arc::default(),
            demand: Arc::default(),
            lifecycle: Arc::default(),
            books,
        })
    }

    pub(crate) fn with_runtime(
        client_id: ClientId,
        config: KalshiDataClientConfig,
        sender: EventSender<DataEvent>,
        cache: CacheView,
    ) -> anyhow::Result<Self> {
        let instruments = config.instrument_ids.clone();
        let mut client = Self::new(client_id, config, instruments, sender)?;
        client.cache = cache;
        client.require_cached_binary_options()?;
        Ok(client)
    }

    fn require_cached_binary_options(&self) -> anyhow::Result<()> {
        let cache = self.cache.borrow();
        for id in &self.instruments {
            if let Some(instrument) = cache.instrument(id) {
                anyhow::ensure!(
                    matches!(instrument, InstrumentAny::BinaryOption(_)) && instrument.id() == *id,
                    "cached instrument {id} is not a Kalshi binary option"
                );
            }
        }

        Ok(())
    }

    fn subscribe_lifecycle(
        &self,
        id: InstrumentId,
        close: bool,
        subscribe: bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!self.disposed, "Kalshi data client is disposed");
        anyhow::ensure!(!self.sender.is_closed(), "data event receiver closed");
        anyhow::ensure!(
            self.instruments.contains(&id),
            "instrument is not a selected bootstrap market"
        );
        self.lifecycle.subscribe(
            id,
            close,
            subscribe,
            &self.context,
            &self.sender,
            self.clock.get_time_ns(),
        )
    }

    fn subscribe_market(&self, id: InstrumentId, quotes: bool) -> anyhow::Result<()> {
        anyhow::ensure!(!self.disposed, "Kalshi data client is disposed");
        anyhow::ensure!(
            self.instruments.contains(&id),
            "instrument is not a selected bootstrap market"
        );
        anyhow::ensure!(!self.sender.is_closed(), "data event receiver closed");
        let mut demand = self.demand.lock().expect("demand lock is not poisoned");
        let first = demand.values().all(|entry| entry.count(quotes) == 0);
        let entry = demand.entry(id).or_default();
        let count = entry.count_mut(quotes);
        let next = count
            .checked_add(1)
            .context("subscription reference count overflow")?;

        if first && let Some(ws_client) = &self.ws_client {
            let subscription = subscription(&self.instruments, quotes)?;
            if let Err(e) = ws_client.subscribe(subscription.clone()) {
                if let Err(e) = ws_client.unsubscribe(&subscription) {
                    log::warn!("Kalshi subscription rollback notification failed: {e}");
                }

                return Err(e);
            }
        }

        *count = next;
        Ok(())
    }

    fn unsubscribe_market(&self, id: InstrumentId, quotes: bool) -> anyhow::Result<()> {
        let mut demand = self.demand.lock().expect("demand lock is not poisoned");

        let Some(entry) = demand.get_mut(&id) else {
            return Ok(());
        };

        let count = entry.count_mut(quotes);
        if *count == 0 {
            return Ok(());
        }

        *count -= 1;
        let last = demand.values().all(|entry| entry.count(quotes) == 0);
        if last && let Some(ws_client) = &self.ws_client {
            let subscription = subscription(&self.instruments, quotes)?;
            ws_client.unsubscribe(&subscription)?;
        }

        Ok(())
    }

    fn spawn_request<F>(&self, future: F) -> anyhow::Result<()>
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        anyhow::ensure!(!self.disposed, "Kalshi data client is disposed");
        anyhow::ensure!(!self.sender.is_closed(), "data event receiver closed");
        let cancellation = self.command_tasks.cancellation_token();

        self.command_tasks.spawn(async move {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => {},
                result = future => if let Err(e) = result { log::warn!("Kalshi data request failed: {e}"); },
            }
        })?;

        Ok(())
    }

    fn begin_session_shutdown(&mut self) {
        self.connected.store(false, Ordering::Release);
        self.books.stop(false);
        self.session_tasks.begin_shutdown();
        self.ws_client = None;
    }

    async fn finish_shutdown(&self) -> anyhow::Result<()> {
        let (session, commands) = tokio::join!(
            self.session_tasks.finish_shutdown(TASK_GRACE, TASK_FORCE),
            self.command_tasks.finish_shutdown(TASK_GRACE, TASK_FORCE)
        );
        session?;
        commands?;
        Ok(())
    }
}

macro_rules! unsupported {
    ($($name:ident($command:ty)),* $(,)?) => { $(
        fn $name(&mut self, _command: $command) -> anyhow::Result<()> {
            anyhow::bail!(concat!("Kalshi does not support ", stringify!($name)))
        }
    )* };
}

#[async_trait(?Send)]
impl DataClient for KalshiDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(*KALSHI_VENUE)
    }

    fn start(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.disposed, "Kalshi data client is disposed");
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.begin_session_shutdown();
        self.command_tasks.begin_shutdown();
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.stop()?;
        self.books.stop(true);
        self.lifecycle.clear();
        self.demand
            .lock()
            .expect("demand lock is not poisoned")
            .clear();
        self.context
            .lock()
            .expect("context lock is not poisoned")
            .clear();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.reset()?;
        self.disposed = true;
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.session_tasks.is_open()
            && !self.sender.is_closed()
            && self
                .ws_client
                .as_ref()
                .is_some_and(KalshiWebSocketClient::is_active)
            && self.connected.load(Ordering::Acquire)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.disposed, "Kalshi data client is disposed");

        if self.is_connected() {
            return Ok(());
        }

        self.begin_session_shutdown();
        self.session_tasks
            .finish_shutdown(TASK_GRACE, TASK_FORCE)
            .await?;
        self.session_tasks.start_generation()?;

        if !self.command_tasks.is_open() {
            self.command_tasks
                .finish_shutdown(TASK_GRACE, TASK_FORCE)
                .await?;
            self.command_tasks.start_generation()?;
        }

        let connected = Arc::clone(&self.connected);
        let guard = TaskGroupGuard::new(&[&self.session_tasks], move || {
            connected.store(false, Ordering::Release);
        });

        self.context
            .lock()
            .expect("context lock is not poisoned")
            .clear();
        refresh(
            &self.provider,
            &self.instruments,
            &self.context,
            &self.lifecycle,
            &self.sender,
            &self.session_tasks.cancellation_token(),
        )
        .await?;
        let (ws_client, receiver) = KalshiWebSocketClient::new(self.config.clone())?;
        ws_client.subscribe(KalshiSubscription {
            channel: KalshiChannel::MarketLifecycleV2,
            market_tickers: Vec::new(),
        })?;

        self.books.replay(&ws_client)?;
        {
            let demand = self.demand.lock().expect("demand lock is not poisoned");
            for quotes in [true, false] {
                if demand.values().any(|entry| entry.count(quotes) > 0) {
                    ws_client.subscribe(subscription(&self.instruments, quotes)?)?;
                }
            }
        }

        let session = Session {
            provider: Arc::clone(&self.provider),
            instruments: self.instruments.clone(),
            context: Arc::clone(&self.context),
            demand: Arc::clone(&self.demand),
            lifecycle: Arc::clone(&self.lifecycle),
            books: self.books.clone(),
            tasks: self.session_tasks.spawner()?,
            sender: self.sender.clone(),
            connected: Arc::clone(&self.connected),
            ws_client: ws_client.clone(),
            clock: self.clock,
            refresh_interval: Duration::from_secs(
                self.config.update_instruments_interval_mins * 60,
            ),
        };

        let (startup, initialized) = tokio::sync::oneshot::channel();

        self.session_tasks.spawn(session.run(
            receiver,
            self.session_tasks.cancellation_token(),
            startup,
        ))?;
        self.ws_client = Some(ws_client.clone());
        let result = async {
            ws_client.connect().await?;
            time::timeout(
                Duration::from_secs(self.config.ws_timeout_secs),
                initialized,
            )
            .await
            .context("initial lifecycle recovery timed out")?
            .context("initial lifecycle recovery stopped")??;
            anyhow::ensure!(
                !self.sender.is_closed(),
                "data event receiver closed during connect"
            );
            anyhow::ensure!(
                self.is_connected(),
                "Kalshi data client lost readiness during connect"
            );
            Ok(())
        }
        .await;

        if let Err(e) = result {
            drop(guard);
            self.begin_session_shutdown();
            self.session_tasks
                .finish_shutdown(TASK_GRACE, TASK_FORCE)
                .await
                .context("failed Kalshi startup cleanup")?;
            return Err(e);
        }

        guard.disarm();
        log::info!("Connected {}", self.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.stop()?;
        self.finish_shutdown().await?;
        log::info!("Disconnected {}", self.client_id);
        Ok(())
    }

    fn subscribe_quotes(&mut self, command: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            self.subscribe_market(id, true)
        })
    }

    fn subscribe_trades(&mut self, command: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            self.subscribe_market(id, false)
        })
    }

    fn unsubscribe_quotes(&mut self, command: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            self.unsubscribe_market(id, true)
        })
    }

    fn unsubscribe_trades(&mut self, command: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            self.unsubscribe_market(id, false)
        })
    }

    fn subscribe_book_deltas(&mut self, command: SubscribeBookDeltas) -> anyhow::Result<()> {
        anyhow::ensure!(!self.disposed, "Kalshi data client is disposed");
        anyhow::ensure!(!self.sender.is_closed(), "data event receiver closed");
        anyhow::ensure!(
            command.book_type == BookType::L2_MBP && command.depth.is_none(),
            "Kalshi streams full L2 market-by-price books only"
        );
        anyhow::ensure!(
            command
                .params
                .as_ref()
                .is_none_or(|params| params.is_empty()),
            "Kalshi book subscription parameters are unsupported"
        );
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            anyhow::ensure!(
                self.instruments.contains(&id),
                "instrument is not a selected bootstrap market"
            );
            self.books.subscribe(id, self.ws_client.as_ref())
        })
    }

    fn unsubscribe_book_deltas(&mut self, command: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            self.books.unsubscribe(id, self.ws_client.as_ref())
        })
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;
        let ticker = parse_ticker(instrument_id)?;
        let depth = request.depth.map_or(0, |depth| depth.get());
        anyhow::ensure!(depth <= 100, "Kalshi REST book depth exceeds 100");
        anyhow::ensure!(
            request
                .params
                .as_ref()
                .is_none_or(|params| params.is_empty()),
            "Kalshi book request parameters are unsupported"
        );
        let provider = Arc::clone(&self.provider);
        let sender = self.sender.clone();
        let client_id = self.client_id;
        self.spawn_request(async move {
            let instrument_request = RequestInstrument::new(
                instrument_id,
                None,
                None,
                None,
                UUID4::new(),
                request.ts_init,
                None,
            );

            let instrument = provider.load_instrument(&instrument_request).await?;
            let response = provider.http.get_orderbook(&ticker, depth as u32).await?;
            let now = provider.clock.get_time_ns();
            let deltas = Levels::rest(&response.orderbook_fp, &instrument, now)?;
            let mut book = OrderBook::new(instrument.id, BookType::L2_MBP);
            book.apply_deltas(&deltas)?;

            let response = BookResponse::new(
                request.request_id,
                request.client_id.unwrap_or(client_id),
                instrument_id,
                book,
                None,
                None,
                now,
                request.params,
            );

            sender
                .send(DataEvent::Response(DataResponse::Book(response)))
                .map_err(|_| anyhow::anyhow!("book response receiver closed"))?;
            Ok(())
        })
    }

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;
        let ticker = parse_ticker(instrument_id)?;
        let now = self.clock.get_time_ns();

        let range = history::HistoryRange::new(
            request.start,
            request.end,
            request.limit,
            request.params.as_ref(),
            now,
        )?;

        let (start, end) = request_bounds(request.start, request.end)?;
        let provider = Arc::clone(&self.provider);
        let client_id = request.client_id.unwrap_or(self.client_id);
        let sender = self.sender.clone();
        self.spawn_request(async move {
            let metadata =
                RequestInstrument::new(instrument_id, None, None, None, UUID4::new(), now, None);
            let instrument = provider.load_instrument(&metadata).await?;
            let records = provider
                .http
                .get_trades_range(range.trades_query(ticker), range.max_pages)
                .await?;
            let mut trades = Vec::new();

            for record in records {
                let tick = history::trade(record, &instrument)?;
                if range.contains(tick.ts_event) {
                    trades.push(tick);
                }
            }

            range.truncate(&mut trades);

            let response = TradesResponse::new(
                request.request_id,
                client_id,
                instrument_id,
                trades,
                start,
                end,
                now,
                request.params,
            );

            sender
                .send(DataEvent::Response(DataResponse::Trades(response)))
                .map_err(|_| anyhow::anyhow!("trade response receiver closed"))?;
            Ok(())
        })
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;
        let id = bar_type.instrument_id();
        parse_ticker(id)?;
        let period = history::period(bar_type)?;
        let now = self.clock.get_time_ns();

        let range = history::HistoryRange::new(
            request.start,
            request.end,
            request.limit,
            request.params.as_ref(),
            now,
        )?;

        let (start, end) = request_bounds(request.start, request.end)?;
        let provider = Arc::clone(&self.provider);
        let client_id = request.client_id.unwrap_or(self.client_id);
        let sender = self.sender.clone();
        self.spawn_request(async move {
            let metadata = RequestInstrument::new(id, None, None, None, UUID4::new(), now, None);
            let instrument = provider.load_instrument(&metadata).await?;
            let info = instrument
                .info
                .as_ref()
                .context("missing instrument metadata")?;
            let market = serde_json::from_value(
                info.get("market")
                    .context("missing market metadata")?
                    .clone(),
            )?;
            let series = info
                .get("event")
                .and_then(|v| v.get("series_ticker"))
                .and_then(serde_json::Value::as_str)
                .context("missing series identity")?;
            let records = provider
                .http
                .get_candlesticks_range(&market, series, &range.candles_query(period))
                .await?;
            let mut bars = Vec::new();

            for record in records {
                let ts_event = history::candle_time(record.end_period_ts)?;
                if !range.contains(ts_event) || ts_event > now {
                    continue;
                }

                if let Some(bar) = history::bar(record, bar_type, &instrument)? {
                    bars.push(bar);
                }
            }

            range.truncate(&mut bars);

            let response = BarsResponse::new(
                request.request_id,
                client_id,
                bar_type,
                bars,
                start,
                end,
                now,
                request.params,
            );

            sender
                .send(DataEvent::Response(DataResponse::Bars(response)))
                .map_err(|_| anyhow::anyhow!("bar response receiver closed"))?;
            Ok(())
        })
    }

    fn request_quotes(&self, _request: RequestQuotes) -> anyhow::Result<()> {
        anyhow::bail!("Kalshi does not provide historical quotes")
    }

    fn request_instrument(&self, mut request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;
        parse_ticker(instrument_id)?;
        request.client_id.get_or_insert(self.client_id);
        let provider = Arc::clone(&self.provider);
        let publish = request.start.is_none()
            && request.end.is_none()
            && self.instruments.contains(&instrument_id);
        let context = Arc::clone(&self.context);
        let sender = self.sender.clone();
        let lifecycle = Arc::clone(&self.lifecycle);
        let stamp = lifecycle.begin_read();
        self.spawn_request(async move {
            let mut instrument = provider.load_instrument(&request).await?;
            if publish {
                lifecycle.apply(instrument.clone(), stamp, &context, &sender)?;
            }

            let guard = if publish {
                Some(lifecycle.response_guard([&mut instrument], request.params.as_ref())?)
            } else {
                None
            };

            let result = provider.respond_instrument(request, instrument);
            drop(guard);
            result
        })
    }

    fn request_instruments(&self, mut request: RequestInstruments) -> anyhow::Result<()> {
        anyhow::ensure!(
            request.venue.is_none_or(|v| v == *KALSHI_VENUE),
            "instrument request venue must be KALSHI"
        );
        request.client_id.get_or_insert(self.client_id);
        let provider = Arc::clone(&self.provider);
        let publish = request.start.is_none() && request.end.is_none();
        let selected = self.instruments.clone();
        let context = Arc::clone(&self.context);
        let sender = self.sender.clone();
        let lifecycle = Arc::clone(&self.lifecycle);
        let stamp = lifecycle.begin_read();
        self.spawn_request(async move {
            let mut scoped = request.clone();

            if !selected.is_empty()
                && scoped.params.as_ref().is_none_or(|params| {
                    [
                        "tickers",
                        "event_ticker",
                        "series_ticker",
                        "min_updated_ts",
                        "max_updated_ts",
                    ]
                    .iter()
                    .all(|key| !params.contains_key(*key))
                })
            {
                let tickers = selected
                    .iter()
                    .map(|id| id.symbol.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                let mut params = scoped.params.as_ref().map_or_default(Params::to_shared_map);
                let tickers = Arc::new(tickers.into());
                params.insert("tickers".into(), tickers);
                let params = Params::from_shared(params);
                scoped.params = Some(params);
            }

            let mut instruments = provider.load_instruments(&scoped).await?;
            let guard = if publish {
                let definitions: Vec<_> = instruments
                    .iter_mut()
                    .filter_map(|instrument| match instrument {
                        InstrumentAny::BinaryOption(instrument)
                            if selected.contains(&instrument.id) =>
                        {
                            Some(instrument)
                        }
                        _ => None,
                    })
                    .collect();

                for instrument in &definitions {
                    lifecycle.apply((**instrument).clone(), stamp, &context, &sender)?;
                }

                Some(lifecycle.response_guard(definitions, scoped.params.as_ref())?)
            } else {
                None
            };

            let result = provider.respond_instruments(request, instruments);
            drop(guard);
            result
        })
    }

    fn subscribe_instrument_status(
        &mut self,
        command: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            self.subscribe_lifecycle(id, false, true)
        })
    }

    fn unsubscribe_instrument_status(
        &mut self,
        command: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            self.subscribe_lifecycle(id, false, false)
        })
    }

    fn subscribe_instrument_close(
        &mut self,
        command: SubscribeInstrumentClose,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            self.subscribe_lifecycle(id, true, true)
        })
    }

    fn unsubscribe_instrument_close(
        &mut self,
        command: &UnsubscribeInstrumentClose,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&command.instrument_ids, |id| {
            self.subscribe_lifecycle(id, true, false)
        })
    }

    unsupported! {
        subscribe(SubscribeCustomData), subscribe_instruments(SubscribeInstruments), subscribe_instrument(SubscribeInstrument),
        subscribe_book_depth(SubscribeBookDepth),
        subscribe_mark_prices(SubscribeMarkPrices), subscribe_index_prices(SubscribeIndexPrices), subscribe_funding_rates(SubscribeFundingRates),
        subscribe_bars(SubscribeBars), subscribe_option_greeks(SubscribeOptionGreeks),
        unsubscribe(&UnsubscribeCustomData), unsubscribe_instruments(&UnsubscribeInstruments), unsubscribe_instrument(&UnsubscribeInstrument),
        unsubscribe_book_depth(&UnsubscribeBookDepth),
        unsubscribe_mark_prices(&UnsubscribeMarkPrices), unsubscribe_index_prices(&UnsubscribeIndexPrices), unsubscribe_funding_rates(&UnsubscribeFundingRates),
        unsubscribe_bars(&UnsubscribeBars), unsubscribe_option_greeks(&UnsubscribeOptionGreeks),
    }
}

#[derive(Debug, Default)]
struct Demand {
    quotes: usize,
    trades: usize,
}

impl Demand {
    fn count_mut(&mut self, quotes: bool) -> &mut usize {
        if quotes {
            &mut self.quotes
        } else {
            &mut self.trades
        }
    }

    fn count(&self, quotes: bool) -> usize {
        if quotes { self.quotes } else { self.trades }
    }
}

struct Session {
    provider: Arc<KalshiInstrumentProvider>,
    instruments: Vec<InstrumentId>,
    context: Arc<Mutex<HashMap<InstrumentId, BinaryOption>>>,
    demand: Arc<Mutex<HashMap<InstrumentId, Demand>>>,
    lifecycle: Arc<LifecycleTracker>,
    books: BookSyncTracker,
    tasks: TaskSpawner,
    sender: EventSender<DataEvent>,
    connected: Arc<AtomicBool>,
    ws_client: KalshiWebSocketClient,
    clock: &'static AtomicTime,
    refresh_interval: Duration,
}

impl Session {
    async fn run(
        self,
        mut receiver: tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        cancellation: CancellationToken,
        startup: tokio::sync::oneshot::Sender<anyhow::Result<()>>,
    ) {
        let mut startup = Some(startup);
        let result = self
            .receive(&mut receiver, &cancellation, &mut startup)
            .await;

        self.connected.store(false, Ordering::Release);
        self.books.stop(false);

        if let Some(startup) = startup {
            let startup_error = result
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("initial lifecycle recovery failed"));
            let _ = startup.send(Err(startup_error));
        } else if let Err(e) = result {
            log::warn!("Kalshi data stream stopped: {e}");
        }

        if let Err(e) = self.ws_client.stop().await {
            log::warn!("Kalshi WebSocket shutdown failed: {e}");
        }
    }

    async fn receive(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        cancellation: &CancellationToken,
        startup: &mut Option<tokio::sync::oneshot::Sender<anyhow::Result<()>>>,
    ) -> anyhow::Result<()> {
        let mut refresh_tick = time::interval(self.refresh_interval);
        refresh_tick.tick().await;
        let mut health_tick = time::interval(Duration::from_millis(100));
        health_tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut recovery = SessionRecovery::default();
        let mut full_scans = FuturesUnordered::new();
        let mut pending_full_scan = false;
        let mut lifecycle_refreshes = FuturesUnordered::new();
        let mut lifecycle_active: HashSet<InstrumentId> = HashSet::new();
        let mut lifecycle_pending: HashSet<InstrumentId> = HashSet::new();
        let mut settlements = FuturesUnordered::new();

        loop {
            let event = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Ok(()),
                Some(result) = full_scans.next(), if !full_scans.is_empty() => {
                    result?;
                    if std::mem::take(&mut pending_full_scan) {
                        full_scans.push(self.refresh_background(&self.instruments, cancellation));
                    }
                    refresh_tick.reset();
                    continue;
                },
                Some((id, result)) = lifecycle_refreshes.next(), if !lifecycle_refreshes.is_empty() => {
                    lifecycle_active.remove(&id);
                    result?;
                    if lifecycle_pending.remove(&id) {
                        lifecycle_active.insert(id);
                        lifecycle_refreshes.push(self.refresh_background_instrument(id, cancellation));
                    }
                    continue;
                },
                _ = health_tick.tick() => { anyhow::ensure!(!self.sender.is_closed(), "data event receiver closed"); self.books.monitor(&self.ws_client, &self.tasks); self.lifecycle.tick(&self.context, &self.sender, self.clock.get_time_ns())?; continue; },
                _ = refresh_tick.tick(), if full_scans.is_empty() => {
                    full_scans.push(self.refresh_background(&self.instruments, cancellation));
                    continue;
                },
                Some(()) = settlements.next(), if !settlements.is_empty() => continue,
                event = receiver.recv() => event.context("WebSocket event receiver closed")?,
            };

            let recovery_action = recovery.classify(&event);
            match recovery_action {
                RecoveryAction::Ignore => continue,
                RecoveryAction::Recover => {
                    if startup.is_some() {
                        full_scans.clear();
                        pending_full_scan = false;
                        self.refresh(&self.instruments, cancellation).await?;
                    } else if full_scans.is_empty() {
                        full_scans.push(self.refresh_background(&self.instruments, cancellation));
                    } else {
                        pending_full_scan = true;
                    }
                    refresh_tick.reset();
                }
                RecoveryAction::Dispatch => {}
            }

            if matches!(&event, KalshiWsEvent::Ready { .. })
                && let Some(startup) = startup.take()
            {
                self.connected.store(true, Ordering::Release);
                let _ = startup.send(Ok(()));
            }

            self.books.event(
                &event,
                &self.context.lock().expect("context lock is not poisoned"),
                &self.sender,
                self.clock.get_time_ns(),
            )?;

            match event {
                KalshiWsEvent::Message {
                    message: KalshiWsMessage::MarketLifecycleV2(data),
                    ..
                } => {
                    if let Some(id) = self.receive_lifecycle(&data)? {
                        if !matches!(recovery_action, RecoveryAction::Recover) {
                            if lifecycle_active.insert(id) {
                                lifecycle_refreshes
                                    .push(self.refresh_background_instrument(id, cancellation));
                            } else {
                                lifecycle_pending.insert(id);
                            }
                        }

                        if data.msg["event_type"] == "settled" {
                            settlements.push(self.recheck_settlement(id, cancellation));
                        }
                    }
                }
                KalshiWsEvent::Message { message, .. } => self.dispatch(message)?,
                KalshiWsEvent::Error { message, .. } => log::warn!("Kalshi WebSocket: {message}"),
                KalshiWsEvent::Ready { .. }
                | KalshiWsEvent::BookSequenceGap { .. }
                | KalshiWsEvent::BookSnapshotRequested { .. } => {}
            }
        }
    }

    fn receive_lifecycle(&self, data: &KalshiDataMessage) -> anyhow::Result<Option<InstrumentId>> {
        let Some(&id) = self
            .instruments
            .iter()
            .find(|id| Some(id.symbol.as_str()) == data.msg["market_ticker"].as_str())
        else {
            return Ok(None);
        };

        self.lifecycle.observe(
            id,
            data,
            &self.context,
            &self.sender,
            self.clock.get_time_ns(),
        )?;
        Ok(Some(id))
    }

    async fn refresh_background_instrument(
        &self,
        id: InstrumentId,
        cancellation: &CancellationToken,
    ) -> (InstrumentId, anyhow::Result<()>) {
        let result = self.refresh_instrument_with_retry(id, cancellation).await;
        (id, result)
    }

    async fn refresh_background(
        &self,
        ids: &[InstrumentId],
        cancellation: &CancellationToken,
    ) -> anyhow::Result<()> {
        for id in ids {
            self.refresh_instrument_with_retry(*id, cancellation)
                .await?;
        }
        Ok(())
    }

    async fn refresh_instrument_with_retry(
        &self,
        id: InstrumentId,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<()> {
        let mut delays = REFRESH_RETRY_DELAYS_MS.into_iter();

        loop {
            match self.refresh_instrument(id, cancellation).await {
                Ok(()) => return Ok(()),
                Err(e) if is_transient_rest_error(&e) => {
                    if cancellation.is_cancelled() {
                        return Err(e);
                    }

                    let Some(delay_ms) = delays.next() else {
                        log::warn!(
                            "Kalshi background lifecycle refresh exhausted retries for {id}: {e}"
                        );
                        return Ok(());
                    };

                    log::warn!(
                        "Kalshi background lifecycle refresh transient failure for {id}, retrying in {delay_ms}ms: {e}"
                    );

                    tokio::select! {
                        biased;
                        () = cancellation.cancelled() => anyhow::bail!("metadata refresh canceled"),
                        () = time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn refresh_instrument(
        &self,
        id: InstrumentId,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<()> {
        self.refresh(&[id], cancellation).await
    }

    async fn refresh(
        &self,
        ids: &[InstrumentId],
        cancellation: &CancellationToken,
    ) -> anyhow::Result<()> {
        refresh(
            &self.provider,
            ids,
            &self.context,
            &self.lifecycle,
            &self.sender,
            cancellation,
        )
        .await
    }

    async fn recheck_settlement(&self, id: InstrumentId, cancellation: &CancellationToken) {
        for millis in [250, 500, 1_000, 2_000] {
            let finalized = self
                .context
                .lock()
                .expect("context lock is not poisoned")
                .get(&id)
                .and_then(|instrument| instrument.info.as_ref())
                .is_some_and(|info| info["market"]["status"] == "finalized");

            if finalized {
                return;
            }

            time::sleep(Duration::from_millis(millis)).await;

            if let Err(e) = self.refresh(&[id], cancellation).await {
                if !cancellation.is_cancelled() {
                    log::warn!("Kalshi final settlement recheck failed: {e}");
                }

                return;
            }
        }
    }

    fn dispatch(&self, message: KalshiWsMessage) -> anyhow::Result<()> {
        let (data, quotes) = match message {
            KalshiWsMessage::Ticker(data) => (data, true),
            KalshiWsMessage::Trade(data) => (data, false),
            _ => return Ok(()),
        };

        let Some(ticker) = data
            .msg
            .get("market_ticker")
            .and_then(serde_json::Value::as_str)
        else {
            log::warn!("Kalshi data frame has no market ticker");
            return Ok(());
        };

        let Some(id) = self
            .instruments
            .iter()
            .find(|id| id.symbol.as_str() == ticker)
            .copied()
        else {
            return Ok(());
        };

        let demanded = self
            .demand
            .lock()
            .expect("demand lock is not poisoned")
            .get(&id)
            .is_some_and(|demand| {
                if quotes {
                    demand.quotes > 0
                } else {
                    demand.trades > 0
                }
            });

        if !demanded {
            return Ok(());
        }

        let ts_init = self.clock.get_time_ns();

        let result = {
            let context = self.context.lock().expect("context lock is not poisoned");

            let Some(instrument) = context.get(&id) else {
                return Ok(());
            };

            if quotes {
                parse::quote(data.msg, instrument, ts_init).map(|tick| tick.map(Data::Quote))
            } else {
                parse::trade(data.msg, instrument, ts_init).map(|tick| tick.map(Data::Trade))
            }
        };

        match result {
            Ok(Some(data)) => self
                .sender
                .send(DataEvent::Data(data))
                .map_err(|_| anyhow::anyhow!("data event receiver closed"))?,
            Ok(None) => {}
            Err(e) => log::warn!("Invalid Kalshi market data: {e}"),
        }

        Ok(())
    }
}

#[derive(Default)]
struct SessionRecovery {
    generation: Option<u64>,
    sequence: Option<(u64, u64)>,
    lifecycle_recovered: bool,
}

enum RecoveryAction {
    Ignore,
    Dispatch,
    Recover,
}

impl SessionRecovery {
    fn classify(&mut self, event: &KalshiWsEvent) -> RecoveryAction {
        let current = event.generation();

        if self
            .generation
            .is_some_and(|generation| current < generation)
        {
            return RecoveryAction::Ignore;
        }

        let new_generation = self.generation != Some(current);
        if new_generation {
            *self = Self {
                generation: Some(current),
                ..Self::default()
            };
        }

        let subscribed = matches!(event, KalshiWsEvent::Message { message: KalshiWsMessage::Subscribed { msg, .. }, .. } if msg.channel == KalshiChannel::MarketLifecycleV2);
        let ready = matches!(event, KalshiWsEvent::Ready { .. });
        let recover = new_generation || subscribed || (ready && !self.lifecycle_recovered);
        self.lifecycle_recovered |= subscribed || ready;

        let mut gap = false;

        if let Some((sid, seq)) = lifecycle_sequence(event) {
            if let Some((_, previous)) = self
                .sequence
                .filter(|(previous_sid, _)| sid == *previous_sid)
            {
                if seq <= previous {
                    return RecoveryAction::Ignore;
                }

                gap = seq != previous + 1;
            }

            self.sequence = Some((sid, seq));
        }

        if recover || gap {
            RecoveryAction::Recover
        } else {
            RecoveryAction::Dispatch
        }
    }
}

fn lifecycle_sequence(event: &KalshiWsEvent) -> Option<(u64, u64)> {
    if let KalshiWsEvent::Message { message, .. } = event
        && let Some((KalshiChannel::MarketLifecycleV2, data)) = message.data()
    {
        return Some((data.sid, data.seq?));
    }

    None
}

fn subscription(ids: &[InstrumentId], quotes: bool) -> anyhow::Result<KalshiSubscription> {
    Ok(KalshiSubscription {
        channel: if quotes {
            KalshiChannel::Ticker
        } else {
            KalshiChannel::Trade
        },
        market_tickers: ids
            .iter()
            .map(|id| parse_ticker(*id))
            .collect::<anyhow::Result<_>>()?,
    })
}

fn is_transient_http_error(error: &KalshiHttpError) -> bool {
    if error.is_retryable() {
        return true;
    }

    match error {
        KalshiHttpError::Status(status)
        | KalshiHttpError::Http { status, .. }
        | KalshiHttpError::Venue { status, .. } => *status == 429 || (500..=599).contains(status),
        KalshiHttpError::Network(_)
        | KalshiHttpError::Transport(_)
        | KalshiHttpError::Retry { .. } => true,
        KalshiHttpError::Discovery(inner) | KalshiHttpError::AfterSend(inner) => {
            is_transient_http_error(inner)
        }
        _ => false,
    }
}

fn is_transient_rest_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<KalshiHttpError>())
        .any(is_transient_http_error)
}

async fn refresh(
    provider: &KalshiInstrumentProvider,
    ids: &[InstrumentId],
    context: &Mutex<HashMap<InstrumentId, BinaryOption>>,
    lifecycle: &LifecycleTracker,
    sender: &EventSender<DataEvent>,
    cancellation: &CancellationToken,
) -> anyhow::Result<()> {
    for id in ids {
        let stamp = lifecycle.begin_read();

        let request = RequestInstrument::new(
            *id,
            None,
            None,
            None,
            UUID4::new(),
            provider.clock.get_time_ns(),
            None,
        );

        let instrument = tokio::select! {
            biased;
            () = cancellation.cancelled() => anyhow::bail!("metadata refresh canceled"),
            result = provider.load_instrument(&request) => result?,
        };
        lifecycle.apply(instrument, stamp, context, sender)?;
        anyhow::ensure!(
            context
                .lock()
                .expect("context lock is not poisoned")
                .contains_key(id),
            "fresh instrument metadata is unavailable during recovery"
        );
    }

    Ok(())
}

#[cfg(test)]
#[cfg(not(all(feature = "simulation", madsim)))]
mod tests {
    use std::{
        process::Command,
        sync::{Barrier, atomic::AtomicUsize},
    };

    use nautilus_common::testing::wait_until_async;
    use nautilus_core::UnixNanos;
    use nautilus_model::enums::{InstrumentCloseType, MarketStatusAction};
    use rstest::rstest;
    use serde_json::Value;

    use super::*;
    use crate::{
        common::{consts::KALSHI_CLIENT_ID, parse::parse_instrument_id},
        http::{
            models::{Event, Market},
            parse::parse_instrument,
        },
        websocket::messages::KalshiDataMessage,
    };

    impl KalshiDataClient {
        pub(crate) fn config(&self) -> &KalshiDataClientConfig {
            &self.config
        }

        pub(crate) fn instruments(&self) -> &[InstrumentId] {
            &self.instruments
        }

        pub(crate) fn cache(&self) -> &CacheView {
            &self.cache
        }
    }

    #[allow(
        dead_code,
        reason = "shared key fixtures serve both session and integration peers"
    )]
    mod keys {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/integration/keys.rs"
        ));
    }
    mod http_request {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/common/http_request.rs"
        ));
    }
    #[allow(
        dead_code,
        reason = "shared peer also serves the complete data-client integration suite"
    )]
    mod peer {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/common/data_peer.rs"
        ));
    }

    #[tokio::test]
    async fn closed_session_generation_cannot_report_connected() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let peer = peer::Peer::new().await;
            let id = parse_instrument_id("KXBTC15M-26OCT162345-45").unwrap();
            let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
            let mut client = KalshiDataClient::new(
                *KALSHI_CLIENT_ID,
                peer.config.clone(),
                vec![id],
                sender.into(),
            )
            .unwrap();
            let (ws_client, _receiver) = KalshiWebSocketClient::new(peer.config.clone()).unwrap();
            ws_client.connect().await.unwrap();
            client.ws_client = Some(ws_client.clone());
            client.connected.store(true, Ordering::Release);
            assert!(client.is_connected());

            // Keep the transport ready while the session generation closes admission
            client.session_tasks.begin_shutdown();
            assert!(client.is_disconnected());
            assert!(ws_client.is_active());
            ws_client.stop().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[derive(Clone, Copy)]
    enum SettlementRun {
        LateFinal,
        NoFinal,
        Disconnect,
        Failure,
    }

    #[rstest]
    #[case::late_final(SettlementRun::LateFinal)]
    #[case::bounded_non_final(SettlementRun::NoFinal)]
    #[case::cancel(SettlementRun::Disconnect)]
    #[case::fatal(SettlementRun::Failure)]
    #[tokio::test]
    async fn settlement_notification_rechecks_rest_until_final_or_bounded_stop(
        #[case] outcome: SettlementRun,
    ) {
        tokio::time::timeout(Duration::from_secs(12), async {
            let peer = peer::Peer::new().await;
            let values: Value =
                serde_json::from_str(include_str!("../test_data/instruments.json")).unwrap();
            let mut market = values["definitions"]["live"]["market"].clone();
            market["status"] = "determined".into();
            market["updated_time"] = "2026-10-17T03:30:00Z".into();
            *peer.market.lock().unwrap() = Some(market.clone());
            let id = parse_instrument_id("KXBTC15M-26OCT162345-45").unwrap();
            let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
            let mut client = KalshiDataClient::new(
                *KALSHI_CLIENT_ID,
                peer.config.clone(),
                vec![id],
                sender.into(),
            )
            .unwrap();
            client
                .subscribe_instrument_close(SubscribeInstrumentClose::new(
                    id,
                    Some(*KALSHI_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::from(1),
                    None,
                    None,
                ))
                .unwrap();

            if matches!(outcome, SettlementRun::Disconnect | SettlementRun::Failure) {
                client
                    .subscribe_quotes(SubscribeQuotes::new(
                        id,
                        Some(*KALSHI_CLIENT_ID),
                        None,
                        UUID4::new(),
                        UnixNanos::from(2),
                        None,
                        None,
                    ))
                    .unwrap();
            }

            client.connect().await.unwrap();
            let baseline = peer.requests.load(Ordering::SeqCst);

            let DataEvent::Data(Data::Instrument(instrument)) = events.recv().await.unwrap() else {
                panic!("expected bootstrap definition");
            };

            assert_eq!(instrument.id(), id);
            assert_eq!(client.session_tasks.len(), 1);
            peer.response_gate
                .forget_permits(tokio::sync::Semaphore::MAX_PERMITS);
            peer.response_gate.add_permits(3);
            assert!(events.try_recv().is_err());
            let frames: Value =
                serde_json::from_str(include_str!("../test_data/lifecycle.json")).unwrap();
            let mut frame = frames["frames"][2].clone();
            frame["type"] = "market_lifecycle_v2".into();
            frame["sid"] = 1.into();
            frame["seq"] = 1.into();
            frame["msg"]["market_ticker"] = id.symbol.as_str().into();
            frame["msg"]["event_type"] = "settled".into();
            peer.actions.send(("raw".into(), frame)).unwrap();
            peer.wait_requests(baseline + 3).await;
            if matches!(outcome, SettlementRun::Disconnect | SettlementRun::Failure) {
                peer.emit("ticker", id, false);
                assert!(matches!(
                    events.recv().await.unwrap(),
                    DataEvent::Data(Data::Quote(_))
                ));
                peer.wait_requests(baseline + 4).await;

                if matches!(outcome, SettlementRun::Failure) {
                    let mut invalid = frames["frames"][2].clone();
                    invalid["type"] = "market_lifecycle_v2".into();
                    invalid["sid"] = 1.into();
                    invalid["seq"] = 2.into();
                    invalid["sending_ts_ms"] = 1_792_208_702_000_u64.into();
                    invalid["msg"]["market_ticker"] = id.symbol.as_str().into();
                    invalid["msg"]["close_ts"] = "invalid".into();
                    peer.actions.send(("raw".into(), invalid)).unwrap();
                    wait_until_async(
                        || async { client.is_disconnected() },
                        Duration::from_secs(3),
                    )
                    .await;
                    market["status"] = "finalized".into();
                    market["settlement_value_dollars"] = "0.67".into();
                    market["settlement_ts"] = "2026-10-17T03:45:01.987654Z".into();
                    *peer.market.lock().unwrap() = Some(market);
                    peer.response_gate
                        .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
                    wait_until_async(
                        || async { client.session_tasks.all_finished() },
                        Duration::from_secs(3),
                    )
                    .await;
                } else {
                    client.disconnect().await.unwrap();
                }

                assert!(client.session_tasks.all_finished());
                assert_eq!(peer.requests.load(Ordering::SeqCst), baseline + 4);
                assert!(events.try_recv().is_err());
            } else if matches!(outcome, SettlementRun::LateFinal) {
                market["status"] = "finalized".into();
                market["updated_time"] = "2026-10-17T03:45:02.123456Z".into();
                market["settlement_value_dollars"] = "0.67".into();
                market["settlement_ts"] = "2026-10-17T03:45:01.987654Z".into();
                *peer.market.lock().unwrap() = Some(market);
                peer.response_gate
                    .add_permits(tokio::sync::Semaphore::MAX_PERMITS);

                let DataEvent::Data(Data::Instrument(instrument)) = events.recv().await.unwrap()
                else {
                    panic!("expected final definition");
                };

                let InstrumentAny::BinaryOption(final_definition) = *instrument else {
                    panic!("expected binary option");
                };

                let DataEvent::Data(Data::InstrumentClose(close)) = events.recv().await.unwrap()
                else {
                    panic!("expected final close")
                };

                assert_eq!(
                    final_definition.info.as_ref().unwrap()["market"]["status"],
                    "finalized"
                );
                assert_eq!(close.instrument_id, id);
                assert_eq!(close.close_price.as_decimal(), "0.67".parse().unwrap());
                assert_eq!(close.ts_event.as_u64(), 1_792_208_701_987_654_000);
                assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
                assert_eq!(peer.requests.load(Ordering::SeqCst), baseline + 6);
                assert!(events.try_recv().is_err());
                client.disconnect().await.unwrap();
            } else {
                peer.response_gate
                    .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
                peer.wait_requests(baseline + 15).await;
                assert_eq!(peer.requests.load(Ordering::SeqCst), baseline + 15);
                assert!(events.try_recv().is_err());
                client.disconnect().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    #[rstest]
    #[case::stale_definition(false)]
    #[case::settlement_replay(true)]
    #[tokio::test]
    async fn refresh_continues_after_a_stale_market(#[case] settlement_replay: bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let peer = peer::Peer::new().await;
            let fixtures: Value =
                serde_json::from_str(include_str!("../test_data/instruments.json")).unwrap();
            let mut market: Market =
                serde_json::from_value(fixtures["definitions"]["live"]["market"].clone()).unwrap();
            let event: Event =
                serde_json::from_value(fixtures["definitions"]["live"]["event"].clone()).unwrap();
            market.updated_time = crate::http::models::Field::Value(market.close_time);
            market.yes_sub_title = "newer first market".into();
            let clock = get_atomic_clock_realtime();
            let current = parse_instrument(&market, &event, clock.get_time_ns()).unwrap();
            let first = current.id;
            let second = parse_instrument_id("MARKET-B").unwrap();
            let lifecycle = LifecycleTracker::default();
            let context = Mutex::new(HashMap::new());
            let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
            let sender: EventSender<DataEvent> = sender.into();
            let cancellation = CancellationToken::new();

            let provider = KalshiInstrumentProvider::new(
                KalshiHttpClient::new(&peer.config).unwrap(),
                clock,
                sender.clone(),
            );

            if settlement_replay {
                lifecycle
                    .subscribe(first, true, true, &context, &sender, clock.get_time_ns())
                    .unwrap();
            }

            lifecycle
                .apply(current, lifecycle.begin_read(), &context, &sender)
                .unwrap();
            assert!(matches!(
                output.try_recv().unwrap(),
                DataEvent::Data(Data::Instrument(instrument)) if instrument.id() == first
            ));

            if settlement_replay {
                let mut finalized = fixtures["definitions"]["live"]["market"].clone();
                finalized.as_object_mut().unwrap().remove("updated_time");
                finalized["status"] = "finalized".into();
                finalized["result"] = "no".into();
                finalized["settlement_value_dollars"] = "0.00".into();
                finalized["settlement_ts"] = serde_json::to_value(market.close_time).unwrap();
                *peer.market.lock().unwrap() = Some(finalized.clone());

                refresh(
                    &provider,
                    &[first],
                    &context,
                    &lifecycle,
                    &sender,
                    &cancellation,
                )
                .await
                .unwrap();

                assert!(matches!(
                    output.try_recv().unwrap(),
                    DataEvent::Data(Data::Instrument(instrument)) if instrument.id() == first
                ));
                assert!(matches!(
                    output.try_recv().unwrap(),
                    DataEvent::Data(Data::InstrumentClose(close)) if close.instrument_id == first
                ));
                finalized["result"] = "".into();
                *peer.market.lock().unwrap() = Some(finalized);
            }

            refresh(
                &provider,
                &[first, second],
                &context,
                &lifecycle,
                &sender,
                &cancellation,
            )
            .await
            .unwrap();

            let context = context.lock().unwrap();
            assert_eq!(
                context[&first].description.unwrap().as_str(),
                "newer first market"
            );
            assert_eq!(context[&second].description.unwrap().as_str(), "revision-0");

            if settlement_replay {
                assert_eq!(
                    context[&first].info.as_ref().unwrap()["market"]["result"],
                    "no"
                );
            }

            assert!(matches!(
                output.try_recv().unwrap(),
                DataEvent::Data(Data::Instrument(instrument)) if instrument.id() == second
            ));
            assert!(output.try_recv().is_err());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn slow_periodic_refresh_yields_to_queued_market_data() {
        let mut peer = peer::Peer::new().await;
        peer.config.http_timeout_secs = 300;
        let fixtures: Value =
            serde_json::from_str(include_str!("../test_data/instruments.json")).unwrap();
        let mut initial_market = fixtures["definitions"]["live"]["market"].clone();
        initial_market["close_time"] = "2099-01-01T00:00:00Z".into();
        initial_market["latest_expiration_time"] = "2099-01-02T00:00:00Z".into();
        *peer.market.lock().unwrap() = Some(initial_market.clone());
        let market: Market = serde_json::from_value(initial_market.clone()).unwrap();
        let event: Event =
            serde_json::from_value(fixtures["definitions"]["live"]["event"].clone()).unwrap();
        let instrument = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let id = instrument.id;
        let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = sender.into();
        let clock = get_atomic_clock_realtime();

        let provider = Arc::new(KalshiInstrumentProvider::new(
            KalshiHttpClient::new(&peer.config).unwrap(),
            clock,
            sender.clone(),
        ));

        let (ws_client, _events) = KalshiWebSocketClient::new(peer.config.clone()).unwrap();

        let tasks = TaskGroup::new();

        let refresh_interval = Duration::from_secs(60);

        let session = Session {
            provider,
            lifecycle: Arc::default(),
            books: BookSyncTracker::new(&[id], Duration::from_secs(10)),
            tasks: tasks.spawner().unwrap(),
            instruments: vec![id],
            context: Arc::new(Mutex::new(HashMap::from([(id, instrument)]))),
            demand: Arc::new(Mutex::new(HashMap::from([(
                id,
                Demand {
                    quotes: 0,
                    trades: 1,
                },
            )]))),
            sender,
            connected: Arc::new(AtomicBool::new(true)),
            ws_client,
            clock,
            refresh_interval,
        };

        let (input, receiver) = tokio::sync::mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let (startup, initialized) = tokio::sync::oneshot::channel();
        let session = session.run(receiver, cancellation.clone(), startup);
        let run = tokio::spawn(session); // tokio-import-ok

        tokio::time::timeout(Duration::from_secs(5), async {
            input.send(KalshiWsEvent::Ready { generation: 0 }).unwrap();
            initialized.await.unwrap().unwrap();
        })
        .await
        .unwrap();

        let baseline = peer.requests.load(Ordering::SeqCst);
        peer.response_gate
            .forget_permits(tokio::sync::Semaphore::MAX_PERMITS);
        tokio::time::pause();
        tokio::time::advance(refresh_interval).await;
        tokio::time::resume();

        tokio::time::timeout(Duration::from_secs(5), peer.wait_requests(baseline + 1))
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(refresh_interval * 2).await;
        tokio::time::resume();

        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let payloads: Value =
                serde_json::from_str(include_str!("../test_data/market_data.json")).unwrap();
            input
                .send(KalshiWsEvent::Message {
                    generation: 0,
                    message: KalshiWsMessage::Trade(KalshiDataMessage {
                        id: None,
                        sid: 1,
                        seq: Some(1),
                        sending_ts_ms: None,
                        msg: payloads["trade"].clone(),
                    }),
                })
                .unwrap();

            loop {
                if let DataEvent::Data(Data::Trade(tick)) = output.recv().await.unwrap() {
                    return tick;
                }
            }
        })
        .await;

        let tick = result.expect("queued trade must progress while the REST response is held");
        assert_eq!(tick.instrument_id, id);
        assert_eq!(tick.size.as_decimal(), "7.25".parse().unwrap());
        assert_eq!(tick.price.as_decimal(), "0.123456".parse().unwrap());
        assert_eq!(peer.requests.load(Ordering::SeqCst), baseline + 1);

        tokio::time::timeout(Duration::from_secs(5), async {
            peer.revision.store(1, Ordering::SeqCst);
            peer.response_gate
                .add_permits(tokio::sync::Semaphore::MAX_PERMITS);

            let DataEvent::Data(Data::Instrument(instrument)) = output.recv().await.unwrap() else {
                panic!("expected the periodic definition");
            };

            let InstrumentAny::BinaryOption(instrument) = *instrument else {
                panic!("expected a Kalshi binary option");
            };

            assert_eq!(instrument.description.unwrap().as_str(), "revision-1");
            peer.response_gate
                .forget_permits(tokio::sync::Semaphore::MAX_PERMITS);
        })
        .await
        .unwrap();

        let margin = Duration::from_secs(5);
        tokio::time::pause();
        tokio::time::advance(refresh_interval.checked_sub(margin).unwrap()).await;
        tokio::time::resume();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.wait_requests(baseline + 4))
                .await
                .is_err(),
            "the next scan must wait one interval after completion",
        );

        tokio::time::pause();
        tokio::time::advance(margin).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(5), peer.wait_requests(baseline + 4))
            .await
            .unwrap();
        cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap();
        peer.revision.store(2, Ordering::SeqCst);
        peer.response_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), output.recv())
                .await
                .unwrap()
                .is_none(),
            "a terminated session must not publish a delayed refresh",
        );
    }

    #[derive(Clone, Copy)]
    enum NonBlockingRefreshTrigger {
        Lifecycle,
        SequenceGap,
        Recovery,
    }

    #[rstest]
    #[case::lifecycle(NonBlockingRefreshTrigger::Lifecycle)]
    #[case::sequence_gap(NonBlockingRefreshTrigger::SequenceGap)]
    #[case::recovery(NonBlockingRefreshTrigger::Recovery)]
    #[tokio::test]
    async fn slow_lifecycle_and_recovery_refreshes_yield_to_queued_market_data(
        #[case] trigger: NonBlockingRefreshTrigger,
    ) {
        let mut peer = peer::Peer::new().await;
        peer.config.http_timeout_secs = 300;
        let fixtures: Value =
            serde_json::from_str(include_str!("../test_data/instruments.json")).unwrap();
        let mut initial_market = fixtures["definitions"]["live"]["market"].clone();
        initial_market["close_time"] = "2099-01-01T00:00:00Z".into();
        initial_market["latest_expiration_time"] = "2099-01-02T00:00:00Z".into();
        *peer.market.lock().unwrap() = Some(initial_market.clone());
        let market: Market = serde_json::from_value(initial_market.clone()).unwrap();
        let event: Event =
            serde_json::from_value(fixtures["definitions"]["live"]["event"].clone()).unwrap();
        let instrument = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let id = instrument.id;
        let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = sender.into();
        let clock = get_atomic_clock_realtime();

        let provider = Arc::new(KalshiInstrumentProvider::new(
            KalshiHttpClient::new(&peer.config).unwrap(),
            clock,
            sender.clone(),
        ));
        let (ws_client, _events) = KalshiWebSocketClient::new(peer.config.clone()).unwrap();
        let tasks = TaskGroup::new();

        let session = Session {
            provider,
            lifecycle: Arc::default(),
            books: BookSyncTracker::new(&[id], Duration::from_secs(10)),
            tasks: tasks.spawner().unwrap(),
            instruments: vec![id],
            context: Arc::new(Mutex::new(HashMap::from([(id, instrument)]))),
            demand: Arc::new(Mutex::new(HashMap::from([(
                id,
                Demand {
                    quotes: 0,
                    trades: 1,
                },
            )]))),
            sender,
            connected: Arc::new(AtomicBool::new(true)),
            ws_client,
            clock,
            refresh_interval: Duration::from_secs(60),
        };
        session
            .lifecycle
            .subscribe(
                id,
                false,
                true,
                &session.context,
                &session.sender,
                UnixNanos::from(1),
            )
            .unwrap();

        let (input, receiver) = tokio::sync::mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let (startup, initialized) = tokio::sync::oneshot::channel();
        let run = tokio::spawn(session.run(receiver, cancellation.clone(), startup)); // tokio-import-ok

        tokio::time::timeout(Duration::from_secs(5), async {
            input.send(KalshiWsEvent::Ready { generation: 0 }).unwrap();
            initialized.await.unwrap().unwrap();
        })
        .await
        .unwrap();

        // Drain startup Instrument + initial InstrumentStatus
        while output.try_recv().is_ok() {}

        let lifecycle_frames: Value =
            serde_json::from_str(include_str!("../test_data/lifecycle.json")).unwrap();
        let mut unselected = lifecycle_frames["frames"][0].clone();
        unselected["msg"]["market_ticker"] = "UNSELECTED-MARKET".into();

        if matches!(trigger, NonBlockingRefreshTrigger::SequenceGap) {
            input
                .send(KalshiWsEvent::Message {
                    generation: 0,
                    message: KalshiWsMessage::MarketLifecycleV2(KalshiDataMessage {
                        id: None,
                        sid: 11,
                        seq: Some(1),
                        sending_ts_ms: unselected["sending_ts_ms"].as_u64(),
                        msg: unselected["msg"].clone(),
                    }),
                })
                .unwrap();
        }

        let baseline = peer.requests.load(Ordering::SeqCst);
        peer.response_gate
            .forget_permits(tokio::sync::Semaphore::MAX_PERMITS);

        let trade_generation = match trigger {
            NonBlockingRefreshTrigger::Lifecycle => {
                let activated = lifecycle_frames["frames"][1].clone();
                input
                    .send(KalshiWsEvent::Message {
                        generation: 0,
                        message: KalshiWsMessage::MarketLifecycleV2(KalshiDataMessage {
                            id: None,
                            sid: 11,
                            seq: Some(2),
                            sending_ts_ms: activated["sending_ts_ms"].as_u64(),
                            msg: activated["msg"].clone(),
                        }),
                    })
                    .unwrap();
                0
            }
            NonBlockingRefreshTrigger::SequenceGap => {
                let mut gap_frame = unselected;
                gap_frame["seq"] = 3.into();
                input
                    .send(KalshiWsEvent::Message {
                        generation: 0,
                        message: KalshiWsMessage::MarketLifecycleV2(KalshiDataMessage {
                            id: None,
                            sid: 11,
                            seq: Some(3),
                            sending_ts_ms: gap_frame["sending_ts_ms"].as_u64(),
                            msg: gap_frame["msg"].clone(),
                        }),
                    })
                    .unwrap();
                0
            }
            NonBlockingRefreshTrigger::Recovery => {
                input.send(KalshiWsEvent::Ready { generation: 1 }).unwrap();
                1
            }
        };

        tokio::time::timeout(Duration::from_secs(5), peer.wait_requests(baseline + 1))
            .await
            .unwrap();

        let payloads: Value =
            serde_json::from_str(include_str!("../test_data/market_data.json")).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            input
                .send(KalshiWsEvent::Message {
                    generation: trade_generation,
                    message: KalshiWsMessage::Trade(KalshiDataMessage {
                        id: None,
                        sid: 1,
                        seq: Some(1),
                        sending_ts_ms: None,
                        msg: payloads["trade"].clone(),
                    }),
                })
                .unwrap();

            loop {
                if let DataEvent::Data(Data::Trade(tick)) = output.recv().await.unwrap() {
                    return tick;
                }
            }
        })
        .await;

        let tick = result.expect("queued trade must progress while REST refresh is held");
        assert_eq!(tick.instrument_id, id);
        assert_eq!(peer.requests.load(Ordering::SeqCst), baseline + 1);

        // Inject a transient REST outage (3 consecutive 503s exhaust HTTP client retries and
        // trigger Session's bounded background retry) while changing market status to inactive.
        let mut updated_market = initial_market;
        updated_market["status"] = "inactive".into();
        updated_market["updated_time"] = "2026-10-17T03:30:05Z".into();
        *peer.market.lock().unwrap() = Some(updated_market);
        peer.revision.store(1, Ordering::SeqCst);
        peer.fail_requests.store(3, Ordering::SeqCst);
        peer.response_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);

        // Wait for the transient 503 failure attempt and confirm queued market data still flows.
        tokio::time::timeout(Duration::from_secs(5), peer.wait_requests(baseline + 3))
            .await
            .unwrap();
        let after_failure_trade = tokio::time::timeout(Duration::from_secs(5), async {
            input
                .send(KalshiWsEvent::Message {
                    generation: trade_generation,
                    message: KalshiWsMessage::Trade(KalshiDataMessage {
                        id: None,
                        sid: 1,
                        seq: Some(2),
                        sending_ts_ms: None,
                        msg: payloads["trade"].clone(),
                    }),
                })
                .unwrap();

            loop {
                if let DataEvent::Data(Data::Trade(tick)) = output.recv().await.unwrap() {
                    return tick;
                }
            }
        })
        .await;
        assert_eq!(
            after_failure_trade
                .expect("queued trade must progress after transient REST failure")
                .instrument_id,
            id,
        );

        // Verify the bounded retry succeeds and publishes both refreshed definition and status.
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut saw_instrument = false;
            let mut saw_status = false;

            while !(saw_instrument && saw_status) {
                match output.recv().await.unwrap() {
                    DataEvent::Data(Data::Instrument(instrument)) => {
                        let InstrumentAny::BinaryOption(instrument) = *instrument else {
                            panic!("expected a Kalshi binary option");
                        };
                        assert_eq!(instrument.description.unwrap().as_str(), "revision-1");
                        saw_instrument = true;
                    }
                    DataEvent::Data(Data::InstrumentStatus(status)) => {
                        assert_eq!(status.instrument_id, id);
                        assert_eq!(status.action, MarketStatusAction::Pause);
                        saw_status = true;
                    }
                    other => panic!("unexpected event while waiting for retry recovery: {other:?}"),
                }
            }
        })
        .await
        .unwrap();

        peer.response_gate
            .forget_permits(tokio::sync::Semaphore::MAX_PERMITS);

        cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap();
        peer.revision.store(2, Ordering::SeqCst);
        peer.response_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), output.recv())
                .await
                .unwrap()
                .is_none(),
            "a terminated session must not publish a delayed refresh",
        );
    }

    #[tokio::test]
    async fn overlapping_lifecycle_and_gap_refreshes_coalesce_and_reach_later_markets() {
        let peer = peer::Peer::new().await;
        let fixtures: Value =
            serde_json::from_str(include_str!("../test_data/instruments.json")).unwrap();
        let mut initial_market = fixtures["definitions"]["live"]["market"].clone();
        initial_market["close_time"] = "2099-01-01T00:00:00Z".into();
        initial_market["latest_expiration_time"] = "2099-01-02T00:00:00Z".into();
        *peer.market.lock().unwrap() = Some(initial_market.clone());
        let market: Market = serde_json::from_value(initial_market.clone()).unwrap();
        let event: Event =
            serde_json::from_value(fixtures["definitions"]["live"]["event"].clone()).unwrap();
        let first_inst = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let first = first_inst.id;
        let mut second_market = market.clone();
        second_market.ticker = "MARKET-B".into();
        let second_inst = parse_instrument(&second_market, &event, UnixNanos::from(1)).unwrap();
        let second = second_inst.id;

        let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = sender.into();
        let clock = get_atomic_clock_realtime();
        let provider = Arc::new(KalshiInstrumentProvider::new(
            KalshiHttpClient::new(&peer.config).unwrap(),
            clock,
            sender.clone(),
        ));
        let (ws_client, _events) = KalshiWebSocketClient::new(peer.config.clone()).unwrap();
        let tasks = TaskGroup::new();

        let session = Session {
            provider,
            lifecycle: Arc::default(),
            books: BookSyncTracker::new(&[first, second], Duration::from_secs(10)),
            tasks: tasks.spawner().unwrap(),
            instruments: vec![first, second],
            context: Arc::new(Mutex::new(HashMap::from([
                (first, first_inst),
                (second, second_inst),
            ]))),
            demand: Arc::new(Mutex::new(HashMap::new())),
            sender,
            connected: Arc::new(AtomicBool::new(true)),
            ws_client,
            clock,
            refresh_interval: Duration::from_secs(60),
        };

        let (input, receiver) = tokio::sync::mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let (startup, initialized) = tokio::sync::oneshot::channel();
        let run = tokio::spawn(session.run(receiver, cancellation.clone(), startup)); // tokio-import-ok

        tokio::time::timeout(Duration::from_secs(5), async {
            input.send(KalshiWsEvent::Ready { generation: 0 }).unwrap();
            initialized.await.unwrap().unwrap();
        })
        .await
        .unwrap();

        while output.try_recv().is_ok() {}

        let lifecycle_frames: Value =
            serde_json::from_str(include_str!("../test_data/lifecycle.json")).unwrap();
        let activated = lifecycle_frames["frames"][1].clone();

        // 1. Repeated non-gap lifecycle frames for `first` while REST is held must coalesce to
        // one active + at most one follow-up refresh (2 * 3 = 6 HTTP calls instead of 4 * 3 = 12).
        let baseline = peer.requests.load(Ordering::SeqCst);
        peer.response_gate
            .forget_permits(tokio::sync::Semaphore::MAX_PERMITS);

        for seq in 1..=4_u64 {
            input
                .send(KalshiWsEvent::Message {
                    generation: 0,
                    message: KalshiWsMessage::MarketLifecycleV2(KalshiDataMessage {
                        id: None,
                        sid: 11,
                        seq: Some(seq),
                        sending_ts_ms: activated["sending_ts_ms"].as_u64().map(|ts| ts + seq),
                        msg: activated["msg"].clone(),
                    }),
                })
                .unwrap();
        }

        tokio::time::timeout(Duration::from_secs(5), peer.wait_requests(baseline + 1))
            .await
            .unwrap();
        tokio::task::yield_now().await;
        assert_eq!(peer.requests.load(Ordering::SeqCst), baseline + 1);

        peer.revision.store(1, Ordering::SeqCst);
        peer.response_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        tokio::time::timeout(Duration::from_secs(5), peer.wait_requests(baseline + 6))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(peer.requests.load(Ordering::SeqCst), baseline + 6);

        // 2. Repeated sequence gaps while a full scan is on `first` must let the active scan
        // reach `second` before starting one coalesced follow-up scan.
        let scan_baseline = peer.requests.load(Ordering::SeqCst);
        peer.request_paths.lock().unwrap().clear();
        peer.response_gate
            .forget_permits(tokio::sync::Semaphore::MAX_PERMITS);

        let mut gap_msg = activated["msg"].clone();
        gap_msg["market_ticker"] = "UNSELECTED-MARKET".into();

        // First gap (4 -> 6) starts the full scan on `first`.
        input
            .send(KalshiWsEvent::Message {
                generation: 0,
                message: KalshiWsMessage::MarketLifecycleV2(KalshiDataMessage {
                    id: None,
                    sid: 11,
                    seq: Some(6),
                    sending_ts_ms: None,
                    msg: gap_msg.clone(),
                }),
            })
            .unwrap();

        tokio::time::timeout(
            Duration::from_secs(5),
            peer.wait_requests(scan_baseline + 1),
        )
        .await
        .unwrap();

        // Two more gaps (6 -> 8, 8 -> 10) arrive while `first` is held in flight.
        for seq in [8_u64, 10_u64] {
            input
                .send(KalshiWsEvent::Message {
                    generation: 0,
                    message: KalshiWsMessage::MarketLifecycleV2(KalshiDataMessage {
                        id: None,
                        sid: 11,
                        seq: Some(seq),
                        sending_ts_ms: None,
                        msg: gap_msg.clone(),
                    }),
                })
                .unwrap();
        }
        tokio::task::yield_now().await;
        assert_eq!(peer.requests.load(Ordering::SeqCst), scan_baseline + 1);

        peer.revision.store(2, Ordering::SeqCst);
        peer.response_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);

        // Expect exactly 2 full scans * 2 markets * 3 calls = 12 HTTP requests (not restarted per gap).
        tokio::time::timeout(
            Duration::from_secs(5),
            peer.wait_requests(scan_baseline + 12),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(peer.requests.load(Ordering::SeqCst), scan_baseline + 12);

        let market_order: Vec<String> = peer
            .request_paths
            .lock()
            .unwrap()
            .iter()
            .filter_map(|path| {
                path.strip_prefix("/trade-api/v2/markets/")
                    .map(str::to_owned)
            })
            .collect();
        assert_eq!(
            market_order,
            vec![
                first.symbol.as_str(),
                second.symbol.as_str(),
                first.symbol.as_str(),
                second.symbol.as_str(),
            ],
        );

        cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn background_refresh_keeps_treating_conflicting_final_settlement_as_error() {
        let peer = peer::Peer::new().await;
        let fixtures: Value =
            serde_json::from_str(include_str!("../test_data/instruments.json")).unwrap();
        let mut finalized = fixtures["definitions"]["live"]["market"].clone();
        finalized["status"] = "finalized".into();
        finalized["result"] = "yes".into();
        finalized["settlement_value_dollars"] = "1.0000".into();
        finalized["settlement_ts"] = "2026-10-17T03:45:01.987654Z".into();
        finalized["updated_time"] = "2026-10-17T03:45:02Z".into();
        *peer.market.lock().unwrap() = Some(finalized.clone());

        let market: Market = serde_json::from_value(finalized.clone()).unwrap();
        let event: Event =
            serde_json::from_value(fixtures["definitions"]["live"]["event"].clone()).unwrap();
        let instrument = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let id = instrument.id;

        let (sender, _output) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = sender.into();
        let clock = get_atomic_clock_realtime();
        let provider = Arc::new(KalshiInstrumentProvider::new(
            KalshiHttpClient::new(&peer.config).unwrap(),
            clock,
            sender.clone(),
        ));
        let (ws_client, _events) = KalshiWebSocketClient::new(peer.config.clone()).unwrap();
        let tasks = TaskGroup::new();

        let session = Session {
            provider,
            lifecycle: Arc::default(),
            books: BookSyncTracker::new(&[id], Duration::from_secs(10)),
            tasks: tasks.spawner().unwrap(),
            instruments: vec![id],
            context: Arc::new(Mutex::new(HashMap::from([(id, instrument)]))),
            demand: Arc::new(Mutex::new(HashMap::new())),
            sender,
            connected: Arc::new(AtomicBool::new(true)),
            ws_client,
            clock,
            refresh_interval: Duration::from_secs(60),
        };

        let (input, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        input.send(KalshiWsEvent::Ready { generation: 0 }).unwrap();

        // Startup applies the first finalized close (1.0000).
        // Override with conflicting settlement before triggering background recovery.
        let (startup_tx, startup_rx) = tokio::sync::oneshot::channel();
        let mut startup = Some(startup_tx);

        let receive_task = async {
            tokio::select! {
                res = session.receive(&mut receiver, &cancellation, &mut startup) => res,
            }
        };

        let mut conflict = finalized;
        conflict["settlement_value_dollars"] = "0.0000".into();
        conflict["settlement_ts"] = "2026-10-17T03:45:03.000000Z".into();

        tokio::time::timeout(Duration::from_secs(5), async {
            let err = tokio::join!(receive_task, async {
                startup_rx.await.unwrap().unwrap();
                *peer.market.lock().unwrap() = Some(conflict);
                let baseline = peer.requests.load(Ordering::SeqCst);
                input.send(KalshiWsEvent::Ready { generation: 1 }).unwrap();
                baseline
            })
            .0
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("conflicting final settlement evidence"),
                "unexpected error: {err:#}",
            );
        })
        .await
        .unwrap();
    }

    #[rstest]
    fn canceled_ready_requests_do_not_poll_their_work() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "data::tests::canceled_ready_requests_child",
                "--test-threads=1",
            ])
            .env("NAUTILUS_KALSHI_CANCEL_TEST", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed;"));
    }

    #[rstest]
    fn canceled_ready_requests_child() {
        if std::env::var_os("NAUTILUS_KALSHI_CANCEL_TEST").is_none() {
            return;
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        nautilus_common::live::set_runtime(runtime).unwrap();
        let (blocked, observed) = std::sync::mpsc::channel();
        let gate = Arc::new(Barrier::new(2));
        let blocker_gate = Arc::clone(&gate);

        let blocker = nautilus_common::live::get_runtime().spawn(async move {
            blocked.send(()).unwrap();
            blocker_gate.wait();
        });

        observed.recv_timeout(Duration::from_secs(1)).unwrap();
        let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
        let id = parse_instrument_id("MARKET-A").unwrap();
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            KalshiDataClientConfig::default(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        let polled = Arc::new(AtomicUsize::new(0));
        for _ in 0..64 {
            let polled = Arc::clone(&polled);
            client
                .spawn_request(async move {
                    polled.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .unwrap();
        }

        client.stop().unwrap();
        gate.wait();
        nautilus_common::live::get_runtime().block_on(async {
            client.disconnect().await.unwrap();
            blocker.await.unwrap();
        });

        assert_eq!(polled.load(Ordering::SeqCst), 0);
    }
}
