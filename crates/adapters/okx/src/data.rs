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

//! Live market data client implementation for the OKX adapter.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use futures_util::{StreamExt, future::BoxFuture, pin_mut};
use nautilus_common::{
    cache::quote::QuoteCache,
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    live::{
        dst::time::{self, Duration, Instant},
        runner::get_data_event_sender,
        sender::EventSender,
    },
    messages::{
        DataEvent,
        data::{
            BarsResponse, BookResponse, DataRequestFailed, DataResponse, DataResponseEnvelope,
            FundingRatesResponse, InstrumentResponse, InstrumentsResponse,
            OptionChainReferencePriceResponse, RequestBars, RequestBookSnapshot,
            RequestFundingRates, RequestInstrument, RequestInstruments,
            RequestOptionChainReferencePrice, RequestTrades, SubscribeBars, SubscribeBookDeltas,
            SubscribeBookDepth, SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
            SubscribeInstrumentStatus, SubscribeInstruments, SubscribeMarkPrices,
            SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades, TradesResponse,
            UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeFundingRates,
            UnsubscribeIndexPrices, UnsubscribeInstrument, UnsubscribeInstrumentStatus,
            UnsubscribeMarkPrices, UnsubscribeOptionGreeks, UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
};
use nautilus_core::{
    AtomicMap, AtomicSet, Params, UUID4, UnixNanos,
    datetime::datetime_to_unix_nanos,
    env::get_or_env_var,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    SocketControl,
    book::snapshot::snapshot_expired,
    task::{TaskGroup, TaskGroupGuard, TaskSpawner},
};
use nautilus_model::{
    data::{self, Data, FundingRateUpdate, InstrumentStatus},
    enums::{BookType, GreeksConvention, MarketStatusAction},
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::{
    book::{
        BookChannelScope,
        recovery::{spawn_recovery_monitor, spawn_recovery_task},
        sync::{BookFrame, BookSyncTracker},
    },
    common::{
        consts::{
            OKX_VENUE, OKX_WS_HEARTBEAT_SECS, contract_filter_with_config_types,
            instrument_family_in_scope, resolve_book_depth, resolve_instrument_families,
            select_book_channel,
        },
        enums::{
            OKXBookAction, OKXBookChannel, OKXContractType, OKXGreeksType, OKXInstrumentStatus,
            OKXInstrumentType, OKXVipLevel,
        },
        models::OKXInstrument,
        parse::{
            bar_spec_as_okx_channel, decode_messages, extract_inst_family, merge_event_series,
            merge_event_series_definition, okx_instrument_type_from_symbol,
            okx_status_to_market_action, parse_base_quote_from_symbol, parse_instrument_any,
            parse_instrument_id, parse_millisecond_timestamp, parse_price, parse_quantity,
        },
        task::{spawn_task, terminate_tasks},
    },
    config::OKXDataClientConfig,
    http::{
        client::{
            History, InstrumentMetadata, OKXHistoryCoverage, OKXHttpClient,
            OKXInstrumentDefinitionError, parse_instrument_batch,
        },
        query::GetSpreadsParams,
    },
    websocket::{
        client::OKXWebSocketClient,
        enums::OKXWsChannel,
        error::OKXWsError,
        handler::SnapshotGate,
        messages::{
            NautilusWsMessage, OKXBookMsg, OKXMarketData, OKXOptionSummaryMsg, OKXWsInbound,
            OKXWsMessage,
        },
        parse::{
            extract_fees_from_cached_instrument, parse_book_depth_msg, parse_book_msg_vec,
            parse_index_prices, parse_option_summary_greeks, parse_rpi_book_msg_vec, parse_trades,
            parse_ws_message_data,
        },
    },
};

const BOOK_SNAPSHOT_DEPTH: usize = 5;

#[derive(Debug)]
pub struct OKXDataClient {
    client_id: ClientId,
    config: OKXDataClientConfig,
    http_client: OKXHttpClient,
    ws_public: Option<OKXWebSocketClient>,
    ws_business: Option<OKXWebSocketClient>,
    session_established: AtomicBool,
    transports_started: bool,
    tasks: TaskGroup,
    command_tasks: TaskGroup,
    data_sender: EventSender<DataEvent>,
    // Shared instrument cache keyed by raw symbol so stream tasks, reconciliation,
    // and request paths all read and write one source of truth
    instruments_by_symbol: Arc<AtomicMap<Ustr, InstrumentAny>>,
    // Serializes instrument updates and request publication against shutdown
    instrument_update_lock: Arc<parking_lot::Mutex<()>>,
    book_channels: Arc<AtomicMap<InstrumentId, OKXBookChannel>>,
    book_sync: BookSyncTracker,
    book_deltas: Arc<AtomicSet<InstrumentId>>,
    book_depths: Arc<AtomicMap<InstrumentId, usize>>,
    index_ticker_map: Arc<AtomicMap<Ustr, AHashSet<Ustr>>>,
    option_greeks_subs: Arc<AtomicMap<InstrumentId, AHashSet<OKXGreeksType>>>,
    // `Mutex<AHashMap>` so the spawned subscribe task can roll back the
    // refcount on failure. A bare `AHashMap` would leave the count
    // permanently incremented and wedge future Greeks subscribes.
    option_summary_family_subs: Arc<parking_lot::Mutex<AHashMap<Ustr, usize>>>,
    clock: &'static AtomicTime,
}

impl OKXDataClient {
    /// Creates a new [`OKXDataClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the client fails to initialize.
    pub fn new(client_id: ClientId, config: OKXDataClientConfig) -> anyhow::Result<Self> {
        config.validate()?;

        let clock = get_atomic_clock_realtime();
        let data_sender = get_data_event_sender();
        let api_key = config
            .api_key
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        let api_secret = config
            .api_secret
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        let api_passphrase = config
            .api_passphrase
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let http_client = if config.has_api_credentials() {
            OKXHttpClient::with_credentials(
                api_key.clone(),
                api_secret.clone(),
                api_passphrase.clone(),
                Some(config.http_base_url()),
                config.http_timeout_secs,
                config.max_retries,
                config.retry_delay_initial_ms,
                config.retry_delay_max_ms,
                config.environment,
                proxy_url.clone(),
            )?
        } else {
            OKXHttpClient::new(
                Some(config.http_base_url()),
                config.http_timeout_secs,
                config.max_retries,
                config.retry_delay_initial_ms,
                config.retry_delay_max_ms,
                config.environment,
                proxy_url.clone(),
            )?
        };

        let (ws_api_key, ws_api_secret, ws_api_passphrase) = if config
            .vip_level
            .is_some_and(|level| level >= OKXVipLevel::Vip4)
        {
            (
                Some(get_or_env_var(api_key, "OKX_API_KEY")?),
                Some(get_or_env_var(api_secret, "OKX_API_SECRET")?),
                Some(get_or_env_var(api_passphrase, "OKX_API_PASSPHRASE")?),
            )
        } else {
            (None, None, None)
        };

        let ws_public = OKXWebSocketClient::new(
            Some(config.ws_public_url()),
            ws_api_key,
            ws_api_secret,
            ws_api_passphrase,
            None,
            Some(OKX_WS_HEARTBEAT_SECS),
            None,
            config.transport_backend,
            proxy_url.clone(),
        )
        .context("failed to construct OKX public websocket client")?
        .with_socket_control(SocketControl::new(
            client_id,
            Some(*OKX_VENUE),
            "okx-public-data-streams",
        ));

        let ws_business = if config.requires_business_ws() {
            let ws = OKXWebSocketClient::new(
                Some(config.ws_business_url()),
                None, // No auth needed for public business channels
                None,
                None,
                None,
                Some(OKX_WS_HEARTBEAT_SECS),
                None,
                config.transport_backend,
                proxy_url,
            )
            .context("failed to construct OKX business websocket client")?
            .with_socket_control(SocketControl::new(
                client_id,
                Some(*OKX_VENUE),
                "okx-business-data-streams",
            ));
            Some(ws)
        } else {
            None
        };

        if let Some(vip_level) = config.vip_level {
            ws_public.set_vip_level(vip_level);
            if let Some(ref ws) = ws_business {
                ws.set_vip_level(vip_level);
            }
        }

        Ok(Self {
            client_id,
            config,
            http_client,
            ws_public: Some(ws_public),
            ws_business,
            session_established: AtomicBool::new(false),
            transports_started: false,
            tasks: TaskGroup::new(),
            command_tasks: TaskGroup::new(),
            data_sender,
            instruments_by_symbol: Arc::new(AtomicMap::new()),
            instrument_update_lock: Arc::new(parking_lot::Mutex::default()),
            book_channels: Arc::new(AtomicMap::new()),
            book_sync: BookSyncTracker::default(),
            book_deltas: Arc::new(AtomicSet::new()),
            book_depths: Arc::new(AtomicMap::new()),
            index_ticker_map: Arc::new(AtomicMap::new()),
            option_greeks_subs: Arc::new(AtomicMap::new()),
            option_summary_family_subs: Arc::new(parking_lot::Mutex::new(AHashMap::new())),
            clock,
        })
    }

    fn venue(&self) -> Venue {
        *OKX_VENUE
    }

    fn vip_level(&self) -> Option<OKXVipLevel> {
        self.ws_public.as_ref().map(OKXWebSocketClient::vip_level)
    }

    fn public_ws(&self) -> anyhow::Result<&OKXWebSocketClient> {
        self.ws_public
            .as_ref()
            .context("public websocket client not initialized")
    }

    fn business_ws(&self) -> anyhow::Result<&OKXWebSocketClient> {
        self.ws_business
            .as_ref()
            .context("business websocket client not available (credentials required)")
    }

    fn subscribe_instrument_channel(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        let ws_client = self.public_ws()?.clone();
        let inst_type = configured_instrument_type(&self.config, instrument_id.symbol.as_str());
        self.spawn_ws(
            async move {
                ws_client
                    .subscribe_instruments(inst_type)
                    .await
                    .context("instrument type subscription")
            },
            "subscribe_instrument",
        );

        Ok(())
    }

    fn queue_quote_subscription(
        &self,
        instrument_id: InstrumentId,
        subscribe: bool,
    ) -> anyhow::Result<()> {
        let (ws_client, channel) = if self.http_client.is_spread(instrument_id) {
            (self.business_ws()?, OKXWsChannel::SprdBboTbt)
        } else {
            (self.public_ws()?, OKXWsChannel::BboTbt)
        };

        if !self.tasks.is_open() {
            log::debug!("Skipping quote subscription change after OKX shutdown began");
            return Ok(());
        }

        ws_client
            .queue_quote_subscription(instrument_id, channel, subscribe)
            .context("failed to queue OKX quote subscription change")
    }

    fn send_data(sender: &EventSender<DataEvent>, data: Data) {
        if let Err(e) = sender.send(DataEvent::Data(data)) {
            log::error!("Failed to emit data event: {e}");
        }
    }

    fn send_book_depth(
        messages: &mut [OKXBookMsg],
        instrument: &InstrumentAny,
        subscriptions: &AtomicMap<InstrumentId, usize>,
        sender: &EventSender<DataEvent>,
        ts_init: UnixNanos,
        spread: bool,
    ) {
        let Some(limit) = subscriptions.get_cloned(&instrument.id()) else {
            return;
        };

        let result = messages
            .iter_mut()
            .map(|message| {
                if spread {
                    for level in message.bids.iter_mut().chain(&mut message.asks) {
                        level.orders_count = level.liquidated_orders_count.clone();
                    }
                }

                let mut depth = parse_book_depth_msg(
                    message,
                    instrument.id(),
                    instrument.price_precision(),
                    instrument.size_precision(),
                    ts_init,
                )?;
                depth.bids.truncate(limit);
                depth.asks.truncate(limit);
                depth.bid_counts.truncate(limit);
                depth.ask_counts.truncate(limit);
                Ok(Data::BookDepth(Box::new(depth)))
            })
            .collect::<anyhow::Result<Vec<_>>>();

        match result {
            Ok(data) => {
                for item in data {
                    Self::send_data(sender, item);
                }
            }
            Err(e) => log::error!("Failed to parse book depth: {e}"),
        }
    }

    fn book_channel(
        &self,
        instrument_id: InstrumentId,
        depth: Option<std::num::NonZeroUsize>,
        params: Option<&Params>,
    ) -> OKXBookChannel {
        if self.http_client.is_spread(instrument_id) {
            // Spreads have no incremental book channel; sprd-books5 pushes a full
            // 5-level snapshot, emitted as F_SNAPSHOT deltas to feed the book.
            return OKXBookChannel::SprdBooks5;
        }

        let raw_depth = depth.map_or(0, std::num::NonZero::get);
        let depth = resolve_book_depth(raw_depth);
        if depth != raw_depth {
            log::debug!("Clamped book depth {raw_depth} to {depth} (OKX supports 50 or 400)");
        }

        let rpi = params
            .and_then(|params| params.get_bool("rpi"))
            .unwrap_or(false);
        let vip = self.vip_level().unwrap_or(OKXVipLevel::Vip0);

        if rpi {
            OKXBookChannel::BooksRpi
        } else {
            let channel = select_book_channel(depth, vip);
            if depth == 50 && channel == OKXBookChannel::Book {
                log::debug!(
                    "VIP level {vip} insufficient for 50-depth channel, falling back to default"
                );
            }

            channel
        }
    }

    fn unsubscribe_book_channel(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        if self.http_client.is_spread(instrument_id) {
            let ws = self.business_ws()?.clone();
            self.book_channels.remove(&instrument_id);
            self.book_sync.remove(instrument_id);
            self.spawn_ws(
                async move {
                    ws.unsubscribe_spread_book(instrument_id)
                        .await
                        .context("spread book unsubscribe")
                },
                "spread book unsubscribe",
            );

            return Ok(());
        }

        let ws = self.public_ws()?.clone();
        let channel = self.book_channels.get_cloned(&instrument_id);
        self.book_channels.remove(&instrument_id);
        self.book_sync.remove(instrument_id);

        self.spawn_ws(
            async move {
                match channel {
                    Some(OKXBookChannel::Books50L2Tbt) => ws
                        .unsubscribe_book50_l2_tbt(instrument_id)
                        .await
                        .context("books50-l2-tbt unsubscribe")?,
                    Some(OKXBookChannel::BookL2Tbt) => ws
                        .unsubscribe_book_l2_tbt(instrument_id)
                        .await
                        .context("books-l2-tbt unsubscribe")?,
                    Some(OKXBookChannel::Book) => ws
                        .unsubscribe_book(instrument_id)
                        .await
                        .context("book unsubscribe")?,
                    Some(OKXBookChannel::BooksRpi) => ws
                        .unsubscribe_book_rpi(instrument_id)
                        .await
                        .context("books-rpi unsubscribe")?,
                    Some(OKXBookChannel::SprdBooks5) => ws
                        .unsubscribe_book(instrument_id)
                        .await
                        .context("book unsubscribe")?,
                    None => {
                        log::warn!(
                            "Book channel not found for {instrument_id}; unsubscribing fallback channel"
                        );
                        ws.unsubscribe_book(instrument_id)
                            .await
                            .context("book fallback unsubscribe")?;
                    }
                }

                Ok(())
            },
            "order book unsubscribe",
        );

        Ok(())
    }

    fn subscribe_book_channel(
        &self,
        instrument_id: InstrumentId,
        channel: OKXBookChannel,
    ) -> anyhow::Result<()> {
        if let Some(active) = self.book_channels.get_cloned(&instrument_id) {
            anyhow::ensure!(
                active == channel,
                "Conflicting OKX book channel for {instrument_id}: active {active:?}, requested {channel:?}"
            );
            return Ok(());
        }

        let ws = if channel == OKXBookChannel::SprdBooks5 {
            self.business_ws()?.clone()
        } else {
            self.public_ws()?.clone()
        };

        let spawner = self.tasks.spawner()?;
        let gate = SnapshotGate::default();
        gate.lock().close();
        self.book_channels.insert(instrument_id, channel);
        let cancel =
            self.book_sync
                .record_subscription(instrument_id, Instant::now(), gate.clone());
        let guard = cancel.clone().drop_guard();
        let tracker = self.book_sync.clone();
        let timeout = Duration::from_secs(self.config.book_snapshot_timeout_secs);
        spawn_task(&spawner.clone(), async move {
            let _guard = guard;
            let result = ws
                .subscribe_book_channel(instrument_id, channel, cancel.clone(), gate)
                .await;

            if cancel.is_cancelled() {
                return;
            }

            match result {
                Ok(()) => {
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
                spawn_recovery_task(instrument_id, channel, recovery, ws, timeout, &spawner);
            }
        });

        Ok(())
    }

    fn spawn_ws<F>(&self, fut: F, context: &'static str)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let fut = async move {
            if let Err(e) = fut.await {
                log::error!("{context}: {e:?}");
            }
        };

        self.spawn_task(fut);
    }

    fn spawn_task<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        match self.tasks.spawner() {
            Ok(spawner) => spawn_task(&spawner, fut),
            Err(e) => log::debug!("Skipping task after OKX shutdown began: {e}"),
        }
    }

    fn spawn_request(
        &self,
        request_id: UUID4,
        description: &'static str,
        request: impl Future<Output = anyhow::Result<DataResponse>> + Send + 'static,
    ) -> anyhow::Result<()> {
        let tasks = self.command_tasks.spawner()?;
        let update_lock = self.instrument_update_lock.clone();

        RequestCompletion::spawn(
            &tasks,
            self.data_sender.clone(),
            request_id,
            description,
            |cancel, completion| async move {
                let result = tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    result = request => Some(result),
                };

                let _guard = update_lock.lock();

                let event = match result {
                    None => completion.cancelled(None, &[]),
                    Some(_) if cancel.is_cancelled() => completion.cancelled(None, &[]),
                    Some(Ok(response)) => DataEvent::Response(response),
                    Some(Err(e)) => {
                        log::error!("OKX {description} failed: {e:?}");
                        completion.failure(format!("{e:#}"), None)
                    }
                };

                completion.complete(event);
            },
        )
    }

    fn spawn_history_request<T, F>(
        &self,
        request_id: UUID4,
        description: &'static str,
        limit: Option<u32>,
        collect: impl FnOnce(&mut History<T>) -> BoxFuture<'_, anyhow::Result<OKXHistoryCoverage>>
        + Send
        + 'static,
        respond: F,
    ) -> anyhow::Result<()>
    where
        T: data::HasTsInit + Send + 'static,
        F: FnOnce(Vec<T>) -> DataResponse + Send + 'static,
    {
        let tasks = self.command_tasks.spawner()?;
        let update_lock = self.instrument_update_lock.clone();

        RequestCompletion::spawn(
            &tasks,
            self.data_sender.clone(),
            request_id,
            description,
            |cancel, completion| async move {
                let mut request = RequestCollection {
                    history: History::for_request(),
                    completion,
                    limit,
                    respond: Some(respond),
                };

                let result = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    result = collect(&mut request.history) => result,
                };
                let response = request.response();
                let _guard = update_lock.lock();

                let event = match result {
                    _ if cancel.is_cancelled() => {
                        request.completion.cancelled(partial_history(response), &[])
                    }
                    Ok(coverage) => history_event(request_id, response, coverage),
                    Err(e) => request
                        .completion
                        .failure(format!("{e:#}"), partial_history(response)),
                };

                request.completion.complete(event);
            },
        )
    }

    fn begin_generation_shutdown(&self) {
        {
            let _guard = self.instrument_update_lock.lock();
            self.tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
        }

        self.session_established.store(false, Ordering::Release);

        if let Some(ws) = self.ws_public.as_ref() {
            ws.begin_shutdown();
        }

        if let Some(ws) = self.ws_business.as_ref() {
            ws.begin_shutdown();
        }
    }

    fn register_book_health_monitor(&self) -> anyhow::Result<()> {
        let interval_duration = Duration::from_secs(self.config.book_stale_check_interval_secs);
        let threshold = Duration::from_secs(self.config.book_stale_threshold_secs);
        if interval_duration.is_zero() || threshold.is_zero() {
            return Ok(());
        }

        let book_sync = self.book_sync.clone();
        let tasks = self
            .tasks
            .spawner()
            .context("OKX data task admission is closed")?;
        let cancel = tasks.cancellation_token();

        tasks.spawn(async move {
            let mut interval = time::interval(interval_duration);

            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        log::debug!("Book health monitor task cancelled");
                        break;
                    }
                    _ = interval.tick() => {
                        for signal in book_sync.stale_books(threshold, Instant::now()) {
                            signal.log();
                        }
                    }
                }
            }
        })?;

        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn handle_ws_message(
        message: impl Into<OKXWsInbound<OKXWsMessage>>,
        data_sender: &EventSender<DataEvent>,
        instruments_by_symbol: &Arc<AtomicMap<Ustr, InstrumentAny>>,
        http_client: &OKXHttpClient,
        config: &OKXDataClientConfig,
        instrument_update_lock: &parking_lot::Mutex<()>,
        book_channels: &Arc<AtomicMap<InstrumentId, OKXBookChannel>>,
        book_sync: &BookSyncTracker,
        book_depths: &AtomicMap<InstrumentId, usize>,
        book_deltas: &AtomicSet<InstrumentId>,
        recovery_ws: Option<&OKXWebSocketClient>,
        business_ws: Option<&OKXWebSocketClient>,
        quote_cache: &mut QuoteCache,
        funding_cache: &mut AHashMap<Ustr, (Ustr, u64)>,
        index_ticker_map: &Arc<AtomicMap<Ustr, AHashSet<Ustr>>>,
        option_greeks_subs: &Arc<AtomicMap<InstrumentId, AHashSet<OKXGreeksType>>>,
        book_channel_scope: BookChannelScope,
        snapshot_timeout: Duration,
        tasks: &TaskSpawner,
        clock: &AtomicTime,
    ) {
        let (message, received_at) = match message.into() {
            OKXWsInbound::Standard(message) => (message, None),
            OKXWsInbound::Timestamped {
                message,
                received_at,
            } => (message, Some(received_at)),
            OKXWsInbound::MarketData { inst_id, data } => {
                Self::handle_market_data(
                    inst_id,
                    data,
                    instruments_by_symbol,
                    quote_cache,
                    data_sender,
                    clock,
                );
                return;
            }
        };

        // Book recovery must run on the socket that owns the failed channel:
        // the public websocket for market-data books, the business websocket
        // for spread books.
        let recovery_ws = match book_channel_scope {
            BookChannelScope::Public => recovery_ws,
            BookChannelScope::Business => business_ws,
        };

        let handle_book = |instrument_id, channel: &OKXWsChannel, frame| {
            let claimed = book_sync.apply_frame(
                book_channels,
                instrument_id,
                channel,
                frame,
                recovery_ws.is_some(),
                |data| {
                    if *channel == OKXWsChannel::SprdBooks5 && !book_deltas.contains(&instrument_id)
                    {
                        return;
                    }

                    for item in data {
                        Self::send_data(data_sender, item);
                    }
                },
            );

            if let (Some((selected, recovery)), Some(ws_client)) = (claimed, recovery_ws) {
                spawn_recovery_task(
                    instrument_id,
                    selected,
                    recovery,
                    ws_client.clone(),
                    snapshot_timeout,
                    tasks,
                );
            }
        };

        match message {
            OKXWsMessage::BookData {
                arg,
                action,
                mut data,
            } => {
                let Some(inst_id) = arg.inst_id else {
                    log::warn!("Book data without inst_id");
                    return;
                };

                let instruments_guard = instruments_by_symbol.load();

                let Some(instrument) = instruments_guard.get(&inst_id) else {
                    log::warn!("No cached instrument for book data: {inst_id}");
                    return;
                };

                let ts_init = clock.get_time_ns();

                if arg.channel == OKXWsChannel::Books5 {
                    if action == OKXBookAction::Snapshot {
                        Self::send_book_depth(
                            &mut data,
                            instrument,
                            book_depths,
                            data_sender,
                            ts_init,
                            false,
                        );
                    }

                    return;
                }

                let sequences = data
                    .iter()
                    .map(|msg| (msg.prev_seq_id, msg.seq_id))
                    .collect::<Vec<_>>();

                let data: Vec<_> = data
                    .into_iter()
                    .filter(|msg| {
                        action == OKXBookAction::Snapshot
                            || !msg.bids.is_empty()
                            || !msg.asks.is_empty()
                    })
                    .collect();

                let parsed = parse_book_msg_vec(
                    data,
                    &instrument.id(),
                    instrument.price_precision(),
                    instrument.size_precision(),
                    action,
                    ts_init,
                );

                let frame = BookFrame::Deltas {
                    is_snapshot: action == OKXBookAction::Snapshot,
                    sequences: &sequences,
                    parsed,
                };

                handle_book(instrument.id(), &arg.channel, frame);
            }
            OKXWsMessage::RpiBookData { arg, action, data } => {
                let Some(inst_id) = arg.inst_id else {
                    log::warn!("RPI book data without inst_id");
                    return;
                };

                let instruments_guard = instruments_by_symbol.load();

                let Some(instrument) = instruments_guard.get(&inst_id) else {
                    log::warn!("No cached instrument for RPI book data: {inst_id}");
                    return;
                };

                let ts_init = clock.get_time_ns();
                let sequences = data
                    .iter()
                    .map(|msg| (Some(msg.prev_seq_id), msg.seq_id))
                    .collect::<Vec<_>>();

                let data: Vec<_> = data
                    .into_iter()
                    .filter(|msg| {
                        action == OKXBookAction::Snapshot
                            || !msg.bids.is_empty()
                            || !msg.asks.is_empty()
                    })
                    .collect();

                let parsed = parse_rpi_book_msg_vec(
                    data,
                    &instrument.id(),
                    instrument.price_precision(),
                    instrument.size_precision(),
                    action,
                    ts_init,
                );

                let frame = BookFrame::Deltas {
                    is_snapshot: action == OKXBookAction::Snapshot,
                    sequences: &sequences,
                    parsed,
                };

                handle_book(instrument.id(), &arg.channel, frame);
            }
            OKXWsMessage::ChannelData {
                channel,
                inst_id,
                data,
            } => {
                // Option summary subscriptions use instFamily (not instId), so
                // the arg has inst_id: None. Each element in the data array carries
                // its own inst_id that we resolve per-message.
                if matches!(channel, OKXWsChannel::OptionSummary) {
                    let ts_init = clock.get_time_ns();

                    match serde_json::from_value::<Vec<OKXOptionSummaryMsg>>(data) {
                        Ok(msgs) => {
                            let subs = option_greeks_subs.load();
                            let instruments_guard = instruments_by_symbol.load();
                            for msg in &msgs {
                                let Some(instrument) = instruments_guard.get(&msg.inst_id) else {
                                    continue;
                                };

                                let instrument_id = instrument.id();

                                let Some(conventions) = subs.get(&instrument_id) else {
                                    continue;
                                };

                                for greeks_type in conventions {
                                    match parse_option_summary_greeks(
                                        msg,
                                        &instrument_id,
                                        *greeks_type,
                                        ts_init,
                                    ) {
                                        Ok(greeks) => {
                                            if let Err(e) = data_sender
                                                .send(DataEvent::Data(Data::OptionGreeks(greeks)))
                                            {
                                                log::error!(
                                                    "Failed to emit option greeks event: {e}"
                                                );
                                            }
                                        }
                                        Err(e) => {
                                            log::error!(
                                                "Failed to parse option summary for {} ({greeks_type:?}): {e}",
                                                msg.inst_id
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            log::error!("Failed to deserialize option summary data: {e}");
                        }
                    }

                    return;
                }

                let Some(inst_id) = inst_id else {
                    log::debug!("Channel data without inst_id: {channel:?}");
                    return;
                };

                // Index tickers use base pair format (e.g., "BTC-USDT") but instruments
                // are keyed by full symbol (e.g., "BTC-USDT-SWAP"). Dispatch index price
                // updates only to instruments that subscribed via subscribe_index_prices.
                if matches!(channel, OKXWsChannel::IndexTickers) {
                    let ts_init = clock.get_time_ns();
                    let map_guard = index_ticker_map.load();

                    let Some(subscribed_symbols) = map_guard.get(&inst_id) else {
                        log::debug!("No subscribed instruments for index ticker: {inst_id}");
                        return;
                    };

                    let mut symbols: Vec<Ustr> = subscribed_symbols.iter().copied().collect();

                    // Sort the fan-out; the subscribed set iterates in per-process hash order
                    symbols.sort();

                    drop(map_guard);

                    let messages = match decode_messages(data) {
                        Ok(messages) => messages,
                        Err(e) => {
                            log::error!("Failed to parse index price data: {e}");
                            return;
                        }
                    };

                    let instruments_guard = instruments_by_symbol.load();
                    for sym in &symbols {
                        let Some(instrument) = instruments_guard.get(sym) else {
                            log::warn!("No cached instrument for index ticker symbol: {sym}");
                            continue;
                        };

                        match parse_index_prices(
                            &messages,
                            instrument.id(),
                            instrument.price_precision(),
                            ts_init,
                        ) {
                            Ok(data_vec) => {
                                for d in data_vec {
                                    Self::send_data(data_sender, d);
                                }
                            }
                            Err(e) => log::error!("Failed to parse index price data: {e}"),
                        }
                    }

                    return;
                }

                let instruments_guard = instruments_by_symbol.load();

                let Some(instrument) = instruments_guard.get(&inst_id) else {
                    log::warn!("No cached instrument for {channel:?}: {inst_id}");
                    return;
                };

                let instrument_id = instrument.id();
                let price_precision = instrument.price_precision();
                let size_precision = instrument.size_precision();
                let ts_init = clock.get_time_ns();

                if channel == OKXWsChannel::Books5 {
                    match serde_json::from_value::<Vec<OKXBookMsg>>(data) {
                        Ok(mut messages) => Self::send_book_depth(
                            &mut messages,
                            instrument,
                            book_depths,
                            data_sender,
                            ts_init,
                            false,
                        ),
                        Err(e) => log::error!("Failed to deserialize book depth: {e}"),
                    }

                    return;
                }

                if matches!(channel, OKXWsChannel::SprdBooks5) {
                    let mut msgs: Vec<OKXBookMsg> = match serde_json::from_value(data) {
                        Ok(m) => m,
                        Err(e) => {
                            log::error!("Failed to deserialize spread book data: {e}");
                            return;
                        }
                    };

                    Self::send_book_depth(
                        &mut msgs,
                        instrument,
                        book_depths,
                        data_sender,
                        ts_init,
                        true,
                    );

                    let parsed = parse_book_msg_vec(
                        msgs,
                        &instrument_id,
                        price_precision,
                        size_precision,
                        OKXBookAction::Snapshot,
                        ts_init,
                    );

                    handle_book(instrument_id, &channel, BookFrame::Snapshot(parsed));
                    return;
                }

                if matches!(channel, OKXWsChannel::BboTbt | OKXWsChannel::SprdBboTbt) {
                    let msgs: Vec<OKXBookMsg> = match serde_json::from_value(data) {
                        Ok(m) => m,
                        Err(e) => {
                            log::error!("Failed to deserialize BboTbt data: {e}");
                            return;
                        }
                    };

                    Self::send_quotes(&msgs, instrument, ts_init, quote_cache, data_sender);

                    return;
                }

                match parse_ws_message_data(
                    &channel,
                    data,
                    &instrument_id,
                    price_precision,
                    size_precision,
                    ts_init,
                    funding_cache,
                    &instruments_guard,
                ) {
                    Ok(Some(ws_msg)) => {
                        dispatch_parsed_data(ws_msg, data_sender, instruments_by_symbol);
                    }
                    Ok(None) => {}
                    Err(e) => log::error!("Failed to parse {channel:?} data: {e}"),
                }
            }
            OKXWsMessage::Instruments(okx_instruments) => {
                let ts_init = received_at.unwrap_or_else(|| clock.get_time_ns());
                // Hold the instrument lock for the batch so a concurrent
                // reconciliation cannot interleave diff, cache update, and publish
                let _update_guard = instrument_update_lock.lock();

                if tasks.cancellation_token().is_cancelled() {
                    return;
                }

                for mut okx_inst in okx_instruments {
                    let inst_key = okx_inst.inst_id;
                    let cached = instruments_by_symbol.get_cloned(&inst_key);
                    merge_event_series(&mut okx_inst, cached.as_ref());

                    let (margin_init, margin_maint) =
                        cached.as_ref().map_or((None, None), |instrument| {
                            extract_fees_from_cached_instrument(instrument)
                        });

                    let status_action = okx_status_to_market_action(okx_inst.state);
                    let is_live = matches!(okx_inst.state, OKXInstrumentStatus::Live);

                    match parse_instrument_any(&okx_inst, margin_init, margin_maint, ts_init) {
                        Ok(Some(inst_any)) => {
                            let instrument_id = inst_any.id();

                            if definition_in_scope(config, &okx_inst, &inst_any) {
                                apply_instrument_definitions(
                                    std::slice::from_ref(&inst_any),
                                    instruments_by_symbol,
                                    http_client,
                                    recovery_ws,
                                    business_ws,
                                    data_sender,
                                );
                            }

                            emit_instrument_status(
                                data_sender,
                                instrument_id,
                                status_action,
                                is_live,
                                ts_init,
                            );
                        }
                        Ok(None) => {
                            let instrument_id = instruments_by_symbol
                                .get_cloned(&inst_key)
                                .map_or_else(|| parse_instrument_id(inst_key), |i| i.id());
                            emit_instrument_status(
                                data_sender,
                                instrument_id,
                                status_action,
                                is_live,
                                ts_init,
                            );
                        }
                        Err(e) => {
                            log::warn!("Failed to parse instrument {}: {e}", okx_inst.inst_id);
                            let instrument_id = instruments_by_symbol
                                .get_cloned(&inst_key)
                                .map_or_else(|| parse_instrument_id(inst_key), |i| i.id());
                            emit_instrument_status(
                                data_sender,
                                instrument_id,
                                status_action,
                                is_live,
                                ts_init,
                            );
                        }
                    }
                }
            }
            OKXWsMessage::Orders(_)
            | OKXWsMessage::SpreadOrders(_)
            | OKXWsMessage::AlgoOrders(_)
            | OKXWsMessage::OrderResponse { .. }
            | OKXWsMessage::Account(_)
            | OKXWsMessage::Positions(_)
            | OKXWsMessage::LiquidationWarnings(_)
            | OKXWsMessage::SendFailed { .. } => {
                log::debug!("Ignoring execution message on data client");
            }
            OKXWsMessage::SubscriptionFailed {
                channel,
                inst_id,
                code,
                msg,
            } => {
                let book_instrument_id = inst_id
                    .filter(|_| channel.is_book() && channel != OKXWsChannel::Books5)
                    .and_then(|inst_id| instruments_by_symbol.get_cloned(&inst_id))
                    .map(|instrument| instrument.id());

                // Book recovery retries a rejected book subscription and reports its own failure
                let Some(instrument_id) = book_instrument_id else {
                    log::error!(
                        "OKX rejected {channel:?} subscription for {inst_id:?} \
                         (code={code}, msg={msg}); no data will flow for this subscription"
                    );
                    return;
                };

                let error = OKXWsError::OkxError {
                    error_code: code,
                    message: msg,
                };

                handle_book(instrument_id, &channel, BookFrame::Rejected(error));
            }
            OKXWsMessage::Error(_) => {}
            OKXWsMessage::Reconnected => {
                log::info!("Websocket reconnected");
                quote_cache.clear();
                funding_cache.clear();

                book_sync.reset_sequences(book_channels, book_channel_scope);
                if !snapshot_timeout.is_zero() {
                    let pending_count = book_sync.seed_pending_snapshots(
                        book_channels,
                        book_channel_scope,
                        snapshot_timeout,
                        Instant::now(),
                    );

                    if pending_count > 0 {
                        spawn_recovery_monitor(
                            book_sync.clone(),
                            recovery_ws.cloned(),
                            Arc::clone(book_channels),
                            book_channel_scope,
                            snapshot_timeout,
                            tasks,
                        );
                    }
                }
            }
            OKXWsMessage::Authenticated => {
                log::debug!("Websocket authenticated");
            }
        }
    }

    fn handle_market_data(
        inst_id: Option<Ustr>,
        data: OKXMarketData,
        instruments: &AtomicMap<Ustr, InstrumentAny>,
        quote_cache: &mut QuoteCache,
        data_sender: &EventSender<DataEvent>,
        clock: &AtomicTime,
    ) {
        let channel = data.channel();

        let Some(inst_id) = inst_id else {
            log::debug!("Channel data without inst_id: {channel:?}");
            return;
        };

        let instruments = instruments.load();

        let Some(instrument) = instruments.get(&inst_id) else {
            log::warn!("No cached instrument for {channel:?}: {inst_id}");
            return;
        };

        let ts_init = clock.get_time_ns();

        match data {
            OKXMarketData::Bbo(messages) => {
                Self::send_quotes(&messages, instrument, ts_init, quote_cache, data_sender);
            }
            OKXMarketData::Trades(messages) => {
                match parse_trades(
                    &messages,
                    instrument.id(),
                    instrument.price_precision(),
                    instrument.size_precision(),
                    ts_init,
                ) {
                    Ok(trades) => {
                        for trade in trades {
                            Self::send_data(data_sender, trade);
                        }
                    }
                    Err(e) => log::error!("Failed to parse {channel:?} data: {e}"),
                }
            }
        }
    }

    fn send_quotes(
        messages: &[OKXBookMsg],
        instrument: &InstrumentAny,
        ts_init: UnixNanos,
        quote_cache: &mut QuoteCache,
        data_sender: &EventSender<DataEvent>,
    ) {
        let instrument_id = instrument.id();
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();

        for msg in messages {
            let bid = msg.bids.first();
            let ask = msg.asks.first();
            let bid_price = bid.and_then(|e| parse_price(&e.price, price_precision).ok());
            let bid_size = bid.and_then(|e| parse_quantity(&e.size, size_precision).ok());
            let ask_price = ask.and_then(|e| parse_price(&e.price, price_precision).ok());
            let ask_size = ask.and_then(|e| parse_quantity(&e.size, size_precision).ok());
            let ts_event = parse_millisecond_timestamp(msg.ts);

            match quote_cache.process(
                instrument_id,
                bid_price,
                ask_price,
                bid_size,
                ask_size,
                ts_event,
                ts_init,
            ) {
                Ok(quote) => Self::send_data(data_sender, Data::Quote(quote)),
                Err(e) => {
                    log::debug!("Skipping partial BboTbt for {instrument_id}: {e}");
                }
            }
        }
    }

    /// Establishes instrument context and both WebSocket transports.
    ///
    /// Any failure leaves partially started transports for [`Self::teardown_transports`].
    async fn connect_session(&mut self) -> anyhow::Result<()> {
        // Reset leaves the old generation canceled until this async boundary can drain it
        if self.transports_started
            || !self.tasks.is_empty()
            || !self.tasks.is_open()
            || !self.command_tasks.is_empty()
            || !self.command_tasks.is_open()
            || self
                .ws_public
                .as_ref()
                .is_some_and(OKXWebSocketClient::has_task)
            || self
                .ws_business
                .as_ref()
                .is_some_and(OKXWebSocketClient::has_task)
        {
            self.teardown_transports().await?;
        }

        if !self.tasks.is_open() {
            self.tasks
                .start_generation()
                .context("failed to start OKX data task generation")?;
        }

        if !self.command_tasks.is_open() {
            self.command_tasks
                .start_generation()
                .context("failed to start OKX request generation")?;
        }

        self.transports_started = true;

        let all_instruments = fetch_configured_instruments(&self.http_client, &self.config).await?;

        {
            let _guard = self.instrument_update_lock.lock();
            apply_instrument_definitions(
                &all_instruments,
                &self.instruments_by_symbol,
                &self.http_client,
                self.ws_public.as_ref(),
                self.ws_business.as_ref(),
                &self.data_sender,
            );
        }

        let instrument_types = configured_instrument_types(&self.config);

        if let Some(ref mut ws) = self.ws_public {
            ws.connect_market_data()
                .await
                .context("failed to connect OKX public websocket")?;
            ws.wait_until_active(10.0)
                .await
                .context("public websocket did not become active")?;

            let stream = ws.inbound_stream();
            let sender = self.data_sender.clone();
            let insts = self.instruments_by_symbol.clone();
            let http = self.http_client.clone();
            let config = self.config.clone();
            let update_lock = self.instrument_update_lock.clone();
            let book_channels = self.book_channels.clone();
            let book_sync = self.book_sync.clone();
            let book_depths = self.book_depths.clone();
            let book_deltas = self.book_deltas.clone();
            let recovery_ws = ws.clone();
            let business_ws = self.ws_business.clone();
            let idx_map = self.index_ticker_map.clone();
            let greeks_subs = self.option_greeks_subs.clone();
            let tasks = self
                .tasks
                .spawner()
                .context("OKX data task admission is closed")?;
            let task_spawner = tasks.clone();
            let cancel = tasks.cancellation_token();
            let snapshot_timeout = Duration::from_secs(self.config.book_snapshot_timeout_secs);
            let clock = self.clock;

            tasks
                .spawn(async move {
                    let mut quote_cache = QuoteCache::new();
                    let mut funding_cache: AHashMap<Ustr, (Ustr, u64)> = AHashMap::new();

                    pin_mut!(stream);

                    loop {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => {
                                log::debug!("Public websocket stream task cancelled");
                                break;
                            }
                            Some(message) = stream.next() => {
                                Self::handle_ws_message(
                                    message,
                                    &sender,
                                    &insts,
                                    &http,
                                    &config,
                                    &update_lock,
                                    &book_channels,
                                    &book_sync,
                                    &book_depths,
                                    &book_deltas,
                                    Some(&recovery_ws),
                                    business_ws.as_ref(),
                                    &mut quote_cache,
                                    &mut funding_cache,
                                    &idx_map,
                                    &greeks_subs,
                                    BookChannelScope::Public,
                                    snapshot_timeout,
                                    &task_spawner,
                                    clock,
                                );
                            }
                        }
                    }
                })
                .context("failed to register OKX public WebSocket stream task")?;

            for inst_type in instrument_types {
                ws.subscribe_instruments(*inst_type)
                    .await
                    .with_context(|| {
                        format!("failed to subscribe to instrument type {inst_type:?}")
                    })?;
            }
        }

        if let Some(ref mut ws) = self.ws_business {
            ws.connect()
                .await
                .context("failed to connect OKX business websocket")?;
            ws.wait_until_active(10.0)
                .await
                .context("business websocket did not become active")?;

            let stream = ws.inbound_stream();
            let sender = self.data_sender.clone();
            let insts = self.instruments_by_symbol.clone();
            let http = self.http_client.clone();
            let config = self.config.clone();
            let update_lock = self.instrument_update_lock.clone();
            let book_channels = self.book_channels.clone();
            let book_sync = self.book_sync.clone();
            let book_depths = self.book_depths.clone();
            let book_deltas = self.book_deltas.clone();
            let business_ws = ws.clone();
            let idx_map = self.index_ticker_map.clone();
            let greeks_subs = self.option_greeks_subs.clone();
            let tasks = self
                .tasks
                .spawner()
                .context("OKX data task admission is closed")?;
            let task_spawner = tasks.clone();
            let cancel = tasks.cancellation_token();
            let snapshot_timeout = Duration::from_secs(self.config.book_snapshot_timeout_secs);
            let clock = self.clock;

            tasks
                .spawn(async move {
                    let mut quote_cache = QuoteCache::new();
                    let mut funding_cache: AHashMap<Ustr, (Ustr, u64)> = AHashMap::new();

                    pin_mut!(stream);

                    loop {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => {
                                log::debug!("Business websocket stream task cancelled");
                                break;
                            }
                            Some(message) = stream.next() => {
                                Self::handle_ws_message(
                                    message,
                                    &sender,
                                    &insts,
                                    &http,
                                    &config,
                                    &update_lock,
                                    &book_channels,
                                    &book_sync,
                                    &book_depths,
                                    &book_deltas,
                                    None,
                                    Some(&business_ws),
                                    &mut quote_cache,
                                    &mut funding_cache,
                                    &idx_map,
                                    &greeks_subs,
                                    BookChannelScope::Business,
                                    snapshot_timeout,
                                    &task_spawner,
                                    clock,
                                );
                            }
                        }
                    }
                })
                .context("failed to register OKX business WebSocket stream task")?;
        }

        self.register_book_health_monitor()?;
        self.register_instrument_refresh()?;
        Ok(())
    }

    /// Spawns the periodic instrument reconciliation task, disabled when the
    /// configured interval is zero. The handle is tracked in `self.tasks`, so
    /// `teardown_transports` joins it and the cancellation token stops it on
    /// disconnect, failed connect, stop, and dispose.
    fn register_instrument_refresh(&self) -> anyhow::Result<()> {
        let minutes = self.config.update_instruments_interval_mins;
        if minutes == 0 {
            log::debug!("Instrument refresh disabled (update_instruments_interval_mins=0)");
            return Ok(());
        }

        let interval = Duration::from_secs(minutes.saturating_mul(60));
        let tasks = self
            .tasks
            .spawner()
            .context("OKX data task admission is closed")?;
        let cancel = tasks.cancellation_token();
        let http_client = self.http_client.clone();
        let config = self.config.clone();
        let instruments = self.instruments_by_symbol.clone();
        let update_lock = self.instrument_update_lock.clone();
        let ws_public = self.ws_public.clone();
        let ws_business = self.ws_business.clone();
        let data_sender = self.data_sender.clone();
        let client_id = self.client_id;

        tasks.spawn(async move {
            loop {
                let sleep = time::sleep(interval);
                tokio::pin!(sleep);

                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = &mut sleep => {}
                }

                let result = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    result = reconcile_instruments(
                        &http_client,
                        &config,
                        &instruments,
                        &update_lock,
                        ws_public.as_ref(),
                        ws_business.as_ref(),
                        &cancel,
                        &data_sender,
                    ) => result,
                };

                match result {
                    Ok(summary) => {
                        log::debug!(
                            "OKX instruments refreshed: client_id={client_id}, fetched={}, changed={}, missing={}",
                            summary.fetched,
                            summary.changed,
                            summary.missing,
                        );
                    }
                    Err(e) => {
                        log::warn!(
                            "Failed to refresh OKX instruments: client_id={client_id}, error={e:?}"
                        );
                    }
                }
            }

            log::debug!("Instrument refresh task cancelled");
        })?;

        Ok(())
    }

    /// Cancels stream tasks, closes both WebSocket transports, and clears
    /// transport-local subscription bookkeeping.
    ///
    /// Safe to call after a partially failed connect and idempotent.
    async fn teardown_transports(&mut self) -> anyhow::Result<()> {
        self.transports_started = false;
        self.begin_generation_shutdown();

        if let Some(ws) = self.ws_public.as_ref() {
            ws.request_close().await;
        }

        if let Some(ws) = self.ws_business.as_ref() {
            ws.request_close().await;
        }

        let (task_result, request_result) = tokio::join!(
            terminate_tasks(&self.tasks, "OKX data client"),
            terminate_tasks(&self.command_tasks, "OKX data request"),
        );

        let public_result = if let Some(ref mut ws) = self.ws_public {
            ws.close().await.context("failed to close public websocket")
        } else {
            Ok(())
        };

        let business_result = if let Some(ref mut ws) = self.ws_business {
            ws.close()
                .await
                .context("failed to close business websocket")
        } else {
            Ok(())
        };

        self.book_deltas.store(AHashSet::new());
        self.book_depths.store(AHashMap::new());
        self.book_channels.store(AHashMap::new());
        self.book_sync.clear();
        self.option_greeks_subs
            .store(AHashMap::<InstrumentId, AHashSet<OKXGreeksType>>::new());
        self.option_summary_family_subs.lock().clear();
        self.session_established.store(false, Ordering::Release);

        let mut errors = Vec::new();
        for e in [task_result, request_result, public_result, business_result]
            .into_iter()
            .filter_map(Result::err)
        {
            errors.push(e.to_string());
        }

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(errors.join("; "))
        }
    }
}

