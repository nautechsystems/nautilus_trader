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
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use anyhow::Context;
use futures_util::Stream;
use ibapi::{
    contracts::{Contract, Currency as IBCurrency, Exchange as IBExchange, SecurityType, Symbol},
    market_data::IgnoreSize,
    prelude::StreamExt,
    subscriptions::SubscriptionItem,
};
use nautilus_common::{
    clients::{DataClient, execute_bar_subscriptions, execute_instrument_subscriptions},
    live::{runner::get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent, DataResponse,
        data::{
            BarsResponse, DataRequestFailed, InstrumentResponse, InstrumentsResponse,
            QuotesResponse, RequestBars, RequestInstrument, RequestInstruments, RequestQuotes,
            RequestTrades, SubscribeBars, SubscribeBookDeltas, SubscribeIndexPrices,
            SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades, TradesResponse,
            UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeIndexPrices,
            UnsubscribeOptionGreeks, UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
};
use nautilus_core::{
    UUID4, UnixNanos,
    params::Params,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::task::{TaskGroup, TaskJoinOutcome, TaskSlot, finish_task};
use nautilus_model::{
    data::{Bar, BarType},
    enums::BookType,
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, any::InstrumentAny},
};
use tokio_util::sync::CancellationToken;

use super::{
    cache::{OptionGreeksCache, QuoteCache},
    convert::{
        BarRequest, BarRequestRange, IbPriceConverter, TickPageOutcome, bar_request_range,
        bar_type_to_ib_bar_size, ensure_supported_bar_price_type, extend_historical_tick_batch,
        historical_tick_in_range, historical_tick_request_end, historical_timestamp_to_unix_nanos,
        ib_bar_to_nautilus_bar, ib_serves_historical_price_type, jiff_to_ib_datetime,
        price_type_to_ib_realtime_what_to_show_for_security,
        price_type_to_ib_what_to_show_for_security, retain_historical_ticks_in_range,
        should_continue_historical_tick_pagination,
    },
    parse::{is_expected_tick_drop, log_tick_parse_error},
    streams::{
        DataFarmConnectionState, StreamConfig, handle_historical_bars_subscription,
        handle_index_price_subscription, handle_market_depth_subscription,
        handle_option_greeks_subscription, handle_quote_subscription,
        handle_realtime_bars_subscription, handle_tick_by_tick_quote_subscription,
        handle_trade_subscription, monitor_data_farm_notices,
    },
};
use crate::{
    common::{
        consts::IB_VENUE,
        contracts::parse_requested_contract,
        shared_client::SharedClientHandle,
        spreads::{is_spread_instrument_id, parse_spread_instrument_id_to_legs},
        symbology::is_crypto_contract,
    },
    config::{InteractiveBrokersDataClientConfig, MarketDataType},
    data_types::register_ib_custom_data,
    providers::instruments::{ContractSpecLoad, InteractiveBrokersInstrumentProvider},
};

/// Interactive Brokers data client.
///
/// This client provides market data functionality using the `rust-ibapi` library.
/// It manages subscriptions, handles historical data requests, and streams
/// market data to NautilusTrader.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.interactive_brokers")
)]
pub struct InteractiveBrokersDataClient {
    client_id: ClientId,
    config: InteractiveBrokersDataClientConfig,
    instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    session_established: Arc<AtomicBool>,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    command_tasks: TaskGroup,
    data_sender: EventSender<DataEvent>,
    subscriptions: Arc<Mutex<AHashMap<SubscriptionKey, SubscriptionInfo>>>,
    option_greeks_subscriptions: Arc<Mutex<AHashMap<InstrumentId, CancellationToken>>>,
    quote_cache: Arc<tokio::sync::Mutex<QuoteCache>>,
    option_greeks_cache: Arc<tokio::sync::Mutex<OptionGreeksCache>>,
    clock: &'static AtomicTime,
    ib_client: Option<SharedClientHandle>,
    last_bars: Arc<tokio::sync::Mutex<AHashMap<String, ibapi::market_data::realtime::Bar>>>,
    bar_timeout_tasks: Arc<tokio::sync::Mutex<AHashMap<String, TaskSlot<()>>>>,
    data_farm_state: Arc<DataFarmConnectionState>,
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
    /// Trade subscription.
    Trades,
    /// Bar subscription, one stream per bar type.
    Bars(BarType),
    /// Order book delta subscription.
    BookDeltas,
}

type SubscriptionKey = (InstrumentId, SubscriptionType);

