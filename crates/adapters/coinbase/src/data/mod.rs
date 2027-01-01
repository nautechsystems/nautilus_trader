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

//! Coinbase Advanced Trade data client for NautilusTrader.
//!
//! Implements the [`DataClient`] trait, providing market data subscriptions and
//! historical data requests through the Coinbase Advanced Trade API.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::{
    cache::InstrumentLookupError,
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    config::check_range,
    live::{dst::time::Instant, runner::get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent,
        data::{
            BarsResponse, BookResponse, DataRequestFailed, DataResponse, InstrumentResponse,
            InstrumentsResponse, RequestBars, RequestBookSnapshot, RequestInstrument,
            RequestInstruments, RequestTrades, SubscribeBars, SubscribeBookDeltas,
            SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
            SubscribeInstrumentStatus, SubscribeMarkPrices, SubscribeQuotes, SubscribeTrades,
            TradesResponse, UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeFundingRates,
            UnsubscribeIndexPrices, UnsubscribeInstrument, UnsubscribeInstrumentStatus,
            UnsubscribeMarkPrices, UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
};
use nautilus_core::{
    AtomicMap, UUID4,
    datetime::{datetime_to_unix_nanos, try_datetime_to_unix_nanos},
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControl,
    book::snapshot::{SnapshotGate, snapshot_expired},
    task::{TaskGroup, TaskGroupGuard, TaskSpawner},
};
use nautilus_model::{
    data::{
        Data, InstrumentStatus, OrderBookDeltas,
        bar::{BAR_SPEC_5_MINUTE_LAST, get_bar_interval_ns},
    },
    enums::{BookAction, BookType},
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
};
use nautilus_network::error::SendError;
use parking_lot::Mutex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

pub(crate) mod poll;

use crate::{
    book::{
        BookSequenceOutcome,
        recovery::{
            BookRecovery, spawn_recovery_monitor, spawn_recovery_task, spawn_task, start_recovery,
        },
        sync::BookSyncTracker,
    },
    common::{
        consts::COINBASE_VENUE, credential::CoinbaseCredential, enums::CoinbaseWsChannel,
        parse::bar_type_to_granularity,
    },
    config::CoinbaseDataClientConfig,
    data::poll::DerivPollManager,
    http::{
        client::{CoinbaseHttpClient, data_client_retry_config},
        models::{PriceBook, Product, TickerResponse, Trade},
        parse::{
            collect_response_rows, parse_bars_response, parse_product_book_snapshot,
            parse_response_rows, parse_rfc3339_timestamp, parse_trade_tick_at,
        },
    },
    provider::{CoinbaseInstrumentProvider, InstrumentDefinitions},
    websocket::{
        client::{BookWriteResponse, CoinbaseWebSocketClient},
        error::CoinbaseWsError,
        handler::{BookPublication, FeedOutput, NautilusWsMessage},
        parse::candle_bar_type,
    },
};

/// Data client for Coinbase Advanced Trade.
///
/// Owns an HTTP client, WebSocket client, and instrument provider. Bootstraps
/// instruments on connect, subscribes to WS channels for live data, and handles
/// historical data requests through the REST API.
#[derive(Debug)]
pub struct CoinbaseDataClient {
    client_id: ClientId,
    config: CoinbaseDataClientConfig,
    http_client: CoinbaseHttpClient,
    ws_client: CoinbaseWebSocketClient,
    provider: CoinbaseInstrumentProvider,
    session_established: AtomicBool,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    data_sender: EventSender<DataEvent>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    instrument_publish_lock: Arc<Mutex<()>>,
    deriv_polls: DerivPollManager,
    clock: &'static AtomicTime,
    instrument_status_subs: Arc<Mutex<AHashMap<InstrumentId, Ustr>>>,
    book_sync: BookSyncTracker,
    /// Maps each subscribed book to the wire `product_id` its `level2` subscription uses.
    book_products: Arc<AtomicMap<InstrumentId, Ustr>>,
}

impl CoinbaseDataClient {
    /// Creates a new [`CoinbaseDataClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP or WebSocket timeout is zero or the HTTP client fails to initialize.
    pub fn new(client_id: ClientId, config: CoinbaseDataClientConfig) -> anyhow::Result<Self> {
        check_range(
            "http_timeout_secs",
            config.http_timeout_secs > 0,
            "must be positive",
        )?;
        check_range(
            "ws_timeout_secs",
            config.ws_timeout_secs > 0,
            "must be positive",
        )?;

        let clock = get_atomic_clock_realtime();
        let data_sender = get_data_event_sender();

        let retry_config = data_client_retry_config();
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let http_client = match CoinbaseCredential::resolve(
            config.api_key.as_ref().map(|value| value.expose_secret()),
            config
                .api_secret
                .as_ref()
                .map(|value| value.expose_secret()),
        ) {
            Some(credential) => CoinbaseHttpClient::with_credentials(
                credential,
                config.environment,
                config.http_timeout_secs,
                proxy_url.clone(),
                Some(retry_config),
            )
            .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?,
            None => CoinbaseHttpClient::new(
                config.environment,
                config.http_timeout_secs,
                proxy_url.clone(),
                Some(retry_config),
            )
            .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?,
        };

        if let Some(url) = &config.base_url_rest {
            http_client.set_base_url(url.clone());
        }

        let ws_url = config.ws_url();
        let ws_client = CoinbaseWebSocketClient::new(&ws_url, config.transport_backend, proxy_url)
            .with_connect_timeout(config.ws_timeout_secs)
            .with_market_data_routing()
            .with_socket_control(SocketControl::new(
                client_id,
                Some(*COINBASE_VENUE),
                "coinbase-data-streams",
            ));
        let provider = CoinbaseInstrumentProvider::new(http_client.clone());

        let deriv_polls = DerivPollManager::new(
            http_client.clone(),
            data_sender.clone(),
            clock,
            config.derivatives_poll_interval_secs,
        );

        let session_tasks = TaskGroup::new();
        let command_tasks = TaskGroup::new();

        Ok(Self {
            client_id,
            config,
            http_client,
            ws_client,
            provider,
            session_established: AtomicBool::new(false),
            cancellation_token: session_tasks.cancellation_token(),
            session_tasks,
            command_tasks,
            shutdown_errors: Vec::new(),
            data_sender,
            instruments: Arc::new(AtomicMap::new()),
            instrument_publish_lock: Arc::new(Mutex::new(())),
            deriv_polls,
            clock,
            instrument_status_subs: Arc::new(Mutex::new(AHashMap::new())),
            book_sync: BookSyncTracker::default(),
            book_products: Arc::new(AtomicMap::new()),
        })
    }

    fn venue(&self) -> Venue {
        *COINBASE_VENUE
    }

    fn spawn_command<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Err(e) = self.command_tasks.spawn(future) {
            log::warn!("Skipping Coinbase data command after shutdown began: {e}");
        }
    }

    fn spawn_request<T>(
        &self,
        description: &'static str,
        request_id: UUID4,
        request: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
        complete: impl FnOnce(&RequestCompletion, anyhow::Result<T>) + Send + 'static,
    ) -> anyhow::Result<()> {
        let tasks = self.command_tasks.spawner()?;
        let cancel = tasks.cancellation_token();

        let completion = Arc::new(RequestCompletion {
            sender: self.data_sender.clone(),
            description,
            request_id,
            pending: AtomicBool::new(true),
        });

        let task_completion = completion.clone();

        let admission = tasks.spawn(async move {
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(task_completion.cancelled()),
                result = request => result,
            };
            complete(&task_completion, result);
        });

        // Keep the guard alive until admission decides who owns completion
        if let Err(e) = admission {
            completion.pending.store(false, Ordering::Relaxed);
            return Err(e.into());
        }

        Ok(())
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, command_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.command_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
        );
        session_result.context("failed to finish Coinbase data session tasks")?;
        command_result.context("failed to finish Coinbase data command tasks")?;
        Ok(())
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.command_tasks.is_open() {
            self.teardown_partial_connect().await?;
            self.session_tasks
                .start_generation()
                .context("failed to start Coinbase data session task generation")?;
            self.command_tasks
                .start_generation()
                .context("failed to start Coinbase data command task generation")?;
            self.cancellation_token = self.session_tasks.cancellation_token();
        }
        self.deriv_polls.prepare().await
    }

    fn spawn_instrument_refresh(&self) -> anyhow::Result<()> {
        let minutes = self.config.update_instruments_interval_mins;
        if minutes == 0 {
            return Ok(());
        }

        let period = Duration::from_secs(minutes.saturating_mul(60));
        let provider = self.provider.clone();
        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let instruments_cache = self.instruments.clone();
        let ws = self.ws_client.clone();
        let cancel = self.cancellation_token.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();

        self.session_tasks.spawn(async move {
            let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let result = tokio::select! {
                            biased;
                            () = cancel.cancelled() => break,
                            result = provider.fetch_instruments(None) => result,
                        };

                        match result {
                            Ok((instruments, products)) => {
                                let _guard = instrument_publish_lock.lock();
                                if cancel.is_cancelled() {
                                    break;
                                }

                                apply_instrument_definitions(
                                    &instruments_cache, &http, &ws, &sender, &instruments, &products, false,
                                );
                            }
                            Err(e) => log::warn!("Failed to refresh Coinbase instruments: {e}"),
                        }
                    }
                }
            }
        })?;

        Ok(())
    }

    async fn spawn_ws(&mut self) -> anyhow::Result<()> {
        self.ws_client
            .connect()
            .await
            .context("failed to connect to Coinbase WebSocket")?;

        let Some(mut out_rx) = self.ws_client.take_data_rx() else {
            self.ws_client
                .disconnect()
                .await
                .context("failed to roll back Coinbase WebSocket without output receiver")?;
            anyhow::bail!("WebSocket output receiver not available");
        };

        let data_sender = self.data_sender.clone();
        let cancellation_token = self.cancellation_token.clone();
        let status_subs = Arc::clone(&self.instrument_status_subs);
        let books = match self.book_router() {
            Ok(books) => books,
            Err(e) => {
                self.ws_client
                    .disconnect()
                    .await
                    .context("failed to roll back Coinbase WebSocket after shutdown began")?;
                return Err(e);
            }
        };

        // Books retained from a previous session resync from the replayed subscriptions
        books.resync();

        let future = async move {
            log::debug!("Coinbase WebSocket consumption loop started");

            loop {
                tokio::select! {
                    () = cancellation_token.cancelled() => {
                        log::debug!("WebSocket consumption loop cancelled");
                        break;
                    }
                    msg_opt = out_rx.recv() => {
                        let Some(output) = msg_opt else {
                            log::debug!("WebSocket output channel closed");
                            break;
                        };
                        dispatch_feed_output(output, &data_sender, &status_subs, &books);
                    }
                }
            }

            log::debug!("Coinbase WebSocket consumption loop finished");
        };

        if let Err(e) = self.session_tasks.spawn(future) {
            if let Err(shutdown_error) = self.ws_client.disconnect().await {
                return Err(anyhow::Error::new(e).context(format!(
                    "failed to register Coinbase WebSocket consumption task; startup rollback \
                     failed: {shutdown_error}"
                )));
            }
            return Err(anyhow::Error::new(e)
                .context("failed to register Coinbase WebSocket consumption task"));
        }
        log::debug!("WebSocket consumption task registered");
        Ok(())
    }

    fn book_router(&self) -> anyhow::Result<BookRouter> {
        let tasks = self
            .session_tasks
            .spawner()
            .context("Coinbase data session task admission is closed")?;

        Ok(BookRouter {
            sync: self.book_sync.clone(),
            products: Arc::clone(&self.book_products),
            ws: self.ws_client.clone(),
            snapshot_timeout: Duration::from_secs(self.config.book_snapshot_timeout_secs),
            tasks,
        })
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.book_sync.clear();
        self.cancellation_token.cancel();
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.deriv_polls.shutdown();
        self.ws_client.begin_shutdown();

        let (tasks_result, polls_result) =
            tokio::join!(self.finish_tasks(), self.deriv_polls.finish_shutdown());

        if let Err(e) = tasks_result {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = polls_result {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = self.ws_client.disconnect().await {
            self.shutdown_errors.push(e.to_string());
        }

        self.session_established.store(false, Ordering::Relaxed);

        if !self.shutdown_errors.is_empty() {
            anyhow::bail!(std::mem::take(&mut self.shutdown_errors).join("; "));
        }
        Ok(())
    }

    fn product_id(instrument_id: InstrumentId) -> Ustr {
        instrument_id.symbol.inner()
    }

    fn resolve_book_subscriptions(&self) {
        let current = self.book_products.load();
        let mut resolved = None;

        for (&instrument_id, &provisional_id) in current.iter() {
            if provisional_id != Self::product_id(instrument_id) {
                continue;
            }

            let wire_id = self.resolve_wire_product_id(provisional_id);
            if wire_id != provisional_id {
                self.ws_client
                    .resolve_book_subscription(provisional_id, wire_id);
                resolved
                    .get_or_insert_with(|| (**current).clone())
                    .insert(instrument_id, wire_id);
            }
        }

        if let Some(products) = resolved {
            self.book_products.store(products);
        }
    }

    // Resolves a caller-supplied product id to Coinbase's canonical alias (if
    // any). Coinbase consolidates aliased pairs into a single book server-side
    // and rewrites WS subscription confirmations and inbound messages to use
    // the canonical id (e.g. BTC-USDC -> BTC-USD), so we must subscribe with
    // the canonical id and remember the mapping so inbound messages can be
    // re-keyed to what the strategy actually subscribed to.
    fn resolve_wire_product_id(&self, subscribed: Ustr) -> Ustr {
        self.http_client
            .product_aliases()
            .get_cloned(&subscribed)
            .filter(|alias| !alias.is_empty())
            .unwrap_or(subscribed)
    }
}

fn apply_instrument_definitions(
    cache: &AtomicMap<InstrumentId, InstrumentAny>,
    http: &CoinbaseHttpClient,
    ws: &CoinbaseWebSocketClient,
    sender: &EventSender<DataEvent>,
    instruments: &[InstrumentAny],
    products: &[Product],
    publish_unchanged: bool,
) {
    let current = cache.load();
    let mut accepted = Vec::new();
    let mut changed = Vec::new();
    let mut symbols = AHashSet::new();

    for instrument in instruments {
        let previous = current.get(&instrument.id());
        if previous.is_some_and(|previous| previous.ts_init() > instrument.ts_init()) {
            continue;
        }

        if publish_unchanged
            || previous.is_none_or(|previous| instrument_definition_changed(previous, instrument))
        {
            changed.push(instrument);
        }

        symbols.insert(instrument.id().symbol.inner());
        accepted.push(instrument.clone());
    }

    if accepted.is_empty() {
        return;
    }

    http.cache_product_aliases(
        products
            .iter()
            .filter(|product| symbols.contains(&product.product_id))
            .map(|product| (product.product_id, product.alias)),
    );
    http.cache_instruments(&accepted);
    ws.cache_instruments(&accepted);
    cache.rcu(|map| {
        for instrument in &accepted {
            map.insert(instrument.id(), instrument.clone());
        }
    });

    for instrument in changed {
        if let Err(e) = sender.send(DataEvent::Data(instrument.clone().into())) {
            log::warn!("Failed to send Coinbase instrument: {e}");
        }
    }
}

fn instrument_definition_changed(previous: &InstrumentAny, current: &InstrumentAny) -> bool {
    previous.raw_symbol() != current.raw_symbol()
        || previous.price_precision() != current.price_precision()
        || previous.size_precision() != current.size_precision()
        || previous.price_increment() != current.price_increment()
        || previous.size_increment() != current.size_increment()
        || previous.min_quantity() != current.min_quantity()
        || previous.max_quantity() != current.max_quantity()
        || previous.min_notional() != current.min_notional()
        || previous.max_notional() != current.max_notional()
        || previous.multiplier() != current.multiplier()
        || previous.expiration_ns() != current.expiration_ns()
}

/// Routes `level2` events through book synchronization and starts recovery.
#[derive(Debug)]
struct BookRouter {
    sync: BookSyncTracker,
    products: Arc<AtomicMap<InstrumentId, Ustr>>,
    ws: CoinbaseWebSocketClient,
    snapshot_timeout: Duration,
    tasks: TaskSpawner,
}

impl BookRouter {
    fn publish(
        &self,
        deltas: OrderBookDeltas,
        publication: &BookPublication,
        data_sender: &EventSender<DataEvent>,
    ) {
        if self.accept(&deltas, publication)
            && let Err(e) = data_sender.send(DataEvent::Data(Data::BookDeltas(Box::new(deltas))))
        {
            log::error!("Failed to send order book deltas: {e}");
        }
    }

    /// Returns whether the deltas may be emitted.
    fn accept(&self, deltas: &OrderBookDeltas, publication: &BookPublication) -> bool {
        let instrument_id = deltas.instrument_id;

        let is_snapshot = deltas
            .deltas
            .first()
            .is_some_and(|delta| delta.action == BookAction::Clear);

        if is_snapshot {
            return self
                .sync
                .record_snapshot_if(instrument_id, Instant::now(), || publication.is_current());
        }

        let outcome = self
            .sync
            .validate_update_if(instrument_id, Instant::now(), || publication.is_current());

        match outcome {
            BookSequenceOutcome::Accept => true,
            BookSequenceOutcome::Suppress => false,
            BookSequenceOutcome::Recover => {
                log::warn!("Book update for unsynced {instrument_id}; requesting a fresh snapshot");
                self.start_recovery(instrument_id, || {
                    self.sync
                        .claim_recovery_if(instrument_id, || publication.is_current())
                });

                false
            }
        }
    }

    fn handle_lost_snapshot(&self, instrument_id: InstrumentId, publication: &BookPublication) {
        self.start_recovery(instrument_id, || {
            self.sync
                .claim_lost_snapshot_recovery(instrument_id, || publication.is_current())
        });
    }

    fn handle_sequence_gap(&self, expected: u64, received: u64) {
        log::warn!("WebSocket sequence gap: expected {expected}, was {received}");

        for instrument_id in self.sync.mark_connection_gap() {
            log::warn!(
                "Book for {instrument_id} out of sync after sequence gap; requesting a fresh snapshot"
            );
            self.start_recovery(instrument_id, || self.sync.claim_recovery(instrument_id));
        }
    }

    /// Restarts synchronization for every subscribed book after the connection changes.
    fn resync(&self) {
        let pending = self
            .sync
            .resync(&self.products, self.snapshot_timeout, Instant::now());

        if pending > 0 {
            spawn_recovery_monitor(
                self.sync.clone(),
                self.ws.clone(),
                Arc::clone(&self.products),
                self.snapshot_timeout,
                &self.tasks,
            );
        }
    }

    fn watch_initial_snapshot(
        self,
        instrument_id: InstrumentId,
        wire_id: Ustr,
        response: BookWriteResponse,
        cancel: CancellationToken,
    ) {
        let guard = cancel.clone().drop_guard();
        let tracker = self.sync;
        let ws = self.ws;
        let timeout = self.snapshot_timeout;
        let spawner = self.tasks;

        spawn_task(&spawner.clone(), async move {
            let _guard = guard;
            let result = response
                .await
                .unwrap_or_else(|e| Err(CoinbaseWsError::ChannelSend(e.to_string())));

            if cancel.is_cancelled() {
                return;
            }

            match result {
                Ok(()) | Err(CoinbaseWsError::TransportSend(SendError::ConnectionChanged)) => {
                    if !snapshot_expired(&cancel, timeout).await {
                        return;
                    }

                    log::warn!(
                        "Initial book snapshot missing for {instrument_id}; requesting a fresh snapshot"
                    );
                }
                Err(e) => {
                    log::warn!("Initial book subscription send failed for {instrument_id}: {e}");
                }
            }

            if let Some(recovery) = tracker.claim_subscription_recovery(instrument_id, &cancel) {
                spawn_recovery_task(instrument_id, wire_id, recovery, ws, timeout, &spawner);
            }
        });
    }

    fn start_recovery(
        &self,
        instrument_id: InstrumentId,
        claim: impl FnOnce() -> Option<Arc<BookRecovery>>,
    ) {
        start_recovery(
            instrument_id,
            &self.products,
            &self.ws,
            self.snapshot_timeout,
            &self.tasks,
            claim,
        );
    }
}

fn dispatch_feed_output(
    output: FeedOutput,
    data_sender: &EventSender<DataEvent>,
    status_subs: &Arc<Mutex<AHashMap<InstrumentId, Ustr>>>,
    books: &BookRouter,
) {
    match output {
        FeedOutput::Message(msg) => dispatch_ws_message(msg, data_sender, status_subs, books),
        FeedOutput::Book {
            deltas,
            publication,
        } => {
            books.publish(deltas, &publication, data_sender);
        }
        FeedOutput::LostSnapshot {
            instrument_id,
            publication,
        } => {
            books.handle_lost_snapshot(instrument_id, &publication);
        }
    }
}

fn dispatch_ws_message(
    msg: NautilusWsMessage,
    data_sender: &EventSender<DataEvent>,
    status_subs: &Arc<Mutex<AHashMap<InstrumentId, Ustr>>>,
    books: &BookRouter,
) {
    match msg {
        NautilusWsMessage::Trade(trade) => {
            if let Err(e) = data_sender.send(DataEvent::Data(Data::Trade(trade))) {
                log::error!("Failed to send trade tick: {e}");
            }
        }
        NautilusWsMessage::Quote(quote) => {
            if let Err(e) = data_sender.send(DataEvent::Data(Data::Quote(quote))) {
                log::error!("Failed to send quote tick: {e}");
            }
        }
        NautilusWsMessage::Deltas(_) => {
            log::warn!("Ignoring book deltas without a confirmed subscription write");
        }
        NautilusWsMessage::Bar(bar) => {
            if let Err(e) = data_sender.send(DataEvent::Data(Data::Bar(bar))) {
                log::error!("Failed to send bar: {e}");
            }
        }
        NautilusWsMessage::InstrumentStatus(status) => {
            let wire_id = status.instrument_id.symbol.inner();
            for (&instrument_id, &subscribed_wire_id) in status_subs.lock().iter() {
                if subscribed_wire_id == wire_id {
                    let status = InstrumentStatus {
                        instrument_id,
                        ..*status
                    };

                    if let Err(e) =
                        data_sender.send(DataEvent::Data(Data::InstrumentStatus(status)))
                    {
                        log::error!("Failed to send instrument status: {e}");
                    }
                }
            }
        }
        NautilusWsMessage::Reconnected => {
            log::info!("WebSocket reconnected");
            books.resync();
        }
        NautilusWsMessage::SequenceGap { expected, received } => {
            books.handle_sequence_gap(expected, received);
        }
        NautilusWsMessage::Error(e) => {
            log::warn!("WebSocket error: {e}");
        }
        NautilusWsMessage::UserOrder(_) => {
            // User-channel execution reports are consumed by the execution client
            log::debug!("Dropping user-channel update received on the data client");
        }
        NautilusWsMessage::FuturesBalanceSummary(_) => {
            // Futures balance summary events are consumed by the execution client
            log::debug!("Dropping futures_balance_summary event received on the data client");
        }
    }
}

#[async_trait::async_trait(?Send)]
impl DataClient for CoinbaseDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(Self::venue(self))
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Starting Coinbase data client: client_id={}, environment={:?}",
            self.client_id,
            self.config.environment,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!("Stopping Coinbase data client {}", self.client_id);
        let _publish_guard = self.instrument_publish_lock.lock();
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.deriv_polls.shutdown();
        self.ws_client.begin_shutdown();
        self.session_established.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::debug!("Resetting Coinbase data client {}", self.client_id);
        let _publish_guard = self.instrument_publish_lock.lock();
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.deriv_polls.shutdown();
        self.ws_client.begin_shutdown();
        self.session_established.store(false, Ordering::Relaxed);
        self.instrument_status_subs.lock().clear();
        self.ws_client.reset_market_data_subscriptions();
        self.ws_client.reset_book_subscriptions();
        self.book_products.store(AHashMap::new());
        self.book_sync.clear();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing Coinbase data client {}", self.client_id);
        self.stop()
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Acquire)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_connected() && self.session_tasks.is_open() && self.command_tasks.is_open() {
            return Ok(());
        }

        self.prepare_task_groups().await?;
        let cancellation_token = self.cancellation_token.clone();
        let ws_client = self.ws_client.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.command_tasks], move || {
                cancellation_token.cancel();
                ws_client.begin_shutdown();
            });

        let connect_result = async {
            let (instruments, products) = self
                .provider
                .fetch_instruments(None)
                .await
                .context("failed to bootstrap instruments")?;

            {
                let _guard = self.instrument_publish_lock.lock();
                apply_instrument_definitions(
                    &self.instruments,
                    &self.http_client,
                    &self.ws_client,
                    &self.data_sender,
                    &instruments,
                    &products,
                    true,
                );
            }

            // Subscriptions accepted before bootstrap may use an unresolved product ID
            self.resolve_book_subscriptions();
            self.ws_client
                .resolve_market_data_subscriptions(|instrument_id| {
                    self.resolve_wire_product_id(Self::product_id(instrument_id))
                });

            self.spawn_ws()
                .await
                .context("failed to spawn WebSocket client")?;
            self.spawn_instrument_refresh()?;

            // Re-spawn polling tasks for any derivatives subscriptions that
            // survived a previous disconnect. The data engine's client adapter
            // remembers the subscription set and suppresses duplicate subscribe
            // commands, so without this resume step index-price and
            // funding-rate streams would stay dark after a reconnect.
            self.deriv_polls.resume();
            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = connect_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Coinbase data startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        self.session_established.store(true, Ordering::Relaxed);
        setup_guard.disarm();
        log::info!("Connected: client_id={}", self.client_id);

        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        let shutdown_result = self.teardown_partial_connect().await;
        self.instruments.store(ahash::AHashMap::new());
        log::info!("Disconnected: client_id={}", self.client_id);

        shutdown_result
    }

    fn subscribe_instrument(&mut self, cmd: SubscribeInstrument) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let instruments = self.instruments.load();

            if let Some(instrument) = instruments.get(&instrument_id) {
                if let Err(e) = self
                    .data_sender
                    .send(DataEvent::Data(instrument.clone().into()))
                {
                    log::error!("Failed to send instrument {instrument_id}: {e}");
                }
            } else {
                log::warn!("Instrument {instrument_id} not found in cache");
            }

            Ok(())
        })
    }

    fn subscribe_book_deltas(&mut self, subscription: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&subscription.instrument_ids, |instrument_id| {
            let subscription = subscription.with_instrument_ids(instrument_id);
            if subscription.book_type != BookType::L2_MBP {
                anyhow::bail!("Coinbase only supports L2_MBP order book deltas");
            }

            if self.book_products.contains_key(&instrument_id) {
                log::debug!("Already subscribed to book deltas: {instrument_id}");
                return Ok(());
            }

            let subscribed_id = Self::product_id(instrument_id);
            let wire_id = self.resolve_wire_product_id(subscribed_id);

            // The gate holds back frames from any earlier subscription until this write completes
            let gate = SnapshotGate::default();
            gate.lock().close();
            let cancel =
                self.book_sync
                    .record_subscription(instrument_id, Instant::now(), gate.clone());
            self.book_products.insert(instrument_id, wire_id);

            let response =
                match self
                    .ws_client
                    .subscribe_book(wire_id, subscribed_id, cancel.clone(), gate)
                {
                    Ok(response) => response,
                    Err(e) => {
                        self.book_products.remove(&instrument_id);
                        self.book_sync.remove(instrument_id);
                        return Err(e.into());
                    }
                };

            if let (Some(response), Ok(books)) = (response, self.book_router()) {
                books.watch_initial_snapshot(instrument_id, wire_id, response, cancel);
            } else {
                cancel.cancel();
            }

            Ok(())
        })
    }

    fn subscribe_quotes(&mut self, subscription: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&subscription.instrument_ids, |instrument_id| {
            let wire_id = self.resolve_wire_product_id(Self::product_id(instrument_id));
            self.ws_client
                .subscribe_market_data(CoinbaseWsChannel::Ticker, wire_id, instrument_id)
        })
    }

    fn subscribe_trades(&mut self, subscription: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&subscription.instrument_ids, |instrument_id| {
            let wire_id = self.resolve_wire_product_id(Self::product_id(instrument_id));
            self.ws_client.subscribe_market_data(
                CoinbaseWsChannel::MarketTrades,
                wire_id,
                instrument_id,
            )
        })
    }

    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            // Coinbase Advanced Trade does not publish a live mark price for its
            // perpetuals on either WS or REST. `settlement_price` is the prior
            // daily settlement and drifts from the live index, so synthesizing a
            // mark from it would be misleading. Reject explicitly so callers
            // failing this subscription know why.
            anyhow::bail!(
                "Coinbase Advanced Trade does not publish mark prices; \
                 cannot subscribe for {instrument_id}"
            )
        })
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        let instruments = self.instruments.load();
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if matches!(
                instruments.get(&instrument_id),
                Some(InstrumentAny::CurrencyPair(_))
            ) {
                anyhow::bail!(
                    "Index prices are unavailable for Coinbase spot instrument {instrument_id}"
                );
            }

            self.deriv_polls.subscribe_index(instrument_id);
            Ok(())
        })
    }

    fn subscribe_funding_rates(&mut self, cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        let instruments = self.instruments.load();
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if let Some(instrument) = instruments.get(&instrument_id)
                && !matches!(instrument, InstrumentAny::CryptoPerpetual(_))
            {
                anyhow::bail!(
                    "Funding rates require a Coinbase perpetual instrument, received {instrument_id}"
                );
            }

            self.deriv_polls.subscribe_funding(instrument_id);
            Ok(())
        })
    }

    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let wire_id = self.resolve_wire_product_id(Self::product_id(instrument_id));

            let subscribe = {
                let mut subs = self.instrument_status_subs.lock();
                if subs.contains_key(&instrument_id) {
                    return Ok(());
                }

                let has_wire_subscription = subs.values().any(|&id| id == wire_id);
                subs.insert(instrument_id, wire_id);
                !has_wire_subscription
            };

            if subscribe {
                let ws = self.ws_client.clone();
                self.spawn_command(async move {
                    if let Err(e) = ws.subscribe(CoinbaseWsChannel::Status, &[wire_id]).await {
                        log::error!("Failed to subscribe to status channel: {e:?}");
                    }
                });
            }

            Ok(())
        })
    }

    fn subscribe_bars(&mut self, subscription: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&subscription.bar_types, |bar_type| {
            let instrument_id = bar_type.instrument_id();
            anyhow::ensure!(
                bar_type == candle_bar_type(instrument_id),
                "Coinbase live bars require {BAR_SPEC_5_MINUTE_LAST}-EXTERNAL, received {bar_type}",
            );

            if !self.instruments.contains_key(&instrument_id) {
                anyhow::bail!(InstrumentLookupError::not_found(instrument_id));
            }

            let wire_id = self.resolve_wire_product_id(Self::product_id(instrument_id));
            self.ws_client
                .subscribe_market_data(CoinbaseWsChannel::Candles, wire_id, instrument_id)
        })
    }

    fn unsubscribe_instrument(
        &mut self,
        _unsubscription: &UnsubscribeInstrument,
    ) -> anyhow::Result<()> {
        // `subscribe_instrument` only replays cached state; no venue subscription to tear down.
        Ok(())
    }

    fn unsubscribe_book_deltas(
        &mut self,
        unsubscription: &UnsubscribeBookDeltas,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&unsubscription.instrument_ids, |instrument_id| {
            log::debug!("Unsubscribing from book deltas: {instrument_id}");

            let Some(wire_id) = self.book_products.get_cloned(&instrument_id) else {
                return Ok(());
            };

            self.ws_client
                .unsubscribe_book(wire_id, || {
                    self.book_products.remove(&instrument_id);
                    self.book_sync.remove(instrument_id);
                })
                .map_err(Into::into)
        })
    }

    fn unsubscribe_quotes(&mut self, unsubscription: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&unsubscription.instrument_ids, |instrument_id| {
            log::debug!("Unsubscribing from quotes: {instrument_id}");
            self.ws_client
                .unsubscribe_market_data(CoinbaseWsChannel::Ticker, instrument_id)
        })
    }

    fn unsubscribe_trades(&mut self, unsubscription: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&unsubscription.instrument_ids, |instrument_id| {
            log::debug!("Unsubscribing from trades: {instrument_id}");
            self.ws_client
                .unsubscribe_market_data(CoinbaseWsChannel::MarketTrades, instrument_id)
        })
    }

    fn unsubscribe_mark_prices(&mut self, _cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        Ok(())
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.deriv_polls.unsubscribe_index(instrument_id);
            Ok(())
        })
    }

    fn unsubscribe_funding_rates(&mut self, cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.deriv_polls.unsubscribe_funding(instrument_id);
            Ok(())
        })
    }

    fn unsubscribe_instrument_status(
        &mut self,
        cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!("Unsubscribing from instrument status: {instrument_id}");

            let unsubscribe = {
                let mut subs = self.instrument_status_subs.lock();
                subs.remove(&instrument_id)
                    .filter(|wire_id| !subs.values().any(|id| id == wire_id))
            };

            if let Some(wire_id) = unsubscribe {
                let ws = self.ws_client.clone();
                self.spawn_command(async move {
                    if let Err(e) = ws.unsubscribe(CoinbaseWsChannel::Status, &[wire_id]).await {
                        log::error!("Failed to unsubscribe from status channel: {e:?}");
                    }
                });
            }

            Ok(())
        })
    }

    fn unsubscribe_bars(&mut self, unsubscription: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&unsubscription.bar_types, |bar_type| {
            let instrument_id = bar_type.instrument_id();
            if bar_type != candle_bar_type(instrument_id) {
                return Ok(());
            }

            self.ws_client
                .unsubscribe_market_data(CoinbaseWsChannel::Candles, instrument_id)
        })
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        log::debug!("Requesting all instruments");

        let provider = self.provider.clone();
        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let instruments_cache = self.instruments.clone();
        let ws = self.ws_client.clone();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let cancel = self.command_tasks.cancellation_token();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let venue = Self::venue(self);
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let params = request.params;
        let clock = self.clock;

        self.spawn_request(
            "instrument list request",
            request_id,
            async move { provider.fetch_instrument_definitions().await },
            move |completion, result| {
                let _guard = instrument_publish_lock.lock();

                let result = result.and_then(|definitions| {
                    let InstrumentDefinitions {
                        mut instruments,
                        products,
                        error,
                    } = definitions;
                    anyhow::ensure!(!cancel.is_cancelled(), "Coinbase data command cancelled");

                    if publish {
                        apply_instrument_definitions(
                            &instruments_cache,
                            &http,
                            &ws,
                            &sender,
                            &instruments,
                            &products,
                            false,
                        );
                        let current = instruments_cache.load();
                        for instrument in &mut instruments {
                            if let Some(cached) = current.get(&instrument.id())
                                && cached.ts_init() > instrument.ts_init()
                            {
                                *instrument = cached.clone();
                            }
                        }
                    }

                    let ts_init = clock.get_time_ns();

                    let response = InstrumentsResponse::new(
                        request_id,
                        client_id,
                        venue,
                        instruments,
                        start_nanos,
                        end_nanos,
                        ts_init,
                        params,
                    );

                    complete_rows_response(DataResponse::Instruments(response), error)
                });

                completion.complete(result);
            },
        )
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        log::debug!("Requesting instrument: {instrument_id}");

        let provider = self.provider.clone();
        let http = self.http_client.clone();
        let sender = self.data_sender.clone();
        let instruments_cache = self.instruments.clone();
        let ws = self.ws_client.clone();
        let product_id = instrument_id.symbol.to_string();
        let instrument_publish_lock = self.instrument_publish_lock.clone();
        let cancel = self.command_tasks.cancellation_token();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let start_nanos = datetime_to_unix_nanos(request.start);
        let end_nanos = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let params = request.params;
        let clock = self.clock;

        self.spawn_request(
            "instrument request",
            request_id,
            async move {
                provider
                    .fetch_instrument(&product_id)
                    .await
                    .with_context(|| format!("failed to fetch instrument {instrument_id}"))
            },
            move |completion, result| {
                let _guard = instrument_publish_lock.lock();

                let result = result.and_then(|(mut instrument, product)| {
                    anyhow::ensure!(!cancel.is_cancelled(), "Coinbase data command cancelled");

                    if publish {
                        apply_instrument_definitions(
                            &instruments_cache,
                            &http,
                            &ws,
                            &sender,
                            std::slice::from_ref(&instrument),
                            std::slice::from_ref(&product),
                            false,
                        );

                        if let Some(cached) = instruments_cache.get_cloned(&instrument.id())
                            && cached.ts_init() > instrument.ts_init()
                        {
                            instrument = cached;
                        }
                    }

                    let ts_init = clock.get_time_ns();

                    let response = InstrumentResponse::new(
                        request_id,
                        client_id,
                        instrument.id(),
                        instrument,
                        start_nanos,
                        end_nanos,
                        ts_init,
                        params,
                    );

                    let response = Box::new(response);
                    Ok(DataResponse::Instrument(response))
                });

                completion.complete(result);
            },
        )
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let product_id = instrument_id.symbol.to_string();

        let instruments = self.instruments.load();
        let instrument = instruments
            .get(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();
        let depth = request.depth.map(|d| d.get() as u32);

        let http = self.http_client.clone();
        let client_id = request.client_id.unwrap_or(self.client_id);
        let request_id = request.request_id;
        let params = request.params;
        let clock = self.clock;

        self.spawn_request(
            "book snapshot request",
            request_id,
            async move {
                let json = http
                    .get_product_book(&product_id, depth)
                    .await
                    .with_context(|| {
                        format!("failed to fetch book snapshot for {instrument_id}")
                    })?;

                let pricebook_value = json.get("pricebook").cloned().unwrap_or(json);
                let pricebook: PriceBook = serde_json::from_value(pricebook_value)
                    .context("failed to decode price book")?;
                anyhow::ensure!(
                    pricebook.product_id.as_str() == product_id,
                    "expected product '{product_id}', received '{}'",
                    pricebook.product_id,
                );

                let ts_init = clock.get_time_ns();
                let deltas = parse_product_book_snapshot(
                    &pricebook,
                    instrument_id,
                    price_precision,
                    size_precision,
                    ts_init,
                )?;
                let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

                for delta in &deltas.deltas {
                    if delta.order.side.is_some() {
                        book.add(delta.order, delta.flags, delta.sequence, delta.ts_event);
                    }
                }

                let ts_init = clock.get_time_ns();

                let response = BookResponse::new(
                    request_id,
                    client_id,
                    instrument_id,
                    book,
                    None,
                    None,
                    ts_init,
                    params,
                );

                Ok(DataResponse::Book(response))
            },
            RequestCompletion::complete,
        )
    }

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        log::debug!("Requesting trades for {instrument_id}");
        let product_id = instrument_id.symbol.to_string();

        let instruments = self.instruments.load();
        let instrument = instruments
            .get(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();

        let http = self.http_client.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let limit = request.limit.map_or(100, |n| n.get() as u32);
        let start_nanos = request.start.map(try_datetime_to_unix_nanos).transpose()?;
        let end_nanos = request.end.map(try_datetime_to_unix_nanos).transpose()?;
        let params = request.params;
        let clock = self.clock;

        self.spawn_request(
            "trades request",
            request_id,
            async move {
                let json = http
                    .get_market_trades_in_range(&product_id, limit, start_nanos, end_nanos)
                    .await
                    .with_context(|| format!("failed to fetch trades for {instrument_id}"))?;
                let received_at = clock.get_time_ns();
                let is_bounded = start_nanos.is_some() || end_nanos.is_some();

                let rows =
                    parse_response_rows::<TickerResponse, _>(json, "trades", |index, row| {
                        let time = row
                            .get("time")
                            .and_then(Value::as_str)
                            .with_context(|| format!("missing or invalid trades[{index}].time"))?;
                        let ts_event = parse_rfc3339_timestamp(time)?;

                        if start_nanos.is_some_and(|start| ts_event < start)
                            || end_nanos.is_some_and(|end| ts_event > end)
                        {
                            return Ok(None);
                        }

                        let row_product_id = row
                            .get("product_id")
                            .and_then(Value::as_str)
                            .with_context(|| format!("missing or invalid trades[{index}].product_id"))?;
                        anyhow::ensure!(
                            row_product_id == product_id,
                            "trades[{index}]: expected product '{product_id}', received '{row_product_id}'",
                        );

                        let trade: Trade = serde_json::from_value(row)
                            .with_context(|| format!("failed to decode trades[{index}]"))?;

                        // The data engine trims bounded responses on ts_init
                        let ts_init = if is_bounded { ts_event } else { received_at };
                        let tick = parse_trade_tick_at(
                            &trade,
                            instrument_id,
                            price_precision,
                            size_precision,
                            ts_event,
                            ts_init,
                        )
                        .with_context(|| format!("failed to convert trade '{}'", trade.trade_id))?;
                        Ok(Some(tick))
                    })
                    .context("failed to decode trades response")?;

                let (mut trades, error) = collect_response_rows(rows);

                // Coinbase returns newest-first
                trades.sort_by_key(|t| t.ts_event);

                let ts_init = clock.get_time_ns();

                let response = TradesResponse::new(
                    request_id,
                    client_id,
                    instrument_id,
                    trades,
                    start_nanos,
                    end_nanos,
                    ts_init,
                    params,
                );

                complete_rows_response(DataResponse::Trades(response), error)
            },
            RequestCompletion::complete,
        )
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;

        log::debug!("Requesting bars for {bar_type}");
        let granularity = bar_type_to_granularity(&bar_type)?;
        let instrument_id = bar_type.instrument_id();
        let product_id = instrument_id.symbol.to_string();

        let instruments = self.instruments.load();
        let instrument = instruments
            .get(&instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();

        let http = self.http_client.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let limit = request.limit.map(|n| n.get());
        let start_nanos = request.start.map(try_datetime_to_unix_nanos).transpose()?;
        let end_nanos = request.end.map(try_datetime_to_unix_nanos).transpose()?;
        let params = request.params;
        let clock = self.clock;
        self.spawn_request(
            "bars request",
            request_id,
            async move {
                let now = clock.get_time_ns();
                let interval = get_bar_interval_ns(&bar_type);
                let step_secs = interval.as_secs().cast_signed();
                let bounds = start_nanos.unwrap_or_default()..=end_nanos.unwrap_or(now).min(now);

                // Coinbase bounds candle opens, while historical requests bound candle closes
                let end_secs = (bounds.end().as_seconds().cast_signed() - step_secs).max(0);
                let start_secs = if let Some(start) = start_nanos {
                    (start.min(now).as_seconds().cast_signed() - step_secs).max(0)
                } else {
                    let count =
                        i64::try_from(limit.unwrap_or(300)).context("bar limit out of range")?;
                    count
                        .checked_mul(step_secs)
                        .and_then(|span| end_secs.checked_sub(span))
                        .context("bar request range out of bounds")?
                        .max(0)
                };

                let granularity_str = granularity.to_string();
                let json = http
                    .get_candles(
                        &product_id,
                        &start_secs.to_string(),
                        &end_secs.to_string(),
                        &granularity_str,
                    )
                    .await
                    .with_context(|| format!("failed to fetch bars for {bar_type}"))?;
                let (bars, error) = parse_bars_response(
                    json,
                    bar_type,
                    price_precision,
                    size_precision,
                    limit,
                    interval,
                    bounds,
                )?;

                let ts_init = clock.get_time_ns();

                let response = BarsResponse::new(
                    request_id,
                    client_id,
                    bar_type,
                    bars,
                    start_nanos,
                    end_nanos,
                    ts_init,
                    params,
                );

                complete_rows_response(DataResponse::Bars(response), error)
            },
            RequestCompletion::complete,
        )
    }
}

