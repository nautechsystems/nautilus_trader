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

//! Core data client implementation for Interactive Brokers.

use std::{
    collections::HashMap,
    fmt::Debug,
    num::NonZeroUsize,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use anyhow::Context;
use ibapi::{
    contracts::SecurityType,
    market_data::{
        IgnoreSize,
        historical::{BarTimestamp, PagingStop, WhatToShow as HistoricalWhatToShow},
    },
};
use nautilus_common::{
    cache::CacheView,
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    live::{runner::get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent, DataResponse,
        data::{
            BarsResponse, CustomDataResponse, DataRequestFailed, DataResponseEnvelope,
            InstrumentResponse, InstrumentsResponse, QuotesResponse, RequestBars,
            RequestCustomData, RequestInstrument, RequestInstruments, RequestQuotes, RequestTrades,
            SubscribeBars, SubscribeBookDeltas, SubscribeIndexPrices, SubscribeInstrumentStatus,
            SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades, TradesResponse,
            UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeIndexPrices,
            UnsubscribeInstrumentStatus, UnsubscribeOptionGreeks, UnsubscribeQuotes,
            UnsubscribeTrades,
        },
    },
};
use nautilus_core::{
    UUID4, UnixNanos,
    params::Params,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::task::TaskGroup;
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, CustomDataTrait, DataType},
    enums::{BarAggregation, BookType},
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, any::InstrumentAny},
};
use tokio_util::sync::CancellationToken;

use super::{
    cache::{OptionGreeksCache, QuoteCache},
    convert::{
        BAR_PAGE_INTERVAL, BarPage, BarRequest, BarRequestRange, IbPriceConverter,
        bar_close_from_open, bar_request_range, bar_request_what_to_show, bar_type_to_ib_bar_size,
        ensure_supported_bar_price_type, historical_bar_to_nautilus_bar, historical_tick_in_range,
        historical_tick_timestamp, ib_serves_historical_price_type,
        ib_serves_historical_trade_ticks, is_empty_bar_page, is_volatility_what_to_show,
        page_historical_ticks, price_type_to_ib_realtime_what_to_show_for_security,
        price_type_to_ib_streamed_what_to_show_for_security, retain_historical_ticks_in_range,
        retain_interrupted_bid_ask_ticks, retain_interrupted_trade_ticks, volatility_bars,
    },
    parse::{TradeIdOccurrences, is_expected_tick_drop, log_skipped_trades, log_tick_parse_error},
    streams::{
        StreamConfig, StreamContext, handle_historical_bars_subscription,
        handle_index_price_subscription, handle_market_depth_subscription,
        handle_option_greeks_subscription, handle_quote_subscription,
        handle_realtime_bars_subscription, handle_tick_by_tick_quote_subscription,
        handle_trade_subscription, monitor_notice_stream,
    },
};
use crate::{
    common::{
        consts::{HISTORICAL_TICK_DEFAULT_LIMIT, HISTORICAL_TICK_PAGE_SIZE, IB_VENUE},
        contracts::parse_requested_contract,
        enums::IbHistoricalWhatToShow,
        shared_client::SharedClientHandle,
        spreads::{is_spread_instrument_id, parse_spread_instrument_id_to_legs},
        symbology::expiry_text,
    },
    config::{InteractiveBrokersDataClientConfig, MarketDataType},
    data_types::{InteractiveBrokersVolatilityBar, register_ib_custom_data},
    providers::instruments::{ContractSpecLoad, InteractiveBrokersInstrumentProvider},
};

/// Interactive Brokers data client.
///
/// This client provides market data functionality using the `rust-ibapi` library.
/// It manages subscriptions, handles historical data requests, and streams
/// market data to NautilusTrader.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.interactive_brokers", unsendable)
)]
pub struct InteractiveBrokersDataClient {
    client_id: ClientId,
    config: InteractiveBrokersDataClientConfig,
    instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    cache: Option<CacheView>,
    session_established: Arc<AtomicBool>,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    data_sender: EventSender<DataEvent>,
    subscriptions: Arc<Mutex<AHashMap<SubscriptionKey, SubscriptionInfo>>>,
    quote_cache: Arc<tokio::sync::Mutex<QuoteCache>>,
    option_greeks_cache: Arc<tokio::sync::Mutex<OptionGreeksCache>>,
    // The last depth sequence of each instrument, kept across subscriptions: a cached book keeps
    // the highest sequence it applied
    depth_sequences: AHashMap<InstrumentId, Arc<AtomicU64>>,
    clock: &'static AtomicTime,
    ib_client: Option<SharedClientHandle>,
}

/// Information about an active subscription.
#[derive(Debug)]
struct SubscriptionInfo {
    /// Cancellation token for this specific subscription.
    cancellation_token: CancellationToken,
    /// Unique id distinguishing this registration from later ones for the same key.
    id: u64,
}

/// Type of subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SubscriptionType {
    /// Quote subscription.
    Quotes,
    /// Index price subscription.
    IndexPrices,
    /// Option greeks subscription.
    OptionGreeks,
    /// Trade subscription.
    Trades,
    /// Bar subscription, one stream per bar type.
    Bars(BarType),
    /// Order book delta subscription.
    BookDeltas,
}

type SubscriptionKey = (InstrumentId, SubscriptionType);

/// An instrument with its IB contract and price conversion, as subscriptions and requests take
/// them.
struct ResolvedInstrument {
    instrument: InstrumentAny,
    contract: ibapi::contracts::Contract,
    prices: IbPriceConverter,
    size_precision: u8,
}

static SUBSCRIPTION_ID_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_subscription_id() -> u64 {
    SUBSCRIPTION_ID_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Removes a subscription's registry entry when its stream task ends permanently,
/// so a later re-subscribe is not blocked by a dead registration. The id check
/// keeps a finishing task from removing a newer registration for the same key.
struct SubscriptionGuard {
    subscriptions: Arc<Mutex<AHashMap<SubscriptionKey, SubscriptionInfo>>>,
    key: SubscriptionKey,
    id: u64,
}

impl SubscriptionGuard {
    fn release(self) {
        // Dropping performs the removal; a panicking stream task reaches the same
        // path through Drop, so a dead registration can never block a re-subscribe.
    }
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        if let Ok(mut subscriptions) = self.subscriptions.lock()
            && subscriptions
                .get(&self.key)
                .is_some_and(|info| info.id == self.id)
        {
            subscriptions.remove(&self.key);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> anyhow::Result<std::sync::MutexGuard<'_, T>> {
    mutex
        .lock()
        .map_err(|_| anyhow::anyhow!("Failed to lock IB data client state"))
}

fn parse_start_ns(params: Option<&nautilus_core::Params>) -> Option<UnixNanos> {
    params
        .and_then(|params| params.get_u64("start_ns"))
        .or_else(|| {
            params
                .and_then(|params| params.get_str("start_ns"))
                .and_then(|value| value.parse::<u64>().ok())
        })
        .map(UnixNanos::from)
}

fn parse_bool_param_value(value: &str) -> bool {
    matches!(value, "true" | "True" | "1")
}

/// Returns the `key` parameter given as a boolean or as a boolean string.
fn bool_param(params: Option<&Params>, key: &str) -> Option<bool> {
    match params?.get(key)? {
        serde_json::Value::Bool(value) => Some(*value),
        serde_json::Value::String(value) => Some(parse_bool_param_value(value)),
        _ => None,
    }
}

/// Returns whether `params` ask to refresh cached instruments from TWS.
fn force_instrument_update_param(params: Option<&Params>) -> bool {
    bool_param(params, "force_instrument_update").unwrap_or(false)
}

fn params_to_string_filters(params: Option<&Params>) -> Option<HashMap<String, String>> {
    let filters: HashMap<String, String> = params?
        .iter()
        .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
        .collect();
    (!filters.is_empty()).then_some(filters)
}

fn datetime_to_unix_nanos(dt: jiff::Timestamp) -> UnixNanos {
    UnixNanos::from(u64::try_from(dt.as_nanosecond()).unwrap_or_default())
}

/// Returns the depth rows per side to request for a book subscription.
///
/// An `L1_MBP` book keeps one level per side and applies each delta as the new top, so it takes
/// only row 0. Other book types take the command depth, or 20 rows.
fn depth_row_count(book_type: BookType, depth: Option<NonZeroUsize>) -> u16 {
    if book_type == BookType::L1_MBP {
        return 1;
    }
    depth.map_or(20, |depth| u16::try_from(depth.get()).unwrap_or(u16::MAX))
}

fn request_trading_hours(use_regular_trading_hours: bool) -> ibapi::market_data::TradingHours {
    if use_regular_trading_hours {
        ibapi::market_data::TradingHours::Regular
    } else {
        ibapi::market_data::TradingHours::Extended
    }
}

/// Key naming the IB historical data series, such as `MIDPOINT`, in bar request parameters in
/// place of the one the bar type implies, and the volatility series in
/// `InteractiveBrokersVolatilityBar` data type metadata.
const WHAT_TO_SHOW_KEY: &str = "what_to_show";
/// `InteractiveBrokersVolatilityBar` data type metadata key naming the bar type.
const BAR_TYPE_KEY: &str = "bar_type";

impl InteractiveBrokersDataClient {
    /// Create a new `InteractiveBrokersDataClient`.
    ///
    /// # Errors
    ///
    /// Returns an error if client creation fails.
    pub fn new(
        client_id: ClientId,
        config: InteractiveBrokersDataClientConfig,
        instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    ) -> anyhow::Result<Self> {
        Self::new_with_cache(client_id, config, instrument_provider, None)
    }

    pub(crate) fn new_with_cache(
        client_id: ClientId,
        config: InteractiveBrokersDataClientConfig,
        instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
        cache: Option<CacheView>,
    ) -> anyhow::Result<Self> {
        let clock = get_atomic_clock_realtime();
        config.validate()?;
        register_ib_custom_data();
        let data_sender = get_data_event_sender();

        let session_tasks = TaskGroup::new();
        let command_tasks = TaskGroup::new();

        Ok(Self {
            client_id,
            config,
            instrument_provider,
            cache,
            session_established: Arc::new(AtomicBool::new(false)),
            cancellation_token: session_tasks.cancellation_token(),
            session_tasks,
            command_tasks,
            data_sender,
            subscriptions: Arc::new(Mutex::new(AHashMap::new())),
            quote_cache: Arc::new(tokio::sync::Mutex::new(QuoteCache::new())),
            option_greeks_cache: Arc::new(tokio::sync::Mutex::new(OptionGreeksCache::new())),
            depth_sequences: AHashMap::new(),
            clock,
            ib_client: None,
        })
    }

    fn cancel_active_subscriptions(&self) -> anyhow::Result<()> {
        {
            let mut subscriptions = lock(&self.subscriptions)?;
            for subscription in subscriptions.values() {
                subscription.cancellation_token.cancel();
            }

            subscriptions.clear();
        }

        Ok(())
    }

    fn spawn_command<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Err(e) = self.command_tasks.spawn(future) {
            log::warn!("Skipping IB data command after shutdown began: {e}");
        }
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, command_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.command_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
        );
        session_result.context("failed to finish IB data session tasks")?;
        command_result.context("failed to finish IB data command tasks")?;
        Ok(())
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.command_tasks.is_open() {
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
            self.finish_tasks().await?;
            self.session_tasks
                .start_generation()
                .context("failed to start IB data session task generation")?;
            self.command_tasks
                .start_generation()
                .context("failed to start IB data command task generation")?;
            self.cancellation_token = self.session_tasks.cancellation_token();
        }

        Ok(())
    }
}

impl Debug for InteractiveBrokersDataClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(InteractiveBrokersDataClient))
            .field("client_id", &self.client_id)
            .field("config", &self.config)
            .field(
                "session_established",
                &self.session_established.load(Ordering::Relaxed),
            )
            .field("has_ib_client", &self.ib_client.is_some())
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait(?Send)]
impl DataClient for InteractiveBrokersDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        // Interactive Brokers is a multi-venue adapter (SMART, IDEALPRO, ZEROHASH, CME, etc.),
        // so the data client must register for default routing rather than a single venue:
        // subscriptions and requests are routed by the command's venue (derived from the
        // instrument ID), which would otherwise never match and be dropped by the data engine.
        // Mirrors the other multi-venue adapters (Tardis, Databento).
        None
    }

    fn start(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Starting Interactive Brokers data client client_id={}",
            self.client_id
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        log::info!(
            "Stopping Interactive Brokers data client {id}",
            id = self.client_id
        );
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.cancel_active_subscriptions()?;
        self.session_established.store(false, Ordering::Relaxed);

        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        log::debug!(
            "Resetting Interactive Brokers data client {id}",
            id = self.client_id
        );
        self.cancel_active_subscriptions()?;
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.session_established.store(false, Ordering::Relaxed);
        self.quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));
        self.option_greeks_cache = Arc::new(tokio::sync::Mutex::new(OptionGreeksCache::new()));
        self.cancellation_token = CancellationToken::new();

        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.stop()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        log::debug!("Connecting Interactive Brokers data client...");

        self.prepare_task_groups().await?;

        let handle = crate::common::shared_client::get_or_connect(
            &self.config.host,
            self.config.port,
            self.config.client_id,
            self.config.connection_timeout,
            Duration::from_secs(self.config.request_timeout),
            self.config.max_reconnect_attempts,
        )
        .await
        .context("Failed to connect to IB Gateway/TWS")?;

        let client = Arc::clone(handle.as_arc());

        log::info!(
            "Connected to IB Gateway/TWS at {}:{} (client_id: {})",
            self.config.host,
            self.config.port,
            self.config.client_id
        );

        // Set market data type if not default; ibapi sends it again after each reconnect
        if self.config.market_data_type != MarketDataType::Realtime {
            let ib_data_type: ibapi::market_data::MarketDataType =
                self.config.market_data_type.into();
            client
                .switch_market_data_type(ib_data_type)
                .await
                .context("Failed to switch market data type")?;
            log::info!("Set market data type to {:?}", self.config.market_data_type);
        }

        // Initialize provider and load instruments from cache/config if configured
        log::debug!("Initializing IB data instrument provider");
        self.instrument_provider.clear_lookups_failed();

        if let Err(e) = self
            .instrument_provider
            .initialize_with_client(client.as_ref())
            .await
        {
            if !self.config.instrument_provider.load_ids.is_empty()
                || !self.config.instrument_provider.load_contracts.is_empty()
            {
                // The engine logs only which client failed, so the cause is logged here
                let e = e.context("Failed to load configured IB instruments on startup");
                log::error!("{e:#}");
                return Err(e);
            }

            log::warn!("Failed to load instruments on startup: {e}");
        }

        self.ib_client = Some(handle);

        let session_established = Arc::clone(&self.session_established);
        let cancellation_token = self.cancellation_token.child_token();

        if let Err(e) = self.session_tasks.spawn(async move {
            if let Err(e) =
                monitor_notice_stream(client, cancellation_token, session_established).await
            {
                log::warn!("IB notice stream monitor stopped: {e:?}");
            }
        }) {
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
            self.ib_client = None;

            if let Err(teardown_error) = self.finish_tasks().await {
                return Err(anyhow::Error::new(e)
                    .context(format!("IB data startup teardown failed: {teardown_error}")));
            }

            return Err(
                anyhow::Error::new(e).context("failed to register IB notice stream monitor")
            );
        }

        self.session_established.store(true, Ordering::Relaxed);

        let instrument_count = self.instrument_provider.count();
        if instrument_count > 0 {
            log::debug!(
                "Data client connected with {instrument_count} instruments in provider cache"
            );

            for instrument in self.instrument_provider.get_all() {
                if let Err(e) = self.data_sender.send(DataEvent::Data(instrument.into())) {
                    log::warn!("Failed to publish startup-loaded instrument: {e}");
                    break;
                }
            }
        }

        log::info!("Connected Interactive Brokers data client");
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        log::debug!("Disconnecting Interactive Brokers data client...");

        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.cancel_active_subscriptions()?;
        self.ib_client = None;
        let tasks_result = self.finish_tasks().await;
        self.session_established.store(false, Ordering::Relaxed);
        log::info!("Disconnected Interactive Brokers data client");
        tasks_result
    }

    fn is_connected(&self) -> bool {
        self.session_established.load(Ordering::Relaxed)
    }

    fn is_disconnected(&self) -> bool {
        !self.is_connected()
    }

    // Subscription handlers
    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.subscribe_quotes_member(instrument_id, &cmd)
        })
    }

    // IB has no status request: the quote subscription publishes a status when the `preOpen`
    // attribute of its price ticks changes
    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            if !self.has_subscription(instrument_id, SubscriptionType::Quotes)? {
                log::warn!(
                    "IB instrument status for {instrument_id} comes from its quote subscription; subscribe to quotes to receive it"
                );
            }
            Ok(())
        })
    }

    fn unsubscribe_instrument_status(
        &mut self,
        _cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!("Subscribing to index prices for {instrument_id}");

            if self.has_subscription(instrument_id, SubscriptionType::IndexPrices)? {
                log::debug!("Index price subscription already active for {instrument_id}");
                return Ok(());
            }

            let client = self.connected_client()?;
            let resolved = self.resolve_instrument(instrument_id)?;

            if !matches!(resolved.contract.security_type, Some(SecurityType::Index)) {
                log::warn!(
                    "Index price subscription not supported for security type {:?} on {}",
                    resolved.contract.security_type,
                    instrument_id
                );
                return Ok(());
            }

            let contract = resolved.contract;
            self.start_subscription(
                (instrument_id, SubscriptionType::IndexPrices),
                client,
                resolved.prices,
                0,
                "Index price",
                instrument_id.to_string(),
                |context| handle_index_price_subscription(context, contract),
            )?;

            log::debug!("Index price subscription started for {instrument_id}");
            Ok(())
        })
    }

    fn subscribe_option_greeks(&mut self, cmd: SubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!("Subscribing to option greeks for {instrument_id}");

            if self.has_subscription(instrument_id, SubscriptionType::OptionGreeks)? {
                log::debug!("Option greeks subscription already active for {instrument_id}");
                return Ok(());
            }

            let client = self.connected_client()?;
            let resolved = self.resolve_instrument(instrument_id)?;

            if !matches!(
                resolved.instrument,
                InstrumentAny::OptionContract(_)
                    | InstrumentAny::FuturesContract(_)
                    | InstrumentAny::CryptoOption(_)
            ) && !matches!(
                resolved.contract.security_type,
                Some(SecurityType::Option | SecurityType::FuturesOption)
            ) {
                log::warn!(
                    "Option greeks subscription is only supported for option instruments: {instrument_id}"
                );
                return Ok(());
            }

            let contract = resolved.contract;
            let option_greeks_cache = Arc::clone(&self.option_greeks_cache);
            self.start_subscription(
                (instrument_id, SubscriptionType::OptionGreeks),
                client,
                IbPriceConverter::new(0),
                0,
                "Option greeks",
                instrument_id.to_string(),
                |context| handle_option_greeks_subscription(context, contract, option_greeks_cache),
            )?;

            log::debug!("Option greeks subscription started for {instrument_id}");
            Ok(())
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.stop_subscription(
                (instrument_id, SubscriptionType::Quotes),
                &instrument_id,
                "quotes",
                "quote",
            )
        })
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.stop_subscription(
                (instrument_id, SubscriptionType::IndexPrices),
                &instrument_id,
                "index prices",
                "index price",
            )
        })
    }

    fn unsubscribe_option_greeks(&mut self, cmd: &UnsubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.stop_subscription(
                (instrument_id, SubscriptionType::OptionGreeks),
                &instrument_id,
                "option greeks",
                "option greeks",
            )
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            log::debug!("Subscribing to trades for {instrument_id}");

            if self.has_subscription(instrument_id, SubscriptionType::Trades)? {
                log::debug!("Trade subscription already active for {instrument_id}");
                return Ok(());
            }

            let client = self.connected_client()?;
            let resolved = self.resolve_instrument(instrument_id)?;

            let security_type = resolved
                .contract
                .security_type
                .as_ref()
                .context("IB contract has no security type")?;

            if HistoricalWhatToShow::trades_for(security_type).is_none() {
                log::error!(
                    "Interactive Brokers serves no trades for {security_type:?} instruments: {instrument_id}"
                );
                return Ok(());
            }

            let contract = resolved.contract;
            self.start_subscription(
                (instrument_id, SubscriptionType::Trades),
                client,
                resolved.prices,
                resolved.size_precision,
                "Trade",
                instrument_id.to_string(),
                |context| handle_trade_subscription(context, contract),
            )?;

            log::debug!("Trade subscription started for {instrument_id}");
            Ok(())
        })
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.stop_subscription(
                (instrument_id, SubscriptionType::Trades),
                &instrument_id,
                "trades",
                "trade",
            )
        })
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            ensure_supported_bar_price_type(&bar_type)?;

            let cmd = cmd.with_bar_types(bar_type);
            log::debug!("Subscribing to bars for {bar_type}");

            // A stream IB refuses would be requested again every second for good
            bar_type_to_ib_bar_size(&bar_type)?;
            anyhow::ensure!(
                bar_type.spec().timedelta().as_secs() >= 5,
                "Cannot subscribe to {bar_type} bars: Interactive Brokers streams no bars shorter than 5 seconds"
            );

            let client = self.connected_client()?;

            let instrument_id = bar_type.instrument_id();
            if self.has_subscription(instrument_id, SubscriptionType::Bars(bar_type))? {
                log::debug!("Bar subscription already active for {bar_type}");
                return Ok(());
            }

            let resolved = self.resolve_instrument(instrument_id)?;
            let contract = resolved.contract;
            let handle_revised_bars = self.config.handle_revised_bars;
            let use_rth = self.config.use_regular_trading_hours;
            let start_ns = parse_start_ns(cmd.params.as_ref());
            let price_type = bar_type.spec().price_type;
            let security_type = contract
                .security_type
                .as_ref()
                .context("IB contract has no security type")?;
            let (Some(realtime_what_to_show), Some(historical_what_to_show)) = (
                price_type_to_ib_realtime_what_to_show_for_security(price_type, security_type),
                price_type_to_ib_streamed_what_to_show_for_security(price_type, security_type),
            ) else {
                anyhow::bail!(
                    "Interactive Brokers serves no trade prices for {security_type:?} instruments: {bar_type}"
                );
            };

            self.start_subscription(
                (instrument_id, SubscriptionType::Bars(bar_type)),
                client,
                resolved.prices,
                resolved.size_precision,
                "Bars",
                bar_type.to_string(),
                move |context| async move {
                    if bar_type.spec().timedelta().as_secs() == 5 {
                        handle_realtime_bars_subscription(
                            context,
                            contract,
                            bar_type,
                            realtime_what_to_show,
                            use_rth,
                        )
                        .await
                    } else {
                        handle_historical_bars_subscription(
                            context,
                            contract,
                            bar_type,
                            historical_what_to_show,
                            use_rth,
                            start_ns,
                            handle_revised_bars,
                        )
                        .await
                    }
                },
            )?;

            log::debug!("Real-time bars subscription started for {bar_type}");
            Ok(())
        })
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            self.stop_subscription(
                (bar_type.instrument_id(), SubscriptionType::Bars(bar_type)),
                &bar_type,
                "bars",
                "bar",
            )
        })
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            log::debug!("Subscribing to book deltas for {instrument_id}");

            if self.has_subscription(instrument_id, SubscriptionType::BookDeltas)? {
                log::debug!("Book delta subscription already active for {instrument_id}");
                return Ok(());
            }

            if cmd.book_type == BookType::L3_MBO {
                log::error!(
                    "Cannot subscribe to order book deltas: L3_MBO data is not published by Interactive Brokers. Valid book types are L1_MBP, L2_MBP"
                );
                return Ok(());
            }

            let sequence = Arc::clone(self.depth_sequences.entry(instrument_id).or_default());
            let client = self.connected_client()?;
            let resolved = self.resolve_instrument(instrument_id)?;
            let contract = resolved.contract;
            let depth_rows = depth_row_count(cmd.book_type, cmd.depth);
            let is_smart_depth = bool_param(cmd.params.as_ref(), "is_smart_depth").unwrap_or(true);

            self.start_subscription(
                (instrument_id, SubscriptionType::BookDeltas),
                client,
                resolved.prices,
                resolved.size_precision,
                "Market depth",
                instrument_id.to_string(),
                |context| {
                    handle_market_depth_subscription(
                        context,
                        contract,
                        depth_rows,
                        is_smart_depth,
                        sequence,
                    )
                },
            )?;

            log::debug!("Market depth subscription started for {instrument_id}");
            Ok(())
        })
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            self.stop_subscription(
                (instrument_id, SubscriptionType::BookDeltas),
                &instrument_id,
                "book deltas",
                "book delta",
            )
        })
    }

    // Request handlers
    fn request_instrument(&self, cmd: RequestInstrument) -> anyhow::Result<()> {
        let request_id = cmd.request_id;
        log_request_error("instrument", request_id, self.start_instrument_request(cmd))
    }

    fn request_instruments(&self, cmd: RequestInstruments) -> anyhow::Result<()> {
        let request_id = cmd.request_id;
        log_request_error(
            "instruments",
            request_id,
            self.start_instruments_request(cmd),
        )
    }

    fn request_quotes(&self, cmd: RequestQuotes) -> anyhow::Result<()> {
        let request_id = cmd.request_id;
        log_request_error("quotes", request_id, self.start_quotes_request(&cmd))
    }

    fn request_trades(&self, cmd: RequestTrades) -> anyhow::Result<()> {
        let request_id = cmd.request_id;
        log_request_error("trades", request_id, self.start_trades_request(&cmd))
    }

    fn request_bars(&self, cmd: RequestBars) -> anyhow::Result<()> {
        let request_id = cmd.request_id;
        log_request_error("bars", request_id, self.start_bars_request(&cmd))
    }

    fn request_data(&self, request: RequestCustomData) -> anyhow::Result<()> {
        let request_id = request.request_id;
        log_request_error(
            "custom data",
            request_id,
            self.start_volatility_request(request),
        )
    }
}