static SUBSCRIPTION_ID_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_subscription_id() -> u64 {
    SUBSCRIPTION_ID_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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

/// Returns whether `params` ask to refresh cached instruments from TWS, given as a boolean or as a
/// boolean string.
fn force_instrument_update_param(params: Option<&Params>) -> bool {
    match params.and_then(|params| params.get("force_instrument_update")) {
        Some(serde_json::Value::Bool(force)) => *force,
        Some(serde_json::Value::String(value)) => parse_bool_param_value(value),
        _ => false,
    }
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

fn request_trading_hours(use_regular_trading_hours: bool) -> ibapi::market_data::TradingHours {
    if use_regular_trading_hours {
        ibapi::market_data::TradingHours::Regular
    } else {
        ibapi::market_data::TradingHours::Extended
    }
}

const HISTORICAL_TICK_DEFAULT_LIMIT: usize = 10_000;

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
            session_established: Arc::new(AtomicBool::new(false)),
            cancellation_token: session_tasks.cancellation_token(),
            session_tasks,
            command_tasks,
            data_sender,
            subscriptions: Arc::new(Mutex::new(AHashMap::new())),
            option_greeks_subscriptions: Arc::new(Mutex::new(AHashMap::new())),
            quote_cache: Arc::new(tokio::sync::Mutex::new(QuoteCache::new())),
            option_greeks_cache: Arc::new(tokio::sync::Mutex::new(OptionGreeksCache::new())),
            clock,
            ib_client: None,
            last_bars: Arc::new(tokio::sync::Mutex::new(AHashMap::new())),
            bar_timeout_tasks: Arc::new(tokio::sync::Mutex::new(AHashMap::new())),
            data_farm_state: Arc::new(DataFarmConnectionState::default()),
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

        {
            let mut subscriptions = lock(&self.option_greeks_subscriptions)?;
            for cancellation_token in subscriptions.values() {
                cancellation_token.cancel();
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
            tracing::warn!("Skipping IB data command after shutdown began: {e}");
        }
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, command_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.command_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
        );
        self.finish_bar_timeout_tasks().await;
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

    async fn finish_bar_timeout_tasks(&self) {
        let mut tasks = self.bar_timeout_tasks.lock().await;
        let bar_types = tasks.keys().cloned().collect::<Vec<_>>();
        for bar_type in bar_types {
            let handle = tasks
                .get_mut(&bar_type)
                .expect("bar timeout task key collected from map");

            match finish_task(handle, Duration::ZERO, Duration::from_secs(1)).await {
                None => {}
                Some(TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted) => {}
                Some(TaskJoinOutcome::Failed(e)) => {
                    tracing::warn!("IB bar timeout task join failed: {e}");
                }
                Some(TaskJoinOutcome::Incomplete) => {
                    tracing::warn!("IB bar timeout task did not stop within one second");
                }
            }

            if handle.is_none() {
                tasks.remove(&bar_type);
            }
        }
    }

    /// Get a reference to the IB client if connected.
    /// This is used internally for provider method calls.
    #[allow(dead_code)] // Library API - may be used by other modules or PyO3 bindings
    pub(crate) fn get_ib_client(&self) -> Option<&Arc<ibapi::Client>> {
        self.ib_client.as_ref().map(|h| h.as_arc())
    }

    /// Get a reference to the instrument provider.
    #[allow(dead_code)] // Library API - may be used by other modules or PyO3 bindings
    pub(crate) fn instrument_provider(&self) -> Arc<InteractiveBrokersInstrumentProvider> {
        Arc::clone(&self.instrument_provider)
    }

    /// Batch load multiple instrument IDs using the internal IB client.
    ///
    /// This method calls the provider's `batch_load` with the data client's IB client.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client is not connected.
    /// - The provider `batch_load` fails.
    pub async fn batch_load_instruments(
        &self,
        instrument_ids: Vec<InstrumentId>,
    ) -> anyhow::Result<Vec<InstrumentId>> {
        log::debug!(
            "Batch loading {} IB instruments through data client",
            instrument_ids.len()
        );
        let client = self
            .ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")?;

        let loaded = self
            .instrument_provider
            .batch_load(client, instrument_ids, None)
            .await?;
        log::debug!("Batch loaded {} IB instruments", loaded.len());
        Ok(loaded)
    }

    /// Fetch option chain for an underlying contract with expiry filtering.
    ///
    /// This method calls the provider's `fetch_option_chain_by_range` with the data client's IB client.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client is not connected.
    /// - The provider method fails.
    pub async fn fetch_option_chain_by_range(
        &self,
        underlying_symbol: &str,
        exchange: Option<&str>,
        currency: Option<&str>,
        expiry_min: Option<&str>,
        expiry_max: Option<&str>,
    ) -> anyhow::Result<usize> {
        log::debug!(
            "Fetching IB option chain by range (symbol={underlying_symbol}, exchange={exchange:?}, currency={currency:?}, expiry_min={expiry_min:?}, expiry_max={expiry_max:?})"
        );
        let client = self
            .ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")?;

        let underlying = Contract {
            contract_id: 0,
            symbol: Symbol::from(underlying_symbol.to_string()),
            security_type: SecurityType::Stock,
            last_trade_date_or_contract_month: String::new(),
            strike: f64::MAX,
            right: None,
            multiplier: String::new(),
            exchange: IBExchange::from(exchange.unwrap_or("SMART")),
            currency: IBCurrency::from(currency.unwrap_or("USD")),
            local_symbol: String::new(),
            primary_exchange: IBExchange::from(""),
            trading_class: String::new(),
            include_expired: false,
            security_id_type: None,
            security_id: String::new(),
            combo_legs_description: String::new(),
            combo_legs: Vec::new(),
            delta_neutral_contract: None,
            issuer_id: String::new(),
            description: String::new(),
            last_trade_date: None,
        };

        let count = self
            .instrument_provider
            .fetch_option_chain_by_range(client, &underlying, expiry_min, expiry_max, None)
            .await?;
        log::debug!("Fetched {count} IB option instruments for {underlying_symbol}");
        Ok(count)
    }

    /// Fetch futures chain for a given underlying symbol.
    ///
    /// This method calls the provider's `fetch_futures_chain` with the data client's IB client.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client is not connected.
    /// - The provider method fails.
    pub async fn fetch_futures_chain(
        &self,
        symbol: &str,
        exchange: Option<&str>,
        currency: Option<&str>,
        min_expiry_days: Option<u32>,
        max_expiry_days: Option<u32>,
    ) -> anyhow::Result<usize> {
        log::debug!(
            "Fetching IB futures chain (symbol={symbol}, exchange={exchange:?}, currency={currency:?}, min_days={min_expiry_days:?}, max_days={max_expiry_days:?})"
        );
        let client = self
            .ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")?;

        let count = self
            .instrument_provider
            .fetch_futures_chain(
                client,
                symbol,
                exchange.unwrap_or(""),
                currency.unwrap_or("USD"),
                None,
                false,
                min_expiry_days,
                max_expiry_days,
            )
            .await?;
        log::debug!("Fetched {count} IB futures instruments for {symbol}");
        Ok(count)
    }

    /// Fetch BAG (spread) contract details.
    ///
    /// This method calls the provider's `fetch_bag_contract` with the data client's IB client.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client is not connected.
    /// - The provider method fails.
    pub async fn fetch_bag_contract(
        &self,
        bag_contract: &ibapi::contracts::Contract,
    ) -> anyhow::Result<usize> {
        log::debug!(
            "Fetching IB BAG contract details (contract_id={}, exchange={}, symbol={})",
            bag_contract.contract_id,
            bag_contract.exchange.as_str(),
            bag_contract.symbol.as_str()
        );
        let client = self
            .ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")?;

        let count = self
            .instrument_provider
            .fetch_bag_contract(client, bag_contract)
            .await?;
        log::debug!("Fetched {count} BAG instruments");
        Ok(count)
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
        tracing::info!(
            client_id = %self.client_id,
            "Starting Interactive Brokers data client"
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        tracing::info!(
            "Stopping Interactive Brokers data client {id}",
            id = self.client_id
        );
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.cancel_active_subscriptions()?;
        self.session_established.store(false, Ordering::Relaxed);

        self.clear_bar_tracking_state();

        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        tracing::debug!(
            "Resetting Interactive Brokers data client {id}",
            id = self.client_id
        );
        self.cancel_active_subscriptions()?;
        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.session_established.store(false, Ordering::Relaxed);
        self.clear_bar_tracking_state();
        self.quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));
        self.option_greeks_cache = Arc::new(tokio::sync::Mutex::new(OptionGreeksCache::new()));
        self.cancellation_token = CancellationToken::new();

        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.stop()
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        tracing::debug!("Connecting Interactive Brokers data client...");

        self.prepare_task_groups().await?;

        let handle = crate::common::shared_client::get_or_connect(
            &self.config.host,
            self.config.port,
            self.config.client_id,
            self.config.connection_timeout,
            self.config.max_reconnect_attempts,
        )
        .await
        .context("Failed to connect to IB Gateway/TWS")?;

        let client = Arc::clone(handle.as_arc());

        tracing::info!(
            "Connected to IB Gateway/TWS at {}:{} (client_id: {})",
            self.config.host,
            self.config.port,
            self.config.client_id
        );

        // Set market data type if not default
        let ib_data_type = (self.config.market_data_type != MarketDataType::Realtime)
            .then(|| self.config.market_data_type.into());

        if let Some(ib_data_type) = ib_data_type {
            client
                .switch_market_data_type(ib_data_type)
                .await
                .context("Failed to switch market data type")?;
            tracing::info!("Set market data type to {:?}", self.config.market_data_type);
        }

        // Initialize provider and load instruments from cache/config if configured
        tracing::debug!("Initializing IB data instrument provider");

        if let Err(e) = self
            .instrument_provider
            .initialize_with_client(client.as_ref())
            .await
        {
            if !self.config.instrument_provider.load_ids.is_empty()
                || !self.config.instrument_provider.load_contracts.is_empty()
            {
                return Err(e).context("Failed to load configured IB instruments on startup");
            }

            tracing::warn!("Failed to load instruments on startup: {}", e);
        }

        self.ib_client = Some(handle);

        let data_farm_state = Arc::clone(&self.data_farm_state);
        let session_established = Arc::clone(&self.session_established);
        let cancellation_token = self.cancellation_token.child_token();

        if let Err(e) = self.session_tasks.spawn(async move {
            if let Err(e) = monitor_data_farm_notices(
                client,
                data_farm_state,
                ib_data_type,
                cancellation_token,
                session_established,
            )
            .await
            {
                tracing::warn!("IB data farm notice monitor stopped: {e:?}");
            }
        }) {
            self.session_tasks.begin_shutdown();
            self.command_tasks.begin_shutdown();
            self.ib_client = None;

            if let Err(teardown_error) = self.finish_tasks().await {
                return Err(anyhow::Error::new(e)
                    .context(format!("IB data startup teardown failed: {teardown_error}")));
            }

            return Err(anyhow::Error::new(e).context("failed to register IB data farm monitor"));
        }

        self.session_established.store(true, Ordering::Relaxed);

        let instrument_count = self.instrument_provider.count();
        if instrument_count > 0 {
            tracing::debug!(
                "Data client connected with {} instruments in provider cache",
                instrument_count
            );

            for instrument in self.instrument_provider.get_all() {
                if let Err(e) = self.data_sender.send(DataEvent::Data(instrument.into())) {
                    tracing::warn!("Failed to publish startup-loaded instrument: {e}");
                    break;
                }
            }
        }

        tracing::info!("Connected Interactive Brokers data client");
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        tracing::debug!("Disconnecting Interactive Brokers data client...");

        self.session_tasks.begin_shutdown();
        self.command_tasks.begin_shutdown();
        self.cancel_active_subscriptions()?;
        self.ib_client = None;
        let tasks_result = self.finish_tasks().await;
        self.session_established.store(false, Ordering::Relaxed);
        tracing::info!("Disconnected Interactive Brokers data client");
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

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            tracing::debug!("Subscribing to index prices for {}", instrument_id);

            if self.has_subscription(instrument_id, SubscriptionType::IndexPrices)? {
                tracing::debug!(
                    "Index price subscription already active for {}",
                    instrument_id
                );
                return Ok(());
            }

            let client = self
                .ib_client
                .as_ref()
                .context("IB client not connected. Call connect() first")?;

            let instrument = self
                .instrument_provider
                .find(&instrument_id)
                .context(format!("Instrument {instrument_id} not found in provider"))?;

            let contract = self
                .instrument_provider
                .resolve_contract_for_instrument(instrument_id)
                .context("Failed to convert instrument_id to IB contract")?;

            if !matches!(contract.security_type, SecurityType::Index) {
                tracing::warn!(
                    "Index price subscription not supported for security type {:?} on {}",
                    contract.security_type,
                    instrument_id
                );
                return Ok(());
            }

            let prices = IbPriceConverter::for_instrument(
                &instrument,
                self.instrument_provider.get_price_magnifier(&instrument_id),
            );
            let data_sender = self.data_sender.clone();
            let clock = self.clock;

            let subscription_token = self.cancellation_token.child_token();

            let subscription_id = next_subscription_id();
            lock(&self.subscriptions)?.insert(
                (instrument_id, SubscriptionType::IndexPrices),
                SubscriptionInfo {
                    cancellation_token: subscription_token.clone(),
                    id: subscription_id,
                },
            );

            let guard = SubscriptionGuard {
                subscriptions: Arc::clone(&self.subscriptions),
                key: (instrument_id, SubscriptionType::IndexPrices),
                id: subscription_id,
            };

            let client_clone = client.as_arc().clone();
            let data_farm_state = Arc::clone(&self.data_farm_state);
            let stream_config = StreamConfig::new(self.client_id, &self.config);

            let task = async move {
                if let Err(e) = handle_index_price_subscription(
                    client_clone,
                    contract,
                    instrument_id,
                    prices,
                    data_sender,
                    clock,
                    subscription_token,
                    data_farm_state,
                    stream_config,
                )
                .await
                {
                    tracing::error!(
                        "Index price subscription error for {}: {:?}",
                        instrument_id,
                        e
                    );
                }

                guard.release();
            };

            self.session_tasks
                .spawn(task)
                .context("failed to register IB data subscription task")?;

            tracing::debug!("Index price subscription started for {}", instrument_id);
            Ok(())
        })
    }

    fn subscribe_option_greeks(&mut self, cmd: SubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            tracing::debug!("Subscribing to option greeks for {}", instrument_id);

            if lock(&self.option_greeks_subscriptions)?.contains_key(&instrument_id) {
                tracing::debug!(
                    "Option greeks subscription already active for {}",
                    instrument_id
                );
                return Ok(());
            }

            let client = self
                .ib_client
                .as_ref()
                .context("IB client not connected. Call connect() first")?;

            let instrument = self
                .instrument_provider
                .find(&instrument_id)
                .context(format!("Instrument {instrument_id} not found in provider"))?;

            if !matches!(
                instrument,
                InstrumentAny::OptionContract(_)
                    | InstrumentAny::FuturesContract(_)
                    | InstrumentAny::CryptoOption(_)
            ) && !matches!(
                self.instrument_provider
                    .resolve_contract_for_instrument(instrument_id)?
                    .security_type,
                SecurityType::Option | SecurityType::FuturesOption
            ) {
                tracing::warn!(
                    "Option greeks subscription is only supported for option instruments: {}",
                    instrument_id
                );
                return Ok(());
            }

            let contract = self
                .instrument_provider
                .resolve_contract_for_instrument(instrument_id)
                .context("Failed to convert instrument_id to IB contract")?;

            let data_sender = self.data_sender.clone();
            let option_greeks_cache = Arc::clone(&self.option_greeks_cache);
            let clock = self.clock;
            let subscription_token = self.cancellation_token.child_token();
            let subscription_token_clone = subscription_token.clone();
            let client_clone = client.as_arc().clone();
            let data_farm_state = Arc::clone(&self.data_farm_state);
            let stream_config = StreamConfig::new(self.client_id, &self.config);

            let task = async move {
                if let Err(e) = handle_option_greeks_subscription(
                    client_clone,
                    contract,
                    instrument_id,
                    data_sender,
                    option_greeks_cache,
                    clock,
                    subscription_token_clone,
                    data_farm_state,
                    stream_config,
                )
                .await
                {
                    tracing::error!(
                        "Option greeks subscription error for {}: {:?}",
                        instrument_id,
                        e
                    );
                }
            };

            self.session_tasks
                .spawn(task)
                .context("failed to register IB data subscription task")?;

            let mut subscriptions = lock(&self.option_greeks_subscriptions)?;
            subscriptions.insert(instrument_id, subscription_token);

            tracing::debug!("Option greeks subscription started for {}", instrument_id);
            Ok(())
        })
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            tracing::debug!("Unsubscribing from quotes for {instrument_id}");

            let mut subscriptions = lock(&self.subscriptions)?;
            if let Some(sub_info) = subscriptions.remove(&(instrument_id, SubscriptionType::Quotes))
            {
                sub_info.cancellation_token.cancel();
                tracing::debug!("Unsubscribed from quotes for {instrument_id}");
            } else {
                tracing::warn!("No active quote subscription found for {instrument_id}");
            }

            // Clear quote cache for this instrument
            {
                // Quote cache doesn't have per-instrument clear, but we can clear all
                // In practice, the cache will naturally expire as new quotes arrive
            }

            Ok(())
        })
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            tracing::debug!("Unsubscribing from index prices for {}", instrument_id);

            let mut subscriptions = lock(&self.subscriptions)?;

            if let Some(sub_info) =
                subscriptions.remove(&(instrument_id, SubscriptionType::IndexPrices))
            {
                sub_info.cancellation_token.cancel();
                tracing::debug!("Unsubscribed from index prices for {}", instrument_id);
            } else {
                tracing::warn!(
                    "No active index price subscription found for {}",
                    instrument_id
                );
            }

            Ok(())
        })
    }

    fn unsubscribe_option_greeks(&mut self, cmd: &UnsubscribeOptionGreeks) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            tracing::debug!("Unsubscribing from option greeks for {}", instrument_id);

            let mut subscriptions = lock(&self.option_greeks_subscriptions)?;
            if let Some(subscription_token) = subscriptions.remove(&instrument_id) {
                subscription_token.cancel();
                tracing::debug!("Unsubscribed from option greeks for {}", instrument_id);
            } else {
                tracing::warn!(
                    "No active option greeks subscription found for {}",
                    instrument_id
                );
            }

            Ok(())
        })
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            tracing::debug!("Subscribing to trades for {}", instrument_id);

            if self.has_subscription(instrument_id, SubscriptionType::Trades)? {
                tracing::debug!("Trade subscription already active for {}", instrument_id);
                return Ok(());
            }

            let client = self
                .ib_client
                .as_ref()
                .context("IB client not connected. Call connect() first")?;

            // Get instrument from provider
            let instrument = self
                .instrument_provider
                .find(&instrument_id)
                .context(format!("Instrument {instrument_id} not found in provider"))?;

            // Check if instrument is a CurrencyPair (IB doesn't support trades for CurrencyPair)
            if matches!(instrument, InstrumentAny::CurrencyPair(_)) {
                tracing::error!(
                    "Interactive Brokers does not support trades for CurrencyPair instruments: {}",
                    instrument_id
                );
                return Ok(());
            }

            let prices = IbPriceConverter::for_instrument(
                &instrument,
                self.instrument_provider.get_price_magnifier(&instrument_id),
            );
            let size_precision = instrument.size_precision();

            // Convert instrument_id to IB contract
            let contract = self
                .instrument_provider
                .resolve_contract_for_instrument(instrument_id)
                .context("Failed to convert instrument_id to IB contract")?;

            let data_sender = self.data_sender.clone();
            let clock = self.clock;

            // Create subscription-specific cancellation token
            let subscription_token = self.cancellation_token.child_token();

            let subscription_id = next_subscription_id();
            lock(&self.subscriptions)?.insert(
                (instrument_id, SubscriptionType::Trades),
                SubscriptionInfo {
                    cancellation_token: subscription_token.clone(),
                    id: subscription_id,
                },
            );

            let guard = SubscriptionGuard {
                subscriptions: Arc::clone(&self.subscriptions),
                key: (instrument_id, SubscriptionType::Trades),
                id: subscription_id,
            };

            // Spawn subscription task
            let client_clone = client.as_arc().clone();
            let data_farm_state = Arc::clone(&self.data_farm_state);
            let stream_config = StreamConfig::new(self.client_id, &self.config);

            let task = async move {
                if let Err(e) = handle_trade_subscription(
                    client_clone,
                    contract,
                    instrument_id,
                    prices,
                    size_precision,
                    data_sender,
                    clock,
                    subscription_token,
                    data_farm_state,
                    stream_config,
                )
                .await
                {
                    tracing::error!("Trade subscription error for {}: {:?}", instrument_id, e);
                }

                guard.release();
            };

            self.session_tasks
                .spawn(task)
                .context("failed to register IB data subscription task")?;

            tracing::debug!("Trade subscription started for {}", instrument_id);
            Ok(())
        })
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            tracing::debug!("Unsubscribing from trades for {}", instrument_id);

            let mut subscriptions = lock(&self.subscriptions)?;
            if let Some(sub_info) = subscriptions.remove(&(instrument_id, SubscriptionType::Trades))
            {
                sub_info.cancellation_token.cancel();
                tracing::debug!("Unsubscribed from trades for {}", instrument_id);
            } else {
                tracing::warn!("No active trade subscription found for {}", instrument_id);
            }

            Ok(())
        })
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            ensure_supported_bar_price_type(&bar_type)?;

            let cmd = cmd.with_bar_types(bar_type);
            tracing::debug!("Subscribing to bars for {}", bar_type);

            let client = self
                .ib_client
                .as_ref()
                .context("IB client not connected. Call connect() first")?;

            // Get instrument from provider
            let instrument_id = bar_type.instrument_id();
            if self.has_subscription(instrument_id, SubscriptionType::Bars(bar_type))? {
                tracing::debug!("Bar subscription already active for {}", bar_type);
                return Ok(());
            }

            let instrument = self
                .instrument_provider
                .find(&instrument_id)
                .context(format!("Instrument {instrument_id} not found in provider"))?;

            let prices = IbPriceConverter::for_instrument(
                &instrument,
                self.instrument_provider.get_price_magnifier(&instrument_id),
            );
            let size_precision = instrument.size_precision();

            // Convert instrument_id to IB contract
            let contract = self
                .instrument_provider
                .resolve_contract_for_instrument(instrument_id)
                .context("Failed to convert instrument_id to IB contract")?;

            let bar_type_str = bar_type.to_string();
            let data_sender = self.data_sender.clone();
            let clock = self.clock;
            let last_bars = Arc::clone(&self.last_bars);
            let bar_timeout_tasks = Arc::clone(&self.bar_timeout_tasks);
            let handle_revised_bars = self.config.handle_revised_bars;
            let use_rth = self.config.use_regular_trading_hours;
            let start_ns = parse_start_ns(cmd.params.as_ref());
            // Crypto (ZEROHASH/PAXOS) trade-price bars must request AGGTRADES, not
            // TRADES (TWS rejects TRADES for crypto, error 10299) - on BOTH the
            // realtime (reqRealTimeBars) and historical (reqHistoricalData) paths, per
            // the Java engine's whatToShowFor rule. Capture the flag before `contract`
            // is moved into the subscription task below.
            let is_crypto = is_crypto_contract(&contract);

            // Create subscription-specific cancellation token
            let subscription_token = self.cancellation_token.child_token();

            let subscription_id = next_subscription_id();
            lock(&self.subscriptions)?.insert(
                (instrument_id, SubscriptionType::Bars(bar_type)),
                SubscriptionInfo {
                    cancellation_token: subscription_token.clone(),
                    id: subscription_id,
                },
            );

            let guard = SubscriptionGuard {
                subscriptions: Arc::clone(&self.subscriptions),
                key: (instrument_id, SubscriptionType::Bars(bar_type)),
                id: subscription_id,
            };

            // Spawn subscription task
            let client_clone = client.as_arc().clone();
            let data_farm_state = Arc::clone(&self.data_farm_state);
            let stream_config = StreamConfig::new(self.client_id, &self.config);

            let task = async move {
                let result = if bar_type.spec().timedelta().as_secs() == 5 {
                    handle_realtime_bars_subscription(
                        client_clone,
                        contract,
                        bar_type,
                        bar_type_str,
                        instrument_id,
                        price_type_to_ib_realtime_what_to_show_for_security(
                            bar_type.spec().price_type,
                            is_crypto,
                        ),
                        prices,
                        size_precision,
                        data_sender,
                        clock,
                        last_bars,
                        bar_timeout_tasks,
                        handle_revised_bars,
                        use_rth,
                        subscription_token,
                        Arc::clone(&data_farm_state),
                        stream_config,
                    )
                    .await
                } else {
                    handle_historical_bars_subscription(
                        client_clone,
                        contract,
                        bar_type,
                        price_type_to_ib_what_to_show_for_security(
                            bar_type.spec().price_type,
                            is_crypto,
                        ),
                        prices,
                        size_precision,
                        use_rth,
                        start_ns,
                        data_sender,
                        handle_revised_bars,
                        clock,
                        subscription_token,
                        Arc::clone(&data_farm_state),
                        stream_config,
                    )
                    .await
                };

                if let Err(e) = result {
                    tracing::error!("Bars subscription error for {}: {:?}", bar_type, e);
                }

                guard.release();
            };

            self.session_tasks
                .spawn(task)
                .context("failed to register IB data subscription task")?;

            tracing::debug!("Real-time bars subscription started for {}", bar_type);
            Ok(())
        })
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        execute_bar_subscriptions(&cmd.bar_types, |bar_type| {
            tracing::debug!("Unsubscribing from bars for {}", bar_type);

            let instrument_id = bar_type.instrument_id();
            let mut subscriptions = lock(&self.subscriptions)?;

            if let Some(sub_info) =
                subscriptions.remove(&(instrument_id, SubscriptionType::Bars(bar_type)))
            {
                sub_info.cancellation_token.cancel();
                tracing::debug!("Unsubscribed from bars for {}", bar_type);
            } else {
                tracing::warn!("No active bar subscription found for {}", bar_type);
            }

            Ok(())
        })
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            let cmd = cmd.with_instrument_ids(instrument_id);
            tracing::debug!("Subscribing to book deltas for {}", instrument_id);

            if self.has_subscription(instrument_id, SubscriptionType::BookDeltas)? {
                tracing::debug!(
                    "Book delta subscription already active for {}",
                    instrument_id
                );
                return Ok(());
            }

            // Validate book type (IB doesn't support L3_MBO)
            if cmd.book_type == BookType::L3_MBO {
                tracing::error!(
                    "Cannot subscribe to order book deltas: L3_MBO data is not published by Interactive Brokers. Valid book types are L1_MBP, L2_MBP"
                );
                return Ok(());
            }

            let client = self
                .ib_client
                .as_ref()
                .context("IB client not connected. Call connect() first")?;

            // Get instrument from provider
            let instrument = self
                .instrument_provider
                .find(&instrument_id)
                .context(format!("Instrument {instrument_id} not found in provider"))?;

            // Book levels are not rounded to the increment: two IB levels could round to one price
            let prices = IbPriceConverter::new(instrument.price_precision())
                .with_price_magnifier(self.instrument_provider.get_price_magnifier(&instrument_id));
            let size_precision = instrument.size_precision();

            // Convert instrument_id to IB contract
            let contract = self
                .instrument_provider
                .resolve_contract_for_instrument(instrument_id)
                .context("Failed to convert instrument_id to IB contract")?;

            let data_sender = self.data_sender.clone();
            let clock = self.clock;

            // Create subscription-specific cancellation token
            let subscription_token = self.cancellation_token.child_token();

            // Get depth from command or default to 20 (Python default)
            let depth_rows = cmd.depth.map_or(20, |d| d.get() as i32);

            // Get is_smart_depth from params or default to true
            let is_smart_depth = cmd
                .params
                .as_ref()
                .and_then(|params| params.get_str("is_smart_depth"))
                .is_none_or(parse_bool_param_value);

            let subscription_id = next_subscription_id();
            lock(&self.subscriptions)?.insert(
                (instrument_id, SubscriptionType::BookDeltas),
                SubscriptionInfo {
                    cancellation_token: subscription_token.clone(),
                    id: subscription_id,
                },
            );

            let guard = SubscriptionGuard {
                subscriptions: Arc::clone(&self.subscriptions),
                key: (instrument_id, SubscriptionType::BookDeltas),
                id: subscription_id,
            };

            // Spawn subscription task
            let client_clone = client.as_arc().clone();
            let data_farm_state = Arc::clone(&self.data_farm_state);
            let stream_config = StreamConfig::new(self.client_id, &self.config);

            let task = async move {
                if let Err(e) = handle_market_depth_subscription(
                    client_clone,
                    contract,
                    instrument_id,
                    prices,
                    size_precision,
                    depth_rows,
                    is_smart_depth,
                    data_sender,
                    clock,
                    subscription_token,
                    data_farm_state,
                    stream_config,
                )
                .await
                {
                    tracing::error!(
                        "Market depth subscription error for {}: {:?}",
                        instrument_id,
                        e
                    );
                }

                guard.release();
            };

            self.session_tasks
                .spawn(task)
                .context("failed to register IB data subscription task")?;

            tracing::debug!("Market depth subscription started for {}", instrument_id);
            Ok(())
        })
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        execute_instrument_subscriptions(&cmd.instrument_ids, |instrument_id| {
            tracing::debug!("Unsubscribing from book deltas for {}", instrument_id);

            let mut subscriptions = lock(&self.subscriptions)?;

            if let Some(sub_info) =
                subscriptions.remove(&(instrument_id, SubscriptionType::BookDeltas))
            {
                sub_info.cancellation_token.cancel();
                tracing::debug!("Unsubscribed from book deltas for {}", instrument_id);
            } else {
                tracing::warn!(
                    "No active book delta subscription found for {}",
                    instrument_id
                );
            }

            Ok(())
        })
    }

    // Request handlers
    fn request_instrument(&self, cmd: RequestInstrument) -> anyhow::Result<()> {
        let instrument_id = cmd.single_instrument_id()?;

        tracing::debug!("Requesting instrument: {instrument_id}");

        let force_update = force_instrument_update_param(cmd.params.as_ref());

        // Get instrument from provider (or load if not found or force_update)
        let instrument = if force_update || self.instrument_provider.find(&instrument_id).is_none()
        {
            // Need to load instrument - spawn async task
            let client = self
                .ib_client
                .as_ref()
                .context("IB client not connected. Call connect() first")?;
            let bounded = cmd.start.is_some() || cmd.end.is_some();
            let instrument_provider = self.instrument_request_provider(bounded)?;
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
                )
                .await
                {
                    Ok(loaded) => loaded,
                    Err(e) => {
                        tracing::error!(
                            "Failed to fetch contract details for {}: {:?}",
                            instrument_id,
                            e
                        );
                        let reason =
                            format!("Failed to fetch contract details for {instrument_id}: {e:#}");

                        if let Err(e) = data_sender.send(request_failure(request_id, reason)) {
                            tracing::error!("Failed to send instrument request failure: {e}");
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
                    tracing::error!("Failed to send instrument response: {e}");
                }
            });

            // Return early, response will be sent async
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
            HistoryCoverage::Complete,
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
            tracing::error!("Failed to send instrument response: {e}");
        }

        Ok(())
    }

    fn request_instruments(&self, cmd: RequestInstruments) -> anyhow::Result<()> {
        tracing::debug!("Requesting all instruments for venue: {:?}", cmd.venue);

        let client = self
            .ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")?;

        let force_update = force_instrument_update_param(cmd.params.as_ref());

        // Check if ib_contracts parameter is provided for batch loading
        let mut contract_specs_to_load: Vec<serde_json::Value> = Vec::new();
        let mut failures = Vec::new();

        let ib_contracts = cmd
            .params
            .as_ref()
            .and_then(|params| params.get("ib_contracts"));
        let refresh_all = force_update && ib_contracts.is_none();
        if let Some(ib_contracts_value) = ib_contracts {
            match ib_contracts_value {
                serde_json::Value::Array(contract_specs) => {
                    tracing::debug!(
                        "Parsed {} structured contract specs from ib_contracts",
                        contract_specs.len()
                    );
                    contract_specs_to_load = contract_specs.clone();
                }
                serde_json::Value::String(ib_contracts_json_str) => {
                    match serde_json::from_str::<serde_json::Value>(ib_contracts_json_str) {
                        Ok(serde_json::Value::Array(contract_specs)) => {
                            tracing::debug!(
                                "Parsed {} contract specs from ib_contracts JSON",
                                contract_specs.len()
                            );
                            log::debug!("Parsed ib_contracts payload: {ib_contracts_json_str}");
                            contract_specs_to_load = contract_specs;
                        }
                        Ok(value) => {
                            tracing::warn!(
                                "Expected ib_contracts JSON array, received {}. Continuing without contracts",
                                value
                            );
                            failures.push(format!(
                                "Expected ib_contracts JSON array, received {value}"
                            ));
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Failed to parse ib_contracts JSON: {}. Continuing without contracts",
                                e
                            );
                            failures.push(format!("Failed to parse ib_contracts JSON: {e}"));
                        }
                    }
                }
                value => {
                    tracing::warn!(
                        "Expected ib_contracts array or JSON string, received {}. Continuing without contracts",
                        value
                    );
                    failures.push(format!(
                        "Expected ib_contracts array or JSON string, received {value}"
                    ));
                }
            }
        }

        // If force_update is requested or we need to batch load, spawn async task
        let instrument_provider = Arc::clone(&self.instrument_provider);
        let client_clone = client.as_arc().clone();
        let data_sender = self.data_sender.clone();
        let clock = self.clock;
        let request_id = cmd.request_id;
        let client_id = cmd.client_id.unwrap_or(self.client_id);
        let venue = cmd.venue.unwrap_or(*IB_VENUE);
        let params = cmd.params.clone();
        let start_nanos = cmd.start.map(datetime_to_unix_nanos);
        let end_nanos = cmd.end.map(datetime_to_unix_nanos);

        // Handle batch loading if contracts are provided or force_update is requested
        if !contract_specs_to_load.is_empty() || refresh_all {
            let live_provider = instrument_provider;
            let instrument_provider =
                self.instrument_request_provider(cmd.start.is_some() || cmd.end.is_some())?;

            self.spawn_command(async move {
                let mut failures = failures;
                let mut loaded_instrument_ids = Vec::new();
                let matches_venue = |id: &InstrumentId| cmd.venue.is_none_or(|venue| id.venue == venue);

                for contract_spec in contract_specs_to_load {
                    let contract =
                        match parse_requested_contract(&contract_spec)
                        {
                            Ok(contract) => contract,
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to parse IB contract spec {:?}: {}",
                                    contract_spec,
                                    e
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
                        contract.last_trade_date_or_contract_month.as_str()
                    );

                    let result = instrument_provider
                        .load_contract_spec_with_failures(
                            &client_clone,
                            &contract,
                            Some(&contract_spec),
                            force_update,
                        )
                        .await;

                    if let Err(e) = &result {
                        tracing::warn!(
                            "Failed to load IB contract spec {:?}: {}",
                            contract_spec,
                            e
                        );
                    }
                    failures.extend(contract_spec_failures(&contract_spec, &result));

                    if let Ok(load) = result {
                        loaded_instrument_ids.extend(load.instrument_ids);
                    }
                }

                if refresh_all {
                    let mut refreshed = instrument_provider
                        .refresh_instruments(&client_clone, &live_provider, cmd.venue).await;
                    loaded_instrument_ids.append(&mut refreshed.instrument_ids);
                    failures.append(&mut refreshed.failures);
                }

                loaded_instrument_ids.retain(matches_venue);
                let instruments = instrument_provider.find_all(&loaded_instrument_ids);
                let instruments_count = instruments.len();
                let coverage = instrument_window_coverage(
                    instruments_coverage(force_update, &failures), &instruments, cmd.start, cmd.end,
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
                    tracing::error!("Failed to send instruments response: {e}");
                } else {
                    tracing::debug!(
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
                Vec::new(),
                start_nanos,
                end_nanos,
                self.clock.get_time_ns(),
                cmd.params,
            ));
            let coverage = instruments_coverage(force_update, &failures);

            if let Err(e) = self
                .data_sender
                .send(history_event(cmd.request_id, response, coverage))
            {
                tracing::error!("Failed to send instruments response: {e}");
            } else {
                tracing::debug!("Successfully sent empty instruments response");
            }
        }

        Ok(())
    }

    fn request_quotes(&self, cmd: RequestQuotes) -> anyhow::Result<()> {
        let instrument_id = cmd.single_instrument_id()?;

        tracing::debug!("Requesting quotes for {instrument_id}");

        let client = self
            .ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")?;

        // Get instrument from provider
        let instrument = self
            .instrument_provider
            .find(&instrument_id)
            .context(format!("Instrument {instrument_id} not found in provider"))?;

        let prices = IbPriceConverter::for_instrument(
            &instrument,
            self.instrument_provider.get_price_magnifier(&instrument_id),
        );
        let size_precision = instrument.size_precision();

        // Convert instrument_id to IB contract
        let contract = self
            .instrument_provider
            .resolve_contract_for_instrument(instrument_id)
            .context("Failed to convert instrument_id to IB contract")?;

        let limit = cmd
            .limit
            .map(|limit| limit.get())
            .or_else(|| cmd.start.is_none().then_some(HISTORICAL_TICK_DEFAULT_LIMIT));
        let number_of_ticks = limit.unwrap_or(1000).min(1000) as i32;

        let data_sender = self.data_sender.clone();
        let clock = self.clock;
        let request_id = cmd.request_id;
        let client_id = cmd.client_id.unwrap_or(self.client_id);
        let params = cmd.params.clone();
        let start_nanos = cmd.start.map(datetime_to_unix_nanos);
        let end_nanos = cmd.end.map(datetime_to_unix_nanos);

        // Spawn async task to handle the request with pagination
        let client_clone = client.as_arc().clone();
        let start_nanos_clone = start_nanos;
        let end_nanos_clone = end_nanos;
        let cmd_start = cmd.start;
        let cmd_end = cmd.end;
        let use_regular_trading_hours = self.config.use_regular_trading_hours;
        let trading_hours = request_trading_hours(use_regular_trading_hours);

        self.spawn_command(async move {
            // Taken before the first fetch, which serves the end of the window
            let requested_at = clock.get_time_ns();
            let mut all_quotes = Vec::new();
            let mut failures = Vec::new();
            let mut outcome = None;
            // Work backwards from end_date, updating end to the earliest tick received
            let mut current_end_date = Some(historical_tick_request_end(
                cmd_end.unwrap_or_else(jiff::Timestamp::now),
            ));

            let current_start_date = cmd_start;

            loop {
                if !should_continue_historical_tick_pagination(
                    current_start_date,
                    current_end_date,
                    all_quotes.len(),
                    limit,
                ) {
                    break;
                }

                let current_end_ib = current_end_date.as_ref().map(jiff_to_ib_datetime);

                // Make request for this batch
                let mut builder = client_clone
                    .historical_ticks(&contract, number_of_ticks)
                    .trading_hours(trading_hours);

                // IB accepts start or end on reqHistoricalTicks, not both; backward
                // pagination anchors on the end and filters the start client-side.
                if let Some(end) = current_end_ib {
                    builder = builder.ending(end);
                }

                match builder.bid_ask(IgnoreSize::No).await {
                    Ok(subscription) => {
                        let mut batch_quotes = Vec::new();

                        let completion = read_historical_tick_page(
                            subscription,
                            |tick| tick.timestamp,
                            |tick_result| {
                                let (tick, ts_event) = match tick_result {
                                    Ok(tick) => tick,
                                    Err(e) => {
                                        let reason = format!(
                                            "Failed to read historical quote tick for {instrument_id}: {e}"
                                        );
                                        tracing::warn!("{reason}");
                                        failures.push(reason);
                                        return;
                                    }
                                };

                                let ts_init = ts_event;

                                match super::parse::parse_quote_tick(
                                    instrument_id,
                                    Some(tick.price_bid),
                                    Some(tick.price_ask),
                                    tick.size_bid,
                                    tick.size_ask,
                                    prices,
                                    size_precision,
                                    ts_event,
                                    ts_init,
                                ) {
                                    Ok(quote_tick) => batch_quotes.push(quote_tick),
                                    Err(e) => {
                                        tracing::warn!("Failed to parse quote tick: {:?}", e);
                                        failures.extend(tick_parse_failure(
                                            "quote",
                                            instrument_id,
                                            &e,
                                            ts_event,
                                            (start_nanos_clone, end_nanos_clone),
                                        ));
                                    }
                                }
                            },
                        )
                        .await;

                        let page = extend_historical_tick_batch(
                            &mut all_quotes,
                            batch_quotes,
                            current_start_date,
                            &mut current_end_date,
                            start_nanos_clone,
                            end_nanos_clone,
                            limit,
                            |quote| quote.ts_event,
                        );
                        outcome = Some(page);

                        if let Err(notice) = completion {
                            failures.push(notice.to_string());
                            break;
                        }

                        if page != TickPageOutcome::Continue {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            "Historical quotes request failed for {}: {:?}",
                            instrument_id,
                            e
                        );
                        failures.push(format!(
                            "Historical quotes request failed for {instrument_id}: {e:?}"
                        ));
                        break;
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
            let coverage =
                tick_coverage(start_nanos_clone, limit, outcome, final_window, &failures);

            if let Err(e) = data_sender.send(history_event(request_id, response, coverage)) {
                tracing::error!("Failed to send quotes response: {e}");
            } else {
                tracing::debug!(
                    "Successfully sent {} quotes for {}",
                    quotes_count,
                    instrument_id
                );
            }
        });

        Ok(())
    }

    fn request_trades(&self, cmd: RequestTrades) -> anyhow::Result<()> {
        let instrument_id = cmd.single_instrument_id()?;

        tracing::debug!("Requesting trades for {instrument_id}");

        let client = self
            .ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")?;

        // Get instrument from provider
        let instrument = self
            .instrument_provider
            .find(&instrument_id)
            .context(format!("Instrument {instrument_id} not found in provider"))?;

        // Check if instrument is a CurrencyPair (IB doesn't support trades for CurrencyPair)
        if matches!(instrument, InstrumentAny::CurrencyPair(_)) {
            let reason = format!(
                "Interactive Brokers does not support trades for CurrencyPair instruments: {instrument_id}"
            );

            if let Err(e) = self
                .data_sender
                .send(request_failure(cmd.request_id, reason))
            {
                tracing::error!("Failed to send trades request failure: {e}");
            }
            return Ok(());
        }

        let prices = IbPriceConverter::for_instrument(
            &instrument,
            self.instrument_provider.get_price_magnifier(&instrument_id),
        );
        let size_precision = instrument.size_precision();

        // Convert instrument_id to IB contract
        let contract = self
            .instrument_provider
            .resolve_contract_for_instrument(instrument_id)
            .context("Failed to convert instrument_id to IB contract")?;

        let limit = cmd
            .limit
            .map(|limit| limit.get())
            .or_else(|| cmd.start.is_none().then_some(HISTORICAL_TICK_DEFAULT_LIMIT));
        let number_of_ticks = limit.unwrap_or(1000).min(1000) as i32;

        let data_sender = self.data_sender.clone();
        let clock = self.clock;
        let request_id = cmd.request_id;
        let client_id = cmd.client_id.unwrap_or(self.client_id);
        let params = cmd.params.clone();
        let start_nanos = cmd.start.map(datetime_to_unix_nanos);
        let end_nanos = cmd.end.map(datetime_to_unix_nanos);

        // Spawn async task to handle the request with pagination
        let client_clone = client.as_arc().clone();
        let start_nanos_clone = start_nanos;
        let end_nanos_clone = end_nanos;
        let cmd_start = cmd.start;
        let cmd_end = cmd.end;
        let use_regular_trading_hours = self.config.use_regular_trading_hours;
        let trading_hours = request_trading_hours(use_regular_trading_hours);

        self.spawn_command(async move {
            // Taken before the first fetch, which serves the end of the window
            let requested_at = clock.get_time_ns();
            let mut all_trades = Vec::new();
            let mut failures = Vec::new();
            let mut outcome = None;
            // Work backwards from end_date, updating end to the earliest tick received
            let mut current_end_date = Some(historical_tick_request_end(
                cmd_end.unwrap_or_else(jiff::Timestamp::now),
            ));

            let current_start_date = cmd_start;

            loop {
                if !should_continue_historical_tick_pagination(
                    current_start_date,
                    current_end_date,
                    all_trades.len(),
                    limit,
                ) {
                    break;
                }

                let current_end_ib = current_end_date.as_ref().map(jiff_to_ib_datetime);

                // Make request for this batch
                let mut builder = client_clone
                    .historical_ticks(&contract, number_of_ticks)
                    .trading_hours(trading_hours);

                // IB accepts start or end on reqHistoricalTicks, not both; backward
                // pagination anchors on the end and filters the start client-side.
                if let Some(end) = current_end_ib {
                    builder = builder.ending(end);
                }

                match builder.trade().await {
                    Ok(subscription) => {
                        let mut batch_trades = Vec::new();

                        let completion = read_historical_tick_page(
                            subscription,
                            |tick| tick.timestamp,
                            |tick_result| {
                                let (tick, ts_event) = match tick_result {
                                    Ok(tick) => tick,
                                    Err(e) => {
                                        let reason = format!(
                                            "Failed to read historical trade tick for {instrument_id}: {e}"
                                        );
                                        tracing::warn!("{reason}");
                                        failures.push(reason);
                                        return;
                                    }
                                };

                                let ts_init = ts_event;

                                // Generate trade ID from exchange and special conditions if available
                                let trade_id = None;

                                let Some(size) = tick.size else {
                                    tracing::warn!(
                                        "Skipping historical trade tick with no size for {}",
                                        instrument_id
                                    );
                                    return;
                                };

                                // IB reports some trades with a zero size, which a Nautilus trade
                                // cannot hold; they are not part of the window
                                if size == 0.0 {
                                    tracing::debug!(
                                        "Skipping historical trade tick with zero size for {instrument_id}"
                                    );
                                    return;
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
                                    Ok(trade_tick) => batch_trades.push(trade_tick),
                                    Err(e) => {
                                        log_tick_parse_error("trade", instrument_id, &e);
                                        failures.extend(tick_parse_failure(
                                            "trade",
                                            instrument_id,
                                            &e,
                                            ts_event,
                                            (start_nanos_clone, end_nanos_clone),
                                        ));
                                    }
                                }
                            },
                        )
                        .await;

                        let page = extend_historical_tick_batch(
                            &mut all_trades,
                            batch_trades,
                            current_start_date,
                            &mut current_end_date,
                            start_nanos_clone,
                            end_nanos_clone,
                            limit,
                            |trade| trade.ts_event,
                        );
                        outcome = Some(page);

                        if let Err(notice) = completion {
                            failures.push(notice.to_string());
                            break;
                        }

                        if page != TickPageOutcome::Continue {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            "Historical trades request failed for {}: {:?}",
                            instrument_id,
                            e
                        );
                        failures.push(format!(
                            "Historical trades request failed for {instrument_id}: {e:?}"
                        ));
                        break;
                    }
                }
            }

            retain_historical_ticks_in_range(
                &mut all_trades,
                start_nanos_clone,
                end_nanos_clone,
                |trade| trade.ts_event,
            );

            all_trades.sort_by_key(|t| t.ts_event);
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
            let coverage =
                tick_coverage(start_nanos_clone, limit, outcome, final_window, &failures);

            if let Err(e) = data_sender.send(history_event(request_id, response, coverage)) {
                tracing::error!("Failed to send trades response: {e}");
            } else {
                tracing::debug!(
                    "Successfully sent {} trades for {}",
                    trades_count,
                    instrument_id
                );
            }
        });

        Ok(())
    }

    fn request_bars(&self, cmd: RequestBars) -> anyhow::Result<()> {
        let bar_type = cmd.single_bar_type()?;
        ensure_supported_bar_price_type(&bar_type)?;

        tracing::debug!("Requesting bars for {bar_type}");

        // Validate bar spec (only time-aggregated bars are supported)
        if !bar_type.spec().is_time_aggregated() {
            let reason = format!(
                "Cannot request {bar_type} bars: only time bars are aggregated by Interactive Brokers"
            );

            if let Err(e) = self
                .data_sender
                .send(request_failure(cmd.request_id, reason))
            {
                tracing::error!("Failed to send bars request failure: {e}");
            }
            return Ok(());
        }

        let client = self
            .ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")?;

        // Get instrument from provider
        let instrument_id = bar_type.instrument_id();
        let instrument = self
            .instrument_provider
            .find(&instrument_id)
            .context(format!("Instrument {instrument_id} not found in provider"))?;

        let prices = IbPriceConverter::for_instrument(
            &instrument,
            self.instrument_provider.get_price_magnifier(&instrument_id),
        );
        let size_precision = instrument.size_precision();

        // Convert instrument_id to IB contract
        let contract = self
            .instrument_provider
            .resolve_contract_for_instrument(instrument_id)
            .context("Failed to convert instrument_id to IB contract")?;

        // Convert bar type to IB formats
        let ib_bar_size = bar_type_to_ib_bar_size(&bar_type)
            .context("Failed to convert bar type to IB bar size")?;
        // Crypto trade-price bars require AGGTRADES (TWS rejects TRADES for crypto,
        // error 10299); mirror the Java engine's whatToShowFor rule.
        let is_crypto = is_crypto_contract(&contract);
        let ib_what_to_show =
            price_type_to_ib_what_to_show_for_security(bar_type.spec().price_type, is_crypto);

        // Omit the end date for continuous futures (IB error 10339).
        let is_continuous_future = contract.security_type == SecurityType::ContinuousFuture;
        let range = bar_request_range(cmd.start, cmd.end, None, is_continuous_future);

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
        let trading_hours = request_trading_hours(use_regular_trading_hours);

        self.spawn_command(async move {
            // Taken before the first fetch, which serves the end of the window
            let requested_at = clock.get_time_ns();

            let (mut all_bars, page_coverage) = match range {
                Some(range) => {
                    fetch_bar_window(
                        bar_type,
                        range.requests(&bar_type.spec()),
                        |bar_request| {
                            bar_request
                                .apply(client_clone.historical_data(&contract, ib_bar_size))
                                .what_to_show(ib_what_to_show)
                                .trading_hours(trading_hours)
                                .fetch()
                        },
                        |ib_bar| {
                            ib_bar_to_nautilus_bar(ib_bar, bar_type, prices, size_precision)
                                .map(|bar| range.contains(bar.ts_event).then_some(bar))
                        },
                    )
                    .await
                }
                None => (Vec::new(), HistoryCoverage::Unverified),
            };

            // Return aggregated results
            if all_bars.is_empty() {
                tracing::warn!("No bar data received for {}", bar_type);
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

            let response = DataResponse::Bars(BarsResponse::new(
                request_id,
                client_id,
                bar_type,
                all_bars,
                start_nanos,
                end_nanos,
                ts_init,
                params,
            ));
            let coverage = bar_coverage(
                range,
                limit,
                final_window,
                ib_serves_historical_price_type(bar_type.spec().price_type),
                page_coverage,
            );

            if let Err(e) = data_sender.send(history_event(request_id, response, coverage)) {
                tracing::error!("Failed to send bars response: {e}");
            } else {
                tracing::debug!("Successfully sent {bars_count} bars for {bar_type}");
            }
        });

        Ok(())
    }
}

impl InteractiveBrokersDataClient {
    fn instrument_request_provider(
        &self,
        bounded: bool,
    ) -> anyhow::Result<Arc<InteractiveBrokersInstrumentProvider>> {
        if bounded {
            let mut config = self.config.instrument_provider.clone();
            config.cache_path = None;
            Ok(Arc::new(InteractiveBrokersInstrumentProvider::new(config)?))
        } else {
            Ok(Arc::clone(&self.instrument_provider))
        }
    }

    fn has_subscription(
        &self,
        instrument_id: InstrumentId,
        subscription_type: SubscriptionType,
    ) -> anyhow::Result<bool> {
        let subscriptions = lock(&self.subscriptions)?;
        Ok(subscriptions.contains_key(&(instrument_id, subscription_type)))
    }

    fn clear_bar_tracking_state(&self) {
        if let Ok(mut tasks) = self.bar_timeout_tasks.try_lock() {
            for task in tasks.values_mut() {
                task.abort();
            }
        } else {
            tracing::warn!("Failed to lock IB bar timeout tasks for cleanup");
        }

        if let Ok(mut last_bars) = self.last_bars.try_lock() {
            last_bars.clear();
        } else {
            tracing::warn!("Failed to lock IB last bars for cleanup");
        }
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
        tracing::debug!("Subscribing to quotes for {instrument_id}");

        if self.has_subscription(instrument_id, SubscriptionType::Quotes)? {
            tracing::debug!("Quote subscription already active for {instrument_id}");
            return Ok(());
        }

        let client = self
            .ib_client
            .as_ref()
            .context("IB client not connected. Call connect() first")?;

        // Get instrument from provider
        let instrument = self
            .instrument_provider
            .find(&instrument_id)
            .context(format!("Instrument {instrument_id} not found in provider"))?;

        let prices = IbPriceConverter::for_instrument(
            &instrument,
            self.instrument_provider.get_price_magnifier(&instrument_id),
        );
        let size_precision = instrument.size_precision();

        // Convert instrument_id to IB contract
        let contract = self
            .instrument_provider
            .resolve_contract_for_instrument(instrument_id)
            .context("Failed to convert instrument_id to IB contract")?;

        // Check if contract is BAG (spread) or if batch_quotes parameter is set
        // BAG contracts have SecurityType::Spread or combo_legs populated
        let is_bag = matches!(
            contract.security_type,
            ibapi::contracts::SecurityType::Spread
        ) || !contract.combo_legs.is_empty();
        let batch_quotes = cmd
            .params
            .as_ref()
            .and_then(|params| params.get_str("batch_quotes"))
            .map_or(self.config.batch_quotes, parse_bool_param_value);

        let use_market_data = is_bag || batch_quotes;

        let data_sender = self.data_sender.clone();
        let quote_cache = Arc::clone(&self.quote_cache);
        let clock = self.clock;

        let subscription_token = self.cancellation_token.child_token();

        // Record the subscription before spawning so a fast-failing task cannot
        // finish before its registry entry exists.
        let subscription_id = next_subscription_id();
        lock(&self.subscriptions)?.insert(
            (instrument_id, SubscriptionType::Quotes),
            SubscriptionInfo {
                cancellation_token: subscription_token.clone(),
                id: subscription_id,
            },
        );

        let guard = SubscriptionGuard {
            subscriptions: Arc::clone(&self.subscriptions),
            key: (instrument_id, SubscriptionType::Quotes),
            id: subscription_id,
        };

        // Spawn subscription task
        let client_clone = client.as_arc().clone();
        let ignore_size_updates = self.config.ignore_quote_tick_size_updates;
        let data_farm_state = Arc::clone(&self.data_farm_state);
        let stream_config = StreamConfig::new(self.client_id, &self.config);

        let task = async move {
            if use_market_data {
                // Use market_data (reqMktData) for BAG contracts or when batch_quotes is requested
                tracing::debug!(
                    "Using market_data subscription for {} (BAG: {}, batch_quotes: {})",
                    instrument_id,
                    is_bag,
                    batch_quotes
                );

                if let Err(e) = handle_quote_subscription(
                    client_clone,
                    contract,
                    instrument_id,
                    prices,
                    size_precision,
                    data_sender,
                    quote_cache,
                    clock,
                    subscription_token,
                    ignore_size_updates,
                    Arc::clone(&data_farm_state),
                    stream_config,
                )
                .await
                {
                    tracing::error!("Quote subscription error for {}: {:?}", instrument_id, e);
                }
            } else {
                // Try tick_by_tick_bid_ask first for regular contracts (better performance)
                // Fallback to market_data if it fails (e.g., for BAG contracts not detected upfront)
                tracing::debug!(
                    "Attempting tick_by_tick_bid_ask subscription for {}",
                    instrument_id
                );

                match handle_tick_by_tick_quote_subscription(
                    client_clone.clone(),
                    contract.clone(),
                    instrument_id,
                    prices,
                    size_precision,
                    data_sender.clone(),
                    clock,
                    subscription_token.clone(),
                    Arc::clone(&data_farm_state),
                    stream_config,
                )
                .await
                {
                    Ok(()) => {
                        // Success - subscription is active
                    }
                    Err(e) => {
                        tracing::warn!(
                            "tick_by_tick_bid_ask failed for {} (may be BAG contract), falling back to market_data: {:?}",
                            instrument_id,
                            e
                        );

                        // Fallback to market_data (reqMktData) - works for BAG contracts
                        if let Err(fallback_err) = handle_quote_subscription(
                            client_clone,
                            contract,
                            instrument_id,
                            prices,
                            size_precision,
                            data_sender,
                            quote_cache,
                            clock,
                            subscription_token,
                            ignore_size_updates,
                            Arc::clone(&data_farm_state),
                            stream_config,
                        )
                        .await
                        {
                            tracing::error!(
                                "Quote subscription fallback also failed for {}: {:?}",
                                instrument_id,
                                fallback_err
                            );
                        } else {
                            tracing::debug!(
                                "Successfully subscribed to {} using market_data fallback",
                                instrument_id
                            );
                        }
                    }
                }
            }

            guard.release();
        };

        self.session_tasks
            .spawn(task)
            .context("failed to register IB data subscription task")?;

        tracing::debug!(
            "Quote subscription started for {instrument_id} (method: {})",
            if use_market_data {
                "market_data"
            } else {
                "tick_by_tick_bid_ask"
            }
        );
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
) -> anyhow::Result<ContractSpecLoad> {
    let loaded = instrument_provider
        .load_instrument_with_failures(client, instrument_id, refresh_from, filters)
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
                tracing::error!("Failed to send spread leg instrument: {e}");
            }
        }
    }

    Ok(loaded)
}

/// Whether an IB historical or instrument request returned everything it asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HistoryCoverage {
    /// The response holds the whole requested window, or every requested instrument.
    Complete,
    /// A request, a stream item, or a row failed, so the response may miss part of the request.
    Failed(String),
    /// The window cannot be confirmed: no start was given, a limit ended the request, or IB
    /// returned nothing back to the start.
    Unverified,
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
}

/// Checks tick timestamps before they can move the page cursor. The reader receives usable ticks
/// and row or stream errors. A lag notice stops the page so earlier ticks can still be returned.
async fn read_historical_tick_page<T>(
    mut subscription: impl Stream<Item = Result<SubscriptionItem<T>, ibapi::Error>> + Unpin,
    timestamp: impl Fn(&T) -> time::OffsetDateTime,
    mut receive: impl FnMut(anyhow::Result<(T, UnixNanos)>),
) -> Result<(), ibapi::Notice> {
    while let Some(item) = subscription.next().await {
        match item {
            Ok(SubscriptionItem::Data(tick)) => {
                let ts_event = historical_timestamp_to_unix_nanos(timestamp(&tick).into());
                receive(ts_event.map(|ts_event| (tick, ts_event)));
            }
            Ok(SubscriptionItem::Notice(notice)) if notice.code == ibapi::SUBSCRIPTION_LAG_CODE => {
                return Err(notice);
            }
            Ok(SubscriptionItem::Notice(notice)) => {
                tracing::warn!("IB historical tick notice: {notice}");
            }
            Err(e) => receive(Err(e.into())),
        }
    }
    Ok(())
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
    outcome: Option<TickPageOutcome>,
    final_window: bool,
    failures: &[String],
) -> HistoryCoverage {
    let coverage = if final_window
        && start.is_some()
        && limit.is_none()
        && outcome == Some(TickPageOutcome::ReachedStart)
    {
        HistoryCoverage::Complete
    } else {
        HistoryCoverage::Unverified
    };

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
    match (range, page_coverage) {
        (Some(BarRequestRange::Between(..)), coverage)
            if final_window && price_type_served && limit.is_none() =>
        {
            coverage
        }
        (_, failed @ HistoryCoverage::Failed(_)) => failed,
        _ => HistoryCoverage::Unverified,
    }
}

/// IB also uses code 162 for other HMDS errors, including pacing and permission failures.
fn is_empty_bar_page(notice: &ibapi::Notice) -> bool {
    let message = notice
        .message
        .strip_prefix("Historical Market Data Service error message:")
        .unwrap_or(&notice.message)
        .trim();
    notice.code == 162 && message.split(':').next() == Some("HMDS query returned no data")
}

/// Returns the bars of the IB requests fetching a bars window, and their coverage.
///
/// `fetch` runs one request; each request keeps the bars IB stamps within its own bounds (see
/// [`BarRequest::keeps`]), and `convert` turns an IB bar into a Nautilus bar, or `None` when the
/// bar falls outside the window. An explicit no-data notice allows paging to continue but leaves
/// the bounds unverified, as does an end marker reporting shorter bounds. A failed fetch or
/// missing end marker stops pagination. Usable rows from all returned pages stay in the response.
async fn fetch_bar_window<F, Fut>(
    bar_type: BarType,
    requests: Vec<BarRequest>,
    mut fetch: F,
    mut convert: impl FnMut(&ibapi::market_data::historical::Bar) -> anyhow::Result<Option<Bar>>,
) -> (Vec<Bar>, HistoryCoverage)
where
    F: FnMut(BarRequest) -> Fut,
    Fut: std::future::Future<
            Output = Result<ibapi::market_data::historical::HistoricalData, ibapi::Error>,
        >,
{
    let mut bars = Vec::new();
    let mut failures = Vec::new();
    let mut coverage = HistoryCoverage::Complete;

    for bar_request in requests {
        let historical_data = match fetch(bar_request).await {
            Ok(historical_data) => historical_data,
            Err(ibapi::Error::Notice(notice)) if is_empty_bar_page(&notice) => {
                coverage = HistoryCoverage::Unverified;
                continue;
            }
            Err(e) => {
                tracing::warn!(
                    "Historical data request failed for {bar_type} over {bar_request:?}: {e}"
                );
                failures.push(format!(
                    "Historical data request failed for {bar_type} over {bar_request:?}: {e}"
                ));
                break;
            }
        };

        for ib_bar in &historical_data.bars {
            let result = match bar_request.keeps(ib_bar) {
                Ok(true) => convert(ib_bar),
                Ok(false) => continue,
                Err(e) => Err(e),
            };

            match result {
                Ok(Some(bar)) => bars.push(bar),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Failed to convert IB bar to Nautilus bar: {e:?}");
                    failures.push(format!("Failed to convert IB bar for {bar_type}: {e}"));
                }
            }
        }

        let (start, end) = (historical_data.start, historical_data.end);
        // ibapi leaves both bounds at the epoch if the end marker never arrives
        if start == time::OffsetDateTime::UNIX_EPOCH && end == time::OffsetDateTime::UNIX_EPOCH {
            let failure = format!(
                "Historical data download for {bar_type} over {bar_request:?} ended before IB sent HistoricalDataEnd"
            );
            tracing::warn!("{failure}");
            failures.push(failure);
            break;
        }

        if let BarRequest::Between(from, to) = bar_request
            && (start.unix_timestamp_nanos() > from.as_nanosecond()
                || end.unix_timestamp_nanos() < to.as_nanosecond())
        {
            tracing::debug!(
                "HistoricalDataEnd for {bar_type} covered {start} to {end}, requested {from} to {to}"
            );
            coverage = HistoryCoverage::Unverified;
        }
    }

    (bars, HistoryCoverage::unless_failed(&failures, coverage))
}