/// The event for a historical response, by whether OKX covered the requested window: a covered
/// window completes the response envelope, so the data engine can write it back to a catalog; a
/// window the page cap cut short fails the request with the rows fetched, so the requester can
/// retry with smaller windows; otherwise a plain response, as a retry would not recover more.
fn history_event(
    request_id: UUID4,
    response: DataResponse,
    coverage: OKXHistoryCoverage,
) -> DataEvent {
    match coverage {
        OKXHistoryCoverage::Complete => completed_response(response),
        OKXHistoryCoverage::Truncated => DataEvent::RequestFailed(DataRequestFailed {
            request_id,
            reason: "OKX page limit reached before the start of the window".to_string(),
            response: Some(response),
        }),
        OKXHistoryCoverage::Unverified => DataEvent::Response(response),
    }
}

fn completed_response(response: DataResponse) -> DataEvent {
    DataEvent::ResponseEnvelope(DataResponseEnvelope::new(response, true, None))
}

struct RequestCompletion {
    sender: EventSender<DataEvent>,
    request_id: UUID4,
    description: &'static str,
    pending: AtomicBool,
}

impl RequestCompletion {
    fn spawn<F>(
        tasks: &TaskSpawner,
        sender: EventSender<DataEvent>,
        request_id: UUID4,
        description: &'static str,
        request: impl FnOnce(CancellationToken, Arc<Self>) -> F,
    ) -> anyhow::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let completion = Arc::new(Self {
            sender,
            request_id,
            description,
            pending: AtomicBool::new(true),
        });

        let future = request(tasks.cancellation_token(), Arc::clone(&completion));

        let admission = tasks.spawn(future);

        // Keep the completion alive until admission decides whether the task owes a response
        if admission.is_err() {
            completion.pending.store(false, Ordering::Relaxed);
        }

        admission?;
        Ok(())
    }

    fn complete(&self, event: DataEvent) {
        if !self.pending.swap(false, Ordering::Relaxed) {
            return;
        }

        if let Err(e) = self.sender.send(event) {
            log::error!(
                "Failed to complete OKX {} {}: {e}",
                self.description,
                self.request_id
            );
        }
    }

    fn cancelled(&self, response: Option<DataResponse>, previous: &[String]) -> DataEvent {
        let mut reason = format!("OKX {} cancelled", self.description);
        if !previous.is_empty() {
            reason.push_str("; ");
            reason.push_str(&previous.join("; "));
        }

        self.failure(reason, response)
    }

    fn failure(&self, reason: String, response: Option<DataResponse>) -> DataEvent {
        DataEvent::RequestFailed(DataRequestFailed {
            request_id: self.request_id,
            reason,
            response,
        })
    }
}

impl Drop for RequestCompletion {
    fn drop(&mut self) {
        if *self.pending.get_mut() {
            self.complete(self.cancelled(None, &[]));
        }
    }
}

struct RequestCollection<T: data::HasTsInit, F: FnOnce(Vec<T>) -> DataResponse> {
    history: History<T>,
    completion: Arc<RequestCompletion>,
    limit: Option<u32>,
    respond: Option<F>,
}

impl<T: data::HasTsInit, F: FnOnce(Vec<T>) -> DataResponse> RequestCollection<T, F> {
    fn response(&mut self) -> DataResponse {
        let respond = self.respond.take().expect("history request completes once");
        let rows = self.history.finish(self.limit);
        respond(rows)
    }
}

impl<T: data::HasTsInit, F: FnOnce(Vec<T>) -> DataResponse> Drop for RequestCollection<T, F> {
    fn drop(&mut self) {
        if self.respond.is_some() {
            let response = partial_history(self.response());
            let event = self.completion.cancelled(response, &[]);
            self.completion.complete(event);
        }
    }
}

fn partial_history(mut response: DataResponse) -> Option<DataResponse> {
    response.trim_to_bounds();
    response
        .record_count()
        .is_some_and(|count| count > 0)
        .then_some(response)
}

fn dispatch_parsed_data(
    msg: NautilusWsMessage,
    data_sender: &EventSender<DataEvent>,
    instruments_by_symbol: &Arc<AtomicMap<Ustr, InstrumentAny>>,
) {
    match msg {
        NautilusWsMessage::Data(payloads) => {
            for data in payloads {
                if let Err(e) = data_sender.send(DataEvent::Data(data)) {
                    log::error!("Failed to emit data event: {e}");
                }
            }
        }
        NautilusWsMessage::Deltas(deltas) => {
            let data = Data::BookDeltas(Box::new(deltas));
            if let Err(e) = data_sender.send(DataEvent::Data(data)) {
                log::error!("Failed to emit data event: {e}");
            }
        }
        NautilusWsMessage::FundingRates(updates) => {
            emit_funding_rates(data_sender, updates);
        }
        NautilusWsMessage::Instrument(instrument, status) => {
            instruments_by_symbol.insert(instrument.symbol().inner(), *instrument);

            if let Some(status) = status
                && let Err(e) = data_sender.send(DataEvent::Data(Data::InstrumentStatus(status)))
            {
                log::error!("Failed to emit instrument status event: {e}");
            }
        }
        NautilusWsMessage::InstrumentStatus(status) => {
            if let Err(e) = data_sender.send(DataEvent::Data(Data::InstrumentStatus(status))) {
                log::error!("Failed to emit instrument status event: {e}");
            }
        }
        _ => {}
    }
}

fn emit_funding_rates(sender: &EventSender<DataEvent>, updates: Vec<FundingRateUpdate>) {
    for update in updates {
        if let Err(e) = sender.send(DataEvent::Data(Data::FundingRate(update))) {
            log::error!("Failed to emit funding rate event: {e}");
        }
    }
}

fn emit_instrument_status(
    sender: &EventSender<DataEvent>,
    instrument_id: InstrumentId,
    status_action: MarketStatusAction,
    is_live: bool,
    ts_init: UnixNanos,
) {
    let status = InstrumentStatus::new(
        instrument_id,
        status_action,
        ts_init,
        ts_init,
        None,
        None,
        Some(is_live),
        None,
        None,
    );

    if let Err(e) = sender.send(DataEvent::Data(Data::InstrumentStatus(status))) {
        log::error!("Failed to emit instrument status event: {e}");
    }
}

fn apply_instrument_definitions(
    fetched: &[InstrumentAny],
    instruments_by_symbol: &AtomicMap<Ustr, InstrumentAny>,
    http: &OKXHttpClient,
    ws_public: Option<&OKXWebSocketClient>,
    ws_business: Option<&OKXWebSocketClient>,
    sender: &EventSender<DataEvent>,
) -> usize {
    let current = instruments_by_symbol.load();
    let mut newest = indexmap::IndexMap::new();
    for instrument in fetched {
        let winner = newest
            .entry(instrument.symbol().inner())
            .or_insert(instrument);
        if winner.ts_init() <= instrument.ts_init() {
            *winner = instrument;
        }
    }

    let mut accepted = Vec::new();
    let mut changed = Vec::new();

    for instrument in newest.into_values() {
        let previous = current.get(&instrument.symbol().inner());
        if newer_instrument_definition(instrument, previous).is_some() {
            continue;
        }

        if previous.is_none_or(|previous| !previous.same_definition(instrument)) {
            changed.push(instrument);
        }

        accepted.push(instrument.clone());
    }

    if accepted.is_empty() {
        return 0;
    }

    instruments_by_symbol.rcu(|cache| {
        for instrument in &accepted {
            cache.insert(instrument.symbol().inner(), instrument.clone());
        }
    });

    http.cache_instruments(&accepted);
    for ws in [ws_public, ws_business].into_iter().flatten() {
        ws.cache_instruments(&accepted);
    }

    for instrument in &changed {
        if let Err(e) = sender.send(DataEvent::Data((*instrument).clone().into())) {
            log::error!("Failed to emit instrument event: {e}");
        }
    }

    changed.len()
}

fn apply_instrument_response(
    fetched: &mut [InstrumentAny],
    metadata: impl IntoIterator<Item = InstrumentMetadata>,
    instruments_by_symbol: &AtomicMap<Ustr, InstrumentAny>,
    http: &OKXHttpClient,
    ws_public: Option<&OKXWebSocketClient>,
    ws_business: Option<&OKXWebSocketClient>,
    sender: &EventSender<DataEvent>,
) {
    let current = instruments_by_symbol.load();
    http.cache_requested_instrument_metadata(metadata.into_iter().filter(|entry| {
        current
            .get(&entry.symbol)
            .is_none_or(|cached| cached.ts_init() <= entry.ts_init)
    }));

    apply_instrument_definitions(
        fetched,
        instruments_by_symbol,
        http,
        ws_public,
        ws_business,
        sender,
    );

    let current = instruments_by_symbol.load();
    for instrument in fetched {
        let cached = current.get(&instrument.symbol().inner());
        if let Some(newer) = newer_instrument_definition(instrument, cached)
            && newer.id() == instrument.id()
        {
            *instrument = newer.clone();
        }
    }
}

fn newer_instrument_definition<'a>(
    instrument: &InstrumentAny,
    cached: Option<&'a InstrumentAny>,
) -> Option<&'a InstrumentAny> {
    cached.filter(|cached| cached.ts_init() > instrument.ts_init())
}

fn contract_filter_with_config(config: &OKXDataClientConfig, instrument: &InstrumentAny) -> bool {
    contract_filter_with_config_types(config.contract_types.as_ref(), instrument)
}

// A single-symbol subscription can open an instruments channel for an entire
// type. Use the wire type because SPOT and MARGIN share symbol formats.
fn definition_in_scope(
    config: &OKXDataClientConfig,
    okx_inst: &OKXInstrument,
    instrument: &InstrumentAny,
) -> bool {
    configured_instrument_types(config).contains(&okx_inst.inst_type)
        && contract_filter_with_config(config, instrument)
        && instrument_family_in_scope(okx_inst, config.instrument_families.as_deref())
}

fn configured_instrument_types(config: &OKXDataClientConfig) -> &[OKXInstrumentType] {
    if config.instrument_types.is_empty() {
        &[OKXInstrumentType::Spot]
    } else {
        &config.instrument_types
    }
}

fn configured_instrument_type(config: &OKXDataClientConfig, symbol: &str) -> OKXInstrumentType {
    if config.instrument_types == [OKXInstrumentType::Margin]
        && symbol.split_once('-').is_some_and(|(base, quote)| {
            !base.is_empty() && !quote.is_empty() && !quote.contains('-')
        })
    {
        OKXInstrumentType::Margin
    } else {
        okx_instrument_type_from_symbol(symbol)
    }
}

/// Fetches every instrument covered by the configuration, applying the
/// contract type filter. Fails on the first type or family error; a spread
/// endpoint failure is logged and skipped because spread instruments are
/// supplemental. Does not touch any cache: a caller may discard a stale
/// snapshot, so cache updates happen only in guarded publish sections.
async fn fetch_configured_instruments(
    http_client: &OKXHttpClient,
    config: &OKXDataClientConfig,
) -> anyhow::Result<Vec<InstrumentAny>> {
    let instrument_types = configured_instrument_types(config);
    let mut all_instruments = Vec::new();

    for inst_type in instrument_types {
        let Some(families) = resolve_instrument_families(&config.instrument_families, *inst_type)
        else {
            continue;
        };

        if families.is_empty() {
            let (mut fetched, _inst_id_codes) = http_client
                .request_instruments(*inst_type, None)
                .await
                .with_context(|| format!("failed to request OKX instruments for {inst_type:?}"))?;

            fetched.retain(|instrument| contract_filter_with_config(config, instrument));
            all_instruments.extend(fetched);
        } else {
            for family in &families {
                let (mut fetched, _inst_id_codes) = http_client
                    .request_instruments(*inst_type, Some(family.clone()))
                    .await
                    .with_context(|| {
                        format!(
                            "failed to request OKX instruments for {inst_type:?} family {family}"
                        )
                    })?;

                fetched.retain(|instrument| contract_filter_with_config(config, instrument));
                all_instruments.extend(fetched);
            }
        }
    }

    if config.load_spreads {
        match http_client
            .request_spread_instruments(GetSpreadsParams {
                state: Some("live".to_string()),
                ..Default::default()
            })
            .await
        {
            Ok(mut fetched) => {
                fetched.retain(|instrument| contract_filter_with_config(config, instrument));
                all_instruments.extend(fetched);
            }
            Err(e) => {
                log::error!("Failed to fetch OKX spread instruments: {e:?}");
            }
        }
    }

    Ok(all_instruments)
}

/// Summary of a single instrument reconciliation pass.
#[derive(Debug)]
struct InstrumentReconciliation {
    fetched: usize,
    changed: usize,
    missing: usize,
}

/// Reconciles the instrument cache against the REST API.
///
/// Fetches every configured instrument type and family, plus spread instruments
/// when `load_spreads` is set, then updates the data client, HTTP client, and
/// WebSocket caches with new or materially changed definitions before
/// publishing them as [`DataEvent::Data`]. Unchanged definitions are
/// not republished. Cached instruments missing from the response are retained
/// because they may still back open subscriptions; the instruments WebSocket
/// channel communicates state changes such as suspension or delisting.
#[expect(clippy::too_many_arguments)]
async fn reconcile_instruments(
    http_client: &OKXHttpClient,
    config: &OKXDataClientConfig,
    instruments_by_symbol: &Arc<AtomicMap<Ustr, InstrumentAny>>,
    instrument_update_lock: &parking_lot::Mutex<()>,
    ws_public: Option<&OKXWebSocketClient>,
    ws_business: Option<&OKXWebSocketClient>,
    cancel: &tokio_util::sync::CancellationToken,
    data_sender: &EventSender<DataEvent>,
) -> anyhow::Result<InstrumentReconciliation> {
    let fetched = fetch_configured_instruments(http_client, config).await?;
    let _update_guard = instrument_update_lock.lock();
    anyhow::ensure!(!cancel.is_cancelled(), "Instrument refresh cancelled");
    let changed = apply_instrument_definitions(
        &fetched,
        instruments_by_symbol,
        http_client,
        ws_public,
        ws_business,
        data_sender,
    );

    let fetched_symbols: AHashSet<Ustr> = fetched
        .iter()
        .map(|instrument| instrument.symbol().inner())
        .collect();
    let missing = instruments_by_symbol
        .load()
        .keys()
        .filter(|symbol| !fetched_symbols.contains(*symbol))
        .count();

    if missing > 0 {
        log::debug!(
            "{missing} cached instruments absent from OKX REST response, retaining cached definitions"
        );
    }

    Ok(InstrumentReconciliation {
        fetched: fetched.len(),
        changed,
        missing,
    })
}