impl InteractiveBrokersDataClient {
    fn start_instrument_request(&self, cmd: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = cmd.single_instrument_id()?;

        log::debug!("Requesting instrument: {instrument_id}");

        let force_update = force_instrument_update_param(cmd.params.as_ref());

        let instrument = if force_update || self.instrument_provider.find(&instrument_id).is_none()
        {
            // Need to load instrument - spawn async task
            let client = self.connected_client()?;
            let bounded = cmd.start.is_some() || cmd.end.is_some();
            let request_ids = if bounded && is_spread_instrument_id(&instrument_id) {
                parse_spread_instrument_id_to_legs(&instrument_id)?
                    .into_iter()
                    .map(|(leg_id, _)| leg_id)
                    .collect()
            } else {
                vec![instrument_id]
            };
            let instrument_provider = self.instrument_request_provider(bounded, &request_ids)?;
            let timeout = Duration::from_secs(self.config.request_timeout);
            let refresh_from = force_update.then(|| Arc::clone(&self.instrument_provider));
            let data_sender = self.data_sender.clone();
            let clock = self.clock;
            let request_id = cmd.request_id;
            let client_id = cmd.client_id.unwrap_or(self.client_id);
            let params = cmd.params.clone();
            let start_nanos = cmd.start.map(datetime_to_unix_nanos);
            let end_nanos = cmd.end.map(datetime_to_unix_nanos);

            let client_clone = client.as_arc().clone();

            self.spawn_command(async move {
                let filters = params_to_string_filters(params.as_ref());

                let loaded = match load_requested_instrument(
                    &instrument_provider,
                    &client_clone,
                    instrument_id,
                    refresh_from.as_deref(),
                    filters,
                    (!bounded).then_some(&data_sender),
                    timeout,
                )
                .await
                {
                    Ok(loaded) => loaded,
                    Err(e) => {
                        log::error!("Failed to fetch contract details for {instrument_id}: {e:?}");
                        let reason =
                            format!("Failed to fetch contract details for {instrument_id}: {e:#}");

                        if let Err(e) = data_sender.send(request_failure(request_id, reason)) {
                            log::error!("Failed to send instrument request failure: {e}");
                        }
                        return;
                    }
                };

                let coverage = HistoryCoverage::unless_failed(
                    &loaded.failures,
                    instrument_coverage(instrument_id, force_update, &loaded.instrument_ids),
                );
                let event = match (instrument_provider.find(&instrument_id), coverage) {
                    (_, HistoryCoverage::Failed(reason))
                        if !loaded.instrument_ids.contains(&instrument_id) =>
                    {
                        request_failure(request_id, reason)
                    }
                    (Some(instrument), coverage) => {
                        let coverage = instrument_window_coverage(
                            coverage,
                            std::slice::from_ref(&instrument),
                            cmd.start,
                            cmd.end,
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
                        history_event(request_id, response, coverage)
                    }
                    (None, _) => request_failure(
                        request_id,
                        format!("Instrument {instrument_id} not found after loading its contract"),
                    ),
                };

                if let Err(e) = data_sender.send(event) {
                    log::error!("Failed to send instrument response: {e}");
                }
            });

            return Ok(());
        } else {
            // Instrument already in provider
            self.instrument_provider
                .find(&instrument_id)
                .context(format!("Instrument {instrument_id} not found in provider"))?
        };

        let start_nanos = cmd.start.map(datetime_to_unix_nanos);
        let end_nanos = cmd.end.map(datetime_to_unix_nanos);

        let coverage = instrument_window_coverage(
            instrument_coverage(instrument_id, false, &[]),
            std::slice::from_ref(&instrument),
            cmd.start,
            cmd.end,
        );
        let response = DataResponse::Instrument(Box::new(InstrumentResponse::new(
            cmd.request_id,
            cmd.client_id.unwrap_or(self.client_id),
            instrument_id,
            instrument,
            start_nanos,
            end_nanos,
            self.clock.get_time_ns(),
            cmd.params,
        )));
        let event = history_event(cmd.request_id, response, coverage);

        if let Err(e) = self.data_sender.send(event) {
            log::error!("Failed to send instrument response: {e}");
        }

        Ok(())
    }

    fn start_instruments_request(&self, cmd: RequestInstruments) -> anyhow::Result<()> {
        log::debug!("Requesting all instruments for venue: {:?}", cmd.venue);

        let client = self.connected_client()?;

        let force_update = force_instrument_update_param(cmd.params.as_ref());

        let mut contract_specs_to_load: Vec<serde_json::Value> = Vec::new();
        let mut failures = Vec::new();

        let ib_contracts = cmd
            .params
            .as_ref()
            .and_then(|params| params.get("ib_contracts"));
        let timeout = Duration::from_secs(self.config.request_timeout);
        let refresh_all = force_update && ib_contracts.is_none();
        if let Some(ib_contracts_value) = ib_contracts {
            match ib_contracts_value {
                serde_json::Value::Array(contract_specs) => {
                    log::debug!(
                        "Parsed {} structured contract specs from ib_contracts",
                        contract_specs.len()
                    );
                    contract_specs_to_load = contract_specs.clone();
                }
                serde_json::Value::String(ib_contracts_json_str) => {
                    match serde_json::from_str::<serde_json::Value>(ib_contracts_json_str) {
                        Ok(serde_json::Value::Array(contract_specs)) => {
                            log::debug!(
                                "Parsed {} contract specs from ib_contracts JSON",
                                contract_specs.len()
                            );
                            log::debug!("Parsed ib_contracts payload: {ib_contracts_json_str}");
                            contract_specs_to_load = contract_specs;
                        }
                        Ok(value) => {
                            log::warn!(
                                "Expected ib_contracts JSON array, received {value}. Continuing without contracts"
                            );
                            failures.push(format!(
                                "Expected ib_contracts JSON array, received {value}"
                            ));
                        }
                        Err(e) => {
                            log::warn!(
                                "Failed to parse ib_contracts JSON: {e}. Continuing without contracts"
                            );
                            failures.push(format!("Failed to parse ib_contracts JSON: {e}"));
                        }
                    }
                }
                value => {
                    log::warn!(
                        "Expected ib_contracts array or JSON string, received {value}. Continuing without contracts"
                    );
                    failures.push(format!(
                        "Expected ib_contracts array or JSON string, received {value}"
                    ));
                }
            }
        }

        // If force_update is requested or we need to batch load, spawn async task
        let live_provider = &self.instrument_provider;
        let client_clone = client.as_arc().clone();
        let data_sender = self.data_sender.clone();
        let clock = self.clock;
        let request_id = cmd.request_id;
        let client_id = cmd.client_id.unwrap_or(self.client_id);
        let venue = cmd.venue.unwrap_or(*IB_VENUE);
        let params = cmd.params.clone();
        let start_nanos = cmd.start.map(datetime_to_unix_nanos);
        let end_nanos = cmd.end.map(datetime_to_unix_nanos);

        let contract_count = contract_specs_to_load.len();
        if contract_count > 0 || refresh_all {
            let bounded = cmd.start.is_some() || cmd.end.is_some();
            let contract_specs_to_load_clone = contract_specs_to_load;
            let return_loaded_only = !contract_specs_to_load_clone.is_empty();
            let reload_ids: Vec<_> = if force_update && !return_loaded_only {
                live_provider
                    .get_all()
                    .into_iter()
                    .map(|instrument| instrument.id())
                    .filter(|instrument_id| {
                        !bounded || venue == *IB_VENUE || instrument_id.venue == venue
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let instrument_provider = self.instrument_request_provider(bounded, &reload_ids)?;
            let live_provider = Arc::clone(live_provider);

            self.spawn_command(async move {
                let mut failures = failures;
                let mut loaded_instrument_ids = Vec::new();
                let matches_venue = |id: &InstrumentId| cmd.venue.is_none_or(|venue| id.venue == venue);

                for contract_spec in contract_specs_to_load_clone {
                    let contract =
                        match parse_requested_contract(&contract_spec)
                        {
                            Ok(contract) => contract,
                            Err(e) => {
                                log::warn!(
                                    "Failed to parse IB contract spec {contract_spec:?}: {e}"
                                );
                                failures.push(format!(
                                    "Failed to parse IB contract spec {contract_spec}: {e}"
                                ));
                                continue;
                            }
                        };

                    log::debug!(
                        "Loading instrument from IB contract spec (sec_type={:?}, symbol={}, local_symbol={}, exchange={}, expiry={})",
                        contract.security_type,
                        contract.symbol.as_str(),
                        contract.local_symbol.as_str(),
                        contract.exchange.as_str(),
                        expiry_text(&contract.last_trade_date_or_contract_month)
                    );

                    let result = instrument_provider
                        .load_contract_spec_with_failures(
                            &client_clone,
                            &contract,
                            Some(&contract_spec),
                            force_update,
                            timeout,
                        )
                        .await;

                    if let Err(e) = &result {
                        log::warn!(
                            "Failed to load IB contract spec {contract_spec:?}: {e}"
                        );
                    }
                    failures.extend(contract_spec_failures(&contract_spec, &result));

                    if let Ok(load) = result {
                        loaded_instrument_ids.extend(load.instrument_ids);
                    }
                }

                if refresh_all {
                    let mut refreshed = instrument_provider
                        .refresh_instruments(&client_clone, &live_provider, cmd.venue, timeout).await;
                    loaded_instrument_ids.append(&mut refreshed.instrument_ids);
                    failures.append(&mut refreshed.failures);
                }

                loaded_instrument_ids.retain(matches_venue);
                let instruments = instrument_provider.find_all(&loaded_instrument_ids);
                let instruments_count = instruments.len();
                let coverage = instrument_window_coverage(
                    instruments_coverage(force_update, contract_count, &failures),
                    &instruments,
                    cmd.start,
                    cmd.end,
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

                if let Err(e) = data_sender.send(history_event(request_id, response, coverage)) {
                    log::error!("Failed to send instruments response: {e}");
                } else {
                    log::debug!(
                        "Successfully sent {} instruments response (loaded {} new instruments)",
                        instruments_count,
                        loaded_instrument_ids.len()
                    );
                }
            });
        } else {
            let response = DataResponse::Instruments(InstrumentsResponse::new(
                cmd.request_id,
                cmd.client_id.unwrap_or(self.client_id),
                venue,
                venue_instruments(&self.instrument_provider, venue),
                start_nanos,
                end_nanos,
                self.clock.get_time_ns(),
                cmd.params,
            ));
            let coverage = instruments_coverage(force_update, contract_count, &failures);

            if let Err(e) = self
                .data_sender
                .send(history_event(cmd.request_id, response, coverage))
            {
                log::error!("Failed to send instruments response: {e}");
            } else {
                log::debug!("Successfully sent loaded instruments response");
            }
        }

        Ok(())
    }

    fn start_quotes_request(&self, cmd: &RequestQuotes) -> anyhow::Result<()> {
        let instrument_id = cmd.single_instrument_id()?;

        log::debug!("Requesting quotes for {instrument_id}");

        let client = self.connected_client()?;

        let ResolvedInstrument {
            prices,
            size_precision,
            contract,
            ..
        } = self.resolve_instrument(instrument_id)?;

        let limit = cmd
            .limit
            .map(|limit| limit.get())
            .or_else(|| cmd.start.is_none().then_some(HISTORICAL_TICK_DEFAULT_LIMIT));
        let data_sender = self.data_sender.clone();
        let clock = self.clock;
        let request_id = cmd.request_id;
        let client_id = cmd.client_id.unwrap_or(self.client_id);
        let params = cmd.params.clone();
        let start_nanos = cmd.start.map(datetime_to_unix_nanos);
        let end_nanos = cmd.end.map(datetime_to_unix_nanos);

        let client_clone = client.as_arc().clone();
        let start_nanos_clone = start_nanos;
        let end_nanos_clone = end_nanos;
        let cmd_start = cmd.start;
        let cmd_end = cmd.end;
        let use_regular_trading_hours = self.config.use_regular_trading_hours;
        let trading_hours = request_trading_hours(use_regular_trading_hours);
        let is_continuous_future = contract.security_type == Some(SecurityType::ContinuousFuture);

        self.spawn_command(async move {
            // Taken before the first fetch, which serves the end of the window
            let requested_at = clock.get_time_ns();
            let mut all_quotes = Vec::new();
            let end = cmd_end.unwrap_or_else(jiff::Timestamp::now);
            let TickWindow {
                ticks,
                stop,
                mut failures,
                error,
            } = TickWindow::from_paged(
                page_historical_ticks(&client_clone, &contract, cmd_start, end, limit)
                    .trading_hours(trading_hours)
                    .bid_ask(IgnoreSize::No)
                    .await,
                |tick| tick.time,
                |e| retain_interrupted_bid_ask_ticks(e, cmd_start, end, None),
            );

            if let Some(error) = error {
                let failure =
                    format!("Historical quotes request failed for {instrument_id}: {error:?}");
                log::error!("{failure}");
                failures.push(failure);
            }

            let has_full_second = fills_tick_page(&ticks, |tick| tick.time);
            let mut skipped = 0_usize;

            for tick in ticks {
                let ts_event = super::convert::ib_timestamp_to_unix_nanos(&tick.time);
                if !historical_tick_in_range(ts_event, start_nanos_clone, end_nanos_clone) {
                    continue;
                }
                let ts_init = ts_event;

                match super::parse::parse_quote_tick(
                    instrument_id,
                    Some(tick.price_bid),
                    Some(tick.price_ask),
                    Some(tick.size_bid),
                    Some(tick.size_ask),
                    prices,
                    size_precision,
                    ts_event,
                    ts_init,
                ) {
                    Ok(quote_tick) => all_quotes.push(quote_tick),
                    Err(e) => {
                        log::warn!("Failed to parse quote tick: {e:?}");
                        skipped += usize::from(is_expected_tick_drop(&e));
                        failures.extend(tick_parse_failure(
                            "quote",
                            instrument_id,
                            &e,
                            ts_event,
                            (start_nanos_clone, end_nanos_clone),
                        ));
                    }
                }
            }

            retain_historical_ticks_in_range(
                &mut all_quotes,
                start_nanos_clone,
                end_nanos_clone,
                |quote| quote.ts_event,
            );

            all_quotes.sort_by_key(|q| q.ts_event);
            if let Some(limit) = limit
                && all_quotes.len() > limit
            {
                all_quotes = all_quotes.split_off(all_quotes.len() - limit);
            }

            let quotes_count = all_quotes.len();
            let ts_init = clock.get_time_ns();
            let final_window = window_is_final(
                use_regular_trading_hours,
                end_nanos_clone,
                requested_at,
                HISTORY_SETTLE_DELAY_NS,
            );
            let response = DataResponse::Quotes(QuotesResponse::new(
                request_id,
                client_id,
                instrument_id,
                all_quotes,
                start_nanos_clone,
                end_nanos_clone,
                ts_init,
                params,
            ));
            let coverage = tick_coverage(start_nanos_clone, limit, stop, final_window, &failures)
                // IB may restate a continuous future's past at a roll
                .unverified_if(is_continuous_future, UNVERIFIED_CONTINUOUS_FUTURE)
                // Paging moves past a full second, whether or not IB held more ticks in it
                .unverified_if(has_full_second, UNVERIFIED_FULL_SECOND)
                // A later request must still ask IB for the ticks dropped here
                .unverified_if(
                    skipped > 0,
                    "IB sent quote sizes the instrument cannot represent",
                );

            if let Err(e) = data_sender.send(history_event(request_id, response, coverage)) {
                log::error!("Failed to send quotes response: {e}");
            } else {
                log::debug!("Successfully sent {quotes_count} quotes for {instrument_id}");
            }
        });

        Ok(())
    }

    fn start_trades_request(&self, cmd: &RequestTrades) -> anyhow::Result<()> {
        let instrument_id = cmd.single_instrument_id()?;

        log::debug!("Requesting trades for {instrument_id}");

        let ResolvedInstrument {
            prices,
            size_precision,
            contract,
            ..
        } = self.resolve_instrument(instrument_id)?;

        // An error fails the request; returning without a response would leave it pending
        let security_type = contract
            .security_type
            .as_ref()
            .context("IB contract has no security type")?;
        anyhow::ensure!(
            ib_serves_historical_trade_ticks(security_type),
            "Interactive Brokers serves no historical trades for {security_type:?} instruments: {instrument_id}"
        );

        let client = self.connected_client()?;

        let limit = cmd
            .limit
            .map(|limit| limit.get())
            .or_else(|| cmd.start.is_none().then_some(HISTORICAL_TICK_DEFAULT_LIMIT));
        let data_sender = self.data_sender.clone();
        let clock = self.clock;
        let request_id = cmd.request_id;
        let client_id = cmd.client_id.unwrap_or(self.client_id);
        let params = cmd.params.clone();
        let start_nanos = cmd.start.map(datetime_to_unix_nanos);
        let end_nanos = cmd.end.map(datetime_to_unix_nanos);

        let client_clone = client.as_arc().clone();
        let start_nanos_clone = start_nanos;
        let end_nanos_clone = end_nanos;
        let cmd_start = cmd.start;
        let cmd_end = cmd.end;
        let use_regular_trading_hours = self.config.use_regular_trading_hours;
        let trading_hours = request_trading_hours(use_regular_trading_hours);
        let is_continuous_future = contract.security_type == Some(SecurityType::ContinuousFuture);

        self.spawn_command(async move {
            // Taken before the first fetch, which serves the end of the window
            let requested_at = clock.get_time_ns();
            let mut all_trades = Vec::new();
            let end = cmd_end.unwrap_or_else(jiff::Timestamp::now);
            let TickWindow {
                ticks,
                stop,
                mut failures,
                error,
            } = TickWindow::from_paged(
                page_historical_ticks(&client_clone, &contract, cmd_start, end, limit)
                    .trading_hours(trading_hours)
                    .last()
                    .await,
                |tick| tick.time,
                |e| retain_interrupted_trade_ticks(e, cmd_start, end, None),
            );

            if let Some(error) = error {
                let failure = match &error {
                    ibapi::Error::UnexpectedTickKind { .. } => {
                        format!("Interactive Brokers serves no trades for {instrument_id}: {error}")
                    }
                    error => {
                        format!("Historical trades request failed for {instrument_id}: {error:?}")
                    }
                };
                log::error!("{failure}");
                failures.push(failure);
            }

            let has_full_second = fills_tick_page(&ticks, |tick| tick.time);
            let mut skipped = 0_usize;

            for tick in ticks {
                let ts_event = super::convert::ib_timestamp_to_unix_nanos(&tick.time);
                if !historical_tick_in_range(ts_event, start_nanos_clone, end_nanos_clone) {
                    continue;
                }
                let ts_init = ts_event;

                // Generate trade ID from exchange and special conditions if available
                let trade_id = None;

                let size = tick.size;

                // IB reports some trades with a zero size, which a Nautilus trade
                // cannot hold; they are not part of the window
                if size == 0.0 {
                    log::debug!(
                        "Skipping historical trade tick with zero size for {instrument_id}"
                    );
                    continue;
                }

                match super::parse::parse_trade_tick(
                    instrument_id,
                    tick.price,
                    size,
                    prices,
                    size_precision,
                    ts_event,
                    ts_init,
                    trade_id,
                ) {
                    Ok(trade_tick) => all_trades.push(trade_tick),
                    Err(e) => {
                        log_tick_parse_error("trade", instrument_id, &e);
                        skipped += usize::from(is_expected_tick_drop(&e));
                        failures.extend(tick_parse_failure(
                            "trade",
                            instrument_id,
                            &e,
                            ts_event,
                            (start_nanos_clone, end_nanos_clone),
                        ));
                    }
                }
            }

            log_skipped_trades(instrument_id, skipped);

            retain_historical_ticks_in_range(
                &mut all_trades,
                start_nanos_clone,
                end_nanos_clone,
                |trade| trade.ts_event,
            );

            all_trades.sort_by_key(|t| t.ts_event);

            // Numbered before the limit, so a trade keeps its ID under every limit
            let mut occurrences = TradeIdOccurrences::default();

            for trade in &mut all_trades {
                occurrences.number(trade);
            }

            if let Some(limit) = limit
                && all_trades.len() > limit
            {
                all_trades = all_trades.split_off(all_trades.len() - limit);
            }

            let trades_count = all_trades.len();
            let ts_init = clock.get_time_ns();
            let final_window = window_is_final(
                use_regular_trading_hours,
                end_nanos_clone,
                requested_at,
                HISTORY_SETTLE_DELAY_NS,
            );
            let response = DataResponse::Trades(TradesResponse::new(
                request_id,
                client_id,
                instrument_id,
                all_trades,
                start_nanos_clone,
                end_nanos_clone,
                ts_init,
                params,
            ));
            let coverage = tick_coverage(start_nanos_clone, limit, stop, final_window, &failures)
                // IB may restate a continuous future's past at a roll
                .unverified_if(is_continuous_future, UNVERIFIED_CONTINUOUS_FUTURE)
                // Paging moves past a full second, whether or not IB held more ticks in it
                .unverified_if(has_full_second, UNVERIFIED_FULL_SECOND);

            if let Err(e) = data_sender.send(history_event(request_id, response, coverage)) {
                log::error!("Failed to send trades response: {e}");
            } else {
                log::debug!("Successfully sent {trades_count} trades for {instrument_id}");
            }
        });

        Ok(())
    }

    fn start_bars_request(&self, cmd: &RequestBars) -> anyhow::Result<()> {
        let selector = cmd
            .params
            .as_ref()
            .and_then(|params| params.get(WHAT_TO_SHOW_KEY))
            .filter(|value| !value.is_null())
            .map(parse_what_to_show)
            .transpose()?;

        if let Some(selector) = selector
            && is_volatility_what_to_show(selector.ibapi_what_to_show())
        {
            anyhow::bail!(
                "IB `what_to_show` {selector} returns volatility, not prices: request `{}` custom data instead",
                InteractiveBrokersVolatilityBar::type_name_static(),
            );
        }

        self.spawn_bars_request(cmd, selector, None)
    }

    // Serves `InteractiveBrokersVolatilityBar` data: the `what_to_show` volatility series of IB
    // for the instrument and interval of the `bar_type` metadata
    fn start_volatility_request(&self, request: RequestCustomData) -> anyhow::Result<()> {
        let type_name = request.data_type.type_name();
        let volatility_type_name = InteractiveBrokersVolatilityBar::type_name_static();
        anyhow::ensure!(
            type_name == volatility_type_name,
            "Interactive Brokers serves no custom data of type {type_name}",
        );
        let metadata = request.data_type.metadata();
        let bar_type = metadata
            .and_then(|metadata| metadata.get(BAR_TYPE_KEY))
            .and_then(|value| value.as_str())
            .with_context(|| format!("`{volatility_type_name}` data requires `bar_type` metadata"))?
            .parse::<BarType>()
            .with_context(|| format!("`{volatility_type_name}` data has invalid `bar_type`"))?;
        let selector = metadata
            .and_then(|metadata| metadata.get(WHAT_TO_SHOW_KEY))
            .with_context(|| {
                format!("`{volatility_type_name}` data requires `what_to_show` metadata")
            })
            .and_then(parse_what_to_show)?;
        anyhow::ensure!(
            is_volatility_what_to_show(selector.ibapi_what_to_show()),
            "`{volatility_type_name}` data requires `what_to_show` HISTORICAL_VOLATILITY or OPTION_IMPLIED_VOLATILITY, not {selector}",
        );
        // The data engine keys catalogs on the data type and its identifier, not its metadata
        let identifier = format!("{bar_type}-{selector}");
        anyhow::ensure!(
            request.data_type.identifier() == Some(identifier.as_str()),
            "`{volatility_type_name}` data requires the identifier `{identifier}`, which keys catalogs by bar type and series",
        );
        let cmd = RequestBars::new(
            bar_type,
            request.start,
            request.end,
            request.limit,
            Some(request.client_id),
            request.request_id,
            request.ts_init,
            request.params,
        );

        self.spawn_bars_request(&cmd, Some(selector), Some(request.data_type))
    }

    // Fetches the bars of `cmd` from the IB series `selector`, or the one its bar type implies,
    // and answers with bars, or with custom data of `custom_data_type`
    fn spawn_bars_request(
        &self,
        cmd: &RequestBars,
        selector: Option<IbHistoricalWhatToShow>,
        custom_data_type: Option<DataType>,
    ) -> anyhow::Result<()> {
        let bar_type = cmd.single_bar_type()?;
        ensure_supported_bar_price_type(&bar_type)?;

        log::debug!("Requesting bars for {bar_type}");

        anyhow::ensure!(
            bar_type.spec().is_time_aggregated(),
            "Cannot request {bar_type} bars: only time bars are aggregated by Interactive Brokers"
        );

        let client = self.connected_client()?;

        let instrument_id = bar_type.instrument_id();
        let ResolvedInstrument {
            prices,
            size_precision,
            contract,
            ..
        } = self.resolve_instrument(instrument_id)?;

        let ib_bar_size = bar_type_to_ib_bar_size(&bar_type)
            .context("Failed to convert bar type to IB bar size")?;
        let security_type = contract
            .security_type
            .as_ref()
            .context("IB contract has no security type")?;
        let ib_what_to_show = bar_request_what_to_show(bar_type, security_type, selector)?;

        // Omit the end date for continuous futures (IB error 10339).
        let is_continuous_future = contract.security_type == Some(SecurityType::ContinuousFuture);
        let range = bar_request_range(cmd.start, cmd.end, None, is_continuous_future);
        if let Some(range) = range {
            range.validate_duration(&bar_type.spec())?;
        }

        let data_sender = self.data_sender.clone();
        let clock = self.clock;
        let request_id = cmd.request_id;
        let client_id = cmd.client_id.unwrap_or(self.client_id);
        let params = cmd.params.clone();
        let start_nanos = cmd.start.map(datetime_to_unix_nanos);
        let end_nanos = cmd.end.map(datetime_to_unix_nanos);
        let limit = cmd.limit.map(|limit| limit.get());

        let client_clone = client.as_arc().clone();
        let use_regular_trading_hours = self.config.use_regular_trading_hours;
        let reply_timeout = Duration::from_secs(self.config.request_timeout);
        let trading_hours = request_trading_hours(use_regular_trading_hours);
        let us_listing = self.instrument_provider.lists_in_us(&instrument_id);

        self.spawn_command(async move {
            // Taken before the first fetch, which serves the end of the window
            let requested_at = clock.get_time_ns();
            // Set for a bar closing in the window whose week or month IB had not finished
            let mut has_partial_period = false;

            let (mut all_bars, page_coverage) = match range {
                Some(range) => {
                    fetch_bar_window(
                        bar_type,
                        range.requests(&bar_type.spec(), is_continuous_future),
                        |bar_request| {
                            bar_request.download(
                                &client_clone,
                                || {
                                    client_clone
                                        .historical_data(&contract, ib_bar_size)
                                        .what_to_show(ib_what_to_show)
                                        .trading_hours(trading_hours)
                                },
                                reply_timeout,
                            )
                        },
                        |ib_bar| {
                            historical_bar_to_nautilus_bar(
                                ib_bar,
                                bar_type,
                                prices,
                                size_precision,
                                ib_what_to_show,
                            )
                            .map(|bar| {
                                let keep = range.contains_bar(
                                    &bar,
                                    requested_at,
                                    trading_hours,
                                    contract.security_type.as_ref(),
                                    us_listing,
                                );
                                has_partial_period |=
                                    !keep && range.contains(bar.ts_event, requested_at);
                                keep.then_some(bar)
                            })
                        },
                    )
                    .await
                }
                None => (
                    Vec::new(),
                    HistoryCoverage::Unverified(UNVERIFIED_END_BEFORE_START),
                ),
            };

            if all_bars.is_empty() {
                log::warn!("No bar data received for {bar_type}");
            }

            all_bars.sort_by_key(|b| b.ts_event);
            all_bars.dedup();
            if let Some(limit) = limit
                && all_bars.len() > limit
            {
                all_bars = all_bars.split_off(all_bars.len() - limit);
            }

            let bars_count = all_bars.len();
            let ts_init = clock.get_time_ns();
            let final_window = window_is_final(
                use_regular_trading_hours,
                end_nanos,
                requested_at,
                bar_settle_delay(&bar_type),
            );

            let response = if let Some(data_type) = custom_data_type {
                DataResponse::Data(CustomDataResponse::new(
                    request_id,
                    client_id,
                    Some(bar_type.instrument_id().venue),
                    data_type.clone(),
                    volatility_bars(&all_bars, ib_what_to_show, &data_type),
                    start_nanos,
                    end_nanos,
                    ts_init,
                    params,
                ))
            } else {
                DataResponse::Bars(BarsResponse::new(
                    request_id,
                    client_id,
                    bar_type,
                    all_bars,
                    start_nanos,
                    end_nanos,
                    ts_init,
                    params,
                ))
            };
            let coverage = bar_coverage(
                range,
                limit,
                final_window,
                ib_serves_historical_price_type(bar_type.spec().price_type),
                page_coverage,
            )
            // IB takes no end date for a continuous future and may restate its past at a roll
            .unverified_if(is_continuous_future, UNVERIFIED_CONTINUOUS_FUTURE)
            // The week or month can have traded last before the window's end, as before a holiday
            .unverified_if(
                has_partial_period,
                "IB had not finished a week or month bar closing in the window",
            )
            .unverified_if(
                !calendar_window_is_whole(
                    &bar_type.spec(),
                    contract.security_type.as_ref(),
                    end_nanos,
                ),
                "the window does not prove that its calendar bars are whole",
            );

            if let Err(e) = data_sender.send(history_event(request_id, response, coverage)) {
                log::error!("Failed to send bars response: {e}");
            } else {
                log::debug!("Successfully sent {bars_count} bars for {bar_type}");
            }
        });

        Ok(())
    }
}

impl InteractiveBrokersDataClient {
    fn instrument_request_provider(
        &self,
        bounded: bool,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<Arc<InteractiveBrokersInstrumentProvider>> {
        if !bounded {
            return Ok(Arc::clone(&self.instrument_provider));
        }

        let mut config = self.config.instrument_provider.clone();
        config.cache_path = None;
        let provider = InteractiveBrokersInstrumentProvider::new(config)?;
        provider.seed_contract_routes(&self.instrument_provider, instrument_ids);
        Ok(Arc::new(provider))
    }

    fn has_subscription(
        &self,
        instrument_id: InstrumentId,
        subscription_type: SubscriptionType,
    ) -> anyhow::Result<bool> {
        let subscriptions = lock(&self.subscriptions)?;
        Ok(subscriptions.contains_key(&(instrument_id, subscription_type)))
    }
}

impl Drop for InteractiveBrokersDataClient {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl InteractiveBrokersDataClient {
    fn subscribe_quotes_member(
        &self,
        instrument_id: InstrumentId,
        cmd: &SubscribeQuotes,
    ) -> anyhow::Result<()> {
        log::debug!("Subscribing to quotes for {instrument_id}");

        if self.has_subscription(instrument_id, SubscriptionType::Quotes)? {
            log::debug!("Quote subscription already active for {instrument_id}");
            return Ok(());
        }

        let client = self.connected_client()?;
        let resolved = self.resolve_instrument(instrument_id)?;
        let contract = resolved.contract;

        // BAG contracts have SecurityType::Spread or combo_legs populated
        let is_bag = matches!(
            contract.security_type,
            Some(ibapi::contracts::SecurityType::Spread)
        ) || !contract.combo_legs.is_empty();
        let batch_quotes =
            bool_param(cmd.params.as_ref(), "batch_quotes").unwrap_or(self.config.batch_quotes);

        let use_market_data = is_bag || batch_quotes;
        let quote_cache = Arc::clone(&self.quote_cache);
        let ignore_size_updates = self.config.ignore_quote_tick_size_updates;

        self.start_subscription(
            (instrument_id, SubscriptionType::Quotes),
            client,
            resolved.prices,
            resolved.size_precision,
            "Quote",
            instrument_id.to_string(),
            move |context| async move {
                if use_market_data {
                    // Use market_data (reqMktData) for BAG contracts or when batch_quotes is requested
                    log::debug!(
                        "Using market_data subscription for {instrument_id} (BAG: {is_bag}, batch_quotes: {batch_quotes})"
                    );
                    return handle_quote_subscription(
                        context,
                        contract,
                        quote_cache,
                        ignore_size_updates,
                    )
                    .await;
                }

                // Try tick_by_tick_bid_ask first for regular contracts (better performance)
                // Fallback to market_data if it fails (e.g., for BAG contracts not detected upfront)
                log::debug!("Attempting tick_by_tick_bid_ask subscription for {instrument_id}");
                let fallback = context.restarted();

                if let Err(e) =
                    handle_tick_by_tick_quote_subscription(context, contract.clone()).await
                {
                    log::warn!(
                        "tick_by_tick_bid_ask failed for {instrument_id} (may be BAG contract), falling back to market_data: {e:?}"
                    );

                    // Fallback to market_data (reqMktData) - works for BAG contracts
                    if let Err(fallback_err) = handle_quote_subscription(
                        fallback,
                        contract,
                        quote_cache,
                        ignore_size_updates,
                    )
                    .await
                    {
                        log::error!(
                            "Quote subscription fallback also failed for {instrument_id}: {fallback_err:?}"
                        );
                    } else {
                        log::debug!(
                            "Successfully subscribed to {instrument_id} using market_data fallback"
                        );
                    }
                }
                Ok(())
            },
        )?;

        log::debug!(
            "Quote subscription started for {instrument_id} (method: {})",
            if use_market_data {
                "market_data"
            } else {
                "tick_by_tick_bid_ask"
            }
        );
        Ok(())
    }

    fn connected_client(&self) -> anyhow::Result<&SharedClientHandle> {
        self.ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")
    }

    fn resolve_instrument(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<ResolvedInstrument> {
        let instrument = self
            .instrument_provider
            .find(&instrument_id)
            .or_else(|| {
                let instrument = self
                    .cache
                    .as_ref()?
                    .borrow()
                    .instrument(&instrument_id)?
                    .clone();
                self.instrument_provider
                    .add_cached_instruments([instrument]);
                self.instrument_provider.find(&instrument_id)
            })
            .context(format!("Instrument {instrument_id} not found in provider"))?;
        let prices = IbPriceConverter::for_instrument(
            &instrument,
            self.instrument_provider.get_price_magnifier(&instrument_id),
        );
        let size_precision = instrument.size_precision();
        let contract = self
            .instrument_provider
            .resolve_contract_for_instrument(instrument_id)
            .context("Failed to convert instrument_id to IB contract")?;

        Ok(ResolvedInstrument {
            instrument,
            contract,
            prices,
            size_precision,
        })
    }

    // Registers `key` before its task starts, so a stream that fails at once cannot end before
    // its registration exists, then runs `stream` on a session task; the registration is
    // released when the task ends, and an error is logged under `kind` and `subject`
    #[allow(clippy::too_many_arguments)] // Each subscription kind supplies its own stream inputs.
    fn start_subscription<F, Fut>(
        &self,
        key: SubscriptionKey,
        client: &SharedClientHandle,
        prices: IbPriceConverter,
        size_precision: u8,
        kind: &'static str,
        subject: String,
        stream: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(StreamContext) -> Fut,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let cancellation_token = self.cancellation_token.child_token();
        let id = next_subscription_id();
        lock(&self.subscriptions)?.insert(
            key,
            SubscriptionInfo {
                cancellation_token: cancellation_token.clone(),
                id,
            },
        );
        let guard = SubscriptionGuard {
            subscriptions: Arc::clone(&self.subscriptions),
            key,
            id,
        };

        let stream = stream(StreamContext {
            stream_config: StreamConfig::new(self.client_id, &self.config),
            delivered: Arc::default(),
            client: client.as_arc().clone(),
            data_sender: self.data_sender.clone(),
            clock: self.clock,
            cancellation_token,
            instrument_id: key.0,
            prices,
            size_precision,
        });
        let task = async move {
            if let Err(e) = stream.await {
                log::error!("{kind} subscription error for {subject}: {e:?}");
            }

            guard.release();
        };

        self.session_tasks
            .spawn(task)
            .context("failed to register IB data subscription task")
    }

    // Cancels the stream registered under `key`, naming it `plural` and `singular` in logs
    fn stop_subscription(
        &self,
        key: SubscriptionKey,
        subject: &dyn std::fmt::Display,
        plural: &str,
        singular: &str,
    ) -> anyhow::Result<()> {
        log::debug!("Unsubscribing from {plural} for {subject}");

        if let Some(info) = lock(&self.subscriptions)?.remove(&key) {
            info.cancellation_token.cancel();
            log::debug!("Unsubscribed from {plural} for {subject}");
        } else {
            log::warn!("No active {singular} subscription found for {subject}");
        }

        Ok(())
    }
}

// Loads a requested instrument into the provider. A generic spread is built as an IB BAG from its
// qualified legs, as `load_ids` does, and its legs are published first because spread fills update
// the leg positions.
async fn load_requested_instrument(
    instrument_provider: &InteractiveBrokersInstrumentProvider,
    client: &ibapi::Client,
    instrument_id: InstrumentId,
    refresh_from: Option<&InteractiveBrokersInstrumentProvider>,
    filters: Option<HashMap<String, String>>,
    data_sender: Option<&EventSender<DataEvent>>,
    timeout: Duration,
) -> anyhow::Result<ContractSpecLoad> {
    let loaded = instrument_provider
        .load_instrument_with_failures(client, instrument_id, refresh_from, filters, timeout)
        .await?;

    if is_spread_instrument_id(&instrument_id)
        && loaded.instrument_ids.contains(&instrument_id)
        && let Some(data_sender) = data_sender
    {
        let leg_ids = parse_spread_instrument_id_to_legs(&instrument_id)?
            .into_iter()
            .map(|(leg_id, _)| leg_id)
            .collect::<Vec<_>>();

        for leg in instrument_provider.find_all(&leg_ids) {
            if let Err(e) = data_sender.send(DataEvent::Data(leg.into())) {
                log::error!("Failed to send spread leg instrument: {e}");
            }
        }
    }

    Ok(loaded)
}

/// Whether an IB historical or instrument request returned everything it asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HistoryCoverage {
    /// The response holds the whole requested window, or every requested instrument.
    Complete,
    /// A request, a stream item, or a row failed, so the response may miss part of the request.
    Failed(String),
    /// The window cannot be confirmed, for the reason it holds: such as no start was given, a
    /// limit ended the request, or IB's reply does not prove it holds the whole window.
    Unverified(&'static str),
}

impl HistoryCoverage {
    /// Returns [`Failed`](Self::Failed) with `failures` joined when there are any, else `coverage`.
    fn unless_failed(failures: &[String], coverage: Self) -> Self {
        if failures.is_empty() {
            coverage
        } else {
            Self::Failed(failures.join("; "))
        }
    }

    /// Returns [`Unverified`](Self::Unverified) with `reason` in place of
    /// [`Complete`](Self::Complete) when `unproven`, else `self`.
    fn unverified_if(self, unproven: bool, reason: &'static str) -> Self {
        match self {
            Self::Complete if unproven => Self::Unverified(reason),
            coverage => coverage,
        }
    }
}

struct TickWindow<T> {
    ticks: Vec<T>,
    stop: Option<PagingStop>,
    failures: Vec<String>,
    error: Option<ibapi::Error>,
}

impl<T> TickWindow<T> {
    fn from_paged(
        result: Result<
            ibapi::market_data::historical::TicksBetween<T>,
            ibapi::market_data::historical::TicksBetweenError<T>,
        >,
        timestamp: impl Fn(&T) -> time::OffsetDateTime,
        interrupted_rows: impl FnOnce(
            &mut ibapi::market_data::historical::TicksBetweenError<T>,
        ) -> Option<&mut Vec<T>>,
    ) -> Self {
        let (mut ticks, stop, error) = match result {
            Ok(result) => (result.ticks, Some(result.stop), None),
            Err(mut result) => {
                let mut ticks = interrupted_rows(&mut result).map_or_default(std::mem::take);
                ticks.append(&mut result.ticks);
                let error = match result.error {
                    ibapi::Error::TicksInterrupted(interrupted) => interrupted.error,
                    error => error,
                };
                (ticks, None, Some(error))
            }
        };
        let mut failures = Vec::new();
        let mut previous = None;
        ticks.retain(
            |tick| match historical_tick_timestamp(timestamp(tick), &mut previous) {
                Ok(_) => true,
                Err(e) => {
                    failures.push(e.to_string());
                    false
                }
            },
        );

        Self {
            ticks,
            stop,
            failures,
            error,
        }
    }
}

/// Returns the coverage of a backward historical tick request whose pagination ended with
/// `outcome`, or `None` when it requested no page.
///
/// Only pagination that reached `start` covers the window; with a `limit` the ticks are the
/// latest ones rather than the window. A window that is not final (see [`window_is_final`])
/// stays unverified.
fn tick_coverage(
    start: Option<UnixNanos>,
    limit: Option<usize>,
    stop: Option<PagingStop>,
    final_window: bool,
    failures: &[String],
) -> HistoryCoverage {
    let coverage = HistoryCoverage::Complete
        .unverified_if(start.is_none(), UNVERIFIED_NO_START)
        .unverified_if(limit.is_some(), UNVERIFIED_LIMIT)
        .unverified_if(!final_window, UNVERIFIED_NOT_FINAL)
        .unverified_if(
            stop != Some(PagingStop::ReachedStart),
            UNVERIFIED_SHORT_REACH,
        );

    HistoryCoverage::unless_failed(failures, coverage)
}

/// Returns the coverage of a historical bars request over `range`.
///
/// The `between` requests of a range with a start fetch every bar closing in it. A duration
/// request, used without a start and for continuous futures, is anchored to IB's trading time
/// and can fall outside the requested window. A window that is not final (see
/// [`window_is_final`]) stays unverified, and so do bars of a price type IB does not serve
/// itself: IB returns trade prices for them, which a catalog would store under the requested
/// price type.
fn bar_coverage(
    range: Option<BarRequestRange>,
    limit: Option<usize>,
    final_window: bool,
    price_type_served: bool,
    page_coverage: HistoryCoverage,
) -> HistoryCoverage {
    let request_coverage = HistoryCoverage::Complete
        .unverified_if(range.is_none(), UNVERIFIED_END_BEFORE_START)
        .unverified_if(
            !matches!(range, Some(BarRequestRange::Between(..))),
            UNVERIFIED_BY_DURATION,
        )
        .unverified_if(limit.is_some(), UNVERIFIED_LIMIT)
        .unverified_if(!final_window, UNVERIFIED_NOT_FINAL)
        .unverified_if(
            !price_type_served,
            "IB does not serve this price type and returns trade prices",
        );

    match (page_coverage, request_coverage) {
        (failed @ HistoryCoverage::Failed(_), _) => failed,
        (_, unverified @ HistoryCoverage::Unverified(_)) => unverified,
        (page_coverage, _) => page_coverage,
    }
}

/// Returns the bars of the IB requests fetching a bars window, and their coverage.
///
/// `fetch` runs one request; each request keeps the bars IB stamps within its own bounds (see
/// [`BarRequest::keeps`]), and `convert` turns an IB bar into a Nautilus bar, or `None` when the
/// bar falls outside the window. An explicit no-data notice allows paging to continue but leaves
/// the bounds unverified, as does an end marker reporting shorter bounds. A failed fetch or
/// missing end marker stops pagination. Usable rows from all returned pages stay in the response.
pub(super) async fn fetch_bar_window<F, Fut>(
    bar_type: BarType,
    requests: Vec<BarRequest>,
    mut fetch: F,
    mut convert: impl FnMut(&ibapi::market_data::historical::Bar) -> anyhow::Result<Option<Bar>>,
) -> (Vec<Bar>, HistoryCoverage)
where
    F: FnMut(BarRequest) -> Fut,
    Fut: std::future::Future<Output = BarPage>,
{
    let mut bars = Vec::new();
    let mut failures = Vec::new();
    let mut coverage = HistoryCoverage::Complete;

    for (index, bar_request) in requests.into_iter().enumerate() {
        if index > 0 {
            tokio::time::sleep(BAR_PAGE_INTERVAL).await;
        }
        let page = fetch(bar_request).await;
        for ib_bar in &page.bars {
            let result = match bar_request.keeps(ib_bar) {
                Ok(true) => convert(ib_bar),
                Ok(false) => continue,
                Err(e) => Err(e),
            };

            match result {
                Ok(Some(bar)) => bars.push(bar),
                Ok(None) => {}
                Err(e) => {
                    log::warn!("Failed to convert IB bar to Nautilus bar: {e:?}");
                    failures.push(format!("Failed to convert IB bar for {bar_type}: {e}"));
                }
            }
        }

        let (start, end) = match page.end {
            Ok(bounds) => bounds,
            Err(ibapi::Error::Notice(notice))
                if is_empty_bar_page(&notice) && page.bars.is_empty() =>
            {
                coverage = HistoryCoverage::Unverified(UNVERIFIED_EMPTY_PAGE);
                continue;
            }
            Err(e) => {
                let failure = if page.bars.is_empty() {
                    format!(
                        "Historical data request failed for {bar_type} over {bar_request:?}: {e}"
                    )
                } else {
                    format!(
                        "Historical data download for {bar_type} over {bar_request:?} ended before IB sent HistoricalDataEnd: {e}"
                    )
                };
                log::warn!("{failure}");
                failures.push(failure);
                break;
            }
        };

        if let BarRequest::Between(from, to) = bar_request
            && !bar_page_covers(&page.bars, start, end, from, to, &bar_type.spec())
        {
            log::debug!(
                "HistoricalDataEnd for {bar_type} covered {start} to {end}, requested {from} to {to}"
            );
            coverage = HistoryCoverage::Unverified(UNVERIFIED_SHORT_BOUNDS);
        }
    }

    (bars, HistoryCoverage::unless_failed(&failures, coverage))
}

// Older TWS versions report the request window. TWS 10.54 reports the first and last
// bar stamps, including midnight UTC for calendar dates. A request window proves nothing about
// the rows, so their own stamps must reach the requested bounds as well.
fn bar_page_covers(
    bars: &[ibapi::market_data::historical::Bar],
    start: time::OffsetDateTime,
    end: time::OffsetDateTime,
    from: jiff::Timestamp,
    to: jiff::Timestamp,
    spec: &BarSpecification,
) -> bool {
    let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
        return false;
    };
    let stamp = |date| match date {
        BarTimestamp::Date(date) => date.midnight().assume_utc(),
        BarTimestamp::DateTime(time) => time,
    };

    bar_bounds_cover(first.date, last.date, start, end, from, to, spec)
        && bar_bounds_cover(
            first.date,
            last.date,
            stamp(first.date),
            stamp(last.date),
            from,
            to,
            spec,
        )
}

// Whether the bounds `start` and `end` of bars stamped `first` to `last` reach a request for
// `[from, to)`
fn bar_bounds_cover(
    first: BarTimestamp,
    last: BarTimestamp,
    start: time::OffsetDateTime,
    end: time::OffsetDateTime,
    from: jiff::Timestamp,
    to: jiff::Timestamp,
    spec: &BarSpecification,
) -> bool {
    let lower = start.unix_timestamp_nanos();
    let mut upper = end.unix_timestamp_nanos();

    if let (BarTimestamp::Date(first), BarTimestamp::Date(last)) = (first, last)
        && first.midnight().assume_utc() == start
        && last.midnight().assume_utc() == end
    {
        // A calendar request starts one interval before the first eligible close. Its
        // exclusive upper bound is one second past the last requested whole second.
        let day = time::Duration::DAY.whole_nanoseconds();
        let first_close = from.as_nanosecond() + spec.timedelta().as_nanos();
        let last_close = to.as_nanosecond() - time::Duration::SECOND.whole_nanoseconds();
        let (days_before, days_after) = match spec.aggregation {
            BarAggregation::Day => {
                let last_day_end = to.as_nanosecond().div_euclid(day) * day;
                return lower <= first_close && upper + day >= last_day_end;
            }
            BarAggregation::Week => (
                first.weekday().number_days_from_monday(),
                7 - last.weekday().number_days_from_monday(),
            ),
            BarAggregation::Month => (
                first.day() - 1,
                last.month().length(last.year()) - last.day() + 1,
            ),
            _ => return false,
        };
        return lower - i128::from(days_before) * day <= first_close
            && upper + i128::from(days_after) * day > last_close;
    } else if last == BarTimestamp::DateTime(end)
        && let Ok(open) = u64::try_from(upper)
    {
        upper = i128::from(bar_close_from_open(UnixNanos::from(open), spec).as_u64());
    }
    lower <= from.as_nanosecond() && upper >= to.as_nanosecond()
}

// A completed response is written back to the catalog; custom data never is
fn history_event(
    request_id: UUID4,
    response: DataResponse,
    coverage: HistoryCoverage,
) -> DataEvent {
    // The data engine writes only a completed reply, and names no cause when it writes none
    let unwritten = match &coverage {
        HistoryCoverage::Complete => None,
        HistoryCoverage::Failed(reason) => Some(reason.as_str()),
        HistoryCoverage::Unverified(reason) => Some(*reason),
    };
    let writes_catalog = response
        .params()
        .and_then(|params| params.get_bool("update_catalog"))
        == Some(true);

    if let Some(reason) = unwritten
        && writes_catalog
    {
        log::warn!("Not writing the reply to request {request_id} to the catalog: {reason}");
    }

    match coverage {
        HistoryCoverage::Failed(reason) => DataEvent::RequestFailed(DataRequestFailed {
            request_id,
            reason,
            response: Some(response),
        }),
        HistoryCoverage::Complete if !matches!(response, DataResponse::Data(_)) => {
            DataEvent::ResponseEnvelope(DataResponseEnvelope::new(response, true, None))
        }
        HistoryCoverage::Complete | HistoryCoverage::Unverified(_) => DataEvent::Response(response),
    }
}

// Logs the cause of a request the client refuses, since the data engine reports only that the
// client's request failed
fn log_request_error(
    kind: &str,
    request_id: UUID4,
    result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    if let Err(e) = &result {
        log::error!("IB {kind} request {request_id} failed: {e:#}");
    }
    result
}

fn parse_what_to_show(value: &serde_json::Value) -> anyhow::Result<IbHistoricalWhatToShow> {
    let raw = value
        .as_str()
        .context("IB `what_to_show` must be a string")?;
    raw.parse::<IbHistoricalWhatToShow>()
        .with_context(|| format!("Unknown IB `what_to_show`: {raw}"))
}

/// The event that fails a request which has nothing to return.
fn request_failure(request_id: UUID4, reason: String) -> DataEvent {
    DataEvent::RequestFailed(DataRequestFailed {
        request_id,
        reason,
        response: None,
    })
}

const UNVERIFIED_NO_START: &str = "the request gave no start";
const UNVERIFIED_END_BEFORE_START: &str = "the request's start is after its end";
const UNVERIFIED_BY_DURATION: &str =
    "IB answers a request without a start, or for a continuous future, by duration";
const UNVERIFIED_SHORT_REACH: &str = "IB's ticks do not reach back to the start";
const UNVERIFIED_EMPTY_PAGE: &str = "IB reported no data for part of the window";
const UNVERIFIED_SHORT_BOUNDS: &str = "IB's reply does not reach the window's bounds";
const UNVERIFIED_SPREAD: &str = "the adapter builds a spread definition from its legs";
const UNVERIFIED_NO_CONTRACTS: &str = "the request named no contracts, so IB was not asked";
const UNVERIFIED_FORCED_REFRESH: &str = "a forced refresh does not cover the whole venue";
const UNVERIFIED_LIMIT: &str = "the request gave a limit";
const UNVERIFIED_NOT_FINAL: &str = "IB data for the window is not final: it holds regular trading hours only, or ended less than 30 minutes before the request";
const UNVERIFIED_FULL_SECOND: &str =
    "one second filled a page of ticks, so IB may hold more of them";
const UNVERIFIED_CONTINUOUS_FUTURE: &str = "IB may restate a continuous future's past at a roll";

/// How long after a window's end IB's data for it counts as final: IB still adds ticks to the
/// current second and builds the current bar, and it holds back the latest history from an
/// account without live market data, by 900 seconds for US stocks.
const HISTORY_SETTLE_DELAY_NS: u64 = 1_800_000_000_000;

/// Returns whether a catalog can hold a window ending at `end`, `None` being the current time,
/// as IB returned it to a request started at `requested_at`.
///
/// IB must not have filtered it to regular trading hours, which a catalog does not record, and
/// the window must have ended at least `settle_delay` nanoseconds before the request started:
/// paging fetches the window's end first, so a request that runs longer than the delay would
/// otherwise certify an end IB served while it could still change.
fn window_is_final(
    use_regular_trading_hours: bool,
    end: Option<UnixNanos>,
    requested_at: UnixNanos,
    settle_delay: u64,
) -> bool {
    !use_regular_trading_hours
        && end.is_some_and(|end| end.as_u64().saturating_add(settle_delay) <= requested_at.as_u64())
}

/// Returns how long after a window's end the bars of `bar_type` count as final: the history
/// settle delay, or one bar when a bar is longer.
fn bar_settle_delay(bar_type: &BarType) -> u64 {
    u64::try_from(bar_type.spec().timedelta().as_nanos())
        .unwrap_or(u64::MAX)
        .max(HISTORY_SETTLE_DELAY_NS)
}

/// Returns whether one second of `ticks`, which are in time order, holds enough of them to fill a
/// historical tick page.
fn fills_tick_page<T>(ticks: &[T], timestamp: impl Fn(&T) -> time::OffsetDateTime) -> bool {
    ticks
        .chunk_by(|a, b| timestamp(a) == timestamp(b))
        .any(|second| second.len() >= HISTORICAL_TICK_PAGE_SIZE)
}

/// Returns whether a window ending at `end` holds only whole bars of `spec`.
///
/// IB returns a day bar with its whole session wherever the requested end falls. It builds a week
/// or month bar from the sessions up to the one holding the end, and the reply carries no session
/// times, so only an end after the week's last session proves such a bar: Saturday at 01:00 UTC
/// or later, when US extended hours have ended in winter too. Crypto trades every day, so no
/// calendar bar of it is proven. Shorter bars need no such end.
fn calendar_window_is_whole(
    spec: &BarSpecification,
    security_type: Option<&SecurityType>,
    end: Option<UnixNanos>,
) -> bool {
    let is_crypto = security_type == Some(&SecurityType::Crypto);

    match spec.aggregation {
        BarAggregation::Day => !is_crypto,
        BarAggregation::Week | BarAggregation::Month => {
            !is_crypto
                && end.is_some_and(|end| {
                    let end = jiff::tz::Offset::UTC.to_datetime(jiff::Timestamp::from(end));
                    end.date().weekday() == jiff::civil::Weekday::Saturday && end.hour() >= 1
                })
        }
        _ => true,
    }
}

/// Returns the failure a historical tick that failed to parse leaves in its window, or `None`
/// when the adapter drops such a tick by design.
fn tick_parse_failure(
    kind: &str,
    instrument_id: InstrumentId,
    e: &anyhow::Error,
    ts_event: UnixNanos,
    (start, end): (Option<UnixNanos>, Option<UnixNanos>),
) -> Option<String> {
    (historical_tick_in_range(ts_event, start, end) && !is_expected_tick_drop(e))
        .then(|| format!("Failed to parse IB {kind} tick for {instrument_id}: {e}"))
}

/// Returns the failures loading `contract_spec` leaves in an instruments request: an error, no
/// instrument loaded, or what failed while loading it, such as an option expiry.
fn contract_spec_failures(
    contract_spec: &serde_json::Value,
    result: &anyhow::Result<ContractSpecLoad>,
) -> Vec<String> {
    match result {
        Ok(load) if load.instrument_ids.is_empty() && load.failures.is_empty() => {
            vec![format!(
                "IB contract spec {contract_spec} loaded no instrument"
            )]
        }
        Ok(load) => load
            .failures
            .iter()
            .map(|failure| format!("IB contract spec {contract_spec}: {failure}"))
            .collect(),
        Err(e) => vec![format!(
            "Failed to load IB contract spec {contract_spec}: {e}"
        )],
    }
}

// TWS returns current definitions for historical requests. A definition outside the window
// cannot establish coverage in that window.
fn instrument_window_coverage(
    coverage: HistoryCoverage,
    instruments: &[InstrumentAny],
    start: Option<jiff::Timestamp>,
    end: Option<jiff::Timestamp>,
) -> HistoryCoverage {
    if coverage == HistoryCoverage::Complete
        && instruments.iter().any(|instrument| {
            let ts = i128::from(instrument.ts_init().as_u64());
            start.is_some_and(|start| ts < start.as_nanosecond())
                || end.is_some_and(|end| ts > end.as_nanosecond())
        })
    {
        return HistoryCoverage::Unverified(
            "IB returns current definitions, which are outside the window",
        );
    }
    coverage
}

/// Returns the coverage of an instruments request for `contract_count` contract specs that
/// failed with `failures`, if any.
///
/// A request without contract specs does not ask IB for them. A forced refresh follows the
/// caller's selectors or the known IDs in the live provider; refreshing these definitions does
/// not establish coverage of the whole venue.
fn instruments_coverage(
    force_update: bool,
    contract_count: usize,
    failures: &[String],
) -> HistoryCoverage {
    let coverage = HistoryCoverage::Complete
        .unverified_if(contract_count == 0, UNVERIFIED_NO_CONTRACTS)
        .unverified_if(force_update, UNVERIFIED_FORCED_REFRESH);

    HistoryCoverage::unless_failed(failures, coverage)
}

/// Returns the coverage of a single instrument lookup, including a forced refresh from TWS.
fn instrument_coverage(
    instrument_id: InstrumentId,
    force_update: bool,
    loaded: &[InstrumentId],
) -> HistoryCoverage {
    if force_update && !loaded.contains(&instrument_id) {
        return HistoryCoverage::Failed(format!(
            "Forced refresh did not load {instrument_id} from TWS"
        ));
    }
    // The provider builds a generic spread locally from its legs
    if is_spread_instrument_id(&instrument_id) {
        return HistoryCoverage::Unverified(UNVERIFIED_SPREAD);
    }
    HistoryCoverage::Complete
}

/// Returns the loaded instruments an instruments request for `venue` answers with: all of them
/// for the IB venue, otherwise those listed at `venue`. IB offers no listing of a venue's
/// instruments, so the request returns what the provider holds.
fn venue_instruments(
    instrument_provider: &InteractiveBrokersInstrumentProvider,
    venue: Venue,
) -> Vec<InstrumentAny> {
    instrument_provider
        .get_all()
        .into_iter()
        .filter(|instrument| venue == *IB_VENUE || instrument.id().venue == venue)
        .collect()
}

#[cfg(test)]
mod tests {
    use ibapi::{
        contracts::{
            Contract, ContractDetails, Currency as IbCurrency, Exchange, OptionRight,
            Symbol as IbSymbol,
        },
        market_data::historical::Duration as IBDuration,
    };
    use indexmap::IndexMap;
    use nautilus_common::live::get_runtime;
    use nautilus_model::{
        data::{Bar, CustomData, Data},
        enums::{BookAction, OptionKind},
        identifiers::{Symbol, futures::FuturesYearDigits},
        instruments::stubs::equity_aapl,
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::{
        common::{consts::IB_CLIENT_ID, enums::IbHistoricalTickType},
        data::convert::ib_bar_timestamp_to_unix_nanos,
        historical::HistoricalInteractiveBrokersClient,
        providers::parse::parse_ib_contract_to_instrument,
        stubs::{
            IbExchange, WARNINGS, accept_fake_tws, contract_data_frames, currency_pair,
            default_provider, depth_frame, error_frame, frame_message_id, historical_batch_frames,
            proto_bytes_field, proto_double_field, proto_frame, proto_varint_field,
            proto_varint_value, read_ib_frame, with_ib_replay,
        },
    };

    #[rstest]
    #[case(true, ibapi::market_data::TradingHours::Regular)]
    #[case(false, ibapi::market_data::TradingHours::Extended)]
    fn test_request_trading_hours_uses_config(
        #[case] use_regular_trading_hours: bool,
        #[case] expected: ibapi::market_data::TradingHours,
    ) {
        assert_eq!(request_trading_hours(use_regular_trading_hours), expected);
    }

    #[rstest]
    #[case(BookType::L1_MBP, None, 1)]
    #[case(BookType::L1_MBP, Some(5), 1)]
    #[case(BookType::L2_MBP, None, 20)]
    #[case(BookType::L2_MBP, Some(5), 5)]
    #[case(BookType::L2_MBP, Some(65_535), 65_535)]
    #[case(BookType::L2_MBP, Some(65_536), 65_535)]
    #[case(BookType::L2_MBP, Some(usize::MAX), 65_535)]
    fn test_depth_row_count(
        #[case] book_type: BookType,
        #[case] depth: Option<usize>,
        #[case] expected: u16,
    ) {
        let depth = depth.map(|depth| NonZeroUsize::new(depth).unwrap());

        assert_eq!(depth_row_count(book_type, depth), expected);
    }

    #[rstest]
    #[case("true", true)]
    #[case("True", true)]
    #[case("1", true)]
    #[case("false", false)]
    #[case("False", false)]
    #[case("0", false)]
    fn test_parse_bool_param_value(#[case] value: &str, #[case] expected: bool) {
        assert_eq!(parse_bool_param_value(value), expected);
    }

    #[rstest]
    fn test_datetime_to_unix_nanos() {
        let dt = jiff::Timestamp::new(1, 2).unwrap();

        assert_eq!(datetime_to_unix_nanos(dt), UnixNanos::from(1_000_000_002));
    }

    #[rstest]
    fn test_subscription_keys_keep_quote_and_trade_streams_independent() {
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");
        let quote_token = CancellationToken::new();
        let trade_token = CancellationToken::new();
        let mut subscriptions = AHashMap::new();
        subscriptions.insert(
            (instrument_id, SubscriptionType::Quotes),
            SubscriptionInfo {
                cancellation_token: quote_token.clone(),
                id: next_subscription_id(),
            },
        );

        subscriptions.insert(
            (instrument_id, SubscriptionType::Trades),
            SubscriptionInfo {
                cancellation_token: trade_token.clone(),
                id: next_subscription_id(),
            },
        );

        let quote = subscriptions
            .remove(&(instrument_id, SubscriptionType::Quotes))
            .unwrap();
        quote.cancellation_token.cancel();

        assert!(quote_token.is_cancelled());
        assert!(!trade_token.is_cancelled());
        assert_eq!(subscriptions.len(), 1);
        assert!(subscriptions.contains_key(&(instrument_id, SubscriptionType::Trades)));
    }

    #[rstest]
    fn test_subscription_keys_keep_bar_types_of_one_instrument_independent() {
        let minute = BarType::from("AAPL.NASDAQ-1-MINUTE-LAST-EXTERNAL");
        let five_minute = BarType::from("AAPL.NASDAQ-5-MINUTE-LAST-EXTERNAL");
        let instrument_id = minute.instrument_id();
        let minute_token = CancellationToken::new();
        let five_minute_token = CancellationToken::new();
        let mut subscriptions = AHashMap::new();
        subscriptions.insert(
            (instrument_id, SubscriptionType::Bars(minute)),
            SubscriptionInfo {
                cancellation_token: minute_token.clone(),
                id: next_subscription_id(),
            },
        );

        subscriptions.insert(
            (instrument_id, SubscriptionType::Bars(five_minute)),
            SubscriptionInfo {
                cancellation_token: five_minute_token.clone(),
                id: next_subscription_id(),
            },
        );

        let five = subscriptions
            .remove(&(instrument_id, SubscriptionType::Bars(five_minute)))
            .unwrap();
        five.cancellation_token.cancel();

        assert!(five_minute_token.is_cancelled());
        assert!(!minute_token.is_cancelled());
        assert_eq!(subscriptions.len(), 1);
        assert!(subscriptions.contains_key(&(instrument_id, SubscriptionType::Bars(minute))));
    }

    #[rstest]
    fn test_subscription_guard_release_removes_only_matching_registration() {
        let subscriptions = Arc::new(Mutex::new(AHashMap::new()));
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");
        let key = (instrument_id, SubscriptionType::Quotes);

        let first_id = next_subscription_id();
        subscriptions.lock().unwrap().insert(
            key,
            SubscriptionInfo {
                cancellation_token: CancellationToken::new(),
                id: first_id,
            },
        );

        let stale_guard = SubscriptionGuard {
            subscriptions: Arc::clone(&subscriptions),
            key,
            id: first_id,
        };

        // A newer registration for the same key must survive the stale guard.
        let second_id = next_subscription_id();
        subscriptions.lock().unwrap().insert(
            key,
            SubscriptionInfo {
                cancellation_token: CancellationToken::new(),
                id: second_id,
            },
        );

        stale_guard.release();
        assert!(subscriptions.lock().unwrap().contains_key(&key));

        let current_guard = SubscriptionGuard {
            subscriptions: Arc::clone(&subscriptions),
            key,
            id: second_id,
        };

        current_guard.release();
        assert!(!subscriptions.lock().unwrap().contains_key(&key));
    }

    #[rstest]
    fn test_subscription_guard_drop_removes_registration_without_release() {
        let subscriptions = Arc::new(Mutex::new(AHashMap::new()));
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");
        let key = (instrument_id, SubscriptionType::Quotes);

        let id = next_subscription_id();
        subscriptions.lock().unwrap().insert(
            key,
            SubscriptionInfo {
                cancellation_token: CancellationToken::new(),
                id,
            },
        );

        {
            let _guard = SubscriptionGuard {
                subscriptions: Arc::clone(&subscriptions),
                key,
                id,
            };
            // Dropped without release(), as when a stream task panics.
        }

        assert!(!subscriptions.lock().unwrap().contains_key(&key));
    }

    #[rstest]
    fn test_venue_is_none_for_default_routing() {
        // IB is a multi-venue adapter: `venue()` must be `None` so the data engine registers
        // the client for default routing. A `Some(venue)` here means venue-routed subscribe
        // commands (e.g. `BTC/USD.ZEROHASH` bars, `AAPL.NASDAQ` quotes) never reach the client.
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);

        let config = InteractiveBrokersDataClientConfig::default();

        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let client = InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();

        assert_eq!(client.venue(), None);
    }

    // A request the client returns from without a response stays pending in the data engine
    #[rstest]
    fn test_unsupported_history_requests_fail() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let config = InteractiveBrokersDataClientConfig::default();
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let pair = crate::stubs::currency_pair("EUR", "USD", 5, "0.00005");
        let instrument_id = pair.id();
        provider.insert_test_instrument(pair, 12_087_792, 1);
        provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id: 12_087_792,
                security_type: Some(SecurityType::ForexPair),
                ..Default::default()
            },
        );
        let client = InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        let trades = RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );
        let bars = RequestBars::new(
            BarType::from("EUR/USD.IDEALPRO-100-TICK-MID-EXTERNAL"),
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        let trades_error = client.request_trades(trades).unwrap_err();
        let bars_error = client.request_bars(bars).unwrap_err();

        assert_eq!(
            trades_error.to_string(),
            "Interactive Brokers serves no historical trades for ForexPair instruments: EUR/USD.IDEALPRO"
        );
        assert_eq!(
            bars_error.to_string(),
            "Cannot request EUR/USD.IDEALPRO-100-TICK-MID-EXTERNAL bars: only time bars are aggregated by Interactive Brokers"
        );
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    #[case::trades_of_a_currency_pair(
        "Interactive Brokers serves no historical trades for ForexPair instruments: USD/JPY.IDEALPRO",
        |client: &InteractiveBrokersDataClient, request_id| {
            client.request_trades(RequestTrades::new(
                InstrumentId::from("USD/JPY.IDEALPRO"),
                None,
                None,
                None,
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
        },
    )]
    #[case::bars_not_aggregated_by_time(
        "Cannot request AAPL.XNAS-100-TICK-LAST-EXTERNAL bars: only time bars are aggregated by Interactive Brokers",
        |client: &InteractiveBrokersDataClient, request_id| {
            client.request_bars(RequestBars::new(
                BarType::from("AAPL.XNAS-100-TICK-LAST-EXTERNAL"),
                None,
                None,
                None,
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
        },
    )]
    fn test_refused_request_fails_its_request(
        #[case] expected_reason: &str,
        #[case] request: fn(&InteractiveBrokersDataClient, UUID4) -> anyhow::Result<()>,
    ) {
        use nautilus_model::instruments::stubs::{equity_aapl, usdjpy_idealpro};

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let config = InteractiveBrokersDataClientConfig::default();
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let pair = usdjpy_idealpro();
        let pair_id = pair.id;
        provider.insert_test_instrument(pair.into(), 1_234, 1);
        provider.insert_test_contract(
            pair_id,
            Contract {
                contract_id: 1_234,
                security_type: Some(SecurityType::ForexPair),
                ..Default::default()
            },
        );
        provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
        let client = InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();

        let error = request(&client, UUID4::new()).unwrap_err();

        assert_eq!(error.to_string(), expected_reason);
        assert_eq!(
            receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
    }

    #[rstest]
    #[case::one_second(
        "EUR/USD.IDEALPRO-1-SECOND-MID-EXTERNAL",
        "Cannot subscribe to EUR/USD.IDEALPRO-1-SECOND-MID-EXTERNAL bars: Interactive Brokers streams no bars shorter than 5 seconds"
    )]
    #[case::tick_bars(
        "EUR/USD.IDEALPRO-100-TICK-MID-EXTERNAL",
        "Unsupported bar aggregation/step combination: Tick/100"
    )]
    #[case::unsupported_step(
        "EUR/USD.IDEALPRO-6-MINUTE-MID-EXTERNAL",
        "Unsupported bar aggregation/step combination: Minute/6"
    )]
    fn test_subscribe_bars_rejects_streams_ib_refuses(
        #[case] bar_type: &str,
        #[case] expected: &str,
    ) {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let config = InteractiveBrokersDataClientConfig::default();
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        let cmd = SubscribeBars::new(
            BarType::from(bar_type),
            Some(*IB_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let error = client.subscribe_bars(cmd).unwrap_err();

        assert_eq!(error.to_string(), expected);
        assert!(lock(&client.subscriptions).unwrap().is_empty());
    }

    #[rstest]
    #[case("MARK")]
    #[case("INDEX")]
    fn test_reference_bars_are_rejected_before_connecting(#[case] price_type: &str) {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let config = InteractiveBrokersDataClientConfig::default();

        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );

        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        let target = BarType::from(format!("AAPL.NASDAQ-1-MINUTE-{price_type}-EXTERNAL").as_str());

        let subscribe = SubscribeBars::new(
            target,
            Some(*IB_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let request = RequestBars::new(
            target,
            None,
            None,
            None,
            Some(*IB_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        let expected = format!("Interactive Brokers does not provide {price_type} bars: {target}");

        assert_eq!(
            client
                .subscribe_bars(subscribe)
                .unwrap_err()
                .root_cause()
                .to_string(),
            expected
        );
        assert_eq!(
            client.request_bars(request).unwrap_err().to_string(),
            expected
        );
        assert_eq!(
            bar_type_to_ib_bar_size(&target).unwrap_err().to_string(),
            expected
        );
    }

    #[rstest]
    fn test_stop_closes_tasks_until_async_generation_preparation() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);

        let config = InteractiveBrokersDataClientConfig::default();

        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();

        client
            .session_tasks
            .spawn(async { std::future::pending::<()>().await })
            .unwrap();

        client.stop().unwrap();

        assert!(client.cancellation_token.is_cancelled());
        assert!(client.cancellation_token.child_token().is_cancelled());
        assert!(!client.session_tasks.is_open());
        assert!(!client.command_tasks.is_open());

        get_runtime()
            .block_on(client.prepare_task_groups())
            .expect("prepare replacement task generation");

        assert!(!client.cancellation_token.is_cancelled());
        assert!(!client.cancellation_token.child_token().is_cancelled());
        assert!(client.session_tasks.is_open());
        assert!(client.command_tasks.is_open());
    }

    fn quotes_response(request_id: UUID4) -> DataResponse {
        DataResponse::Quotes(QuotesResponse::new(
            request_id,
            ClientId::new("IB"),
            InstrumentId::from("AAPL.NASDAQ"),
            Vec::new(),
            None,
            None,
            UnixNanos::default(),
            None,
        ))
    }

    #[rstest]
    #[case::complete(HistoryCoverage::Complete)]
    #[case::failed(HistoryCoverage::Failed("page request failed".to_string()))]
    #[case::unverified(HistoryCoverage::Unverified("a"))]
    fn test_history_event_follows_coverage(#[case] coverage: HistoryCoverage) {
        let request_id = UUID4::new();
        let event = history_event(request_id, quotes_response(request_id), coverage.clone());

        match (coverage, event) {
            (HistoryCoverage::Complete, DataEvent::ResponseEnvelope(envelope)) => {
                assert_eq!(*envelope.correlation_id(), request_id);
                assert!(envelope.completed());
                assert!(matches!(envelope.response(), Some(DataResponse::Quotes(_))));
            }
            (HistoryCoverage::Failed(reason), DataEvent::RequestFailed(failure)) => {
                assert_eq!(failure.request_id, request_id);
                assert_eq!(failure.reason, reason);
                assert!(failure.response.is_some());
            }
            (HistoryCoverage::Unverified(_), DataEvent::Response(_)) => {}
            (coverage, event) => panic!("{coverage:?} gave {event:?}"),
        }
    }

    #[rstest]
    fn test_history_event_never_completes_custom_data() {
        let request_id = UUID4::new();
        let response = DataResponse::Data(CustomDataResponse::new(
            request_id,
            *IB_CLIENT_ID,
            None,
            DataType::new("InteractiveBrokersVolatilityBar", None, None),
            Vec::<CustomData>::new(),
            None,
            None,
            UnixNanos::default(),
            None,
        ));

        let event = history_event(request_id, response, HistoryCoverage::Complete);

        assert!(
            matches!(event, DataEvent::Response(DataResponse::Data(_))),
            "{event:?}"
        );
    }

    #[rstest]
    #[case::complete(HistoryCoverage::Complete, true, HistoryCoverage::Unverified("b"))]
    #[case::proven(HistoryCoverage::Complete, false, HistoryCoverage::Complete)]
    #[case::failed(
        HistoryCoverage::Failed("a".to_string()),
        true,
        HistoryCoverage::Failed("a".to_string())
    )]
    #[case::unverified(
        HistoryCoverage::Unverified("a"),
        false,
        HistoryCoverage::Unverified("a")
    )]
    #[case::first_reason_stays(
        HistoryCoverage::Unverified("a"),
        true,
        HistoryCoverage::Unverified("a")
    )]
    fn test_unverified_if(
        #[case] coverage: HistoryCoverage,
        #[case] unproven: bool,
        #[case] expected: HistoryCoverage,
    ) {
        assert_eq!(coverage.unverified_if(unproven, "b"), expected);
    }

    // The engine writes a response back to the catalog only when it is marked completed
    #[rstest]
    #[case::complete(HistoryCoverage::Complete, true)]
    #[case::unverified(HistoryCoverage::Unverified("a"), false)]
    fn test_history_event_marks_complete_instrument_responses(
        #[case] coverage: HistoryCoverage,
        #[case] completed: bool,
    ) {
        let request_id = UUID4::new();
        let pair = crate::stubs::currency_pair("EUR", "USD", 5, "0.00005");
        let instrument = DataResponse::Instrument(Box::new(InstrumentResponse::new(
            request_id,
            *IB_CLIENT_ID,
            pair.id(),
            pair.clone(),
            None,
            None,
            UnixNanos::default(),
            None,
        )));
        let instruments = DataResponse::Instruments(InstrumentsResponse::new(
            request_id,
            *IB_CLIENT_ID,
            *IB_VENUE,
            vec![pair],
            None,
            None,
            UnixNanos::default(),
            None,
        ));

        let completions = [instrument, instruments].map(|response| {
            match history_event(request_id, response, coverage.clone()) {
                DataEvent::ResponseEnvelope(envelope) => {
                    assert_eq!(*envelope.correlation_id(), request_id);
                    assert!(matches!(
                        envelope.response(),
                        Some(DataResponse::Instrument(_) | DataResponse::Instruments(_))
                    ));
                    envelope.completed()
                }
                DataEvent::Response(_) => false,
                event => panic!("expected a response, was {event:?}"),
            }
        });

        assert_eq!(completions, [completed, completed]);
    }

    #[rstest]
    fn test_request_failure_carries_no_response() {
        let request_id = UUID4::new();

        match request_failure(request_id, "contract details failed".to_string()) {
            DataEvent::RequestFailed(failure) => {
                assert_eq!(failure.request_id, request_id);
                assert_eq!(failure.reason, "contract details failed");
                assert!(failure.response.is_none());
            }
            event => panic!("expected a failed request, was {event:?}"),
        }
    }

    #[rstest]
    #[case::no_failures(&[], HistoryCoverage::Complete)]
    #[case::one_failure(&["a"], HistoryCoverage::Failed("a".to_string()))]
    #[case::failures_joined(&["a", "b"], HistoryCoverage::Failed("a; b".to_string()))]
    fn test_unless_failed(#[case] failures: &[&str], #[case] expected: HistoryCoverage) {
        let failures: Vec<String> = failures.iter().map(ToString::to_string).collect();

        assert_eq!(
            HistoryCoverage::unless_failed(&failures, HistoryCoverage::Complete),
            expected
        );
    }

    #[rstest]
    #[case::reached_start(true, None, Some(PagingStop::ReachedStart), true, &[], HistoryCoverage::Complete)]
    #[case::window_not_final(true, None, Some(PagingStop::ReachedStart), false, &[], HistoryCoverage::Unverified(UNVERIFIED_NOT_FINAL))]
    #[case::failure_wins(true, None, Some(PagingStop::ReachedStart), true, &["stream error"], HistoryCoverage::Failed("stream error".to_string()))]
    #[case::failure_in_open_window(true, None, Some(PagingStop::ReachedStart), false, &["stream error"], HistoryCoverage::Failed("stream error".to_string()))]
    #[case::failure_without_start(false, None, Some(PagingStop::EmptyPage), true, &["request failed"], HistoryCoverage::Failed("request failed".to_string()))]
    #[case::no_start(false, None, Some(PagingStop::EmptyPage), true, &[], HistoryCoverage::Unverified(UNVERIFIED_NO_START))]
    #[case::limit(true, Some(10), Some(PagingStop::ReachedStart), true, &[], HistoryCoverage::Unverified(UNVERIFIED_LIMIT))]
    #[case::limit_reached(true, None, Some(PagingStop::LimitReached), true, &[], HistoryCoverage::Unverified(UNVERIFIED_SHORT_REACH))]
    #[case::nothing_older(true, None, Some(PagingStop::EmptyPage), true, &[], HistoryCoverage::Unverified(UNVERIFIED_SHORT_REACH))]
    #[case::paging_failed(true, None, None, true, &["request failed"], HistoryCoverage::Failed("request failed".to_string()))]
    fn test_tick_coverage(
        #[case] has_start: bool,
        #[case] limit: Option<usize>,
        #[case] stop: Option<PagingStop>,
        #[case] final_window: bool,
        #[case] failures: &[&str],
        #[case] expected: HistoryCoverage,
    ) {
        let start = has_start.then(|| UnixNanos::from(1_000_000_000));
        let failures: Vec<String> = failures.iter().map(ToString::to_string).collect();

        assert_eq!(
            tick_coverage(start, limit, stop, final_window, &failures),
            expected
        );
    }

    #[rstest]
    #[case::between(Some(between_range()), None, true, &[], HistoryCoverage::Complete)]
    #[case::window_not_final(Some(between_range()), None, false, &[], HistoryCoverage::Unverified(UNVERIFIED_NOT_FINAL))]
    #[case::between_failed(
        Some(between_range()),
        None,
        true,
        &["request failed"],
        HistoryCoverage::Failed("request failed".to_string())
    )]
    #[case::limit(Some(between_range()), Some(10), true, &[], HistoryCoverage::Unverified(UNVERIFIED_LIMIT))]
    #[case::duration(
        Some(BarRequestRange::Ending(None, IBDuration::days(1))),
        None,
        true,
        &[],
        HistoryCoverage::Unverified(UNVERIFIED_BY_DURATION)
    )]
    #[case::empty_window(None, None, true, &[], HistoryCoverage::Unverified(UNVERIFIED_END_BEFORE_START))]
    fn test_bar_coverage(
        #[case] range: Option<BarRequestRange>,
        #[case] limit: Option<usize>,
        #[case] final_window: bool,
        #[case] failures: &[&str],
        #[case] expected: HistoryCoverage,
    ) {
        let failures: Vec<String> = failures.iter().map(ToString::to_string).collect();

        assert_eq!(
            bar_coverage(
                range,
                limit,
                final_window,
                true,
                HistoryCoverage::unless_failed(&failures, HistoryCoverage::Complete)
            ),
            expected
        );
    }

    fn between_range() -> BarRequestRange {
        BarRequestRange::Between(
            jiff::Timestamp::from_second(60).unwrap(),
            Some(jiff::Timestamp::from_second(120).unwrap()),
        )
    }

    const MINUTE_NS: u64 = 60_000_000_000;

    #[rstest]
    #[case::settled(false, Some(MINUTE_NS), 3 * MINUTE_NS, MINUTE_NS, true)]
    #[case::settled_exactly(false, Some(MINUTE_NS), 2 * MINUTE_NS, MINUTE_NS, true)]
    #[case::ends_within_delay(false, Some(MINUTE_NS + 1), 2 * MINUTE_NS, MINUTE_NS, false)]
    #[case::ends_in_future(false, Some(3 * MINUTE_NS), 2 * MINUTE_NS, MINUTE_NS, false)]
    #[case::open_end(false, None, 2 * MINUTE_NS, MINUTE_NS, false)]
    #[case::regular_trading_hours(true, Some(MINUTE_NS), 10 * MINUTE_NS, MINUTE_NS, false)]
    #[case::end_at_the_last_nanosecond(false, Some(u64::MAX), 2 * MINUTE_NS, MINUTE_NS, false)]
    fn test_window_is_final(
        #[case] use_regular_trading_hours: bool,
        #[case] end: Option<u64>,
        #[case] requested_at: u64,
        #[case] settle_delay: u64,
        #[case] expected: bool,
    ) {
        assert_eq!(
            window_is_final(
                use_regular_trading_hours,
                end.map(UnixNanos::from),
                UnixNanos::from(requested_at),
                settle_delay,
            ),
            expected
        );
    }

    #[rstest]
    #[case::day_inside_session("1-DAY", SecurityType::Stock, Some("2026-12-15T17:30:00Z"), true)]
    #[case::day_to_friday("1-DAY", SecurityType::Stock, Some("2026-12-18T23:59:59Z"), true)]
    #[case::week("1-WEEK", SecurityType::Stock, Some("2026-12-19T01:00:00Z"), true)]
    #[case::week_before_us_close(
        "1-WEEK",
        SecurityType::Stock,
        Some("2026-12-19T00:59:59Z"),
        false
    )]
    #[case::week_to_friday("1-WEEK", SecurityType::Stock, Some("2026-12-18T23:59:59Z"), false)]
    #[case::week_to_sunday("1-WEEK", SecurityType::Stock, Some("2026-12-20T01:00:00Z"), false)]
    #[case::month_to_friday("1-MONTH", SecurityType::Stock, Some("2026-10-30T12:00:00Z"), false)]
    #[case::week_open_end("1-WEEK", SecurityType::Stock, None, false)]
    #[case::crypto_day("1-DAY", SecurityType::Crypto, Some("2026-12-19T01:00:00Z"), false)]
    #[case::crypto_week("1-WEEK", SecurityType::Crypto, Some("2026-12-19T01:00:00Z"), false)]
    #[case::hour("1-HOUR", SecurityType::Stock, Some("2026-12-18T12:00:00Z"), true)]
    fn test_calendar_window_is_whole(
        #[case] step: &str,
        #[case] security_type: SecurityType,
        #[case] end: Option<&str>,
        #[case] expected: bool,
    ) {
        let bar_type = BarType::from(format!("AAPL.NASDAQ-{step}-LAST-EXTERNAL").as_str());
        let end = end.map(|end| datetime_to_unix_nanos(end.parse().unwrap()));

        assert_eq!(
            calendar_window_is_whole(&bar_type.spec(), Some(&security_type), end),
            expected
        );
    }

    #[rstest]
    fn test_bar_settle_delay_covers_a_bar_longer_than_the_history_delay() {
        let hour_bars = BarType::from("AAPL.NASDAQ-1-HOUR-LAST-EXTERNAL");
        let second_bars = BarType::from("AAPL.NASDAQ-1-SECOND-LAST-EXTERNAL");

        assert_eq!(bar_settle_delay(&hour_bars), 3_600_000_000_000);
        assert_eq!(bar_settle_delay(&second_bars), 1_800_000_000_000);
    }

    #[rstest]
    fn test_tick_parse_failure_skips_expected_drops() {
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");
        let precision_drop = super::super::parse::parse_trade_tick(
            instrument_id,
            150.25,
            0.5,
            super::super::convert::IbPriceConverter::new(2),
            0,
            UnixNanos::new(1000),
            UnixNanos::new(1000),
            None,
        )
        .unwrap_err();
        let invalid_size = anyhow::anyhow!("invalid quantity size=-1");

        assert_eq!(
            tick_parse_failure(
                "trade",
                instrument_id,
                &precision_drop,
                UnixNanos::default(),
                (None, None)
            ),
            None
        );
        assert_eq!(
            tick_parse_failure(
                "trade",
                instrument_id,
                &invalid_size,
                UnixNanos::default(),
                (None, None)
            ),
            Some(
                "Failed to parse IB trade tick for AAPL.NASDAQ: invalid quantity size=-1"
                    .to_string()
            )
        );
    }

    #[rstest]
    #[case::ib_venue(*IB_VENUE, vec!["AAPL.NASDAQ", "EUR/USD.IDEALPRO"])]
    #[case::listing_venue(Venue::from("IDEALPRO"), vec!["EUR/USD.IDEALPRO"])]
    #[case::venue_without_instruments(Venue::from("CME"), vec![])]
    fn test_venue_instruments(#[case] venue: Venue, #[case] expected: Vec<&str>) {
        let provider = default_provider();
        let mut equity = nautilus_model::instruments::stubs::equity_aapl();
        equity.id = InstrumentId::from("AAPL.NASDAQ");
        provider.insert_test_instrument(InstrumentAny::Equity(equity), 265_598, 1);
        provider.insert_test_instrument(
            InstrumentAny::CurrencyPair(nautilus_model::instruments::stubs::default_fx_ccy(
                Symbol::from("EUR/USD"),
                Some(Venue::from("IDEALPRO")),
            )),
            12_087_792,
            1,
        );

        let mut instrument_ids: Vec<String> = venue_instruments(&provider, venue)
            .iter()
            .map(|instrument| instrument.id().to_string())
            .collect();
        instrument_ids.sort();

        assert_eq!(instrument_ids, expected);
    }

    #[derive(serde::Deserialize)]
    struct RecordedExchange {
        request: i32,
        responses: Vec<Vec<u8>>,
    }

    // Answers the handshake and the StartApi request, then reads every request without
    // answering it, as TWS left historical requests unanswered overnight
    async fn serve_silent_venue(listener: tokio::net::TcpListener, start_api: RecordedExchange) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut socket, _) = listener.accept().await.unwrap();
        let mut magic = [0_u8; 4];
        socket.read_exact(&mut magic).await.unwrap();
        let length = socket.read_u32().await.unwrap();
        let mut version = vec![0; length as usize];
        socket.read_exact(&mut version).await.unwrap();
        let handshake = b"213\x0020260924 12:03:00 UTC\0";
        socket.write_u32(handshake.len() as u32).await.unwrap();
        socket.write_all(handshake).await.unwrap();
        let length = socket.read_u32().await.unwrap();
        let mut frame = vec![0; length as usize];
        socket.read_exact(&mut frame).await.unwrap();
        assert_eq!(
            i32::from_be_bytes(frame[..4].try_into().unwrap()),
            start_api.request
        );

        for response in start_api.responses {
            socket.write_all(&response).await.unwrap();
        }

        while let Ok(length) = socket.read_u32().await {
            let mut frame = vec![0; length as usize];
            if socket.read_exact(&mut frame).await.is_err() {
                break;
            }
        }
    }

    // Connects a data client with a 1 second request timeout and the EUR/USD instrument to a
    // venue that answers no request
    fn connect_to_silent_venue() -> (
        InteractiveBrokersDataClient,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let exchanges: Vec<RecordedExchange> =
            serde_json::from_str(include_str!("../../test_data/order_report_responses.json"))
                .unwrap();
        let start_api = exchanges.into_iter().next().unwrap();
        let listener = get_runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = get_runtime().spawn(serve_silent_venue(listener, start_api));
        let config = InteractiveBrokersDataClientConfig {
            port,
            client_id: 918,
            connection_timeout: 5,
            request_timeout: 1,
            max_reconnect_attempts: Some(0),
            ..Default::default()
        };
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let pair = crate::stubs::currency_pair("EUR", "USD", 5, "0.00005");
        let instrument_id = pair.id();
        provider.insert_test_instrument(pair, 12_087_792, 1);
        provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id: 12_087_792,
                security_type: Some(SecurityType::ForexPair),
                ..Default::default()
            },
        );
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        get_runtime().block_on(client.connect()).unwrap();
        (client, receiver, server)
    }

    // Refuses every market data request with error 200, which ends its stream, and returns how
    // many it refused
    async fn serve_refusing_venue(
        listener: tokio::net::TcpListener,
        refused_so_far: Arc<std::sync::atomic::AtomicUsize>,
        done: tokio::sync::oneshot::Receiver<()>,
    ) -> usize {
        use tokio::io::AsyncWriteExt;

        use crate::stubs::{
            accept_fake_tws, error_frame, frame_message_id, proto_varint_value, read_ib_frame,
        };

        let mut socket = accept_fake_tws(&listener).await;
        let mut refused = 0;
        let mut done = done;

        loop {
            let frame = tokio::select! {
                _ = &mut done => return refused,
                frame = read_ib_frame(&mut socket) => frame,
            };
            let Some(frame) = frame else {
                let _ = done.await;
                return refused;
            };
            // RequestMarketData, its request ID first
            if frame_message_id(&frame) == 201 {
                refused += 1;
                refused_so_far.store(refused, std::sync::atomic::Ordering::SeqCst);
                let request_id = proto_varint_value(&frame[5..]);
                socket
                    .write_all(&error_frame(
                        request_id,
                        200,
                        "No security definition has been found for the request",
                    ))
                    .await
                    .unwrap();
            }
        }
    }

    // Refuses a tick-by-tick request as TWS does beyond its limit, then quotes the market data
    // request. Returns the message IDs of the requests
    async fn serve_tick_by_tick_limit_venue(
        listener: tokio::net::TcpListener,
        done: tokio::sync::oneshot::Receiver<()>,
    ) -> Vec<i32> {
        use tokio::io::AsyncWriteExt;

        use crate::stubs::{
            accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_double_field,
            proto_frame, proto_varint_field, proto_varint_value, read_ib_frame,
        };

        let mut socket = accept_fake_tws(&listener).await;
        let mut requests = Vec::new();
        let mut done = done;

        loop {
            let frame = tokio::select! {
                _ = &mut done => return requests,
                frame = read_ib_frame(&mut socket) => frame,
            };
            let Some(frame) = frame else {
                let _ = done.await;
                return requests;
            };
            let message_id = frame_message_id(&frame);
            requests.push(message_id);
            let request_id = proto_varint_value(&frame[5..]);

            match message_id {
                // RequestTickByTickData
                297 => socket
                    .write_all(&error_frame(
                        request_id,
                        10_190,
                        "Max number of tick-by-tick requests has been reached.",
                    ))
                    .await
                    .unwrap(),
                // RequestMarketData: a TickPrice for the bid, then one for the ask
                201 => {
                    for (tick_type, price, size) in [(1, 1.095, "1000000"), (2, 1.0951, "2000000")]
                    {
                        let mut body = Vec::new();
                        proto_varint_field(&mut body, 1, request_id as u64);
                        proto_varint_field(&mut body, 2, tick_type);
                        proto_double_field(&mut body, 3, price);
                        proto_bytes_field(&mut body, 4, size.as_bytes());
                        socket.write_all(&proto_frame(201, &body)).await.unwrap();
                    }
                }
                _ => {}
            }
        }
    }

    #[rstest]
    fn test_quote_subscription_falls_back_to_market_data_at_tick_by_tick_limit() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let listener = get_runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = get_runtime().spawn(serve_tick_by_tick_limit_venue(listener, done_rx));
        let config = InteractiveBrokersDataClientConfig {
            port,
            client_id: 920,
            connection_timeout: 5,
            request_timeout: 1,
            max_reconnect_attempts: Some(0),
            batch_quotes: false,
            ..Default::default()
        };
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let pair = crate::stubs::currency_pair("EUR", "USD", 5, "0.00005");
        let instrument_id = pair.id();
        provider.insert_test_instrument(pair, 12_087_792, 1);
        provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id: 12_087_792,
                security_type: Some(SecurityType::ForexPair),
                ..Default::default()
            },
        );
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        get_runtime().block_on(client.connect()).unwrap();

        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(*IB_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        let quote = get_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let DataEvent::Data(Data::Quote(quote)) = receiver.recv().await.unwrap() {
                        return quote;
                    }
                }
            })
            .await
            .unwrap()
        });
        get_runtime().block_on(client.disconnect()).unwrap();
        done_tx.send(()).unwrap();
        let requests = get_runtime().block_on(server).unwrap();

        assert_eq!(quote.instrument_id, instrument_id);
        assert_eq!(quote.bid_price, Price::from("1.09500"));
        assert_eq!(quote.ask_price, Price::from("1.09510"));
        assert_eq!(quote.bid_size, Quantity::from(1_000_000));
        assert_eq!(quote.ask_size, Quantity::from(2_000_000));
        assert_eq!(requests[..2], [297, 201]);
    }

    // Answers each depth request with a bid and an ask, on each connection `listener` accepts
    async fn serve_depth_venue(listener: tokio::net::TcpListener, connections: usize) {
        for _ in 0..connections {
            let mut socket = accept_fake_tws(&listener).await;

            while let Some(frame) = read_ib_frame(&mut socket).await {
                if frame_message_id(&frame) != 210 {
                    continue;
                }
                let request_id = proto_varint_value(&frame[5..]);
                let rows = [
                    depth_frame(request_id, 1, 1.06665, "1000000"),
                    depth_frame(request_id, 0, 1.06670, "2000000"),
                ];
                socket.write_all(&rows.concat()).await.unwrap();
            }
        }
    }

    // A cached book keeps the highest sequence it applied, so a new subscription of an
    // instrument continues the sequence of its own one before, also after a reconnect
    #[rstest]
    fn test_book_sequence_carries_over_to_a_new_subscription() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let listener = get_runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = get_runtime().spawn(serve_depth_venue(listener, 2));
        let config = InteractiveBrokersDataClientConfig {
            port,
            client_id: 921,
            connection_timeout: 5,
            request_timeout: 1,
            max_reconnect_attempts: Some(0),
            ..Default::default()
        };
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let instrument_ids = [("EUR", 12_087_792), ("GBP", 12_087_797)].map(|(base, con_id)| {
            let pair = currency_pair(base, "USD", 5, "0.00005");
            let instrument_id = pair.id();
            provider.insert_test_instrument(pair, con_id, 1);
            provider.insert_test_contract(
                instrument_id,
                Contract {
                    contract_id: con_id,
                    security_type: Some(SecurityType::ForexPair),
                    ..Default::default()
                },
            );
            instrument_id
        });
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        get_runtime().block_on(client.connect()).unwrap();

        let mut book = |client: &mut InteractiveBrokersDataClient, instrument_id, depth| {
            client
                .subscribe_book_deltas(SubscribeBookDeltas::new(
                    instrument_id,
                    BookType::L2_MBP,
                    Some(*IB_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    NonZeroUsize::new(depth),
                    true,
                    None,
                    None,
                ))
                .unwrap();
            let deltas = get_runtime().block_on(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    let mut deltas = Vec::new();

                    while deltas.len() < 3 {
                        if let DataEvent::Data(Data::BookDelta(delta)) =
                            receiver.recv().await.unwrap()
                        {
                            deltas.push((delta.instrument_id, delta.action, delta.sequence));
                        }
                    }
                    deltas
                })
                .await
                .unwrap()
            });
            client
                .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
                    instrument_id,
                    Some(*IB_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap();
            deltas
        };
        let mut books = |client: &mut InteractiveBrokersDataClient, depth| {
            instrument_ids.map(|instrument_id| book(client, instrument_id, depth))
        };
        let first = books(&mut client, 20);
        let resubscribed = books(&mut client, 5);
        get_runtime().block_on(client.disconnect()).unwrap();
        get_runtime().block_on(client.connect()).unwrap();
        let reconnected = books(&mut client, 5);
        get_runtime().block_on(client.disconnect()).unwrap();
        get_runtime().block_on(server).unwrap();

        assert_eq!(
            [first, resubscribed, reconnected],
            [0, 2, 4].map(|last| instrument_ids.map(|instrument_id| vec![
                (instrument_id, BookAction::Clear, last),
                (instrument_id, BookAction::Add, last + 1),
                (instrument_id, BookAction::Add, last + 2),
            ]))
        );
    }

    // Sends the first market data, market depth, or tick-by-tick request of a connection, then
    // reads until the client closes it
    async fn serve_first_data_request(
        listener: tokio::net::TcpListener,
        request: tokio::sync::oneshot::Sender<Vec<u8>>,
    ) {
        let mut socket = accept_fake_tws(&listener).await;
        let mut request = Some(request);

        while let Some(frame) = read_ib_frame(&mut socket).await {
            if matches!(frame_message_id(&frame), 201 | 210 | 297)
                && let Some(request) = request.take()
            {
                request.send(frame).unwrap();
            }
        }
    }

    // Returns the request a data client of EUR/USD sends for `subscribe`
    fn first_data_request(
        batch_quotes: bool,
        subscribe: impl FnOnce(&mut InteractiveBrokersDataClient, InstrumentId),
    ) -> Vec<u8> {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let listener = get_runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let config = InteractiveBrokersDataClientConfig {
            port: listener.local_addr().unwrap().port(),
            client_id: 922,
            connection_timeout: 5,
            request_timeout: 1,
            max_reconnect_attempts: Some(0),
            batch_quotes,
            ..Default::default()
        };
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let server = get_runtime().spawn(serve_first_data_request(listener, request_tx));
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let pair = currency_pair("EUR", "USD", 5, "0.00005");
        let instrument_id = pair.id();
        provider.insert_test_instrument(pair, 12_087_792, 1);
        provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id: 12_087_792,
                security_type: Some(SecurityType::ForexPair),
                ..Default::default()
            },
        );
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        get_runtime().block_on(client.connect()).unwrap();

        subscribe(&mut client, instrument_id);
        let request = get_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(10), request_rx)
                .await
                .unwrap()
                .unwrap()
        });
        get_runtime().block_on(client.disconnect()).unwrap();
        get_runtime().block_on(server).unwrap();
        request
    }

    // A depth request ends with its row count, then `is_smart_depth` only when it is set
    #[rstest]
    #[case::absent(None, &[0x18, 5, 0x20, 1])]
    #[case::bool_false(Some(serde_json::json!({ "is_smart_depth": false })), &[0x18, 5])]
    fn test_book_subscription_reads_is_smart_depth_param(
        #[case] params: Option<serde_json::Value>,
        #[case] expected_tail: &[u8],
    ) {
        let params = params.map(|value| serde_json::from_value::<Params>(value).unwrap());

        let request = first_data_request(false, |client, instrument_id| {
            client
                .subscribe_book_deltas(SubscribeBookDeltas::new(
                    instrument_id,
                    BookType::L2_MBP,
                    Some(*IB_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    NonZeroUsize::new(5),
                    true,
                    None,
                    params,
                ))
                .unwrap();
        });

        assert_eq!(frame_message_id(&request), 210);
        assert!(request.ends_with(expected_tail), "{request:?}");
    }

    #[rstest]
    #[case::absent_config_off(false, None, 297)]
    #[case::absent_config_on(true, None, 201)]
    #[case::bool_true(false, Some(serde_json::json!({ "batch_quotes": true })), 201)]
    #[case::bool_false(true, Some(serde_json::json!({ "batch_quotes": false })), 297)]
    fn test_quote_subscription_reads_batch_quotes_param(
        #[case] config_batch_quotes: bool,
        #[case] params: Option<serde_json::Value>,
        #[case] expected_message_id: i32,
    ) {
        let params = params.map(|value| serde_json::from_value::<Params>(value).unwrap());

        let request = first_data_request(config_batch_quotes, |client, instrument_id| {
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    instrument_id,
                    Some(*IB_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    params,
                ))
                .unwrap();
        });

        assert_eq!(frame_message_id(&request), expected_message_id);
    }

    // An option greeks stream IB ends with an error releases its registration, so subscribing
    // again sends a new request instead of reporting the dead stream as active
    #[rstest]
    fn test_option_greeks_subscribe_again_after_stream_ends() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let listener = get_runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let refused_so_far = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let server = get_runtime().spawn(serve_refusing_venue(
            listener,
            Arc::clone(&refused_so_far),
            done_rx,
        ));
        let config = InteractiveBrokersDataClientConfig {
            port,
            client_id: 919,
            connection_timeout: 5,
            request_timeout: 1,
            max_reconnect_attempts: Some(0),
            ..Default::default()
        };
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let pair = crate::stubs::currency_pair("EUR", "USD", 5, "0.00005");
        let instrument_id = pair.id();
        provider.insert_test_instrument(pair, 12_087_792, 1);
        provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id: 12_087_792,
                security_type: Some(SecurityType::Option),
                ..Default::default()
            },
        );
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        get_runtime().block_on(client.connect()).unwrap();
        let subscribe = || {
            SubscribeOptionGreeks::new(
                instrument_id,
                Some(*IB_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            )
        };

        // Waits until the venue refused `count` requests and the refused stream ended
        let refused = |count: usize| {
            get_runtime().block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while refused_so_far.load(std::sync::atomic::Ordering::SeqCst) < count {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            });
        };
        client.subscribe_option_greeks(subscribe()).unwrap();
        refused(1);
        get_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while client
                    .has_subscription(instrument_id, SubscriptionType::OptionGreeks)
                    .unwrap()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        });
        client.subscribe_option_greeks(subscribe()).unwrap();
        refused(2);
        get_runtime().block_on(client.disconnect()).unwrap();
        done_tx.send(()).unwrap();
        let refused = get_runtime().block_on(server).unwrap();

        assert_eq!(refused, 2);
    }

    const BOUNDED_OPTION_CONID: i32 = 52_483_517;

    #[derive(Clone, Copy)]
    enum HeldOptionReply {
        Matching,
        WrongSymbol,
        WrongConid,
        Refused,
        Empty,
    }

    async fn serve_qualified_option(
        listener: tokio::net::TcpListener,
        held_reply: HeldOptionReply,
    ) -> Vec<Option<i32>> {
        let mut socket = accept_fake_tws(&listener).await;
        let mut requested = Vec::new();

        while let Some(frame) = read_ib_frame(&mut socket).await {
            if frame_message_id(&frame) != 209 {
                continue;
            }

            assert_eq!(frame[4], 0x08);
            let request_id = proto_varint_value(&frame[5..]);
            let request_id_len = frame[5..].iter().position(|byte| byte & 0x80 == 0).unwrap() + 1;
            let contract_field = 5 + request_id_len;
            assert_eq!(frame[contract_field], 0x12);
            let contract_size_len = frame[contract_field + 1..]
                .iter()
                .position(|byte| byte & 0x80 == 0)
                .unwrap()
                + 1;
            let contract = &frame[contract_field + 1 + contract_size_len..];
            let conid = contract.strip_prefix(&[0x08]).map(proto_varint_value);
            requested.push(conid);
            let route = if conid.is_some() {
                b"CBOE".as_slice()
            } else {
                b"SMART".as_slice()
            };
            let has_route = contract.windows(route.len()).any(|bytes| bytes == route);
            let response = match (conid, has_route, held_reply) {
                (Some(BOUNDED_OPTION_CONID), true, HeldOptionReply::Matching) => Some((
                    BOUNDED_OPTION_CONID,
                    b"AAPL".as_slice(),
                    b"AAPL  261218C00350000".as_slice(),
                )),
                (Some(BOUNDED_OPTION_CONID), true, HeldOptionReply::WrongSymbol) => Some((
                    BOUNDED_OPTION_CONID,
                    b"MSFT".as_slice(),
                    b"MSFT  261218C00350000".as_slice(),
                )),
                (Some(BOUNDED_OPTION_CONID), true, HeldOptionReply::WrongConid) => Some((
                    BOUNDED_OPTION_CONID + 1,
                    b"AAPL".as_slice(),
                    b"AAPL  261218C00350000".as_slice(),
                )),
                (Some(BOUNDED_OPTION_CONID), true, HeldOptionReply::Empty) => {
                    let mut end = Vec::new();
                    proto_varint_field(&mut end, 1, request_id as u64);
                    socket.write_all(&proto_frame(252, &end)).await.unwrap();
                    continue;
                }
                (None, true, reply)
                    if !matches!(reply, HeldOptionReply::Matching)
                        && contract
                            .windows(21)
                            .any(|bytes| bytes == b"AAPL  261218C00350000") =>
                {
                    Some((
                        BOUNDED_OPTION_CONID,
                        b"AAPL".as_slice(),
                        b"AAPL  261218C00350000".as_slice(),
                    ))
                }
                _ => None,
            };
            let Some((contract_id, symbol, local_symbol)) = response else {
                let refusal = error_frame(request_id, 200, "No security definition");
                socket.write_all(&refusal).await.unwrap();
                continue;
            };
            let mut contract = Vec::new();
            proto_varint_field(&mut contract, 1, contract_id as u64);
            proto_bytes_field(&mut contract, 2, symbol);
            proto_bytes_field(&mut contract, 3, b"OPT");
            proto_bytes_field(&mut contract, 4, b"20261218 16:00:00 US/Eastern");
            proto_double_field(&mut contract, 5, 350.0);
            proto_bytes_field(&mut contract, 6, b"C");
            proto_double_field(&mut contract, 7, 100.0);
            proto_bytes_field(&mut contract, 8, b"CBOE");
            proto_bytes_field(&mut contract, 10, b"USD");
            proto_bytes_field(&mut contract, 11, local_symbol);
            proto_bytes_field(&mut contract, 12, symbol);

            let mut details = Vec::new();
            proto_bytes_field(&mut details, 2, b"0.05");
            proto_bytes_field(&mut details, 4, b"CBOE");
            proto_varint_field(&mut details, 5, 1);
            proto_bytes_field(&mut details, 12, b"US/Central");
            proto_bytes_field(&mut details, 19, b"AAPL");
            proto_bytes_field(&mut details, 20, b"STK");
            proto_bytes_field(&mut details, 24, b"1");
            proto_bytes_field(&mut details, 25, b"1");

            for response in contract_data_frames(request_id as u64, &contract, &details) {
                socket.write_all(&response).await.unwrap();
            }
        }

        requested
    }

    #[rstest]
    #[case::single(false, HeldOptionReply::Matching)]
    #[case::batch(true, HeldOptionReply::Matching)]
    #[case::batch_wrong_symbol(true, HeldOptionReply::WrongSymbol)]
    #[case::batch_wrong_conid(true, HeldOptionReply::WrongConid)]
    #[case::single_refused(false, HeldOptionReply::Refused)]
    #[case::batch_empty(true, HeldOptionReply::Empty)]
    fn test_bounded_forced_instrument_requests_keep_contract_identity(
        #[case] batch: bool,
        #[case] held_reply: HeldOptionReply,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let runtime = get_runtime();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = runtime.spawn(serve_qualified_option(listener, held_reply));
        let config = InteractiveBrokersDataClientConfig {
            port,
            client_id: 921,
            connection_timeout: 5,
            request_timeout: 2,
            max_reconnect_attempts: Some(0),
            ..Default::default()
        };
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, Arc::clone(&provider))
                .unwrap();
        runtime.block_on(client.connect()).unwrap();

        let instrument_id = InstrumentId::from("AAPL  261218C00350000.XCBO");
        let contract = Contract {
            contract_id: BOUNDED_OPTION_CONID,
            security_type: Some(SecurityType::Option),
            symbol: IbSymbol::from("AAPL"),
            exchange: Exchange::from("CBOE"),
            currency: IbCurrency::from("USD"),
            strike: Some(350.0),
            right: Some(OptionRight::Call),
            last_trade_date_or_contract_month: "20261218".parse().ok(),
            local_symbol: "AAPL  261218C00350000".to_string(),
            multiplier: Some(100.0),
            ..Default::default()
        };
        let stale_details = ContractDetails {
            contract: contract.clone(),
            min_tick: 0.01,
            underlying_symbol: "AAPL".to_string(),
            underlying_security_type: Some(SecurityType::Stock),
            last_trade_time: "16:00:00".to_string(),
            time_zone_id: "US/Eastern".to_string(),
            price_magnifier: 100,
            ..Default::default()
        };
        let original = parse_ib_contract_to_instrument(
            &stale_details,
            instrument_id,
            FuturesYearDigits::DEFAULT,
        )
        .unwrap();
        provider.insert_test_instrument(original.clone(), BOUNDED_OPTION_CONID, 100);
        provider.insert_test_contract(instrument_id, contract.clone());
        let unrelated = currency_pair("GBP", "USD", 5, "0.00005");
        let unrelated_id = unrelated.id();
        provider.insert_test_instrument(unrelated, 98_765, 1);

        let params = Params::new(IndexMap::from([(
            "force_instrument_update".to_string(),
            serde_json::Value::String("true".to_string()),
        )]));
        let start = jiff::Timestamp::from_second(1_790_000_000).unwrap();
        let request_id = UUID4::new();
        if batch {
            let cmd = RequestInstruments::new(
                Some(start),
                None,
                Some(*IB_CLIENT_ID),
                Some(instrument_id.venue),
                request_id,
                UnixNanos::default(),
                Some(params),
            );
            client.request_instruments(cmd).unwrap();
        } else {
            let cmd = RequestInstrument::new(
                instrument_id,
                Some(start),
                None,
                Some(*IB_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                Some(params),
            );
            client.request_instrument(cmd).unwrap();
        }

        let event = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), receiver.recv())
                .await
                .unwrap()
                .unwrap()
        });
        runtime.block_on(client.disconnect()).unwrap();
        let requested = runtime.block_on(server).unwrap();

        if matches!(held_reply, HeldOptionReply::Matching) {
            assert_eq!(requested, [Some(BOUNDED_OPTION_CONID)]);
        } else {
            assert_eq!(requested, [Some(BOUNDED_OPTION_CONID), None]);
        }
        // A forced batch refresh does not certify coverage, so only the single one is completed
        let response = match event {
            DataEvent::Response(response) if batch => response,
            DataEvent::ResponseEnvelope(envelope) if !batch && envelope.completed() => envelope
                .response()
                .cloned()
                .expect("an instrument response"),
            event => panic!("unexpected instrument event: {event:?}"),
        };
        let refreshed = match &response {
            DataResponse::Instruments(response) if batch => {
                assert_eq!(response.correlation_id, request_id);
                assert_eq!(response.venue, instrument_id.venue);
                assert_eq!(response.data.len(), 1);
                &response.data[0]
            }
            DataResponse::Instrument(response) if !batch => {
                assert_eq!(response.correlation_id, request_id);
                &response.data
            }
            response => panic!("unexpected response {response:?}"),
        };
        assert_eq!(refreshed.id(), instrument_id);
        assert_eq!(refreshed.price_increment(), Price::from("0.05"));
        assert!(matches!(refreshed, InstrumentAny::OptionContract(_)));
        assert!(receiver.try_recv().is_err());
        assert_eq!(provider.find(&instrument_id), Some(original));
        assert_eq!(
            provider.instrument_id_to_ib_contract(&instrument_id),
            Some(contract)
        );
        assert_eq!(provider.price_magnifier(&instrument_id), Some(100));
        assert_eq!(
            provider.get_instrument_id_by_contract_id(BOUNDED_OPTION_CONID),
            Some(instrument_id)
        );
        assert_eq!(
            provider.get_instrument_id_by_contract_id(98_765),
            Some(unrelated_id)
        );
        assert_eq!(provider.count(), 2);
    }

    // Connect forgets the contract IDs and instrument IDs IB found nothing for before, as during
    // an outage of TWS's link to IB
    #[rstest]
    fn test_connect_forgets_lookup_failures() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let listener = get_runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();

        let server = get_runtime().spawn(serve_refusing_venue(
            listener,
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            done_rx,
        ));
        let config = InteractiveBrokersDataClientConfig {
            port,
            client_id: 920,
            connection_timeout: 5,
            request_timeout: 1,
            max_reconnect_attempts: Some(0),
            ..Default::default()
        };
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        provider.insert_test_contract_lookup(1_234, None);
        let unloadable_before_connect = provider.contract_id_unloadable(1_234);
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, Arc::clone(&provider))
                .unwrap();

        get_runtime().block_on(client.connect()).unwrap();
        let unloadable_after_connect = provider.contract_id_unloadable(1_234);
        get_runtime().block_on(client.disconnect()).unwrap();
        done_tx.send(()).unwrap();
        get_runtime().block_on(server).unwrap();

        assert!(unloadable_before_connect);
        assert!(!unloadable_after_connect);
    }

    // On paper TWS one request took 103 s for 30 days of EUR.USD 1-minute bars and 162 s for
    // 5 years of ES continuous-future hourly bars, so the default bound must outlast both
    #[rstest]
    fn test_default_request_timeout_outlasts_long_historical_bars_requests() {
        assert_eq!(
            InteractiveBrokersDataClientConfig::default().request_timeout,
            300
        );
    }

    #[rstest]
    fn test_unanswered_bars_request_fails_after_request_timeout() {
        let (mut client, mut receiver, server) = connect_to_silent_venue();
        let bar_type = BarType::from("EUR/USD.IDEALPRO-1-MINUTE-MID-EXTERNAL");
        let start = "2026-11-20T15:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let end = "2026-11-20T16:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let request_id = UUID4::new();
        let cmd = RequestBars::new(
            bar_type,
            Some(start),
            Some(end),
            None,
            None,
            request_id,
            UnixNanos::default(),
            None,
        );

        client.request_bars(cmd).unwrap();
        let failed = get_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let DataEvent::RequestFailed(failed) = receiver.recv().await.unwrap() {
                        return failed;
                    }
                }
            })
            .await
        });
        get_runtime().block_on(client.disconnect()).unwrap();
        server.abort();

        let failed = failed.expect("an unanswered bars request must fail");
        assert_eq!(failed.request_id, request_id);
        assert_eq!(
            failed.reason,
            format!(
                "Historical data request failed for {bar_type} over {:?}: {}",
                BarRequest::Between(start - jiff::SignedDuration::from_secs(60), end),
                ibapi::Error::Timeout
            )
        );
        let Some(DataResponse::Bars(response)) = failed.response else {
            panic!("expected the bars response");
        };
        assert!(response.data.is_empty());
    }

    // IB streams no AGGTRADES: a crypto LAST bar subscription longer than 5 seconds asks for
    // TRADES, and keeps the stream when IB answers 10299 (#5898)
    #[rstest]
    #[case::one_minute("BTC/USD.PAXOS-1-MINUTE-LAST-EXTERNAL", 60)]
    #[case::one_hour("BTC/USD.PAXOS-1-HOUR-LAST-EXTERNAL", 3_600)]
    fn test_crypto_last_bar_subscription_streams_trades(
        #[case] bar_type: &str,
        #[case] bar_secs: i64,
    ) {
        let bar_type = BarType::from(bar_type);
        let now = jiff::Timestamp::now().as_second();
        let open = now - now.rem_euclid(bar_secs) - 3 * bar_secs;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        get_runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let mut socket = accept_fake_tws(&listener).await;
                let mut requests = Vec::new();

                while let Some(frame) = read_ib_frame(&mut socket).await {
                    if frame_message_id(&frame) != 220 {
                        continue;
                    }
                    let request_id = proto_varint_value(&frame[5..]);
                    let notice = error_frame(
                        request_id,
                        10299,
                        "Expected what to show is AGGTRADES, please use that instead of TRADES.",
                    );
                    socket.write_all(&notice).await.unwrap();

                    for frame in
                        historical_batch_frames(request_id, &[(open, 1.1), (open + bar_secs, 1.2)])
                    {
                        socket.write_all(&frame).await.unwrap();
                    }
                    requests.push(frame);
                }
                requests
            });
            let config = InteractiveBrokersDataClientConfig {
                port,
                client_id: 939,
                connection_timeout: 5,
                request_timeout: 5,
                max_reconnect_attempts: Some(0),
                ..Default::default()
            };
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone())
                    .unwrap(),
            );
            let InstrumentAny::CurrencyPair(mut pair) = currency_pair("BTC", "USD", 2, "0.01")
            else {
                panic!("expected a currency pair");
            };
            pair.id = bar_type.instrument_id();
            provider.insert_test_instrument(pair.into(), 479_624_278, 1);
            provider.insert_test_contract(
                bar_type.instrument_id(),
                Contract {
                    contract_id: 479_624_278,
                    security_type: Some(SecurityType::Crypto),
                    ..Default::default()
                },
            );
            let mut client =
                InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
            client.connect().await.unwrap();

            client
                .subscribe_bars(SubscribeBars::new(
                    bar_type,
                    Some(*IB_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    Some(Params::new(
                        [("start_ns".into(), serde_json::json!(open * 1_000_000_000))].into(),
                    )),
                ))
                .unwrap();
            let bar = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let DataEvent::Data(Data::Bar(bar)) = receiver.recv().await.unwrap() {
                        break bar;
                    }
                }
            })
            .await
            .unwrap();
            client.disconnect().await.unwrap();
            let requests = server.await.unwrap();

            assert_eq!(bar.close, Price::from("1.10"));
            assert_eq!(requests.len(), 1);
            // Field 7 of the request is whatToShow
            assert!(
                requests[0]
                    .windows(8)
                    .any(|bytes| bytes == b"\x3a\x06TRADES")
            );
        });
    }

    // IB serves no trade prices for forex: a LAST bar subscription fails once, with no request
    // that would be refused every second (#5899)
    #[rstest]
    #[case::five_seconds("USD/JPY.IDEALPRO-5-SECOND-LAST-EXTERNAL")]
    #[case::one_minute("USD/JPY.IDEALPRO-1-MINUTE-LAST-EXTERNAL")]
    #[case::one_day("USD/JPY.IDEALPRO-1-DAY-LAST-EXTERNAL")]
    fn test_forex_last_bar_subscription_is_refused(#[case] bar_type: &str) {
        use nautilus_model::instruments::stubs::usdjpy_idealpro;

        let bar_type = BarType::from(bar_type);
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        get_runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let mut socket = accept_fake_tws(&listener).await;
                let mut requests = 0;

                while let Some(frame) = read_ib_frame(&mut socket).await {
                    // Real-time bars (50 + 200) and historical bars (20 + 200)
                    if matches!(frame_message_id(&frame), 250 | 220) {
                        requests += 1;
                    }
                }
                requests
            });
            let config = InteractiveBrokersDataClientConfig {
                port,
                client_id: 940,
                connection_timeout: 5,
                max_reconnect_attempts: Some(0),
                ..Default::default()
            };
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone())
                    .unwrap(),
            );
            let pair = usdjpy_idealpro();
            let pair_id = pair.id;
            provider.insert_test_instrument(pair.into(), 1_234, 1);
            provider.insert_test_contract(
                pair_id,
                Contract {
                    contract_id: 1_234,
                    security_type: Some(SecurityType::ForexPair),
                    ..Default::default()
                },
            );
            let mut client =
                InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
            client.connect().await.unwrap();

            let error = client
                .subscribe_bars(SubscribeBars::new(
                    bar_type,
                    Some(*IB_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap_err();
            let subscribed = !lock(&client.subscriptions).unwrap().is_empty();
            client.disconnect().await.unwrap();

            assert_eq!(
                error.to_string(),
                format!(
                    "Interactive Brokers serves no trade prices for ForexPair instruments: {bar_type}"
                )
            );
            assert!(!subscribed);
            assert_eq!(server.await.unwrap(), 0);
        });
    }

    // A request whose start equals its end asks for the bar that closes then, as the old
    // contract of a continuous future is asked at the roll
    #[rstest]
    #[case::dated(SecurityType::Stock)]
    #[case::continuous_future(SecurityType::ContinuousFuture)]
    fn test_bars_request_with_start_at_end_returns_the_bar_closing_then(
        #[case] security_type: SecurityType,
    ) {
        let bar_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
        let end = "2026-11-25T14:01:00Z".parse::<jiff::Timestamp>().unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        get_runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let mut socket = accept_fake_tws(&listener).await;

                while let Some(frame) = read_ib_frame(&mut socket).await {
                    if frame_message_id(&frame) != 220 {
                        continue;
                    }
                    let request_id = proto_varint_value(&frame[5..]);
                    // The page also holds a later bar, which the response must not return
                    let bars = [
                        (end.as_second() - 60, 230.5),
                        (end.as_second() + 1_140, 231.5),
                    ];

                    for frame in historical_batch_frames(request_id, &bars) {
                        socket.write_all(&frame).await.unwrap();
                    }
                }
            });
            let config = InteractiveBrokersDataClientConfig {
                port,
                client_id: 938,
                connection_timeout: 5,
                request_timeout: 5,
                max_reconnect_attempts: Some(0),
                ..Default::default()
            };
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone())
                    .unwrap(),
            );
            provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
            provider.insert_test_contract(
                bar_type.instrument_id(),
                Contract {
                    contract_id: 265_598,
                    security_type: Some(security_type),
                    ..Default::default()
                },
            );
            let mut client =
                InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
            client.connect().await.unwrap();

            client
                .request_bars(RequestBars::new(
                    bar_type,
                    Some(end),
                    Some(end),
                    None,
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
            let response = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let DataEvent::Response(DataResponse::Bars(response)) =
                        receiver.recv().await.unwrap()
                    {
                        break response;
                    }
                }
            })
            .await
            .unwrap();
            client.disconnect().await.unwrap();
            server.await.unwrap();

            let times: Vec<_> = response.data.iter().map(|bar| bar.ts_event).collect();
            assert_eq!(times, vec![UnixNanos::from(end)]);
        });
    }

    // `what_to_show` in a bar request's parameters selects the IB series of prices; a series the
    // bar type implies returns bars as without the parameter. Volatility series are custom data:
    // a bar request for one fails, and a custom data request with `bar_type` and `what_to_show`
    // metadata returns `InteractiveBrokersVolatilityBar` items
    #[rstest]
    #[case::default("bars", None, Ok("TRADES"))]
    #[case::trades("bars", Some(serde_json::json!({"what_to_show": "TRADES"})), Ok("TRADES"))]
    #[case::null("bars", Some(serde_json::json!({"what_to_show": null})), Ok("TRADES"))]
    #[case::historical_bars("bars", Some(serde_json::json!({"what_to_show": "historical_volatility"})), Err("IB `what_to_show` HISTORICAL_VOLATILITY returns volatility, not prices: request `InteractiveBrokersVolatilityBar` custom data instead"))]
    #[case::implied_bars("bars", Some(serde_json::json!({"what_to_show": "OPTION_IMPLIED_VOLATILITY"})), Err("IB `what_to_show` OPTION_IMPLIED_VOLATILITY returns volatility, not prices: request `InteractiveBrokersVolatilityBar` custom data instead"))]
    #[case::historical("data", Some(serde_json::json!({"bar_type": "AAPL.XNAS-1-MINUTE-LAST-EXTERNAL", "what_to_show": "historical_volatility"})), Ok("HISTORICAL_VOLATILITY"))]
    #[case::implied("data", Some(serde_json::json!({"bar_type": "AAPL.XNAS-1-MINUTE-LAST-EXTERNAL", "what_to_show": "OPTION_IMPLIED_VOLATILITY"})), Ok("OPTION_IMPLIED_VOLATILITY"))]
    #[case::typed_history_by_con_id("standalone", None, Ok("OPTION_IMPLIED_VOLATILITY"))]
    #[case::unknown("bars", Some(serde_json::json!({"what_to_show": "IMPLIED_VOL"})), Err("Unknown IB `what_to_show`: IMPLIED_VOL"))]
    #[case::wrong_type("bars", Some(serde_json::json!({"what_to_show": 42})), Err("IB `what_to_show` must be a string"))]
    #[case::schedule("bars", Some(serde_json::json!({"what_to_show": "SCHEDULE"})), Err("SCHEDULE does not return a single OHLC series"))]
    #[case::bid_ask("bars", Some(serde_json::json!({"what_to_show": "BID_ASK"})), Err("BID_ASK does not return a single OHLC series"))]
    #[case::bid_last("bars", Some(serde_json::json!({"what_to_show": "BID"})), Err("BID requires an EXTERNAL BID bar type: AAPL.XNAS-1-MINUTE-LAST-EXTERNAL"))]
    #[case::adjusted_last("bars", Some(serde_json::json!({"what_to_show": "ADJUSTED_LAST"})), Err("ADJUSTED_LAST requires an IB request without an explicit end time"))]
    fn test_historical_bars_what_to_show(
        #[case] request: &str,
        #[case] params: Option<serde_json::Value>,
        #[case] expected: Result<&'static str, &'static str>,
    ) {
        let bar_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
        let start = "2026-11-25T14:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let end = "2026-11-25T14:01:00Z".parse::<jiff::Timestamp>().unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let expected_wire = expected.ok();
        let uses_rates = expected_wire.is_some_and(|selector| selector != "TRADES");
        let params = params.map(|value| serde_json::from_value::<Params>(value).unwrap());
        let standalone = request == "standalone";
        get_runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let mut socket = accept_fake_tws(&listener).await;
                let mut requests = 0;

                while let Some(frame) = read_ib_frame(&mut socket).await {
                    if frame_message_id(&frame) != 220 {
                        continue;
                    }
                    let selector = expected_wire.expect("an invalid selector reached TWS");
                    let mut tail = Vec::new();
                    proto_bytes_field(&mut tail, 7, selector.as_bytes());
                    proto_varint_field(&mut tail, 8, 2);
                    assert!(frame.ends_with(&tail), "unexpected bar selector {frame:?}");
                    let mut security_type = Vec::new();
                    proto_bytes_field(&mut security_type, 3, b"STK");
                    assert_eq!(
                        frame
                            .windows(security_type.len())
                            .any(|field| field == security_type),
                        !standalone
                    );
                    let request_id = proto_varint_value(&frame[5..]);
                    let close = if uses_rates { 0.267_891_234 } else { 2345.0 };
                    for frame in historical_batch_frames(request_id, &[(start.as_second(), close)])
                    {
                        socket.write_all(&frame).await.unwrap();
                    }
                    requests += 1;
                }
                requests
            });
            let config = InteractiveBrokersDataClientConfig {
                port,
                client_id: 938,
                connection_timeout: 5,
                request_timeout: 5,
                max_reconnect_attempts: Some(0),
                use_regular_trading_hours: false,
                ..Default::default()
            };
            let instrument = equity_aapl();
            let instrument_id = bar_type.instrument_id();
            assert_eq!(instrument.id, instrument_id);
            let size_precision = instrument.size_precision();
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone())
                    .unwrap(),
            );
            provider.insert_test_instrument(instrument.into(), 265_598, 100);
            provider.insert_test_contract(
                instrument_id,
                Contract {
                    contract_id: 265_598,
                    security_type: Some(SecurityType::Stock),
                    ..Default::default()
                },
            );
            let mut client =
                InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, Arc::clone(&provider))
                    .unwrap();
            client.connect().await.unwrap();
            let timestamp = UnixNanos::from(end);
            let (price, volume) = if uses_rates {
                (Price::from("0.267891234"), Quantity::zero(size_precision))
            } else {
                (Price::from("23.45"), Quantity::new(100.0, size_precision))
            };
            let bar = Bar::new(
                bar_type, price, price, price, price, volume, timestamp, timestamp,
            );

            if standalone {
                let ib = Arc::clone(client.connected_client().unwrap().as_arc());
                let bars = HistoricalInteractiveBrokersClient::new(ib, provider)
                    .request_bars_with_what_to_show(
                        vec!["1-MINUTE-LAST"],
                        end,
                        Some(start),
                        None,
                        Some(vec![Contract {
                            contract_id: 265_598,
                            ..Default::default()
                        }]),
                        None,
                        false,
                        5,
                        Some(IbHistoricalWhatToShow::OptionImpliedVolatility),
                    )
                    .await
                    .unwrap();
                client.disconnect().await.unwrap();
                assert_eq!(server.await.unwrap(), 1);
                assert_eq!(bars, vec![bar]);
                return;
            }

            let request_id = UUID4::new();
            let identifier = format!("{bar_type}-{}", expected_wire.unwrap_or_default());
            let data_type = DataType::new(
                "InteractiveBrokersVolatilityBar",
                params.clone(),
                Some(identifier),
            );
            let result = if request == "data" {
                client.request_data(RequestCustomData::new(
                    *IB_CLIENT_ID,
                    data_type.clone(),
                    Some(start),
                    Some(end),
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
            } else {
                client.request_bars(RequestBars::new(
                    bar_type,
                    Some(start),
                    Some(end),
                    None,
                    None,
                    request_id,
                    UnixNanos::default(),
                    params.clone(),
                ))
            };

            if let Err(message) = expected {
                assert_eq!(result.unwrap_err().to_string(), message);
                client.disconnect().await.unwrap();
                assert_eq!(server.await.unwrap(), 0);
                return;
            }
            result.unwrap();
            let response = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match receiver.recv().await.unwrap() {
                        DataEvent::Response(response) => break response,
                        DataEvent::RequestFailed(_) => {
                            panic!("unexpected historical coverage")
                        }
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            client.disconnect().await.unwrap();
            assert_eq!(server.await.unwrap(), 1);

            if uses_rates {
                let DataResponse::Data(response) = response else {
                    panic!("expected custom data, received {response:?}");
                };
                let rates = response
                    .data
                    .downcast_ref::<Vec<CustomData>>()
                    .unwrap()
                    .iter()
                    .map(|data| {
                        assert_eq!(data.data_type, data_type);
                        data.data
                            .as_any()
                            .downcast_ref::<InteractiveBrokersVolatilityBar>()
                            .unwrap()
                            .clone()
                    })
                    .collect::<Vec<_>>();
                let rate = price.as_f64();
                assert_eq!(response.correlation_id, request_id);
                assert_eq!(response.venue, Some(instrument_id.venue));
                assert_eq!(response.data_type, data_type);
                assert_eq!(response.start, Some(UnixNanos::from(start)));
                assert_eq!(response.end, Some(UnixNanos::from(end)));
                assert_eq!(response.params, None);
                assert_eq!(
                    rates,
                    vec![InteractiveBrokersVolatilityBar {
                        bar_type,
                        what_to_show: expected_wire.unwrap().to_string(),
                        open: rate,
                        high: rate,
                        low: rate,
                        close: rate,
                        ts_event: timestamp,
                        ts_init: timestamp,
                    }]
                );
            } else {
                let DataResponse::Bars(response) = response else {
                    panic!("expected bars, received {response:?}");
                };
                assert_eq!(response.correlation_id, request_id);
                assert_eq!(response.bar_type, bar_type);
                assert_eq!(response.start, Some(UnixNanos::from(start)));
                assert_eq!(response.end, Some(UnixNanos::from(end)));
                assert_eq!(response.params, params);
                assert_eq!(response.data.to_vec(), vec![bar]);
            }
        });
    }

    // ibapi bounds each historical ticks page by the client's one-shot timeout, the request
    // timeout here, and returns the ticks of the pages before the one that stalled
    #[rstest]
    #[case::quotes(false)]
    #[case::trades(true)]
    fn test_unanswered_ticks_request_fails_after_request_timeout(#[case] trades: bool) {
        let (mut client, mut receiver, server) = connect_to_silent_venue();
        let instrument_id = InstrumentId::from("EUR/USD.IDEALPRO");
        // IB serves no historical trades for a forex pair, so the trades request goes out as
        // for a stock under the pair's contract ID
        client.instrument_provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id: 12_087_792,
                security_type: Some(SecurityType::Stock),
                ..Default::default()
            },
        );
        let start = "2026-11-20T15:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let end = "2026-11-20T16:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let request_id = UUID4::new();

        if trades {
            client
                .request_trades(RequestTrades::new(
                    instrument_id,
                    Some(start),
                    Some(end),
                    None,
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        } else {
            client
                .request_quotes(RequestQuotes::new(
                    instrument_id,
                    Some(start),
                    Some(end),
                    None,
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        }
        let failed = get_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let DataEvent::RequestFailed(failed) = receiver.recv().await.unwrap() {
                        return failed;
                    }
                }
            })
            .await
        });
        get_runtime().block_on(client.disconnect()).unwrap();
        server.abort();

        let failed = failed.expect("an unanswered ticks request must fail");
        assert_eq!(failed.request_id, request_id);
        let kind = if trades { "trades" } else { "quotes" };
        assert_eq!(
            failed.reason,
            format!(
                "Historical {kind} request failed for {instrument_id}: {:?}",
                ibapi::Error::Timeout
            )
        );

        match failed.response {
            Some(DataResponse::Quotes(response)) if !trades => assert!(response.data.is_empty()),
            Some(DataResponse::Trades(response)) if trades => assert!(response.data.is_empty()),
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[derive(Clone, Copy)]
    enum TickRequestPath {
        Quotes,
        Trades,
        HistoricalQuotes,
        HistoricalTrades,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TickReply {
        Complete,
        SingleSecond,
        WrongSecondPage,
        PartialEarliestSecond,
        MalformedTime,
        OutOfOrder,
        FailedRefetch,
        InterruptedPage,
    }

    impl TickReply {
        fn fails(self) -> bool {
            matches!(
                self,
                Self::WrongSecondPage
                    | Self::MalformedTime
                    | Self::OutOfOrder
                    | Self::FailedRefetch
                    | Self::InterruptedPage
            )
        }
    }

    #[rstest]
    #[case::quotes(TickRequestPath::Quotes, Some(-1_500), 0, 5, TickReply::Complete, &[(-1, 101.0), (0, 102.0), (0, 103.0), (0, 104.0)])]
    #[case::point(TickRequestPath::Quotes, Some(0), 0, 2, TickReply::Complete, &[(0, 103.0), (0, 104.0)])]
    #[case::latest(TickRequestPath::Quotes, None, 0, 2, TickReply::Complete, &[(0, 103.0), (0, 104.0)])]
    #[case::trades(TickRequestPath::Trades, Some(-1_500), 250, 5, TickReply::Complete, &[(-1, 101.0), (0, 102.0), (0, 103.0), (0, 104.0)])]
    #[case::historical(TickRequestPath::HistoricalQuotes, Some(-1_500), 0, 5, TickReply::Complete, &[(-1, 101.0), (0, 102.0), (0, 103.0), (0, 104.0)])]
    #[case::historical_start_before_epoch(TickRequestPath::HistoricalQuotes, Some(-1_800_000_000_000), 0, 1, TickReply::Complete, &[(0, 104.0)])]
    #[case::catalog_complete(TickRequestPath::Quotes, Some(-1_500), 0, 0, TickReply::Complete, &[(-1, 101.0), (0, 102.0), (0, 103.0), (0, 104.0)])]
    #[case::catalog_complete_trades(TickRequestPath::Trades, Some(-1_500), 0, 0, TickReply::Complete, &[(-1, 101.0), (0, 102.0), (0, 103.0), (0, 104.0)])]
    #[case::catalog_single_second(TickRequestPath::Quotes, Some(0), 0, 0, TickReply::SingleSecond, &[(0, 102.0)])]
    #[case::out_of_order_quotes(TickRequestPath::Quotes, Some(-1_000), 0, 0, TickReply::OutOfOrder, &[(0, 102.0), (0, 104.0)])]
    #[case::out_of_order_trades(TickRequestPath::Trades, Some(-1_000), 0, 0, TickReply::OutOfOrder, &[(0, 102.0), (0, 104.0)])]
    #[case::partial_trades(TickRequestPath::Trades, Some(-5_000), 0, 0, TickReply::WrongSecondPage, &[(-1, 101.0), (0, 102.0), (0, 103.0)])]
    #[case::partial_earliest_quote_second(TickRequestPath::Quotes, Some(-2_000), 0, 0, TickReply::PartialEarliestSecond, &[(-2, 99.0), (-1, 100.0), (-1, 101.0), (0, 102.0)])]
    #[case::malformed_quote_time(TickRequestPath::Quotes, Some(-2_000), 0, 0, TickReply::MalformedTime, &[(0, 102.0)])]
    #[case::malformed_standalone_trade_time(TickRequestPath::HistoricalTrades, Some(-3_000), 0, 0, TickReply::MalformedTime, &[(-1, 101.0), (0, 102.0), (0, 103.0)])]
    #[case::failed_quote_refetch(TickRequestPath::Quotes, Some(-2_000), 0, 0, TickReply::FailedRefetch, &[(0, 102.0)])]
    #[case::failed_standalone_quote_refetch(TickRequestPath::HistoricalQuotes, Some(-2_000), 0, 0, TickReply::FailedRefetch, &[(0, 102.0)])]
    #[case::interrupted_quotes(TickRequestPath::Quotes, Some(-2_000), 0, 0, TickReply::InterruptedPage, &[(-2, 100.5), (-2, 100.0), (-2, 100.0), (-1, 104.0), (0, 102.0)])]
    #[case::interrupted_trades(TickRequestPath::Trades, Some(-2_000), 0, 0, TickReply::InterruptedPage, &[(-2, 100.0), (-1, 101.0), (0, 102.0), (0, 103.0)])]
    #[case::interrupted_standalone_quotes(TickRequestPath::HistoricalQuotes, Some(-2_000), 0, 0, TickReply::InterruptedPage, &[(-2, 100.5), (-2, 100.0), (-2, 100.0), (-1, 104.0), (0, 102.0)])]
    #[case::interrupted_standalone_trades(TickRequestPath::HistoricalTrades, Some(-2_000), 0, 0, TickReply::InterruptedPage, &[(-2, 100.0), (-1, 101.0), (0, 102.0), (0, 103.0)])]
    #[case::interrupted_standalone_quotes_at_limit(TickRequestPath::HistoricalQuotes, Some(-2_000), 0, 2, TickReply::InterruptedPage, &[(-1, 104.0), (0, 102.0)])]
    #[case::interrupted_standalone_trades_at_limit(TickRequestPath::HistoricalTrades, Some(-3_000), 0, 4, TickReply::InterruptedPage, &[(-2, 100.0), (-1, 101.0), (0, 102.0), (0, 103.0)])]
    fn test_historical_ticks_keep_inclusive_bounds_and_exact_limit(
        #[case] path: TickRequestPath,
        #[case] start_ms: Option<i64>,
        #[case] end_ms: i64,
        #[case] limit: usize,
        #[case] reply: TickReply,
        #[case] expected: &[(i64, f64)],
    ) {
        let boundary: jiff::Timestamp = "2026-11-20T15:00:00Z".parse().unwrap();
        let boundary_second = boundary.as_second();
        let start = start_ms.map(|ms| boundary + jiff::SignedDuration::from_millis(ms));
        let end = boundary + jiff::SignedDuration::from_millis(end_ms);
        let trades = matches!(
            path,
            TickRequestPath::Trades | TickRequestPath::HistoricalTrades
        );
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let actual = get_runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(serve_historical_ticks(
                listener,
                boundary_second,
                trades,
                reply,
            ));
            let config = InteractiveBrokersDataClientConfig {
                port,
                client_id: 937,
                connection_timeout: 5,
                request_timeout: 5,
                max_reconnect_attempts: Some(0),
                use_regular_trading_hours: false,
                ..Default::default()
            };
            let instrument = equity_aapl();
            let instrument_id = instrument.id;
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone())
                    .unwrap(),
            );
            provider.insert_test_instrument(instrument.into(), 265_598, 1);
            provider.insert_test_contract(
                instrument_id,
                Contract {
                    contract_id: 265_598,
                    security_type: Some(SecurityType::Stock),
                    ..Default::default()
                },
            );
            let mut client =
                InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, Arc::clone(&provider))
                    .unwrap();
            client.connect().await.unwrap();
            let request_id = UUID4::new();
            let ticks = match path {
                TickRequestPath::HistoricalQuotes | TickRequestPath::HistoricalTrades => {
                    use ibapi::market_data::historical::{
                        HistoricalTickRows, TickBidAsk, TickLast, TicksBetweenError,
                    };

                    let ib_client = Arc::clone(client.connected_client().unwrap().as_arc());
                    let history = HistoricalInteractiveBrokersClient::new(ib_client, provider);
                    let result = history
                        .request_ticks(
                            if trades {
                                IbHistoricalTickType::Trades
                            } else {
                                IbHistoricalTickType::BidAsk
                            },
                            start.unwrap(),
                            end,
                            None,
                            Some(vec![instrument_id]),
                            false,
                            5,
                            limit,
                        )
                        .await;

                    drop(history);

                    if reply.fails() {
                        let error = result.expect_err("the tick window must fail");
                        let (cause, earlier): (_, Vec<_>) = if trades {
                            let error =
                                error.downcast_ref::<TicksBetweenError<TickLast>>().unwrap();
                            (
                                &error.error,
                                error
                                    .ticks
                                    .iter()
                                    .map(|tick| (tick.time, tick.price))
                                    .collect(),
                            )
                        } else {
                            let error = error
                                .downcast_ref::<TicksBetweenError<TickBidAsk>>()
                                .unwrap();
                            (
                                &error.error,
                                error
                                    .ticks
                                    .iter()
                                    .map(|tick| (tick.time, tick.price_bid))
                                    .collect(),
                            )
                        };

                        if reply == TickReply::MalformedTime {
                            assert!(
                                matches!(
                                    cause,
                                    ibapi::Error::Parse {
                                        field: Some("time"),
                                        ..
                                    }
                                ),
                                "{cause:?}"
                            );
                        }
                        let interrupted: Vec<_> = match cause {
                            ibapi::Error::TicksInterrupted(partial) => {
                                assert!(
                                    partial
                                        .error
                                        .to_string()
                                        .contains("historical tick replay rejected")
                                );

                                match (&partial.ticks, trades) {
                                    (HistoricalTickRows::Trades(rows), true) => {
                                        rows.iter().map(|tick| (tick.time, tick.price)).collect()
                                    }
                                    (HistoricalTickRows::BidAsk(rows), false) => rows
                                        .iter()
                                        .map(|tick| (tick.time, tick.price_bid))
                                        .collect(),
                                    other => panic!("unexpected interrupted rows: {other:?}"),
                                }
                            }
                            _ => Vec::new(),
                        };

                        if limit != 0 {
                            assert_eq!(interrupted.len() + earlier.len(), limit);
                        }

                        if matches!(reply, TickReply::InterruptedPage) {
                            let split = expected.partition_point(|(offset, _)| {
                                *offset < if trades { -1 } else { 0 }
                            });
                            let wire_rows = |ticks: &[(time::OffsetDateTime, f64)]| {
                                ticks
                                    .iter()
                                    .map(|(time, price)| {
                                        (time.unix_timestamp() - boundary_second, *price)
                                    })
                                    .collect::<Vec<_>>()
                            };
                            assert_eq!(wire_rows(&earlier), expected[split..]);
                            assert_eq!(wire_rows(&interrupted), expected[..split]);
                        }
                        let actual = interrupted.into_iter().chain(earlier);
                        client.disconnect().await.unwrap();
                        assert_eq!(server.await.unwrap(), 2);
                        return actual
                            .map(|(time, price)| {
                                (
                                    UnixNanos::from(
                                        boundary
                                            + jiff::SignedDuration::from_secs(
                                                time.unix_timestamp() - boundary_second,
                                            ),
                                    ),
                                    Price::new(price, 2),
                                )
                            })
                            .collect::<Vec<_>>();
                    }

                    result.unwrap()
                }
                _ => {
                    let limit = NonZeroUsize::new(limit);

                    if trades {
                        client
                            .request_trades(RequestTrades::new(
                                instrument_id,
                                start,
                                Some(end),
                                limit,
                                None,
                                request_id,
                                UnixNanos::default(),
                                None,
                            ))
                            .unwrap();
                    } else {
                        client
                            .request_quotes(RequestQuotes::new(
                                instrument_id,
                                start,
                                Some(end),
                                limit,
                                None,
                                request_id,
                                UnixNanos::default(),
                                None,
                            ))
                            .unwrap();
                    }
                    let response = tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let event = receiver.recv().await.unwrap();
                            if matches!(
                                event,
                                DataEvent::Response(_)
                                    | DataEvent::ResponseEnvelope(_)
                                    | DataEvent::RequestFailed(_)
                            ) {
                                return event;
                            }
                        }
                    })
                    .await
                    .unwrap();
                    // Only a window with a start and no limit is completed
                    let completed = !reply.fails() && start.is_some() && limit.is_none();
                    let response = match response {
                        DataEvent::Response(response) if !reply.fails() && !completed => response,
                        DataEvent::ResponseEnvelope(envelope)
                            if completed && envelope.completed() =>
                        {
                            envelope.response().cloned().unwrap()
                        }
                        DataEvent::RequestFailed(failed) if reply == TickReply::WrongSecondPage => {
                            assert_eq!(failed.request_id, request_id);
                            assert_eq!(
                                failed.reason,
                                format!(
                                    "Interactive Brokers serves no trades for {instrument_id}: {}",
                                    ibapi::Error::UnexpectedTickKind {
                                        requested: HistoricalWhatToShow::Trades,
                                        received: HistoricalWhatToShow::MidPoint
                                    },
                                )
                            );
                            failed.response.unwrap()
                        }
                        DataEvent::RequestFailed(failed) if reply == TickReply::OutOfOrder => {
                            assert_eq!(failed.request_id, request_id);
                            assert!(
                                failed
                                    .reason
                                    .contains("IB historical ticks are out of timestamp order"),
                                "{}",
                                failed.reason
                            );
                            failed.response.unwrap()
                        }
                        DataEvent::RequestFailed(failed) if reply.fails() => {
                            assert_eq!(failed.request_id, request_id);
                            let expected_reason = if reply == TickReply::MalformedTime {
                                "field: Some(\"time\")"
                            } else {
                                "historical tick replay rejected"
                            };
                            assert!(failed.reason.contains(expected_reason), "{}", failed.reason);
                            failed.response.unwrap()
                        }
                        other => panic!("unexpected historical tick response: {other:?}"),
                    };

                    match response {
                        DataResponse::Quotes(response) if !trades => {
                            assert_eq!(response.correlation_id, request_id);
                            assert_eq!(response.start, start.map(UnixNanos::from));
                            assert_eq!(response.end, Some(UnixNanos::from(end)));
                            response.data.iter().copied().map(Data::Quote).collect()
                        }
                        DataResponse::Trades(response) if trades => {
                            assert_eq!(response.correlation_id, request_id);
                            assert_eq!(response.start, start.map(UnixNanos::from));
                            assert_eq!(response.end, Some(UnixNanos::from(end)));
                            response.data.iter().copied().map(Data::Trade).collect()
                        }
                        other => panic!("unexpected historical tick response: {other:?}"),
                    }
                }
            };
            client.disconnect().await.unwrap();
            assert_eq!(
                server.await.unwrap(),
                if (reply.fails() && reply != TickReply::OutOfOrder)
                    || reply == TickReply::PartialEarliestSecond
                {
                    2
                } else {
                    1
                }
            );
            ticks
                .into_iter()
                .map(|tick| match tick {
                    Data::Quote(quote) if !trades => (quote.ts_event, quote.bid_price),
                    Data::Trade(trade) if trades => (trade.ts_event, trade.price),
                    other => panic!("unexpected historical tick: {other:?}"),
                })
                .collect::<Vec<_>>()
        });
        let expected = expected
            .iter()
            .map(|&(offset, price)| {
                (
                    UnixNanos::from(boundary + jiff::SignedDuration::from_secs(offset)),
                    Price::new(price, 2),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    async fn serve_historical_ticks(
        listener: tokio::net::TcpListener,
        boundary_second: i64,
        trades: bool,
        reply: TickReply,
    ) -> usize {
        let mut socket = accept_fake_tws(&listener).await;
        let mut requests = 0;

        while let Some(request) = read_ib_frame(&mut socket).await {
            if frame_message_id(&request) != 296 {
                continue;
            }
            let request_id = proto_varint_value(&request[5..]);
            let mut wire = Vec::new();
            let end = match requests {
                0 => b"20261120 15:00:01 UTC",
                1 if reply.fails() && trades => b"20261120 14:59:59 UTC",
                1 if reply.fails() => b"20261120 15:00:00 UTC",
                1 if reply == TickReply::PartialEarliestSecond
                    && request
                        .windows(b"20261120 15:00:00 UTC".len())
                        .any(|bytes| bytes == b"20261120 15:00:00 UTC") =>
                {
                    b"20261120 15:00:00 UTC"
                }
                1 if reply == TickReply::PartialEarliestSecond => b"20261120 14:59:59 UTC",
                _ => panic!("unexpected extra historical tick page"),
            };
            proto_bytes_field(&mut wire, 4, end);
            proto_varint_field(&mut wire, 5, 1000);
            proto_bytes_field(&mut wire, 6, if trades { b"TRADES" } else { b"BID_ASK" });
            assert!(
                request.ends_with(&wire),
                "unexpected historical tick wire request {request:?}"
            );

            let mut page = Vec::new();
            proto_varint_field(&mut page, 1, request_id as u64);

            if requests == 0
                || matches!(
                    reply,
                    TickReply::PartialEarliestSecond
                        | TickReply::MalformedTime
                        | TickReply::InterruptedPage
                )
            {
                let ticks: &[(i64, f64)] = match reply {
                    TickReply::PartialEarliestSecond if requests == 0 => &[(-1, 101.0), (0, 102.0)],
                    TickReply::PartialEarliestSecond if end == b"20261120 15:00:00 UTC" => {
                        &[(-3, 98.0), (-2, 99.0), (-1, 100.0), (-1, 101.0)]
                    }
                    TickReply::PartialEarliestSecond => &[(-3, 98.0), (-2, 99.0)],
                    TickReply::MalformedTime if requests == 1 => &[(i64::MAX, 100.0)],
                    TickReply::InterruptedPage if requests == 1 && trades => {
                        &[(-3, 99.0), (-2, 100.0), (-1, 101.0)]
                    }
                    TickReply::InterruptedPage if requests == 1 => &[
                        (-3, 99.0),
                        (-2, 100.5),
                        (-2, 100.0),
                        (-2, 100.0),
                        (-1, 104.0),
                        (0, 105.0),
                    ],
                    TickReply::WrongSecondPage
                    | TickReply::MalformedTime
                    | TickReply::InterruptedPage
                        if trades =>
                    {
                        &[(-1, 101.0), (0, 102.0), (0, 103.0)]
                    }
                    TickReply::WrongSecondPage
                    | TickReply::MalformedTime
                    | TickReply::FailedRefetch
                    | TickReply::InterruptedPage => &[(-1, 101.0), (0, 102.0)],
                    TickReply::SingleSecond => &[(0, 102.0)],
                    TickReply::OutOfOrder => &[(-2, 99.0), (0, 102.0), (-1, 103.0), (0, 104.0)],
                    TickReply::Complete => &[
                        (-4, 98.0),
                        (-2, 100.0),
                        (-1, 101.0),
                        (0, 102.0),
                        (0, 103.0),
                        (0, 104.0),
                        (1, 105.0),
                    ],
                };

                for &(offset, price) in ticks {
                    let mut tick = Vec::new();

                    if offset != i64::MAX || trades {
                        proto_varint_field(
                            &mut tick,
                            1,
                            boundary_second.saturating_add(offset) as u64,
                        );
                    }
                    proto_double_field(&mut tick, 3, price);
                    if trades {
                        proto_bytes_field(&mut tick, 4, b"5");
                        proto_bytes_field(&mut tick, 5, b"NASDAQ");
                    } else {
                        proto_double_field(&mut tick, 4, price + 0.01);
                        proto_bytes_field(&mut tick, 5, b"5");
                        proto_bytes_field(&mut tick, 6, b"6");
                    }
                    proto_bytes_field(&mut page, 2, &tick);
                }
            }
            let interrupted = requests == 1 && matches!(reply, TickReply::InterruptedPage);
            let rejected = requests == 1 && reply == TickReply::FailedRefetch;

            if !interrupted {
                proto_varint_field(&mut page, 3, 1);
            }
            // The wrong-kind reply is a completed midpoint frame rather than trades.
            let kind = if requests == 1 && reply == TickReply::WrongSecondPage {
                296
            } else if trades {
                298
            } else {
                297
            };

            if !rejected {
                socket.write_all(&proto_frame(kind, &page)).await.unwrap();
            }

            if interrupted || rejected {
                socket
                    .write_all(&error_frame(
                        request_id,
                        200,
                        "historical tick replay rejected",
                    ))
                    .await
                    .unwrap();
            }
            requests += 1;
        }
        requests
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TickHistory {
        Covered,
        ZeroSize,
        FractionalSize,
        SameSecond(usize),
        ContinuousFuture,
        RegularHours,
        RecentEnd,
        Limit,
        NoStart,
        NothingOlder,
    }

    // The data engine writes a response back to the catalog only when it is marked completed, so
    // each way a tick reply can fall short of its window must leave it a plain response
    #[rstest]
    #[case::quotes_covered(false, TickHistory::Covered, 2, true)]
    #[case::trades_covered(true, TickHistory::Covered, 2, true)]
    #[case::trades_zero_size(true, TickHistory::ZeroSize, 2, true)]
    #[case::trades_below_a_page(true, TickHistory::SameSecond(999), 999, true)]
    #[case::quotes_filled_second(false, TickHistory::SameSecond(1_000), 1_000, false)]
    #[case::trades_filled_second(true, TickHistory::SameSecond(1_000), 1_000, false)]
    #[case::quotes_fractional_size(false, TickHistory::FractionalSize, 2, false)]
    #[case::trades_fractional_size(true, TickHistory::FractionalSize, 2, true)]
    #[case::quotes_continuous_future(false, TickHistory::ContinuousFuture, 2, false)]
    #[case::trades_continuous_future(true, TickHistory::ContinuousFuture, 2, false)]
    #[case::quotes_regular_hours(false, TickHistory::RegularHours, 2, false)]
    #[case::trades_recent_end(true, TickHistory::RecentEnd, 2, false)]
    #[case::quotes_limit(false, TickHistory::Limit, 1, false)]
    #[case::trades_no_start(true, TickHistory::NoStart, 3, false)]
    #[case::trades_nothing_older(true, TickHistory::NothingOlder, 2, false)]
    fn test_historical_ticks_complete_only_when_the_window_is_proven(
        #[case] trades: bool,
        #[case] history: TickHistory,
        #[case] expected_rows: usize,
        #[case] completed: bool,
    ) {
        // The tick before the window shows that IB was paged back to its start
        let mut ticks = vec![(-1, "5"), (1, "5"), (2, "7")];
        match history {
            TickHistory::ZeroSize => ticks.push((3, "0")),
            TickHistory::FractionalSize => ticks.push((3, "0.5")),
            TickHistory::SameSecond(count) => {
                ticks = std::iter::once((-1, "5"))
                    .chain(std::iter::repeat_n((1, "5"), count))
                    .collect();
            }
            TickHistory::NothingOlder => {
                ticks.remove(0);
            }
            _ => {}
        }
        // A recent window ends 900 seconds ago, as far back as IB holds delayed history
        let boundary = if history == TickHistory::RecentEnd {
            jiff::Timestamp::from_second(jiff::Timestamp::now().as_second() - 910).unwrap()
        } else {
            "2026-11-20T15:00:00Z".parse().unwrap()
        };
        let start = (history != TickHistory::NoStart).then_some(boundary);
        let end = boundary + jiff::SignedDuration::from_secs(10);
        let limit = (history == TickHistory::Limit).then_some(NonZeroUsize::MIN);
        let security_type = if history == TickHistory::ContinuousFuture {
            SecurityType::ContinuousFuture
        } else {
            SecurityType::Stock
        };
        let boundary_second = boundary.as_second();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);

        let event = get_runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let mut socket = accept_fake_tws(&listener).await;

                while let Some(request) = read_ib_frame(&mut socket).await {
                    if frame_message_id(&request) != 296 {
                        continue;
                    }
                    let mut page = Vec::new();
                    proto_varint_field(&mut page, 1, proto_varint_value(&request[5..]) as u64);

                    // Any older page holds no ticks
                    for (offset, size) in std::mem::take(&mut ticks) {
                        let mut tick = Vec::new();
                        proto_varint_field(&mut tick, 1, (boundary_second + offset) as u64);
                        proto_double_field(&mut tick, 3, 101.0);
                        if trades {
                            proto_bytes_field(&mut tick, 4, size.as_bytes());
                            proto_bytes_field(&mut tick, 5, b"NASDAQ");
                        } else {
                            proto_double_field(&mut tick, 4, 101.01);
                            proto_bytes_field(&mut tick, 5, size.as_bytes());
                            proto_bytes_field(&mut tick, 6, b"6");
                        }
                        proto_bytes_field(&mut page, 2, &tick);
                    }
                    proto_varint_field(&mut page, 3, 1);
                    let kind = if trades { 298 } else { 297 };
                    socket.write_all(&proto_frame(kind, &page)).await.unwrap();
                }
            });
            let config = InteractiveBrokersDataClientConfig {
                port,
                client_id: 939,
                connection_timeout: 5,
                request_timeout: 5,
                max_reconnect_attempts: Some(0),
                use_regular_trading_hours: history == TickHistory::RegularHours,
                ..Default::default()
            };
            let instrument = equity_aapl();
            let instrument_id = instrument.id;
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone())
                    .unwrap(),
            );
            provider.insert_test_instrument(instrument.into(), 265_598, 1);
            provider.insert_test_contract(
                instrument_id,
                Contract {
                    contract_id: 265_598,
                    security_type: Some(security_type),
                    ..Default::default()
                },
            );
            let mut client =
                InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
            client.connect().await.unwrap();

            if trades {
                client
                    .request_trades(RequestTrades::new(
                        instrument_id,
                        start,
                        Some(end),
                        limit,
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                    ))
                    .unwrap();
            } else {
                client
                    .request_quotes(RequestQuotes::new(
                        instrument_id,
                        start,
                        Some(end),
                        limit,
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                    ))
                    .unwrap();
            }
            let event = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let event = receiver.recv().await.unwrap();
                    if matches!(
                        event,
                        DataEvent::Response(_)
                            | DataEvent::ResponseEnvelope(_)
                            | DataEvent::RequestFailed(_)
                    ) {
                        return event;
                    }
                }
            })
            .await
            .unwrap();
            client.disconnect().await.unwrap();
            server.await.unwrap();
            event
        });

        let (response, is_completed) = match event {
            DataEvent::ResponseEnvelope(envelope) => {
                (envelope.response().cloned().unwrap(), envelope.completed())
            }
            DataEvent::Response(response) => (response, false),
            event => panic!("expected a response, was {event:?}"),
        };
        let rows = match response {
            DataResponse::Quotes(response) if !trades => response.data.len(),
            DataResponse::Trades(response) if trades => response.data.len(),
            response => panic!("unexpected response: {response:?}"),
        };
        assert_eq!((rows, is_completed), (expected_rows, completed));
    }

    // Each way a bars reply can fall short of its window must leave it a plain response. The
    // rows are Unix seconds of bar opens, or the `yyyymmdd` dates of calendar bars
    #[rstest]
    #[case::minute(
        "1-MINUTE", "2026-11-20T15:00:00Z", "2026-11-20T15:02:00Z",
        &[1_795_186_740, 1_795_186_800, 1_795_186_860], (1_795_186_740, 1_795_186_860),
        SecurityType::Stock, false, 3, true, None
    )]
    #[case::rows_short_of_the_requested_window(
        "1-MINUTE", "2026-11-20T15:00:00Z", "2026-11-20T15:02:00Z",
        &[1_795_186_740, 1_795_186_800], (1_795_186_740, 1_795_186_920),
        SecurityType::Stock, false, 2, false, None
    )]
    #[case::continuous_future(
        "1-MINUTE", "2026-11-20T15:00:00Z", "2026-11-20T15:02:00Z",
        &[1_795_186_740, 1_795_186_800, 1_795_186_860], (1_795_186_740, 1_795_186_860),
        SecurityType::ContinuousFuture, false, 3, false, None
    )]
    #[case::regular_hours(
        "1-MINUTE", "2026-11-20T15:00:00Z", "2026-11-20T15:02:00Z",
        &[1_795_186_740, 1_795_186_800, 1_795_186_860], (1_795_186_740, 1_795_186_860),
        SecurityType::Stock, true, 3, false, None
    )]
    #[case::daily_to_saturday(
        "1-DAY", "2026-12-17T00:00:00Z", "2026-12-19T01:00:00Z",
        &[20_261_217, 20_261_218], (20_261_217, 20_261_218),
        SecurityType::Stock, false, 2, true, None
    )]
    // IB returns the whole session holding the end, which closes after it here
    #[case::daily_end_inside_session(
        "1-DAY", "2026-12-17T00:00:00Z", "2026-12-18T17:30:00Z",
        &[20_261_217, 20_261_218], (20_261_217, 20_261_218),
        SecurityType::Stock, false, 1, true, None
    )]
    // A session that starts on the previous UTC evening, as EUR.USD's does: IB returns the one
    // holding the end, dated the next day, and neither it nor the day of the end has closed
    #[case::daily_end_inside_evening_session(
        "1-DAY", "2026-12-16T00:00:00Z", "2026-12-17T22:30:00Z",
        &[20_261_216, 20_261_217, 20_261_218], (20_261_216, 20_261_218),
        SecurityType::Stock, false, 1, true, None
    )]
    #[case::daily_rows_short_of_the_end(
        "1-DAY", "2026-12-16T00:00:00Z", "2026-12-18T17:30:00Z",
        &[20_261_216], (20_261_216, 20_261_216),
        SecurityType::Stock, false, 1, false, None
    )]
    // The end is in Friday's extended session, so that week's bar is not complete
    #[case::weekly_to_friday(
        "1-WEEK", "2026-12-07T00:00:00Z", "2026-12-18T23:59:59Z",
        &[20_261_211, 20_261_218], (20_261_211, 20_261_218),
        SecurityType::Stock, false, 1, false, None
    )]
    // A US stock stays on New York time, and a session in London or Hong Kong ends before the
    // UTC date does
    #[case::weekly_to_friday_us(
        "1-WEEK", "2026-12-07T00:00:00Z", "2026-12-18T23:59:59Z",
        &[20_261_211, 20_261_218], (20_261_211, 20_261_218),
        SecurityType::Stock, false, 1, false, Some("US/Eastern")
    )]
    #[case::weekly_to_friday_lse(
        "1-WEEK", "2026-12-07T00:00:00Z", "2026-12-18T23:59:59Z",
        &[20_261_211, 20_261_218], (20_261_211, 20_261_218),
        SecurityType::Stock, false, 2, false, Some("GB-Eire")
    )]
    #[case::weekly_to_friday_sehk(
        "1-WEEK", "2026-12-07T00:00:00Z", "2026-12-18T23:59:59Z",
        &[20_261_211, 20_261_218], (20_261_211, 20_261_218),
        SecurityType::Stock, false, 2, false, Some("Hongkong")
    )]
    #[case::month_end_us(
        "1-MONTH", "2026-10-01T00:00:00Z", "2026-11-30T23:59:59Z",
        &[20_261_030, 20_261_130], (20_261_030, 20_261_130),
        SecurityType::Stock, false, 1, false, Some("US/Eastern")
    )]
    #[case::month_end_lse(
        "1-MONTH", "2026-10-01T00:00:00Z", "2026-11-30T23:59:59Z",
        &[20_261_030, 20_261_130], (20_261_030, 20_261_130),
        SecurityType::Stock, false, 2, false, Some("GB-Eire")
    )]
    #[case::daily_crypto(
        "1-DAY", "2026-12-17T00:00:00Z", "2026-12-19T01:00:00Z",
        &[20_261_217, 20_261_218], (20_261_217, 20_261_218),
        SecurityType::Crypto, false, 2, false, None
    )]
    #[case::monthly(
        "1-MONTH", "2026-10-01T00:00:00Z", "2026-10-31T01:00:00Z",
        &[20_261_030], (20_261_030, 20_261_030),
        SecurityType::Stock, false, 1, true, None
    )]
    // Where Monday 31 August is a holiday, as in London, August's bar is stamped Friday 28
    #[case::unfinished_month_before_a_holiday(
        "1-MONTH", "2026-07-01T00:00:00Z", "2026-08-29T01:00:00Z",
        &[20_260_731, 20_260_828], (20_260_731, 20_260_828),
        SecurityType::Stock, false, 1, false, None
    )]
    #[allow(clippy::too_many_arguments)]
    fn test_historical_bars_complete_only_when_the_window_is_proven(
        #[case] step: &str,
        #[case] start: &str,
        #[case] end: &str,
        #[case] opens: &[i64],
        #[case] markers: (i64, i64),
        #[case] security_type: SecurityType,
        #[case] use_regular_trading_hours: bool,
        #[case] expected_rows: usize,
        #[case] completed: bool,
        #[case] time_zone_id: Option<&str>,
    ) {
        let bar_type = BarType::from(format!("AAPL.XNAS-{step}-LAST-EXTERNAL").as_str());
        let start = start.parse::<jiff::Timestamp>().unwrap();
        let end = end.parse::<jiff::Timestamp>().unwrap();
        let rows: Vec<_> = opens.iter().map(|&open| (open, 230.5)).collect();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);

        let event = get_runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let mut socket = accept_fake_tws(&listener).await;

                while let Some(frame) = read_ib_frame(&mut socket).await {
                    if frame_message_id(&frame) != 220 {
                        continue;
                    }
                    let request_id = proto_varint_value(&frame[5..]);
                    let mut marker = Vec::new();
                    proto_varint_field(&mut marker, 1, request_id as u64);
                    proto_bytes_field(&mut marker, 2, markers.0.to_string().as_bytes());
                    proto_bytes_field(&mut marker, 3, markers.1.to_string().as_bytes());
                    let mut frames = historical_batch_frames(request_id, &rows);
                    frames[1] = proto_frame(308, &marker);

                    for frame in frames {
                        socket.write_all(&frame).await.unwrap();
                    }
                }
            });
            let config = InteractiveBrokersDataClientConfig {
                port,
                client_id: 940,
                connection_timeout: 5,
                request_timeout: 5,
                max_reconnect_attempts: Some(0),
                use_regular_trading_hours,
                ..Default::default()
            };
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone())
                    .unwrap(),
            );
            provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
            let contract = Contract {
                contract_id: 265_598,
                security_type: Some(security_type),
                ..Default::default()
            };
            provider.insert_test_contract(bar_type.instrument_id(), contract.clone());

            if let Some(time_zone_id) = time_zone_id {
                provider.insert_test_contract_details(
                    bar_type.instrument_id(),
                    ContractDetails {
                        contract,
                        time_zone_id: time_zone_id.to_string(),
                        ..Default::default()
                    },
                );
            }
            let mut client =
                InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
            client.connect().await.unwrap();

            client
                .request_bars(RequestBars::new(
                    bar_type,
                    Some(start),
                    Some(end),
                    None,
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
            let event = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let event = receiver.recv().await.unwrap();
                    if matches!(
                        event,
                        DataEvent::Response(_)
                            | DataEvent::ResponseEnvelope(_)
                            | DataEvent::RequestFailed(_)
                    ) {
                        return event;
                    }
                }
            })
            .await
            .unwrap();
            client.disconnect().await.unwrap();
            server.await.unwrap();
            event
        });

        let (response, is_completed) = match event {
            DataEvent::ResponseEnvelope(envelope) => {
                (envelope.response().cloned().unwrap(), envelope.completed())
            }
            DataEvent::Response(response) => (response, false),
            event => panic!("expected a response, was {event:?}"),
        };
        let DataResponse::Bars(response) = response else {
            panic!("expected bars, received {response:?}");
        };
        assert_eq!(
            (response.data.len(), is_completed),
            (expected_rows, completed)
        );
    }

    // Trades the instrument cannot represent are dropped with one warning for the request, and the
    // reply stays complete. A reply that is not written to the catalog logs why
    #[rstest]
    fn test_request_trades_warns_about_dropped_sizes_and_a_skipped_write_back() {
        use tokio::io::AsyncWriteExt;

        use crate::stubs::proto_double_field;

        log::set_logger(&WARNINGS).expect("no other test installs a logger");
        log::set_max_level(log::LevelFilter::Warn);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let listener = get_runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = get_runtime().spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;

            let mut pages = 0;

            while let Some(request) = read_ib_frame(&mut socket).await {
                if frame_message_id(&request) != 296 {
                    continue;
                }
                let mut page = Vec::new();
                proto_varint_field(&mut page, 1, proto_varint_value(&request[5..]) as u64);
                pages += 1;
                // One page for each request, whose first trade precedes the window; any older
                // page holds no ticks
                let ticks: &[(u64, &str)] = if pages <= 2 {
                    &[
                        (1_794_999_999, "1"),
                        (1_795_000_010, "0.295"),
                        (1_795_000_020, "7"),
                        (1_795_000_030, "1.5"),
                    ]
                } else {
                    &[]
                };

                for &(second, size) in ticks {
                    let mut tick = Vec::new();
                    proto_varint_field(&mut tick, 1, second);
                    proto_double_field(&mut tick, 3, 132.07);
                    proto_bytes_field(&mut tick, 4, size.as_bytes());
                    proto_bytes_field(&mut tick, 5, b"NASDAQ");
                    proto_bytes_field(&mut page, 2, &tick);
                }
                proto_varint_field(&mut page, 3, 1);
                socket.write_all(&proto_frame(298, &page)).await.unwrap();
            }
        });
        let config = InteractiveBrokersDataClientConfig {
            port,
            client_id: 921,
            connection_timeout: 5,
            max_reconnect_attempts: Some(0),
            use_regular_trading_hours: false,
            ..Default::default()
        };
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let equity = nautilus_model::instruments::stubs::equity_aapl();
        let instrument_id = equity.id;
        provider.insert_test_instrument(equity.into(), 265_598, 1);
        provider.insert_test_contract(instrument_id, Contract::stock("AAPL").build());
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        get_runtime().block_on(client.connect()).unwrap();

        let start = jiff::Timestamp::from_second(1_795_000_000).unwrap();
        let end = jiff::Timestamp::from_second(1_795_000_100).unwrap();
        let mut request = |start: Option<jiff::Timestamp>| {
            let request_id = UUID4::new();
            client
                .request_trades(RequestTrades::new(
                    instrument_id,
                    start,
                    Some(end),
                    None,
                    Some(*IB_CLIENT_ID),
                    request_id,
                    UnixNanos::default(),
                    Some(Params::new(IndexMap::from([(
                        "update_catalog".to_string(),
                        serde_json::json!(true),
                    )]))),
                ))
                .unwrap();
            let event = get_runtime().block_on(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let event = receiver.recv().await.unwrap();

                        if matches!(
                            event,
                            DataEvent::Response(_) | DataEvent::ResponseEnvelope(_)
                        ) {
                            return event;
                        }
                    }
                })
                .await
                .unwrap()
            });
            (request_id, event)
        };
        let (_, windowed) = request(Some(start));
        let (open_id, open) = request(None);
        get_runtime().block_on(client.disconnect()).unwrap();
        server.abort();

        let DataEvent::ResponseEnvelope(envelope) = windowed else {
            panic!("expected an envelope, received {windowed:?}");
        };
        let Some(DataResponse::Trades(response)) = envelope.response() else {
            panic!("expected trades, received {envelope:?}");
        };
        let sizes: Vec<_> = response.data.iter().map(|trade| trade.size).collect();
        assert!(envelope.completed());
        assert_eq!(sizes, vec![Quantity::from(7)]);
        assert!(matches!(open, DataEvent::Response(_)), "{open:?}");
        let skipped = format!(
            "Skipped 2 historical trade ticks for {instrument_id} with a size the instrument cannot represent"
        );
        assert_eq!(
            *WARNINGS.0.lock().unwrap(),
            vec![
                skipped.clone(),
                skipped,
                format!(
                    "Not writing the reply to request {open_id} to the catalog: the request gave no start"
                ),
            ]
        );
    }

    // The limit drops the first of three equal trades of one second, and the two it keeps have
    // the IDs they have without a limit
    #[rstest]
    fn test_request_trades_numbers_equal_trades_before_the_limit() {
        use tokio::io::AsyncWriteExt;

        use crate::stubs::proto_double_field;

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let listener = get_runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = get_runtime().spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;

            while let Some(request) = read_ib_frame(&mut socket).await {
                if frame_message_id(&request) != 296 {
                    continue;
                }
                let mut page = Vec::new();
                proto_varint_field(&mut page, 1, proto_varint_value(&request[5..]) as u64);

                for _ in 0..3 {
                    let mut tick = Vec::new();
                    proto_varint_field(&mut tick, 1, 1_795_000_010);
                    proto_double_field(&mut tick, 3, 132.07);
                    proto_bytes_field(&mut tick, 4, b"100");
                    proto_bytes_field(&mut tick, 5, b"NASDAQ");
                    proto_bytes_field(&mut page, 2, &tick);
                }
                proto_varint_field(&mut page, 3, 1);
                socket.write_all(&proto_frame(298, &page)).await.unwrap();
            }
        });
        let config = InteractiveBrokersDataClientConfig {
            port,
            client_id: 922,
            connection_timeout: 5,
            max_reconnect_attempts: Some(0),
            ..Default::default()
        };
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let equity = nautilus_model::instruments::stubs::equity_aapl();
        let instrument_id = equity.id;
        provider.insert_test_instrument(equity.into(), 265_598, 1);
        provider.insert_test_contract(instrument_id, Contract::stock("AAPL").build());
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        get_runtime().block_on(client.connect()).unwrap();

        client
            .request_trades(RequestTrades::new(
                instrument_id,
                Some(jiff::Timestamp::from_second(1_795_000_000).unwrap()),
                Some(jiff::Timestamp::from_second(1_795_000_100).unwrap()),
                NonZeroUsize::new(2),
                Some(*IB_CLIENT_ID),
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let response = get_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let DataEvent::Response(DataResponse::Trades(response)) =
                        receiver.recv().await.unwrap()
                    {
                        return response;
                    }
                }
            })
            .await
            .unwrap()
        });
        get_runtime().block_on(client.disconnect()).unwrap();
        server.abort();

        let trade_ids: Vec<_> = response
            .data
            .iter()
            .map(|trade| trade.trade_id.to_string())
            .collect();
        assert_eq!(
            trade_ids,
            ["1795000010-132.07-100-1", "1795000010-132.07-100-2"]
        );
    }

    // The data engine reports only that the client's request failed, so the client logs the
    // cause of each request it refuses
    #[rstest]
    #[case::bars(
        "bars",
        "Unknown IB `what_to_show`: IMPLIED_VOL: Matching variant not found"
    )]
    #[case::other_data(
        "OtherData",
        "Interactive Brokers serves no custom data of type OtherData"
    )]
    #[case::no_bar_type(
        "no-bar-type",
        "`InteractiveBrokersVolatilityBar` data requires `bar_type` metadata"
    )]
    #[case::price_series(
        "TRADES",
        "`InteractiveBrokersVolatilityBar` data requires `what_to_show` HISTORICAL_VOLATILITY or OPTION_IMPLIED_VOLATILITY, not TRADES"
    )]
    #[case::no_identifier(
        "no-identifier",
        "`InteractiveBrokersVolatilityBar` data requires the identifier `AAPL.XNAS-1-DAY-LAST-EXTERNAL-HISTORICAL_VOLATILITY`, which keys catalogs by bar type and series"
    )]
    #[case::wrong_identifier(
        "wrong-identifier",
        "`InteractiveBrokersVolatilityBar` data requires the identifier `AAPL.XNAS-1-DAY-LAST-EXTERNAL-HISTORICAL_VOLATILITY`, which keys catalogs by bar type and series"
    )]
    #[case::quotes("quotes", "IB client not connected. Call connect() first")]
    #[case::trades("trades", "Instrument AAPL.XNAS not found in provider")]
    #[case::instrument("instrument", "IB client not connected. Call connect() first")]
    fn test_refused_request_logs_its_cause(#[case] request: &str, #[case] cause: &str) {
        log::set_logger(&WARNINGS).expect("no other test installs a logger");
        log::set_max_level(log::LevelFilter::Warn);
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let provider = Arc::new(default_provider());
        let client = InteractiveBrokersDataClient::new(
            *IB_CLIENT_ID,
            InteractiveBrokersDataClientConfig::default(),
            provider,
        )
        .unwrap();
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let bar_type = "AAPL.XNAS-1-DAY-LAST-EXTERNAL";
        let request_id = UUID4::new();
        let data_with = |type_name: &str, metadata: serde_json::Value, identifier: Option<&str>| {
            RequestCustomData::new(
                *IB_CLIENT_ID,
                DataType::new(
                    type_name,
                    Some(serde_json::from_value(metadata).unwrap()),
                    identifier.map(str::to_string),
                ),
                None,
                None,
                None,
                request_id,
                UnixNanos::default(),
                None,
            )
        };
        let data =
            |type_name: &str, metadata: serde_json::Value| data_with(type_name, metadata, None);
        let volatility = "InteractiveBrokersVolatilityBar";

        let (kind, result) = match request {
            "bars" => (
                "bars",
                client.request_bars(RequestBars::new(
                    BarType::from(bar_type),
                    None,
                    None,
                    None,
                    None,
                    request_id,
                    UnixNanos::default(),
                    Some(
                        serde_json::from_value(serde_json::json!({"what_to_show": "IMPLIED_VOL"}))
                            .unwrap(),
                    ),
                )),
            ),
            "OtherData" => (
                "custom data",
                client.request_data(data(
                    "OtherData",
                    serde_json::json!({"bar_type": bar_type, "what_to_show": "HISTORICAL_VOLATILITY"}),
                )),
            ),
            "no-bar-type" => (
                "custom data",
                client.request_data(data(
                    volatility,
                    serde_json::json!({"what_to_show": "HISTORICAL_VOLATILITY"}),
                )),
            ),
            "no-identifier" => (
                "custom data",
                client.request_data(data(
                    volatility,
                    serde_json::json!({"bar_type": bar_type, "what_to_show": "historical_volatility"}),
                )),
            ),
            "wrong-identifier" => (
                "custom data",
                client.request_data(data_with(
                    volatility,
                    serde_json::json!({"bar_type": bar_type, "what_to_show": "historical_volatility"}),
                    Some("AAPL.XNAS-1-DAY-LAST-EXTERNAL-OPTION_IMPLIED_VOLATILITY"),
                )),
            ),
            "TRADES" => (
                "custom data",
                client.request_data(data(
                    volatility,
                    serde_json::json!({"bar_type": bar_type, "what_to_show": "TRADES"}),
                )),
            ),
            "quotes" => (
                "quotes",
                client.request_quotes(RequestQuotes::new(
                    instrument_id,
                    None,
                    None,
                    None,
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                )),
            ),
            "trades" => (
                "trades",
                client.request_trades(RequestTrades::new(
                    instrument_id,
                    None,
                    None,
                    None,
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                )),
            ),
            _ => (
                "instrument",
                client.request_instrument(RequestInstrument::new(
                    instrument_id,
                    None,
                    None,
                    Some(*IB_CLIENT_ID),
                    request_id,
                    UnixNanos::default(),
                    None,
                )),
            ),
        };

        assert_eq!(format!("{:#}", result.unwrap_err()), cause);
        assert_eq!(
            *WARNINGS.0.lock().unwrap(),
            vec![format!("IB {kind} request {request_id} failed: {cause}")]
        );
    }

    #[rstest]
    fn test_unanswered_bars_subscription_warns_once_after_request_timeout() {
        log::set_logger(&WARNINGS).expect("no other test installs a logger");
        log::set_max_level(log::LevelFilter::Warn);
        let (mut client, _receiver, server) = connect_to_silent_venue();
        let bar_type = BarType::from("EUR/USD.IDEALPRO-1-MINUTE-MID-EXTERNAL");
        let cmd = SubscribeBars::new(
            bar_type,
            Some(*IB_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        client.subscribe_bars(cmd).unwrap();
        get_runtime().block_on(async { tokio::time::sleep(Duration::from_millis(3_500)).await });
        get_runtime().block_on(client.disconnect()).unwrap();
        server.abort();

        let stalled: Vec<_> = WARNINGS
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|message| message.contains(&bar_type.to_string()))
            .cloned()
            .collect();
        assert_eq!(
            stalled,
            vec![format!(
                "IB has sent no bars for the {bar_type} subscription within 1s of the request; TWS may hold the request until its historical data farm is back"
            )]
        );
    }
    const BAR_TYPE: &str = "AAPL.NASDAQ-1-MINUTE-LAST-EXTERNAL";

    #[rstest]
    fn test_contract_spec_failures() {
        let spec = serde_json::json!({"symbol": "AAPL"});
        let loaded = |failures: &[&str]| ContractSpecLoad {
            instrument_ids: vec![InstrumentId::from("AAPL.NASDAQ")],
            failures: failures.iter().map(ToString::to_string).collect(),
        };

        assert!(contract_spec_failures(&spec, &Ok(loaded(&[]))).is_empty());
        assert_eq!(
            contract_spec_failures(
                &spec,
                &Ok(loaded(&["Failed to fetch option contract details for expiry 20261218"]))
            ),
            vec![
                r#"IB contract spec {"symbol":"AAPL"}: Failed to fetch option contract details for expiry 20261218"#
                    .to_string()
            ]
        );
        assert_eq!(
            contract_spec_failures(&spec, &Ok(ContractSpecLoad::default())),
            vec![r#"IB contract spec {"symbol":"AAPL"} loaded no instrument"#.to_string()]
        );
        assert_eq!(
            contract_spec_failures(&spec, &Err(anyhow::anyhow!("no contract details"))),
            vec![
                r#"Failed to load IB contract spec {"symbol":"AAPL"}: no contract details"#
                    .to_string()
            ]
        );
    }

    #[rstest]
    #[case::bool_true(Some(serde_json::json!({ "flag": true })), Some(true))]
    #[case::bool_false(Some(serde_json::json!({ "flag": false })), Some(false))]
    #[case::string_true(Some(serde_json::json!({ "flag": "True" })), Some(true))]
    #[case::string_false(Some(serde_json::json!({ "flag": "false" })), Some(false))]
    #[case::number(Some(serde_json::json!({ "flag": 1 })), None)]
    #[case::other_key(Some(serde_json::json!({ "other": true })), None)]
    #[case::absent(None, None)]
    fn test_bool_param(#[case] params: Option<serde_json::Value>, #[case] expected: Option<bool>) {
        let params = params.map(|value| serde_json::from_value::<Params>(value).unwrap());

        assert_eq!(bool_param(params.as_ref(), "flag"), expected);
    }

    #[rstest]
    #[case::bool_true(Some(serde_json::json!(true)), true)]
    #[case::bool_false(Some(serde_json::json!(false)), false)]
    #[case::string_true(Some(serde_json::json!("true")), true)]
    #[case::string_one(Some(serde_json::json!("1")), true)]
    #[case::string_false(Some(serde_json::json!("false")), false)]
    #[case::number(Some(serde_json::json!(1)), false)]
    #[case::absent(None, false)]
    fn test_force_instrument_update_param(
        #[case] value: Option<serde_json::Value>,
        #[case] expected: bool,
    ) {
        let params: Option<Params> = value.map(|value| {
            serde_json::from_value(serde_json::json!({ "force_instrument_update": value })).unwrap()
        });

        assert_eq!(force_instrument_update_param(params.as_ref()), expected);
    }

    #[rstest]
    #[case::not_forced("AAPL.NASDAQ", false, &[], HistoryCoverage::Complete)]
    #[case::forced_and_supplied("AAPL.NASDAQ", true, &["AAPL.NASDAQ"], HistoryCoverage::Complete)]
    #[case::forced_without_definition("AAPL.NASDAQ", true, &[],
        HistoryCoverage::Failed("Forced refresh did not load AAPL.NASDAQ from TWS".into()))]
    #[case::forced_with_another_definition("AAPL.NASDAQ", true, &["MSFT.NASDAQ"],
        HistoryCoverage::Failed("Forced refresh did not load AAPL.NASDAQ from TWS".into()))]
    #[case::rebuilt_spread("(1)AAPL___((2))MSFT.NASDAQ", true, &["(1)AAPL___((2))MSFT.NASDAQ"], HistoryCoverage::Unverified(UNVERIFIED_SPREAD))]
    #[case::held_spread("(1)AAPL___((2))MSFT.NASDAQ", false, &[], HistoryCoverage::Unverified(UNVERIFIED_SPREAD))]
    fn test_instrument_coverage(
        #[case] requested: &str,
        #[case] force_update: bool,
        #[case] loaded: &[&str],
        #[case] expected: HistoryCoverage,
    ) {
        let loaded: Vec<InstrumentId> = loaded.iter().map(|id| InstrumentId::from(*id)).collect();

        assert_eq!(
            instrument_coverage(InstrumentId::from(requested), force_update, &loaded),
            expected
        );
    }

    #[rstest]
    #[case::no_contracts(false, 0, &[], HistoryCoverage::Unverified(UNVERIFIED_NO_CONTRACTS))]
    #[case::forced_refresh_without_contracts(true, 0, &[], HistoryCoverage::Unverified(UNVERIFIED_NO_CONTRACTS))]
    #[case::invalid_selector(
        false,
        0,
        &["invalid selector"],
        HistoryCoverage::Failed("invalid selector".to_string())
    )]
    #[case::complete(false, 1, &[], HistoryCoverage::Complete)]
    #[case::forced_refresh(true, 1, &[], HistoryCoverage::Unverified(UNVERIFIED_FORCED_REFRESH))]
    #[case::failed(
        false,
        1,
        &["spec failed"],
        HistoryCoverage::Failed("spec failed".to_string())
    )]
    #[case::forced_refresh_failed(
        true,
        1,
        &["spec failed"],
        HistoryCoverage::Failed("spec failed".to_string())
    )]
    fn test_instruments_coverage(
        #[case] force_update: bool,
        #[case] contract_count: usize,
        #[case] failures: &[&str],
        #[case] expected: HistoryCoverage,
    ) {
        let failures: Vec<String> = failures.iter().map(ToString::to_string).collect();

        assert_eq!(
            instruments_coverage(force_update, contract_count, &failures),
            expected
        );
    }

    #[rstest]
    fn test_instrument_batch_write_back_checks_every_returned_definition() {
        use nautilus_model::instruments::stubs::{equity_aapl, usdjpy_idealpro};

        let mut equity = equity_aapl();
        equity.ts_init = UnixNanos::new(100);
        let mut fx = usdjpy_idealpro();
        fx.ts_init = UnixNanos::new(101);
        let rows = [equity.into(), fx.into()];
        let end = Some(jiff::Timestamp::from_nanosecond(100).unwrap());

        assert_eq!(
            instrument_window_coverage(HistoryCoverage::Complete, &rows, None, end),
            HistoryCoverage::Unverified(
                "IB returns current definitions, which are outside the window"
            ),
        );
        let failure = HistoryCoverage::Failed("contract fetch failed".into());
        assert_eq!(
            instrument_window_coverage(failure.clone(), &rows, None, end),
            failure
        );
    }

    #[rstest]
    #[case::before_start(99, None)]
    #[case::at_start(
        100,
        Some("Failed to parse IB trade tick for AAPL.NASDAQ: invalid size")
    )]
    #[case::at_end(
        200,
        Some("Failed to parse IB trade tick for AAPL.NASDAQ: invalid size")
    )]
    #[case::after_end(201, None)]
    fn test_tick_parse_failure_respects_window(
        #[case] ts_event: u64,
        #[case] expected: Option<&str>,
    ) {
        let failure = tick_parse_failure(
            "trade",
            InstrumentId::from("AAPL.NASDAQ"),
            &anyhow::anyhow!("invalid size"),
            UnixNanos::new(ts_event),
            (Some(UnixNanos::new(100)), Some(UnixNanos::new(200))),
        );

        assert_eq!(failure.as_deref(), expected);
    }

    /// An IB download of `bars` bars, ended with `HistoricalDataEnd` over `[start, end]`
    /// seconds, or cut before it when both are zero.
    fn ib_download(start: i64, end: i64, bars: i64) -> BarPage {
        let at = |second: i64| time::OffsetDateTime::from_unix_timestamp(second).unwrap();
        BarPage {
            end: if start == 0 && end == 0 {
                Err(ibapi::Error::UnexpectedEndOfStream)
            } else {
                Ok((at(start), at(end)))
            },
            bars: (1..=bars)
                .map(|i| ibapi::market_data::historical::Bar {
                    date: ibapi::market_data::historical::BarTimestamp::DateTime(at(60 * i)),
                    open: 1.0,
                    high: 1.0,
                    low: 1.0,
                    close: 1.0,
                    volume: Some(1.0),
                    wap: Some(1.0),
                    count: Some(1),
                })
                .collect(),
        }
    }

    /// Runs [`fetch_bar_window`] over one request per download, converting the IB bars in turn
    /// and failing the conversions numbered in `bad_bars`.
    fn run_bar_window(
        downloads: Vec<Result<BarPage, ibapi::Error>>,
        bad_bars: &[u64],
    ) -> (Vec<Bar>, HistoryCoverage) {
        let bar_type = BarType::from(BAR_TYPE);
        let requests = vec![BarRequest::Ending(None, IBDuration::days(1)); downloads.len()];
        let mut downloads = downloads.into_iter();
        let mut converted = 0_u64;

        get_runtime().block_on(fetch_bar_window(
            bar_type,
            requests,
            |_| {
                let download = downloads.next().expect("one download per request");
                async move {
                    download.unwrap_or_else(|e| BarPage {
                        bars: Vec::new(),
                        end: Err(e),
                    })
                }
            },
            |_| {
                converted += 1;
                if bad_bars.contains(&converted) {
                    anyhow::bail!("bad bar {converted}");
                }
                Ok(Some(Bar::new(
                    bar_type,
                    Price::from("1.00"),
                    Price::from("1.00"),
                    Price::from("1.00"),
                    Price::from("1.00"),
                    Quantity::from(1),
                    UnixNanos::from(converted),
                    UnixNanos::from(converted),
                )))
            },
        ))
    }

    fn ib_bar_notice(code: i32, message: &str) -> ibapi::Error {
        ibapi::Error::Notice(ibapi::notices::Notice {
            request_id: Some(1),
            code,
            message: message.into(),
            error_time: None,
            advanced_order_reject_json: None,
        })
    }

    #[rstest]
    fn test_fetch_bar_window_finished_downloads() {
        let (bars, coverage) = run_bar_window(
            vec![Ok(ib_download(60, 120, 2)), Ok(ib_download(0, 60, 1))],
            &[],
        );

        assert_eq!(bars.len(), 3);
        assert_eq!(coverage, HistoryCoverage::Complete);
    }

    #[rstest]
    fn test_fetch_bar_window_keeps_bars_when_a_later_request_fails() {
        let (bars, coverage) = run_bar_window(
            vec![
                Ok(ib_download(60, 120, 2)),
                Err(ibapi::Error::UnexpectedEndOfStream),
                Ok(ib_download(0, 60, 1)),
            ],
            &[],
        );

        assert_eq!(bars.len(), 2);
        assert_eq!(
            coverage,
            HistoryCoverage::Failed(format!(
                "Historical data request failed for {BAR_TYPE} over {:?}: unexpected end of stream",
                BarRequest::Ending(None, IBDuration::days(1))
            ))
        );
    }

    #[rstest]
    fn test_fetch_bar_window_explicitly_empty_window() {
        let (bars, coverage) = run_bar_window(
            vec![Err(ib_bar_notice(162, "HMDS query returned no data"))],
            &[],
        );
        assert!(bars.is_empty());
        assert_eq!(
            bar_coverage(Some(between_range()), None, true, true, coverage),
            HistoryCoverage::Unverified(UNVERIFIED_EMPTY_PAGE)
        );
    }

    #[rstest]
    #[case::empty_page(
        162,
        "Historical Market Data Service error message:HMDS query returned no data: AAPL@SMART Trades",
        true
    )]
    #[case::pacing(
        162,
        "Historical Market Data Service error message:Historical data request pacing violation",
        false
    )]
    #[case::permissions(162, "No market data permissions", false)]
    #[case::other_code(200, "HMDS query returned no data", false)]
    fn test_fetch_bar_window_hmds_notice(
        #[case] code: i32,
        #[case] message: &str,
        #[case] empty_page: bool,
    ) {
        let (bars, coverage) = run_bar_window(
            vec![
                Ok(ib_download(180, 240, 1)),
                Err(ib_bar_notice(code, message)),
                Ok(ib_download(60, 120, 2)),
            ],
            &[],
        );
        let coverage = bar_coverage(Some(between_range()), None, true, true, coverage);

        if empty_page {
            assert_eq!(bars.len(), 3);
            assert_eq!(coverage, HistoryCoverage::Unverified(UNVERIFIED_EMPTY_PAGE));
        } else {
            assert_eq!(bars.len(), 1);
            assert!(
                matches!(coverage, HistoryCoverage::Failed(reason) if reason.contains(message))
            );
        }
    }

    #[rstest]
    fn test_fetch_bar_window_fails_a_download_without_historical_data_end() {
        let (bars, coverage) = run_bar_window(
            vec![Ok(ib_download(0, 0, 2)), Ok(ib_download(0, 60, 1))],
            &[],
        );

        assert_eq!(bars.len(), 2);
        assert_eq!(
            coverage,
            HistoryCoverage::Failed(format!(
                "Historical data download for {BAR_TYPE} over {:?} ended before IB sent HistoricalDataEnd: unexpected end of stream",
                BarRequest::Ending(None, IBDuration::days(1))
            ))
        );
    }

    #[rstest]
    #[case::starts_late("2026-09-24T12:20:00Z", &["2026-09-24T12:35:01Z"])]
    #[case::first_page_starts_late(
        "2026-09-24T11:59:59Z",
        &["2026-09-24T12:35:01Z", "2026-09-24T12:05:01Z", "2026-09-24T12:15:01Z"],
    )]
    #[case::second_page_ends_early(
        "2026-09-24T12:00:03Z",
        &["2026-09-24T12:35:01Z", "2026-09-24T12:05:01Z", "2026-09-24T12:15:01Z"],
    )]
    #[tokio::test]
    async fn test_short_bar_page_keeps_paging_with_unverified_coverage(
        #[case] start: &str,
        #[case] expected_closes: &[&str],
    ) {
        let bar_type = BarType::from("AAPL.NASDAQ-1-SECOND-LAST-EXTERNAL");
        let range = BarRequestRange::Between(
            start.parse().unwrap(),
            Some("2026-09-24T12:40:00Z".parse().unwrap()),
        );
        let requests = range.requests(&bar_type.spec(), false);
        let mut exchanges: Vec<IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/historical_bar_responses.json"
        ))
        .unwrap();
        exchanges.truncate(1 + requests.len()); // Start API, then the requested pages
        let (bars, coverage) = with_ib_replay(exchanges, async |ib| {
            let contract = Contract::stock("AAPL").build();
            let size = bar_type_to_ib_bar_size(&bar_type).unwrap();
            fetch_bar_window(
                bar_type,
                requests,
                |request| {
                    request.download(
                        &ib,
                        || ib.historical_data(&contract, size),
                        Duration::from_secs(5),
                    )
                },
                |bar| {
                    crate::data::convert::ib_bar_to_nautilus_bar(
                        bar,
                        bar_type,
                        IbPriceConverter::new(2),
                        0,
                    )
                    .map(Some)
                },
            )
            .await
        })
        .await;

        let closes: Vec<_> = bars
            .iter()
            .map(|bar| jiff::Timestamp::from(bar.ts_event))
            .collect();
        let expected: Vec<_> = expected_closes
            .iter()
            .map(|s| s.parse::<jiff::Timestamp>().unwrap())
            .collect();
        assert_eq!(closes, expected);
        let coverage = bar_coverage(Some(range), None, true, true, coverage);
        assert_eq!(
            coverage,
            HistoryCoverage::Unverified(UNVERIFIED_SHORT_BOUNDS)
        );
    }

    // MES one-minute TRADES bars for 300 S ending 2026-12-18 19:45:00 UTC, captured from paper TWS
    // 10.54 (server 228) with formatDate=2: open time, OHLC, volume, WAP, and count of each bar
    const MES_MINUTE_BARS: [(i64, [f64; 4], &str, &str, u64); 5] = [
        (
            1_797_622_800,
            [7361.25, 7364.25, 7361.25, 7364.0],
            "1193",
            "7363.125",
            432,
        ),
        (
            1_797_622_860,
            [7364.25, 7365.25, 7361.75, 7362.0],
            "1206",
            "7363.725",
            453,
        ),
        (
            1_797_622_920,
            [7362.0, 7363.0, 7361.75, 7362.75],
            "654",
            "7362.325",
            223,
        ),
        (
            1_797_622_980,
            [7363.0, 7365.25, 7362.75, 7365.0],
            "775",
            "7363.975",
            274,
        ),
        (
            1_797_623_040,
            [7364.75, 7367.0, 7364.25, 7366.25],
            "1440",
            "7365.675",
            441,
        ),
    ];

    #[rstest]
    #[case::aapl_daily("DAY", "2026-11-25", "2026-12-24", "2026-11-25", "2026-12-24", true)]
    #[case::aapl_weekly("WEEK", "2026-10-02", "2026-12-24", "2026-10-02", "2026-12-24", true)]
    #[case::aapl_monthly("MONTH", "2025-12-31", "2026-12-24", "2025-12-31", "2026-12-24", true)]
    #[case::daily("DAY", "2026-12-17", "2026-12-18", "2026-12-17", "2026-12-18", true)]
    #[case::daily_short("DAY", "2026-12-17", "2026-12-18", "2026-12-17", "2026-12-19", false)]
    #[case::daily_missing_first(
        "DAY",
        "2026-12-18",
        "2026-12-19",
        "2026-12-17",
        "2026-12-19",
        false
    )]
    #[case::weekly_missing_first(
        "WEEK",
        "2026-12-11",
        "2026-12-18",
        "2026-12-04",
        "2026-12-20",
        false
    )]
    #[case::weekly_period_start(
        "WEEK",
        "2026-12-11",
        "2026-12-18",
        "2026-12-07",
        "2026-12-20",
        true
    )]
    #[case::monthly_missing_first(
        "MONTH",
        "2026-10-30",
        "2026-11-30",
        "2026-09-30",
        "2026-11-30",
        false
    )]
    #[case::monthly_period_start(
        "MONTH",
        "2026-10-30",
        "2026-11-30",
        "2026-10-01",
        "2026-11-30",
        true
    )]
    #[case::weekly("WEEK", "2026-12-11", "2026-12-18", "2026-12-11", "2026-12-20", true)]
    #[case::weekly_short("WEEK", "2026-12-11", "2026-12-18", "2026-12-11", "2026-12-25", false)]
    #[case::monthly("MONTH", "2026-10-30", "2026-11-30", "2026-10-30", "2026-11-30", true)]
    #[case::monthly_short("MONTH", "2026-10-30", "2026-11-30", "2026-10-30", "2026-12-31", false)]
    #[tokio::test]
    async fn test_calendar_bar_marker_coverage(
        #[case] unit: &str,
        #[case] first: &str,
        #[case] last: &str,
        #[case] requested_first: &str,
        #[case] requested_last: &str,
        #[case] complete: bool,
        #[values(false, true)] legacy: bool,
    ) {
        let bar_type = BarType::from(format!("AAPL.NASDAQ-1-{unit}-LAST-EXTERNAL").as_str());
        let at = |date: &str| {
            format!("{date}T00:00:00Z")
                .parse::<jiff::Timestamp>()
                .unwrap()
        };
        let marker = |date: jiff::Timestamp| {
            time::OffsetDateTime::from_unix_timestamp(date.as_second()).unwrap()
        };
        let range = BarRequestRange::Between(
            at(requested_first),
            Some(at(requested_last) + jiff::SignedDuration::from_secs(86_399)),
        );
        let requests = range.requests(&bar_type.spec(), false);
        let [BarRequest::Between(from, to)] = requests.as_slice() else {
            panic!("expected one request");
        };
        let mut page = ib_download(1, 2, 2);
        page.bars[0].date = BarTimestamp::Date(marker(at(first)).date());
        page.bars[1].date = BarTimestamp::Date(marker(at(last)).date());
        page.end = Ok(if legacy {
            (
                marker(if !complete && first > requested_first {
                    at(first)
                } else {
                    *from
                }),
                marker(
                    if !complete && last < requested_last && first == requested_first {
                        at(last)
                    } else {
                        *to
                    },
                ),
            )
        } else {
            (marker(at(first)), marker(at(last)))
        });
        let (bars, coverage) = fetch_bar_window(
            bar_type,
            requests,
            |_| {
                std::future::ready(BarPage {
                    bars: page.bars.clone(),
                    end: Ok(*page.end.as_ref().unwrap()),
                })
            },
            |bar| {
                crate::data::convert::ib_bar_to_nautilus_bar(
                    bar,
                    bar_type,
                    IbPriceConverter::new(2),
                    0,
                )
                .map(Some)
            },
        )
        .await;
        assert_eq!(bars.len(), 2);
        assert_eq!(
            coverage,
            if complete {
                HistoryCoverage::Complete
            } else {
                HistoryCoverage::Unverified(UNVERIFIED_SHORT_BOUNDS)
            }
        );
    }

    #[rstest]
    #[case::last_bar_open(5, "1797622800", "1797623040", HistoryCoverage::Complete)]
    #[case::requested_end(
        5,
        "20261218 13:40:00 US/Central",
        "20261218 13:45:00 US/Central",
        HistoryCoverage::Complete
    )]
    #[case::short_last_bar_open(
        3,
        "1797622800",
        "1797622920",
        HistoryCoverage::Unverified(UNVERIFIED_SHORT_BOUNDS)
    )]
    #[case::short_requested_end(
        3,
        "20261218 13:40:00 US/Central",
        "20261218 13:44:00 US/Central",
        HistoryCoverage::Unverified(UNVERIFIED_SHORT_BOUNDS)
    )]
    #[case::single_bar(
        1,
        "1797622800",
        "1797622800",
        HistoryCoverage::Unverified(UNVERIFIED_SHORT_BOUNDS)
    )]
    #[case::short_rows_under_requested_window(
        3,
        "20261218 13:40:00 US/Central",
        "20261218 13:45:00 US/Central",
        HistoryCoverage::Unverified(UNVERIFIED_SHORT_BOUNDS)
    )]
    #[tokio::test]
    async fn test_bar_page_end_marker_coverage(
        #[case] rows: usize,
        #[case] start_marker: &str,
        #[case] end_marker: &str,
        #[case] expected: HistoryCoverage,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (start_marker, end_marker) = (start_marker.to_owned(), end_marker.to_owned());

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 220);
            for wire in [&b"20261218 19:45:00 UTC"[..], b"300 S", b"1 min"] {
                assert!(request.windows(wire.len()).any(|bytes| bytes == wire));
            }
            let request_id = proto_varint_value(&request[5..]) as u64;
            let mut batch = Vec::new();
            proto_varint_field(&mut batch, 1, request_id);

            for (open, prices, volume, wap, count) in &MES_MINUTE_BARS[..rows] {
                let mut bar = Vec::new();
                proto_bytes_field(&mut bar, 1, open.to_string().as_bytes());
                for (field, price) in (2..).zip(prices) {
                    proto_double_field(&mut bar, field, *price);
                }
                proto_bytes_field(&mut bar, 6, volume.as_bytes());
                proto_bytes_field(&mut bar, 7, wap.as_bytes());
                proto_varint_field(&mut bar, 8, *count);
                proto_bytes_field(&mut batch, 2, &bar);
            }
            let mut end = Vec::new();
            proto_varint_field(&mut end, 1, request_id);
            proto_bytes_field(&mut end, 2, start_marker.as_bytes());
            proto_bytes_field(&mut end, 3, end_marker.as_bytes());
            socket.write_all(&proto_frame(217, &batch)).await.unwrap();
            socket.write_all(&proto_frame(308, &end)).await.unwrap();
            assert_eq!(read_ib_frame(&mut socket).await, None);
        });
        let client = ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap();
        let bar_type = BarType::from("MESH7.CME-1-MINUTE-LAST-EXTERNAL");
        let range = BarRequestRange::Between(
            "2026-12-18T19:41:00Z".parse().unwrap(),
            Some("2026-12-18T19:45:00Z".parse().unwrap()),
        );
        let requests = range.requests(&bar_type.spec(), false);
        assert_eq!(
            requests,
            [BarRequest::Between(
                "2026-12-18T19:40:00Z".parse().unwrap(),
                "2026-12-18T19:45:00Z".parse().unwrap(),
            )]
        );
        let contract = Contract::futures("MES")
            .on_exchange("CME")
            .in_currency("USD")
            .any_month()
            .build();
        let size = bar_type_to_ib_bar_size(&bar_type).unwrap();

        let (bars, coverage) = fetch_bar_window(
            bar_type,
            requests,
            |request| {
                request.download(
                    &client,
                    || client.historical_data(&contract, size),
                    Duration::from_secs(5),
                )
            },
            |bar| {
                crate::data::convert::ib_bar_to_nautilus_bar(
                    bar,
                    bar_type,
                    IbPriceConverter::new(2),
                    0,
                )
                .map(Some)
            },
        )
        .await;
        client.disconnect().await;
        server.await.unwrap();

        let actual: Vec<_> = bars
            .iter()
            .map(|bar| {
                (
                    bar.ts_event.as_u64() / 1_000_000_000,
                    [bar.open, bar.high, bar.low, bar.close].map(|price| price.as_f64()),
                    bar.volume,
                )
            })
            .collect();
        let expected_rows: Vec<_> = MES_MINUTE_BARS[..rows]
            .iter()
            .map(|(open, prices, volume, _, _)| {
                ((open + 60) as u64, *prices, Quantity::from(*volume))
            })
            .collect();
        assert_eq!(actual, expected_rows);
        assert_eq!(
            bar_coverage(Some(range), None, true, true, coverage),
            expected
        );
    }

    #[rstest]
    #[case::missing_timestamp(0, 1.0, "timestamp")]
    #[case::pre_epoch_timestamp(-1, 1.0, "timestamp")]
    #[case::timestamp_overflow(18_446_744_074, 1.0, "timestamp")]
    #[case::volume_overflow(120, f64::MAX, "volume")]
    #[case::invalid_negative_volume(120, -2.0, "volume")]
    fn test_fetch_bar_window_retains_usable_bars_after_invalid_row(
        #[case] seconds: i64,
        #[case] volume: f64,
        #[case] field: &str,
    ) {
        let at = |second: i64| jiff::Timestamp::from_second(second).unwrap();
        let range = BarRequestRange::Between(at(120), Some(at(240)));
        let bar_type = BarType::from(BAR_TYPE);
        let mut download = ib_download(60, 240, 3);
        download.bars[1].date = time::OffsetDateTime::from_unix_timestamp(seconds)
            .unwrap()
            .into();
        download.bars[1].volume = Some(volume);

        let mut downloads = std::iter::once(download);
        let (bars, coverage) = get_runtime().block_on(fetch_bar_window(
            bar_type,
            range.requests(&bar_type.spec(), false),
            |_| std::future::ready(downloads.next().unwrap()),
            |bar| {
                crate::data::convert::ib_bar_to_nautilus_bar(
                    bar,
                    bar_type,
                    IbPriceConverter::new(2),
                    0,
                )
                .map(Some)
            },
        ));

        let closes: Vec<_> = bars.iter().map(|bar| bar.ts_event.as_u64()).collect();
        assert_eq!(closes, [120_000_000_000, 240_000_000_000]);
        assert!(matches!(
            bar_coverage(Some(range), None, true, true, coverage),
            HistoryCoverage::Failed(reason) if reason.contains(field)
        ));
    }

    #[rstest]
    #[case::exact_bounds(120, 240)]
    #[case::wider_bounds(60, 300)]
    fn test_fetch_bar_window_drops_bars_outside_a_between_request(
        #[case] start: i64,
        #[case] end: i64,
    ) {
        let bar_type = BarType::from(BAR_TYPE);
        let at = |second: i64| jiff::Timestamp::from_second(second).unwrap();
        let mut converted = 0_u64;

        let (bars, coverage) = get_runtime().block_on(fetch_bar_window(
            bar_type,
            vec![BarRequest::Between(at(120), at(240))],
            |_| async { ib_download(start, end, 4) },
            |ib_bar| {
                converted += 1;
                Ok(Some(Bar::new(
                    bar_type,
                    Price::from("1.00"),
                    Price::from("1.00"),
                    Price::from("1.00"),
                    Price::from("1.00"),
                    Quantity::from(1),
                    ib_bar_timestamp_to_unix_nanos(&ib_bar.date),
                    ib_bar_timestamp_to_unix_nanos(&ib_bar.date),
                )))
            },
        ));

        assert_eq!(converted, 2);
        assert_eq!(
            bars.iter()
                .map(|bar| bar.ts_event.as_u64())
                .collect::<Vec<_>>(),
            vec![120_000_000_000, 180_000_000_000]
        );
        assert_eq!(coverage, HistoryCoverage::Complete);
    }

    #[rstest]
    fn test_fetch_bar_window_records_bars_that_fail_to_convert() {
        let (bars, coverage) = run_bar_window(vec![Ok(ib_download(60, 120, 3))], &[2]);

        assert_eq!(bars.len(), 2);
        assert_eq!(
            coverage,
            HistoryCoverage::Failed(format!(
                "Failed to convert IB bar for {BAR_TYPE}: bad bar 2"
            ))
        );
    }

    async fn instrument_replay_connection(
        exchanges: Vec<IbExchange>,
    ) -> (
        SharedClientHandle,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(crate::stubs::serve_ib_exchanges(
            listener, exchanges, done_rx,
        ));
        let client = crate::common::shared_client::get_or_connect(
            "127.0.0.1",
            port,
            7,
            5,
            Duration::from_secs(5),
            Some(0),
        )
        .await
        .unwrap();
        (client, done_tx, server)
    }

    #[rstest]
    #[case::batch(true, false)]
    #[case::partial_batch(true, true)]
    #[case::partial_single(false, true)]
    #[tokio::test]
    async fn test_forced_instrument_lookup_returns_received_definition(
        #[case] batch: bool,
        #[case] stream_fails: bool,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live-cache.json");
        let mut config = InteractiveBrokersDataClientConfig::default();
        config.instrument_provider.cache_path = Some(path.to_str().unwrap().to_string());
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let id = InstrumentId::from("AAPL  270115P00155000.CBOE");
        let mut option = nautilus_model::instruments::stubs::option_contract_appl();
        option.id = id;
        provider.insert_test_instrument(option.into(), 730_296_514, 1);
        let qualified = parse_requested_contract(&serde_json::json!({
            "conId": 730_296_514, "symbol": "AAPL", "secType": "OPT", "exchange": "SMART",
            "currency": "USD", "localSymbol": "AAPL  270115P00155000",
        }))
        .unwrap();
        provider.insert_test_contract(id, qualified);
        provider.insert_test_instrument(
            nautilus_model::instruments::stubs::equity_aapl().into(),
            265_598,
            1,
        );
        provider.save_cache(path.to_str().unwrap()).await.unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        let mut exchanges: Vec<IbExchange> =
            serde_json::from_str(include_str!("../../test_data/option_chain_responses.json"))
                .unwrap();
        exchanges.remove(1); // The contract is requested directly, without an option-chain query.
        for response in &mut exchanges[1].responses {
            response[9] -= 1; // First request ID of this session
        }

        if stream_fails {
            // A malformed ContractData row follows the valid option definition.
            exchanges[1].responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());
        }
        let (ib, done, server) = instrument_replay_connection(exchanges).await;
        client.ib_client = Some(ib);
        let start = Some(jiff::Timestamp::UNIX_EPOCH);
        let params = Some(Params::new(
            [("force_instrument_update".into(), serde_json::json!(true))].into(),
        ));
        let request_id = UUID4::new();

        if batch {
            client
                .request_instruments(RequestInstruments::new(
                    start,
                    None,
                    Some(*IB_CLIENT_ID),
                    Some(id.venue),
                    request_id,
                    UnixNanos::default(),
                    params,
                ))
                .unwrap();
        } else {
            client
                .request_instrument(RequestInstrument::new(
                    id,
                    start,
                    None,
                    Some(*IB_CLIENT_ID),
                    request_id,
                    UnixNanos::default(),
                    params,
                ))
                .unwrap();
        }
        let event = tokio::time::timeout(Duration::from_secs(8), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        client.ib_client.as_ref().unwrap().disconnect().await;
        done.send(()).unwrap();
        server.await.unwrap();
        let response = match event {
            DataEvent::Response(response) if !stream_fails => response,
            DataEvent::RequestFailed(failed) if stream_fails => {
                assert_eq!(failed.request_id, request_id);
                failed
                    .response
                    .expect("keep the valid definition before the bad row")
            }
            other => panic!("unexpected refresh event: {other:?}"),
        };
        let row = match response {
            DataResponse::Instruments(rows) if batch => {
                assert_eq!(rows.data.len(), 1);
                rows.data.into_iter().next().unwrap()
            }
            DataResponse::Instrument(row) if !batch => row.data,
            other => panic!("unexpected refresh response: {other:?}"),
        };
        assert_eq!(row.id(), id);
        // The stale fixture is a call; IB returned a put.
        let InstrumentAny::OptionContract(option) = row else {
            panic!("expected an option");
        };
        assert_eq!(option.option_kind, OptionKind::Put);
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    #[rstest]
    #[tokio::test]
    async fn test_cold_occ_listing_refuses_definition_before_decode_error() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let config = InteractiveBrokersDataClientConfig::default();
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let id = InstrumentId::from("AAPL  270115P00155000.CBOE");
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        let mut exchanges: Vec<IbExchange> =
            serde_json::from_str(include_str!("../../test_data/option_chain_responses.json"))
                .unwrap();
        exchanges.remove(1);
        for response in &mut exchanges[1].responses {
            response[9] -= 1;
        }
        exchanges[1].responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());
        let (ib, done, server) = instrument_replay_connection(exchanges).await;
        client.ib_client = Some(ib);
        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                id,
                None,
                None,
                Some(*IB_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(8), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        client.ib_client.as_ref().unwrap().disconnect().await;
        done.send(()).unwrap();
        server.await.unwrap();

        let DataEvent::RequestFailed(failed) = event else {
            panic!("expected an instrument failure, was {event:?}");
        };
        assert_eq!(failed.request_id, request_id);
        assert!(failed.reason.contains(&format!(
            "Failed to fetch contract details for {id} on SMART"
        )));
        assert!(failed.response.is_none());
        assert!(client.instrument_provider.find(&id).is_none());
    }

    #[rstest]
    #[case::live(false, true)]
    #[case::bounded(true, true)]
    #[case::different_con_id(false, false)]
    #[tokio::test]
    async fn test_refresh_uses_qualified_eurex_option(
        #[values(false, true)] single: bool,
        #[case] bounded: bool,
        #[case] matching_row: bool,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let config = InteractiveBrokersDataClientConfig::default();
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let id = InstrumentId::from("C OESX 20270219 4775.EUREX");
        let details = ibapi::contracts::ContractDetails {
            contract: parse_requested_contract(&serde_json::json!({
                "conId": 9001, "symbol": "ESTX50", "secType": "OPT",
                "lastTradeDateOrContractMonth": "20270219", "strike": 4775.0, "right": "C",
                "multiplier": "10", "exchange": "EUREX", "currency": "EUR",
                "localSymbol": "C OESX 20270219 4775", "tradingClass": "OESX",
            }))
            .unwrap(),
            min_tick: 1.0,
            underlying_symbol: "ESTX50".to_string(),
            underlying_security_type: Some(SecurityType::Index),
            ..Default::default()
        };
        let cached = crate::providers::parse::parse_ib_contract_to_instrument(
            &details,
            id,
            FuturesYearDigits::Two,
        )
        .unwrap();
        assert_eq!(provider.add_cached_instruments([cached]), 1);
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider.clone()).unwrap();
        let mut exchanges: Vec<IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/eurex_option_refresh_responses.json"
        ))
        .unwrap();

        if !matching_row {
            exchanges[1].responses.remove(0); // Keep only the other conId and the end marker
        }
        let (ib, done, server) = instrument_replay_connection(exchanges).await;
        client.ib_client = Some(ib);
        let request_id = UUID4::new();
        let start = bounded.then_some(jiff::Timestamp::UNIX_EPOCH);
        let params = Some(Params::new(
            [("force_instrument_update".into(), serde_json::json!(true))].into(),
        ));

        if single {
            client
                .request_instrument(RequestInstrument::new(
                    id,
                    start,
                    None,
                    Some(*IB_CLIENT_ID),
                    request_id,
                    UnixNanos::default(),
                    params,
                ))
                .unwrap();
        } else {
            client
                .request_instruments(RequestInstruments::new(
                    start,
                    None,
                    Some(*IB_CLIENT_ID),
                    Some(id.venue),
                    request_id,
                    UnixNanos::default(),
                    params,
                ))
                .unwrap();
        }
        let event = tokio::time::timeout(Duration::from_secs(8), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        client.ib_client.as_ref().unwrap().disconnect().await;
        let _ = done.send(());
        server.await.unwrap();

        let row = match &event {
            DataEvent::ResponseEnvelope(envelope)
                if single && matching_row && envelope.completed() =>
            {
                let Some(DataResponse::Instrument(row)) = envelope.response() else {
                    panic!("expected an instrument response: {envelope:?}");
                };
                assert_eq!(row.correlation_id, request_id);
                Some(&row.data)
            }
            DataEvent::Response(DataResponse::Instruments(batch)) if !single && matching_row => {
                let [row] = batch.data.as_slice() else {
                    panic!("expected the qualified option");
                };
                Some(row)
            }
            DataEvent::RequestFailed(failed) if !matching_row => {
                assert_eq!(failed.request_id, request_id);
                if single {
                    assert!(failed.response.is_none());
                } else {
                    let Some(DataResponse::Instruments(batch)) = &failed.response else {
                        panic!("expected instrument batch");
                    };
                    assert!(batch.data.is_empty());
                }
                None
            }
            other => panic!("unexpected refresh event: {other:?}"),
        };

        if let Some(option) = row {
            assert_eq!(option.id(), id);
            assert_eq!(option.quote_currency().code.as_str(), "EUR");
            assert_eq!(option.price_increment(), Price::from("0.5"));
        }
        let live_tick = if matching_row && !bounded { "0.5" } else { "1" };
        assert_eq!(
            provider.find(&id).unwrap().price_increment(),
            Price::from(live_tick)
        );
    }

    #[rstest]
    #[case::before_start(Some(101), None, false)]
    #[case::after_end(None, Some(99), false)]
    #[case::inclusive_bounds(Some(100), Some(100), true)]
    #[tokio::test]
    async fn test_cached_instrument_is_completed_only_within_the_window(
        #[case] start: Option<i128>,
        #[case] end: Option<i128>,
        #[case] completed: bool,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let config = InteractiveBrokersDataClientConfig::default();
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let mut equity = nautilus_model::instruments::stubs::equity_aapl();
        equity.ts_init = UnixNanos::new(100);
        let id = equity.id;
        provider.insert_test_instrument(equity.into(), 265_598, 1);
        let client = InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        let timestamp = |ns| jiff::Timestamp::from_nanosecond(ns).unwrap();
        client
            .request_instrument(RequestInstrument::new(
                id,
                start.map(timestamp),
                end.map(timestamp),
                Some(*IB_CLIENT_ID),
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let (response, is_completed) = match receiver.try_recv().unwrap() {
            DataEvent::Response(response) => (response, false),
            DataEvent::ResponseEnvelope(envelope) => (
                envelope
                    .response()
                    .cloned()
                    .expect("an instrument response"),
                envelope.completed(),
            ),
            other => panic!("unexpected instrument event: {other:?}"),
        };
        let DataResponse::Instrument(response) = response else {
            panic!("unexpected response: {response:?}");
        };
        assert_eq!(response.data.id(), id);
        assert_eq!(is_completed, completed);
    }

    #[rstest]
    #[case::all_venues(None, None, &["AAPL.XNAS", "USD/JPY.IDEALPRO"])]
    #[case::only_requested_venue(Some("XNAS"), None, &["AAPL.XNAS"])]
    #[case::no_matching_venue(Some("XNYS"), None, &[])]
    #[case::oversized_id(Some("XNAS"), Some(("conId", serde_json::json!(4_295_232_894_i64))), &["AAPL.XNAS"])]
    #[case::invalid_right(Some("XNAS"), Some(("right", serde_json::json!("neither"))), &["AAPL.XNAS"])]
    #[case::invalid_type(Some("XNAS"), Some(("secType", serde_json::json!(12))), &["AAPL.XNAS"])]
    #[case::invalid_expiry_limit(Some("XNAS"), Some(("max_expiry_days", serde_json::json!(-1))), &["AAPL.XNAS"])]
    #[tokio::test]
    async fn test_request_instruments_applies_contract_id_and_venue(
        #[case] venue: Option<&str>,
        #[case] malformed: Option<(&str, serde_json::Value)>,
        #[case] expected_ids: &[&str],
    ) {
        use nautilus_model::instruments::stubs::{equity_aapl, usdjpy_idealpro};

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let config = InteractiveBrokersDataClientConfig::default();
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
        provider.insert_test_instrument(usdjpy_idealpro().into(), 1_234, 1);
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();

        // Both real IDs are cached. Only the IB handshake is needed.
        let mut exchanges: Vec<IbExchange> =
            serde_json::from_str(include_str!("../../test_data/option_chain_responses.json"))
                .unwrap();
        exchanges.truncate(1);
        let (ib, done_tx, server) = instrument_replay_connection(exchanges).await;
        client.ib_client = Some(ib);

        let mut specs = serde_json::json!([{"conId": 265_598}, {"conId": 1_234}]);

        let invalid_key = malformed.as_ref().map(|(key, _)| *key);
        if let Some((key, value)) = malformed {
            let mut invalid = serde_json::json!({"conId": 265_598});
            invalid[key] = value;
            specs.as_array_mut().unwrap().insert(0, invalid);
            specs = serde_json::Value::String(specs.to_string());
        }
        let params = Params::new([("ib_contracts".into(), specs)].into());
        let venue = venue.map(Venue::from);
        let request_id = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(*IB_CLIENT_ID),
                venue,
                request_id,
                UnixNanos::default(),
                Some(params),
            ))
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        client.ib_client.as_ref().unwrap().disconnect().await;
        done_tx.send(()).unwrap();
        server.await.unwrap();

        let response = match &event {
            DataEvent::ResponseEnvelope(envelope)
                if invalid_key.is_none() && envelope.completed() =>
            {
                envelope.response()
            }
            DataEvent::RequestFailed(failure) if invalid_key.is_some() => {
                assert!(
                    failure.reason.contains(invalid_key.unwrap()),
                    "{}",
                    failure.reason
                );
                failure.response.as_ref()
            }
            _ => panic!("unexpected instruments response: {event:?}"),
        };
        let Some(DataResponse::Instruments(response)) = response else {
            panic!("missing instrument batch");
        };
        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.venue, venue.unwrap_or(*IB_VENUE));
        let ids: Vec<_> = response.data.iter().map(Instrument::id).collect();
        let expected: Vec<_> = expected_ids
            .iter()
            .copied()
            .map(InstrumentId::from)
            .collect();
        assert_eq!(ids, expected);
    }

    async fn historical_tick_pages(
        pages: Vec<Vec<i64>>,
        limit: Option<usize>,
        notice: Option<i32>,
        start_second: i64,
    ) -> (
        TickWindow<ibapi::market_data::historical::TickBidAsk>,
        usize,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let count = pages.len();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let mut received = 0;

            for (page, ticks) in pages.into_iter().enumerate() {
                let request = read_ib_frame(&mut socket).await.unwrap();
                assert_eq!(frame_message_id(&request), 296);
                let id = proto_varint_value(&request[5..]);
                received += 1;

                if page + 1 == count
                    && let Some(code) = notice
                {
                    socket
                        .write_all(&error_frame(id, code, "historical tick notice"))
                        .await
                        .unwrap();

                    if code == 200 {
                        break;
                    }
                }
                let mut response = Vec::new();
                proto_varint_field(&mut response, 1, id as u64);

                for seconds in ticks {
                    let mut row = Vec::new();
                    proto_varint_field(&mut row, 1, seconds as u64);
                    proto_double_field(&mut row, 3, 10.0);
                    proto_double_field(&mut row, 4, 11.0);
                    proto_bytes_field(&mut row, 5, b"5");
                    proto_bytes_field(&mut row, 6, b"6");
                    proto_bytes_field(&mut response, 2, &row);
                }
                proto_varint_field(&mut response, 3, 1);
                socket
                    .write_all(&proto_frame(297, &response))
                    .await
                    .unwrap();
            }

            while let Some(frame) = read_ib_frame(&mut socket).await {
                received += usize::from(frame_message_id(&frame) == 296);
            }
            received
        });
        let client = ibapi::Client::builder()
            .address(address.to_string())
            .client_id(7)
            .one_shot_timeout(Duration::from_secs(3))
            .max_reconnect_attempts(0)
            .connect()
            .await
            .unwrap();
        let contract = Contract::stock("AAPL").build();
        let start = Some(jiff::Timestamp::from_second(start_second).unwrap());
        let end = jiff::Timestamp::from_second(400).unwrap();
        let result = TickWindow::from_paged(
            page_historical_ticks(&client, &contract, start, end, limit)
                .bid_ask(IgnoreSize::No)
                .await,
            |tick| tick.time,
            |e| retain_interrupted_bid_ask_ticks(e, start, end, None),
        );
        client.disconnect().await;
        (result, server.await.unwrap())
    }

    #[rstest]
    #[case::epoch(&[0], "Missing or invalid IB historical timestamp")]
    #[case::negative(&[-1], "out of range")]
    #[case::overflow(&[18_446_744_074], "out of range")]
    #[case::out_of_order(&[200, 100], "out of timestamp order")]
    fn test_tick_window_rejects_invalid_timestamps(#[case] seconds: &[i64], #[case] message: &str) {
        let result = TickWindow::from_paged(
            Ok(ibapi::market_data::historical::TicksBetween {
                ticks: seconds
                    .iter()
                    .map(|second| time::OffsetDateTime::from_unix_timestamp(*second).unwrap())
                    .collect(),
                from: None,
                stop: PagingStop::ReachedStart,
            }),
            |tick| *tick,
            |_| None,
        );
        let expected = if seconds == [200, 100] {
            vec![200]
        } else {
            Vec::new()
        };
        assert_eq!(
            result
                .ticks
                .iter()
                .map(|tick| tick.unix_timestamp())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(result.failures.len(), 1);
        assert!(result.failures[0].contains(message));
        assert!(matches!(
            tick_coverage(
                Some(UnixNanos::new(1)),
                None,
                result.stop,
                true,
                &result.failures
            ),
            HistoryCoverage::Failed(_)
        ));
    }

    #[rstest]
    #[tokio::test]
    async fn test_tick_window_cannot_detect_epoch_row_dropped_by_ibapi_pager() {
        let (result, count) = historical_tick_pages(vec![vec![0, 300]], None, None, 100).await;
        assert_eq!(count, 1);
        assert_eq!(result.stop, Some(PagingStop::ReachedStart));
        assert!(result.failures.is_empty());
        assert_eq!(
            result
                .ticks
                .iter()
                .map(|tick| tick.time.unix_timestamp())
                .collect::<Vec<_>>(),
            [300]
        );
        assert_eq!(
            tick_coverage(
                Some(UnixNanos::new(100_000_000_000)),
                None,
                result.stop,
                true,
                &result.failures
            ),
            HistoryCoverage::Complete
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_extend_historical_tick_batch_stops_on_an_empty_page() {
        let (result, count) = historical_tick_pages(vec![vec![400], vec![]], None, None, 100).await;
        assert!(result.error.is_none());
        assert_eq!(count, 2);
        assert_eq!(result.stop, Some(PagingStop::EmptyPage));
        assert_eq!(
            result
                .ticks
                .iter()
                .map(|tick| tick.time.unix_timestamp())
                .collect::<Vec<_>>(),
            [400]
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_extend_historical_tick_batch_stops_at_the_limit() {
        let (result, count) = historical_tick_pages(
            vec![vec![400], vec![110, 200], vec![110]],
            Some(3),
            None,
            100,
        )
        .await;
        assert!(result.error.is_none());
        assert_eq!(count, 3);
        assert_eq!(result.stop, Some(PagingStop::LimitReached));
        assert_eq!(
            result
                .ticks
                .iter()
                .map(|tick| tick.time.unix_timestamp())
                .collect::<Vec<_>>(),
            [110, 200, 400]
        );
    }

    #[rstest]
    #[case::advisory(2108)]
    #[case::rejected(200)]
    #[tokio::test]
    async fn test_historical_tick_page_notice(#[case] code: i32) {
        let (result, count) =
            historical_tick_pages(vec![vec![400], vec![99, 100]], None, Some(code), 100).await;
        assert_eq!(count, 2);

        if code == 200 {
            assert!(
                matches!(result.error, Some(ibapi::Error::Notice(notice)) if notice.code == code)
            );
            assert_eq!(
                result
                    .ticks
                    .iter()
                    .map(|tick| tick.time.unix_timestamp())
                    .collect::<Vec<_>>(),
                [400]
            );
        } else {
            assert!(result.error.is_none());
            assert_eq!(result.stop, Some(PagingStop::ReachedStart));
            assert_eq!(
                result
                    .ticks
                    .iter()
                    .map(|tick| tick.time.unix_timestamp())
                    .collect::<Vec<_>>(),
                [100, 400]
            );
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_partial_wire_bar_page_carries_rows_in_failed_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 220);
            let id = proto_varint_value(&request[5..]);
            let frames = historical_batch_frames(id, &[(1_795_000_020, 1.0), (1_795_000_080, 2.0)]);
            socket.write_all(&frames[0]).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        let client = ibapi::Client::builder()
            .address(address.to_string())
            .client_id(7)
            .max_reconnect_attempts(0)
            .connect()
            .await
            .unwrap();
        let contract = Contract::stock("AAPL").build();
        let bar_type = BarType::from(BAR_TYPE);
        let request = BarRequest::Ending(None, IBDuration::days(1));
        let size = bar_type_to_ib_bar_size(&bar_type).unwrap();
        let (bars, coverage) = fetch_bar_window(
            bar_type,
            vec![request],
            |page| {
                page.download(
                    &client,
                    || client.historical_data(&contract, size),
                    Duration::from_secs(3),
                )
            },
            |bar| {
                crate::data::convert::ib_bar_to_nautilus_bar(
                    bar,
                    bar_type,
                    IbPriceConverter::new(2),
                    0,
                )
                .map(Some)
            },
        )
        .await;
        let request_id = UUID4::new();
        let response = DataResponse::Bars(BarsResponse::new(
            request_id,
            *IB_CLIENT_ID,
            bar_type,
            bars,
            None,
            None,
            UnixNanos::default(),
            None,
        ));
        let DataEvent::RequestFailed(failed) = history_event(request_id, response, coverage) else {
            panic!("a batch without HistoricalDataEnd must fail");
        };
        assert_eq!(failed.request_id, request_id);
        assert!(
            failed
                .reason
                .contains("ended before IB sent HistoricalDataEnd")
        );
        let Some(DataResponse::Bars(response)) = failed.response else {
            panic!("the failure must carry the bars already read");
        };
        assert_eq!(
            response
                .data
                .iter()
                .map(|bar| bar.close)
                .collect::<Vec<_>>(),
            [Price::from("1.00"), Price::from("2.00")]
        );
        client.disconnect().await;
        server.await.unwrap();
    }
}