// Successful IB replies do not certify coverage for catalog write-back
fn history_event(
    request_id: UUID4,
    response: DataResponse,
    coverage: HistoryCoverage,
) -> DataEvent {
    match coverage {
        HistoryCoverage::Failed(reason) => DataEvent::RequestFailed(DataRequestFailed {
            request_id,
            reason,
            response: Some(response),
        }),
        HistoryCoverage::Complete | HistoryCoverage::Unverified => DataEvent::Response(response),
    }
}

/// The event that fails a request which has nothing to return.
fn request_failure(request_id: UUID4, reason: String) -> DataEvent {
    DataEvent::RequestFailed(DataRequestFailed {
        request_id,
        reason,
        response: None,
    })
}

/// How long after a window's end IB's data for it counts as final: IB still adds ticks to the
/// current second and builds the current bar, and its historical data can lag the market.
const HISTORY_SETTLE_DELAY_NS: u64 = 60_000_000_000;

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

// TWS returns current definitions even for a historical request. Keep them available to
// the caller, but only allow write-back when every returned definition is in its window.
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
        return HistoryCoverage::Unverified;
    }
    coverage
}

/// Returns the coverage of an instruments request that failed with `failures`, if any.
///
/// A forced refresh follows the caller's selectors or the known IDs in the live provider;
/// refreshing these definitions does not establish coverage of the whole venue.
fn instruments_coverage(force_update: bool, failures: &[String]) -> HistoryCoverage {
    let coverage = if force_update {
        HistoryCoverage::Unverified
    } else {
        HistoryCoverage::Complete
    };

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
    // The provider builds a generic spread locally from the refreshed legs
    if force_update && is_spread_instrument_id(&instrument_id) {
        return HistoryCoverage::Unverified;
    }
    HistoryCoverage::Complete
}