#[async_trait::async_trait(?Send)]
impl DataClient for OKXDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(self.venue())
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Started: client_id={}, vip_level={:?}, instrument_types={:?}, environment={}, proxy_url={:?}",
            self.client_id,
            self.vip_level(),
            self.config.instrument_types,
            self.config.environment,
            self.config.proxy_url,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!("Stopping {id}", id = self.client_id);
        self.begin_generation_shutdown();
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::debug!("Resetting {id}", id = self.client_id);
        self.begin_generation_shutdown();
        self.book_deltas.store(AHashSet::new());
        self.book_depths.store(AHashMap::new());
        self.book_channels.store(AHashMap::new());
        self.book_sync.clear();
        self.option_greeks_subs
            .store(AHashMap::<InstrumentId, AHashSet<OKXGreeksType>>::new());
        self.option_summary_family_subs.lock().clear();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        log::debug!("Disposing {id}", id = self.client_id);
        self.begin_generation_shutdown();
        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.is_connected() && self.tasks.is_open() && self.command_tasks.is_open() {
            return Ok(());
        }

        let ws_public = self.ws_public.clone();
        let ws_business = self.ws_business.clone();
        let update_lock = self.instrument_update_lock.clone();
        let setup_guard = TaskGroupGuard::new(&[&self.tasks, &self.command_tasks], move || {
            drop(update_lock.lock());

            if let Some(ws) = ws_public {
                ws.begin_shutdown();
            }

            if let Some(ws) = ws_business {
                ws.begin_shutdown();
            }
        });

        if let Err(e) = self.connect_session().await {
            if let Err(teardown_error) = self.teardown_transports().await {
                return Err(e.context(format!(
                    "OKX data startup teardown failed: {teardown_error}"
                )));
            }

            return Err(e);
        }

        self.session_established.store(true, Ordering::Release);
        setup_guard.disarm();
        log::info!("Connected: client_id={}", self.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        {
            let _guard = self.instrument_update_lock.lock();
            self.command_tasks.begin_shutdown();
        }

        if self.is_disconnected()
            && !self.transports_started
            && self.tasks.is_empty()
            && self.command_tasks.is_empty()
            && self.ws_public.as_ref().is_none_or(|ws| !ws.has_task())
            && self.ws_business.as_ref().is_none_or(|ws| !ws.has_task())
        {
            return Ok(());
        }

        if !self.is_disconnected() {
            if let Some(ref ws) = self.ws_public
                && let Err(e) = ws.unsubscribe_all().await
            {
                log::warn!("Failed to unsubscribe all from public websocket: {e:?}");
            }

            if let Some(ref ws) = self.ws_business
                && let Err(e) = ws.unsubscribe_all().await
            {
                log::warn!("Failed to unsubscribe all from business websocket: {e:?}");
            }

            // Allow time for unsubscribe confirmations
            time::sleep(Duration::from_millis(500)).await;
        }

        self.begin_generation_shutdown();
        self.teardown_transports().await?;
        log::info!("Disconnected: client_id={}", self.client_id);
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Relaxed)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    fn subscribe_instruments(&mut self, _cmd: SubscribeInstruments) -> anyhow::Result<()> {
        for inst_type in &self.config.instrument_types {
            let ws = self.public_ws()?.clone();
            let inst_type = *inst_type;
            self.spawn_ws(
                async move {
                    ws.subscribe_instruments(inst_type)
                        .await
                        .context("instruments subscription")?;
                    Ok(())
                },
                "subscribe_instruments",
            );
        }

        Ok(())
    }

    fn subscribe_instrument(&mut self, cmd: SubscribeInstrument) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.subscribe_instrument_channel(instrument_id)
        })
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            anyhow::ensure!(
                cmd.book_type == BookType::L2_MBP,
                "OKX only supports L2_MBP order books"
            );
            let channel = self.book_channel(instrument_id, cmd.depth, cmd.params.as_ref());
            let was_subscribed = self.book_deltas.contains(&instrument_id);
            self.book_deltas.insert(instrument_id);

            if let Err(e) = self.subscribe_book_channel(instrument_id, channel) {
                if !was_subscribed {
                    self.book_deltas.remove(&instrument_id);
                }

                return Err(e);
            }

            Ok(())
        })
    }

    fn subscribe_book_depth(&mut self, cmd: SubscribeBookDepth) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            anyhow::ensure!(
                cmd.book_type == BookType::L2_MBP,
                "OKX only supports L2_MBP order books"
            );
            let depth = cmd
                .depth
                .map_or(BOOK_SNAPSHOT_DEPTH, std::num::NonZero::get);
            anyhow::ensure!(
                depth <= BOOK_SNAPSHOT_DEPTH,
                "OKX depth snapshots support at most {BOOK_SNAPSHOT_DEPTH} levels"
            );
            anyhow::ensure!(
                !cmd.params
                    .as_ref()
                    .and_then(|params| params.get_bool("rpi"))
                    .unwrap_or(false),
                "OKX native depth snapshots do not support RPI"
            );

            if let Some(active) = self.book_depths.get_cloned(&instrument_id) {
                anyhow::ensure!(
                    active == depth,
                    "Conflicting OKX snapshot depth for {instrument_id}"
                );
                return Ok(());
            }

            if self.http_client.is_spread(instrument_id) {
                self.book_depths.insert(instrument_id, depth);
                if let Err(e) =
                    self.subscribe_book_channel(instrument_id, OKXBookChannel::SprdBooks5)
                {
                    self.book_depths.remove(&instrument_id);
                    return Err(e);
                }
            } else {
                let ws = self.public_ws()?.clone();
                self.book_depths.insert(instrument_id, depth);
                self.spawn_ws(
                    async move {
                        ws.subscribe_book_depth5(instrument_id)
                            .await
                            .context("book depth subscription")
                    },
                    "book depth subscription",
                );
            }

            Ok(())
        })
    }

    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.queue_quote_subscription(instrument_id, true)
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if self.http_client.is_spread(instrument_id) {
                let ws = self.business_ws()?.clone();
                self.spawn_ws(
                    async move {
                        ws.subscribe_spread_trades(instrument_id)
                            .await
                            .context("spread trades subscription")
                    },
                    "spread trade subscription",
                );

                return Ok(());
            }

            let ws = self.public_ws()?.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_trades(instrument_id, false)
                        .await
                        .context("trades subscription")
                },
                "trade subscription",
            );

            Ok(())
        })
    }

    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.public_ws()?.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_mark_prices(instrument_id)
                        .await
                        .context("mark price subscription")
                },
                "mark price subscription",
            );

            Ok(())
        })
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.public_ws()?.clone();
            let symbol = instrument_id.symbol.inner();

            let (base, quote) = parse_base_quote_from_symbol(symbol.as_str())?;
            let base_pair = Ustr::from(&format!("{base}-{quote}"));
            self.index_ticker_map.rcu(|m| {
                m.entry(base_pair).or_default().insert(symbol);
            });

            self.spawn_ws(
                async move {
                    ws.subscribe_index_prices(instrument_id)
                        .await
                        .context("index price subscription")
                },
                "index price subscription",
            );

            Ok(())
        })
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            bar_spec_as_okx_channel(bar_type.spec())?;

            let ws = self.business_ws()?.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_bars(bar_type)
                        .await
                        .context("bars subscription")
                },
                "bar subscription",
            );

            Ok(())
        })
    }

    fn subscribe_funding_rates(&mut self, cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.public_ws()?.clone();
            self.spawn_ws(
                async move {
                    ws.subscribe_funding_rates(instrument_id)
                        .await
                        .context("funding rate subscription")
                },
                "funding rate subscription",
            );

            Ok(())
        })
    }

    fn subscribe_option_greeks(&mut self, cmd: SubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            let conventions = parse_greeks_conventions_from_params(cmd.params.as_ref());
            self.option_greeks_subs.insert(instrument_id, conventions);

            let family = extract_inst_family(instrument_id.symbol.inner().as_str())?;

            let is_first = {
                let mut family_subs = self.option_summary_family_subs.lock();
                let count = family_subs.entry(family).or_default();
                *count += 1;
                *count == 1
            };

            if is_first {
                let ws = self.public_ws()?.clone();
                let family_subs = self.option_summary_family_subs.clone();
                self.spawn_ws(
                    async move {
                        let result = ws
                            .subscribe_option_summary(family)
                            .await
                            .context("opt-summary subscription");

                        if result.is_err() {
                            // Roll back the refcount so a retry can re-arm the subscribe;
                            // otherwise the family wedges and Greeks stay dark.
                            let mut subs = family_subs.lock();
                            if let Some(count) = subs.get_mut(&family) {
                                *count = count.saturating_sub(1);

                                if *count == 0 {
                                    subs.remove(&family);
                                }
                            }
                        }

                        result
                    },
                    "option greeks subscription",
                );
            }

            Ok(())
        })
    }

    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.subscribe_instrument_channel(instrument_id)
        })
    }

    fn unsubscribe_instrument(&mut self, cmd: &UnsubscribeInstrument) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.public_ws()?.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_instrument(instrument_id)
                        .await
                        .context("instrument unsubscribe")?;
                    Ok(())
                },
                "unsubscribe_instrument",
            );

            Ok(())
        })
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if !self.book_deltas.contains(&instrument_id) {
                return Ok(());
            }

            if !self.http_client.is_spread(instrument_id)
                || !self.book_depths.contains_key(&instrument_id)
            {
                self.unsubscribe_book_channel(instrument_id)?;
            }

            self.book_deltas.remove(&instrument_id);
            Ok(())
        })
    }

    fn unsubscribe_book_depth(&mut self, cmd: &UnsubscribeBookDepth) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if !self.book_depths.contains_key(&instrument_id) {
                return Ok(());
            }

            if self.http_client.is_spread(instrument_id) {
                if !self.book_deltas.contains(&instrument_id) {
                    self.unsubscribe_book_channel(instrument_id)?;
                }
            } else {
                let ws = self.public_ws()?.clone();
                self.spawn_ws(
                    async move {
                        ws.unsubscribe_book_depth5(instrument_id)
                            .await
                            .context("book depth unsubscribe")
                    },
                    "book depth unsubscribe",
                );
            }

            self.book_depths.remove(&instrument_id);
            Ok(())
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.queue_quote_subscription(instrument_id, false)
        })
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if self.http_client.is_spread(instrument_id) {
                let ws = self.business_ws()?.clone();
                self.spawn_ws(
                    async move {
                        ws.unsubscribe_spread_trades(instrument_id)
                            .await
                            .context("spread trades unsubscribe")
                    },
                    "spread trade unsubscribe",
                );

                return Ok(());
            }

            let ws = self.public_ws()?.clone();
            self.spawn_ws(
                async move {
                    // Match the public trades channel selected on subscribe
                    ws.unsubscribe_trades(instrument_id, false)
                        .await
                        .context("trades unsubscribe")
                },
                "trade unsubscribe",
            );

            Ok(())
        })
    }

    fn unsubscribe_mark_prices(&mut self, cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.public_ws()?.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_mark_prices(instrument_id)
                        .await
                        .context("mark price unsubscribe")
                },
                "mark price unsubscribe",
            );

            Ok(())
        })
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.public_ws()?.clone();
            let symbol = instrument_id.symbol.inner();

            // The OKX index-tickers channel is keyed by base pair, so multiple
            // instruments on the same pair share one subscription. Per-base-pair
            // refcounting lives on the WS client, so we always forward the
            // unsubscribe and let the WS layer fire the venue request only when
            // it knows the last subscriber dropped. Local routing in
            // `index_ticker_map` is still maintained for downstream emit fan-out.
            if let Ok((base, quote)) = parse_base_quote_from_symbol(symbol.as_str()) {
                let base_pair = Ustr::from(&format!("{base}-{quote}"));
                self.index_ticker_map.rcu(|m| {
                    if let Some(set) = m.get_mut(&base_pair) {
                        set.remove(&symbol);

                        if set.is_empty() {
                            m.remove(&base_pair);
                        }
                    }
                });
            }

            self.spawn_ws(
                async move {
                    ws.unsubscribe_index_prices(instrument_id)
                        .await
                        .context("index price unsubscribe")
                },
                "index price unsubscribe",
            );

            Ok(())
        })
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            bar_spec_as_okx_channel(bar_type.spec())?;

            let ws = self.business_ws()?.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_bars(bar_type)
                        .await
                        .context("bars unsubscribe")
                },
                "bar unsubscribe",
            );

            Ok(())
        })
    }

    fn unsubscribe_funding_rates(&mut self, cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.public_ws()?.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_funding_rates(instrument_id)
                        .await
                        .context("funding rate unsubscribe")
                },
                "funding rate unsubscribe",
            );

            Ok(())
        })
    }

    fn unsubscribe_option_greeks(&mut self, cmd: &UnsubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.option_greeks_subs.remove(&instrument_id);

            let family = extract_inst_family(instrument_id.symbol.inner().as_str())?;

            let should_unsubscribe = {
                let mut family_subs = self.option_summary_family_subs.lock();
                if let Some(count) = family_subs.get_mut(&family) {
                    *count = count.saturating_sub(1);

                    if *count == 0 {
                        family_subs.remove(&family);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };

            if should_unsubscribe {
                let ws = self.public_ws()?.clone();
                self.spawn_ws(
                    async move {
                        ws.unsubscribe_option_summary(family)
                            .await
                            .context("opt-summary unsubscription")
                    },
                    "option greeks unsubscription",
                );
            }

            Ok(())
        })
    }

    fn unsubscribe_instrument_status(
        &mut self,
        cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let ws = self.public_ws()?.clone();
            self.spawn_ws(
                async move {
                    ws.unsubscribe_instrument(instrument_id)
                        .await
                        .context("instrument status unsubscription")
                },
                "instrument status unsubscription",
            );

            Ok(())
        })
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        let tasks = self.command_tasks.spawner()?;
        let http = self.http_client.clone();
        let instruments_cache = self.instruments_by_symbol.clone();
        let update_lock = self.instrument_update_lock.clone();
        let ws_public = self.ws_public.clone();
        let ws_business = self.ws_business.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let venue = self.venue();
        let start = datetime_to_unix_nanos(request.start);
        let end = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let instrument_types = configured_instrument_types(&self.config).to_vec();
        let contract_types = self.config.contract_types.clone();
        let instrument_families = self.config.instrument_families.clone();
        let load_spreads = self.config.load_spreads;
        let params = request.params;
        let clock = self.clock;

        RequestCompletion::spawn(
            &tasks,
            self.data_sender.clone(),
            request_id,
            "instrument request",
            |cancel, completion| async move {
                let mut instruments = Vec::new();
                let mut failures = Vec::new();
                let mut metadata = Vec::new();

                let in_scope = |instrument: &InstrumentAny| {
                    contract_filter_with_config_types(contract_types.as_ref(), instrument)
                };

                let fetch = async {
                    for inst_type in instrument_types {
                        let Some(families) =
                            resolve_instrument_families(&instrument_families, inst_type)
                        else {
                            continue;
                        };

                        let unfiltered = families.is_empty().then_some(None);
                        for family in families.into_iter().map(Some).chain(unfiltered) {
                            let ts_init = clock.get_time_ns();

                            let result = http
                                .fetch_instrument_batches(inst_type, family.clone(), |rows| {
                                    let parse_failures = parse_instrument_batch(
                                        &rows,
                                        ts_init,
                                        |row, instrument| {
                                            if !in_scope(&instrument) {
                                                return;
                                            }

                                            instruments.push(instrument);

                                            if publish {
                                                let entry = InstrumentMetadata::new(row, ts_init);
                                                metadata.extend(entry);
                                            }
                                        },
                                    );

                                    failures.extend(parse_failures);
                                })
                                .await;

                            if let Err(e) = result {
                                let scope = family.map_or_else(
                                    || format!("{inst_type:?}"),
                                    |family| format!("{inst_type:?} family {family}"),
                                );
                                failures.push(format!(
                                    "Failed to fetch instruments for {scope}: {e:#}"
                                ));
                            }
                        }
                    }

                    if load_spreads {
                        match http
                            .request_spread_instruments_with_parse_failures(GetSpreadsParams {
                                state: Some("live".to_string()),
                                ..Default::default()
                            })
                            .await
                        {
                            Ok((definitions, parse_failures)) => {
                                let definitions = definitions.into_iter().filter(in_scope);
                                instruments.extend(definitions);
                                failures.extend(parse_failures);
                            }
                            Err(e) => {
                                failures
                                    .push(format!("Failed to fetch OKX spread instruments: {e:#}"));
                            }
                        }
                    }
                };

                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {}
                    () = fetch => {}
                }

                let _update_guard = update_lock.lock();
                let cancelled = cancel.is_cancelled();

                // The engine applies unbounded failure payloads to its live cache
                if cancelled && ((start.is_none() && end.is_none()) || instruments.is_empty()) {
                    let event = completion.cancelled(None, &failures);
                    completion.complete(event);
                    return;
                }

                if publish {
                    apply_instrument_response(
                        &mut instruments,
                        metadata,
                        &instruments_cache,
                        &http,
                        ws_public.as_ref(),
                        ws_business.as_ref(),
                        &completion.sender,
                    );
                }

                let response = DataResponse::Instruments(InstrumentsResponse::new(
                    request_id,
                    client_id,
                    venue,
                    instruments,
                    start,
                    end,
                    clock.get_time_ns(),
                    params,
                ));

                let event = if cancelled {
                    completion.cancelled(Some(response), &failures)
                } else if failures.is_empty() {
                    completed_response(response)
                } else {
                    completion.failure(failures.join("; "), Some(response))
                };

                completion.complete(event);
            },
        )
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;
        let tasks = self.command_tasks.spawner()?;
        let http = self.http_client.clone();
        let instruments = self.instruments_by_symbol.clone();
        let update_lock = self.instrument_update_lock.clone();
        let ws_public = self.ws_public.clone();
        let ws_business = self.ws_business.clone();
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let start = datetime_to_unix_nanos(request.start);
        let end = datetime_to_unix_nanos(request.end);
        let publish = request.start.is_none() && request.end.is_none();
        let inst_type = configured_instrument_type(&self.config, instrument_id.symbol.as_str());
        let instrument_types = configured_instrument_types(&self.config).to_vec();
        let contract_types = self.config.contract_types.clone();
        let instrument_families = self.config.instrument_families.clone();
        let load_spreads = self.config.load_spreads;
        let params = request.params;
        let clock = self.clock;

        RequestCompletion::spawn(
            &tasks,
            self.data_sender.clone(),
            request_id,
            "instrument request",
            |cancel, completion| async move {
                let mut metadata = None;

                let fetch = http.fetch_instrument(
                    instrument_id,
                    Some(inst_type),
                    instrument_families.as_deref(),
                    |ts_init, row| {
                        if publish {
                            metadata = InstrumentMetadata::new(row, ts_init);
                        }
                    },
                );

                let fetched = tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    result = fetch => Some(result.context("fetch instrument from API")),
                };

                let _update_guard = update_lock.lock();

                let Some(fetched) = fetched.filter(|_| !cancel.is_cancelled()) else {
                    let event = completion.cancelled(None, &[]);
                    completion.complete(event);
                    return;
                };

                let result = fetched.and_then(|mut instrument| {
                    validate_requested_instrument(
                        instrument_id,
                        &instrument,
                        inst_type,
                        &instrument_types,
                        contract_types.as_ref(),
                        load_spreads,
                    )?;

                    merge_requested_event_series(
                        &mut instrument,
                        &instruments,
                        instrument_families.as_deref(),
                    );

                    if publish {
                        apply_instrument_response(
                            std::slice::from_mut(&mut instrument),
                            metadata,
                            &instruments,
                            &http,
                            ws_public.as_ref(),
                            ws_business.as_ref(),
                            &completion.sender,
                        );
                    }

                    Ok(DataResponse::Instrument(Box::new(InstrumentResponse::new(
                        request_id,
                        client_id,
                        instrument.id(),
                        instrument,
                        start,
                        end,
                        clock.get_time_ns(),
                        params,
                    ))))
                });

                let event = match result {
                    Ok(response) => completed_response(response),
                    Err(e) => {
                        if e.downcast_ref::<OKXInstrumentDefinitionError>().is_some() {
                            log::warn!("Instrument request skipped: {e:?}");
                        } else {
                            log::error!("Instrument request failed: {e:?}");
                        }

                        completion.failure(format!("{e:#}"), None)
                    }
                };

                completion.complete(event);
            },
        )
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        let instrument_id = request.single_instrument_id()?;

        let http = self.http_client.clone();
        let depth = request.depth.map(|n| n.get() as u32);
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let rpi = params
            .as_ref()
            .and_then(|params| params.get_bool("rpi"))
            .unwrap_or(false);
        let clock = self.clock;

        self.spawn_request(request_id, "book snapshot request", async move {
            let book = if rpi {
                http.request_rpi_book_snapshot(instrument_id, depth).await
            } else {
                http.request_book_snapshot(instrument_id, depth).await
            }
            .context("failed to request book snapshot from OKX")?;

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
            Ok(response)
        })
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

        self.spawn_history_request(
            request_id,
            "trades request",
            limit,
            move |history| {
                Box::pin(async move {
                    http.collect_trades(instrument_id, start, end, limit, history)
                        .await
                        .context("failed to request trades from OKX")
                })
            },
            move |trades| {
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
            },
        )
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        let bar_type = request.single_bar_type()?;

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

        self.spawn_history_request(
            request_id,
            "bars request",
            limit,
            move |history| {
                Box::pin(async move {
                    http.collect_bars(bar_type, start, end, limit, history)
                        .await
                        .context("failed to request bars from OKX")
                })
            },
            move |bars| {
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

        self.spawn_history_request(
            request_id,
            "funding rates request",
            limit,
            move |history| {
                Box::pin(async move {
                    http.collect_funding_rates(instrument_id, start, end, limit, history)
                        .await
                        .context("failed to request funding rates from OKX")
                })
            },
            move |funding_rates| {
                DataResponse::FundingRates(FundingRatesResponse::new(
                    request_id,
                    client_id,
                    instrument_id,
                    funding_rates,
                    start_nanos,
                    end_nanos,
                    clock.get_time_ns(),
                    params,
                ))
            },
        )
    }

    fn request_option_chain_reference_price(
        &self,
        request: RequestOptionChainReferencePrice,
    ) -> anyhow::Result<()> {
        let http = self.http_client.clone();
        let series_id = request.series_id;
        let instrument_id = request.instrument_id;
        let request_id = request.request_id;
        let client_id = request.client_id.unwrap_or(self.client_id);
        let params = request.params;
        let clock = self.clock;

        self.spawn_request(
            request_id,
            "option-chain reference price request",
            async move {
                let price = http
                    .request_option_chain_reference_price(instrument_id)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to request OKX option-chain reference price for {series_id}"
                        )
                    })?;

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

                Ok(response)
            },
        )
    }
}

fn validate_requested_instrument(
    instrument_id: InstrumentId,
    instrument: &InstrumentAny,
    inst_type: OKXInstrumentType,
    instrument_types: &[OKXInstrumentType],
    contract_types: Option<&Vec<OKXContractType>>,
    load_spreads: bool,
) -> anyhow::Result<()> {
    if instrument.is_spread() {
        anyhow::ensure!(
            load_spreads,
            "Instrument {instrument_id} is a spread but load_spreads is false"
        );
    } else {
        anyhow::ensure!(
            instrument_types.contains(&inst_type),
            "Instrument {instrument_id} type {inst_type:?} not in configured types {instrument_types:?}"
        );
    }

    anyhow::ensure!(
        contract_filter_with_config_types(contract_types, instrument),
        "Instrument {instrument_id} filtered out by contract_types config"
    );
    Ok(())
}

fn merge_requested_event_series(
    instrument: &mut InstrumentAny,
    instruments: &AtomicMap<Ustr, InstrumentAny>,
    instrument_families: Option<&[String]>,
) {
    if instrument_families.is_none_or(<[String]>::is_empty)
        && matches!(instrument, InstrumentAny::BinaryOption(option) if option.description.is_none())
        && let Some(cached) = instruments.load().get(&instrument.raw_symbol().inner())
    {
        merge_event_series_definition(instrument, cached);
    }
}

/// Resolves the set of [`OKXGreeksType`] conventions for an option greeks subscription.
///
/// Reads the `greeks_convention` key from `params`, accepting either a single
/// [`GreeksConvention`] string (e.g. `"BLACK_SCHOLES"` or `"PRICE_ADJUSTED"`) or a
/// JSON array of such strings. Unrecognized entries log a warning and are skipped.
/// Returns the default set `{Bs, Pa}` when the key is absent, unparsable, or
/// yields no valid entries so every subscription defaults to both conventions.
pub(crate) fn parse_greeks_conventions_from_params(
    params: Option<&Params>,
) -> AHashSet<OKXGreeksType> {
    let default_set: AHashSet<OKXGreeksType> =
        [OKXGreeksType::Bs, OKXGreeksType::Pa].into_iter().collect();

    let Some(value) = params.and_then(|p| p.get("greeks_convention")) else {
        return default_set;
    };

    let mut out = AHashSet::new();
    match value {
        serde_json::Value::String(s) => push_convention_str(&mut out, s),
        serde_json::Value::Array(items) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    push_convention_str(&mut out, s);
                } else {
                    log::warn!("Ignoring non-string greeks_convention entry {item:?}");
                }
            }
        }
        other => {
            log::warn!(
                "Unsupported greeks_convention value {other:?}, defaulting to both conventions"
            );
        }
    }

    if out.is_empty() { default_set } else { out }
}

fn push_convention_str(out: &mut AHashSet<OKXGreeksType>, raw: &str) {
    match raw.parse::<GreeksConvention>() {
        Ok(convention) => {
            out.insert(convention.into());
        }
        Err(_) => log::warn!("Unrecognized greeks_convention {raw:?}, skipping"),
    }
}