struct RequestCompletion {
    sender: EventSender<DataEvent>,
    description: &'static str,
    request_id: UUID4,
    pending: AtomicBool,
}

impl RequestCompletion {
    fn complete(&self, result: anyhow::Result<DataResponse>) {
        self.pending.store(false, Ordering::Relaxed);

        let event = match result {
            Ok(response) => DataEvent::Response(response),
            Err(e) => {
                let (reason, response) = match e.downcast::<PartialResponse>() {
                    Ok(partial) => (format!("{:#}", partial.source), Some(partial.response)),
                    Err(e) => (format!("{e:#}"), None),
                };

                DataEvent::RequestFailed(DataRequestFailed {
                    request_id: self.request_id,
                    reason,
                    response,
                })
            }
        };

        if let Err(e) = self.sender.send(event) {
            log::error!(
                "Failed to complete {} {}: {e}",
                self.description,
                self.request_id
            );
        }
    }

    fn cancelled(&self) -> anyhow::Error {
        anyhow::anyhow!("{} cancelled", self.description)
    }
}

impl Drop for RequestCompletion {
    fn drop(&mut self) {
        if *self.pending.get_mut() {
            self.complete(Err(self.cancelled()));
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{source:#}")]
struct PartialResponse {
    source: anyhow::Error,
    response: DataResponse,
}

fn complete_rows_response(
    response: DataResponse,
    error: Option<anyhow::Error>,
) -> anyhow::Result<DataResponse> {
    match error {
        Some(source) if response.record_count().is_some_and(|count| count > 0) => {
            Err(PartialResponse { source, response }.into())
        }
        Some(e) => Err(e),
        None => Ok(response),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_common::{
        live::runner::set_data_event_sender,
        messages::data::{SubscribeMarkPrices, SubscriptionError},
    };
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_live::book::recovery::BookRecoveryOutcome;
    use nautilus_model::{
        data::{BarType, OrderBookDelta},
        enums::RecordFlag,
        identifiers::InstrumentId,
    };
    use nautilus_network::websocket::TransportBackend;
    use rstest::rstest;

    use super::*;
    use crate::{
        common::{consts::COINBASE_CLIENT_ID, testing::load_test_fixture},
        http::{models::ProductsResponse, parse::parse_instrument},
        websocket::handler::tests::book_publication,
    };

    #[rstest]
    fn test_data_client_rejects_zero_http_timeout() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = CoinbaseDataClientConfig {
            http_timeout_secs: 0,
            ..Default::default()
        };

        let result = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config);

        assert_eq!(
            result.err().map(|e| e.to_string()).as_deref(),
            Some("invalid http_timeout_secs: must be positive"),
        );
    }

    #[rstest]
    #[case::step("BTC-USDC.COINBASE-1-MINUTE-LAST-EXTERNAL")]
    #[case::aggregation("BTC-USDC.COINBASE-5-SECOND-LAST-EXTERNAL")]
    #[case::price_type("BTC-USDC.COINBASE-5-MINUTE-BID-EXTERNAL")]
    #[case::source("BTC-USDC.COINBASE-5-MINUTE-LAST-INTERNAL")]
    #[case::composite("BTC-USDC.COINBASE-5-MINUTE-LAST-EXTERNAL@1-MINUTE-EXTERNAL")]
    #[tokio::test]
    async fn test_subscribe_bars_rejects_unsupported_type_without_state(#[case] bar_type: &str) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);
        let mut client =
            CoinbaseDataClient::new(*COINBASE_CLIENT_ID, CoinbaseDataClientConfig::default())
                .unwrap();
        let bar_type = BarType::from(bar_type);
        let response: ProductsResponse =
            serde_json::from_str(&load_test_fixture("http_products.json")).unwrap();
        let product = response
            .products
            .into_iter()
            .find(|p| p.product_id == bar_type.instrument_id().symbol.inner())
            .unwrap();
        let instrument = parse_instrument(&product, UnixNanos::default()).unwrap();
        apply_instrument_definitions(
            &client.instruments,
            &client.http_client,
            &client.ws_client,
            &client.data_sender,
            &[instrument],
            &[product],
            true,
        );

        let cmd = SubscribeBars::new(
            bar_type,
            Some(*COINBASE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let result = client.subscribe_bars(cmd);

        let e = result.unwrap_err().downcast::<SubscriptionError>().unwrap();
        assert_eq!(e.bar_types_accepted, []);
        assert_eq!(
            e.source.to_string(),
            format!("Coinbase live bars require 5-MINUTE-LAST-EXTERNAL, received {bar_type}"),
        );
        assert_eq!(client.ws_client.subscription_aliases().len(), 0);
        assert!(client.command_tasks.is_empty());
        assert!(client.ws_client.subscriptions().is_empty());
    }

    // Coinbase Advanced Trade does not publish live mark prices for its
    // perpetuals, so `subscribe_mark_prices` must return an explicit error
    // naming the instrument and mentioning mark prices. A regression that
    // silently `Ok(())`s the call would mask the unsupported feature.
    #[rstest]
    #[tokio::test]
    async fn test_subscribe_mark_prices_rejects_with_explicit_error() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = CoinbaseDataClientConfig::default();
        let mut client =
            CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).expect("client construction");

        let instrument_id = InstrumentId::from("BIP-20DEC30-CDE.COINBASE");
        let cmd = SubscribeMarkPrices::new(
            instrument_id,
            Some(*COINBASE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let err = client
            .subscribe_mark_prices(cmd)
            .expect_err("must reject mark-price subscriptions");
        let msg = err.to_string();
        assert!(
            msg.contains("mark prices"),
            "error must mention mark prices, was: {msg}"
        );
        assert!(
            msg.contains("BIP-20DEC30-CDE.COINBASE"),
            "error must name the instrument, was: {msg}"
        );
    }

    fn make_status_event(instrument_id: InstrumentId) -> NautilusWsMessage {
        use nautilus_model::enums::MarketStatusAction;

        let status = InstrumentStatus::new(
            instrument_id,
            MarketStatusAction::Trading,
            UnixNanos::from(1),
            UnixNanos::from(2),
            None,
            None,
            Some(true),
            None,
            None,
        );
        NautilusWsMessage::InstrumentStatus(Box::new(status))
    }

    fn test_book_router(tasks: &TaskGroup) -> BookRouter {
        BookRouter {
            sync: BookSyncTracker::default(),
            products: Arc::new(AtomicMap::new()),
            ws: CoinbaseWebSocketClient::new("ws://127.0.0.1:1", TransportBackend::default(), None),
            snapshot_timeout: Duration::from_secs(10),
            tasks: tasks.spawner().unwrap(),
        }
    }

    #[rstest]
    fn test_dispatch_book_output_preserves_current_owner_and_recovery() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        let sender = tx.into();
        let status_subs = Arc::new(Mutex::new(AHashMap::new()));
        let tasks = TaskGroup::new();
        let books = test_book_router(&tasks);
        let id = InstrumentId::from("BTC-USD.COINBASE");
        let now = Instant::now();
        books.products.insert(id, id.symbol.inner());
        let wait = books
            .sync
            .record_subscription(id, now, SnapshotGate::default());
        let mut clear = OrderBookDelta::clear(id, 37, UnixNanos::from(12), UnixNanos::from(17));
        clear.flags |= RecordFlag::F_LAST as u8;
        let snapshot = OrderBookDeltas::new(id, vec![clear]);
        let retired = book_publication(false);
        let current = book_publication(true);

        dispatch_feed_output(
            FeedOutput::Message(NautilusWsMessage::Deltas(snapshot.clone())),
            &sender,
            &status_subs,
            &books,
        );
        dispatch_feed_output(
            FeedOutput::Book {
                deltas: snapshot.clone(),
                publication: Arc::new(retired.clone()),
            },
            &sender,
            &status_subs,
            &books,
        );

        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(!wait.is_cancelled());

        dispatch_feed_output(
            FeedOutput::Book {
                deltas: snapshot.clone(),
                publication: Arc::new(current.clone()),
            },
            &sender,
            &status_subs,
            &books,
        );

        let DataEvent::Data(Data::BookDeltas(emitted)) = rx.try_recv().unwrap() else {
            panic!("Expected a book snapshot");
        };

        assert_eq!(*emitted, snapshot);
        assert_eq!(emitted.deltas, snapshot.deltas);
        assert_eq!(emitted.flags, snapshot.flags);
        assert_eq!(emitted.ts_event, snapshot.ts_event);
        assert_eq!(emitted.ts_init, snapshot.ts_init);
        assert!(wait.is_cancelled());

        assert_eq!(books.sync.mark_connection_gap(), [id]);
        let recovery = books.sync.claim_recovery(id).unwrap();
        dispatch_feed_output(
            FeedOutput::LostSnapshot {
                instrument_id: id,
                publication: retired,
            },
            &sender,
            &status_subs,
            &books,
        );

        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Pending
        ));
        dispatch_feed_output(
            FeedOutput::LostSnapshot {
                instrument_id: id,
                publication: current,
            },
            &sender,
            &status_subs,
            &books,
        );

        assert!(matches!(
            &*recovery.outcome.borrow(),
            BookRecoveryOutcome::Rejected(CoinbaseWsError::ChannelSend(message))
                if message == "book snapshot could not be retained before write confirmation"
        ));
    }

    #[rstest]
    fn test_dispatch_ws_message_status_filter_forwards_subscribed() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
        let alias_id = InstrumentId::from("BTC-USDC.COINBASE");
        let wire_id = instrument_id.symbol.inner();

        let subs = Arc::new(Mutex::new(AHashMap::from_iter([
            (instrument_id, wire_id),
            (alias_id, wire_id),
        ])));

        let tasks = TaskGroup::new();

        dispatch_ws_message(
            make_status_event(instrument_id),
            &tx.into(),
            &subs,
            &test_book_router(&tasks),
        );

        let mut received = AHashSet::new();

        for _ in 0..2 {
            let DataEvent::Data(Data::InstrumentStatus(status)) = rx.try_recv().unwrap() else {
                panic!("expected an instrument status");
            };

            received.insert(status.instrument_id);
        }

        assert_eq!(received, AHashSet::from_iter([instrument_id, alias_id]));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_ws_message_status_filter_drops_unsubscribed() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        let subscribed = InstrumentId::from("BTC-USD.COINBASE");
        let unsubscribed = InstrumentId::from("ETH-USD.COINBASE");

        let subs = Arc::new(Mutex::new(AHashMap::from_iter([(
            subscribed,
            subscribed.symbol.inner(),
        )])));

        let tasks = TaskGroup::new();

        dispatch_ws_message(
            make_status_event(unsubscribed),
            &tx.into(),
            &subs,
            &test_book_router(&tasks),
        );

        assert!(
            rx.try_recv().is_err(),
            "unsubscribed status must be dropped"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_subscribe_instrument_status_records_and_idempotent() {
        use nautilus_common::messages::data::SubscribeInstrumentStatus;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let config = CoinbaseDataClientConfig::default();
        let mut client =
            CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).expect("client construction");

        let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
        let cmd = SubscribeInstrumentStatus::new(
            instrument_id,
            Some(*COINBASE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        client.subscribe_instrument_status(cmd.clone()).unwrap();
        assert!(
            client
                .instrument_status_subs
                .lock()
                .contains_key(&instrument_id)
        );

        // Duplicate subscribe keeps the set at size 1.
        client.subscribe_instrument_status(cmd).unwrap();
        assert_eq!(client.instrument_status_subs.lock().len(), 1);

        // Reset clears the set so a subsequent connect starts clean.
        client.reset().unwrap();
        assert!(client.instrument_status_subs.lock().is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_unsubscribe_instrument_status_emptying_set() {
        use nautilus_common::messages::data::{
            SubscribeInstrumentStatus, UnsubscribeInstrumentStatus,
        };

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let mut client =
            CoinbaseDataClient::new(*COINBASE_CLIENT_ID, CoinbaseDataClientConfig::default())
                .expect("client construction");

        let a = InstrumentId::from("BTC-USD.COINBASE");
        let b = InstrumentId::from("ETH-USD.COINBASE");

        for id in [a, b] {
            client
                .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                    id,
                    Some(*COINBASE_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap();
        }
        assert_eq!(client.instrument_status_subs.lock().len(), 2);

        let unsub = |id| {
            UnsubscribeInstrumentStatus::new(
                id,
                Some(*COINBASE_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            )
        };

        // Intermediate unsubscribe: `a` leaves, `b` retained.
        client.unsubscribe_instrument_status(&unsub(a)).unwrap();
        {
            let subs = client.instrument_status_subs.lock();
            assert!(!subs.contains_key(&a), "a removed");
            assert!(subs.contains_key(&b), "b retained");
            assert_eq!(subs.len(), 1);
        }

        client.unsubscribe_instrument_status(&unsub(b)).unwrap();
        assert!(
            client.instrument_status_subs.lock().is_empty(),
            "last unsubscribe must empty the set",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_unsubscribe_book_excludes_book_from_gap_recovery() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_data_event_sender(tx);

        let mut client =
            CoinbaseDataClient::new(*COINBASE_CLIENT_ID, CoinbaseDataClientConfig::default())
                .expect("client construction");
        let btc = InstrumentId::from("BTC-USD.COINBASE");
        let eth = InstrumentId::from("ETH-USD.COINBASE");
        let now = Instant::now();

        for instrument_id in [btc, eth] {
            client
                .book_products
                .insert(instrument_id, instrument_id.symbol.inner());
            client
                .book_sync
                .record_subscription(instrument_id, now, SnapshotGate::default());
            assert!(client.book_sync.record_snapshot(instrument_id, now));
        }

        client
            .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
                eth,
                Some(*COINBASE_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();

        // Select recovery candidates before BookRouter starts any recovery tasks
        assert_eq!(client.book_sync.mark_connection_gap(), [btc]);

        client.teardown_partial_connect().await.unwrap();
    }
}