#[cfg(test)]
mod tests {
    use ibapi::market_data::historical::Duration as IBDuration;
    use nautilus_common::live::get_runtime;
    use nautilus_model::{
        enums::OptionKind,
        types::{Price, Quantity},
    };
    use rstest::rstest;

    use super::*;
    use crate::{
        common::consts::IB_CLIENT_ID,
        data::convert::ib_bar_timestamp_to_unix_nanos,
        stubs::{IbExchange, with_ib_replay},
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

    #[rstest]
    fn test_stop_retains_bar_timeout_handle_until_async_finish() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);

        let config = InteractiveBrokersDataClientConfig::default();

        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        let bar_type = "AAPL.NASDAQ-1-MINUTE-LAST-EXTERNAL".to_string();

        let task = get_runtime().spawn(async {
            std::future::pending::<()>().await;
        });

        get_runtime().block_on(async {
            client
                .bar_timeout_tasks
                .lock()
                .await
                .insert(bar_type.clone(), TaskSlot::from_handle(task));
            client.last_bars.lock().await.insert(
                bar_type.clone(),
                ibapi::market_data::realtime::Bar {
                    date: time::OffsetDateTime::from_unix_timestamp(1).unwrap(),
                    open: 1.0,
                    high: 1.0,
                    low: 1.0,
                    close: 1.0,
                    volume: 1.0,
                    wap: 1.0,
                    count: 1,
                },
            );
        });