#[cfg(test)]
#[path = "../benches/market_data/mod.rs"]
mod market_data_tests;

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, net::SocketAddr, sync::Arc};

    use axum::{Router, extract::Query, response::Json, routing::get};
    use futures_util::SinkExt;
    use nautilus_common::{
        config::ConfigError,
        live::runner::replace_data_event_sender,
        logging::logger::LoggerConfig,
        msgbus::{
            self, InstrumentSubscription, TypedHandler, switchboard::get_instruments_pattern,
        },
        testing::wait_until_async,
    };
    use nautilus_core::UUID4;
    use nautilus_live::{
        book::recovery::BookRecoveryOutcome,
        node::{LiveNode, config::LiveNodeConfig},
        runner::AsyncRunner,
    };
    use nautilus_model::{
        data::OrderBookDelta,
        enums::{BookAction, OrderSide, RecordFlag},
        identifiers::Symbol,
        instruments::{
            CryptoFuture, CurrencyPair,
            stubs::{crypto_future_btcusdt, currency_pair_btcusdt},
        },
        types::{Price, Quantity},
    };
    use nautilus_network::websocket::TransportBackend;
    use rstest::rstest;
    use serde_json::{Value, json};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    use super::*;
    use crate::{
        book::{BookSequenceOutcome, BookSyncSignal, BookSyncSignalKind},
        common::{
            consts::OKX_CLIENT_ID,
            enums::{OKXContractType, OKXEnvironment},
            models::OKXInstrument,
            testing::{LIVE_NODE_LOCK, load_test_json},
        },
        websocket::{client::ws_channel_for_book, enums::OKXWsChannel, messages::OKXWsFrame},
    };

    #[rstest]
    #[case(None, None)]
    #[case(Some(OKXVipLevel::Vip4), Some("vip-key"))]
    fn vip_public_socket_receives_credentials(
        #[case] vip_level: Option<OKXVipLevel>,
        #[case] expected_key: Option<&str>,
    ) {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = OKXDataClientConfig {
            api_key: Some("vip-key".into()),
            api_secret: Some("vip-secret".into()),
            api_passphrase: Some("vip-passphrase".into()),
            vip_level,
            ..Default::default()
        };

        let client = OKXDataClient::new(*OKX_CLIENT_ID, config).unwrap();
        assert_eq!(client.public_ws().unwrap().api_key(), expected_key);
        assert_eq!(client.business_ws().unwrap().api_key(), None);
    }

    #[rstest]
    fn vip_public_socket_rejects_empty_credentials() {
        let config = OKXDataClientConfig {
            api_key: Some(" ".into()),
            api_secret: Some("vip-secret".into()),
            api_passphrase: Some("vip-passphrase".into()),
            vip_level: Some(OKXVipLevel::Vip4),
            ..Default::default()
        };

        assert_eq!(
            config.validate(),
            Err(ConfigError::dependency(
                "vip_level",
                "api_key, api_secret, api_passphrase",
                "VIP book channels require authentication"
            ))
        );
    }

    #[rstest]
    #[case("BTC-USD_UM_XPERP-310404.OKX")]
    #[case("BTC-USD_UM-261030.OKX")]
    fn usd_margined_futures_use_regular_book_channel(
        mut crypto_future_btcusdt: CryptoFuture,
        #[case] instrument_id: &str,
        #[values(false, true)] cached: bool,
    ) {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let client = OKXDataClient::new(*OKX_CLIENT_ID, OKXDataClientConfig::default()).unwrap();
        let instrument_id = InstrumentId::from(instrument_id);
        crypto_future_btcusdt.id = instrument_id;
        crypto_future_btcusdt.raw_symbol = instrument_id.symbol;

        if cached {
            client
                .http_client
                .cache_instrument(InstrumentAny::CryptoFuture(crypto_future_btcusdt));
        }

        assert_eq!(
            client.book_channel(instrument_id, None, None),
            OKXBookChannel::Book
        );
    }

    #[rstest]
    #[case(1, false)]
    #[case(5, false)]
    #[case(1, true)]
    #[case(5, true)]
    fn native_depth_replaces_snapshots_and_ignores_unsubscribed_data(
        currency_pair_btcusdt: CurrencyPair,
        #[case] limit: usize,
        #[case] spread: bool,
    ) {
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt);
        let id = instrument.id();
        let frame: OKXWsFrame =
            serde_json::from_str(&load_test_json("ws_books_snapshot.json")).unwrap();

        let OKXWsFrame::BookData { mut data, .. } = frame else {
            panic!("expected book data");
        };

        if spread {
            for message in &mut data {
                for level in message.bids.iter_mut().chain(&mut message.asks) {
                    level.liquidated_orders_count = level.orders_count.clone();
                    level.orders_count = String::new();
                }
            }
        }

        let subscriptions = AtomicMap::new();
        subscriptions.insert(id, limit);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        OKXDataClient::send_book_depth(
            &mut data,
            &instrument,
            &subscriptions,
            &sender,
            UnixNanos::from(103),
            spread,
        );

        let DataEvent::Data(Data::BookDepth(initial)) = receiver.try_recv().unwrap() else {
            panic!("expected depth");
        };

        assert_eq!(initial.instrument_id, id);
        assert_eq!(initial.sequence, 123_456);
        assert_eq!(initial.ts_event, UnixNanos::from(1_597_026_383_085_000_000));
        assert_eq!(initial.ts_init, UnixNanos::from(103));
        assert_eq!(initial.bids.len(), limit);
        assert_eq!(initial.asks.len(), limit);
        assert_eq!(initial.bid_counts.as_slice(), &[12, 1, 1, 1, 1][..limit]);
        assert_eq!(initial.ask_counts.as_slice(), &[13, 2, 1, 1, 1][..limit]);

        if spread {
            data[0].bids[0].liquidated_orders_count = "invalid".to_string();
        } else {
            data[0].bids[0].orders_count = "invalid".to_string();
        }

        OKXDataClient::send_book_depth(
            &mut data,
            &instrument,
            &subscriptions,
            &sender,
            UnixNanos::from(107),
            spread,
        );
        assert!(receiver.try_recv().is_err());
        data[0].bids.clear();
        data[0].asks.clear();
        data[0].seq_id = 17;
        OKXDataClient::send_book_depth(
            &mut data,
            &instrument,
            &subscriptions,
            &sender,
            UnixNanos::from(109),
            spread,
        );

        let DataEvent::Data(Data::BookDepth(empty)) = receiver.try_recv().unwrap() else {
            panic!("expected empty depth");
        };

        assert!(empty.bids.is_empty());
        assert!(empty.asks.is_empty());
        assert!(empty.bid_counts.is_empty());
        assert!(empty.ask_counts.is_empty());
        assert_eq!(empty.sequence, 17);
        assert_eq!(empty.ts_init, UnixNanos::from(109));
        subscriptions.remove(&id);
        OKXDataClient::send_book_depth(
            &mut data,
            &instrument,
            &subscriptions,
            &sender,
            UnixNanos::from(113),
            spread,
        );
        assert!(receiver.try_recv().is_err());
    }

    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    #[derive(Clone, Copy)]
    enum DataTaskBoundary {
        Reset,
        Dispose,
        RepeatedStop,
    }

    fn both() -> AHashSet<OKXGreeksType> {
        [OKXGreeksType::Bs, OKXGreeksType::Pa].into_iter().collect()
    }

    fn only(greeks_type: OKXGreeksType) -> AHashSet<OKXGreeksType> {
        [greeks_type].into_iter().collect()
    }

    #[rstest]
    fn dispatch_parsed_data_emits_instrument_status() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments_by_symbol = Arc::new(AtomicMap::new());

        let status = InstrumentStatus::new(
            InstrumentId::from("USDG-SGD.OKX"),
            MarketStatusAction::Trading,
            UnixNanos::from(1_u64),
            UnixNanos::from(2_u64),
            None,
            None,
            Some(true),
            None,
            None,
        );

        dispatch_parsed_data(
            NautilusWsMessage::InstrumentStatus(status),
            &sender.into(),
            &instruments_by_symbol,
        );

        match receiver.try_recv().expect("instrument status event") {
            DataEvent::Data(Data::InstrumentStatus(received)) => assert_eq!(received, status),
            other => panic!("Expected DataEvent::Data(Data::InstrumentStatus(...)), was {other:?}"),
        }

        assert!(instruments_by_symbol.load().is_empty());
    }

    #[rstest]
    #[case::sent_permanent(false, "60018")]
    #[case::unsent_permanent(true, "60018")]
    #[case::sent_transient(false, "60014")]
    #[case::unsent_transient(true, "60014")]
    fn rejected_book_subscription_preserves_channel_and_sync_state(
        #[case] sending: bool,
        #[case] code: &str,
    ) {
        let instrument_id = InstrumentId::from("OMI-USD.OKX");
        let mut pair = currency_pair_btcusdt();
        pair.id = instrument_id;
        pair.raw_symbol = Symbol::from("OMI-USD");
        let instrument = InstrumentAny::CurrencyPair(pair);

        let instruments_by_symbol = Arc::new(AtomicMap::new());
        instruments_by_symbol.insert(Ustr::from("OMI-USD"), instrument);
        let book_channels = Arc::new(AtomicMap::new());
        book_channels.insert(instrument_id, OKXBookChannel::Book);
        let book_sync = BookSyncTracker::default();
        let subscribed_at = Instant::now()
            .checked_sub(Duration::from_secs(6))
            .expect("subscription timestamp");
        let gate = SnapshotGate::default();
        if sending {
            gate.lock().close();
        }

        let cancel = book_sync.record_subscription(instrument_id, subscribed_at, gate.clone());
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let http = offline_http_client();
        let update_lock = parking_lot::Mutex::default();
        let mut quote_cache = QuoteCache::new();
        let mut funding_cache: AHashMap<Ustr, (Ustr, u64)> = AHashMap::new();
        let index_ticker_map = Arc::new(AtomicMap::new());
        let option_greeks_subs = Arc::new(AtomicMap::new());
        let task_group = TaskGroup::new();
        let tasks = task_group.spawner().expect("task spawner");

        OKXDataClient::handle_ws_message(
            OKXWsMessage::SubscriptionFailed {
                channel: OKXWsChannel::Books,
                inst_id: Some(Ustr::from("OMI-USD")),
                code: code.to_string(),
                msg: "Channel does not exist".to_string(),
            },
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &OKXDataClientConfig::default(),
            &update_lock,
            &book_channels,
            &book_sync,
            &AtomicMap::new(),
            &AtomicSet::new(),
            None,
            None,
            &mut quote_cache,
            &mut funding_cache,
            &index_ticker_map,
            &option_greeks_subs,
            BookChannelScope::Public,
            Duration::ZERO,
            &tasks,
            get_atomic_clock_realtime(),
        );

        assert_eq!(
            book_channels.load().get(&instrument_id),
            Some(&OKXBookChannel::Book),
            "rejected subscription must preserve the channel selected for reconnect"
        );
        assert_eq!(
            book_sync
                .stale_books(Duration::from_secs(5), Instant::now())
                .len(),
            1,
            "rejected subscription must keep book synchronization state for recovery"
        );
        assert!(
            !cancel.is_cancelled(),
            "the initial snapshot wait keeps ownership until its deadline starts recovery"
        );
        gate.open();
        assert_eq!(
            book_sync.validate_sequence(instrument_id, true, &[(Some(-1), 42)], Instant::now()),
            BookSequenceOutcome::Accept,
            "a rejected subscription never suppresses a later snapshot"
        );
    }

    #[rstest]
    fn reconnect_clears_quote_and_funding_caches() {
        let instrument_id = InstrumentId::from("OMI-USD.OKX");
        let mut pair = currency_pair_btcusdt();
        pair.id = instrument_id;
        pair.raw_symbol = Symbol::from("OMI-USD");
        let instrument = InstrumentAny::CurrencyPair(pair);

        let instruments_by_symbol = Arc::new(AtomicMap::new());
        instruments_by_symbol.insert(Ustr::from("OMI-USD"), instrument);
        let book_channels = Arc::new(AtomicMap::new());
        let book_sync = BookSyncTracker::default();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let http = offline_http_client();
        let update_lock = parking_lot::Mutex::default();
        let mut quote_cache = QuoteCache::new();
        quote_cache
            .process(
                instrument_id,
                Some(Price::from("1.0")),
                Some(Price::from("1.1")),
                Some(Quantity::from("1")),
                Some(Quantity::from("2")),
                UnixNanos::from(1),
                UnixNanos::from(2),
            )
            .expect("seed quote cache");
        let mut funding_cache =
            AHashMap::from([(Ustr::from("OMI-USD"), (Ustr::from("0.0001"), 1))]);
        let index_ticker_map = Arc::new(AtomicMap::new());
        let option_greeks_subs = Arc::new(AtomicMap::new());
        let task_group = TaskGroup::new();
        let tasks = task_group.spawner().expect("task spawner");

        OKXDataClient::handle_ws_message(
            OKXWsMessage::Reconnected,
            &sender.clone().into(),
            &instruments_by_symbol,
            &http,
            &OKXDataClientConfig::default(),
            &update_lock,
            &book_channels,
            &book_sync,
            &AtomicMap::new(),
            &AtomicSet::new(),
            None,
            None,
            &mut quote_cache,
            &mut funding_cache,
            &index_ticker_map,
            &option_greeks_subs,
            BookChannelScope::Public,
            Duration::ZERO,
            &tasks,
            get_atomic_clock_realtime(),
        );

        assert!(
            quote_cache.is_empty(),
            "reconnect must drop quotes from the previous generation"
        );
        assert!(
            funding_cache.is_empty(),
            "reconnect must drop funding rates from the previous generation"
        );

        OKXDataClient::handle_ws_message(
            OKXWsMessage::ChannelData {
                channel: OKXWsChannel::BboTbt,
                inst_id: Some(Ustr::from("OMI-USD")),
                data: json!([{
                    "asks": [{
                        "price": "1.2",
                        "size": "3",
                        "liquidated_orders_count": "0",
                        "orders_count": "1"
                    }],
                    "bids": [],
                    "seqId": 1,
                    "ts": "3"
                }]),
            },
            &sender.clone().into(),
            &instruments_by_symbol,
            &http,
            &OKXDataClientConfig::default(),
            &update_lock,
            &book_channels,
            &book_sync,
            &AtomicMap::new(),
            &AtomicSet::new(),
            None,
            None,
            &mut quote_cache,
            &mut funding_cache,
            &index_ticker_map,
            &option_greeks_subs,
            BookChannelScope::Public,
            Duration::ZERO,
            &tasks,
            get_atomic_clock_realtime(),
        );

        assert!(
            receiver.try_recv().is_err(),
            "partial BBO after reconnect must not invent a quote from the previous generation"
        );
        assert!(quote_cache.is_empty());

        OKXDataClient::handle_ws_message(
            OKXWsMessage::ChannelData {
                channel: OKXWsChannel::BboTbt,
                inst_id: Some(Ustr::from("OMI-USD")),
                data: json!([{
                    "asks": [{
                        "price": "1.2",
                        "size": "3",
                        "liquidated_orders_count": "0",
                        "orders_count": "1"
                    }],
                    "bids": [{
                        "price": "1.0",
                        "size": "4",
                        "liquidated_orders_count": "0",
                        "orders_count": "1"
                    }],
                    "seqId": 2,
                    "ts": "4"
                }]),
            },
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &OKXDataClientConfig::default(),
            &update_lock,
            &book_channels,
            &book_sync,
            &AtomicMap::new(),
            &AtomicSet::new(),
            None,
            None,
            &mut quote_cache,
            &mut funding_cache,
            &index_ticker_map,
            &option_greeks_subs,
            BookChannelScope::Public,
            Duration::ZERO,
            &tasks,
            get_atomic_clock_realtime(),
        );

        match receiver.try_recv().expect("complete BBO after reconnect") {
            DataEvent::Data(Data::Quote(quote)) => {
                assert_eq!(quote.instrument_id, instrument_id);
                assert_eq!(quote.bid_price, Price::from("1.0"));
                assert_eq!(quote.ask_price, Price::from("1.2"));
                assert_eq!(quote.bid_size, Quantity::from("4"));
                assert_eq!(quote.ask_size, Quantity::from("3"));
            }
            other => panic!("Expected DataEvent::Data(Data::Quote), was {other:?}"),
        }
    }

    #[rstest]
    fn index_ticker_fan_out_emits_subscribed_symbols_in_sorted_order() {
        // Five full symbols sharing one base pair, registered in non-sorted order
        let symbols = [
            "BTC-USDT-SWAP",
            "BTC-USDT-241227",
            "BTC-USDT-240628",
            "BTC-USDT-250328",
            "BTC-USDT-240906",
        ];

        let instruments_by_symbol = Arc::new(AtomicMap::new());

        for symbol in symbols {
            let mut pair = currency_pair_btcusdt();
            let id = format!("{symbol}.OKX");
            pair.id = InstrumentId::from(id.as_str());
            pair.raw_symbol = Symbol::from(symbol);
            instruments_by_symbol.insert(Ustr::from(symbol), InstrumentAny::CurrencyPair(pair));
        }

        let index_ticker_map = Arc::new(AtomicMap::new());
        index_ticker_map.insert(
            Ustr::from("BTC-USDT"),
            AHashSet::from_iter(symbols.iter().map(|symbol| Ustr::from(symbol))),
        );

        let book_channels = Arc::new(AtomicMap::new());
        let book_sync = BookSyncTracker::default();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let http = offline_http_client();
        let update_lock = parking_lot::Mutex::default();
        let mut quote_cache = QuoteCache::new();
        let mut funding_cache = AHashMap::new();
        let option_greeks_subs = Arc::new(AtomicMap::new());
        let task_group = TaskGroup::new();
        let tasks = task_group.spawner().expect("task spawner");

        OKXDataClient::handle_ws_message(
            OKXWsMessage::ChannelData {
                channel: OKXWsChannel::IndexTickers,
                inst_id: Some(Ustr::from("BTC-USDT")),
                data: json!([{
                    "instId": "BTC-USDT",
                    "idxPx": "65000.1",
                    "high24h": "66000.0",
                    "low24h": "64000.0",
                    "open24h": "64500.0",
                    "sodUtc0": "64500.0",
                    "sodUtc8": "64600.0",
                    "ts": "1710000000000"
                }]),
            },
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &OKXDataClientConfig::default(),
            &update_lock,
            &book_channels,
            &book_sync,
            &AtomicMap::new(),
            &AtomicSet::new(),
            None,
            None,
            &mut quote_cache,
            &mut funding_cache,
            &index_ticker_map,
            &option_greeks_subs,
            BookChannelScope::Public,
            Duration::ZERO,
            &tasks,
            get_atomic_clock_realtime(),
        );

        let mut instrument_ids = Vec::new();

        while let Ok(event) = receiver.try_recv() {
            match event {
                DataEvent::Data(Data::IndexPrice(update)) => {
                    instrument_ids.push(update.instrument_id);
                }
                other => panic!("Expected DataEvent::Data(Data::IndexPrice), was {other:?}"),
            }
        }

        assert_eq!(
            instrument_ids,
            [
                "BTC-USDT-240628.OKX",
                "BTC-USDT-240906.OKX",
                "BTC-USDT-241227.OKX",
                "BTC-USDT-250328.OKX",
                "BTC-USDT-SWAP.OKX",
            ]
            .map(InstrumentId::from)
        );
    }

    #[rstest]
    #[case::rpi(OKXBookChannel::Book, OKXBookChannel::BooksRpi)]
    #[case::standard(OKXBookChannel::BooksRpi, OKXBookChannel::Book)]
    #[case::vip_50(OKXBookChannel::BookL2Tbt, OKXBookChannel::Books50L2Tbt)]
    #[case::vip_400(OKXBookChannel::Books50L2Tbt, OKXBookChannel::BookL2Tbt)]
    fn book_switch_discards_previous_channel_after_gate_opens(
        #[case] previous: OKXBookChannel,
        #[case] selected: OKXBookChannel,
    ) {
        let id = InstrumentId::from("OMI-USD.OKX");
        let channels = Arc::new(AtomicMap::new());
        let tracker = BookSyncTracker::default();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let ws_client = OKXWebSocketClient::default();
        let mut handle = book_handler(&channels, &tracker, sender.into(), Some(ws_client));
        let now = Instant::now();
        channels.insert(id, previous);
        let retired = tracker.record_subscription(id, now, SnapshotGate::default());
        channels.remove(&id);
        tracker.remove(id);
        let gate = SnapshotGate::default();
        gate.lock().close();
        channels.insert(id, selected);
        let current = tracker.record_subscription(id, now, gate.clone());
        gate.open();

        let rejection = |channel| OKXWsMessage::SubscriptionFailed {
            channel: ws_channel_for_book(channel),
            inst_id: Some(id.symbol.inner()),
            code: "60014".to_string(),
            msg: "Temporary subscription failure".to_string(),
        };

        handle(book_frame(previous, true, "7"));
        handle(book_frame(previous, false, "8"));
        handle(book_frame(previous, true, "-1"));
        handle(rejection(previous));

        assert!(retired.is_cancelled());
        assert!(!current.is_cancelled());
        assert!(receiver.is_empty());

        handle(book_frame(selected, true, "11"));
        assert!(current.is_cancelled());
        handle(book_frame(previous, false, "12"));
        handle(book_frame(selected, false, "13"));

        for (sequence, size, snapshot) in [(100, "11.000", true), (104, "13.000", false)] {
            let DataEvent::Data(Data::BookDeltas(batch)) = receiver.try_recv().unwrap() else {
                panic!("Expected book deltas");
            };

            let ts_event = UnixNanos::from(1_785_406_442_403_000_000);
            let ts_init = UnixNanos::from(42);

            let flags = if snapshot {
                RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
            } else {
                RecordFlag::F_LAST as u8
            };

            let action = if snapshot {
                BookAction::Add
            } else {
                BookAction::Update
            };

            assert_eq!(batch.instrument_id, id);
            assert_eq!(batch.flags, flags);
            assert_eq!(batch.sequence, sequence);
            assert_eq!(batch.ts_event, ts_event);
            assert_eq!(batch.ts_init, ts_init);
            assert_eq!(batch.deltas.len(), 1 + usize::from(snapshot));

            if snapshot {
                assert_eq!(
                    batch.deltas[0],
                    OrderBookDelta::clear(id, sequence, ts_event, ts_init)
                );
            }

            let delta = batch.deltas.last().unwrap();
            assert_eq!(delta.instrument_id, id);
            assert_eq!(delta.action, action);
            assert_eq!(delta.order.side, Some(OrderSide::Buy));
            assert_eq!(delta.order.price, Price::from("0.0001512"));
            assert_eq!(delta.order.size, Quantity::from(size));
            assert_eq!(delta.order.order_id, 0);
            assert_eq!(delta.flags, flags);
            assert_eq!(delta.sequence, sequence);
            assert_eq!(delta.ts_event, ts_event);
            assert_eq!(delta.ts_init, ts_init);
        }

        assert!(receiver.is_empty());

        let recovery = tracker.claim_recovery(id).unwrap();
        handle(rejection(previous));
        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Pending
        ));
        handle(rejection(selected));
        assert!(matches!(
            &*recovery.outcome.borrow(),
            BookRecoveryOutcome::Rejected(OKXWsError::OkxError { error_code, message })
                if error_code == "60014" && message == "Temporary subscription failure"
        ));

        let pending = tracker.record_subscription(id, now, SnapshotGate::default());
        handle(book_frame(selected, true, "-1"));

        assert!(pending.is_cancelled());
        assert!(receiver.is_empty());
    }

    #[rstest]
    #[case::update(false)]
    #[case::empty_snapshot(true)]
    fn spread_snapshot_wait_requires_snapshot_row(#[case] snapshot: bool) {
        let id = InstrumentId::from("OMI-USD.OKX");
        let channel = OKXBookChannel::SprdBooks5;
        let scope = BookChannelScope::Business;
        let channels = Arc::new(AtomicMap::new());
        channels.insert(id, channel);
        let tracker = BookSyncTracker::default();
        let now = Instant::now();
        let timeout = Duration::from_secs(3);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let ws_client = OKXWebSocketClient::default();
        let mut handle = book_handler(&channels, &tracker, sender.into(), Some(ws_client));

        let wait = tracker.record_subscription(id, now, SnapshotGate::default());
        handle(book_frame(channel, true, "7"));
        assert!(wait.is_cancelled());
        assert!(matches!(
            receiver.try_recv(),
            Ok(DataEvent::Data(Data::BookDeltas(batch))) if batch.sequence == 100
        ));

        tracker.reset_sequences(&channels, scope);
        assert_eq!(
            tracker.seed_pending_snapshots(&channels, scope, timeout, now),
            1
        );
        let mut frame = book_frame(channel, snapshot, "8");
        if snapshot {
            let OKXWsMessage::BookData { data, .. } = &mut frame else {
                unreachable!();
            };

            data.clear();
        }

        handle(frame);

        assert!(receiver.is_empty());
        assert_eq!(
            tracker.take_expired_snapshots(&channels, scope, now + timeout),
            [BookSyncSignal {
                instrument_id: id,
                kind: BookSyncSignalKind::SnapshotMissing
            }]
        );
    }

    fn book_frame(channel: OKXBookChannel, snapshot: bool, size: &str) -> OKXWsMessage {
        let mut frame: Value =
            serde_json::from_str(&load_test_json("ws_books_rpi_snapshot.json")).unwrap();
        frame["arg"]["channel"] = json!(ws_channel_for_book(channel));
        frame["action"] = json!(if snapshot { "snapshot" } else { "update" });
        let data = &mut frame["data"][0];
        data["bids"].as_array_mut().unwrap().truncate(1);
        data["bids"][0][1] = json!(size);
        data["asks"].as_array_mut().unwrap().clear();
        data["seqId"] = json!(if snapshot { 100 } else { 104 });
        data["prevSeqId"] = json!(if snapshot { -1 } else { 100 });

        match serde_json::from_value(frame).unwrap() {
            OKXWsFrame::BookData { arg, action, data } => {
                OKXWsMessage::BookData { arg, action, data }
            }
            OKXWsFrame::RpiBookData { arg, action, data } => {
                OKXWsMessage::RpiBookData { arg, action, data }
            }
            other => panic!("Expected book data, received {other:?}"),
        }
    }

    fn book_handler(
        book_channels: &Arc<AtomicMap<InstrumentId, OKXBookChannel>>,
        book_sync: &BookSyncTracker,
        sender: EventSender<DataEvent>,
        recovery_ws: Option<OKXWebSocketClient>,
    ) -> impl FnMut(OKXWsMessage) {
        let instrument_id = InstrumentId::from("OMI-USD.OKX");
        let mut pair = currency_pair_btcusdt();
        pair.id = instrument_id;
        pair.raw_symbol = Symbol::from("OMI-USD");
        pair.price_precision = 7;
        pair.size_precision = 3;
        pair.price_increment = Price::from("0.0000001");
        pair.size_increment = Quantity::from("0.001");
        let instrument = InstrumentAny::CurrencyPair(pair);

        let instruments_by_symbol = Arc::new(AtomicMap::new());
        instruments_by_symbol.insert(Ustr::from("OMI-USD"), instrument);
        let book_deltas = AtomicSet::new();
        book_deltas.insert(instrument_id);
        let http = offline_http_client();
        let update_lock = parking_lot::Mutex::default();
        let index_ticker_map = Arc::new(AtomicMap::new());
        let option_greeks_subs = Arc::new(AtomicMap::new());
        let task_group = TaskGroup::new();
        let tasks = task_group.spawner().expect("task spawner");
        let mut quote_cache = QuoteCache::new();
        let mut funding_cache = AHashMap::new();

        let clock = AtomicTime::new(false, UnixNanos::from(42));
        task_group.begin_shutdown();

        move |message| {
            OKXDataClient::handle_ws_message(
                message,
                &sender,
                &instruments_by_symbol,
                &http,
                &OKXDataClientConfig::default(),
                &update_lock,
                book_channels,
                book_sync,
                &AtomicMap::new(),
                &book_deltas,
                recovery_ws.as_ref(),
                None,
                &mut quote_cache,
                &mut funding_cache,
                &index_ticker_map,
                &option_greeks_subs,
                BookChannelScope::Public,
                Duration::ZERO,
                &tasks,
                &clock,
            );
        }
    }

    #[rstest]
    fn rpi_missing_recovery_transport_restores_on_next_snapshot() {
        let instrument_id = InstrumentId::from("OMI-USD.OKX");
        let book_channels = Arc::new(AtomicMap::new());
        book_channels.insert(instrument_id, OKXBookChannel::BooksRpi);
        let book_sync = BookSyncTracker::default();
        book_sync.record_subscription(instrument_id, Instant::now(), SnapshotGate::default());
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut handle = book_handler(&book_channels, &book_sync, sender.into(), None);
        let snapshot = rpi_book_message("ws_books_rpi_snapshot.json");
        let update = rpi_book_message("ws_books_rpi_update.json");
        let mut gap = rpi_book_message("ws_books_rpi_update.json");

        let OKXWsMessage::RpiBookData { data, .. } = &mut gap else {
            unreachable!()
        };

        data[0].prev_seq_id -= 1;

        handle(snapshot);
        assert!(matches!(receiver.try_recv(), Ok(DataEvent::Data(_))));
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        handle(gap);
        handle(update);
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        let mut recovered_snapshot = rpi_book_message("ws_books_rpi_snapshot.json");

        let OKXWsMessage::RpiBookData { data, .. } = &mut recovered_snapshot else {
            unreachable!()
        };

        data[0].seq_id = 2_000;
        handle(rpi_book_message("ws_books_rpi_snapshot.json"));
        assert!(matches!(receiver.try_recv(), Ok(DataEvent::Data(_))));
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        handle(OKXWsMessage::Reconnected);
        handle(recovered_snapshot);
        assert!(matches!(receiver.try_recv(), Ok(DataEvent::Data(_))));
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    #[case(None, both())]
    #[case(Some(("other_key", json!("value"))), both())]
    #[case(
        Some(("greeks_convention", json!("BLACK_SCHOLES"))),
        only(OKXGreeksType::Bs)
    )]
    #[case(
        Some(("greeks_convention", json!("PRICE_ADJUSTED"))),
        only(OKXGreeksType::Pa)
    )]
    #[case(
        Some(("greeks_convention", json!("black_scholes"))),
        only(OKXGreeksType::Bs)
    )]
    #[case(
        Some(("greeks_convention", json!("price_adjusted"))),
        only(OKXGreeksType::Pa)
    )]
    #[case(
        Some((
            "greeks_convention",
            json!(["BLACK_SCHOLES", "PRICE_ADJUSTED"])
        )),
        both()
    )]
    #[case(
        Some(("greeks_convention", json!(["PRICE_ADJUSTED"]))),
        only(OKXGreeksType::Pa)
    )]
    #[case(
        Some((
            "greeks_convention",
            json!(["BLACK_SCHOLES", "black_scholes"])
        )),
        only(OKXGreeksType::Bs)
    )]
    #[case(
        Some(("greeks_convention", json!(["BOGUS", "PRICE_ADJUSTED"]))),
        only(OKXGreeksType::Pa)
    )]
    #[case(Some(("greeks_convention", json!(["BOGUS"]))), both())]
    #[case(Some(("greeks_convention", json!(1))), both())]
    #[case(Some(("greeks_convention", json!(null))), both())]
    #[case(Some(("greeks_convention", json!(true))), both())]
    #[case(Some(("greeks_convention", json!({"nested": "object"}))), both())]
    #[case(Some(("greeks_convention", json!("BOGUS"))), both())]
    fn parse_conventions(
        #[case] entry: Option<(&str, Value)>,
        #[case] expected: AHashSet<OKXGreeksType>,
    ) {
        let params = entry.map(|(key, value)| Params::new([(key.to_string(), value)].into()));
        let result = parse_greeks_conventions_from_params(params.as_ref());
        assert_eq!(result, expected);
    }

    fn rpi_book_message(filename: &str) -> OKXWsMessage {
        let frame: OKXWsFrame = serde_json::from_str(&load_test_json(filename)).unwrap();

        let OKXWsFrame::RpiBookData { arg, action, data } = frame else {
            panic!("expected RPI book data");
        };

        OKXWsMessage::RpiBookData { arg, action, data }
    }

    fn swap_definition(tick_sz: &str) -> Value {
        json!({
            "alias": "",
            "baseCcy": "",
            "category": "1",
            "ctMult": "1",
            "ctType": "linear",
            "ctVal": "0.01",
            "ctValCcy": "BTC",
            "expTime": "",
            "instFamily": "BTC-USDT",
            "instId": "BTC-USDT-SWAP",
            "instType": "SWAP",
            "lever": "125",
            "listTime": "1611916828000",
            "lotSz": "1",
            "maxIcebergSz": "100000000.0000000000000000",
            "maxLmtAmt": "20000000",
            "maxLmtSz": "100000000",
            "maxMktAmt": "",
            "maxMktSz": "30000",
            "maxStopSz": "30000",
            "maxTriggerSz": "100000000.0000000000000000",
            "maxTwapSz": "100000000.0000000000000000",
            "minSz": "1",
            "optType": "",
            "quoteCcy": "",
            "ruleType": "normal",
            "settleCcy": "USDT",
            "state": "live",
            "stk": "",
            "tickSz": tick_sz,
            "uly": "BTC-USDT"
        })
    }

    fn ws_instruments_message(definition: Value) -> OKXWsMessage {
        let instrument: OKXInstrument =
            serde_json::from_value(definition).expect("valid OKXInstrument");
        OKXWsMessage::Instruments(vec![instrument])
    }

    fn offline_http_client() -> OKXHttpClient {
        OKXHttpClient::new(
            Some("http://127.0.0.1:9".to_string()),
            5,
            0,
            1,
            1,
            OKXEnvironment::Live,
            None,
        )
        .expect("http client")
    }

    fn offline_ws_client() -> OKXWebSocketClient {
        OKXWebSocketClient::new(
            Some("ws://127.0.0.1:9".to_string()),
            None,
            None,
            None,
            None,
            Some(OKX_WS_HEARTBEAT_SECS),
            None,
            TransportBackend::default(),
            None,
        )
        .expect("ws client")
    }

    fn handle_instruments_message(
        sender: &EventSender<DataEvent>,
        instruments_by_symbol: &Arc<AtomicMap<Ustr, InstrumentAny>>,
        http_client: &OKXHttpClient,
        config: &OKXDataClientConfig,
        recovery_ws: Option<&OKXWebSocketClient>,
        business_ws: Option<&OKXWebSocketClient>,
        message: impl Into<OKXWsInbound<OKXWsMessage>>,
    ) {
        let book_channels = Arc::new(AtomicMap::new());
        let book_sync = BookSyncTracker::default();
        let update_lock = parking_lot::Mutex::default();
        let mut quote_cache = QuoteCache::new();
        let mut funding_cache = AHashMap::new();
        let index_ticker_map = Arc::new(AtomicMap::new());
        let option_greeks_subs = Arc::new(AtomicMap::new());
        let task_group = TaskGroup::new();
        let tasks = task_group.spawner().expect("task spawner");

        OKXDataClient::handle_ws_message(
            message,
            sender,
            instruments_by_symbol,
            http_client,
            config,
            &update_lock,
            &book_channels,
            &book_sync,
            &AtomicMap::new(),
            &AtomicSet::new(),
            recovery_ws,
            business_ws,
            &mut quote_cache,
            &mut funding_cache,
            &index_ticker_map,
            &option_greeks_subs,
            BookChannelScope::Public,
            Duration::ZERO,
            &tasks,
            get_atomic_clock_realtime(),
        );
    }

    #[rstest]
    fn ws_instruments_publishes_new_definition_and_status() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let ws_public = offline_ws_client();
        let ws_business = offline_ws_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap])
            .build();

        handle_instruments_message(
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &config,
            Some(&ws_public),
            Some(&ws_business),
            ws_instruments_message(swap_definition("0.1")),
        );

        match receiver.try_recv().expect("instrument event") {
            DataEvent::Data(Data::Instrument(instrument)) => {
                assert_eq!(instrument.id(), InstrumentId::from("BTC-USDT-SWAP.OKX"));
                assert_eq!(instrument.price_increment(), Price::from("0.1"));
            }
            other => panic!("Expected DataEvent::Data(Data::Instrument(...)), was {other:?}"),
        }

        match receiver.try_recv().expect("instrument status event") {
            DataEvent::Data(Data::InstrumentStatus(status)) => {
                assert_eq!(
                    status.instrument_id,
                    InstrumentId::from("BTC-USDT-SWAP.OKX")
                );
                assert_eq!(status.action, MarketStatusAction::Trading);
            }
            other => panic!("Expected DataEvent::Data(Data::InstrumentStatus(...)), was {other:?}"),
        }

        assert!(receiver.try_recv().is_err());

        let symbol = Ustr::from("BTC-USDT-SWAP");
        let cached = instruments_by_symbol
            .get_cloned(&symbol)
            .expect("instrument cached in the shared cache");
        assert_eq!(cached.id(), InstrumentId::from("BTC-USDT-SWAP.OKX"));
        assert_eq!(cached.price_increment(), Price::from("0.1"));
        assert!(
            http.get_instrument(&symbol).is_some(),
            "HTTP client cache must be updated before publishing"
        );
        assert!(
            ws_public.instruments_snapshot().contains_key(&symbol),
            "public WebSocket cache must be updated before publishing"
        );
        assert!(
            ws_business.instruments_snapshot().contains_key(&symbol),
            "business WebSocket cache must be updated before publishing"
        );
    }

    #[rstest]
    #[case::swap(swap_definition("0.05"), OKXInstrumentType::Swap, None)]
    #[case::scoped_events(
        test_payload("http_get_instruments_events.json")["data"][0].clone(),
        OKXInstrumentType::Events,
        Some("BTC-UPDOWN-5MIN")
    )]
    fn ws_instruments_rejects_stale_queued_definition(
        #[case] mut newer: Value,
        #[case] inst_type: OKXInstrumentType,
        #[case] family: Option<&str>,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![inst_type])
            .maybe_instrument_families(family.map(|family| vec![family.to_string()]))
            .build();
        let symbol = Ustr::from(newer["instId"].as_str().unwrap());
        newer["tickSz"] = json!("0.05");
        let mut stale = newer.clone();
        stale.as_object_mut().unwrap().remove("seriesId");
        stale["state"] = json!("suspend");
        stale["tickSz"] = json!("0.1");

        for (received_at, row) in [(20, newer), (10, stale)] {
            handle_instruments_message(
                &sender.clone().into(),
                &instruments,
                &http,
                &config,
                None,
                None,
                OKXWsInbound::Timestamped {
                    message: ws_instruments_message(row),
                    received_at: UnixNanos::from(received_at),
                },
            );
        }

        let events: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok()).collect();

        let [
            DataEvent::Data(Data::Instrument(update)),
            DataEvent::Data(Data::InstrumentStatus(newer)),
            DataEvent::Data(Data::InstrumentStatus(stale)),
        ] = events.as_slice()
        else {
            panic!("expected one definition and both status events, received {events:?}");
        };

        assert_eq!(newer.instrument_id, update.id());
        assert_eq!(newer.action, MarketStatusAction::Trading);
        assert_eq!(newer.ts_init, UnixNanos::from(20));
        assert_eq!(stale.instrument_id, update.id());
        assert_eq!(stale.action, MarketStatusAction::Suspend);
        assert_eq!(stale.ts_init, UnixNanos::from(10));

        for definition in [
            update.as_ref(),
            &instruments.get_cloned(&symbol).unwrap(),
            &http.get_instrument(&symbol).unwrap(),
        ] {
            assert_eq!(definition.ts_init(), UnixNanos::from(20));
            assert_eq!(definition.price_increment(), Price::from("0.05"));
        }
    }

    #[rstest]
    #[case::captured_settlement(true, None, Some(631_644), Some("BTC-UPDOWN-5MIN"), Some(631_644))]
    #[case::blank_series_and_missing_code(
        true,
        Some(""),
        None,
        Some("BTC-UPDOWN-5MIN"),
        Some(631_644)
    )]
    #[case::unknown_series(false, None, Some(631_644), None, Some(631_644))]
    #[case::conflicting_code(true, None, Some(631_645), None, Some(631_645))]
    #[case::explicit_series_precedence(
        true,
        Some("ETH-UPDOWN-5MIN"),
        Some(631_644),
        Some("ETH-UPDOWN-5MIN"),
        Some(631_644)
    )]
    #[case::explicit_other_without_code(
        true,
        Some("ETH-UPDOWN-5MIN"),
        None,
        Some("ETH-UPDOWN-5MIN"),
        None
    )]
    fn ws_instruments_applies_event_series_scope(
        #[values(false, true)] scoped: bool,
        #[case] known: bool,
        #[case] series: Option<&str>,
        #[case] code: Option<u64>,
        #[case] expected_series: Option<&str>,
        #[case] expected_code: Option<u64>,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let instruments = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let ws_public = offline_ws_client();
        let ws_business = offline_ws_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Events])
            .maybe_instrument_families(scoped.then(|| vec!["BTC-UPDOWN-5MIN".to_string()]))
            .build();
        let mut row = test_payload("ws_instruments_events.json")["data"][0].clone();
        let id = InstrumentId::from("BTC-UPDOWN-5MIN-261226-2235-2240.OKX");
        let symbol = id.symbol.inner();

        let cached = known.then(|| {
            let initial = test_payload("http_get_instruments_events.json")["data"][0].clone();
            let raw = serde_json::from_value(initial).unwrap();
            let definition = parse_instrument_any(&raw, None, None, UnixNanos::from(10))
                .unwrap()
                .unwrap();
            let count = apply_instrument_definitions(
                std::slice::from_ref(&definition),
                &instruments,
                &http,
                Some(&ws_public),
                Some(&ws_business),
                &sender,
            );
            assert_eq!(count, 1);
            assert_eq!(instrument_events(&mut receiver).len(), 1);
            definition
        });

        if let Some(series) = series {
            row["seriesId"] = json!(series);
        }

        if let Some(code) = code {
            row["instIdCode"] = json!(code);
        } else {
            row.as_object_mut().unwrap().remove("instIdCode");
        }

        if !known {
            row["instFamily"] = json!("BTC-UPDOWN-5MIN");
        }

        let received_at = UnixNanos::from(20);
        handle_instruments_message(
            &sender,
            &instruments,
            &http,
            &config,
            Some(&ws_public),
            Some(&ws_business),
            OKXWsInbound::Timestamped {
                message: ws_instruments_message(row),
                received_at,
            },
        );

        let published = (!scoped || expected_series == Some("BTC-UPDOWN-5MIN")).then(|| {
            let DataEvent::Data(Data::Instrument(definition)) = receiver.try_recv().unwrap() else {
                panic!("expected event contract definition");
            };

            let InstrumentAny::BinaryOption(option) = definition.as_ref() else {
                panic!("expected binary option");
            };

            assert_eq!(option.id, id);
            assert_eq!(option.ts_init, received_at);
            assert_eq!(option.price_increment, Price::from("0.001"));
            assert_eq!(option.description, expected_series.map(Ustr::from));
            let info = option.info().unwrap();
            assert_eq!(info.get_str("series_id"), expected_series);
            assert_eq!(info.get_u64("inst_id_code"), expected_code);
            definition
        });

        let DataEvent::Data(Data::InstrumentStatus(status)) = receiver.try_recv().unwrap() else {
            panic!("expected event contract status");
        };

        assert_eq!(
            status,
            InstrumentStatus::new(
                id,
                MarketStatusAction::NotAvailableForTrading,
                received_at,
                received_at,
                None,
                None,
                Some(false),
                None,
                None,
            )
        );
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        let expected = published.as_deref().or(cached.as_ref());
        let ws_public = ws_public.instruments_snapshot();
        let ws_business = ws_business.instruments_snapshot();

        for definition in [
            instruments.get_cloned(&symbol).as_ref(),
            http.get_instrument(&symbol).as_ref(),
            ws_public.get(&symbol),
            ws_business.get(&symbol),
        ] {
            match expected {
                Some(expected) => {
                    let definition = definition.expect("event definition cached");
                    assert!(definition.same_definition(expected));
                    assert_eq!(definition.ts_init(), expected.ts_init());
                }
                None => assert!(definition.is_none()),
            }
        }
    }

    #[rstest]
    fn ws_instruments_keeps_event_code_across_series_confirmation(
        #[values(false, true)] scoped: bool,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let instruments = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Events])
            .maybe_instrument_families(scoped.then(|| vec!["BTC-UPDOWN-5MIN".to_string()]))
            .build();
        let initial = test_payload("http_get_instruments_events.json")["data"][0].clone();
        let mut confirmed = initial.clone();
        confirmed.as_object_mut().unwrap().remove("instIdCode");
        confirmed["tickSz"] = json!("0.005");
        let mut conflict = test_payload("ws_instruments_events.json")["data"][0].clone();
        conflict["instIdCode"] = json!(631_645);
        conflict["tickSz"] = json!("0.01");

        for (received_at, row) in [(10, initial), (20, confirmed), (30, conflict)] {
            handle_instruments_message(
                &sender,
                &instruments,
                &http,
                &config,
                None,
                None,
                OKXWsInbound::Timestamped {
                    message: ws_instruments_message(row),
                    received_at: UnixNanos::from(received_at),
                },
            );
        }

        let events: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok()).collect();

        let [
            DataEvent::Data(Data::Instrument(_)),
            DataEvent::Data(Data::InstrumentStatus(_)),
            DataEvent::Data(Data::Instrument(confirmed)),
            DataEvent::Data(Data::InstrumentStatus(_)),
            remaining @ ..,
        ] = events.as_slice()
        else {
            panic!("expected initial and confirmed definitions and statuses, received {events:?}");
        };

        let (conflicting, status) = match (scoped, remaining) {
            (true, [DataEvent::Data(Data::InstrumentStatus(status))]) => (None, status),
            (
                false,
                [
                    DataEvent::Data(Data::Instrument(conflicting)),
                    DataEvent::Data(Data::InstrumentStatus(status)),
                ],
            ) => (Some(conflicting), status),
            _ => panic!("unexpected events after the conflicting code: {remaining:?}"),
        };

        let id = InstrumentId::from("BTC-UPDOWN-5MIN-261226-2235-2240.OKX");
        assert_eq!(confirmed.id(), id);
        assert_eq!(confirmed.ts_init(), UnixNanos::from(20));
        assert_eq!(confirmed.price_increment(), Price::from("0.005"));
        assert_eq!(
            confirmed.info().unwrap().get_u64("inst_id_code"),
            Some(631_644),
        );
        assert_eq!(status.instrument_id, id);
        assert_eq!(status.action, MarketStatusAction::NotAvailableForTrading);
        assert_eq!(status.ts_init, UnixNanos::from(30));

        if let Some(conflicting) = conflicting {
            assert_eq!(conflicting.id(), id);
            assert_eq!(conflicting.ts_init(), UnixNanos::from(30));
            assert_eq!(conflicting.price_increment(), Price::from("0.01"));
            let info = conflicting.info().unwrap();
            assert_eq!(info.get_str("series_id"), None);
            assert_eq!(info.get_u64("inst_id_code"), Some(631_645));
        }

        let symbol = id.symbol.inner();
        let expected = conflicting.unwrap_or(confirmed);

        for definition in [
            instruments.get_cloned(&symbol).unwrap(),
            http.get_instrument(&symbol).unwrap(),
        ] {
            assert!(definition.same_definition(expected));
            assert_eq!(definition.ts_init(), expected.ts_init());
        }
    }

    #[rstest]
    fn apply_instrument_definitions_publishes_only_the_newest_row_for_each_symbol() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let cache = AtomicMap::new();
        let http = offline_http_client();

        let fetched = [(20, "0.05"), (10, "0.1")].map(|(timestamp, tick)| {
            let wire = serde_json::from_value(swap_definition(tick)).unwrap();
            parse_instrument_any(&wire, None, None, UnixNanos::from(timestamp))
                .unwrap()
                .unwrap()
        });

        let changed =
            apply_instrument_definitions(&fetched, &cache, &http, None, None, &sender.into());
        let updates = instrument_events(&mut receiver);
        assert_eq!(changed, 1);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].price_increment(), Price::from("0.05"));
        assert_eq!(
            cache
                .get_cloned(&fetched[0].symbol().inner())
                .unwrap()
                .ts_init(),
            UnixNanos::from(20)
        );
    }

    #[rstest]
    fn ws_instruments_unchanged_definition_emits_status_only() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap])
            .build();

        for _ in 0..2 {
            handle_instruments_message(
                &sender.clone().into(),
                &instruments_by_symbol,
                &http,
                &config,
                None,
                None,
                ws_instruments_message(swap_definition("0.1")),
            );
        }

        assert!(matches!(
            receiver.try_recv(),
            Ok(DataEvent::Data(Data::Instrument(_)))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(DataEvent::Data(Data::InstrumentStatus(_)))
        ));

        match receiver
            .try_recv()
            .expect("status event for repeat definition")
        {
            DataEvent::Data(Data::InstrumentStatus(status)) => {
                assert_eq!(
                    status.instrument_id,
                    InstrumentId::from("BTC-USDT-SWAP.OKX")
                );
            }
            other => panic!("Expected DataEvent::Data(Data::InstrumentStatus(...)), was {other:?}"),
        }

        assert!(
            receiver.try_recv().is_err(),
            "unchanged definition must not be republished"
        );
    }

    #[rstest]
    fn ws_instruments_changed_definition_is_republished() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap])
            .build();

        handle_instruments_message(
            &sender.clone().into(),
            &instruments_by_symbol,
            &http,
            &config,
            None,
            None,
            ws_instruments_message(swap_definition("0.1")),
        );
        handle_instruments_message(
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &config,
            None,
            None,
            ws_instruments_message(swap_definition("0.5")),
        );

        assert!(matches!(
            receiver.try_recv(),
            Ok(DataEvent::Data(Data::Instrument(_)))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(DataEvent::Data(Data::InstrumentStatus(_)))
        ));

        match receiver.try_recv().expect("republished instrument") {
            DataEvent::Data(Data::Instrument(instrument)) => {
                assert_eq!(instrument.id(), InstrumentId::from("BTC-USDT-SWAP.OKX"));
                assert_eq!(instrument.price_increment(), Price::from("0.5"));
            }
            other => panic!("Expected DataEvent::Data(Data::Instrument(...)), was {other:?}"),
        }

        match receiver
            .try_recv()
            .expect("status for republished instrument")
        {
            DataEvent::Data(Data::InstrumentStatus(status)) => {
                assert_eq!(
                    status.instrument_id,
                    InstrumentId::from("BTC-USDT-SWAP.OKX")
                );
            }
            other => panic!("Expected DataEvent::Data(Data::InstrumentStatus(...)), was {other:?}"),
        }

        assert!(receiver.try_recv().is_err());

        let cached = instruments_by_symbol
            .get_cloned(&Ustr::from("BTC-USDT-SWAP"))
            .expect("instrument cached in the shared cache");
        assert_eq!(cached.price_increment(), Price::from("0.5"));
    }

    #[rstest]
    fn ws_instruments_invalid_definition_emits_status_only() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap])
            .build();
        let mut definition = swap_definition("0.1");
        definition["uly"] = json!("");

        handle_instruments_message(
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &config,
            None,
            None,
            ws_instruments_message(definition),
        );

        match receiver
            .try_recv()
            .expect("status event for invalid definition")
        {
            DataEvent::Data(Data::InstrumentStatus(status)) => {
                assert_eq!(
                    status.instrument_id,
                    InstrumentId::from("BTC-USDT-SWAP.OKX")
                );
            }
            other => panic!("Expected DataEvent::Data(Data::InstrumentStatus(...)), was {other:?}"),
        }

        assert!(
            receiver.try_recv().is_err(),
            "invalid definition must not publish an instrument event"
        );
        assert!(instruments_by_symbol.load().is_empty());
    }

    #[rstest]
    #[case::empty(vec![], false)]
    #[case::spot(vec![OKXInstrumentType::Spot], false)]
    #[case::swap(vec![OKXInstrumentType::Swap], true)]
    #[case::mixed(vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap], true)]
    fn ws_instruments_batch_respects_instrument_types(
        #[case] instrument_types: Vec<OKXInstrumentType>,
        #[case] accepts_swap: bool,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let ws_public = offline_ws_client();
        let ws_business = offline_ws_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(instrument_types)
            .build();
        let definitions = test_payload("http_get_instruments_swap.json");
        let batch = [2, 1]
            .into_iter()
            .map(|index| serde_json::from_value(definitions["data"][index].clone()).unwrap())
            .collect();

        handle_instruments_message(
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &config,
            Some(&ws_public),
            Some(&ws_business),
            OKXWsMessage::Instruments(batch),
        );

        let mut published = Vec::new();
        let mut statuses = Vec::new();

        let expected_ids = [
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            InstrumentId::from("ETH-USDT-SWAP.OKX"),
        ];

        let expected_definitions = if accepts_swap { &expected_ids[..] } else { &[] };

        while let Ok(event) = receiver.try_recv() {
            match event {
                DataEvent::Data(Data::Instrument(instrument)) => published.push(instrument.id()),
                DataEvent::Data(Data::InstrumentStatus(status)) => {
                    statuses.push((status.instrument_id, status.action));
                }
                other => panic!("Unexpected event {other:?}"),
            }
        }

        let public_cache = ws_public.instruments_snapshot();
        let business_cache = ws_business.instruments_snapshot();
        let cached = instruments_by_symbol.load();

        assert_eq!(published, expected_definitions);
        assert_eq!(
            statuses,
            expected_ids.map(|id| (id, MarketStatusAction::Trading)),
        );

        for id in expected_ids {
            let symbol = id.symbol.inner();
            let expected = accepts_swap.then_some(id);
            assert_eq!(cached.get(&symbol).map(Instrument::id), expected);
            assert_eq!(http.get_instrument(&symbol).map(|i| i.id()), expected);
            assert_eq!(public_cache.get(&symbol).map(Instrument::id), expected);
            assert_eq!(business_cache.get(&symbol).map(Instrument::id), expected);
        }
    }

    #[rstest]
    #[case::default_spot(vec![], OKXInstrumentType::Spot, true)]
    #[case::default_margin(vec![], OKXInstrumentType::Margin, false)]
    #[case::mixed(vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap], OKXInstrumentType::Spot, true)]
    #[case::spot_only(vec![OKXInstrumentType::Spot], OKXInstrumentType::Margin, false)]
    #[case::margin_only(vec![OKXInstrumentType::Margin], OKXInstrumentType::Spot, false)]
    #[case::margin_allowed(vec![OKXInstrumentType::Margin], OKXInstrumentType::Margin, true)]
    fn ws_instruments_distinguishes_spot_and_margin(
        #[case] instrument_types: Vec<OKXInstrumentType>,
        #[case] wire_type: OKXInstrumentType,
        #[case] accepts: bool,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(instrument_types)
            .build();
        let definition = test_payload("http_get_instruments_margin.json")["data"][0].clone();
        let mut row: OKXInstrument = serde_json::from_value(definition).unwrap();
        row.inst_type = wire_type;

        handle_instruments_message(
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &config,
            None,
            None,
            OKXWsMessage::Instruments(vec![row]),
        );

        let id = InstrumentId::from("BTC-USDT.OKX");
        let mut published = Vec::new();
        let mut statuses = Vec::new();

        while let Ok(event) = receiver.try_recv() {
            match event {
                DataEvent::Data(Data::Instrument(instrument)) => published.push(instrument.id()),
                DataEvent::Data(Data::InstrumentStatus(status)) => {
                    statuses.push((status.instrument_id, status.action));
                }
                other => panic!("Unexpected event {other:?}"),
            }
        }

        let expected = accepts.then_some(id);
        assert_eq!(published.as_slice(), expected.as_slice());
        assert_eq!(statuses, [(id, MarketStatusAction::Trading)]);
        assert_eq!(
            instruments_by_symbol
                .get_cloned(&id.symbol.inner())
                .map(|i| i.id()),
            expected,
        );
    }

    #[rstest]
    fn ws_instruments_respects_contract_type_filter() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap])
            .contract_types(vec![OKXContractType::Inverse])
            .build();

        handle_instruments_message(
            &sender.clone().into(),
            &instruments_by_symbol,
            &http,
            &config,
            None,
            None,
            ws_instruments_message(swap_definition("0.1")),
        );

        match receiver.try_recv().expect("status event") {
            DataEvent::Data(Data::InstrumentStatus(status)) => {
                assert_eq!(
                    status.instrument_id,
                    InstrumentId::from("BTC-USDT-SWAP.OKX")
                );
            }
            other => panic!("Expected DataEvent::Data(Data::InstrumentStatus(...)), was {other:?}"),
        }

        assert!(
            receiver.try_recv().is_err(),
            "a definition excluded by the contract type filter must not publish"
        );
        assert!(
            instruments_by_symbol.load().is_empty(),
            "a filtered definition must not enter the instrument cache"
        );

        let inverse_item = test_payload("http_get_instruments_swap.json")["data"][0].clone();
        assert_eq!(inverse_item["instId"], json!("BTC-USD-SWAP"));
        assert_eq!(inverse_item["ctType"], json!("inverse"));
        handle_instruments_message(
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &config,
            None,
            None,
            ws_instruments_message(inverse_item),
        );

        match receiver.try_recv().expect("instrument event") {
            DataEvent::Data(Data::Instrument(instrument)) => {
                assert_eq!(instrument.id(), InstrumentId::from("BTC-USD-SWAP.OKX"));
            }
            other => panic!("Expected DataEvent::Data(Data::Instrument(...)), was {other:?}"),
        }

        assert!(matches!(
            receiver.try_recv(),
            Ok(DataEvent::Data(Data::InstrumentStatus(_)))
        ));
        assert_eq!(instruments_by_symbol.load().len(), 1);
    }

    #[rstest]
    fn ws_instruments_respects_family_filter() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap])
            .instrument_families(vec!["BTC-USDT".to_string()])
            .build();
        let mut eth_definition = swap_definition("0.01");
        eth_definition["instId"] = json!("ETH-USDT-SWAP");
        eth_definition["instFamily"] = json!("ETH-USDT");
        eth_definition["uly"] = json!("ETH-USDT");

        handle_instruments_message(
            &sender.clone().into(),
            &instruments_by_symbol,
            &http,
            &config,
            None,
            None,
            ws_instruments_message(eth_definition),
        );

        match receiver.try_recv().expect("status event") {
            DataEvent::Data(Data::InstrumentStatus(status)) => {
                assert_eq!(
                    status.instrument_id,
                    InstrumentId::from("ETH-USDT-SWAP.OKX")
                );
            }
            other => panic!("Expected DataEvent::Data(Data::InstrumentStatus(...)), was {other:?}"),
        }

        assert!(
            receiver.try_recv().is_err(),
            "a definition outside the configured families must not publish"
        );
        assert!(instruments_by_symbol.load().is_empty());

        handle_instruments_message(
            &sender.into(),
            &instruments_by_symbol,
            &http,
            &config,
            None,
            None,
            ws_instruments_message(swap_definition("0.1")),
        );

        match receiver.try_recv().expect("instrument event") {
            DataEvent::Data(Data::Instrument(instrument)) => {
                assert_eq!(instrument.id(), InstrumentId::from("BTC-USDT-SWAP.OKX"));
            }
            other => panic!("Expected DataEvent::Data(Data::Instrument(...)), was {other:?}"),
        }

        assert!(matches!(
            receiver.try_recv(),
            Ok(DataEvent::Data(Data::InstrumentStatus(_)))
        ));
        assert_eq!(instruments_by_symbol.load().len(), 1);
    }

    #[rstest]
    fn data_client_rejects_duplicate_configured_families() {
        let config = OKXDataClientConfig::builder()
            .instrument_families(vec!["BTC-USDT".to_string(), "BTC-USDT".to_string()])
            .build();
        let error = OKXDataClient::new(ClientId::from("OKX"), config)
            .expect_err("duplicate config must fail before client setup");

        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::duplicate("instrument_families", None))
        );
    }

    #[rstest]
    fn data_client_rejects_duplicate_configured_types() {
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap, OKXInstrumentType::Swap])
            .build();
        let error = OKXDataClient::new(ClientId::from("OKX"), config)
            .expect_err("duplicate config must fail before client setup");

        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::duplicate("instrument_types", None))
        );
    }

    #[rstest]
    fn definition_in_scope_matches_events_family_on_series_id() {
        let mut okx_inst = OKXInstrument {
            inst_type: OKXInstrumentType::Events,
            inst_id: Ustr::from("BTC-ABOVE-DAILY-260224-1600-65000"),
            inst_id_code: Some(1_000_000_001),
            uly: Ustr::from(""),
            inst_family: Ustr::from(""),
            series_id: Some(Ustr::from("BTC-ABOVE-DAILY")),
            inst_category: Some(crate::common::enums::OKXInstrumentCategory::Crypto),
            group_id: None,
            init_px_lmt_pct: String::new(),
            float_px_lmt_pct: String::new(),
            max_px_lmt_pct: String::new(),
            base_ccy: Ustr::from(""),
            quote_ccy: Ustr::from("USDT"),
            settle_ccy: Ustr::from("USDT"),
            ct_val: String::new(),
            ct_mult: String::new(),
            ct_val_ccy: String::new(),
            opt_type: crate::common::enums::OKXOptionType::None,
            stk: String::new(),
            list_time: Some(1_769_697_132_335),
            exp_time: Some(1_769_700_732_335),
            lever: String::new(),
            tick_sz: "0.001".to_string(),
            lot_sz: "1".to_string(),
            min_sz: "1".to_string(),
            ct_type: OKXContractType::None,
            state: OKXInstrumentStatus::Settling,
            rule_type: "normal".to_string(),
            max_lmt_sz: "1000000".to_string(),
            max_mkt_sz: "1000000".to_string(),
            max_lmt_amt: String::new(),
            max_mkt_amt: String::new(),
            max_twap_sz: String::new(),
            max_iceberg_sz: String::new(),
            max_trigger_sz: String::new(),
            max_stop_sz: String::new(),
            rpi: None,
            rpi_min_level: None,
            rpi_min_px_band: None,
            trade_quote_ccy_list: Vec::new(),
        };

        let instrument = crate::common::parse::parse_event_contract_instrument(
            &okx_inst,
            None,
            None,
            UnixNanos::from(1_u64),
        )
        .expect("parse events instrument");
        let matching = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Events])
            .instrument_families(vec!["BTC-ABOVE-DAILY".to_string()])
            .build();
        let other = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Events])
            .instrument_families(vec!["ETH-ABOVE-DAILY".to_string()])
            .build();

        assert!(definition_in_scope(&matching, &okx_inst, &instrument));
        assert!(!definition_in_scope(&other, &okx_inst, &instrument));

        okx_inst.series_id = None;
        assert!(!definition_in_scope(&matching, &okx_inst, &instrument));
    }

    #[tokio::test]
    async fn ws_definition_matching_rest_fetch_is_not_republished() {
        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(test_payload(
                "http_get_instruments_swap.json",
            ))),
            ..RefreshServerState::default()
        };

        let addr = start_refresh_server(state).await;
        let http = refresh_http_client(addr);
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap])
            .build();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let update_lock = parking_lot::Mutex::default();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

        reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("reconcile");
        assert_eq!(instrument_events(&mut receiver).len(), 3);

        // Feed the same venue definition back through the WebSocket handler:
        // cross-source parsing must compare equal, so nothing is republished
        let rest_item = test_payload("http_get_instruments_swap.json")["data"][2].clone();
        assert_eq!(rest_item["instId"], json!("BTC-USDT-SWAP"));
        handle_instruments_message(
            &sender.clone().into(),
            &instruments_by_symbol,
            &http,
            &config,
            None,
            None,
            ws_instruments_message(rest_item),
        );

        match receiver.try_recv().expect("status event") {
            DataEvent::Data(Data::InstrumentStatus(status)) => {
                assert_eq!(
                    status.instrument_id,
                    InstrumentId::from("BTC-USDT-SWAP.OKX")
                );
            }
            other => panic!("Expected DataEvent::Data(Data::InstrumentStatus(...)), was {other:?}"),
        }

        assert!(
            receiver.try_recv().is_err(),
            "a definition identical to the REST fetch must not be republished"
        );
    }

    #[rstest]
    #[case::expired(None, "Expired")]
    #[case::unknown(Some("future_state_xyz"), "Unknown")]
    fn ws_instruments_publishes_event_contract_lifecycle(
        #[values(false, true)] scoped: bool,
        #[case] terminal_wire_state: Option<&str>,
        #[case] expected_terminal_state: &str,
    ) {
        let payload = test_payload("event_contract_lifecycle.json");
        let initial: OKXInstrument = serde_json::from_value(payload["initial"].clone()).unwrap();
        let initial = parse_instrument_any(&initial, None, None, UnixNanos::from(10))
            .unwrap()
            .unwrap();
        let id = InstrumentId::from("BTC-UPDOWN-5MIN-261227-1705-1710.OKX");
        let series = "BTC-UPDOWN-5MIN";
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Events])
            .maybe_instrument_families(scoped.then(|| vec![series.to_string()]))
            .build();
        let instruments = Arc::new(AtomicMap::new());
        let http = offline_http_client();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        assert_eq!(
            apply_instrument_definitions(&[initial], &instruments, &http, None, None, &sender),
            1
        );
        assert_eq!(instrument_events(&mut receiver).len(), 1);

        let mut terminal = payload["expired"].clone();
        if let Some(state) = terminal_wire_state {
            terminal["state"] = json!(state);
        }

        for (row, expected_state, received_at) in [
            (payload["settling"].clone(), "Settling", UnixNanos::from(20)),
            (terminal, expected_terminal_state, UnixNanos::from(30)),
        ] {
            handle_instruments_message(
                &sender,
                &instruments,
                &http,
                &config,
                None,
                None,
                OKXWsInbound::Timestamped {
                    message: ws_instruments_message(row),
                    received_at,
                },
            );

            let DataEvent::Data(Data::Instrument(definition)) = receiver.try_recv().unwrap() else {
                panic!("expected event contract definition");
            };

            let DataEvent::Data(Data::InstrumentStatus(status)) = receiver.try_recv().unwrap()
            else {
                panic!("expected event contract status");
            };

            let InstrumentAny::BinaryOption(option) = definition.as_ref() else {
                panic!("expected binary option");
            };

            assert_eq!(option.id, id);
            assert_eq!(option.raw_symbol.inner(), id.symbol.inner());
            assert_eq!(option.description, Some(Ustr::from(series)));
            assert_eq!(option.ts_event, received_at);
            assert_eq!(option.ts_init, received_at);
            let info = option.info().unwrap();
            assert_eq!(info.get_str("series_id"), Some(series));
            assert_eq!(info.get_u64("inst_id_code"), Some(632_811));
            assert_eq!(info.get_str("state"), Some(expected_state));
            assert_eq!(
                status,
                InstrumentStatus::new(
                    id,
                    MarketStatusAction::NotAvailableForTrading,
                    received_at,
                    received_at,
                    None,
                    None,
                    Some(false),
                    None,
                    None,
                )
            );
            assert_eq!(
                receiver.try_recv().unwrap_err(),
                tokio::sync::mpsc::error::TryRecvError::Empty
            );
        }
    }

    #[rstest]
    fn definitions_match_ignores_event_timestamps() {
        let okx_instrument: OKXInstrument =
            serde_json::from_value(swap_definition("0.1")).expect("valid OKXInstrument");
        let first = parse_instrument_any(&okx_instrument, None, None, UnixNanos::from(1_u64))
            .expect("parse")
            .expect("instrument");
        let second = parse_instrument_any(&okx_instrument, None, None, UnixNanos::from(2_u64))
            .expect("parse")
            .expect("instrument");

        assert!(first.same_definition(&second));
    }

    #[rstest]
    fn definitions_match_detects_increment_changes() {
        let mut pair = currency_pair_btcusdt();
        let mut changed = pair.clone();
        changed.price_increment = Price::from("0.5");
        pair.ts_event = UnixNanos::from(1_u64);
        changed.ts_event = UnixNanos::from(2_u64);

        assert!(
            !InstrumentAny::CurrencyPair(pair)
                .same_definition(&InstrumentAny::CurrencyPair(changed),)
        );
    }

    #[rstest]
    fn definitions_match_detects_info_changes() {
        let pair = currency_pair_btcusdt();
        let mut changed = pair.clone();
        let info = Params::new([("okx_rpi_min_level".to_string(), json!(5))].into());
        changed.info = Some(info);

        assert!(
            !InstrumentAny::CurrencyPair(pair)
                .same_definition(&InstrumentAny::CurrencyPair(changed),)
        );
    }

    #[rstest]
    fn definitions_match_detects_id_changes() {
        let pair = currency_pair_btcusdt();
        let mut other = pair.clone();
        other.id = InstrumentId::from("ETH-USDT.OKX");

        assert!(
            !InstrumentAny::CurrencyPair(pair)
                .same_definition(&InstrumentAny::CurrencyPair(other),)
        );
    }

    #[derive(Clone, Default)]
    struct RefreshServerState {
        instruments_payload: Arc<tokio::sync::Mutex<Value>>,
        event_series_payloads: HashMap<String, Value>,
        spreads_payload: Arc<tokio::sync::Mutex<Value>>,
        instrument_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
        spread_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
        fail_instruments: bool,
        gate_instruments: Option<Arc<tokio::sync::Semaphore>>,
    }

    async fn start_refresh_server(state: RefreshServerState) -> SocketAddr {
        let instruments_state = state.clone();
        let spreads_state = state;

        let router =
            Router::new()
                .route(
                    "/api/v5/public/instruments",
                    get(move |Query(params): Query<HashMap<String, String>>| {
                        let state = instruments_state.clone();
                        async move {
                            state.instrument_queries.lock().await.push(params.clone());

                            if let Some(gate) = &state.gate_instruments {
                                gate.acquire()
                                    .await
                                    .expect("instruments gate open")
                                    .forget();
                            }

                            if state.fail_instruments {
                                return (
                                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({
                                        "code": "50000",
                                        "msg": "instruments endpoint unavailable",
                                        "data": []
                                    })),
                                );
                            }

                            let series_id = params.get("seriesId");
                            let inst_id = params.get("instId");
                            let mut payload = match (series_id, inst_id) {
                                (Some(series_id), None) => state
                                    .event_series_payloads
                                    .get(series_id)
                                    .cloned()
                                    .unwrap_or_else(|| json!({"code": "0", "msg": "", "data": []})),
                                _ => state.instruments_payload.lock().await.clone(),
                            };

                            if let (Some(_), Some(inst_id), Some(data)) = (
                                series_id,
                                inst_id,
                                payload.get_mut("data").and_then(Value::as_array_mut),
                            ) {
                                data.retain(|item| item["instId"].as_str() == Some(inst_id));
                            }

                            if let Some(family) = params.get("instFamily")
                                && let Some(data) =
                                    payload.get_mut("data").and_then(Value::as_array_mut)
                            {
                                data.retain(|item| {
                                    item.get("instFamily").and_then(Value::as_str)
                                        == Some(family.as_str())
                                });
                            }

                            (axum::http::StatusCode::OK, Json(payload))
                        }
                    }),
                )
                .route(
                    "/api/v5/public/event-contract/series",
                    get(|| async { Json(test_payload("http_get_event_contract_series.json")) }),
                )
                .route(
                    "/api/v5/sprd/spreads",
                    get(move |Query(params): Query<HashMap<String, String>>| {
                        let state = spreads_state.clone();
                        async move {
                            state.spread_queries.lock().await.push(params);
                            Json(state.spreads_payload.lock().await.clone())
                        }
                    }),
                )
                .route(
                    "/ws/public",
                    get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
                        ws.on_upgrade(drain_ws)
                    }),
                )
                .route(
                    "/ws/business",
                    get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
                        ws.on_upgrade(drain_ws)
                    }),
                );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
        addr
    }

    async fn drain_ws(mut socket: axum::extract::ws::WebSocket) {
        while socket.next().await.is_some() {}
    }

    fn test_payload(filename: &str) -> Value {
        serde_json::from_str(&load_test_json(filename)).expect("valid json fixture")
    }

    fn instrument_payload(inst_type: OKXInstrumentType) -> Value {
        let product = inst_type.as_ref().to_ascii_lowercase();
        let filename = format!("http_get_instruments_{product}.json");
        test_payload(&filename)
    }

    fn refresh_http_client(addr: SocketAddr) -> OKXHttpClient {
        OKXHttpClient::new(
            Some(format!("http://{addr}")),
            5,
            0,
            1,
            1,
            OKXEnvironment::Live,
            None,
        )
        .expect("http client")
    }

    fn spot_refresh_state() -> RefreshServerState {
        RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(test_payload(
                "http_get_instruments_spot.json",
            ))),
            ..RefreshServerState::default()
        }
    }

    fn margin_refresh_state() -> RefreshServerState {
        let mut payload = instrument_payload(OKXInstrumentType::Margin);
        let row = &mut payload["data"][0];
        row["instIdCode"] = json!(3);
        row["tradeQuoteCcyList"] = json!(["USDT"]);

        RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(payload)),
            ..Default::default()
        }
    }

    #[rstest]
    #[case::public("BTC-USDT.OKX", OKXWsChannel::BboTbt)]
    #[case::business("BTC-USDT_BTC-USDT-SWAP.OKX", OKXWsChannel::SprdBboTbt)]
    #[tokio::test]
    async fn quote_resubscribe_records_intent_before_yield(
        #[case] instrument: &str,
        #[case] channel: OKXWsChannel,
    ) {
        let addr = start_refresh_server(spot_refresh_state()).await;
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let config = OKXDataClientConfig::builder()
            .base_url_http(format!("http://{addr}"))
            .base_url_ws_public(format!("ws://{addr}/ws/public"))
            .base_url_ws_business(format!("ws://{addr}/ws/business"))
            .book_stale_check_interval_secs(0)
            .update_instruments_interval_mins(0)
            .build();
        let mut client = OKXDataClient::new(*OKX_CLIENT_ID, config).unwrap();
        client.connect().await.unwrap();

        let id = InstrumentId::from(instrument);

        let subscribe = SubscribeQuotes::new(
            id,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let unsubscribe = UnsubscribeQuotes::new(
            id,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let subscriptions = |client: &OKXDataClient| {
            [
                client.public_ws().unwrap().get_subscriptions(id),
                client.business_ws().unwrap().get_subscriptions(id),
            ]
        };

        let expected = if channel == OKXWsChannel::BboTbt {
            [vec![channel], vec![]]
        } else {
            [vec![], vec![channel]]
        };

        client.subscribe_quotes(subscribe.clone()).unwrap();
        assert_eq!(subscriptions(&client), expected);
        client.unsubscribe_quotes(&unsubscribe).unwrap();
        assert_eq!(subscriptions(&client), [vec![], vec![]]);
        client.subscribe_quotes(subscribe).unwrap();
        assert_eq!(subscriptions(&client), expected);

        client.stop().unwrap();
        client.unsubscribe_quotes(&unsubscribe).unwrap();
        assert_eq!(subscriptions(&client), expected);
        client.disconnect().await.unwrap();
    }

    fn instrument_events(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) -> Vec<InstrumentAny> {
        let mut events = Vec::new();
        while let Ok(DataEvent::Data(Data::Instrument(instrument))) = receiver.try_recv() {
            events.push(*instrument);
        }

        events
    }

    #[tokio::test]
    async fn reconcile_publishes_only_new_or_changed_and_retains_missing() {
        let state = spot_refresh_state();
        let addr = start_refresh_server(state.clone()).await;
        let http = refresh_http_client(addr);
        let config = OKXDataClientConfig::default();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let update_lock = parking_lot::Mutex::default();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

        let summary = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("initial reconcile");
        assert_eq!(summary.fetched, 5);
        assert_eq!(summary.changed, 5);
        assert_eq!(summary.missing, 0);
        assert_eq!(instrument_events(&mut receiver).len(), 5);
        assert_eq!(instruments_by_symbol.load().len(), 5);

        let summary = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("unchanged reconcile");
        assert_eq!(summary.fetched, 5);
        assert_eq!(summary.changed, 0);
        assert_eq!(summary.missing, 0);
        assert!(
            instrument_events(&mut receiver).is_empty(),
            "unchanged definitions must not be republished"
        );

        {
            let mut payload = state.instruments_payload.lock().await;
            payload["data"][0]["tickSz"] = json!("0.5");
        }

        let summary = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("changed reconcile");
        assert_eq!(summary.changed, 1);
        let events = instrument_events(&mut receiver);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id(), InstrumentId::from("BTC-USD.OKX"));
        assert_eq!(events[0].price_increment(), Price::from("0.5"));

        {
            let mut payload = state.instruments_payload.lock().await;
            let mut new_instrument = payload["data"][0].clone();
            new_instrument["instId"] = json!("ETH-USDT");
            new_instrument["baseCcy"] = json!("ETH");
            new_instrument["quoteCcy"] = json!("USDT");
            payload["data"]
                .as_array_mut()
                .expect("data array")
                .push(new_instrument);
        }

        let summary = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("new listing reconcile");
        assert_eq!(summary.fetched, 6);
        assert_eq!(summary.changed, 1);
        let events = instrument_events(&mut receiver);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id(), InstrumentId::from("ETH-USDT.OKX"));
        assert_eq!(instruments_by_symbol.load().len(), 6);

        {
            let mut payload = state.instruments_payload.lock().await;
            payload["data"]
                .as_array_mut()
                .expect("data array")
                .remove(0);
        }

        let summary = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("removal reconcile");
        assert_eq!(summary.fetched, 5);
        assert_eq!(summary.changed, 0);
        assert_eq!(summary.missing, 1);
        assert!(
            instrument_events(&mut receiver).is_empty(),
            "removed instruments must not publish events"
        );
        assert!(
            instruments_by_symbol
                .get_cloned(&Ustr::from("BTC-USD"))
                .is_some(),
            "removed instruments are retained in the cache"
        );
    }

    #[tokio::test]
    async fn reconcile_surfaces_fetch_errors_without_publishing() {
        let state = RefreshServerState {
            fail_instruments: true,
            ..spot_refresh_state()
        };

        let addr = start_refresh_server(state).await;
        let http = refresh_http_client(addr);
        let config = OKXDataClientConfig::default();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let update_lock = parking_lot::Mutex::default();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

        let result = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await;

        assert!(result.is_err(), "fetch failure must surface as an error");
        assert!(instruments_by_symbol.load().is_empty());
        assert!(
            receiver.try_recv().is_err(),
            "a failed reconcile must not publish events"
        );
    }

    #[tokio::test]
    async fn reconcile_requests_each_configured_family() {
        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(test_payload(
                "http_get_instruments_swap.json",
            ))),
            ..RefreshServerState::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let http = refresh_http_client(addr);
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap])
            .instrument_families(vec!["BTC-USD".to_string(), "BTC-USDT".to_string()])
            .build();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let update_lock = parking_lot::Mutex::default();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

        let summary = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("reconcile");

        let queries = state.instrument_queries.lock().await;
        let families: Vec<Option<String>> = queries
            .iter()
            .map(|query| query.get("instFamily").cloned())
            .collect();
        assert_eq!(queries.len(), 2);
        assert!(families.contains(&Some("BTC-USD".to_string())));
        assert!(families.contains(&Some("BTC-USDT".to_string())));
        drop(queries);

        assert_eq!(summary.fetched, 2);
        assert_eq!(summary.changed, 2);
        let ids: Vec<InstrumentId> = instrument_events(&mut receiver)
            .iter()
            .map(Instrument::id)
            .collect();
        assert!(ids.contains(&InstrumentId::from("BTC-USD-SWAP.OKX")));
        assert!(ids.contains(&InstrumentId::from("BTC-USDT-SWAP.OKX")));
    }

    #[rstest]
    #[case::inverse_keeps_inverse_only(vec![OKXContractType::Inverse], 1, "BTC-USD-SWAP.OKX")]
    #[case::linear_keeps_linear_only(vec![OKXContractType::Linear], 2, "BTC-USDT-SWAP.OKX")]
    #[tokio::test]
    async fn reconcile_applies_contract_type_filter(
        #[case] filter: Vec<OKXContractType>,
        #[case] expected_count: usize,
        #[case] expected_id: &str,
    ) {
        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(test_payload(
                "http_get_instruments_swap.json",
            ))),
            ..RefreshServerState::default()
        };

        let addr = start_refresh_server(state).await;
        let http = refresh_http_client(addr);
        let config = OKXDataClientConfig::builder()
            .instrument_types(vec![OKXInstrumentType::Swap])
            .contract_types(filter)
            .build();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let update_lock = parking_lot::Mutex::default();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

        let summary = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("reconcile");

        assert_eq!(summary.fetched, expected_count);
        assert_eq!(summary.changed, expected_count);
        let events = instrument_events(&mut receiver);
        assert_eq!(events.len(), expected_count);
        assert!(
            events
                .iter()
                .any(|i| i.id() == InstrumentId::from(expected_id)),
            "expected {expected_id} in filtered results"
        );
    }

    #[tokio::test]
    async fn reconcile_includes_spreads_when_load_spreads_enabled() {
        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(test_payload(
                "http_get_instruments_spot.json",
            ))),
            spreads_payload: Arc::new(tokio::sync::Mutex::new(test_payload(
                "http_get_spreads.json",
            ))),
            ..RefreshServerState::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let http = refresh_http_client(addr);
        let config = OKXDataClientConfig::builder().load_spreads(true).build();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let update_lock = parking_lot::Mutex::default();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

        let summary = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("reconcile");

        assert_eq!(state.spread_queries.lock().await.len(), 1);
        assert_eq!(summary.fetched, 7);
        assert_eq!(summary.changed, 7);
        let ids: Vec<InstrumentId> = instrument_events(&mut receiver)
            .iter()
            .map(Instrument::id)
            .collect();
        assert!(ids.contains(&InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX")));
        assert!(ids.contains(&InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX")));
    }

    #[tokio::test]
    async fn reconcile_updates_all_caches_before_publishing() {
        let state = spot_refresh_state();
        let addr = start_refresh_server(state).await;
        let http = refresh_http_client(addr);
        let config = OKXDataClientConfig::default();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let update_lock = Arc::new(parking_lot::Mutex::default());
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let ws = offline_ws_client();
        let ws_business = offline_ws_client();

        let instruments_task = instruments_by_symbol.clone();
        let update_lock_task = update_lock.clone();
        let http_task = http.clone();
        let ws_task = ws.clone();
        let ws_business_task = ws_business.clone();

        let reconcile = tokio::spawn(async move {
            reconcile_instruments(
                &http_task,
                &config,
                &instruments_task,
                &update_lock_task,
                Some(&ws_task),
                Some(&ws_business_task),
                &tokio_util::sync::CancellationToken::new(),
                &sender.clone().into(),
            )
            .await
        });

        let event = receiver.recv().await.expect("instrument event");

        let DataEvent::Data(Data::Instrument(instrument)) = event else {
            panic!("Expected DataEvent::Data(Data::Instrument(...)), was {event:?}");
        };

        assert!(
            instruments_by_symbol
                .load()
                .contains_key(&instrument.symbol().inner()),
            "data client cache must be updated before publishing"
        );
        assert!(
            http.get_instrument(&instrument.symbol().inner()).is_some(),
            "HTTP client cache must be updated before publishing"
        );
        assert!(
            ws.instruments_snapshot()
                .contains_key(&instrument.symbol().inner()),
            "public WebSocket cache must be updated before publishing"
        );
        assert!(
            ws_business
                .instruments_snapshot()
                .contains_key(&instrument.symbol().inner()),
            "business WebSocket cache must be updated before publishing"
        );
        reconcile.await.expect("reconcile task").expect("reconcile");
    }

    #[rstest]
    #[case::newer_change("0.5", true)]
    #[case::newer_identical("0.1", false)]
    #[tokio::test]
    async fn reconcile_keeps_newer_definition_when_cache_changes_during_fetch(
        #[case] expected_increment: &str,
        #[case] published: bool,
    ) {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));

        let state = RefreshServerState {
            gate_instruments: Some(gate.clone()),
            ..spot_refresh_state()
        };

        let addr = start_refresh_server(state.clone()).await;
        let http = refresh_http_client(addr);
        let config = OKXDataClientConfig::default();
        let instruments_by_symbol = Arc::new(AtomicMap::new());
        let update_lock = Arc::new(parking_lot::Mutex::default());
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

        gate.add_permits(1);
        let summary = reconcile_instruments(
            &http,
            &config,
            &instruments_by_symbol,
            &update_lock,
            None,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &sender.clone().into(),
        )
        .await
        .expect("seed reconcile");
        assert_eq!(summary.changed, 5);
        assert_eq!(instrument_events(&mut receiver).len(), 5);

        let reconcile = {
            let http = http.clone();
            let instruments_by_symbol = instruments_by_symbol.clone();
            let update_lock = update_lock.clone();
            let sender = sender.clone();

            tokio::spawn(async move {
                reconcile_instruments(
                    &http,
                    &config,
                    &instruments_by_symbol,
                    &update_lock,
                    None,
                    None,
                    &tokio_util::sync::CancellationToken::new(),
                    &sender.clone().into(),
                )
                .await
            })
        };

        let deadline = Instant::now() + Duration::from_secs(5);

        while state.instrument_queries.lock().await.len() < 2 {
            assert!(Instant::now() < deadline, "refresh fetch not in flight");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // A concurrent update lands while the refresh fetch is in flight
        let mut v2_item = test_payload("http_get_instruments_spot.json")["data"][0].clone();
        v2_item["tickSz"] = json!(expected_increment);
        let v2: OKXInstrument = serde_json::from_value(v2_item).expect("valid OKXInstrument");
        let v2 = parse_instrument_any(&v2, None, None, get_atomic_clock_realtime().get_time_ns())
            .expect("parse")
            .expect("instrument");

        {
            let _guard = update_lock.lock();
            apply_instrument_definitions(
                std::slice::from_ref(&v2),
                &instruments_by_symbol,
                &http,
                None,
                None,
                &sender.clone().into(),
            );
        }

        let events = instrument_events(&mut receiver);
        assert_eq!(events.len(), usize::from(published));

        if let Some(instrument) = events.first() {
            assert_eq!(
                instrument.price_increment(),
                Price::from(expected_increment)
            );
        }

        {
            let mut response = state.instruments_payload.lock().await;
            response["data"][0]["tickSz"] = json!("1");
            response["data"][1]["tickSz"] = json!("0.5");
        }

        gate.add_permits(1);
        let summary = reconcile.await.expect("reconcile task").expect("reconcile");
        let events = instrument_events(&mut receiver);
        assert_eq!(summary.changed, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id(), InstrumentId::from("ETH-USD.OKX"));
        assert_eq!(events[0].price_increment(), Price::from("0.5"));
        let cached = instruments_by_symbol
            .get_cloned(&Ustr::from("BTC-USD"))
            .expect("instrument cached");
        assert_eq!(cached.ts_init(), v2.ts_init());
        assert_eq!(
            cached.price_increment(),
            Price::from(expected_increment),
            "the instrument cache keeps the fresher concurrent definition"
        );
        assert_eq!(
            http.get_instrument(&Ustr::from("BTC-USD"))
                .map(|instrument| instrument.price_increment()),
            Some(Price::from(expected_increment)),
            "the HTTP cache keeps the fresher concurrent definition"
        );
    }

    #[rstest]
    #[case::single_unchanged(false, false, "0.1", OKXInstrumentType::Spot)]
    #[case::single_changed(false, false, "0.5", OKXInstrumentType::Spot)]
    #[case::single_margin(false, false, "0.5", OKXInstrumentType::Margin)]
    #[case::bulk_unchanged(true, false, "0.1", OKXInstrumentType::Spot)]
    #[case::bulk_changed(true, false, "0.5", OKXInstrumentType::Spot)]
    #[case::partial_bulk_unchanged(true, true, "0.1", OKXInstrumentType::Spot)]
    #[tokio::test]
    async fn late_instrument_request_keeps_newer_stream_definition(
        #[case] bulk: bool,
        #[case] partial: bool,
        #[case] increment: &str,
        #[case] inst_type: OKXInstrumentType,
    ) {
        let _node_guard = LIVE_NODE_LOCK.lock().await;

        let node = LiveNode::build(
            "OKX instrument request".to_string(),
            Some(LiveNodeConfig {
                logging: LoggerConfig {
                    bypass_logging: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        )
        .unwrap();

        let cache = node.kernel().cache();

        let fixtures = instrument_payload(inst_type);
        let initial_row = fixtures["data"][0].clone();

        let parse = |row, ts_init| {
            let raw = serde_json::from_value::<OKXInstrument>(row).unwrap();
            parse_instrument_any(&raw, None, None, ts_init)
                .unwrap()
                .unwrap()
        };

        let initial = parse(initial_row.clone(), UnixNanos::from(1));
        let id = initial.id();
        let mut stale_row = initial_row.clone();
        stale_row["tickSz"] = json!("1");
        stale_row["instIdCode"] = json!(39476);
        stale_row["tradeQuoteCcyList"] = json!(["USDC"]);
        let mut rows = vec![stale_row];

        let fresh_row = fixtures["data"][1].clone();
        let fresh = parse(fresh_row.clone(), UnixNanos::default());

        if bulk {
            rows.push(fresh_row);
        }

        if partial {
            let mut invalid_row = fixtures["data"][2].clone();
            invalid_row["tickSz"] = json!("invalid");
            rows.push(invalid_row);
        }

        let gate = Arc::new(tokio::sync::Semaphore::new(0));

        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(
                json!({"code": "0", "msg": "", "data": rows}),
            )),
            gate_instruments: Some(Arc::clone(&gate)),
            ..Default::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let client = OKXDataClient::new(
            *OKX_CLIENT_ID,
            OKXDataClientConfig {
                instrument_types: vec![inst_type],
                base_url_http: Some(format!("http://{addr}")),
                ..Default::default()
            },
        )
        .unwrap();

        let apply = |instrument| {
            let _guard = client.instrument_update_lock.lock();
            apply_instrument_definitions(
                std::slice::from_ref(instrument),
                &client.instruments_by_symbol,
                &client.http_client,
                client.ws_public.as_ref(),
                client.ws_business.as_ref(),
                &client.data_sender,
            )
        };

        let (publish_tx, mut publications) = tokio::sync::mpsc::unbounded_channel();

        let _subscription = InstrumentSubscription::new(
            get_instruments_pattern(client.venue()),
            TypedHandler::from(move |definition: &InstrumentAny| {
                publish_tx.send(definition.clone()).unwrap();
            }),
        );

        assert_eq!(apply(&initial), 1);
        AsyncRunner::handle_data_event(receiver.try_recv().unwrap());
        assert_eq!(
            publications.try_recv().unwrap().ts_init(),
            initial.ts_init()
        );

        let request_id = UUID4::new();
        let client_id = ClientId::from("TEST-OKX");
        let params = Params::new([("test_param".to_string(), json!(17))].into());
        let (response_tx, mut responses) = tokio::sync::mpsc::unbounded_channel();
        msgbus::register_response_handler(
            &request_id,
            TypedHandler::from(move |envelope: &DataResponseEnvelope| {
                response_tx.send(envelope.clone()).unwrap();
            }),
        );

        if bulk {
            client
                .request_instruments(RequestInstruments::new(
                    None,
                    None,
                    Some(client_id),
                    None,
                    request_id,
                    UnixNanos::default(),
                    Some(params.clone()),
                ))
                .unwrap();
        } else {
            client
                .request_instrument(RequestInstrument::new(
                    id,
                    None,
                    None,
                    Some(client_id),
                    request_id,
                    UnixNanos::default(),
                    Some(params.clone()),
                ))
                .unwrap();
        }

        wait_until_async(
            || async { !state.instrument_queries.lock().await.is_empty() },
            Duration::from_secs(2),
        )
        .await;

        let mut update = initial_row;
        update["tickSz"] = json!(increment);
        let newer = parse(update, client.clock.get_time_ns());
        let changed = increment != "0.1";
        assert_eq!(apply(&newer), usize::from(changed));

        if changed {
            AsyncRunner::handle_data_event(receiver.try_recv().unwrap());
            assert_eq!(publications.try_recv().unwrap().ts_init(), newer.ts_init());
        }

        let engine_before_reply = if changed { &newer } else { &initial };
        assert_eq!(
            cache.borrow().instrument(&id).unwrap().ts_init(),
            engine_before_reply.ts_init()
        );
        assert_instrument_request_caches(&client, id, Some(&newer));

        gate.add_permits(1);
        let (published, event) = route_instrument_updates_before_response(&mut receiver).await;
        assert_eq!(published, if bulk { vec![fresh.id()] } else { vec![] });

        assert!(
            match &event {
                DataEvent::RequestFailed(failure) if partial => failure.request_id == request_id,
                DataEvent::ResponseEnvelope(envelope) if !partial =>
                    envelope.correlation_id() == &request_id,
                _ => false,
            },
            "unexpected request completion: {event:?}"
        );
        AsyncRunner::handle_data_event(event);

        let envelope = responses.try_recv().unwrap();
        assert_eq!(envelope.correlation_id(), &request_id);
        assert!(envelope.completed());

        if partial {
            assert!(
                envelope
                    .failure_reason()
                    .unwrap()
                    .starts_with("Failed to parse instrument SOL-USD:")
            );
        } else {
            assert_eq!(envelope.failure_reason(), None);
        }

        let response = envelope.response().unwrap();
        assert_eq!(response.client_id(), &client_id);
        assert_eq!(response.params(), Some(&params));
        assert_eq!((response.start(), response.end()), (None, None));

        let returned = match response {
            DataResponse::Instrument(response) if !bulk => {
                assert_eq!(response.instrument_id, id);
                &response.data
            }
            DataResponse::Instruments(response) if bulk => {
                assert_eq!(response.venue, client.venue());

                let [definition, fresh_reply] = response.data.as_slice() else {
                    panic!("expected two usable definitions, was {:?}", response.data);
                };

                let published = publications.try_recv().unwrap();
                assert!(fresh_reply.same_definition(&fresh));
                assert!(fresh_reply.ts_init() < newer.ts_init());
                assert_instrument_request_caches(&client, fresh.id(), Some(&published));

                for candidate in [&published, cache.borrow().instrument(&fresh.id()).unwrap()] {
                    assert!(candidate.same_definition(fresh_reply));
                    assert_eq!(candidate.ts_event(), fresh_reply.ts_event());
                    assert_eq!(candidate.ts_init(), fresh_reply.ts_init());
                }

                definition
            }
            other => panic!("expected instrument request payload, was {other:?}"),
        };

        for definition in [cache.borrow().instrument(&id).unwrap(), returned] {
            assert_eq!(definition.id(), id);
            assert_eq!(definition.price_increment(), Price::from(increment));
            assert_eq!(definition.ts_init(), newer.ts_init());
            assert_eq!(definition.ts_event(), newer.ts_event());
            assert!(definition.same_definition(&newer));
        }

        assert_instrument_request_caches(&client, id, Some(&newer));
        let symbol = id.symbol.inner();
        assert_eq!(client.http_client.inst_id_code(&symbol), None);
        assert_eq!(client.http_client.trade_quote_ccy_list(&symbol), None);
        assert_eq!(node.kernel().data_engine().response_count(), 1);
        assert!(responses.try_recv().is_err());
        assert!(publications.try_recv().is_err());
        wait_until_async(
            || async { client.command_tasks.all_finished() },
            Duration::from_secs(2),
        )
        .await;
        assert!(receiver.try_recv().is_err());

        let mut expected_query = HashMap::from([(
            "instType".to_string(),
            inst_type.as_ref().to_ascii_uppercase(),
        )]);

        if !bulk {
            expected_query.insert("instId".to_string(), id.symbol.to_string());
        }

        assert_eq!(*state.instrument_queries.lock().await, [expected_query]);
    }

    async fn route_instrument_updates_before_response(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ) -> (Vec<InstrumentId>, DataEvent) {
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut published = Vec::new();

            loop {
                let event = receiver.recv().await.unwrap();

                let DataEvent::Data(Data::Instrument(instrument)) = &event else {
                    return (published, event);
                };

                published.push(instrument.id());
                AsyncRunner::handle_data_event(event);
            }
        })
        .await
        .expect("instrument request timed out")
    }

    #[rstest]
    #[case::matching_swap(OKXInstrumentType::Swap, Some(&["BTC-USD_UM"][..]), false, true)]
    #[case::excluded_swap(OKXInstrumentType::Swap, Some(&["BTC-USD"][..]), false, false)]
    #[case::excluded_futures(OKXInstrumentType::Futures, Some(&["ETH-USD"][..]), false, false)]
    #[case::excluded_option(OKXInstrumentType::Option, Some(&["ETH-USD"][..]), false, false)]
    #[case::no_filter(OKXInstrumentType::Swap, None, false, true)]
    #[case::empty_filter(OKXInstrumentType::Swap, Some(&[][..]), false, true)]
    #[case::dated_matching_swap(OKXInstrumentType::Swap, Some(&["BTC-USD_UM"][..]), true, true)]
    #[case::dated_excluded_swap(OKXInstrumentType::Swap, Some(&["BTC-USD"][..]), true, false)]
    #[case::matching_event(OKXInstrumentType::Events, Some(&["BTC-HIT-MONTHLY"][..]), false, true)]
    #[case::matching_event_later_series(
        OKXInstrumentType::Events,
        Some(&["BTC-BETWEEN-DAILY", "BTC-HIT-MONTHLY"][..]),
        false,
        true
    )]
    #[case::excluded_event(OKXInstrumentType::Events, Some(&["BTC-ABOVE-DAILY"][..]), false, false)]
    #[case::events_no_filter(OKXInstrumentType::Events, None, false, true)]
    #[case::events_empty_filter(OKXInstrumentType::Events, Some(&[][..]), false, true)]
    #[tokio::test]
    async fn single_instrument_request_applies_family_filter(
        #[case] inst_type: OKXInstrumentType,
        #[case] families: Option<&[&str]>,
        #[case] dated: bool,
        #[case] accepted: bool,
    ) {
        let (filename, symbol, tick_size) = match inst_type {
            OKXInstrumentType::Swap => ("http_get_instruments_swap.json", "BTC-USD-SWAP", "0.1"),
            OKXInstrumentType::Futures => {
                ("http_get_instruments_futures.json", "BTC-USD-241220", "0.1")
            }
            OKXInstrumentType::Option => (
                "http_get_instruments_option.json",
                "BTC-USD-241217-92000-C",
                "0.0001",
            ),
            OKXInstrumentType::Events => (
                "http_get_instruments_swap.json",
                "BTC-ABOVE-DAILY-260224-1600-65000",
                "0.001",
            ),
            _ => panic!("no request fixture for {inst_type:?}"),
        };

        let mut definition = test_payload(filename)["data"][0].clone();
        if inst_type == OKXInstrumentType::Events {
            definition["instId"] = json!(symbol);
            definition["instType"] = json!("EVENTS");
            definition["seriesId"] = json!("BTC-HIT-MONTHLY");
            definition["instFamily"] = json!("BTC-ABOVE-DAILY");
            definition["quoteCcy"] = json!("USDT");
            definition["settleCcy"] = json!("USDT");
            definition["tickSz"] = json!(tick_size);
        } else if inst_type == OKXInstrumentType::Swap {
            definition["instFamily"] = json!("BTC-USD_UM");
        }

        let code = 10_458;
        definition["instIdCode"] = json!(code);
        definition["tradeQuoteCcyList"] = json!(["USDT"]);

        let event_series_payloads = if inst_type == OKXInstrumentType::Events {
            let mut wrong_series = definition.clone();
            wrong_series["instIdCode"] = json!(code + 1);
            let mut wrong_product = definition.clone();
            wrong_product["instType"] = json!("SWAP");
            wrong_product["instFamily"] = json!("BTC-BETWEEN-DAILY");
            wrong_product["seriesId"] = json!("BTC-BETWEEN-DAILY");
            let mut wrong_id = definition.clone();
            wrong_id["instId"] = json!("BTC-HIT-MONTHLY-260224-1600-67500");
            let payloads = HashMap::from([
                (
                    "BTC-BETWEEN-DAILY".to_string(),
                    json!({"code": "0", "msg": "", "data": [wrong_series, wrong_product]}),
                ),
                (
                    "BTC-HIT-MONTHLY".to_string(),
                    json!({"code": "0", "msg": "", "data": [wrong_id, definition]}),
                ),
            ]);
            definition["seriesId"] = json!("");
            payloads
        } else {
            HashMap::new()
        };

        let payload = json!({"code": "0", "msg": "", "data": [definition]});

        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(payload)),
            event_series_payloads,
            ..Default::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let mut client = OKXDataClient::new(
            *OKX_CLIENT_ID,
            OKXDataClientConfig {
                base_url_http: Some(format!("http://{addr}")),
                instrument_types: vec![inst_type],
                instrument_families: families.map(|families| {
                    families
                        .iter()
                        .map(|family| (*family).to_string())
                        .collect()
                }),
                ..Default::default()
            },
        )
        .unwrap();

        let instrument_id = format!("{symbol}.OKX").parse::<InstrumentId>().unwrap();
        let request_id = UUID4::new();
        let client_id = ClientId::from("REQUEST-CLIENT");
        let start = dated.then(|| "2026-02-01T00:00:00Z".parse().unwrap());
        let params = serde_json::from_value::<Params>(json!({"label": "single request"})).unwrap();

        let request = RequestInstrument::new(
            instrument_id,
            start,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        );

        client.request_instrument(request).unwrap();

        let (published, completion) = tokio::time::timeout(Duration::from_secs(2), async {
            match receiver.recv().await {
                Some(DataEvent::Data(Data::Instrument(instrument))) => {
                    (Some(*instrument), receiver.recv().await)
                }
                event => (None, event),
            }
        })
        .await
        .expect("instrument request timed out");

        client.disconnect().await.unwrap();

        let mut response_definition = None;

        match completion {
            Some(DataEvent::ResponseEnvelope(envelope)) if accepted => {
                assert!(envelope.completed());
                assert_eq!(envelope.correlation_id(), &request_id);

                let Some(DataResponse::Instrument(response)) = envelope.response() else {
                    panic!("expected a single instrument response");
                };

                assert_eq!(response.correlation_id, request_id);
                assert_eq!(response.client_id, client_id);
                assert_eq!(response.instrument_id, instrument_id);
                assert_eq!(response.start, datetime_to_unix_nanos(start));
                assert_eq!(response.end, None);
                assert_eq!(response.params, Some(params));
                assert_eq!(response.data.id(), instrument_id);
                assert_eq!(response.data.price_increment(), Price::from(tick_size));
                assert_eq!(response.data.size_increment(), Quantity::from("1"));
                response_definition = Some(response.data.clone());
            }
            Some(DataEvent::RequestFailed(failure)) if !accepted => {
                assert_eq!(failure.request_id, request_id);

                let reason = if inst_type == OKXInstrumentType::Events {
                    format!(
                        "fetch instrument from API: Instrument {instrument_id} not found in configured event series"
                    )
                } else {
                    format!(
                        "fetch instrument from API: Instrument {instrument_id} filtered out by instrument_families config"
                    )
                };

                assert_eq!(failure.reason, reason);
                assert!(failure.response.is_none());
            }
            event => panic!("unexpected instrument request completion: {event:?}"),
        }

        let raw_symbol = instrument_id.symbol.inner();
        let ws_instruments = client.public_ws().unwrap().instruments_snapshot();

        let definitions = [
            published,
            client.instruments_by_symbol.get_cloned(&raw_symbol),
            client.http_client.get_instrument(&raw_symbol),
            ws_instruments.get(&raw_symbol).cloned(),
        ];

        let expected_id = (accepted && !dated).then_some(instrument_id);

        for definition in definitions {
            assert_eq!(definition.as_ref().map(Instrument::id), expected_id);

            if let Some(definition) = definition {
                let expected = response_definition.as_ref().unwrap();
                assert_eq!(definition.ts_init(), expected.ts_init());
                assert!(definition.same_definition(expected));
            }
        }

        assert_eq!(
            client.http_client.inst_id_code(&raw_symbol),
            (accepted && !dated).then_some(code)
        );
        assert_eq!(
            client.http_client.trade_quote_ccy_list(&raw_symbol),
            (accepted && !dated).then(|| vec![Ustr::from("USDT")])
        );
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        let queries = state.instrument_queries.lock().await;
        assert_instrument_family_queries(&queries, inst_type, families, symbol);
    }

    #[rstest]
    #[case::single_events(OKXInstrumentType::Events, false, None)]
    #[case::single_swap(OKXInstrumentType::Swap, false, None)]
    #[case::bulk_swap(OKXInstrumentType::Swap, true, None)]
    #[case::bulk_swap_family(OKXInstrumentType::Swap, true, Some("BTC-USD"))]
    #[tokio::test]
    async fn bounded_instrument_request_leaves_live_caches_unchanged(
        #[case] inst_type: OKXInstrumentType,
        #[case] bulk: bool,
        #[case] family: Option<&str>,
        #[values((Some("2026-12-26T22:00:00Z"), None), (None, Some("2026-12-26T23:00:00Z")))]
        bounds: (Option<&str>, Option<&str>),
        #[values(false, true)] preloaded: bool,
    ) {
        let (fixture, cached_tick, fresh_tick, lot_size, fresh_code, fresh_currencies) =
            match inst_type {
                OKXInstrumentType::Events => (
                    "http_get_instruments_events.json",
                    "0.005",
                    "0.001",
                    "0.1",
                    631_644,
                    None,
                ),
                OKXInstrumentType::Swap => (
                    "http_get_instruments_swap.json",
                    "0.5",
                    "0.1",
                    "1",
                    10_458,
                    Some(vec![Ustr::from("USDC"), Ustr::from("USDT")]),
                ),
                _ => unreachable!(),
            };

        let mut fresh = test_payload(fixture)["data"][0].clone();
        fresh["tradeQuoteCcyList"] = json!(fresh_currencies.clone().unwrap_or_default());
        let symbol = Ustr::from(fresh["instId"].as_str().unwrap());
        let instrument_id = parse_instrument_id(symbol);

        let cached_code = fresh_code + 1;
        let cached_currencies = fresh_currencies.as_ref().map(|_| vec![Ustr::from("USD")]);
        let mut initial = fresh.clone();
        initial["tickSz"] = json!(cached_tick);
        initial["instIdCode"] = json!(cached_code);
        initial["tradeQuoteCcyList"] = json!(cached_currencies.clone().unwrap_or_default());
        let mut cached_wire: OKXInstrument = serde_json::from_value(initial.clone()).unwrap();
        cached_wire.inst_id_code = None;
        cached_wire.trade_quote_ccy_list.clear();
        let cached = parse_instrument_any(&cached_wire, None, None, UnixNanos::from(1))
            .unwrap()
            .unwrap();

        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(
                json!({"code": "0", "msg": "", "data": [initial]}),
            )),
            ..Default::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let mut client = OKXDataClient::new(
            *OKX_CLIENT_ID,
            OKXDataClientConfig {
                base_url_http: Some(format!("http://{addr}")),
                instrument_types: vec![inst_type],
                instrument_families: family.map(|value| vec![value.to_string()]),
                ..Default::default()
            },
        )
        .unwrap();

        if preloaded {
            client
                .http_client
                .request_instrument(instrument_id)
                .await
                .unwrap();

            // Seed definitions without duplicating metadata so the HTTP lookups read the side caches
            assert_eq!(
                apply_instrument_definitions(
                    std::slice::from_ref(&cached),
                    &client.instruments_by_symbol,
                    &client.http_client,
                    client.ws_public.as_ref(),
                    client.ws_business.as_ref(),
                    &client.data_sender,
                ),
                1,
            );
            assert!(matches!(
                receiver.try_recv(),
                Ok(DataEvent::Data(Data::Instrument(instrument))) if instrument.id() == instrument_id
            ));
        }

        let cached_before = preloaded.then_some(&cached);
        let code_before = preloaded.then_some(cached_code);
        let currencies_before = cached_currencies.filter(|_| preloaded);
        assert_instrument_request_caches(&client, instrument_id, cached_before);
        assert_eq!(client.http_client.inst_id_code(&symbol), code_before);
        assert_eq!(
            client.http_client.trade_quote_ccy_list(&symbol),
            currencies_before,
        );

        *state.instruments_payload.lock().await = json!({"code": "0", "msg": "", "data": [fresh]});
        let request_id = UUID4::new();
        let client_id = ClientId::from("REQUEST-CLIENT");
        let start = bounds.0.map(|value| value.parse().unwrap());
        let end = bounds.1.map(|value| value.parse().unwrap());
        let params = serde_json::from_value::<Params>(json!({"label": "bounded"})).unwrap();

        let request = |request_id, start, end, params| {
            if bulk {
                client.request_instruments(RequestInstruments::new(
                    start,
                    end,
                    Some(client_id),
                    None,
                    request_id,
                    UnixNanos::default(),
                    params,
                ))
            } else {
                client.request_instrument(RequestInstrument::new(
                    instrument_id,
                    start,
                    end,
                    Some(client_id),
                    request_id,
                    UnixNanos::default(),
                    params,
                ))
            }
            .unwrap();
        };

        state.instrument_queries.lock().await.clear();
        request(request_id, start, end, Some(params.clone()));

        let reply = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("bounded request timed out");

        let Some(DataEvent::ResponseEnvelope(envelope)) = reply else {
            panic!("expected bounded response without publication, was {reply:?}");
        };

        let response = envelope.response().expect("instrument request payload");
        let definition = match response {
            DataResponse::Instrument(response) if !bulk => {
                assert_eq!(response.instrument_id, instrument_id);
                &response.data
            }
            DataResponse::Instruments(response) if bulk => {
                assert_eq!(response.venue, instrument_id.venue);

                let [definition] = response.data.as_slice() else {
                    panic!("expected one instrument in the bulk response");
                };

                definition
            }
            _ => panic!("unexpected instrument response: {response:?}"),
        };

        assert!(envelope.completed());
        assert_eq!(envelope.correlation_id(), &request_id);
        assert_eq!(response.correlation_id(), &request_id);
        assert_eq!(response.client_id(), &client_id);
        assert_eq!(response.start(), datetime_to_unix_nanos(start));
        assert_eq!(response.end(), datetime_to_unix_nanos(end));
        assert_eq!(response.params(), Some(&params));
        assert_eq!(definition.id(), instrument_id);
        assert_eq!(definition.price_increment(), Price::from(fresh_tick));
        assert_eq!(definition.size_increment(), Quantity::from(lot_size));
        let info = definition.info().unwrap();
        assert_eq!(info.get_u64("inst_id_code"), Some(fresh_code));
        assert_eq!(
            info.get("okx_trade_quote_ccy_list"),
            fresh_currencies
                .as_ref()
                .map(|currencies| json!(currencies))
                .as_ref(),
        );
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
        assert_instrument_request_caches(&client, instrument_id, cached_before);
        assert_eq!(
            (
                client.http_client.inst_id_code(&symbol),
                client.http_client.trade_quote_ccy_list(&symbol),
            ),
            (code_before, currencies_before),
        );

        if bulk {
            let mut expected_query = HashMap::from([("instType".to_string(), "SWAP".to_string())]);
            if let Some(family) = family {
                expected_query.insert("instFamily".to_string(), family.to_string());
            }

            assert_eq!(&*state.instrument_queries.lock().await, &[expected_query]);
        }

        let live_id = UUID4::new();
        request(live_id, None, None, None);

        let (publication, reply) = tokio::time::timeout(Duration::from_secs(2), async {
            (receiver.recv().await, receiver.recv().await)
        })
        .await
        .expect("live request timed out");

        let Some(DataEvent::Data(Data::Instrument(published))) = publication else {
            panic!("expected live instrument publication, was {publication:?}");
        };

        let Some(DataEvent::ResponseEnvelope(envelope)) = reply else {
            panic!("expected live response, was {reply:?}");
        };

        let live_response = envelope
            .response()
            .expect("live instrument request payload");

        let live_definition = match live_response {
            DataResponse::Instrument(response) if !bulk => &response.data,
            DataResponse::Instruments(response) if bulk => {
                let [definition] = response.data.as_slice() else {
                    panic!("expected one instrument in the live bulk response");
                };

                definition
            }
            _ => panic!("unexpected live instrument response: {live_response:?}"),
        };

        assert!(envelope.completed());
        assert_eq!(envelope.correlation_id(), &live_id);
        assert_eq!(live_response.correlation_id(), &live_id);
        assert_eq!(live_response.client_id(), &client_id);
        assert_eq!((live_response.start(), live_response.end()), (None, None));
        assert!(live_definition.same_definition(definition));
        assert!(published.same_definition(live_definition));
        assert_eq!(published.ts_init(), live_definition.ts_init());
        assert_instrument_request_caches(&client, instrument_id, Some(live_definition));

        client.http_client.cache_instrument(cached);
        assert_eq!(client.http_client.inst_id_code(&symbol), Some(fresh_code));
        assert_eq!(
            client.http_client.trade_quote_ccy_list(&symbol),
            fresh_currencies
        );
        client.disconnect().await.unwrap();
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
    }

    #[rstest]
    #[case::unset_filter(None)]
    #[case::empty_filter(Some(vec![]))]
    #[tokio::test]
    async fn event_request_retains_series_through_partial_settlement(
        #[case] instrument_families: Option<Vec<String>>,
    ) {
        let mut payload = test_payload("http_get_instruments_events.json");
        let raw = serde_json::from_value(payload["data"][0].clone()).unwrap();
        let initial = parse_instrument_any(&raw, None, None, UnixNanos::from(10))
            .unwrap()
            .unwrap();
        let row = payload["data"][0].as_object_mut().unwrap();
        row.remove("seriesId");
        row.insert("tickSz".to_string(), json!("0.005"));

        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(payload)),
            ..Default::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let mut client = OKXDataClient::new(
            *OKX_CLIENT_ID,
            OKXDataClientConfig {
                base_url_http: Some(format!("http://{addr}")),
                instrument_types: vec![OKXInstrumentType::Events],
                instrument_families,
                ..Default::default()
            },
        )
        .unwrap();

        let id = initial.id();
        let symbol = id.symbol.inner();
        let request_id = UUID4::new();

        apply_instrument_definitions(
            std::slice::from_ref(&initial),
            &client.instruments_by_symbol,
            &client.http_client,
            client.ws_public.as_ref(),
            client.ws_business.as_ref(),
            &client.data_sender,
        );
        assert_eq!(instrument_events(&mut receiver).len(), 1);

        client
            .request_instrument(RequestInstrument::new(
                id,
                None,
                None,
                Some(*OKX_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        let (published, completion) = tokio::time::timeout(Duration::from_secs(2), async {
            (receiver.recv().await, receiver.recv().await)
        })
        .await
        .expect("event request timed out");

        let Some(DataEvent::Data(Data::Instrument(published))) = published else {
            panic!("expected changed event definition");
        };

        let Some(DataEvent::ResponseEnvelope(envelope)) = completion else {
            panic!("expected correlated event response");
        };

        let Some(DataResponse::Instrument(response)) = envelope.response() else {
            panic!("expected single instrument response");
        };

        assert_eq!(envelope.correlation_id(), &request_id);
        assert!(envelope.completed());
        assert_eq!(response.instrument_id, id);
        assert_event_definition(
            &response.data,
            Some("BTC-UPDOWN-5MIN"),
            631_644,
            "0.005",
            "Live",
        );
        assert!(published.same_definition(&response.data));
        assert_eq!(published.ts_init(), response.data.ts_init());
        assert_instrument_request_caches(&client, id, Some(&published));

        let settlement = test_payload("ws_instruments_events.json")["data"][0].clone();
        let received_at = UnixNanos::from(published.ts_init().as_u64() + 1);
        handle_instruments_message(
            &client.data_sender,
            &client.instruments_by_symbol,
            &client.http_client,
            &client.config,
            client.ws_public.as_ref(),
            client.ws_business.as_ref(),
            OKXWsInbound::Timestamped {
                message: ws_instruments_message(settlement),
                received_at,
            },
        );

        let DataEvent::Data(Data::Instrument(settling)) = receiver.try_recv().unwrap() else {
            panic!("expected settlement definition");
        };

        let DataEvent::Data(Data::InstrumentStatus(status)) = receiver.try_recv().unwrap() else {
            panic!("expected settlement status");
        };

        assert_event_definition(
            &settling,
            Some("BTC-UPDOWN-5MIN"),
            631_644,
            "0.001",
            "Settling",
        );
        assert_eq!(settling.ts_init(), received_at);
        assert_instrument_request_caches(&client, id, Some(&settling));
        assert_eq!(
            status,
            InstrumentStatus::new(
                id,
                MarketStatusAction::NotAvailableForTrading,
                received_at,
                received_at,
                None,
                None,
                Some(false),
                None,
                None,
            )
        );
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        let queries = state.instrument_queries.lock().await;
        assert_instrument_family_queries(
            &queries,
            OKXInstrumentType::Events,
            None,
            symbol.as_str(),
        );
        client.disconnect().await.unwrap();
    }

    #[rstest]
    #[case::cold(None, Some(""), 631_644, None, 631_644, "0.005")]
    #[case::warm(Some(10), Some(""), 631_644, Some("BTC-UPDOWN-5MIN"), 631_644, "0.005")]
    #[case::explicit(
        Some(10),
        Some("ETH-UPDOWN-5MIN"),
        631_644,
        Some("ETH-UPDOWN-5MIN"),
        631_644,
        "0.005"
    )]
    #[case::conflicting_code(Some(10), None, 631_645, None, 631_645, "0.005")]
    #[case::stale(
        Some(u64::MAX),
        Some(""),
        631_644,
        Some("BTC-UPDOWN-5MIN"),
        631_644,
        "0.001"
    )]
    #[tokio::test]
    async fn exact_event_http_request_applies_cached_series(
        #[case] cached_at: Option<u64>,
        #[case] wire_series: Option<&str>,
        #[case] wire_code: u64,
        #[case] expected_series: Option<&str>,
        #[case] expected_code: u64,
        #[case] expected_tick: &str,
    ) {
        let mut payload = test_payload("http_get_instruments_events.json");
        let raw: OKXInstrument = serde_json::from_value(payload["data"][0].clone()).unwrap();
        let id = parse_instrument_id(raw.inst_id);
        let row = payload["data"][0].as_object_mut().unwrap();
        if let Some(series) = wire_series {
            row.insert("seriesId".to_string(), json!(series));
        } else {
            row.remove("seriesId");
        }

        row.insert("instIdCode".to_string(), json!(wire_code));
        row.insert("instFamily".to_string(), json!("BTC-UPDOWN-5MIN"));
        row.insert("tickSz".to_string(), json!("0.005"));

        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(payload)),
            ..Default::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let http = refresh_http_client(addr);

        if let Some(cached_at) = cached_at {
            let initial = parse_instrument_any(&raw, None, None, UnixNanos::from(cached_at))
                .unwrap()
                .unwrap();
            http.cache_instrument(initial);
        }

        let returned = http.request_instrument(id).await.unwrap();
        let cached = http.get_instrument(&raw.inst_id).unwrap();

        assert_event_definition(
            &returned,
            expected_series,
            expected_code,
            expected_tick,
            "Live",
        );
        assert!(cached.same_definition(&returned));
        assert_eq!(cached.ts_init(), returned.ts_init());
        assert_eq!(http.inst_id_code(&raw.inst_id), Some(expected_code));

        if cached_at == Some(u64::MAX) {
            assert_eq!(returned.ts_init(), UnixNanos::from(u64::MAX));
        }

        let queries = state.instrument_queries.lock().await;
        assert_instrument_family_queries(
            &queries,
            OKXInstrumentType::Events,
            None,
            raw.inst_id.as_str(),
        );
    }

    fn assert_event_definition(
        definition: &InstrumentAny,
        expected_series: Option<&str>,
        expected_code: u64,
        expected_tick: &str,
        expected_state: &str,
    ) {
        let InstrumentAny::BinaryOption(option) = definition else {
            panic!("expected binary option");
        };

        assert_eq!(
            option.id,
            InstrumentId::from("BTC-UPDOWN-5MIN-261226-2235-2240.OKX")
        );
        assert_eq!(option.price_increment, Price::from(expected_tick));
        assert_eq!(option.size_increment, Quantity::from("0.1"));
        assert_eq!(option.description, expected_series.map(Ustr::from));
        let info = option.info().unwrap();
        assert_eq!(info.get_str("series_id"), expected_series);
        assert_eq!(info.get_u64("inst_id_code"), Some(expected_code));
        assert_eq!(info.get_str("state"), Some(expected_state));
    }

    fn assert_instrument_request_caches(
        client: &OKXDataClient,
        id: InstrumentId,
        expected: Option<&InstrumentAny>,
    ) {
        let symbol = id.symbol.inner();

        for cached in [
            client.instruments_by_symbol.get_cloned(&symbol),
            client.http_client.get_instrument(&symbol),
            client
                .public_ws()
                .unwrap()
                .instruments_snapshot()
                .get(&symbol)
                .cloned(),
            client
                .business_ws()
                .unwrap()
                .instruments_snapshot()
                .get(&symbol)
                .cloned(),
        ] {
            assert_eq!(
                cached.as_ref().map(Instrument::id),
                expected.map(Instrument::id),
            );

            if let (Some(cached), Some(expected)) = (cached, expected) {
                assert!(cached.same_definition(expected));
                assert_eq!(cached.ts_event(), expected.ts_event());
                assert_eq!(cached.ts_init(), expected.ts_init());
            }
        }
    }

    fn assert_instrument_family_queries(
        queries: &[HashMap<String, String>],
        inst_type: OKXInstrumentType,
        families: Option<&[&str]>,
        symbol: &str,
    ) {
        if inst_type == OKXInstrumentType::Events
            && let Some(series_ids) = families.filter(|series| !series.is_empty())
        {
            assert_eq!(queries.len(), series_ids.len());

            for (query, series_id) in queries.iter().zip(series_ids) {
                assert_eq!(query.len(), 2);
                assert_eq!(query.get("instType").map(String::as_str), Some("EVENTS"));
                assert_eq!(query.get("seriesId").map(String::as_str), Some(*series_id));
            }

            return;
        }

        assert_eq!(queries.len(), 1);
        let query = &queries[0];
        let wire_type = inst_type.as_ref().to_ascii_uppercase();
        assert_eq!(
            query.get("instType").map(String::as_str),
            Some(wire_type.as_str())
        );
        assert_eq!(query.get("instId").map(String::as_str), Some(symbol));
        assert_eq!(
            query.get("instFamily").map(String::as_str),
            (inst_type == OKXInstrumentType::Option).then_some("BTC-USD")
        );
        assert_eq!(
            query.get("seriesId").map(String::as_str),
            (inst_type == OKXInstrumentType::Events).then_some("BTC-HIT-MONTHLY")
        );
    }

    #[rstest]
    #[case::default(vec![], OKXInstrumentType::Spot)]
    #[case::mixed(vec![OKXInstrumentType::Margin, OKXInstrumentType::Spot], OKXInstrumentType::Spot)]
    #[case::margin(vec![OKXInstrumentType::Margin], OKXInstrumentType::Margin)]
    #[tokio::test]
    async fn single_instrument_request_selects_product(
        #[case] instrument_types: Vec<OKXInstrumentType>,
        #[case] expected: OKXInstrumentType,
    ) {
        let mut payload = instrument_payload(expected);
        let row = &mut payload["data"][0];
        let id = parse_instrument_id(Ustr::from(row["instId"].as_str().unwrap()));
        row["instIdCode"] = json!(20459);

        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(payload)),
            ..Default::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let mut client = OKXDataClient::new(
            *OKX_CLIENT_ID,
            OKXDataClientConfig {
                instrument_types,
                base_url_http: Some(format!("http://{addr}")),
                ..Default::default()
            },
        )
        .unwrap();

        let request_id = UUID4::new();
        let client_id = ClientId::from("REQUEST-CLIENT");
        let params = Params::new([("label".to_string(), json!("request"))].into());

        let request = RequestInstrument::new(
            id,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        );

        client.request_instrument(request).unwrap();

        let (publication, completion) = tokio::time::timeout(Duration::from_secs(2), async {
            (receiver.recv().await, receiver.recv().await)
        })
        .await
        .unwrap();

        client.disconnect().await.unwrap();

        let Some(DataEvent::Data(Data::Instrument(published))) = publication else {
            panic!("expected instrument, received {publication:?}");
        };

        let Some(DataEvent::ResponseEnvelope(envelope)) = completion else {
            panic!("expected response, received {completion:?}");
        };

        let Some(DataResponse::Instrument(response)) = envelope.response() else {
            panic!("expected a single instrument response");
        };

        let queries = state.instrument_queries.lock().await;
        assert_instrument_family_queries(&queries, expected, None, id.symbol.as_str());
        assert!(envelope.completed());
        assert_eq!(envelope.correlation_id(), &request_id);
        assert_eq!(envelope.failure_reason(), None);
        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.client_id, client_id);
        assert_eq!(response.instrument_id, id);
        assert_eq!((response.start, response.end), (None, None));
        assert_eq!(response.params, Some(params));
        assert_eq!(response.data.id(), id);
        assert_eq!(response.data.price_increment(), Price::from("0.1"));
        assert_eq!(response.data.size_increment(), Quantity::from("0.00000001"));
        assert!(published.same_definition(&response.data));
        assert_eq!(published.ts_init(), response.data.ts_init());
        assert_instrument_request_caches(&client, id, Some(&response.data));
        assert_eq!(
            client.http_client.inst_id_code(&id.symbol.inner()),
            Some(20459)
        );
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    #[case::default(vec![], false)]
    #[case::spot(vec![OKXInstrumentType::Spot], true)]
    #[case::mixed(vec![OKXInstrumentType::Margin, OKXInstrumentType::Spot], true)]
    #[tokio::test]
    async fn single_instrument_request_rejects_margin_for_spot(
        #[case] instrument_types: Vec<OKXInstrumentType>,
        #[case] preloaded: bool,
        #[values(false, true)] bounded: bool,
    ) {
        let state = margin_refresh_state();
        let addr = start_refresh_server(state.clone()).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let mut client = OKXDataClient::new(
            *OKX_CLIENT_ID,
            OKXDataClientConfig {
                instrument_types,
                base_url_http: Some(format!("http://{addr}")),
                ..Default::default()
            },
        )
        .unwrap();

        let id = InstrumentId::from("BTC-USDT.OKX");
        let symbol = id.symbol.inner();
        let spot = test_payload("http_get_instruments_spot_group_id.json");
        let mut initial: OKXInstrument = serde_json::from_value(spot["data"][0].clone()).unwrap();
        initial.tick_sz = "0.5".to_string();
        initial.trade_quote_ccy_list = vec![Ustr::from("USD")];
        let ts_init = UnixNanos::from(1);
        let metadata = InstrumentMetadata::new(&initial, ts_init);
        // Seed definitions without duplicating metadata so the HTTP lookups read the side caches
        initial.inst_id_code = None;
        initial.trade_quote_ccy_list.clear();
        let mut cached = parse_instrument_any(&initial, None, None, ts_init)
            .unwrap()
            .unwrap();

        if preloaded {
            apply_instrument_response(
                std::slice::from_mut(&mut cached),
                metadata,
                &client.instruments_by_symbol,
                &client.http_client,
                client.ws_public.as_ref(),
                client.ws_business.as_ref(),
                &client.data_sender,
            );
            assert!(matches!(
                receiver.try_recv(),
                Ok(DataEvent::Data(Data::Instrument(instrument))) if instrument.id() == id
            ));
        }

        let request_id = UUID4::new();
        let start = bounded.then(|| "2026-12-26T22:00:00Z".parse().unwrap());

        let request = RequestInstrument::new(
            id,
            start,
            None,
            Some(*OKX_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        );

        client.request_instrument(request).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap();
        client.disconnect().await.unwrap();

        let Some(DataEvent::RequestFailed(failure)) = event else {
            panic!("expected instrument request failure, was {event:?}");
        };

        let queries = state.instrument_queries.lock().await;
        assert_instrument_family_queries(&queries, OKXInstrumentType::Spot, None, symbol.as_str());
        assert_eq!(failure.request_id, request_id);
        assert!(failure.response.is_none());
        assert!(
            failure
                .reason
                .contains("expected instrument type Spot for BTC-USDT.OKX, received Margin"),
            "{}",
            failure.reason
        );
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
        assert_instrument_request_caches(&client, id, preloaded.then_some(&cached));
        assert_eq!(
            client.http_client.inst_id_code(&symbol),
            preloaded.then_some(1_000_000_000)
        );
        assert_eq!(
            client.http_client.trade_quote_ccy_list(&symbol),
            preloaded.then(|| vec![Ustr::from("USD")])
        );
    }

    #[tokio::test]
    async fn http_instrument_request_infers_spot_for_margin_row() {
        let state = margin_refresh_state();
        let addr = start_refresh_server(state.clone()).await;
        let http = refresh_http_client(addr);
        let id = InstrumentId::from("BTC-USDT.OKX");
        let symbol = id.symbol.inner();

        let returned = http.request_instrument(id).await.unwrap();
        let cached = http.get_instrument(&symbol).unwrap();

        let queries = state.instrument_queries.lock().await;
        assert_instrument_family_queries(&queries, OKXInstrumentType::Spot, None, symbol.as_str());
        assert_eq!(returned.id(), id);
        assert_eq!(returned.price_increment(), Price::from("0.1"));
        assert_eq!(returned.size_increment(), Quantity::from("0.00000001"));
        assert!(cached.same_definition(&returned));
        assert_eq!(cached.ts_init(), returned.ts_init());
        assert_eq!(http.inst_id_code(&symbol), Some(3));
        assert_eq!(
            http.trade_quote_ccy_list(&symbol),
            Some(vec![Ustr::from("USDT")])
        );
    }

    #[rstest]
    #[case::wrong_symbol(
        vec![OKXInstrumentType::Spot],
        OKXInstrumentType::Spot,
        "ETH-USDC.OKX",
        "expected instrument ETH-USDC.OKX, received BTC-USDC.OKX"
    )]
    #[case::wrong_product(
        vec![OKXInstrumentType::Margin],
        OKXInstrumentType::Margin,
        "BTC-USDC.OKX",
        "expected instrument type Margin for BTC-USDC.OKX, received Spot"
    )]
    #[case::excluded_spot(
        vec![OKXInstrumentType::Margin, OKXInstrumentType::Swap],
        OKXInstrumentType::Spot,
        "BTC-USDC.OKX",
        "Instrument BTC-USDC.OKX type Spot not in configured types [Margin, Swap]"
    )]
    #[tokio::test]
    async fn mismatched_instrument_request_rejects_definition_and_metadata(
        #[case] instrument_types: Vec<OKXInstrumentType>,
        #[case] inst_type: OKXInstrumentType,
        #[case] symbol: &str,
        #[case] reason: &str,
    ) {
        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(test_payload(
                "http_get_instruments_spot_usdc.json",
            ))),
            ..Default::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let client = OKXDataClient::new(
            *OKX_CLIENT_ID,
            OKXDataClientConfig {
                instrument_types,
                base_url_http: Some(format!("http://{addr}")),
                ..Default::default()
            },
        )
        .unwrap();

        let requested = InstrumentId::from(symbol);
        let returned = InstrumentId::from("BTC-USDC.OKX");
        let request_id = UUID4::new();

        client
            .request_instrument(RequestInstrument::new(
                requested,
                None,
                None,
                Some(*OKX_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("instrument request timed out");

        let Some(DataEvent::RequestFailed(failure)) = event else {
            panic!("expected instrument request failure, was {event:?}");
        };

        assert_eq!(failure.request_id, request_id);
        assert!(failure.response.is_none());
        assert!(failure.reason.contains(reason), "{}", failure.reason);
        let queries = state.instrument_queries.lock().await;
        assert_instrument_family_queries(&queries, inst_type, None, requested.symbol.as_str());
        drop(queries);
        assert_instrument_request_caches(&client, requested, None);
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        for symbol in [requested.symbol.inner(), returned.symbol.inner()] {
            assert!(client.instruments_by_symbol.get_cloned(&symbol).is_none());
            assert!(client.http_client.get_instrument(&symbol).is_none());
            assert_eq!(client.http_client.inst_id_code(&symbol), None);
            assert_eq!(client.http_client.trade_quote_ccy_list(&symbol), None);
        }

        if requested == returned {
            return;
        }

        let error = client
            .http_client
            .request_instrument(requested)
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<OKXInstrumentDefinitionError>()
                .is_some()
        );
        assert!(
            client
                .http_client
                .get_instrument(&returned.symbol.inner())
                .is_none()
        );
    }

    #[tokio::test]
    async fn late_http_lookup_returns_the_newer_definition() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));

        let state = RefreshServerState {
            gate_instruments: Some(Arc::clone(&gate)),
            ..spot_refresh_state()
        };

        let addr = start_refresh_server(state.clone()).await;
        let http = refresh_http_client(addr);
        let id = InstrumentId::from("BTC-USD.OKX");
        let lookup = http.request_instrument(id);

        let stream_update = async {
            wait_until_async(
                || async { !state.instrument_queries.lock().await.is_empty() },
                Duration::from_secs(2),
            )
            .await;
            let mut update = test_payload("http_get_instruments_spot.json")["data"][0].clone();
            update["tickSz"] = json!("0.5");
            let raw = serde_json::from_value::<OKXInstrument>(update).unwrap();
            let ts_init = get_atomic_clock_realtime().get_time_ns();
            let instrument = parse_instrument_any(&raw, None, None, ts_init)
                .unwrap()
                .unwrap();
            http.cache_instrument(instrument);
            gate.add_permits(1);
            ts_init
        };

        let (returned, ts_init) = tokio::join!(lookup, stream_update);
        let returned = returned.unwrap();
        let cached = http.get_instrument(&id.symbol.inner()).unwrap();
        for instrument in [returned, cached] {
            assert_eq!(instrument.id(), id);
            assert_eq!(instrument.ts_init(), ts_init);
            assert_eq!(instrument.price_increment(), Price::from("0.5"));
        }
    }

    #[rstest]
    #[case::reset(DataTaskBoundary::Reset)]
    #[case::dispose(DataTaskBoundary::Dispose)]
    #[case::repeated_stop(DataTaskBoundary::RepeatedStop)]
    #[tokio::test]
    async fn lifecycle_boundary_terminates_owned_data_task(#[case] boundary: DataTaskBoundary) {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let mut client = OKXDataClient::new(*OKX_CLIENT_ID, OKXDataClientConfig::default())
            .expect("data client");

        if matches!(boundary, DataTaskBoundary::RepeatedStop) {
            client.stop().expect("initial stop");
        }

        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
        let signal = DropSignal(Some(drop_tx));
        client.spawn_ws(
            async move {
                let _signal = signal;
                std::future::pending::<anyhow::Result<()>>().await
            },
            "pending lifecycle task",
        );

        match boundary {
            DataTaskBoundary::Reset => client.reset().expect("reset"),
            DataTaskBoundary::Dispose => client.dispose().expect("dispose"),
            DataTaskBoundary::RepeatedStop => client.stop().expect("repeated stop"),
        }

        tokio::time::timeout(Duration::from_secs(1), drop_rx)
            .await
            .expect("lifecycle boundary must drop the owned task")
            .expect("drop signal");
        terminate_tasks(&client.tasks, "test data client")
            .await
            .expect("data task terminated");
        assert!(client.tasks.is_empty());
    }

    #[rstest]
    #[case::stop("stop")]
    #[case::disconnect("disconnect")]
    #[case::reset("reset")]
    #[tokio::test]
    async fn shutdown_completes_gated_instrument_requests(#[case] boundary: &str) {
        let (mut client, mut receiver, state, gate) = gated_spot_instrument_requests().await;

        let instrument_id = InstrumentId::from("BTC-USD.OKX");
        let single_id = UUID4::new();
        let bulk_id = UUID4::new();

        let request_single = |request_id| {
            RequestInstrument::new(
                instrument_id,
                None,
                None,
                Some(*OKX_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                None,
            )
        };

        let request_bulk = |request_id| {
            RequestInstruments::new(
                None,
                None,
                Some(*OKX_CLIENT_ID),
                None,
                request_id,
                UnixNanos::default(),
                None,
            )
        };

        client
            .request_instrument(request_single(single_id))
            .unwrap();
        client.request_instruments(request_bulk(bulk_id)).unwrap();
        wait_until_async(
            || async { state.instrument_queries.lock().await.len() == 2 },
            Duration::from_secs(2),
        )
        .await;

        match boundary {
            "stop" => client.stop().unwrap(),
            "disconnect" => client.disconnect().await.unwrap(),
            "reset" => client.reset().unwrap(),
            _ => unreachable!(),
        }

        assert!(
            client
                .request_instrument(request_single(UUID4::new()))
                .is_err()
        );
        assert!(
            client
                .request_instruments(request_bulk(UUID4::new()))
                .is_err()
        );

        let mut completed = AHashSet::new();

        for _ in 0..2 {
            let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap();

            let Some(DataEvent::RequestFailed(failure)) = event else {
                panic!("expected cancellation before HTTP completed, was {event:?}");
            };

            completed.insert(failure.request_id);
            assert_eq!(failure.reason, "OKX instrument request cancelled");
            assert!(failure.response.is_none());
        }

        gate.add_permits(2);
        client.disconnect().await.unwrap();

        assert_eq!(completed, AHashSet::from_iter([single_id, bulk_id]));
        assert_eq!(state.instrument_queries.lock().await.len(), 2);
        assert!(client.command_tasks.is_empty());
        assert_instrument_request_caches(&client, instrument_id, None);
        let symbol = instrument_id.symbol.inner();
        assert_eq!(client.http_client.inst_id_code(&symbol), None);
        assert_eq!(client.http_client.trade_quote_ccy_list(&symbol), None);
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
    }

    #[rstest]
    #[case::single(false)]
    #[case::bulk(true)]
    #[tokio::test]
    async fn instrument_request_completed_before_stop_stays_successful(#[case] bulk: bool) {
        let (mut client, mut receiver, state, gate) = gated_spot_instrument_requests().await;

        let request_id = UUID4::new();
        let instrument_id = InstrumentId::from("BTC-USD.OKX");
        let client_id = ClientId::from("OKX-DATA-REQUEST");
        let params = Params::new([("purpose".to_string(), json!("completion"))].into());

        if bulk {
            client
                .request_instruments(RequestInstruments::new(
                    None,
                    None,
                    Some(client_id),
                    None,
                    request_id,
                    UnixNanos::default(),
                    Some(params.clone()),
                ))
                .unwrap();
        } else {
            client
                .request_instrument(RequestInstrument::new(
                    instrument_id,
                    None,
                    None,
                    Some(client_id),
                    request_id,
                    UnixNanos::default(),
                    Some(params.clone()),
                ))
                .unwrap();
        }

        wait_until_async(
            || async { state.instrument_queries.lock().await.len() == 1 },
            Duration::from_secs(2),
        )
        .await;
        gate.add_permits(1);

        let (publication, completion) = tokio::time::timeout(Duration::from_secs(2), async {
            (receiver.recv().await, receiver.recv().await)
        })
        .await
        .unwrap();

        client.stop().unwrap();
        client.disconnect().await.unwrap();

        let Some(DataEvent::Data(Data::Instrument(published))) = publication else {
            panic!("expected live definition, was {publication:?}");
        };

        let Some(DataEvent::ResponseEnvelope(envelope)) = completion else {
            panic!("expected success before stop, was {completion:?}");
        };

        let response = envelope.response().unwrap();
        let definition = match response {
            DataResponse::Instrument(response) if !bulk => {
                assert_eq!(response.instrument_id, instrument_id);
                &response.data
            }
            DataResponse::Instruments(response) if bulk => {
                assert_eq!(response.venue, instrument_id.venue);

                let [definition] = response.data.as_slice() else {
                    panic!("expected one instrument");
                };

                definition
            }
            _ => panic!("unexpected response {response:?}"),
        };

        assert_eq!(definition.id(), instrument_id);
        assert_eq!(definition.price_increment(), Price::from("0.1"));
        assert_eq!(definition.size_increment(), Quantity::from("0.00000001"));
        assert_eq!(published.ts_init(), definition.ts_init());
        assert!(published.same_definition(definition));
        assert_eq!(response.correlation_id(), &request_id);
        assert_eq!(response.client_id(), &client_id);
        assert_eq!((response.start(), response.end()), (None, None));
        assert_eq!(response.params(), Some(&params));
        assert_eq!(envelope.correlation_id(), &request_id);
        assert!(envelope.completed());
        assert_eq!(envelope.failure_reason(), None);
        assert_instrument_request_caches(&client, instrument_id, Some(definition));
        let symbol = instrument_id.symbol.inner();
        assert_eq!(client.http_client.inst_id_code(&symbol), Some(839));
        assert_eq!(
            client.http_client.trade_quote_ccy_list(&symbol),
            Some(vec![Ustr::from("USDC"), Ustr::from("USD")]),
        );
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
    }

    #[rstest]
    #[case::bounded(Some("2020-01-01T00:00:00Z"), true)]
    #[case::unbounded(None, false)]
    #[case::out_of_range(Some("1960-01-01T00:00:00Z"), false)]
    #[tokio::test]
    async fn cancelled_instrument_request_keeps_only_cache_safe_rows(
        #[case] start: Option<&str>,
        #[case] partial: bool,
    ) {
        let _node_guard = LIVE_NODE_LOCK.lock().await;

        let node = LiveNode::build(
            "OKX cancelled instrument request".to_string(),
            Some(LiveNodeConfig {
                logging: LoggerConfig {
                    bypass_logging: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        )
        .unwrap();

        let cache = node.kernel().cache();

        let gate = Arc::new(tokio::sync::Semaphore::new(1));
        let series = test_payload("http_get_event_contract_series.json");
        let first = series["data"][0]["seriesId"].as_str().unwrap();
        let second = series["data"][1]["seriesId"].as_str().unwrap();
        let mut page = test_payload("http_get_instruments_events.json");
        page["data"][0]["seriesId"] = json!(first);
        page["data"][0]["tradeQuoteCcyList"] = json!(["USDC"]);

        let state = RefreshServerState {
            event_series_payloads: HashMap::from([(first.to_string(), page)]),
            gate_instruments: Some(Arc::clone(&gate)),
            ..Default::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let mut client = OKXDataClient::new(
            *OKX_CLIENT_ID,
            OKXDataClientConfig {
                instrument_types: vec![OKXInstrumentType::Events],
                base_url_http: Some(format!("http://{addr}")),
                http_timeout_secs: 5,
                max_retries: 0,
                ..Default::default()
            },
        )
        .unwrap();

        let request_id = UUID4::new();
        let client_id = ClientId::from("OKX-REQUESTER");
        let instrument_id = InstrumentId::from("BTC-UPDOWN-5MIN-261226-2235-2240.OKX");
        let start = start.map(|value| value.parse().unwrap());
        let params = Params::new([("purpose".to_string(), json!("partial"))].into());
        client
            .request_instruments(RequestInstruments::new(
                start,
                None,
                Some(client_id),
                None,
                request_id,
                UnixNanos::default(),
                Some(params.clone()),
            ))
            .unwrap();
        wait_until_async(
            || async { state.instrument_queries.lock().await.len() == 2 },
            Duration::from_secs(2),
        )
        .await;
        client.reset().unwrap();

        let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap();

        let Some(DataEvent::RequestFailed(failure)) = event else {
            panic!("expected cancellation with gated HTTP, was {event:?}");
        };

        gate.add_permits(1);
        client.disconnect().await.unwrap();

        AsyncRunner::handle_data_event(DataEvent::RequestFailed(failure.clone()));
        assert!(cache.borrow().instrument(&instrument_id).is_none());
        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, "OKX instrument request cancelled");

        match failure.response {
            Some(DataResponse::Instruments(response)) if partial => {
                assert_eq!(response.correlation_id, request_id);
                assert_eq!(response.client_id, client_id);
                assert_eq!(response.venue, instrument_id.venue);
                assert_eq!(response.start, datetime_to_unix_nanos(start));
                assert_eq!(response.end, None);
                assert_eq!(response.params, Some(params));

                let [instrument] = response.data.as_slice() else {
                    panic!("expected one collected definition");
                };

                assert_eq!(instrument.id(), instrument_id);
                assert_eq!(instrument.price_increment(), Price::from("0.001"));
                assert_eq!(instrument.size_increment(), Quantity::from("0.1"));
            }
            None if !partial => {}
            response => panic!("unexpected cancellation payload {response:?}"),
        }

        assert_instrument_request_caches(&client, instrument_id, None);
        let symbol = instrument_id.symbol.inner();
        assert_eq!(client.http_client.inst_id_code(&symbol), None);
        assert_eq!(client.http_client.trade_quote_ccy_list(&symbol), None);
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
        let queries = state.instrument_queries.lock().await;
        assert_eq!(
            queries
                .iter()
                .map(|query| query.get("seriesId").map(String::as_str))
                .collect::<Vec<_>>(),
            [Some(first), Some(second)],
        );
    }

    async fn gated_spot_instrument_requests() -> (
        OKXDataClient,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        RefreshServerState,
        Arc<tokio::sync::Semaphore>,
    ) {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut row = test_payload("http_get_instruments_spot.json")["data"][0].clone();
        row["instIdCode"] = json!(839);
        row["tradeQuoteCcyList"] = json!(["USDC", "USD"]);

        let state = RefreshServerState {
            instruments_payload: Arc::new(tokio::sync::Mutex::new(
                json!({"code": "0", "msg": "", "data": [row]}),
            )),
            gate_instruments: Some(Arc::clone(&gate)),
            ..Default::default()
        };

        let addr = start_refresh_server(state.clone()).await;
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let client = OKXDataClient::new(
            *OKX_CLIENT_ID,
            OKXDataClientConfig {
                base_url_http: Some(format!("http://{addr}")),
                http_timeout_secs: 5,
                max_retries: 0,
                ..Default::default()
            },
        )
        .unwrap();

        (client, receiver, state, gate)
    }

    #[tokio::test]
    async fn bulk_request_only_caches_metadata_for_usable_definitions() {
        let (mut client, mut receiver, state, gate) = gated_spot_instrument_requests().await;
        state.instruments_payload.lock().await["data"][0]["state"] = json!("preopen");
        let instrument_id = InstrumentId::from("BTC-USD.OKX");
        let symbol = instrument_id.symbol.inner();
        let request_id = UUID4::new();

        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(*OKX_CLIENT_ID),
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        gate.add_permits(1);
        let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap();

        let Some(DataEvent::ResponseEnvelope(envelope)) = event else {
            panic!("expected an empty successful reply, was {event:?}");
        };

        let Some(DataResponse::Instruments(response)) = envelope.response() else {
            panic!("expected an instruments payload, was {envelope:?}");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.client_id, *OKX_CLIENT_ID);
        assert_eq!(response.venue, instrument_id.venue);
        assert_eq!(response.data, vec![]);
        assert!(envelope.completed());
        assert_eq!(envelope.failure_reason(), None);
        assert_eq!(client.http_client.inst_id_code(&symbol), None);
        assert_eq!(client.http_client.trade_quote_ccy_list(&symbol), None);
        assert_instrument_request_caches(&client, instrument_id, None);

        gate.add_permits(1);
        let (instruments, codes) = client
            .http_client
            .request_instruments(OKXInstrumentType::Spot, None)
            .await
            .unwrap();
        client.disconnect().await.unwrap();

        assert_eq!(instruments, vec![]);
        assert_eq!(codes, [(symbol, 839)]);
        assert_eq!(client.http_client.inst_id_code(&symbol), Some(839));
        assert_eq!(
            client.http_client.trade_quote_ccy_list(&symbol),
            Some(vec![Ustr::from("USDC"), Ustr::from("USD")]),
        );
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
    }

    #[rstest]
    #[case::stale_spawner(false)]
    #[case::forced_abort(true)]
    #[tokio::test]
    async fn instrument_request_guard_owns_only_admitted_work(#[case] accepted: bool) {
        let tasks = TaskGroup::new();
        let spawner = tasks.spawner().unwrap();

        if !accepted {
            tasks.begin_shutdown();
        }

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let request_id = UUID4::new();

        let admission = RequestCompletion::spawn(
            &spawner,
            sender.into(),
            request_id,
            "instrument request",
            |_, completion| async move {
                let _completion = completion;
                std::future::pending::<()>().await;
            },
        );

        assert_eq!(admission.is_ok(), accepted);
        tasks.abort();
        terminate_tasks(&tasks, "test instrument request")
            .await
            .unwrap();

        if accepted {
            let DataEvent::RequestFailed(failure) = receiver.try_recv().unwrap() else {
                panic!("expected a forced cancellation");
            };

            assert_eq!(failure.request_id, request_id);
            assert_eq!(failure.reason, "OKX instrument request cancelled");
            assert!(failure.response.is_none());
        }

        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Disconnected,
        );
    }

    #[rstest]
    fn dropped_market_data_request_completes_before_first_poll() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let request_id = UUID4::new();

        let completion = RequestCompletion {
            sender: sender.into(),
            request_id,
            description: "book snapshot request",
            pending: AtomicBool::new(true),
        };

        let request = async move {
            let _completion = completion;
            panic!("request must remain unpolled");
        };

        drop(request);

        let DataEvent::RequestFailed(failure) = receiver.try_recv().unwrap() else {
            panic!("expected the unpolled request to fail");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, "OKX book snapshot request cancelled");
        assert!(failure.response.is_none());
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Disconnected,
        );
    }

    #[rstest]
    #[case::truncated(false, Some(11), &[9, 11])]
    #[case::cancelled_with_rows(true, Some(11), &[11])]
    #[case::cancelled_without_rows(true, None, &[])]
    #[tokio::test]
    async fn market_data_history_failure_keeps_available_rows(
        #[case] cancel: bool,
        #[case] in_bounds: Option<u64>,
        #[case] expected_times: &[u64],
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        let client = OKXDataClient::new(*OKX_CLIENT_ID, OKXDataClientConfig::default()).unwrap();
        let client = Arc::new(client);
        let request_id = UUID4::new();
        let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
        let start = Some(UnixNanos::from(10));
        let end = Some(UnixNanos::from(12));
        let ts_init = UnixNanos::from(20);
        let params = Params::new([("history".to_string(), json!(true))].into());

        let rows = [Some(9), in_bounds]
            .into_iter()
            .flatten()
            .map(|timestamp| {
                let ts = UnixNanos::from(timestamp);

                FundingRateUpdate::new(
                    instrument_id,
                    rust_decimal_macros::dec!(0.0001),
                    None,
                    None,
                    ts,
                    ts,
                )
            })
            .collect::<Vec<_>>();

        let response_params = Some(params.clone());
        let response = DataResponse::FundingRates(FundingRatesResponse::new(
            request_id,
            *OKX_CLIENT_ID,
            instrument_id,
            rows,
            start,
            end,
            ts_init,
            response_params,
        ));
        let shutdown = client.clone();

        client
            .spawn_history_request(
                request_id,
                "funding rates request",
                None,
                move |_| {
                    Box::pin(async move {
                        if cancel {
                            shutdown.begin_generation_shutdown();
                        }

                        Ok(OKXHistoryCoverage::Truncated)
                    })
                },
                move |_: Vec<FundingRateUpdate>| response,
            )
            .unwrap();

        let event = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        terminate_tasks(&client.command_tasks, "test market data request")
            .await
            .unwrap();

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected failed history request, received {event:?}");
        };

        let reason = if cancel {
            "OKX funding rates request cancelled"
        } else {
            "OKX page limit reached before the start of the window"
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, reason);

        if expected_times.is_empty() {
            assert!(failure.response.is_none());
        } else {
            let Some(DataResponse::FundingRates(rates)) = failure.response else {
                panic!("expected the retained history payload");
            };

            let times: Vec<_> = rates
                .data
                .iter()
                .map(|rate| rate.ts_init.as_u64())
                .collect();
            assert_eq!(times, expected_times);
            assert_eq!(rates.correlation_id, request_id);
            assert_eq!(rates.client_id, *OKX_CLIENT_ID);
            assert_eq!(rates.instrument_id, instrument_id);
            assert_eq!(rates.start, start);
            assert_eq!(rates.end, end);
            assert_eq!(rates.ts_init, ts_init);
            assert_eq!(rates.params, Some(params));
        }

        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
    }

    #[tokio::test]
    async fn public_market_data_delivers_typed_frames_from_socket() {
        let state = spot_refresh_state();
        let bbo_instruments = test_payload("http_get_instruments_spot_group_id.json");
        state.instruments_payload.lock().await["data"]
            .as_array_mut()
            .unwrap()
            .push(bbo_instruments["data"][0].clone());
        let http_addr = start_refresh_server(state).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let public_addr = listener.local_addr().unwrap();
        let public_server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            for fixture in ["ws_bbo_tbt.json", "ws_trades.json"] {
                socket
                    .send(Message::Text(load_test_json(fixture).into()))
                    .await
                    .unwrap();
            }

            while socket.next().await.is_some() {}
        });

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = OKXDataClientConfig {
            base_url_http: Some(format!("http://{http_addr}")),
            base_url_ws_public: Some(format!("ws://{public_addr}")),
            base_url_ws_business: Some(format!("ws://{http_addr}/ws/business")),
            update_instruments_interval_mins: 0,
            book_stale_check_interval_secs: 0,
            ..OKXDataClientConfig::default()
        };

        let mut client = OKXDataClient::new(*OKX_CLIENT_ID, config).unwrap();
        client.connect().await.unwrap();

        let events = tokio::time::timeout(Duration::from_secs(2), async {
            let mut events = Vec::with_capacity(2);
            while events.len() < 2 {
                if let DataEvent::Data(data @ (Data::Quote(_) | Data::Trade(_))) =
                    receiver.recv().await.expect("open data stream")
                {
                    events.push(data);
                }
            }

            events
        })
        .await;

        client.disconnect().await.unwrap();
        public_server.abort();

        let events = events.expect("public socket must deliver both market data events");

        let [Data::Quote(quote), Data::Trade(trade)] = events.as_slice() else {
            panic!("Expected quote and trade in wire order, received {events:?}");
        };

        assert_eq!(quote.instrument_id, InstrumentId::from("BTC-USDT.OKX"));
        assert_eq!(quote.ts_event, UnixNanos::from(1_597_026_383_085_000_000));
        assert_eq!(trade.instrument_id, InstrumentId::from("BTC-USD.OKX"));
        assert_eq!(trade.ts_event, UnixNanos::from(1_630_048_897_897_000_000));
    }

    #[tokio::test]
    async fn reconnect_does_not_leak_refresh_tasks() {
        let state = spot_refresh_state();
        let addr = start_refresh_server(state).await;
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = OKXDataClientConfig {
            instrument_types: vec![OKXInstrumentType::Spot],
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws_public: Some(format!("ws://{addr}/ws/public")),
            base_url_ws_business: Some(format!("ws://{addr}/ws/business")),
            environment: OKXEnvironment::Live,
            http_timeout_secs: 5,
            max_retries: 0,
            retry_delay_initial_ms: 1,
            retry_delay_max_ms: 1,
            book_stale_check_interval_secs: 0,
            update_instruments_interval_mins: 60,
            ..OKXDataClientConfig::default()
        };

        let mut client = OKXDataClient::new(*OKX_CLIENT_ID, config).expect("data client");
        for cycle in 1..=2 {
            client.connect().await.expect("connect");
            assert_eq!(
                client.tasks.len(),
                3,
                "cycle {cycle}: two stream tasks and one refresh task"
            );
            client.disconnect().await.expect("disconnect");
            assert!(
                client.tasks.is_empty(),
                "cycle {cycle}: teardown must join every task"
            );
        }

        client.connect().await.expect("connect");
        client.connect().await.expect("repeated connect is a no-op");
        assert_eq!(client.tasks.len(), 3);
        client.disconnect().await.expect("disconnect");
    }

    #[tokio::test]
    async fn reset_drains_old_generation_before_reconnect() {
        let state = spot_refresh_state();
        let addr = start_refresh_server(state).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = OKXDataClientConfig {
            instrument_types: vec![OKXInstrumentType::Spot],
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws_public: Some(format!("ws://{addr}/ws/public")),
            base_url_ws_business: Some(format!("ws://{addr}/ws/business")),
            environment: OKXEnvironment::Live,
            http_timeout_secs: 5,
            max_retries: 0,
            retry_delay_initial_ms: 1,
            retry_delay_max_ms: 1,
            book_stale_check_interval_secs: 0,
            update_instruments_interval_mins: 60,
            ..OKXDataClientConfig::default()
        };

        let mut client = OKXDataClient::new(*OKX_CLIENT_ID, config).expect("data client");
        let request_id = UUID4::new();

        let request = RequestInstrument::new(
            InstrumentId::from("BTC-USD.OKX"),
            None,
            None,
            Some(*OKX_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        );

        client.disconnect().await.expect("idle disconnect");
        assert!(client.request_instrument(request.clone()).is_err());
        client.connect().await.expect("initial connect");
        client.reset().expect("reset");
        client.connect().await.expect("reconnect after reset");
        assert_eq!(instrument_events(&mut receiver).len(), 5);
        client.request_instrument(request).unwrap();
        let (published, completion) = route_instrument_updates_before_response(&mut receiver).await;
        assert!(published.is_empty());
        assert!(
            matches!(completion, DataEvent::ResponseEnvelope(ref e) if e.correlation_id() == &request_id),
            "{completion:?}",
        );

        assert_eq!(client.tasks.len(), 3);
        assert!(!client.tasks.all_finished());
        client.disconnect().await.expect("disconnect");
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
    }

    #[tokio::test]
    async fn reconnect_does_not_republish_unchanged_instruments() {
        let state = spot_refresh_state();
        let addr = start_refresh_server(state.clone()).await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = OKXDataClientConfig {
            instrument_types: vec![OKXInstrumentType::Spot],
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws_public: Some(format!("ws://{addr}/ws/public")),
            base_url_ws_business: Some(format!("ws://{addr}/ws/business")),
            environment: OKXEnvironment::Live,
            http_timeout_secs: 5,
            max_retries: 0,
            retry_delay_initial_ms: 1,
            retry_delay_max_ms: 1,
            book_stale_check_interval_secs: 0,
            update_instruments_interval_mins: 60,
            ..OKXDataClientConfig::default()
        };

        let mut client = OKXDataClient::new(*OKX_CLIENT_ID, config).expect("data client");

        client.connect().await.expect("first connect");
        assert_eq!(
            instrument_events(&mut receiver).len(),
            5,
            "first connect publishes the full cache"
        );
        client.disconnect().await.expect("disconnect");

        client.connect().await.expect("reconnect");
        assert!(
            instrument_events(&mut receiver).is_empty(),
            "reconnect must not republish unchanged instruments"
        );
        client.disconnect().await.expect("disconnect");

        {
            let mut payload = state.instruments_payload.lock().await;
            payload["data"][0]["tickSz"] = json!("0.5");
        }

        client.connect().await.expect("third connect");
        let events = instrument_events(&mut receiver);
        assert_eq!(
            events.len(),
            1,
            "reconnect publishes only changed definitions"
        );
        assert_eq!(events[0].id(), InstrumentId::from("BTC-USD.OKX"));
        client.disconnect().await.expect("disconnect");
    }

    #[tokio::test]
    async fn stop_cancels_refresh_task() {
        let state = spot_refresh_state();
        let addr = start_refresh_server(state).await;
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = OKXDataClientConfig {
            instrument_types: vec![OKXInstrumentType::Spot],
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws_public: Some(format!("ws://{addr}/ws/public")),
            base_url_ws_business: Some(format!("ws://{addr}/ws/business")),
            environment: OKXEnvironment::Live,
            http_timeout_secs: 5,
            max_retries: 0,
            retry_delay_initial_ms: 1,
            retry_delay_max_ms: 1,
            book_stale_check_interval_secs: 0,
            update_instruments_interval_mins: 60,
            ..OKXDataClientConfig::default()
        };

        let mut client = OKXDataClient::new(*OKX_CLIENT_ID, config).expect("data client");

        client.connect().await.expect("connect");
        assert_eq!(client.tasks.len(), 3);

        client.stop().expect("stop");
        terminate_tasks(&client.tasks, "test data client")
            .await
            .expect("stop must cancel every spawned task");

        client.disconnect().await.expect("disconnect");
    }

    #[tokio::test]
    async fn zero_interval_disables_refresh_on_connect() {
        let addr = start_refresh_server(spot_refresh_state()).await;
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = OKXDataClientConfig {
            instrument_types: vec![OKXInstrumentType::Spot],
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws_public: Some(format!("ws://{addr}/ws/public")),
            base_url_ws_business: Some(format!("ws://{addr}/ws/business")),
            environment: OKXEnvironment::Live,
            http_timeout_secs: 5,
            max_retries: 0,
            retry_delay_initial_ms: 1,
            retry_delay_max_ms: 1,
            book_stale_check_interval_secs: 0,
            update_instruments_interval_mins: 0,
            ..OKXDataClientConfig::default()
        };

        let mut client = OKXDataClient::new(*OKX_CLIENT_ID, config).expect("data client");

        client.connect().await.expect("connect");
        assert_eq!(
            client.tasks.len(),
            2,
            "only the two stream tasks run when refresh is disabled"
        );

        client.disconnect().await.expect("disconnect");
    }

    #[rstest]
    #[case::complete(OKXHistoryCoverage::Complete)]
    #[case::truncated(OKXHistoryCoverage::Truncated)]
    #[case::unverified(OKXHistoryCoverage::Unverified)]
    fn test_history_event_follows_coverage(#[case] coverage: OKXHistoryCoverage) {
        let request_id = UUID4::new();
        let response = DataResponse::Trades(TradesResponse::new(
            request_id,
            *OKX_CLIENT_ID,
            InstrumentId::from("BTC-USD.OKX"),
            Vec::new(),
            None,
            None,
            UnixNanos::default(),
            None,
        ));

        match (coverage, history_event(request_id, response, coverage)) {
            (OKXHistoryCoverage::Complete, DataEvent::ResponseEnvelope(envelope)) => {
                assert!(envelope.completed());
                assert!(envelope.response().is_some());
            }
            (OKXHistoryCoverage::Truncated, DataEvent::RequestFailed(failure)) => {
                assert_eq!(failure.request_id, request_id);
                assert!(failure.response.is_some());
            }
            (OKXHistoryCoverage::Unverified, DataEvent::Response(_)) => {}
            (coverage, event) => panic!("{coverage:?} gave {event:?}"),
        }
    }
}

#[cfg(test)]
#[path = "../tests/integration/book_sync.rs"]
mod book_sync_tests;