        client.stop().unwrap();

        get_runtime().block_on(async {
            assert_eq!(client.bar_timeout_tasks.lock().await.len(), 1);
            assert!(client.last_bars.lock().await.is_empty());

            client
                .prepare_task_groups()
                .await
                .expect("finish stopped task generation");

            assert!(client.bar_timeout_tasks.lock().await.is_empty());
        });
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
    #[case::unverified(HistoryCoverage::Unverified)]
    fn test_history_event_follows_coverage(#[case] coverage: HistoryCoverage) {
        let request_id = UUID4::new();
        let event = history_event(request_id, quotes_response(request_id), coverage.clone());
        match (coverage, event) {
            (HistoryCoverage::Failed(reason), DataEvent::RequestFailed(failure)) => {
                assert_eq!(failure.request_id, request_id);
                assert_eq!(failure.reason, reason);
                assert!(failure.response.is_some());
            }
            (
                HistoryCoverage::Complete | HistoryCoverage::Unverified,
                DataEvent::Response(DataResponse::Quotes(response)),
            ) => assert_eq!(response.correlation_id, request_id),
            (coverage, event) => panic!("{coverage:?} gave {event:?}"),
        }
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
    #[tokio::test]
    async fn test_historical_tick_page_rejects_invalid_timestamps_before_paging() {
        let times = [90, 0, -1, 18_446_744_074, 120];
        let stream = futures_util::stream::iter(times.map(|second| {
            let time = time::OffsetDateTime::from_unix_timestamp(second).unwrap();
            Ok(SubscriptionItem::Data(time))
        }));
        let mut ticks = Vec::new();
        let mut failures = Vec::new();
        read_historical_tick_page(
            stream,
            |time| *time,
            |item| match item {
                Ok((_, ts_event)) => ticks.push(ts_event),
                Err(e) => failures.push(e.to_string()),
            },
        )
        .await
        .unwrap();

        let start = jiff::Timestamp::from_second(60).unwrap();
        let mut end = Some(jiff::Timestamp::from_second(180).unwrap());
        let mut all_ticks = Vec::new();
        let page = extend_historical_tick_batch(
            &mut all_ticks,
            ticks,
            Some(start),
            &mut end,
            None,
            None,
            None,
            |tick| *tick,
        );

        assert_eq!(page, TickPageOutcome::Continue);
        assert_eq!(end.unwrap().as_second(), 90);
        assert_eq!(
            all_ticks,
            [90_000_000_000, 120_000_000_000].map(UnixNanos::from)
        );
        assert_eq!(failures.len(), 3);
    }

    #[rstest]
    #[case::lag_after_tick(ibapi::SUBSCRIPTION_LAG_CODE, &[1], true)]
    #[case::farm_notice(2108, &[1, 2], false)]
    #[tokio::test]
    async fn test_historical_tick_page_notice(
        #[case] code: i32,
        #[case] expected_ticks: &[i64],
        #[case] failed: bool,
    ) {
        let notice = ibapi::Notice {
            request_id: None,
            code,
            message: "test notice".into(),
            error_time: None,
            advanced_order_reject_json: String::new(),
        };
        let stream = futures_util::stream::iter([
            Ok(SubscriptionItem::Data(1_i64)),
            Ok(SubscriptionItem::Notice(notice)),
            Ok(SubscriptionItem::Data(2)),
        ]);
        let mut ticks = Vec::new();
        let completion = read_historical_tick_page(
            stream,
            |second| time::OffsetDateTime::from_unix_timestamp(*second).unwrap(),
            |item| ticks.push(item.unwrap().0),
        )
        .await;
        assert_eq!(ticks, expected_ticks);
        assert_eq!(
            completion.err().map(|notice| notice.code),
            failed.then_some(code)
        );
    }

    #[rstest]
    #[case::reached_start(true, None, Some(TickPageOutcome::ReachedStart), true, &[], HistoryCoverage::Complete)]
    #[case::window_not_final(true, None, Some(TickPageOutcome::ReachedStart), false, &[], HistoryCoverage::Unverified)]
    #[case::failure_wins(true, None, Some(TickPageOutcome::ReachedStart), true, &["stream error"], HistoryCoverage::Failed("stream error".to_string()))]
    #[case::failure_in_open_window(true, None, Some(TickPageOutcome::ReachedStart), false, &["stream error"], HistoryCoverage::Failed("stream error".to_string()))]
    #[case::failure_without_start(false, None, Some(TickPageOutcome::Empty), true, &["request failed"], HistoryCoverage::Failed("request failed".to_string()))]
    #[case::no_start(false, None, Some(TickPageOutcome::Empty), true, &[], HistoryCoverage::Unverified)]
    #[case::limit(true, Some(10), Some(TickPageOutcome::ReachedStart), true, &[], HistoryCoverage::Unverified)]
    #[case::limit_reached(true, None, Some(TickPageOutcome::LimitReached), true, &[], HistoryCoverage::Unverified)]
    #[case::nothing_older(true, None, Some(TickPageOutcome::Empty), true, &[], HistoryCoverage::Unverified)]
    #[case::stalled(true, None, Some(TickPageOutcome::Stalled), true, &[], HistoryCoverage::Unverified)]
    #[case::no_page(true, None, None, true, &[], HistoryCoverage::Unverified)]
    fn test_tick_coverage(
        #[case] has_start: bool,
        #[case] limit: Option<usize>,
        #[case] outcome: Option<TickPageOutcome>,
        #[case] final_window: bool,
        #[case] failures: &[&str],
        #[case] expected: HistoryCoverage,
    ) {
        let start = has_start.then(|| UnixNanos::from(1_000_000_000));
        let failures: Vec<String> = failures.iter().map(ToString::to_string).collect();

        assert_eq!(
            tick_coverage(start, limit, outcome, final_window, &failures),
            expected
        );
    }

    #[rstest]
    #[case::between(
        Some(between_range()),
        None,
        true,
        true,
        HistoryCoverage::Complete,
        HistoryCoverage::Complete
    )]
    #[case::window_not_final(
        Some(between_range()),
        None,
        false,
        true,
        HistoryCoverage::Complete,
        HistoryCoverage::Unverified
    )]
    #[case::price_type_ib_does_not_serve(
        Some(between_range()),
        None,
        true,
        false,
        HistoryCoverage::Complete,
        HistoryCoverage::Unverified
    )]
    #[case::between_failed(
        Some(between_range()),
        None,
        true,
        true,
        HistoryCoverage::Failed("request failed".into()),
        HistoryCoverage::Failed("request failed".to_string())
    )]
    #[case::limit(
        Some(between_range()),
        Some(10),
        true,
        true,
        HistoryCoverage::Complete,
        HistoryCoverage::Unverified
    )]
    #[case::duration(
        Some(BarRequestRange::Ending(None, IBDuration::days(1))),
        None,
        true,
        true,
        HistoryCoverage::Complete,
        HistoryCoverage::Unverified
    )]
    #[case::empty_window(
        None,
        None,
        true,
        true,
        HistoryCoverage::Complete,
        HistoryCoverage::Unverified
    )]
    fn test_bar_coverage(
        #[case] range: Option<BarRequestRange>,
        #[case] limit: Option<usize>,
        #[case] final_window: bool,
        #[case] price_type_served: bool,
        #[case] page_coverage: HistoryCoverage,
        #[case] expected: HistoryCoverage,
    ) {
        assert_eq!(
            bar_coverage(range, limit, final_window, price_type_served, page_coverage),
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
    fn test_bar_settle_delay_covers_a_bar_longer_than_the_history_delay() {
        let hour_bars = BarType::from("AAPL.NASDAQ-1-HOUR-LAST-EXTERNAL");
        let second_bars = BarType::from("AAPL.NASDAQ-1-SECOND-LAST-EXTERNAL");

        assert_eq!(bar_settle_delay(&hour_bars), 3_600_000_000_000);
        assert_eq!(bar_settle_delay(&second_bars), HISTORY_SETTLE_DELAY_NS);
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
                UnixNanos::new(1000),
                (None, None)
            ),
            None
        );
        assert_eq!(
            tick_parse_failure(
                "trade",
                instrument_id,
                &invalid_size,
                UnixNanos::new(1000),
                (None, None)
            ),
            Some(
                "Failed to parse IB trade tick for AAPL.NASDAQ: invalid quantity size=-1"
                    .to_string()
            )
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
        let client = crate::common::shared_client::get_or_connect("127.0.0.1", port, 7, 5, None)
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
        provider.insert_test_instrument(option.into(), 12345, 1);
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
            under_symbol: "ESTX50".to_string(),
            under_security_type: "IND".to_string(),
            ..Default::default()
        };
        let cached =
            crate::providers::parse::parse_ib_contract_to_instrument(&details, id).unwrap();
        assert_eq!(provider.add_cached_instruments([cached]), 1);
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider.clone()).unwrap();
        let mut exchanges: Vec<IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/eurex_option_refresh_responses.json"
        ))
        .unwrap();
        crate::stubs::check_ib_request_bodies(&mut exchanges, "eurex_option_refresh");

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
            DataEvent::Response(DataResponse::Instrument(row)) if single && matching_row => {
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
            HistoryCoverage::Unverified,
        );
        let failure = HistoryCoverage::Failed("contract fetch failed".into());
        assert_eq!(
            instrument_window_coverage(failure.clone(), &rows, None, end),
            failure
        );
    }

    #[rstest]
    #[case::before_start(Some(101), None)]
    #[case::after_end(None, Some(99))]
    #[case::inclusive_bounds(Some(100), Some(100))]
    #[tokio::test]
    async fn test_cached_instrument_is_returned_without_catalog_write_back(
        #[case] start: Option<i128>,
        #[case] end: Option<i128>,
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
        let event = receiver.try_recv().unwrap();
        match event {
            DataEvent::Response(DataResponse::Instrument(response)) => {
                assert_eq!(response.data.id(), id);
            }
            other => panic!("unexpected instrument event: {other:?}"),
        }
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
            DataEvent::Response(response) if invalid_key.is_none() => Some(response),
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

    #[rstest]
    #[case::trades_of_a_currency_pair(
        "Interactive Brokers does not support trades for CurrencyPair instruments: USD/JPY.IDEALPRO",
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
    #[tokio::test]
    async fn test_refused_request_fails_its_request(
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
        provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
        provider.insert_test_instrument(usdjpy_idealpro().into(), 1_234, 1);
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        let mut exchanges: Vec<IbExchange> =
            serde_json::from_str(include_str!("../../test_data/option_chain_responses.json"))
                .unwrap();
        exchanges.truncate(1);
        let (ib, done_tx, server) = instrument_replay_connection(exchanges).await;
        client.ib_client = Some(ib);

        let request_id = UUID4::new();
        request(&client, request_id).unwrap();
        let event = receiver.try_recv();
        client.ib_client.as_ref().unwrap().disconnect().await;
        done_tx.send(()).unwrap();
        server.await.unwrap();

        match event {
            Ok(DataEvent::RequestFailed(failure)) => {
                assert_eq!(failure.request_id, request_id);
                assert_eq!(failure.reason, expected_reason);
                assert!(failure.response.is_none());
            }
            other => panic!("expected a failed request, was {other:?}"),
        }
    }

    // A request whose start equals its end asks for the bar that closes then, as the old contract
    // of a continuous future is asked at the roll
    #[rstest]
    #[tokio::test]
    async fn test_request_bars_with_start_at_end_returns_the_bar_closing_then() {
        use nautilus_model::instruments::stubs::equity_aapl;

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        nautilus_common::live::runner::replace_data_event_sender(sender);
        let config = InteractiveBrokersDataClientConfig::default();
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(config.instrument_provider.clone()).unwrap(),
        );
        provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
        let mut client =
            InteractiveBrokersDataClient::new(*IB_CLIENT_ID, config, provider).unwrap();
        // The handshake and one page, whose bars open at 12:15 and 12:35
        let mut exchanges: Vec<IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/historical_bar_responses.json"
        ))
        .unwrap();
        exchanges.truncate(2);
        let (ib, done_tx, server) = instrument_replay_connection(exchanges).await;
        client.ib_client = Some(ib);
        let bar_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
        let close = "2026-09-24T12:16:00Z".parse::<jiff::Timestamp>().unwrap();

        client
            .request_bars(RequestBars::new(
                bar_type,
                Some(close),
                Some(close),
                None,
                Some(*IB_CLIENT_ID),
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        let DataEvent::Response(DataResponse::Bars(response)) = event else {
            panic!("expected a bars response, was {event:?}");
        };
        let times: Vec<_> = response.data.iter().map(|bar| bar.ts_event).collect();
        assert_eq!(times, vec![datetime_to_unix_nanos(close)]);

        client.ib_client.as_ref().unwrap().disconnect().await;
        done_tx.send(()).unwrap();
        server.await.unwrap();
    }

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
    #[case::rebuilt_spread("(1)AAPL___((2))MSFT.NASDAQ", true, &["(1)AAPL___((2))MSFT.NASDAQ"], HistoryCoverage::Unverified)]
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

    const BAR_TYPE: &str = "AAPL.NASDAQ-1-MINUTE-LAST-EXTERNAL";

    /// An IB download of `bars` bars, ended with `HistoricalDataEnd` over `[start, end]`
    /// seconds, or cut before it when both are zero.
    fn ib_download(
        start: i64,
        end: i64,
        bars: i64,
    ) -> ibapi::market_data::historical::HistoricalData {
        let at = |second: i64| time::OffsetDateTime::from_unix_timestamp(second).unwrap();
        ibapi::market_data::historical::HistoricalData {
            start: at(start),
            end: at(end),
            bars: (1..=bars)
                .map(|i| ibapi::market_data::historical::Bar {
                    date: ibapi::market_data::historical::BarTimestamp::DateTime(at(60 * i)),
                    open: 1.0,
                    high: 1.0,
                    low: 1.0,
                    close: 1.0,
                    volume: 1.0,
                    wap: 1.0,
                    count: 1,
                })
                .collect(),
        }
    }

    /// Runs [`fetch_bar_window`] over one request per download, converting the IB bars in turn
    /// and failing the conversions numbered in `bad_bars`.
    fn run_bar_window(
        downloads: Vec<Result<ibapi::market_data::historical::HistoricalData, ibapi::Error>>,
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
                async move { download }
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
                "Historical data request failed for {BAR_TYPE} over {:?}: UnexpectedEndOfStream",
                BarRequest::Ending(None, IBDuration::days(1))
            ))
        );
    }

    fn ib_bar_notice(code: i32, message: &str) -> ibapi::Error {
        ibapi::Error::Notice(ibapi::Notice {
            request_id: Some(1),
            code,
            message: message.into(),
            error_time: None,
            advanced_order_reject_json: String::new(),
        })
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
            HistoryCoverage::Unverified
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
            assert_eq!(coverage, HistoryCoverage::Unverified);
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
                "Historical data download for {BAR_TYPE} over {:?} ended before IB sent HistoricalDataEnd",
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
        let requests = range.requests(&bar_type.spec());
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
                |request| request.apply(ib.historical_data(&contract, size)).fetch(),
                |bar| ib_bar_to_nautilus_bar(bar, bar_type, IbPriceConverter::new(2), 0).map(Some),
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
        assert_eq!(coverage, HistoryCoverage::Unverified);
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
        download.bars[1].volume = volume;

        let (bars, coverage) = get_runtime().block_on(fetch_bar_window(
            bar_type,
            range.requests(&bar_type.spec()),
            |_| std::future::ready(Ok(download.clone())),
            |bar| ib_bar_to_nautilus_bar(bar, bar_type, IbPriceConverter::new(2), 0).map(Some),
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
            |_| async { Ok(ib_download(start, end, 4)) },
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
    #[case::complete(false, &[], HistoryCoverage::Complete)]
    #[case::forced_refresh(true, &[], HistoryCoverage::Unverified)]
    #[case::failed(
        false,
        &["spec failed"],
        HistoryCoverage::Failed("spec failed".to_string())
    )]
    #[case::forced_refresh_failed(
        true,
        &["spec failed"],
        HistoryCoverage::Failed("spec failed".to_string())
    )]
    fn test_instruments_coverage(
        #[case] force_update: bool,
        #[case] failures: &[&str],
        #[case] expected: HistoryCoverage,
    ) {
        let failures: Vec<String> = failures.iter().map(ToString::to_string).collect();

        assert_eq!(instruments_coverage(force_update, &failures), expected);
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
}
