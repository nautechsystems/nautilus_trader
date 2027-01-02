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

//! Live execution client implementation for the Coinbase Advanced Trade adapter.

mod reports;

use std::{
    borrow::Cow,
    collections::hash_map::Entry,
    future::{Future, poll_fn},
    sync::{Arc, Weak},
    task::Poll,
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use nautilus_common::{
    cache::fifo::FifoCacheMap,
    clients::ExecutionClient,
    config::{ConfigError, check_range},
    factories::OrderEventFactory,
    live::{runner::get_exec_event_sender, sender::EventSender},
    messages::{
        ExecutionEvent, ExecutionReport,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
            GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
            ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
        },
    },
    msgbus::{self, InstrumentSubscription, TypedHandler, switchboard::get_instruments_pattern},
};
use nautilus_core::{
    AtomicMap, DurationNanos, Params, UUID4, UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControl,
    execution::failure::CommandFailure,
    task::{TaskGroup, TaskGroupGuard},
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{AccountType, OmsType, OrderStatus, OrderType, TimeInForce, TriggerType},
    events::{OrderDeniedReason, OrderEventAny, OrderFilled, OrderUpdated},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId, TraderId,
        Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, MarginBalance, Price, Quantity},
};
use nautilus_network::{backoff::ExponentialBackoff, retry::RetryConfig};
use parking_lot::{Mutex, MutexGuard};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        consts::COINBASE_VENUE,
        credential::CoinbaseCredential,
        enums::{CoinbaseOrderStatus, CoinbaseProductType, CoinbaseTimeInForce, CoinbaseWsChannel},
    },
    config::CoinbaseExecutionClientConfig,
    http::{
        client::{
            CoinbaseHttpClient, map_order_side, order_configuration_kind, supports_quote_quantity,
        },
        error::Error as CoinbaseHttpError,
        models::{CancelResult, CreateOrderResponse, Order as CoinbaseOrder},
        parse::{
            OrderUpdateTime, is_supported_futures_asset, parse_order_status_report_with_times,
            parse_price, parse_ws_cfm_account_state,
        },
        query::OrderListQuery,
    },
    websocket::{
        client::CoinbaseWebSocketClient,
        handler::{NautilusWsMessage, UserOrderUpdate},
        messages::WsOrderUpdate,
    },
};

// Coinbase does not publish a formal max for batch_cancel; conservative chunk
// size mirrors the 100 used by other adapters and keeps request bodies small.
const BATCH_CANCEL_CHUNK: usize = 100;

// Coinbase spot account is ready as soon as the REST account state lands, but
// the engine registers it asynchronously; wait up to 30s for that to happen.
const ACCOUNT_REGISTERED_TIMEOUT_SECS: f64 = 30.0;

/// Live execution client for Coinbase Advanced Trade.
#[derive(Debug)]
pub struct CoinbaseExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    config: CoinbaseExecutionClientConfig,
    emitter: ExecutionEventEmitter,
    event_sender: Option<EventSender<ExecutionEvent>>,
    http_client: CoinbaseHttpClient,
    ws_user: CoinbaseWebSocketClient,
    instrument_subscription: Option<InstrumentSubscription>,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    instruments_cache: Arc<AtomicMap<String, InstrumentAny>>,
    unsupported_futures: AHashSet<Ustr>,
    fills_observed: Arc<Mutex<AHashMap<VenueOrderId, AHashSet<TradeId>>>>,
    fills_pending: Arc<Mutex<AHashMap<VenueOrderId, OrderStatusReport>>>,
    fills_published: Arc<tokio::sync::Mutex<AHashMap<VenueOrderId, OrderStatusReport>>>,
    fills_start: Option<UnixNanos>,
    ts_closed: Arc<Mutex<AHashMap<(VenueOrderId, OrderStatus), UnixNanos>>>,
    lifecycle: Arc<Mutex<RecoveryLifecycle>>,
    order_event_handler: Option<TypedHandler<OrderEventAny>>,
    order_contexts: Arc<Mutex<AHashMap<String, OrderContext>>>,
    // Caches REST-derived metadata for orders this client did not submit
    // (keyed by `venue_order_id`). Populated lazily when the user-channel
    // handler encounters an unknown order whose `OrderStatusReport` would
    // otherwise lack `price` / `trigger_price` / `trigger_type` and panic
    // the engine's reconstruction path. Separate from `order_contexts`
    // because external orders may carry a `client_order_id` we never set.
    external_order_contexts: Arc<Mutex<AHashMap<String, OrderContext>>>,
}

impl CoinbaseExecutionClient {
    /// Creates a new [`CoinbaseExecutionClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP timing settings are invalid, credentials cannot be resolved,
    /// or the HTTP client fails to initialize. Retry delay checks apply even when retries are disabled.
    pub fn new(
        core: ExecutionClientCore,
        config: CoinbaseExecutionClientConfig,
    ) -> anyhow::Result<Self> {
        check_range(
            "http_timeout_secs",
            config.http_timeout_secs > 0,
            "must be positive",
        )?;
        check_range(
            "retry_delay_initial_ms",
            config.retry_delay_initial_ms > 0,
            "must be positive",
        )?;

        let retry_config = RetryConfig {
            max_retries: config.max_retries,
            initial_delay_ms: config.retry_delay_initial_ms,
            max_delay_ms: config.retry_delay_max_ms,
            backoff_factor: 2.0,
            jitter_ms: 250,
            operation_timeout_ms: Some(60_000),
            immediate_first: false,
            max_elapsed_ms: Some(180_000),
        };

        ExponentialBackoff::new(
            Duration::from_millis(retry_config.initial_delay_ms),
            Duration::from_millis(retry_config.max_delay_ms),
            retry_config.backoff_factor,
            retry_config.jitter_ms,
            retry_config.immediate_first,
        )
        .map_err(|e| ConfigError::range("retry_delay_max_ms", e.to_string()))?;

        let credential = CoinbaseCredential::resolve(
            config.api_key.as_ref().map(|value| value.expose_secret()),
            config
                .api_secret
                .as_ref()
                .map(|value| value.expose_secret()),
        )
        .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Coinbase credentials not available; set COINBASE_API_KEY and COINBASE_API_SECRET or pass them in the config"
                    )
                })?;
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let http_client = CoinbaseHttpClient::with_credentials(
            credential.clone(),
            config.environment,
            config.http_timeout_secs,
            proxy_url.clone(),
            Some(retry_config),
        )
        .map_err(|e| anyhow::anyhow!("Failed to create Coinbase HTTP client: {e}"))?;

        if let Some(ref url) = config.base_url_rest {
            http_client.set_base_url(url.clone());
        }

        let ws_url = config.ws_url();
        let ws_user = CoinbaseWebSocketClient::with_credential(
            &ws_url,
            credential,
            config.transport_backend,
            proxy_url,
        )
        .with_socket_control(SocketControl::new(
            core.client_id,
            Some(*COINBASE_VENUE),
            "coinbase-user-streams",
        ));

        let clock = get_atomic_clock_realtime();
        let emitter = ExecutionEventEmitter::new(
            clock,
            core.trader_id,
            core.account_id,
            core.account_type,
            None,
        );

        let session_tasks = TaskGroup::new();
        let pending_tasks = TaskGroup::new();

        let lifecycle = RecoveryLifecycle::new(core.trader_id, core.account_id, core.account_type);

        Ok(Self {
            core,
            clock,
            config,
            emitter,
            event_sender: None,
            http_client,
            ws_user,
            instrument_subscription: None,
            session_tasks,
            pending_tasks,
            shutdown_errors: Vec::new(),
            instruments_cache: Arc::new(AtomicMap::new()),
            unsupported_futures: AHashSet::new(),
            fills_observed: Arc::new(Mutex::new(AHashMap::new())),
            fills_pending: Arc::new(Mutex::new(AHashMap::new())),
            fills_published: Arc::new(tokio::sync::Mutex::new(AHashMap::new())),
            fills_start: None,
            ts_closed: Arc::new(Mutex::new(AHashMap::new())),
            lifecycle: Arc::new(Mutex::new(lifecycle)),
            order_event_handler: None,
            order_contexts: Arc::new(Mutex::new(AHashMap::new())),
            external_order_contexts: Arc::new(Mutex::new(AHashMap::new())),
        })
    }

    fn order_recovery(&self) -> UserOrderRecovery {
        UserOrderRecovery {
            http_client: self.http_client.clone(),
            emitter: self.emitter.clone(),
            instruments: Arc::clone(&self.instruments_cache),
            observed: Arc::clone(&self.fills_observed),
            pending: Arc::clone(&self.fills_pending),
            published: Arc::clone(&self.fills_published),
            ts_closed: Arc::clone(&self.ts_closed),
            order_contexts: Arc::clone(&self.order_contexts),
            external_order_contexts: Arc::clone(&self.external_order_contexts),
            start: self.fills_start.unwrap_or_default(),
            lifecycle: Arc::clone(&self.lifecycle),
        }
    }

    fn subscribe_order_events(&mut self) {
        if self.order_event_handler.is_some() {
            return;
        }

        let core = self.core.clone();
        let lifecycle = Arc::clone(&self.lifecycle);
        let emitter = self.emitter.clone();
        let order_contexts = Arc::clone(&self.order_contexts);

        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            if event.instrument_id().venue != core.venue
                || matches!(event, OrderEventAny::Initialized(_))
            {
                return;
            }

            let Some(order) = core
                .cache()
                .order(&event.client_order_id())
                .filter(|order| order.account_id().is_none_or(|id| id == core.account_id))
                .map(|order| order.clone())
            else {
                return;
            };

            let mut lifecycle = lifecycle.lock();
            if let OrderEventAny::Updated(update) = event {
                lifecycle.confirm_order_updates(&order, std::slice::from_ref(event));

                if update.reconciliation
                    && !order.has_pending_update_command()
                    && update.price.is_some()
                    && let Some(meta) = order_contexts
                        .lock()
                        .get_mut(update.client_order_id.as_str())
                    && lifecycle
                        .orders
                        .get(&update.client_order_id)
                        .is_some_and(|prior| prior.price() == meta.price)
                {
                    meta.price = update.price;
                }
            }

            lifecycle.track(order);

            if let Err(e) = lifecycle.dispatch(&emitter) {
                log::warn!("Retaining Coinbase lifecycle recovery: {e}");
            }
        });

        msgbus::subscribe_order_events("events.order.*".into(), handler.clone(), Some(10));
        self.order_event_handler = Some(handler);

        let cache = self.core.cache();
        let mut lifecycle = self.lifecycle.lock();
        for order in cache
            .orders_refs(Some(&self.core.venue), None, None, None, None)
            .into_iter()
            .filter(|order| {
                order
                    .account_id()
                    .is_none_or(|id| id == self.core.account_id)
            })
        {
            lifecycle.confirm_order_updates(&order, order.events_ref());
            lifecycle.track(order.clone());
        }
    }

    fn spawn_task<F>(&self, description: &'static str, fut: F)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let future = async move {
            if let Err(e) = fut.await {
                log::warn!("{description} failed: {e:?}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            log::warn!("Skipping Coinbase {description} after shutdown began: {e}");
        }
    }

    fn abort_pending_tasks(&self) {
        self.pending_tasks.begin_shutdown();
    }

    fn abort_session_tasks(&self) {
        self.session_tasks.begin_shutdown();
        self.ws_user.begin_shutdown();
    }

    async fn await_pending_tasks(&self) -> anyhow::Result<()> {
        self.pending_tasks.begin_shutdown();
        self.pending_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Coinbase execution tasks: {e}"))?;
        Ok(())
    }

    async fn await_session_tasks(&self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.session_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Coinbase session tasks: {e}"))?;
        Ok(())
    }

    async fn connect_session(&mut self) -> anyhow::Result<()> {
        let mut setup_guard = self.startup_guard();
        self.prepare_task_groups().await?;

        // If the underlying WS is still alive from a prior stop() that did not
        // explicitly disconnect, tear it down before reconnecting. The
        // in-handler signal path can race with the Disconnect command, leaving
        // the inner connection_mode stale even after disconnect().await, so
        // we rebuild the client outright to guarantee clean cmd_tx/out_rx
        // pairs and a fresh signal.
        if self.ws_user.is_active() || self.ws_user.is_reconnecting() {
            log::debug!("Tearing down stale user WS before reconnect");
            self.ws_user
                .disconnect()
                .await
                .context("failed to close stale Coinbase user WebSocket")?;
            let credential = CoinbaseCredential::resolve(
                self.config
                    .api_key
                    .as_ref()
                    .map(|value| value.expose_secret()),
                self.config
                    .api_secret
                    .as_ref()
                    .map(|value| value.expose_secret()),
            )
            .ok_or_else(|| anyhow::anyhow!("Coinbase credentials unavailable for WS reset"))?;
            let replacement = CoinbaseWebSocketClient::with_credential(
                &self.config.ws_url(),
                credential,
                self.config.transport_backend,
                self.config
                    .proxy_url
                    .as_ref()
                    .map(|value| value.expose_secret().to_owned()),
            );
            self.replace_user_websocket(replacement);
            setup_guard.disarm();
            setup_guard = self.startup_guard();
        }

        if self.core.instruments_initialized() {
            // Instruments were loaded externally; still propagate the cached
            // set to the WS client on reconnect scenarios.
            let cached: Vec<InstrumentAny> =
                self.instruments_cache.load().values().cloned().collect();

            if !cached.is_empty() {
                self.ws_user.initialize_instruments(cached).await;
            }
        } else {
            self.load_instruments().await?;
        }

        if self.fills_start.is_none() {
            let time = self.http_client.request_server_time().await?;
            self.fills_start = Some(time.saturating_sub(DurationNanos::from_millis(1)));
        }

        self.ws_user.set_account_id(self.core.account_id).await;
        self.ws_user.connect().await?;

        // Subscribe to the user channel (product-agnostic). User channel with
        // an empty product list returns events for all products.
        self.ws_user
            .subscribe(CoinbaseWsChannel::User, &[])
            .await
            .context("failed to subscribe to Coinbase user channel")?;

        if self.is_margin() {
            self.ws_user
                .subscribe(CoinbaseWsChannel::FuturesBalanceSummary, &[])
                .await
                .context("failed to subscribe to Coinbase futures_balance_summary channel")?;
        }

        if let Some(rx) = self.ws_user.take_out_rx() {
            let recovery = self.order_recovery();
            let retry_interval = Duration::from_millis(self.config.retry_delay_max_ms.max(1));

            let clock = self.clock;
            let is_margin = self.is_margin();

            self.session_tasks
                .spawn(recovery.run(rx, retry_interval, clock, is_margin))?;
        }

        let account_state = if self.is_margin() {
            self.http_client
                .request_cfm_account_state(self.core.account_id)
                .await
                .context("failed to request Coinbase CFM account state")?
        } else {
            self.http_client
                .request_account_state(self.core.account_id)
                .await
                .context("failed to request Coinbase account state")?
        };

        if !account_state.balances.is_empty() {
            log::debug!(
                "Received account state with {} balance(s)",
                account_state.balances.len()
            );
        }

        self.emitter.send_account_state(account_state);

        self.await_account_registered(ACCOUNT_REGISTERED_TIMEOUT_SECS)
            .await?;

        setup_guard.disarm();
        Ok(())
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.pending_tasks.is_open() {
            self.await_pending_tasks().await?;
            self.pending_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Coinbase task generation: {e}"))?;
        }

        if !self.session_tasks.is_open() || !self.session_tasks.is_empty() {
            self.abort_session_tasks();
            self.ws_user
                .disconnect()
                .await
                .context("failed to close stale Coinbase user WebSocket")?;
            self.await_session_tasks().await?;
            self.session_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Coinbase session generation: {e}"))?;
        }

        Ok(())
    }

    fn startup_guard(&self) -> TaskGroupGuard<impl FnOnce() + use<>> {
        let ws_user = self.ws_user.clone();
        TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
            ws_user.begin_shutdown();
        })
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.abort_session_tasks();
        self.abort_pending_tasks();
        drop(self.ws_user.take_out_rx());

        if let Err(e) = self.ws_user.disconnect().await {
            self.shutdown_errors.push(e.to_string());
        }
        let (session_result, pending_result) =
            tokio::join!(self.await_session_tasks(), self.await_pending_tasks());
        self.core.clear_session_established();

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

    // Returns true when the exec client was created with a Margin account,
    // indicating it should handle CFM-backed derivatives traffic.
    fn is_margin(&self) -> bool {
        self.core.account_type == AccountType::Margin
    }

    async fn load_instruments(&mut self) -> anyhow::Result<()> {
        let product_type = self.report_product_type();
        let ts_init = self.clock.get_time_ns();
        let products = self
            .http_client
            .fetch_products(self.is_margin().then_some(product_type))
            .await
            .with_context(|| format!("Failed to load Coinbase {product_type} products"))?;

        if self.is_margin() {
            self.unsupported_futures = products
                .iter()
                .filter(|product| {
                    product.product_type == CoinbaseProductType::Future
                        && product
                            .future_product_details
                            .as_ref()
                            .is_some_and(|details| !is_supported_futures_asset(details))
                })
                .map(|product| product.product_id)
                .collect();
        }

        let instruments = self
            .http_client
            .load_products(&products, Some(product_type), ts_init);

        if instruments.is_empty() {
            log::warn!("Coinbase instrument bootstrap returned no {product_type} instruments");
        } else {
            log::debug!(
                "Coinbase exec client loaded {} {product_type} instruments",
                instruments.len()
            );
        }

        for instrument in instruments {
            self.on_instrument(instrument);
        }

        self.core.set_instruments_initialized();
        Ok(())
    }

    async fn await_account_registered(&self, timeout_secs: f64) -> anyhow::Result<()> {
        let account_id = self.core.account_id;

        if self.core.cache().account(&account_id).is_some() {
            log::info!("Account {account_id} registered");
            return Ok(());
        }

        let start = tokio::time::Instant::now();
        let timeout = Duration::from_secs_f64(timeout_secs);
        let interval = Duration::from_millis(10);

        loop {
            tokio::time::sleep(interval).await;

            if self.core.cache().account(&account_id).is_some() {
                log::info!("Account {account_id} registered");
                return Ok(());
            }

            if start.elapsed() >= timeout {
                anyhow::bail!(
                    "Timeout waiting for account {account_id} to be registered after {timeout_secs}s"
                );
            }
        }
    }
}

impl CoinbaseExecutionClient {
    fn replace_user_websocket(&mut self, replacement: CoinbaseWebSocketClient) {
        self.ws_user = replacement;
        self.instrument_subscription.take();
        self.subscribe_instruments();
    }

    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let http_client = self.http_client.clone();
        let ws_user = self.ws_user.clone();
        let instruments_cache = Arc::clone(&self.instruments_cache);
        let margin = self.is_margin();
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                Self::apply_instrument(
                    &http_client,
                    &ws_user,
                    &instruments_cache,
                    margin,
                    instrument.clone(),
                );
            }),
        ));
    }

    fn apply_instrument(
        http_client: &CoinbaseHttpClient,
        ws_user: &CoinbaseWebSocketClient,
        instruments_cache: &AtomicMap<String, InstrumentAny>,
        margin: bool,
        instrument: InstrumentAny,
    ) {
        if instrument.id().venue != *COINBASE_VENUE {
            return;
        }

        let in_scope = match instrument {
            InstrumentAny::CurrencyPair(_) => !margin,
            InstrumentAny::CryptoPerpetual(_) | InstrumentAny::CryptoFuture(_) => margin,
            _ => false,
        };

        if in_scope
            && instruments_cache
                .load()
                .get(instrument.symbol().as_str())
                .is_none_or(|cached| cached.ts_init() <= instrument.ts_init())
        {
            http_client.cache_instrument(&instrument);
            instruments_cache.insert(instrument.symbol().to_string(), instrument.clone());
            ws_user.cache_instrument(instrument);
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for CoinbaseExecutionClient {
    fn is_connected(&self) -> bool {
        self.core.session_established()
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        *COINBASE_VENUE
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        Self::apply_instrument(
            &self.http_client,
            &self.ws_user,
            &self.instruments_cache,
            self.is_margin(),
            instrument,
        );
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn supports_order_status_query(&self, instrument_id: InstrumentId) -> bool {
        self.report_target_in_scope(instrument_id)
    }

    fn provides_bulk_position_coverage(&self, instrument_id: InstrumentId) -> bool {
        self.is_margin()
            && self
                .instruments_cache
                .load()
                .get(instrument_id.symbol.as_str())
                .is_some_and(|instrument| {
                    instrument.id() == instrument_id
                        && self.report_product_in_scope(
                            instrument_id.symbol.inner(),
                            CoinbaseProductType::Unknown,
                            true,
                        )
                })
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.session_established()
            && self.pending_tasks.is_open()
            && self.session_tasks.is_open()
        {
            return Ok(());
        }

        if let Err(e) = self.connect_session().await {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                let context = format!(
                    "Coinbase execution startup failed: {e}. Teardown failed: {teardown_error}"
                );
                return Err(e.context(context));
            }
            return Err(e);
        }

        self.core.set_session_established();
        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.teardown_partial_connect().await?;
        log::info!("Disconnected: client_id={}", self.core.client_id);
        Ok(())
    }

    fn start(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.is_started() {
            return Ok(());
        }

        {
            let mut lifecycle = self.lifecycle.lock();
            let sender = get_exec_event_sender();

            // A replacement queue does not carry updates sent to the previous queue
            if self
                .event_sender
                .as_ref()
                .is_some_and(|previous| !previous.same_channel(&sender))
            {
                lifecycle.accepted.clear();

                for id in std::mem::take(&mut lifecycle.closing) {
                    lifecycle.closed.remove(&id);
                    lifecycle.opened.insert(id);
                }

                lifecycle
                    .order_updates
                    .retain(|_, update| update.queued.is_none());
                lifecycle.quote_market_updates_pending.clear();

                for amendment in lifecycle.amendments.values_mut() {
                    amendment.queued = None;
                }
            }

            self.event_sender = Some(sender.clone());
            self.emitter.set_sender(sender);
        }

        self.subscribe_order_events();
        self.core.set_started();

        log::info!(
            "Started: client_id={}, account_id={}, account_type={:?}, environment={:?}",
            self.core.client_id,
            self.core.account_id,
            self.core.account_type,
            self.config.environment,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        if self.core.is_stopped() {
            return Ok(());
        }

        if let Some(handler) = self.order_event_handler.take() {
            msgbus::unsubscribe_order_events("events.order.*".into(), &handler);
        }

        self.core.set_stopped();
        self.core.clear_session_established();

        self.abort_session_tasks();
        self.abort_pending_tasks();
        log::info!("Stopped: client_id={}", self.core.client_id);
        Ok(())
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let emitter = self.emitter.clone();
        let is_margin = self.is_margin();

        self.spawn_task("query_account", async move {
            let account_state = if is_margin {
                http_client
                    .request_cfm_account_state(account_id)
                    .await
                    .context("failed to request Coinbase CFM account state")?
            } else {
                http_client
                    .request_account_state(account_id)
                    .await
                    .context("failed to request Coinbase account state")?
            };
            emitter.send_account_state(account_state);
            Ok(())
        });
        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        if let Some(order) = self.core.cache().order(&cmd.client_order_id) {
            self.lifecycle.lock().track(order.clone());
        }

        let recovery = self.order_recovery();
        self.spawn_task("query_order", async move {
            let report = recovery
                .http_client
                .request_order_status_report(
                    recovery.emitter.account_id(),
                    Some(cmd.client_order_id),
                    cmd.venue_order_id,
                )
                .await?;
            recovery.queue(report.clone());

            {
                let mut lifecycle = recovery.lifecycle.lock();
                lifecycle.record_open(&report);
                lifecycle.accept(&report, &recovery.emitter)?;
            }

            recovery.retry().await;
            Ok(())
        });

        Ok(())
    }

    fn generate_account_state(
        &self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        reported: bool,
        ts_event: UnixNanos,
        info: Option<Params>,
    ) -> anyhow::Result<()> {
        self.emitter
            .emit_account_state(balances, margins, reported, ts_event, info);
        Ok(())
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        self.collect_order_status_report(cmd).await
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.collect_order_status_reports(cmd).await
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let (reports, complete) = self.collect_fill_reports(&cmd, None, false).await?;
        let targeted = cmd.instrument_id.is_some() || cmd.venue_order_id.is_some();
        anyhow::ensure!(
            !targeted || complete,
            "Coinbase targeted fill reports are incomplete: {cmd}"
        );

        Ok(reports)
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        self.collect_position_status_reports(cmd, None).await
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        Box::pin(self.collect_mass_status(lookback_mins, &[])).await
    }

    async fn generate_startup_mass_status(
        &self,
        lookback_mins: Option<u64>,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        Box::pin(self.collect_mass_status(lookback_mins, instrument_ids)).await
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let command_id = cmd.command_id;
        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;
        if order.is_closed() {
            log::warn!("Cannot submit closed order {}", order.client_order_id());
            return Ok(());
        }

        if let Err(reason) = validate_order(&order, &self.instruments_cache.load()) {
            self.emitter
                .emit_order_denied(&order, &reason.to_string(), Some(command_id));
            return Ok(());
        }

        self.lifecycle.lock().track(order.clone());
        let instrument_id = order.instrument_id();

        // The user channel does not need a product-wide alias registration:
        // `order_contexts` (keyed by `client_order_id`) records the
        // submitted `product_id` to restore on working user-channel reports. A product-wide map would
        // misroute external or canonical-side orders that share the same
        // wire `product_id`.

        log::debug!("OrderSubmitted client_order_id={}", order.client_order_id());
        self.emitter.emit_order_submitted(&order, Some(command_id));

        let lifecycle = Arc::clone(&self.lifecycle);
        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let order_contexts = Arc::clone(&self.order_contexts);
        let clock = self.clock;
        let strategy_id = order.strategy_id();
        let client_order_id = order.client_order_id();
        let side = order.order_side();
        let order_type = order.order_type();
        let quantity = order.quantity();
        let time_in_force = order.time_in_force();
        let price = order.price();
        let trigger_price = order.trigger_price();
        let trigger_type = order.trigger_type();
        let expire_time = order.expire_time();
        let post_only = order.is_post_only();
        let is_quote_quantity = order.is_quote_quantity();
        let reduce_only = order.is_reduce_only();

        // User updates can race the submit response and omit order terms
        {
            let mut map = self.order_contexts.lock();
            map.insert(
                client_order_id.to_string(),
                OrderContext {
                    price,
                    trigger_price,
                    trigger_type,
                    expire_time,
                    post_only,
                    submitted_product_id: Some(instrument_id.symbol.inner()),
                },
            );
        }
        let (leverage, margin_type) = if self.core.account_type == AccountType::Margin {
            (
                self.config.default_leverage,
                self.config.default_margin_type,
            )
        } else {
            (None, None)
        };
        let retail_portfolio_id = self.config.retail_portfolio_id.clone();

        self.spawn_task("submit_order", async move {
            let result = http_client
                .submit_order(
                    client_order_id,
                    instrument_id,
                    side,
                    order_type,
                    quantity,
                    time_in_force,
                    price,
                    trigger_price,
                    expire_time,
                    post_only,
                    is_quote_quantity,
                    leverage,
                    margin_type,
                    reduce_only,
                    retail_portfolio_id,
                )
                .await;

            match result {
                Ok(response) => {
                    if response.success {
                        let Some(venue_order_id) = submit_venue_order_id(&response, &order) else {
                            log::warn!(
                                "Ambiguous order identity in submit response for {client_order_id}, \
                                 awaiting reconciliation"
                            );
                            return Ok(());
                        };

                        lifecycle.lock().send_acceptance(
                            client_order_id,
                            venue_order_id,
                            clock.get_time_ns(),
                            command_id,
                            &emitter,
                        )?;
                    } else {
                        let reason = submit_rejection_reason(&response);

                        // Coinbase also sends this code for orders that are not post-only
                        let due_post_only = post_only && is_coinbase_post_only_rejection(&response);

                        // Order never made it to the venue: drop the cached
                        // metadata so the map does not grow unbounded with
                        // dead entries.
                        order_contexts.lock().remove(client_order_id.as_str());
                        let ts_event = clock.get_time_ns();
                        emitter.emit_order_rejected_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            &reason,
                            ts_event,
                            due_post_only,
                            Some(command_id),
                        );
                    }
                }
                Err(e) => {
                    handle_coinbase_submit_failure(
                        &e,
                        &order_contexts,
                        &emitter,
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        clock.get_time_ns(),
                        Some(command_id),
                    );
                    return Err(e.context("submit order failed"));
                }
            }
            Ok(())
        });

        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        let orders = self.core.get_orders_for_list(&cmd.order_list)?;
        let denied = OrderDeniedReason::UnsupportedOrderList {
            detail: "order lists are not supported by Coinbase Advanced Trade".to_string(),
        }
        .to_string();

        for order in &orders {
            self.emitter
                .emit_order_denied(order, &denied, Some(cmd.command_id));
        }

        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        let ts_event = self.clock.get_time_ns();

        let Some(venue_order_id) = cmd.venue_order_id else {
            self.emitter.emit_order_modify_denied_event(
                cmd.strategy_id,
                cmd.instrument_id,
                cmd.client_order_id,
                None,
                "modify-order requires venue_order_id",
                ts_event,
                Some(cmd.command_id),
            );
            return Ok(());
        };

        if cmd.price.is_none() && cmd.quantity.is_none() && cmd.trigger_price.is_none() {
            self.emitter.emit_order_modify_denied_event(
                cmd.strategy_id,
                cmd.instrument_id,
                cmd.client_order_id,
                Some(venue_order_id),
                "modify-order requires price, quantity, or trigger_price",
                ts_event,
                Some(cmd.command_id),
            );
            return Ok(());
        }

        // Coinbase's `/orders/edit` requires both `price` and `size` to be
        // present in the request even when only one is changing; omitting
        // `size` is interpreted as 0 and rejected with `INVALID_EDITED_SIZE` /
        // `CANNOT_EDIT_TO_BELOW_FILLED_SIZE`. Auto-fill missing fields from
        // the cached order so strategies can call `modify_order(price=...)`
        // without having to look up the current quantity themselves.
        let (auto_price, auto_quantity) = {
            let cache = self.core.cache();
            let cached = cache.order(&cmd.client_order_id);
            let cached_price = cached.as_ref().and_then(|o| o.price());
            let cached_qty = cached.as_ref().map(|o| o.quantity());
            (cmd.price.or(cached_price), cmd.quantity.or(cached_qty))
        };

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let order_contexts = Arc::clone(&self.order_contexts);
        let clock = self.clock;
        let strategy_id = cmd.strategy_id;
        let instrument_id = cmd.instrument_id;
        let client_order_id = cmd.client_order_id;
        let price = auto_price;
        let quantity = auto_quantity;
        let trigger_price = cmd.trigger_price;

        self.spawn_task("modify_order", async move {
            let result = http_client
                .modify_order(venue_order_id, price, quantity, trigger_price)
                .await;

            match result {
                Ok(resp) => {
                    if resp.success {
                        // Keep fallback terms for user updates without prices
                        let mut map = order_contexts.lock();
                        if let Some(meta) = map.get_mut(client_order_id.as_str()) {
                            if price.is_some() {
                                meta.price = price;
                            }

                            if trigger_price.is_some() {
                                meta.trigger_price = trigger_price;
                            }
                        }
                    } else {
                        let reason = resp
                            .errors
                            .iter()
                            .map(|e| {
                                if e.edit_failure_reason.is_empty() {
                                    e.preview_failure_reason.clone()
                                } else {
                                    e.edit_failure_reason.clone()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        let ts_event = clock.get_time_ns();
                        emitter.emit_order_modify_rejected_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            Some(venue_order_id),
                            &format!("modify-order-rejected: {reason}"),
                            ts_event,
                            Some(cmd.command_id),
                        );
                    }
                }
                Err(e) => {
                    match classify_coinbase_command_failure(&e) {
                        Some(CommandFailure::NotSent(reason)) => emitter
                            .emit_order_modify_denied_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                Some(venue_order_id),
                                &reason,
                                clock.get_time_ns(),
                                Some(cmd.command_id),
                            ),
                        Some(CommandFailure::VenueRejected(reason)) => emitter
                            .emit_order_modify_rejected_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                Some(venue_order_id),
                                &reason,
                                clock.get_time_ns(),
                                Some(cmd.command_id),
                            ),
                        Some(CommandFailure::Ambiguous(_)) => log::warn!(
                            "Ambiguous modify failure for {client_order_id}, awaiting reconciliation: {e}"
                        ),
                        None => log::warn!(
                            "Modify command failed without venue-declared outcome for {client_order_id}: {e}"
                        ),
                    }
                    return Err(e.context("modify order failed"));
                }
            }

            Ok(())
        });

        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        let Some(venue_order_id) = cmd.venue_order_id else {
            self.emitter.emit_order_cancel_denied_event(
                cmd.strategy_id,
                cmd.instrument_id,
                cmd.client_order_id,
                None,
                "cancel-order requires venue_order_id",
                self.clock.get_time_ns(),
                Some(cmd.command_id),
            );
            return Ok(());
        };

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let strategy_id = cmd.strategy_id;
        let instrument_id = cmd.instrument_id;
        let client_order_id = cmd.client_order_id;

        self.spawn_task("cancel_order", async move {
            match http_client.cancel_orders(&[venue_order_id]).await {
                Ok(response) => {
                    let request = CancelRequest {
                        strategy_id,
                        instrument_id,
                        client_order_id: Some(client_order_id),
                        venue_order_id,
                        command_id: cmd.command_id,
                    };

                    emit_cancel_rejections(&emitter, clock, &[request], &response.results, "cancel-order");
                }
                Err(e) => {
                    if is_coinbase_local_command_failure(&e) {
                        emitter.emit_order_cancel_denied_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            Some(venue_order_id),
                            &e.to_string(),
                            clock.get_time_ns(),
                            Some(cmd.command_id),
                        );
                    } else if is_coinbase_explicit_command_rejection(&e) {
                        emitter.emit_order_cancel_rejected_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            Some(venue_order_id),
                            &e.to_string(),
                            clock.get_time_ns(),
                            Some(cmd.command_id),
                        );
                    } else if is_coinbase_ambiguous_command_failure(&e) {
                        log::warn!(
                            "Ambiguous cancel failure for {client_order_id}, awaiting reconciliation: {e}"
                        );
                    } else {
                        log::warn!(
                            "Cancel command failed without venue-declared outcome for {client_order_id}: {e}"
                        );
                    }
                    return Err(e.context("cancel order failed"));
                }
            }
            Ok(())
        });

        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let instrument_id = cmd.instrument_id;
        let side_filter = cmd.order_side;
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let strategy_id = cmd.strategy_id;

        self.spawn_task("cancel_all_orders", async move {
            // Coinbase's `order_status=OPEN` filter excludes PENDING / QUEUED
            // orders that were submitted very recently and are still cancelable.
            // Fetch all reports and filter to any open status locally so a cancel-
            // all issued right after submission does not leave working orders behind.
            let reports = http_client
                .request_order_status_reports(
                    account_id,
                    Some(instrument_id),
                    false,
                    None,
                    None,
                    None,
                )
                .await
                .context("failed to list orders for cancel_all")?;

            // Filter to statuses that are safe to cancel and to the requested
            // side since Coinbase's batch-cancel endpoint has no side parameter.
            //
            // Coinbase's `PENDING` / `QUEUED` / `OPEN` all map to `Accepted`
            // and are cancelable. We can't use `OrderStatus::is_open()` because
            // it includes `PendingCancel`, and re-cancelling a `CANCEL_QUEUED`
            // order risks `CancelRejected` flipping the order back to its prior
            // working status.
            let filtered: Vec<CancelRequest> = reports
                .into_iter()
                .filter(|r| {
                    matches!(
                        r.order_status,
                        OrderStatus::Accepted
                            | OrderStatus::Triggered
                            | OrderStatus::PendingUpdate
                            | OrderStatus::PartiallyFilled
                    )
                })
                .filter(|r| side_filter.is_none_or(|side| r.order_side == side.into()))
                .map(|r| CancelRequest {
                    strategy_id,
                    instrument_id,
                    client_order_id: r.client_order_id,
                    venue_order_id: r.venue_order_id,
                    command_id: cmd.causation_id.unwrap_or(cmd.command_id),
                })
                .collect();

            cancel_order_batches(&http_client, &emitter, clock, &filtered, "cancel-all").await;
            Ok(())
        });

        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        if cmd.cancels.is_empty() {
            return Ok(());
        }

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;

        let cancels = cmd.cancels;

        self.spawn_task("batch_cancel_orders", async move {
            let mut requests = Vec::new();

            for cancel in cancels {
                let Some(venue_order_id) = cancel.venue_order_id else {
                    emitter.emit_order_cancel_denied_event(
                        cancel.strategy_id,
                        cancel.instrument_id,
                        cancel.client_order_id,
                        None,
                        "cancel-order requires venue_order_id",
                        clock.get_time_ns(),
                        Some(cancel.command_id),
                    );
                    continue;
                };

                requests.push(CancelRequest {
                    strategy_id: cancel.strategy_id,
                    instrument_id: cancel.instrument_id,
                    client_order_id: Some(cancel.client_order_id),
                    venue_order_id,
                    command_id: cancel.command_id,
                });
            }

            cancel_order_batches(&http_client, &emitter, clock, &requests, "batch-cancel").await;
            Ok(())
        });

        Ok(())
    }
}

struct CancelRequest {
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
    command_id: UUID4,
}

async fn cancel_order_batches(
    http: &CoinbaseHttpClient,
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
    requests: &[CancelRequest],
    task_name: &str,
) {
    let mut offset = 0;
    while offset < requests.len() {
        let end = offset + cancel_batch_len(&requests[offset..]);
        let chunk = &requests[offset..end];
        offset = end;
        let venue_ids: Vec<_> = chunk.iter().map(|request| request.venue_order_id).collect();
        match http.cancel_orders(&venue_ids).await {
            Ok(response) => {
                emit_cancel_rejections(emitter, clock, chunk, &response.results, task_name);
            }
            Err(e) => emit_batch_cancel_failure(emitter, clock, chunk, task_name, &e),
        }
    }
}

fn cancel_batch_len(requests: &[CancelRequest]) -> usize {
    let mut targets = AHashSet::new();
    requests
        .iter()
        .take(BATCH_CANCEL_CHUNK)
        .take_while(|request| targets.insert(request.venue_order_id))
        .count()
}

fn emit_cancel_rejections(
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
    requests: &[CancelRequest],
    results: &[CancelResult],
    task_name: &str,
) {
    if results.iter().all(|result| result.success) {
        return;
    }

    let mut rejections: AHashMap<_, _> = requests
        .iter()
        .map(|request| (request.venue_order_id.as_str(), (request, "")))
        .collect();

    for result in results {
        if result.success {
            rejections.remove(result.order_id.as_str());
            continue;
        }

        if let Some((_, reason)) = rejections.get_mut(result.order_id.as_str())
            && reason.is_empty()
        {
            *reason = &result.failure_reason;
        }
    }

    for result in results {
        let Some((request, reason)) = rejections.remove(result.order_id.as_str()) else {
            continue;
        };

        let Some(client_order_id) = request.client_order_id else {
            continue;
        };

        emitter.emit_order_cancel_rejected_event(
            request.strategy_id,
            request.instrument_id,
            client_order_id,
            Some(request.venue_order_id),
            &format!("{task_name}-rejected: {reason}"),
            clock.get_time_ns(),
            Some(request.command_id),
        );
    }
}

fn emit_batch_cancel_failure(
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
    requests: &[CancelRequest],
    task_name: &str,
    error: &anyhow::Error,
) {
    match classify_coinbase_command_failure(error) {
        Some(CommandFailure::NotSent(reason)) => {
            for request in requests {
                let Some(client_order_id) = request.client_order_id else {
                    continue;
                };

                emitter.emit_order_cancel_denied_event(
                    request.strategy_id,
                    request.instrument_id,
                    client_order_id,
                    Some(request.venue_order_id),
                    &reason,
                    clock.get_time_ns(),
                    Some(request.command_id),
                );
            }
        }
        Some(CommandFailure::VenueRejected(reason)) => {
            for request in requests {
                let Some(client_order_id) = request.client_order_id else {
                    continue;
                };

                emitter.emit_order_cancel_rejected_event(
                    request.strategy_id,
                    request.instrument_id,
                    client_order_id,
                    Some(request.venue_order_id),
                    &reason,
                    clock.get_time_ns(),
                    Some(request.command_id),
                );
            }
        }
        Some(CommandFailure::Ambiguous(_)) => log::warn!(
            "Ambiguous {task_name} failure for {} orders, awaiting reconciliation: {error}",
            requests.len()
        ),
        None => log::warn!(
            "{task_name} command failed without venue-declared outcome for {} orders: {error}",
            requests.len()
        ),
    }
}

fn classify_coinbase_command_failure(error: &anyhow::Error) -> Option<CommandFailure> {
    if is_coinbase_local_command_failure(error) {
        Some(CommandFailure::not_sent(error.to_string()))
    } else if is_coinbase_explicit_command_rejection(error) {
        Some(CommandFailure::venue_rejected(error.to_string()))
    } else if is_coinbase_ambiguous_command_failure(error) {
        Some(CommandFailure::ambiguous(error.to_string()))
    } else {
        None
    }
}

const COINBASE_SUPPORTED_ORDER_TYPES: &[OrderType] =
    &[OrderType::Market, OrderType::Limit, OrderType::StopLimit];

fn validate_order(
    order: &impl Order,
    instruments_cache: &AHashMap<String, InstrumentAny>,
) -> Result<(), OrderDeniedReason> {
    let order_type = order.order_type();
    if !COINBASE_SUPPORTED_ORDER_TYPES.contains(&order_type) {
        return Err(OrderDeniedReason::UnsupportedOrderType { order_type });
    }

    if order.is_reduce_only() {
        return Err(OrderDeniedReason::UnsupportedReduceOnly);
    }

    let instrument_id = order.instrument_id();
    if !instruments_cache.contains_key(instrument_id.symbol.as_str()) {
        return Err(OrderDeniedReason::InstrumentNotFound { instrument_id });
    }

    let time_in_force = order.time_in_force();
    let kind = order_configuration_kind(order_type, time_in_force)
        .ok_or(OrderDeniedReason::UnsupportedTimeInForce(time_in_force))?;

    if order.is_quote_quantity() && !supports_quote_quantity(order_type, order.order_side()) {
        return Err(OrderDeniedReason::unsupported_quote_quantity());
    }

    if order.is_post_only() && !kind.supports_post_only() {
        return Err(OrderDeniedReason::unsupported_post_only());
    }

    if order.display_qty().is_some() {
        return Err(OrderDeniedReason::ValidationFailed {
            detail: "Coinbase does not support display quantities".to_string(),
        });
    }

    if let Some(trigger_type) = order.trigger_type()
        && !matches!(trigger_type, TriggerType::Default | TriggerType::LastPrice)
    {
        return Err(OrderDeniedReason::ValidationFailed {
            detail: format!("Coinbase does not support trigger type {trigger_type}"),
        });
    }

    Ok(())
}

fn submit_venue_order_id(
    response: &CreateOrderResponse,
    order: &impl Order,
) -> Option<VenueOrderId> {
    let success = response.success_response.as_ref()?;
    let id = success.order_id.as_str();

    if success.client_order_id != order.client_order_id().as_str()
        || success.product_id != order.instrument_id().symbol.inner()
        || success.side != map_order_side(order.order_side())
        || (!response.order_id.is_empty() && response.order_id != id)
    {
        return None;
    }

    // Get Order signs and sends the ID as a literal path segment (RFC 3986 section 3.3)
    // "batch" and "fills" address the list endpoints under /orders/historical/
    if matches!(id, "." | ".." | "batch" | "fills")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&b))
    {
        return None;
    }

    VenueOrderId::new_checked(id).ok()
}

fn submit_rejection_reason(response: &CreateOrderResponse) -> String {
    const PREFIX: &str = "submit-order-rejected: ";
    const UNKNOWN: &str = "UNKNOWN_FAILURE_REASON";

    let specific =
        |reason: &&str| !matches!(*reason, "" | UNKNOWN | "UNKNOWN_PREVIEW_FAILURE_REASON");
    let failure = sanitize_strategy_reason(&response.failure_reason);
    let fallback = Some(failure.trim()).filter(specific);

    let Some(e) = &response.error_response else {
        return format!("{PREFIX}{}", fallback.unwrap_or(UNKNOWN));
    };

    let error = sanitize_strategy_reason(&e.error);
    let mut message = sanitize_strategy_reason(&e.message);
    if !error.trim().is_empty() && specific(&message.trim()) {
        return format!("{PREFIX}{error}: {message}");
    }

    let new_order = sanitize_strategy_reason(&e.new_order_failure_reason);
    let preview = sanitize_strategy_reason(&e.preview_failure_reason);
    let code = [new_order.trim(), preview.trim(), error.trim()]
        .into_iter()
        .find(specific)
        .or(fallback);

    if code.is_none() && !specific(&message.trim()) {
        message = sanitize_strategy_reason(&e.error_details);
    }

    match (code, Some(message.trim()).filter(specific)) {
        (Some(code), Some(message)) => format!("{PREFIX}{code}: {message}"),
        (code, message) => format!("{PREFIX}{}", code.or(message).unwrap_or(UNKNOWN)),
    }
}

fn sanitize_strategy_reason(text: &str) -> Cow<'_, str> {
    const MAX_REASON_CHARS: usize = 256;

    let separator = |ch: char| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(
                ch,
                '\u{00ad}'
                    | '\u{061c}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{feff}'
            )
    };

    let tag_start = |i: usize, ch: char| {
        ch == '<'
            && text[i + 1..]
                .starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'))
    };

    if text.char_indices().enumerate().all(|(n, (i, ch))| {
        n < MAX_REASON_CHARS && !tag_start(i, ch) && (ch == ' ' || !separator(ch))
    }) {
        return Cow::Borrowed(text);
    }

    let mut in_tag = false;
    let mut quote = None;
    let mut space = true;

    let mut reason: String = text
        .char_indices()
        .filter_map(|(i, ch)| {
            if in_tag {
                match (quote, ch) {
                    (None, '>') => in_tag = false,
                    (None, '"' | '\'') => quote = Some(ch),
                    (Some(q), _) if q == ch => quote = None,
                    _ => {}
                }

                return None;
            }

            in_tag = tag_start(i, ch);
            let was_space = space;
            space = in_tag || separator(ch);
            match (space, was_space) {
                (true, true) => None,
                (true, false) => Some(' '),
                (false, _) => Some(ch),
            }
        })
        .take(MAX_REASON_CHARS)
        .collect();

    if reason.ends_with(' ') {
        reason.pop();
    }

    Cow::Owned(reason)
}

fn is_coinbase_post_only_rejection(response: &CreateOrderResponse) -> bool {
    const CODE: &str = "INVALID_LIMIT_PRICE_POST_ONLY";

    match &response.error_response {
        Some(e) => {
            e.error == CODE
                || e.message.contains(CODE)
                || e.preview_failure_reason == "PREVIEW_INVALID_LIMIT_PRICE_POST_ONLY"
                || e.new_order_failure_reason == CODE
        }
        None => response.failure_reason == CODE,
    }
}

#[expect(clippy::too_many_arguments)]
fn handle_coinbase_submit_failure(
    err: &anyhow::Error,
    order_contexts: &Mutex<AHashMap<String, OrderContext>>,
    emitter: &ExecutionEventEmitter,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    ts_event: UnixNanos,
    causation_id: Option<UUID4>,
) {
    if is_coinbase_local_command_failure(err) {
        order_contexts.lock().remove(client_order_id.as_str());
        emitter.emit_order_rejected_event(
            strategy_id,
            instrument_id,
            client_order_id,
            &format!("submit-order-error: {err}"),
            ts_event,
            false,
            causation_id,
        );
    } else if is_coinbase_explicit_command_rejection(err) {
        order_contexts.lock().remove(client_order_id.as_str());
        emitter.emit_order_rejected_event(
            strategy_id,
            instrument_id,
            client_order_id,
            &format!("submit-order-rejected: {err}"),
            ts_event,
            false,
            causation_id,
        );
    } else if is_coinbase_ambiguous_submit_failure(err) {
        log::warn!(
            "Ambiguous submit failure for {client_order_id}, awaiting reconciliation: {err}"
        );
    } else {
        order_contexts.lock().remove(client_order_id.as_str());
        log::warn!(
            "Submit command failed without venue-declared outcome for {client_order_id}: {err}"
        );
    }
}

fn is_coinbase_local_command_failure(err: &anyhow::Error) -> bool {
    match coinbase_http_error(err) {
        None => true,
        Some(CoinbaseHttpError::Auth(message)) => !message.starts_with("HTTP "),
        _ => false,
    }
}

fn is_coinbase_explicit_command_rejection(err: &anyhow::Error) -> bool {
    match coinbase_http_error(err) {
        Some(CoinbaseHttpError::Auth(message) | CoinbaseHttpError::BadRequest(message)) => {
            message.starts_with("HTTP ")
        }
        _ => false,
    }
}

fn is_coinbase_ambiguous_submit_failure(err: &anyhow::Error) -> bool {
    matches!(
        coinbase_http_error(err),
        Some(CoinbaseHttpError::RateLimit { .. } | CoinbaseHttpError::Http { .. })
    ) || is_coinbase_ambiguous_command_failure(err)
}

fn is_coinbase_ambiguous_command_failure(err: &anyhow::Error) -> bool {
    matches!(
        coinbase_http_error(err),
        Some(
            CoinbaseHttpError::Transport(_)
                | CoinbaseHttpError::Serde(_)
                | CoinbaseHttpError::Exchange(_)
                | CoinbaseHttpError::Timeout
                | CoinbaseHttpError::Decode(_)
        )
    ) || matches!(
        coinbase_http_error(err),
        Some(CoinbaseHttpError::Http { status, .. }) if *status >= 500
    )
}

fn coinbase_http_error(err: &anyhow::Error) -> Option<&CoinbaseHttpError> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<CoinbaseHttpError>())
}

#[derive(Clone, Debug)]
struct UserOrderRecovery {
    http_client: CoinbaseHttpClient,
    emitter: ExecutionEventEmitter,
    instruments: Arc<AtomicMap<String, InstrumentAny>>,
    observed: Arc<Mutex<AHashMap<VenueOrderId, AHashSet<TradeId>>>>,
    pending: Arc<Mutex<AHashMap<VenueOrderId, OrderStatusReport>>>,
    published: Arc<tokio::sync::Mutex<AHashMap<VenueOrderId, OrderStatusReport>>>,
    ts_closed: Arc<Mutex<AHashMap<(VenueOrderId, OrderStatus), UnixNanos>>>,
    order_contexts: Arc<Mutex<AHashMap<String, OrderContext>>>,
    external_order_contexts: Arc<Mutex<AHashMap<String, OrderContext>>>,
    start: UnixNanos,
    lifecycle: Arc<Mutex<RecoveryLifecycle>>,
}

impl UserOrderRecovery {
    fn run(
        self,
        rx: tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>,
        retry_interval: Duration,
        clock: &'static AtomicTime,
        is_margin: bool,
    ) -> impl Future<Output = ()> {
        let (tx, received) = tokio::sync::mpsc::unbounded_channel();
        let stream = self.order_stream(rx, tx);

        async move {
            tokio::join!(
                biased;
                self.receive(stream),
                self.process(received, retry_interval, clock, is_margin),
            );
        }
    }

    fn order_stream(
        &self,
        rx: tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>,
        tx: tokio::sync::mpsc::UnboundedSender<NautilusWsMessage>,
    ) -> Arc<Mutex<UserOrderStream>> {
        let stream = Arc::new(Mutex::new(UserOrderStream { rx, tx }));
        let mut lifecycle = self.lifecycle.lock();
        lifecycle.waiting.clear();
        lifecycle.stream = Arc::downgrade(&stream);
        stream
    }

    async fn receive(&self, stream: Arc<Mutex<UserOrderStream>>) {
        poll_fn(|cx| {
            let mut lifecycle = self.lifecycle.lock();
            let mut stream = stream.lock();
            while let Some(message) = std::task::ready!(stream.rx.poll_recv(cx)) {
                if !self.forward(&mut lifecycle, &stream.tx, message) {
                    break;
                }
            }

            Poll::Ready(())
        })
        .await;
    }

    // A concurrent query can reach publication before the reader gets polled.
    // Count and forward queued messages under the same lock as the close decision.
    fn drain_updates(&self, lifecycle: &mut RecoveryLifecycle) {
        if let Some(stream) = lifecycle.stream.upgrade() {
            let mut stream = stream.lock();
            while let Ok(message) = stream.rx.try_recv() {
                if !self.forward(lifecycle, &stream.tx, message) {
                    break;
                }
            }
        }
    }

    fn forward(
        &self,
        lifecycle: &mut RecoveryLifecycle,
        tx: &tokio::sync::mpsc::UnboundedSender<NautilusWsMessage>,
        message: NautilusWsMessage,
    ) -> bool {
        if let NautilusWsMessage::UserOrder(carrier) = &message {
            self.record_close(carrier);
            lifecycle.record_update(&carrier.report);
        }

        tx.send(message).is_ok()
    }

    fn record_close(&self, carrier: &UserOrderUpdate) {
        let status = carrier.report.order_status;

        // Equal timestamps mean the message had no usable time and the parser used the local clock
        if !carrier.is_snapshot
            && is_cancel_or_expiry(status)
            && carrier.ts_event != carrier.ts_init
        {
            self.ts_closed
                .lock()
                .entry((carrier.report.venue_order_id, status))
                .or_insert(carrier.ts_event);
        }
    }

    fn apply_close_times(&self, reports: &mut [RecoveryReport]) {
        let ts_closed = self.ts_closed.lock();

        for recovery in reports {
            let report = &mut recovery.report;
            let key = (report.venue_order_id, report.order_status);
            if let Some(close) = ts_closed.get(&key) {
                recovery.ts_closed = Some(*close);
                report.ts_last = report.ts_last.max(*close);
            }
        }
    }

    async fn process(
        &self,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>,
        retry_interval: Duration,
        clock: &'static AtomicTime,
        is_margin: bool,
    ) {
        let mut interval = tokio::time::interval(retry_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                message = rx.recv() => {
                    let Some(message) = message else { break };
                    match message {
                        NautilusWsMessage::UserOrder(carrier) => {
                            self.handle_update(*carrier).await;
                        }
                        NautilusWsMessage::FuturesBalanceSummary(summary) => {
                            let ts = clock.get_time_ns();
                            let account_id = self.emitter.account_id();
                            match parse_ws_cfm_account_state(&summary, account_id, ts, ts) {
                                Ok(state) => self.emitter.send_account_state(state),
                                Err(e) => log::warn!("Failed to parse futures_balance_summary into AccountState: {e}"),
                            }
                        }
                        NautilusWsMessage::Reconnected => {
                            log::info!("Coinbase user WebSocket reconnected");
                            let account_id = self.emitter.account_id();
                            let refresh = if is_margin {
                                self.http_client.request_cfm_account_state(account_id).await
                            } else {
                                self.http_client.request_account_state(account_id).await
                            };

                            match refresh {
                                Ok(state) => self.emitter.send_account_state(state),
                                Err(e) => log::warn!("Failed to refresh account state on reconnect: {e}"),
                            }
                        }
                        NautilusWsMessage::Error(e) => log::warn!("Coinbase user WebSocket error: {e}"),
                        _ => {}
                    }
                }
                _ = interval.tick() => {
                    self.retry().await;
                }
            }
        }
    }

    async fn handle_update(&self, carrier: UserOrderUpdate) {
        let id = carrier.report.venue_order_id;
        let recover = self.apply_update(carrier).await;
        let drained = self.lifecycle.lock().finish_update(id);

        if recover
            || (drained
                && self
                    .pending
                    .lock()
                    .get(&id)
                    .is_some_and(|target| is_cancel_or_expiry(target.order_status)))
        {
            self.retry().await;
        }
    }

    async fn apply_update(&self, mut carrier: UserOrderUpdate) -> bool {
        let terminal = carrier.update.status.is_terminal();
        if terminal
            && !carrier.update.cumulative_quantity.is_empty()
            && self.handle_replay(&carrier.report).await
        {
            return false;
        }

        let needs_fills = carrier.report.filled_qty.is_positive() || terminal;
        let own_context = self
            .order_contexts
            .lock()
            .contains_key(&carrier.update.client_order_id);
        if needs_fills {
            self.queue((*carrier.report).clone());
            if let Err(e) = self.lifecycle.lock().accept(&carrier.report, &self.emitter) {
                log::warn!("Retaining Coinbase acceptance recovery: {e}");
            }
        }

        if needs_fills && !own_context {
            return true;
        }

        let context = resolve_order_context(
            &carrier.update,
            carrier.report.order_type,
            carrier.report.price.is_none(),
            &self.order_contexts,
            &self.external_order_contexts,
            &self.http_client,
            self.emitter.account_id(),
        )
        .await;

        let native = !carrier.is_snapshot && own_context;
        let limit_price = carrier.update.limit_price.take();
        let price_precision = carrier.instrument.price_precision();

        if let Some(report) = prepare_user_order_report(carrier, context) {
            let result = match (native, needs_fills) {
                (true, _) => {
                    self.publish_order_update(report, limit_price.as_deref(), price_precision)
                }
                (false, false) => self.publish(
                    self.lifecycle.lock(),
                    &[RecoveryReport::status_only(report)],
                ),
                (false, true) => Ok(()),
            };

            if let Err(e) = result {
                log::warn!("Failed to publish Coinbase order update: {e}");
            }
        }

        needs_fills
    }

    fn publish_order_update(
        &self,
        mut report: OrderStatusReport,
        limit_price: Option<&str>,
        price_precision: u8,
    ) -> anyhow::Result<()> {
        if self
            .pending
            .lock()
            .get(&report.venue_order_id)
            .is_some_and(|target| target.filled_qty > report.filled_qty)
        {
            return Ok(());
        }

        let limit_price = limit_price
            .filter(|_| matches!(report.order_type, OrderType::Limit | OrderType::StopLimit))
            .and_then(|price| parse_price(price, price_precision).ok())
            .filter(|price| price.is_positive());

        let mut lifecycle = self.lifecycle.lock();

        if let Some(id) = report.client_order_id
            && let Some(meta) = self.order_contexts.lock().get(id.as_str())
        {
            report.price = meta.price;
            report.trigger_price = meta.trigger_price;
        }

        lifecycle.update(&report, limit_price, &self.emitter)
    }

    async fn handle_replay(&self, report: &OrderStatusReport) -> bool {
        let retry = {
            let Ok(published) = self.published.try_lock() else {
                return false;
            };

            let id = &report.venue_order_id;

            let Some(prior) = published.get(id) else {
                return false;
            };

            // Discovery cannot guarantee coverage of late trades before the first connection
            if !created_since(prior, self.start)
                || prior.order_status != report.order_status
                || prior.filled_qty != report.filled_qty
                || prior.avg_px != report.avg_px
            {
                return false;
            }

            let pending = self.pending.lock();
            if pending.contains_key(id) {
                return false;
            }

            let observed = self.observed.lock();
            let lifecycle = self.lifecycle.lock();

            let Some(applied) = lifecycle.applied_trades(id, prior.filled_qty) else {
                return false;
            };

            if lifecycle
                .recovered_trades
                .get(id)
                .is_none_or(|ids| !ids.is_subset(&applied))
                || observed.get(id).is_some_and(|ids| !ids.is_subset(&applied))
            {
                return false;
            }

            !pending.is_empty() || !observed.is_empty() || lifecycle.ts_discovery_failed.is_some()
        };

        if retry {
            self.retry().await;
        }

        true
    }

    async fn retry(&self) {
        let clock = get_atomic_clock_realtime();
        let started = clock.get_time_ns();

        let (skipped, closes) = match self.discover().await {
            Ok(scan) => {
                // An older query scan cannot clear a newer poll failure, or vice versa
                self.lifecycle
                    .lock()
                    .ts_discovery_failed
                    .take_if(|ts| *ts < started);
                scan
            }
            Err(e) => {
                {
                    let mut lifecycle = self.lifecycle.lock();
                    lifecycle.ts_discovery_failed = Some(clock.get_time_ns());
                }

                log::warn!("Coinbase fill recovery scan remains pending: {e}");
                return;
            }
        };

        if let Err(e) = self.recover(&skipped).await {
            log::warn!("Retaining pending Coinbase recovery: {e}");
            return;
        }

        for close in closes {
            if let Err(e) = self.recover_close(&close).await {
                log::warn!(
                    "Failed to confirm Coinbase close for {}: {e}",
                    close.venue_order_id
                );
            }
        }
    }

    // Returns applied trades skipped by this scan and closes that need only an order lookup
    async fn discover(
        &self,
    ) -> anyhow::Result<(
        AHashMap<VenueOrderId, AHashSet<TradeId>>,
        Vec<OrderStatusReport>,
    )> {
        let fills = self.http_client.request_fill_ids(self.start).await?;

        let recorded = {
            let mut observed = self.observed.lock();

            for (venue_order_id, instrument_id, trade_id) in fills {
                if self
                    .instruments
                    .load()
                    .contains_key(instrument_id.symbol.as_str())
                {
                    observed.entry(venue_order_id).or_default().insert(trade_id);
                }
            }

            observed.clone()
        };

        let (mut reports, mut closes) = self.discover_orders().await?;
        let orders: Vec<_> = self.observed.lock().keys().copied().collect();

        for venue_order_id in orders {
            if let Entry::Vacant(entry) = reports.entry(venue_order_id) {
                let report = self
                    .http_client
                    .request_order_status_report(
                        self.emitter.account_id(),
                        None,
                        Some(venue_order_id),
                    )
                    .await?;
                entry.insert(report);
            }
        }

        closes.retain(|close| !reports.contains_key(&close.venue_order_id));
        let mut skipped = AHashMap::new();

        // Another scan can publish a report until `pending` is locked here
        let mut pending = self.pending.lock();

        {
            let observed = self.observed.lock();
            let lifecycle = self.lifecycle.lock();
            reports.retain(|venue_order_id, report| {
                if pending.contains_key(venue_order_id) {
                    return true;
                }

                let trades = [recorded.get(venue_order_id), observed.get(venue_order_id)];
                if !report.filled_qty.is_positive() && trades.iter().all(Option::is_none) {
                    return lifecycle.missed_close(report, self.start);
                }

                let Some(applied) = lifecycle.applied_trades(venue_order_id, report.filled_qty)
                else {
                    return true;
                };

                if !trades
                    .into_iter()
                    .flatten()
                    .all(|ids| ids.is_subset(&applied))
                {
                    return true;
                }

                skipped.insert(*venue_order_id, applied);
                false
            });
        }

        for report in reports.into_values() {
            queue_target(&mut pending, report);
        }

        Ok((skipped, closes))
    }

    async fn discover_orders(
        &self,
    ) -> anyhow::Result<(
        AHashMap<VenueOrderId, OrderStatusReport>,
        Vec<OrderStatusReport>,
    )> {
        let (history, mut closes) = self
            .http_client
            .fetch_order_status_reports(
                self.emitter.account_id(),
                &OrderListQuery::default(),
                Some(self.start),
            )
            .await?;
        let instruments = self.instruments.load();
        let mut lifecycle = self.lifecycle.lock();
        let mut reports = AHashMap::new();
        closes.retain(|report| {
            if !instruments.contains_key(report.instrument_id.symbol.as_str()) {
                return false;
            }

            lifecycle.record_open(report);
            lifecycle.can_confirm_close(report, self.start)
        });

        for report in history {
            if !instruments.contains_key(report.instrument_id.symbol.as_str()) {
                continue;
            }

            lifecycle.record_open(&report);

            if report.filled_qty.is_positive() {
                reports.insert(report.venue_order_id, report);
            } else if lifecycle.missed_close(&report, self.start) {
                reports.entry(report.venue_order_id).or_insert(report);
            } else if lifecycle.can_confirm_close(&report, self.start) {
                closes.push(report);
            }
        }

        Ok((reports, closes))
    }

    fn queue(&self, report: OrderStatusReport) {
        queue_target(&mut self.pending.lock(), report);
    }

    async fn recover(
        &self,
        skipped: &AHashMap<VenueOrderId, AHashSet<TradeId>>,
    ) -> anyhow::Result<()> {
        let mut published = self.published.lock().await;
        let targets = self.pending.lock().clone();
        let mut reports = Vec::with_capacity(targets.len());

        for (venue_order_id, expected) in &targets {
            let order = self.http_client.fetch_order(*venue_order_id).await?;

            let (report, _, ts_update) = self.order_report(&order)?;

            anyhow::ensure!(
                report.filled_qty >= expected.filled_qty
                    && (!expected.order_status.is_closed() || report.order_status.is_closed()),
                "REST order state has not reached the user-channel update"
            );

            if let Some(prior) = published.get(venue_order_id) {
                anyhow::ensure!(
                    report.filled_qty >= prior.filled_qty
                        && (!prior.order_status.is_closed() || report.order_status.is_closed()),
                    "REST order state precedes published recovery"
                );
            }

            let fills = if report.filled_qty.is_positive()
                || self.observed.lock().contains_key(venue_order_id)
            {
                self.http_client
                    .request_fill_reports(
                        self.emitter.account_id(),
                        None,
                        Some(*venue_order_id),
                        None,
                        None,
                        None,
                    )
                    .await?
            } else {
                Vec::new()
            };

            let fills = prepare_order_fills(&report, fills)?;
            let pre_open = matches!(
                (report.order_status, order.status),
                (
                    OrderStatus::Accepted,
                    CoinbaseOrderStatus::Pending | CoinbaseOrderStatus::Queued
                )
            );

            let base_time = (!order.size_in_quote)
                .then_some(ts_update)
                .filter(|_| !pre_open);

            reports.push(RecoveryReport {
                report,
                fills,
                base_time,
                ts_fill: ts_update.ts_fill,
                ts_closed: None,
            });
        }

        let mut pending = self.pending.lock();
        let mut observed = self.observed.lock();
        anyhow::ensure!(
            pending.len() == targets.len()
                && targets
                    .iter()
                    .all(|(id, target)| pending.get(id) == Some(target)),
            "recovery target changed while reading REST"
        );

        let mut trades: AHashMap<_, AHashSet<_>> = reports
            .iter()
            .map(|recovery| {
                (
                    recovery.report.venue_order_id,
                    recovery.fills.iter().map(|fill| fill.trade_id).collect(),
                )
            })
            .collect();

        anyhow::ensure!(
            observed.iter().all(|(id, ids)| {
                trades
                    .get(id)
                    .or_else(|| skipped.get(id))
                    .is_some_and(|trades| ids.is_subset(trades))
            }),
            "REST fills have not reached discovered trades"
        );

        self.publish_recovery(&mut reports, &observed)?;

        for RecoveryReport { report, .. } in reports {
            let venue_order_id = report.venue_order_id;
            pending.remove(&venue_order_id);

            if report.order_status.is_closed() {
                let ids = trades
                    .remove(&venue_order_id)
                    .expect("trade set for each report");
                self.finish_close(&report, ids);
            }

            published.insert(venue_order_id, report);
        }

        if pending.is_empty() {
            observed.clear();
        } else {
            observed.retain(|id, _| pending.contains_key(id));
        }

        Ok(())
    }

    async fn recover_close(&self, expected: &OrderStatusReport) -> anyhow::Result<()> {
        let id = expected.venue_order_id;
        if self.pending.lock().contains_key(&id)
            || self.observed.lock().contains_key(&id)
            || !self
                .lifecycle
                .lock()
                .can_confirm_close(expected, self.start)
        {
            return Ok(());
        }

        let order = self.http_client.fetch_order(id).await?;
        let (report, _, time) = self.order_report(&order)?;
        anyhow::ensure!(
            report.client_order_id == expected.client_order_id
                && report.instrument_id == expected.instrument_id
                && report.order_status == expected.order_status
                && report.filled_qty == expected.filled_qty
                && !order.filled_size.is_empty()
                && if report.filled_qty.is_positive() {
                    time.ts_fill.is_some_and(|ts| ts < self.start)
                } else {
                    order.number_of_fills == 0 && time.ts_fill.is_none()
                },
            "REST order detail does not confirm the missed close"
        );

        let mut published = self.published.lock().await;
        let pending = self.pending.lock();
        let observed = self.observed.lock();
        let mut lifecycle = self.lifecycle.lock();
        self.drain_updates(&mut lifecycle);

        if pending.contains_key(&id)
            || observed.contains_key(&id)
            || published.get(&id).is_some_and(|prior| {
                prior.filled_qty > report.filled_qty
                    || (prior.order_status.is_closed() && prior.order_status != report.order_status)
            })
            || !lifecycle.can_confirm_close(&report, self.start)
        {
            return Ok(());
        }

        let mut close = RecoveryReport::status_only(report);
        self.apply_close_times(std::slice::from_mut(&mut close));

        if let Some(order) = lifecycle.order(&close.report)
            && let OrderEventAny::Submitted(submit) = order.last_event()
            && let Some(command_id) = submit.causation_id
        {
            let client_order_id = order.client_order_id();
            lifecycle.send_acceptance(
                client_order_id,
                id,
                close.report.ts_accepted,
                command_id,
                &self.emitter,
            )?;
        }

        self.publish(lifecycle, std::slice::from_ref(&close))?;
        self.finish_close(&close.report, AHashSet::new());
        published.insert(id, close.report);
        Ok(())
    }

    fn order_report(
        &self,
        order: &CoinbaseOrder,
    ) -> anyhow::Result<(OrderStatusReport, UnixNanos, OrderUpdateTime)> {
        let instruments = self.instruments.load();
        let instrument = instruments
            .get(order.product_id.as_str())
            .context("order instrument is outside the configured product family")?;
        parse_order_status_report_with_times(
            order,
            instrument,
            self.emitter.account_id(),
            self.http_client.ts_now(),
        )
    }

    fn publish_recovery(
        &self,
        reports: &mut Vec<RecoveryReport>,
        observed: &AHashMap<VenueOrderId, AHashSet<TradeId>>,
    ) -> anyhow::Result<()> {
        let mut lifecycle = self.lifecycle.lock();
        self.drain_updates(&mut lifecycle);
        let mut defer_fills = false;
        reports.retain_mut(|recovery| {
            if let Some(order) = lifecycle.tracked_order_with_fills(&recovery.report) {
                recovery.skip_older_fills(
                    order,
                    self.start,
                    observed.get(&recovery.report.venue_order_id),
                );
            }

            let report = &recovery.report;
            let waiting = is_cancel_or_expiry(report.order_status)
                && lifecycle
                    .waiting
                    .get(&report.venue_order_id)
                    .is_some_and(|updates| !updates.processed_close())
                && lifecycle.order(report).is_some();
            defer_fills |= waiting && !recovery.fills.is_empty();
            !waiting
        });

        // A later trade in the same batch must not overtake a deferred fill.
        if defer_fills {
            reports.retain(|recovery| recovery.fills.is_empty());
        }

        self.apply_close_times(reports);
        self.publish(lifecycle, reports)
    }

    fn finish_close(&self, report: &OrderStatusReport, ids: AHashSet<TradeId>) {
        let venue_order_id = report.venue_order_id;

        if let Some(client_order_id) = report.client_order_id {
            self.order_contexts.lock().remove(client_order_id.as_str());
        }

        self.external_order_contexts
            .lock()
            .remove(venue_order_id.as_str());
        let mut lifecycle = self.lifecycle.lock();
        lifecycle.closed.insert(venue_order_id);
        lifecycle.opened.remove(&venue_order_id);
        lifecycle.recovered_trades.insert(venue_order_id, ids);
    }

    fn publish(
        &self,
        mut lifecycle: MutexGuard<'_, RecoveryLifecycle>,
        reports: &[RecoveryReport],
    ) -> anyhow::Result<()> {
        let mut external = Vec::new();

        for recovery in reports {
            if self.queue_tracked(&mut lifecycle, recovery)? {
                continue;
            }

            let report = &recovery.report;
            // Establish order context without inferring fills before the real trades
            let mut accepted = report.clone();
            if accepted.order_status != OrderStatus::Rejected {
                accepted.order_status = OrderStatus::Accepted;
                accepted.cancel_reason = None;
            }

            accepted.filled_qty = Quantity::zero(report.filled_qty.precision);
            accepted.avg_px = None;
            accepted.ts_last = accepted.ts_accepted;
            self.emitter
                .try_send_execution_report(ExecutionReport::Order(Box::new(accepted)))?;
            external.push(report);
        }

        lifecycle.dispatch(&self.emitter)?;
        drop(lifecycle);

        let mut fills: Vec<_> = reports
            .iter()
            .flat_map(|recovery| &recovery.fills)
            .collect();
        fills.sort_by_key(|fill| (fill.ts_event, fill.trade_id, fill.venue_order_id));
        for fill in fills {
            self.emitter
                .try_send_execution_report(ExecutionReport::Fill(Box::new(fill.clone())))?;
        }

        for report in external {
            self.emitter
                .try_send_execution_report(ExecutionReport::Order(Box::new(report.clone())))?;
        }

        Ok(())
    }

    fn queue_tracked(
        &self,
        lifecycle: &mut RecoveryLifecycle,
        recovery: &RecoveryReport,
    ) -> anyhow::Result<bool> {
        let report = &recovery.report;

        let Some(order) = lifecycle.order(report) else {
            return Ok(false);
        };

        let id = report.venue_order_id;

        if matches!(
            lifecycle.pending.get(&id),
            Some((prior, RecoveryUpdate::Owned)) if report.filled_qty < prior.filled_qty
        ) {
            return Ok(true);
        }

        let previous = lifecycle.amendments.get(&id);
        let pending = matches!(
            lifecycle.pending.get(&id),
            Some((_, RecoveryUpdate::Partial))
        ) || previous.is_some_and(|state| state.queued.is_some());

        if pending && previous.is_some_and(|state| report.filled_qty < state.filled_qty) {
            return Ok(true);
        }

        let quantity = lifecycle.effective_quantity(order, id);
        let mut next = report.clone();
        let owned = recovery.base_time.is_some()
            && self
                .order_contexts
                .lock()
                .contains_key(order.client_order_id().as_str());

        let mut update =
            if owned && report.filled_qty.is_positive() && !is_quote_market_order(order) {
                RecoveryUpdate::Owned
            } else {
                RecoveryUpdate::Ordinary
            };

        // A queued native amendment can outlive its submission context after a close
        if let Some(time) = recovery.base_time
            && report.quantity >= report.filled_qty
            && (pending
                || ((report.filled_qty >= quantity
                    || (previous.is_some() && time.ts_edit.is_some()))
                    && !lifecycle.closed.contains(&id)
                    && !owned))
            && let Some(source) = RecoveryAmendment::from_report(recovery, time, previous, quantity)
            && let Some((amendment, action)) =
                source.apply(order, &mut next, previous, pending, &self.emitter)?
        {
            update = action;
            lifecycle.amendments.insert(id, amendment);
        }

        if !pending
            || matches!(update, RecoveryUpdate::Partial)
            || report.order_status.is_closed()
            || report.filled_qty > quantity
        {
            lifecycle.pending.insert(id, (next, update));
        }

        Ok(true)
    }
}

#[derive(Debug)]
struct UserOrderStream {
    rx: tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>,
    tx: tokio::sync::mpsc::UnboundedSender<NautilusWsMessage>,
}

fn queue_target(
    pending: &mut AHashMap<VenueOrderId, OrderStatusReport>,
    report: OrderStatusReport,
) {
    let entry = pending
        .entry(report.venue_order_id)
        .or_insert_with(|| report.clone());

    if report.filled_qty > entry.filled_qty
        || (report.filled_qty == entry.filled_qty && !entry.order_status.is_closed())
    {
        *entry = report;
    }
}

#[derive(Debug)]
struct RecoveryReport {
    report: OrderStatusReport,
    fills: Vec<FillReport>,
    base_time: Option<OrderUpdateTime>,
    ts_fill: Option<UnixNanos>,
    ts_closed: Option<UnixNanos>,
}

impl RecoveryReport {
    fn status_only(report: OrderStatusReport) -> Self {
        Self {
            report,
            fills: Vec::new(),
            base_time: None,
            ts_fill: None,
            ts_closed: None,
        }
    }

    fn skip_older_fills(
        &mut self,
        order: &OrderAny,
        start: UnixNanos,
        observed: Option<&AHashSet<TradeId>>,
    ) {
        let count = self.fills.partition_point(|fill| fill.ts_event < start);
        let mut prior = &self.fills[..count];
        let all_older = count == self.fills.len();

        if prior.is_empty()
            || self.ts_fill.is_none_or(|ts| (ts < start) != all_older)
            || order
                .events_ref()
                .iter()
                .any(|event| matches!(event, OrderEventAny::FillVoided(_)))
            || prior
                .iter()
                .any(|fill| observed.is_some_and(|ids| ids.contains(&fill.trade_id)))
        {
            return;
        }

        let mut replay = all_older && self.report.order_status == OrderStatus::Filled;

        for event in order.events_ref() {
            let fill = match event {
                OrderEventAny::Filled(fill) if fill.ts_event < start => fill,
                _ => continue,
            };

            let Some(matched) = matched_fills(fill, prior) else {
                break;
            };

            replay &= prior[0].trade_id == fill.trade_id;
            prior = &prior[matched..];
        }

        // Preserve full replay when the engine can deduplicate every venue trade ID.
        if replay && prior.is_empty() {
            return;
        }

        self.fills.drain(..count - prior.len());
    }
}

fn matched_fills(fill: &OrderFilled, trades: &[FillReport]) -> Option<usize> {
    let first = trades.first()?;
    if fill.venue_order_id != first.venue_order_id {
        return None;
    }

    // Coinbase reports a commission even when zero. Startup reconciliation can
    // instead infer one fill for multiple trades, without a venue trade ID or commission.
    if fill.reconciliation && fill.commission.is_none() {
        let count = trades.partition_point(|trade| trade.ts_event <= fill.ts_event);
        let trades = &trades[..count];

        let (qty, value) =
            trades
                .iter()
                .try_fold((Decimal::ZERO, Decimal::ZERO), |(qty, value), trade| {
                    let size = trade.last_qty.as_decimal();
                    Some((
                        qty.checked_add(size)?,
                        value.checked_add(size.checked_mul(trade.last_px.as_decimal())?)?,
                    ))
                })?;

        let price = Price::from_decimal_dp(value.checked_div(qty)?, fill.last_px.precision).ok()?;
        return (qty == fill.last_qty.as_decimal() && price == fill.last_px).then_some(count);
    }

    (first.trade_id == fill.trade_id
        && first.last_qty == fill.last_qty
        && first.last_px == fill.last_px
        && first.ts_event == fill.ts_event
        && Some(first.commission) == fill.commission)
        .then_some(1)
}

#[derive(Clone, Copy, Debug)]
enum RecoveryUpdate {
    Ordinary,
    Owned,
    Increase,
    Partial,
}

#[derive(Clone, Debug)]
struct RecoveryAmendment {
    ts_rest: Option<UnixNanos>,
    edited: bool,
    edit: Option<RecoveryEdit>,
    ts_event: Option<UnixNanos>,
    report_id: UUID4,
    quantity: Quantity,
    filled_qty: Quantity,
    queued: Option<UUID4>,
}

impl RecoveryAmendment {
    fn from_report(
        recovery: &RecoveryReport,
        time: OrderUpdateTime,
        previous: Option<&Self>,
        quantity: Quantity,
    ) -> Option<Self> {
        let report = &recovery.report;

        let mut edit = time.ts_edit.map(|ts_edit| RecoveryEdit {
            ts_edit,
            filled_qty: report.filled_qty,
            ts_last: report.ts_last,
            quantity: report.quantity,
            report_id: report.report_id,
        });

        // OPEN at the reported total parses as Accepted. Only an independently
        // confirmed newer increase can leave size outstanding at that total.
        if report.quantity == report.filled_qty {
            let increase = previous?.edit?;

            if report.order_status != OrderStatus::Accepted
                || quantity != report.filled_qty
                || increase.quantity <= quantity
                || increase.ts_edit <= time.ts_edit?
            {
                return None;
            }

            edit = Some(increase);
        }

        Some(Self {
            ts_rest: time.ts_last,
            edited: time.ts_edit.is_some(),
            edit,
            ts_event: time
                .ts_last
                .max(recovery.ts_closed)
                .max(recovery.fills.last().map(|fill| fill.ts_event)),
            report_id: report.report_id,
            quantity: report.quantity,
            filled_qty: report.filled_qty,
            queued: None,
        })
    }

    fn apply(
        mut self,
        order: &OrderAny,
        report: &mut OrderStatusReport,
        previous: Option<&Self>,
        pending: bool,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<Option<(Self, RecoveryUpdate)>> {
        if !pending && report.filled_qty < order.quantity() {
            return Ok(self
                .confirmed_edit(order, report, previous)
                .map(|state| (state, RecoveryUpdate::Ordinary)));
        }

        if !self.is_authoritative(order, report, previous) {
            return Ok(None);
        }

        if let Some(previous) = previous {
            self.retain_edit(previous);
        }

        if report.order_status == OrderStatus::PendingUpdate {
            return Ok(Some((self, RecoveryUpdate::Increase)));
        }

        if !pending && report.filled_qty > order.quantity() {
            return Ok((report.order_status == OrderStatus::PartiallyFilled
                || (report.order_status == OrderStatus::PendingCancel && self.edited))
                .then_some((self, RecoveryUpdate::Increase)));
        }

        let mut quantity = order.quantity();

        if let Some(previous) = previous {
            self.merge(previous);

            if previous.queued.is_some() {
                quantity = previous.quantity;
                self.queued = previous.queued;
            }
        }

        report.quantity = self.quantity;

        if let Some(ts) = self.ts_event {
            report.ts_last = ts;
        }

        if report.quantity != quantity {
            self.queued = Some(RecoveryLifecycle::send_qty_update(
                order,
                report,
                emitter,
                get_atomic_clock_realtime().get_time_ns(),
                Some(self.report_id),
            )?);
        }

        Ok(Some((self, RecoveryUpdate::Partial)))
    }

    fn merge(&mut self, previous: &Self) {
        self.ts_event = self.ts_event.max(previous.ts_event);

        if (previous.filled_qty, previous.ts_rest, previous.edited)
            > (self.filled_qty, self.ts_rest, self.edited)
        {
            self.ts_rest = previous.ts_rest;
            self.edited = previous.edited;
            self.report_id = previous.report_id;
            self.quantity = previous.quantity;
        }

        if self.edited
            && let Some(edit) = self.edit
        {
            self.quantity = edit.quantity;
            self.report_id = edit.report_id;
            self.ts_event = self.ts_event.max(Some(edit.ts_last));
        }
    }

    fn retain_edit(&mut self, previous: &Self) {
        // Reaching a displaced edit's size retires it. Reaching the current size
        // does not make an older edit authoritative.
        if let Some(edit) = previous.edit
            && (edit.quantity > self.filled_qty
                || (edit.quantity == self.filled_qty && edit.quantity == previous.quantity))
            && self
                .edit
                .is_none_or(|next| edit.progress() > next.progress())
        {
            self.edit = Some(edit);
        }
    }

    fn confirmed_edit(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        previous: Option<&Self>,
    ) -> Option<Self> {
        let edit = self.edit?;
        let prior = previous?;
        if prior.edit.is_some_and(|last| last.ts_edit >= edit.ts_edit)
            || report.order_status != OrderStatus::PartiallyFilled
        {
            return None;
        }

        self.is_authoritative(order, report, previous)
            .then(|| Self {
                edit: Some(edit),
                ..prior.clone()
            })
    }

    fn is_authoritative(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        previous: Option<&Self>,
    ) -> bool {
        let unclaimed = order.strategy_id().is_external() && order.init_event().reconciliation;

        let working_increase = report.order_status == OrderStatus::PendingUpdate
            && self.edit.is_some()
            && report.filled_qty > order.quantity()
            && previous
                .is_none_or(|state| state.queued.is_none() || report.filled_qty > state.quantity);

        if !(working_increase
            || matches!(
                report.order_status,
                OrderStatus::Accepted
                    | OrderStatus::PartiallyFilled
                    | OrderStatus::PendingCancel
                    | OrderStatus::Canceled
                    | OrderStatus::Expired
            ))
            || !order.is_open()
            || order.is_quote_quantity()
            || order.init_event().quote_quantity
            || (self.edit.is_none() && !unclaimed)
            || order.is_fill_report_order()
            || order.venue_order_id() != Some(report.venue_order_id)
            || order.account_id() != Some(report.account_id)
            || order.instrument_id() != report.instrument_id
            || report.order_side != Some(order.order_side())
            || report
                .client_order_id
                .is_some_and(|id| id != order.client_order_id())
            || !Self::can_update(order)
        {
            return false;
        }

        self.preserves_amendments(order, previous.is_some())
    }

    fn can_update(order: &OrderAny) -> bool {
        !order.has_pending_update_command()
            && !order.has_pending_cancel_command()
            && !order.has_pending_quantity_upsizes()
            && order.voided_qty().is_zero()
    }

    fn preserves_amendments(&self, order: &OrderAny, tracked: bool) -> bool {
        let ts_amendment = self.edit.map(|edit| edit.ts_edit).or(self.ts_rest);
        order.events_ref().iter().all(|event| {
            let OrderEventAny::Updated(update) = event else {
                return true;
            };

            // A recovery correction can carry a later trade time than its source report's edit
            Some(update.ts_event) <= ts_amendment
                || (tracked
                    && update.reconciliation
                    && update.causation_id.is_some()
                    && update.venue_order_id == order.venue_order_id()
                    && update.account_id == order.account_id()
                    && update.price.is_none()
                    && update.trigger_price.is_none()
                    && update.protection_price.is_none()
                    && !update.is_quote_quantity)
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct RecoveryEdit {
    ts_edit: UnixNanos,
    filled_qty: Quantity,
    ts_last: UnixNanos,
    quantity: Quantity,
    report_id: UUID4,
}

impl RecoveryEdit {
    fn progress(&self) -> (UnixNanos, Quantity, UnixNanos) {
        (self.ts_edit, self.filled_qty, self.ts_last)
    }
}

#[derive(Debug, Default)]
struct OrderUpdate {
    quantity: Quantity,
    price: Option<Price>,
    trigger_price: Option<Price>,
    filled_qty: Quantity,
    ts_frame: Option<UnixNanos>,
    queued: Option<UUID4>,
}

#[derive(Debug, Default)]
struct WaitingUpdates {
    pending: usize,
    trailing_closes: usize,
}

impl WaitingUpdates {
    // The FIFO has processed the first close after the last possible amendment.
    fn processed_close(&self) -> bool {
        self.pending < self.trailing_closes
    }
}

// `opened` holds orders that the venue has reported open since the first connection.
#[derive(Debug)]
struct RecoveryLifecycle {
    factory: OrderEventFactory,
    orders: AHashMap<ClientOrderId, OrderAny>,
    venue_ids: AHashMap<VenueOrderId, ClientOrderId>,
    pending: AHashMap<VenueOrderId, (OrderStatusReport, RecoveryUpdate)>,
    amendments: AHashMap<VenueOrderId, RecoveryAmendment>,
    accepted: AHashSet<VenueOrderId>,
    order_updates: AHashMap<VenueOrderId, OrderUpdate>,
    quote_market_updates_pending: AHashMap<VenueOrderId, (Quantity, UUID4)>,
    opened: AHashSet<VenueOrderId>,
    stream: Weak<Mutex<UserOrderStream>>,
    waiting: AHashMap<VenueOrderId, WaitingUpdates>,
    closing: AHashSet<VenueOrderId>,
    closed: AHashSet<VenueOrderId>,
    recovered_trades: FifoCacheMap<VenueOrderId, AHashSet<TradeId>, 10_000>,
    ts_discovery_failed: Option<UnixNanos>,
}

impl RecoveryLifecycle {
    fn new(trader_id: TraderId, account_id: AccountId, account_type: AccountType) -> Self {
        Self {
            factory: OrderEventFactory::new(trader_id, account_id, account_type, None),
            orders: AHashMap::new(),
            venue_ids: AHashMap::new(),
            pending: AHashMap::new(),
            amendments: AHashMap::new(),
            accepted: AHashSet::new(),
            order_updates: AHashMap::new(),
            quote_market_updates_pending: AHashMap::new(),
            opened: AHashSet::new(),
            stream: Weak::new(),
            waiting: AHashMap::new(),
            closing: AHashSet::new(),
            closed: AHashSet::new(),
            recovered_trades: FifoCacheMap::new(),
            ts_discovery_failed: None,
        }
    }

    fn track(&mut self, order: OrderAny) {
        if let Some(venue_order_id) = order.venue_order_id() {
            if order.is_closed() {
                self.closing.remove(&venue_order_id);
                self.amendments.remove(&venue_order_id);
                self.order_updates.remove(&venue_order_id);
            }

            if !matches!(
                order.status(),
                OrderStatus::Initialized
                    | OrderStatus::Submitted
                    | OrderStatus::PendingUpdate
                    | OrderStatus::PendingCancel
            ) {
                self.accepted.remove(&venue_order_id);
            }

            self.venue_ids
                .insert(venue_order_id, order.client_order_id());
        }

        self.orders.insert(order.client_order_id(), order);
    }

    fn confirm_order_updates(&mut self, order: &OrderAny, events: &[OrderEventAny]) {
        let Some(venue_order_id) = order.venue_order_id() else {
            return;
        };

        let applied = |id| events.iter().rev().any(|event| event.event_id() == id);

        if let Some(update) = self.order_updates.get_mut(&venue_order_id)
            && update.queued.is_some_and(applied)
        {
            update.queued = None;
        }

        if let Some(state) = self.amendments.get_mut(&venue_order_id)
            && state.queued.is_some_and(applied)
        {
            state.queued = None;
        }

        if let Entry::Occupied(entry) = self.quote_market_updates_pending.entry(venue_order_id)
            && events
                .iter()
                .rev()
                .any(|event| event.event_id() == entry.get().1)
        {
            entry.remove();
        }
    }

    fn effective_quantity(&self, order: &OrderAny, id: VenueOrderId) -> Quantity {
        if let Some(update) = self.order_updates.get(&id)
            && update.queued.is_some()
        {
            return update.quantity;
        }

        self.amendments
            .get(&id)
            .filter(|state| state.queued.is_some())
            .map_or_else(|| order.quantity(), |state| state.quantity)
    }

    fn record_open(&mut self, report: &OrderStatusReport) {
        if !report.order_status.is_closed() {
            self.opened.insert(report.venue_order_id);
        }
    }

    fn record_update(&mut self, report: &OrderStatusReport) {
        self.record_open(report);
        let waiting = self.waiting.entry(report.venue_order_id).or_default();
        waiting.pending += 1;

        if is_cancel_or_expiry(report.order_status) {
            waiting.trailing_closes += 1;
        } else {
            waiting.trailing_closes = 0;
        }
    }

    fn finish_update(&mut self, venue_order_id: VenueOrderId) -> bool {
        if let Entry::Occupied(mut entry) = self.waiting.entry(venue_order_id) {
            entry.get_mut().pending -= 1;

            if entry.get().pending == 0 {
                entry.remove();
                return true;
            }
        }

        false
    }

    // Startup reconciliation handles an order that closed before the first connection,
    // and a waiting update can be an amendment that must precede the close
    fn eligible_close(&self, report: &OrderStatusReport, start: UnixNanos) -> bool {
        let id = &report.venue_order_id;

        is_cancel_or_expiry(report.order_status)
            && (created_since(report, start) || self.opened.contains(id))
            && !self.waiting.contains_key(id)
            && !self.closed.contains(id)
    }

    fn missed_close(&self, report: &OrderStatusReport, start: UnixNanos) -> bool {
        self.eligible_close(report, start)
            && self
                .tracked_order(&report.venue_order_id)
                .is_some_and(|order| !order.is_closed())
    }

    fn tracked_order_with_fills(&self, report: &OrderStatusReport) -> Option<&OrderAny> {
        self.tracked_order(&report.venue_order_id).filter(|order| {
            report
                .client_order_id
                .is_none_or(|id| id == order.client_order_id())
                && report.filled_qty.is_positive()
                && matches_order(order, report)
        })
    }

    fn can_confirm_close(&self, report: &OrderStatusReport, start: UnixNanos) -> bool {
        if !self.eligible_close(report, start) {
            return false;
        }

        if report.filled_qty.is_positive() {
            return self.tracked_order_with_fills(report).is_some_and(|order| {
                !order.is_closed() && order.filled_qty() == report.filled_qty
            });
        }

        let Some(order) = report.client_order_id.and_then(|id| self.orders.get(&id)) else {
            return false;
        };

        order.status() == OrderStatus::Submitted
            && order.venue_order_id().is_none()
            && self
                .venue_ids
                .get(&report.venue_order_id)
                .is_none_or(|id| *id == order.client_order_id())
            && matches_order(order, report)
    }

    fn tracked_order(&self, venue_order_id: &VenueOrderId) -> Option<&OrderAny> {
        self.venue_ids
            .get(venue_order_id)
            .and_then(|id| self.orders.get(id))
            .filter(|order| order.venue_order_id() == Some(*venue_order_id))
    }

    fn applied_trades(
        &self,
        venue_order_id: &VenueOrderId,
        filled_qty: Quantity,
    ) -> Option<AHashSet<TradeId>> {
        let order = self.tracked_order(venue_order_id)?;

        let applied = self.closed.contains(venue_order_id)
            && order.is_closed()
            && order.filled_qty() >= filled_qty;
        applied.then(|| order.trade_ids().into_iter().copied().collect())
    }

    fn dispatch(&mut self, emitter: &ExecutionEventEmitter) -> anyhow::Result<()> {
        let reports: Vec<_> = self.pending.values().cloned().collect();
        for (report, update) in reports {
            if self.dispatch_order(&report, emitter, update)? {
                self.pending.remove(&report.venue_order_id);
            }
        }

        Ok(())
    }

    fn dispatch_order(
        &mut self,
        report: &OrderStatusReport,
        emitter: &ExecutionEventEmitter,
        update: RecoveryUpdate,
    ) -> anyhow::Result<bool> {
        self.accept(report, emitter)?;

        let Some(order) = self.order(report).cloned() else {
            return Ok(false);
        };

        let closed = order.is_closed();
        let terminal_quote_market = is_quote_market_order(&order)
            && report.order_status.is_closed()
            && report.filled_qty.is_positive();
        let update_needed = !matches!(update, RecoveryUpdate::Partial)
            && self.needs_qty_update(&order, report, terminal_quote_market);

        if closed && !update_needed {
            return Ok(true);
        }

        let now = get_atomic_clock_realtime().get_time_ns();

        if update_needed {
            let cause = (matches!(update, RecoveryUpdate::Increase)
                && RecoveryAmendment::can_update(&order))
            .then_some(report.report_id);
            let event_id = Self::send_qty_update(&order, report, emitter, now, cause)?;

            if terminal_quote_market {
                self.quote_market_updates_pending
                    .insert(report.venue_order_id, (report.quantity, event_id));
            } else if matches!(update, RecoveryUpdate::Owned) {
                let state = self.order_updates.entry(report.venue_order_id).or_default();
                if state.queued.is_none() {
                    state.price = order.price();
                    state.trigger_price = order.trigger_price();
                }

                state.quantity = report.quantity;
                state.filled_qty = report.filled_qty;
                state.queued = Some(event_id);
            }
        }

        if closed || self.closing.contains(&report.venue_order_id) {
            return Ok(true);
        }

        self.dispatch_terminal(&order, report, emitter, now)
    }

    fn dispatch_terminal(
        &mut self,
        order: &OrderAny,
        report: &OrderStatusReport,
        emitter: &ExecutionEventEmitter,
        now: UnixNanos,
    ) -> anyhow::Result<bool> {
        if order.filled_qty() < report.filled_qty {
            return Ok(false);
        }

        let factory = &self.factory;
        let event = match report.order_status {
            OrderStatus::Canceled => factory.generate_order_canceled(
                order,
                Some(report.venue_order_id),
                report.ts_last,
                now,
                Some(report.report_id),
            ),
            OrderStatus::Expired => factory.generate_order_expired(
                order,
                Some(report.venue_order_id),
                report.ts_last,
                now,
                Some(report.report_id),
            ),
            OrderStatus::Rejected => factory.generate_order_rejected(
                order,
                report.cancel_reason.as_deref().unwrap_or("rejected"),
                report.ts_last,
                now,
                false,
                Some(report.report_id),
            ),
            _ => return Ok(true),
        };

        emitter.try_send_order_event(event)?;

        if is_cancel_or_expiry(report.order_status) {
            self.closing.insert(report.venue_order_id);
        }

        Ok(true)
    }

    fn send_qty_update(
        order: &OrderAny,
        report: &OrderStatusReport,
        emitter: &ExecutionEventEmitter,
        now: UnixNanos,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<UUID4> {
        let event_id = UUID4::new();

        let updated = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            report.quantity,
            event_id,
            report.ts_last,
            now,
            true,
            Some(report.venue_order_id),
            Some(emitter.account_id()),
            None,
            None,
            None,
            false,
            causation_id,
        );

        emitter.try_send_order_event(OrderEventAny::Updated(updated))?;
        Ok(event_id)
    }

    fn needs_qty_update(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        terminal_quote_market: bool,
    ) -> bool {
        if !terminal_quote_market {
            let quantity = self.effective_quantity(order, report.venue_order_id);
            return !order.is_closed()
                && ((!order.is_quote_quantity() && report.filled_qty > quantity)
                    || (report.order_status == OrderStatus::Filled
                        && report.quantity != quantity));
        }

        // Queued fills can close the order while recovery reads a greater terminal total.
        if order.is_closed()
            && !(order.status() == OrderStatus::Filled
                && !order.is_quote_quantity()
                && order.filled_qty() < report.filled_qty
                && self.closed.contains(&report.venue_order_id)
                && order.venue_order_id() == Some(report.venue_order_id)
                && order.instrument_id() == report.instrument_id
                && report.order_side == Some(order.order_side()))
        {
            return false;
        }

        self.quote_market_updates_pending
            .get(&report.venue_order_id)
            .map_or_else(
                || order.is_quote_quantity() || order.quantity() != report.quantity,
                |(quantity, _)| *quantity != report.quantity,
            )
    }

    fn accept(
        &mut self,
        report: &OrderStatusReport,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<()> {
        if report.order_status != OrderStatus::Rejected
            && let Some(order) = self.order(report)
            && matches!(
                order.status(),
                OrderStatus::Initialized | OrderStatus::Submitted
            )
        {
            self.send_acceptance(
                order.client_order_id(),
                report.venue_order_id,
                report.ts_accepted,
                report.report_id,
                emitter,
            )?;
        }

        Ok(())
    }

    fn send_acceptance(
        &mut self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        ts_event: UnixNanos,
        causation_id: UUID4,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<()> {
        let order = &self.orders[&client_order_id];
        if order.ts_accepted().is_some()
            || order.is_closed()
            || self.accepted.contains(&venue_order_id)
        {
            return Ok(());
        }

        let now = get_atomic_clock_realtime().get_time_ns();
        let event = self.factory.generate_order_accepted(
            order,
            venue_order_id,
            ts_event,
            now,
            Some(causation_id),
        );
        emitter.try_send_order_event(event)?;
        self.accepted.insert(venue_order_id);
        self.venue_ids.insert(venue_order_id, client_order_id);
        Ok(())
    }

    fn update(
        &mut self,
        report: &OrderStatusReport,
        limit_price: Option<Price>,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<()> {
        self.accept(report, emitter)?;

        let Some(order) = self.order(report) else {
            return Ok(());
        };

        let id = report.venue_order_id;

        if order.is_closed()
            || is_quote_market_order(order)
            || report.order_status == OrderStatus::Rejected
        {
            return Ok(());
        }

        let last = self.order_updates.get(&id);
        let ts_frame = (report.ts_last != report.ts_init).then_some(report.ts_last);

        if report.filled_qty < order.filled_qty()
            || self
                .pending
                .get(&id)
                .is_some_and(|(pending, _)| report.filled_qty < pending.filled_qty)
            || last.is_some_and(|update| {
                report.filled_qty < update.filled_qty
                    || ts_frame.is_some_and(|ts| Some(ts) < update.ts_frame)
            })
        {
            return Ok(());
        }

        let queued = last.filter(|update| update.queued.is_some());
        let (current_quantity, current_price, current_trigger_price) = queued.map_or_else(
            || (order.quantity(), order.price(), order.trigger_price()),
            |update| (update.quantity, update.price, update.trigger_price),
        );

        // Coinbase can clear the leaves on cancellation and expiry
        let quantity = if matches!(
            report.order_status,
            OrderStatus::Canceled | OrderStatus::Expired
        ) && report.quantity == report.filled_qty
        {
            current_quantity
        } else {
            report.quantity
        };

        // The old frame may arrive after HTTP confirms the new price
        let (price, trigger_price) = match limit_price {
            Some(price) if Some(price) != report.price => (current_price, current_trigger_price),
            _ => (report.price, report.trigger_price),
        };

        if current_quantity == quantity
            && current_price == price
            && current_trigger_price == trigger_price
        {
            return Ok(());
        }

        let now = get_atomic_clock_realtime().get_time_ns();
        let event = self.factory.generate_order_updated(
            order,
            id,
            quantity,
            price,
            trigger_price,
            None,
            report.ts_last,
            now,
            None,
        );

        let update = OrderUpdate {
            quantity,
            price,
            trigger_price,
            filled_qty: report.filled_qty,
            ts_frame: ts_frame.or_else(|| last.and_then(|update| update.ts_frame)),
            queued: Some(event.event_id()),
        };

        emitter.try_send_order_event(event)?;
        self.order_updates.insert(id, update);
        Ok(())
    }

    fn order(&self, report: &OrderStatusReport) -> Option<&OrderAny> {
        report
            .client_order_id
            .and_then(|id| self.orders.get(&id))
            .or_else(|| {
                self.venue_ids
                    .get(&report.venue_order_id)
                    .and_then(|id| self.orders.get(id))
            })
    }
}

fn is_cancel_or_expiry(status: OrderStatus) -> bool {
    matches!(status, OrderStatus::Canceled | OrderStatus::Expired)
}

fn matches_order(order: &OrderAny, report: &OrderStatusReport) -> bool {
    order.account_id() == Some(report.account_id)
        && order.instrument_id() == report.instrument_id
        && Some(order.order_side()) == report.order_side
        && order.order_type() == report.order_type
}

fn is_quote_market_order(order: &OrderAny) -> bool {
    order.order_type() == OrderType::Market
        && (order.is_quote_quantity() || order.init_event().quote_quantity)
}

// The acceptance time falls back to the initialization time when the venue omits the creation time
fn created_since(report: &OrderStatusReport, start: UnixNanos) -> bool {
    report.ts_accepted >= start && report.ts_accepted != report.ts_init
}

fn prepare_order_fills(
    report: &OrderStatusReport,
    fills: Vec<FillReport>,
) -> anyhow::Result<Vec<FillReport>> {
    // Quote-sized market orders have no final base quantity before terminal REST state
    anyhow::ensure!(
        report.order_type != OrderType::Market
            || report.order_status.is_closed()
            || report.quantity > report.filled_qty,
        "market order base quantity is not final"
    );
    let mut unique = AHashMap::new();

    for mut fill in fills {
        anyhow::ensure!(
            fill.account_id == report.account_id
                && fill.venue_order_id == report.venue_order_id
                && fill.instrument_id == report.instrument_id
                && report.order_side == Some(fill.order_side),
            "fill identity does not match the order report"
        );
        fill.client_order_id = report.client_order_id;
        unique.entry(fill.trade_id).or_insert(fill);
    }

    let mut fills: Vec<_> = unique.into_values().collect();
    fills.sort_by_key(|fill| (fill.ts_event, fill.trade_id));

    let quantity = fills.iter().try_fold(Decimal::ZERO, |quantity, fill| {
        quantity
            .checked_add(fill.last_qty.as_decimal())
            .context("fill quantity overflow")
    })?;

    anyhow::ensure!(
        quantity == report.filled_qty.as_decimal(),
        "REST fills do not cover the order filled quantity"
    );
    Ok(fills)
}

fn prepare_user_order_report(
    carrier: UserOrderUpdate,
    context: Option<OrderContext>,
) -> Option<OrderStatusReport> {
    let UserOrderUpdate {
        mut report,
        update,
        is_snapshot,
        ..
    } = carrier;
    let have_context = context.is_some();
    let is_gtd = report.time_in_force == TimeInForce::Gtd;
    if let Some(meta) = context {
        if report.price.is_none() {
            report.price = meta.price;
        }

        if report.trigger_price.is_none() {
            report.trigger_price = meta.trigger_price;
        }

        if report.trigger_type.is_none() {
            report.trigger_type = meta.trigger_type;
        }

        report.expire_time = report.expire_time.or(meta.expire_time.filter(|_| is_gtd));
        report.post_only = meta.post_only;
        if let Some(submitted) = meta.submitted_product_id {
            report.instrument_id = InstrumentId::new(Symbol::new(submitted), *COINBASE_VENUE);
        }
    }

    let safe = match report.order_type {
        OrderType::Limit | OrderType::LimitIfTouched => report.price.is_some(),
        OrderType::StopLimit => report.price.is_some() && report.trigger_price.is_some(),
        OrderType::StopMarket | OrderType::MarketIfTouched => report.trigger_price.is_some(),
        _ => true,
    };

    if !safe || (is_gtd && report.expire_time.is_none()) {
        log::warn!(
            "Suppressed unsafe OrderStatusReport for {} {}: missing price/trigger/expiry after enrichment",
            report.order_type,
            update.order_id
        );
        return None;
    }

    (!is_snapshot || have_context).then_some(*report)
}

// Returns the submit-time / enriched metadata for `update`, fetching from
// REST and populating the enrichment cache the first time an external order
// is seen. `order_contexts` (keyed by `client_order_id`) covers orders this
// client placed; `external_order_contexts` (keyed by venue `order_id`) covers
// external orders whose `OrderStatusReport` would otherwise be unsafe to
// reconstruct (LIMIT / STOP_LIMIT with `price = None`).
async fn resolve_order_context(
    update: &WsOrderUpdate,
    order_type: OrderType,
    report_price_missing: bool,
    order_contexts: &Arc<Mutex<AHashMap<String, OrderContext>>>,
    external_order_contexts: &Arc<Mutex<AHashMap<String, OrderContext>>>,
    http_client: &CoinbaseHttpClient,
    account_id: AccountId,
) -> Option<OrderContext> {
    if !update.client_order_id.is_empty() {
        let map = order_contexts.lock();
        if let Some(meta) = map.get(&update.client_order_id) {
            return Some(meta.clone());
        }
    }

    // A GTD update cannot use a context without an expiry, so it reads REST again
    if let Some(meta) = external_order_contexts.lock().get(&update.order_id)
        && (update.time_in_force != CoinbaseTimeInForce::GoodUntilDateTime
            || meta.expire_time.is_some())
    {
        return Some(meta.clone());
    }

    let needs_enrichment = report_price_missing
        && matches!(
            order_type,
            OrderType::Limit
                | OrderType::StopLimit
                | OrderType::LimitIfTouched
                | OrderType::StopMarket
                | OrderType::MarketIfTouched
        );

    if !needs_enrichment {
        return None;
    }

    let venue_order_id = VenueOrderId::new(update.order_id.as_str());

    match http_client
        .request_order_status_report(account_id, None, Some(venue_order_id))
        .await
    {
        Ok(rest_report) => {
            let post_only_from_rest = matches!(order_type, OrderType::Limit | OrderType::StopLimit)
                && rest_report.post_only;

            let meta = OrderContext {
                price: rest_report.price,
                trigger_price: rest_report.trigger_price,
                trigger_type: rest_report.trigger_type,
                expire_time: rest_report.expire_time.filter(|ts| !ts.is_zero()),
                post_only: post_only_from_rest,
                submitted_product_id: None,
            };
            external_order_contexts
                .lock()
                .insert(update.order_id.clone(), meta.clone());
            Some(meta)
        }
        Err(e) => {
            log::warn!(
                "Failed to enrich external order {} via REST: {e}",
                update.order_id
            );
            None
        }
    }
}

// Restores price, trigger, and expiry fields absent from unfilled user-channel reports
// using submit-time metadata keyed by client_order_id.
#[derive(Clone, Debug, Default)]
struct OrderContext {
    price: Option<Price>,
    trigger_price: Option<Price>,
    trigger_type: Option<TriggerType>,
    expire_time: Option<UnixNanos>,
    post_only: bool,
    // The `product_id` the order was submitted with. Coinbase rewrites
    // aliased products to the canonical id on the user channel, so
    // `update.product_id` always reads as the canonical (e.g. `BTC-USD`)
    // even for an order placed on the alias side (`BTC-USDC`). Looking the
    // submitted id up by `client_order_id` lets us re-key user-channel
    // echoes back to the caller's id without rewriting *every* canonical
    // event globally.
    submitted_product_id: Option<Ustr>,
}

#[cfg(test)]
mod tests {
    mod reports;

    use std::{
        cell::RefCell,
        collections::VecDeque,
        rc::Rc,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use axum::{
        Json, Router,
        extract::{
            State,
            ws::{Message, WebSocket, WebSocketUpgrade},
        },
        http::StatusCode,
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use nautilus_common::{
        cache::Cache,
        enums::Environment,
        live::runner::replace_exec_event_sender,
        messages::{
            ExecutionEvent, ExecutionReport,
            execution::{GenerateOrderStatusReportBuilder, GenerateOrderStatusReportsBuilder},
        },
        msgbus::{publish_instrument, switchboard::get_instrument_topic},
        testing::wait_until_async,
    };
    use nautilus_live::{
        manager::{ExecutionManager, ExecutionManagerConfig},
        node::LiveNode,
    };
    use nautilus_model::{
        accounts::CashAccount,
        enums::{AccountType, LiquiditySide, OrderSide, TimeInForce},
        events::{
            AccountState, OrderAccepted, OrderEventAny, OrderEventType, OrderPendingCancel,
            OrderPendingUpdate, OrderRejected, order::spec::OrderFillVoidedSpec,
        },
        identifiers::{Symbol, TraderId, Venue},
        instruments::{
            CurrencyPair,
            stubs::{crypto_future_btcusdt, crypto_perpetual_ethusdt},
        },
        orders::OrderTestBuilder,
        types::{Currency, Money, Quantity},
    };
    use nautilus_network::websocket::TransportBackend;
    use rstest::rstest;
    use serde_json::{Value, json};
    use ustr::Ustr;

    use self::reports::{
        CASH_PRODUCT, CFM_PRODUCT, ORDER_ID, ReportsVenue, active_order_pages, order,
    };
    use super::*;
    use crate::{
        common::{
            consts::{COINBASE_CLIENT_ID, COINBASE_VENUE},
            enums::{
                CoinbaseContractExpiryType, CoinbaseOrderSide as CbSide,
                CoinbaseOrderStatus as CbStatus, CoinbaseOrderType as CbType,
                CoinbaseProductType as CbProductType, CoinbaseRiskManagedBy,
                CoinbaseTimeInForce as CbTif, CoinbaseTriggerStatus,
            },
        },
        http::parse::parse_instrument,
        websocket::messages::{CoinbaseWsMessage, WsOrderUpdate},
    };

    const CREATE_ORDER: &str = "/api/v3/brokerage/orders";
    const CANCEL_ORDERS: &str = "/api/v3/brokerage/orders/batch_cancel";
    const DISCOVERY_FILLS: &str = concat!(
        "/api/v3/brokerage/orders/historical/fills",
        "?start_sequence_timestamp=2024-01-01T00%3A00%3A00%2B00%3A00&limit=500",
    );

    fn execution_core(config: &CoinbaseExecutionClientConfig) -> ExecutionClientCore {
        let cache = Rc::new(RefCell::new(Cache::default()));

        ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            *COINBASE_CLIENT_ID,
            *COINBASE_VENUE,
            OmsType::Netting,
            config.account_id,
            config.account_type,
            None,
            cache,
        )
    }

    #[rstest]
    #[case::products(BootstrapFailure::Products, "Failed to load Coinbase SPOT products")]
    #[case::server_time(BootstrapFailure::ServerTime, "server time response is missing iso")]
    #[case::websocket(
        BootstrapFailure::WebSocket,
        "WebSocket upgrade rejected with status 400"
    )]
    #[case::subscription(BootstrapFailure::Subscription, "Credentials required for user")]
    #[case::account_state(
        BootstrapFailure::AccountState,
        "failed to request Coinbase account state"
    )]
    #[case::account_registration(
        BootstrapFailure::AccountRegistration,
        "Timeout waiting for account COINBASE-001 to be registered after 30s"
    )]
    #[tokio::test]
    async fn test_failed_bootstrap_cleans_up_and_retries(
        #[case] failure: BootstrapFailure,
        #[case] expected_error: &str,
    ) {
        let mut fixture = BootstrapSpec::new(failure).await;
        let account_id = fixture.client.account_id();
        let failed_pending = fixture.client.pending_tasks.spawner().unwrap();
        let failed_session = fixture.client.session_tasks.spawner().unwrap();

        let authenticated_ws = (failure == BootstrapFailure::Subscription).then(|| {
            let ws = CoinbaseWebSocketClient::new(
                &fixture.client.config.ws_url(),
                fixture.client.config.transport_backend,
                None,
            );

            std::mem::replace(&mut fixture.client.ws_user, ws)
        });

        if matches!(
            failure,
            BootstrapFailure::Products | BootstrapFailure::ServerTime
        ) {
            fixture.query_account();
            wait_bootstrap_signal(&fixture.state.account_requested).await;
            assert!(!fixture.client.pending_tasks.is_empty());
        }

        let result = if failure == BootstrapFailure::AccountRegistration {
            let (result, account) = tokio::join!(fixture.client.connect(), async {
                let account = receive_bootstrap_account(&mut fixture.events).await;
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs_f64(ACCOUNT_REGISTERED_TIMEOUT_SECS))
                    .await;
                tokio::time::resume();
                account
            });
            assert_eq!(account.account_id, account_id);
            result
        } else {
            fixture.client.connect().await
        };

        let error = result.unwrap_err();
        assert!(
            error
                .chain()
                .any(|cause| cause.to_string() == expected_error),
            "{error:#}"
        );
        assert_bootstrap_stopped(&mut fixture.client);

        if matches!(
            failure,
            BootstrapFailure::Subscription
                | BootstrapFailure::AccountState
                | BootstrapFailure::AccountRegistration
        ) {
            wait_bootstrap_signal(&fixture.state.socket_closed).await;
        }

        assert!(matches!(
            fixture.events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        fixture.state.failing.store(false, Ordering::Relaxed);
        fixture.state.release_account.notify_one();

        if let Some(ws) = authenticated_ws {
            fixture.client.replace_user_websocket(ws);
        }

        let (result, account) = tokio::join!(fixture.client.connect(), async {
            let account = receive_bootstrap_account(&mut fixture.events).await;
            fixture
                .cache
                .borrow_mut()
                .add_account(AccountAny::Cash(CashAccount::new(
                    account.clone(),
                    true,
                    false,
                )))
                .unwrap();
            account
        });
        result.unwrap();
        wait_bootstrap_signal(&fixture.state.user_subscribed).await;
        assert_eq!(account.account_id, account_id);
        assert_eq!(fixture.client.get_account().unwrap().id(), account_id);
        assert!(fixture.client.is_connected());
        assert!(fixture.client.ws_user.is_active());
        assert!(fixture.client.session_tasks.is_open());
        assert!(!fixture.client.session_tasks.is_empty());
        assert!(fixture.client.pending_tasks.is_open());
        assert!(failed_pending.spawn(async {}).is_err());
        assert!(failed_session.spawn(async {}).is_err());

        fixture.query_account();
        let queried = receive_bootstrap_account(&mut fixture.events).await;
        assert_eq!(queried.account_id, account_id);
        let mut queried_balances = queried.balances;
        let mut bootstrap_balances = account.balances;
        queried_balances.sort_unstable_by_key(|balance| balance.currency.code);
        bootstrap_balances.sort_unstable_by_key(|balance| balance.currency.code);
        assert_eq!(queried_balances, bootstrap_balances);
        fixture.client.connect().await.unwrap();
        fixture.client.disconnect().await.unwrap();
        assert_bootstrap_stopped(&mut fixture.client);
        wait_bootstrap_signal(&fixture.state.socket_closed).await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn test_failed_bootstrap_preserves_teardown_error() {
        let mut fixture = BootstrapSpec::new(BootstrapFailure::Products).await;
        fixture.fail_account_task().await;

        let error = fixture.client.connect().await.unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Failed to load Coinbase SPOT products")
        );
        assert!(
            error
                .to_string()
                .contains("Failed to terminate Coinbase execution tasks")
        );
        assert!(error.to_string().contains("account task failed"));
        assert_eq!(
            error.chain().nth(1).unwrap().to_string(),
            "Failed to load Coinbase SPOT products"
        );
        assert_bootstrap_stopped(&mut fixture.client);
        fixture.stop().await;
    }

    #[tokio::test]
    async fn test_failed_bootstrap_task_preparation_drains_session() {
        let mut fixture = BootstrapSpec::new(BootstrapFailure::Products).await;
        fixture.fail_account_task().await;
        fixture.client.abort_pending_tasks();
        let consumer = fixture
            .client
            .session_tasks
            .spawn_named("private consumer", std::future::pending())
            .unwrap();
        assert!(consumer.is_active());

        let error = fixture.client.connect().await.unwrap_err();

        assert!(
            error
                .to_string()
                .starts_with("Failed to terminate Coinbase execution tasks:")
        );
        assert!(error.to_string().contains("account task failed"));
        assert!(consumer.is_finished());
        assert_bootstrap_stopped(&mut fixture.client);
        fixture.stop().await;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BootstrapFailure {
        Products,
        ServerTime,
        WebSocket,
        Subscription,
        AccountState,
        AccountRegistration,
    }

    struct BootstrapServer {
        failure: BootstrapFailure,
        failing: AtomicBool,
        account_requested: tokio::sync::Notify,
        release_account: tokio::sync::Notify,
        user_subscribed: tokio::sync::Notify,
        socket_closed: tokio::sync::Notify,
    }

    impl BootstrapServer {
        fn fails(&self, failure: BootstrapFailure) -> bool {
            self.failure == failure && self.failing.load(Ordering::Relaxed)
        }

        async fn products(
            State(state): State<Arc<Self>>,
        ) -> Result<Json<serde_json::Value>, StatusCode> {
            if state.fails(BootstrapFailure::Products) {
                return Err(StatusCode::BAD_REQUEST);
            }

            Ok(Json(
                serde_json::from_str(include_str!("../test_data/http_products.json")).unwrap(),
            ))
        }

        async fn server_time(State(state): State<Arc<Self>>) -> Json<serde_json::Value> {
            if state.fails(BootstrapFailure::ServerTime) {
                return Json(serde_json::json!({}));
            }

            Json(serde_json::json!({"iso": "2024-01-02T03:04:05.123Z"}))
        }

        async fn accounts(
            State(state): State<Arc<Self>>,
        ) -> Result<Json<serde_json::Value>, StatusCode> {
            if state.fails(BootstrapFailure::Products) || state.fails(BootstrapFailure::ServerTime)
            {
                state.account_requested.notify_one();
                state.release_account.notified().await;
            }

            if state.fails(BootstrapFailure::AccountState) {
                state.user_subscribed.notified().await;
                return Err(StatusCode::BAD_REQUEST);
            }

            if state.fails(BootstrapFailure::AccountRegistration) {
                state.user_subscribed.notified().await;
            }

            Ok(Json(
                serde_json::from_str(include_str!("../test_data/http_accounts.json")).unwrap(),
            ))
        }

        async fn upgrade(State(state): State<Arc<Self>>, upgrade: WebSocketUpgrade) -> Response {
            if state.fails(BootstrapFailure::WebSocket) {
                return StatusCode::BAD_REQUEST.into_response();
            }

            upgrade.on_upgrade(|socket| state.run_socket(socket))
        }

        async fn run_socket(self: Arc<Self>, mut socket: WebSocket) {
            let mut subscribed = false;

            while let Some(Ok(message)) = socket.recv().await {
                if let Message::Text(text) = message {
                    let payload: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if payload["channel"] == "user" && !subscribed {
                        assert_eq!(payload["type"], "subscribe");
                        assert!(payload["jwt"].as_str().is_some_and(|jwt| !jwt.is_empty()));
                        subscribed = true;
                        self.user_subscribed.notify_one();
                    }
                }
            }

            self.socket_closed.notify_one();
        }
    }

    struct BootstrapSpec {
        client: CoinbaseExecutionClient,
        cache: Rc<RefCell<Cache>>,
        events: tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        state: Arc<BootstrapServer>,
        server: tokio::task::JoinHandle<()>,
    }

    impl BootstrapSpec {
        async fn new(failure: BootstrapFailure) -> Self {
            let state = Arc::new(BootstrapServer {
                failure,
                failing: AtomicBool::new(true),
                account_requested: tokio::sync::Notify::new(),
                release_account: tokio::sync::Notify::new(),
                user_subscribed: tokio::sync::Notify::new(),
                socket_closed: tokio::sync::Notify::new(),
            });

            let router = Router::new()
                .route(
                    "/api/v3/brokerage/market/products",
                    get(BootstrapServer::products),
                )
                .route("/api/v3/brokerage/time", get(BootstrapServer::server_time))
                .route("/api/v3/brokerage/accounts", get(BootstrapServer::accounts))
                .route("/ws", get(BootstrapServer::upgrade))
                .with_state(Arc::clone(&state));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let key = aws_lc_rs::signature::EcdsaKeyPair::generate_pkcs8(
                &aws_lc_rs::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
                &aws_lc_rs::rand::SystemRandom::new(),
            )
            .unwrap();

            let config = CoinbaseExecutionClientConfig {
                api_key: Some("test-key".into()),
                api_secret: Some(
                    pem::encode(&pem::Pem::new("PRIVATE KEY", key.as_ref().to_vec())).into(),
                ),
                base_url_rest: Some(format!("http://{addr}")),
                base_url_ws: Some(format!("ws://{addr}/ws")),
                max_retries: 0,
                transport_backend: TransportBackend::Tungstenite,
                ..Default::default()
            };

            let cache = Rc::new(RefCell::new(Cache::default()));

            let core = ExecutionClientCore::new(
                TraderId::from("TRADER-001"),
                *COINBASE_CLIENT_ID,
                *COINBASE_VENUE,
                OmsType::Netting,
                config.account_id,
                config.account_type,
                None,
                Rc::clone(&cache),
            );

            let mut client = CoinbaseExecutionClient::new(core, config).unwrap();
            let (emitter, events) = make_emitter();
            client.emitter = emitter;

            Self {
                client,
                cache,
                events,
                state,
                server,
            }
        }

        async fn fail_account_task(&self) {
            let task = self
                .client
                .pending_tasks
                .spawn_named("account task", async { panic!("account task failed") })
                .unwrap();
            wait_until_async(|| async { task.is_finished() }, Duration::from_secs(5)).await;
        }

        async fn stop(self) {
            self.server.abort();
            assert!(self.server.await.unwrap_err().is_cancelled());
        }

        fn query_account(&self) {
            self.client
                .query_account(QueryAccount::new(
                    self.client.core.trader_id,
                    Some(self.client.core.client_id),
                    self.client.core.account_id,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
        }
    }

    async fn receive_bootstrap_account(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) -> AccountState {
        let Some(ExecutionEvent::Account(account)) =
            tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
        else {
            panic!("expected an account state");
        };

        account
    }

    async fn wait_bootstrap_signal(signal: &tokio::sync::Notify) {
        tokio::time::timeout(Duration::from_secs(5), signal.notified())
            .await
            .unwrap();
    }

    fn assert_bootstrap_stopped(client: &mut CoinbaseExecutionClient) {
        assert!(!client.is_connected());
        assert!(!client.ws_user.is_active());
        assert!(!client.ws_user.is_reconnecting());
        assert!(client.ws_user.take_out_rx().is_none());
        assert!(!client.session_tasks.is_open());
        assert!(client.session_tasks.is_empty());
        assert!(!client.pending_tasks.is_open());
        assert!(client.pending_tasks.is_empty());
    }

    #[rstest]
    #[case::timeout(0, 25, 25, "invalid http_timeout_secs: must be positive")]
    #[case::initial(7, 0, 25, "invalid retry_delay_initial_ms: must be positive")]
    #[case::cap_below_initial(
        7,
        25,
        24,
        "invalid retry_delay_max_ms: delay_max must be >= delay_initial"
    )]
    #[case::cap_above_limit(
        7,
        25,
        18_446_744_073_710,
        "invalid retry_delay_max_ms: delay_max exceeds maximum representable duration (≈584 years)"
    )]
    fn test_execution_client_rejects_invalid_http_timing(
        #[case] http_timeout_secs: u64,
        #[case] retry_delay_initial_ms: u64,
        #[case] retry_delay_max_ms: u64,
        #[case] expected_error: &str,
        #[values(0, 3)] max_retries: u32,
    ) {
        let config = CoinbaseExecutionClientConfig {
            api_key: Some("test-key".into()),
            api_secret: Some("test-secret".into()),
            http_timeout_secs,
            max_retries,
            retry_delay_initial_ms,
            retry_delay_max_ms,
            ..Default::default()
        };

        let core = execution_core(&config);

        let result = CoinbaseExecutionClient::new(core, config);

        assert_eq!(
            result.err().map(|e| e.to_string()).as_deref(),
            Some(expected_error),
        );
    }

    #[rstest]
    #[case::success(25, StatusCode::OK)]
    #[case::at_limit(18_446_744_073_709, StatusCode::OK)]
    #[case::retryable_failure(25, StatusCode::SERVICE_UNAVAILABLE)]
    #[tokio::test]
    async fn test_execution_client_get_runs_once_with_zero_retries(
        #[case] delay_ms: u64,
        #[case] status: StatusCode,
    ) {
        let requests = Arc::new(AtomicUsize::new(0));
        let wire_requests = Arc::clone(&requests);
        let product: serde_json::Value =
            serde_json::from_str(include_str!("../test_data/http_product.json")).unwrap();
        let wire_product = product.clone();

        let router = Router::new().route(
            "/api/v3/brokerage/market/products/BTC-USD",
            get(move || async move {
                wire_requests.fetch_add(1, Ordering::Relaxed);
                (status, Json(wire_product))
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let url = format!("http://{addr}");

        // Use the mock as its own proxy to keep the test independent of ambient proxy settings
        let config = CoinbaseExecutionClientConfig {
            api_key: Some("test-key".into()),
            api_secret: Some("test-secret".into()),
            base_url_rest: Some(url.clone()),
            proxy_url: Some(url.into()),
            http_timeout_secs: 7,
            max_retries: 0,
            retry_delay_initial_ms: delay_ms,
            retry_delay_max_ms: delay_ms,
            ..Default::default()
        };

        let core = execution_core(&config);
        let client = CoinbaseExecutionClient::new(core, config).unwrap();

        let result = client.http_client.get_product("BTC-USD").await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());

        if status.is_success() {
            assert_eq!(result.unwrap(), product);
        } else {
            assert!(matches!(result, Err(CoinbaseHttpError::Exchange(_))));
        }

        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[rstest]
    #[case::limit(101, false, 100)]
    #[case::repeated(3, true, 1)]
    fn test_cancel_batch_len(
        #[case] count: usize,
        #[case] repeated: bool,
        #[case] expected: usize,
    ) {
        let requests: Vec<_> = (0..count)
            .map(|index| CancelRequest {
                strategy_id: StrategyId::from("S-BATCH"),
                instrument_id: InstrumentId::from("BTC-USD.COINBASE"),
                client_order_id: Some(ClientOrderId::from(format!("C-{index}"))),
                venue_order_id: VenueOrderId::from(format!(
                    "V-{}",
                    if repeated { 0 } else { index }
                )),
                command_id: UUID4::new(),
            })
            .collect();

        assert_eq!(cancel_batch_len(&requests), expected);
    }

    #[rstest]
    #[case::empty(vec![], None)]
    #[case::missing(vec![cancel_failure("VENUE-1")], None)]
    #[case::success(vec![cancel_failure("other"), cancel_success("venue-1")], None)]
    #[case::reordered(
        vec![cancel_success("other"), cancel_failure("venue-1")],
        Some("cancel-order-rejected: UNKNOWN_CANCEL_ORDER")
    )]
    #[case::duplicate(
        vec![cancel_failure("venue-1"), cancel_failure("venue-1")],
        Some("cancel-order-rejected: UNKNOWN_CANCEL_ORDER")
    )]
    #[case::failure_first(vec![cancel_failure("venue-1"), cancel_success("venue-1")], None)]
    #[case::success_first(vec![cancel_success("venue-1"), cancel_failure("venue-1")], None)]
    #[case::no_reason(
        vec![json!({"order_id": "venue-1", "success": false})],
        Some("cancel-order-rejected: ")
    )]
    #[case::later_reason(
        vec![json!({"order_id": "venue-1", "success": false}), cancel_failure("venue-1")],
        Some("cancel-order-rejected: UNKNOWN_CANCEL_ORDER")
    )]
    #[case::different_reasons(
        vec![cancel_failure("venue-1"), json!({
            "order_id": "venue-1", "success": false, "failure_reason": "UNKNOWN_CANCEL_FAILURE_REASON"
        })],
        Some("cancel-order-rejected: UNKNOWN_CANCEL_ORDER")
    )]
    #[tokio::test]
    async fn test_cancel_order_correlates_results(
        #[case] results: Vec<Value>,
        #[case] expected: Option<&str>,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.state
            .lock()
            .cancel_responses
            .push_back(json!({"results": results}));
        let cmd = cancel_command("venue-1", "client-1", "S-CANCEL");
        let client = spec.client.as_ref().unwrap();
        client.cancel_order(cmd.clone()).unwrap();
        wait_for_commands(client).await;

        if let Some(reason) = expected {
            assert_cancel_rejected(&mut spec.rx, &cmd, reason);
        }

        assert!(spec.rx.try_recv().is_err());
        let state = spec.state.lock();
        assert_eq!(state.requests, [CANCEL_ORDERS]);
        assert_eq!(state.cancel_requests, [json!({"order_ids": ["venue-1"]})]);
    }

    #[tokio::test]
    async fn test_batch_cancel_correlates_results_per_request() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.state.lock().cancel_responses = VecDeque::from([
            json!({"results": [
                cancel_failure("other"),
                {"order_id": "venue-5", "success": false, "failure_reason": "UNKNOWN_CANCEL_FAILURE_REASON"},
                cancel_failure("venue-3"),
                cancel_failure("venue-1"),
                cancel_success("venue-2"),
                cancel_failure("venue-3"),
                cancel_success("venue-1"),
                cancel_failure("venue-1")
            ]}),
            json!({"results": [cancel_failure("venue-1")]}),
        ]);
        let rejected = cancel_command("venue-3", "client-3", "S-THIRD");
        let sibling = cancel_command("venue-5", "client-5", "S-FIFTH");
        let repeated = cancel_command("venue-1", "client-1", "S-FIRST");
        let cancels = vec![
            cancel_command("venue-1", "client-1", "S-FIRST"),
            cancel_command("venue-2", "client-2", "S-SECOND"),
            rejected.clone(),
            cancel_command("venue-4", "client-4", "S-MISSING"),
            sibling.clone(),
            repeated.clone(),
        ];

        let cmd = BatchCancelOrders::new(
            rejected.trader_id,
            rejected.client_id,
            StrategyId::from("S-BATCH"),
            rejected.instrument_id,
            cancels,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        let client = spec.client.as_ref().unwrap();
        client.batch_cancel_orders(cmd).unwrap();
        wait_for_commands(client).await;

        let reason = "batch-cancel-rejected: UNKNOWN_CANCEL_ORDER";
        assert_cancel_rejected(
            &mut spec.rx,
            &sibling,
            "batch-cancel-rejected: UNKNOWN_CANCEL_FAILURE_REASON",
        );
        assert_cancel_rejected(&mut spec.rx, &rejected, reason);
        assert_cancel_rejected(&mut spec.rx, &repeated, reason);
        assert!(spec.rx.try_recv().is_err());
        let state = spec.state.lock();
        assert_eq!(state.requests, [CANCEL_ORDERS; 2]);
        assert_eq!(
            state.cancel_requests,
            [
                json!({"order_ids": ["venue-1", "venue-2", "venue-3", "venue-4", "venue-5"]}),
                json!({"order_ids": ["venue-1"]}),
            ]
        );
    }

    #[tokio::test]
    async fn test_cancel_all_correlates_results_with_known_client_ids() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);

        {
            let mut state = spec.state.lock();
            state.order["order"] = order(CASH_PRODUCT, "SPOT", "OPEN", "venue-1");
            let mut external = order(CASH_PRODUCT, "SPOT", "OPEN", "venue-2");
            external["client_order_id"] = "".into();
            state
                .orders
                .insert("venue-2".into(), json!({"order": external}));
            state.cancel_responses.push_back(json!({"results": [
                cancel_failure("venue-2"), cancel_failure("venue-1"), cancel_failure("venue-1")
            ]}));
        }

        let expected = cancel_command("venue-1", "client-order-1", "S-CANCEL-ALL");

        let cmd = CancelAllOrders::new(
            expected.trader_id,
            expected.client_id,
            expected.strategy_id,
            expected.instrument_id,
            None,
            expected.command_id,
            UnixNanos::default(),
            None,
            None,
            None,
        );

        let client = spec.client.as_ref().unwrap();
        client.cancel_all_orders(cmd).unwrap();
        wait_for_commands(client).await;

        assert_cancel_rejected(
            &mut spec.rx,
            &expected,
            "cancel-all-rejected: UNKNOWN_CANCEL_ORDER",
        );
        assert!(spec.rx.try_recv().is_err());
        let state = spec.state.lock();
        assert_eq!(
            state.requests,
            [
                "/api/v3/brokerage/orders/historical/batch?product_ids=BTC-USD",
                CANCEL_ORDERS,
            ]
        );
        assert_eq!(
            state.cancel_requests,
            [json!({"order_ids": ["venue-1", "venue-2"]})]
        );
    }

    fn cancel_success(venue_order_id: &str) -> Value {
        cancel_result(
            include_str!("../test_data/http_cancel_order.json"),
            venue_order_id,
        )
    }

    fn cancel_failure(venue_order_id: &str) -> Value {
        cancel_result(
            include_str!("../test_data/http_cancel_order_rejected.json"),
            venue_order_id,
        )
    }

    fn cancel_result(fixture: &str, venue_order_id: &str) -> Value {
        let mut response: Value = serde_json::from_str(fixture).unwrap();
        let mut row = response["results"][0].take();
        row["order_id"] = venue_order_id.into();
        row
    }

    fn cancel_command(
        venue_order_id: &str,
        client_order_id: &str,
        strategy_id: &str,
    ) -> CancelOrder {
        CancelOrder::new(
            TraderId::from("TRADER-001"),
            Some(*COINBASE_CLIENT_ID),
            StrategyId::from(strategy_id),
            InstrumentId::from("BTC-USD.COINBASE"),
            ClientOrderId::from(client_order_id),
            Some(VenueOrderId::from(venue_order_id)),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    }

    fn assert_cancel_rejected(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        cmd: &CancelOrder,
        reason: &str,
    ) {
        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) = event else {
            panic!("expected cancel rejection, was {event:?}");
        };

        assert_eq!(event.trader_id, cmd.trader_id);
        assert_eq!(event.strategy_id, cmd.strategy_id);
        assert_eq!(event.instrument_id, cmd.instrument_id);
        assert_eq!(event.client_order_id, cmd.client_order_id);
        assert_eq!(event.account_id, Some(AccountId::from("COINBASE-001")));
        assert_eq!(event.venue_order_id, cmd.venue_order_id);
        assert_eq!(event.causation_id, Some(cmd.command_id));
        assert_eq!(event.reason.as_str(), reason);
        assert!(!event.reconciliation);
    }

    #[rstest]
    #[case::not_sent(CoinbaseHttpError::auth("No credentials configured"), Some(false))]
    #[case::venue_rejected(
        CoinbaseHttpError::bad_request("HTTP 400: invalid cancellation"),
        Some(true)
    )]
    #[case::ambiguous(CoinbaseHttpError::Timeout, None)]
    #[case::unclassified(CoinbaseHttpError::rate_limit(None), None)]
    fn test_batch_cancel_failure_preserves_child_identity(
        #[case] error: CoinbaseHttpError,
        #[case] rejected: Option<bool>,
    ) {
        let (emitter, mut receiver) = make_emitter();
        let clock = AtomicTime::new(false, UnixNanos::from(53));

        let requests = [0, 1, 2].map(|index| CancelRequest {
            strategy_id: StrategyId::from(format!("S-BATCH-{index}")),
            instrument_id: InstrumentId::from(if index == 0 {
                "BTC-USD.COINBASE"
            } else {
                "ETH-USD.COINBASE"
            }),
            client_order_id: (index != 1).then(|| ClientOrderId::from(format!("O-BATCH-{index}"))),
            venue_order_id: VenueOrderId::from(format!("V-BATCH-{index}")),
            command_id: UUID4::new(),
        });

        let error = anyhow::Error::new(error);
        emit_batch_cancel_failure(&emitter, &clock, &requests, "batch_cancel_orders", &error);
        if let Some(rejected) = rejected {
            for request in requests
                .iter()
                .filter(|request| request.client_order_id.is_some())
            {
                let ExecutionEvent::Order(event) = receiver.try_recv().unwrap() else {
                    panic!("expected cancellation outcome");
                };

                let (strategy, instrument, client, venue, cause, reason, ts_event) = match event {
                    OrderEventAny::CancelDenied(event) if !rejected => (
                        event.strategy_id,
                        event.instrument_id,
                        event.client_order_id,
                        event.venue_order_id,
                        event.causation_id,
                        event.reason,
                        event.ts_event,
                    ),
                    OrderEventAny::CancelRejected(event) if rejected => (
                        event.strategy_id,
                        event.instrument_id,
                        event.client_order_id,
                        event.venue_order_id,
                        event.causation_id,
                        event.reason,
                        event.ts_event,
                    ),
                    other => panic!("unexpected cancellation outcome {other:?}"),
                };

                assert_eq!(
                    (
                        strategy,
                        instrument,
                        client,
                        venue,
                        cause,
                        reason.as_str(),
                        ts_event
                    ),
                    (
                        request.strategy_id,
                        request.instrument_id,
                        request.client_order_id.unwrap(),
                        Some(request.venue_order_id),
                        Some(request.command_id),
                        error.to_string().as_str(),
                        UnixNanos::from(53)
                    )
                );
            }
        }

        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    #[case::cash(AccountType::Cash, true, false)]
    #[case::margin_cached(AccountType::Margin, true, true)]
    #[case::margin_uncached(AccountType::Margin, false, false)]
    fn test_bulk_position_coverage(
        #[case] account_type: AccountType,
        #[case] cached: bool,
        #[case] expected: bool,
        #[values(false, true)] perpetual: bool,
    ) {
        let cache = Rc::new(RefCell::new(Cache::default()));

        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            ClientId::from("COINBASE-TEST"),
            *COINBASE_VENUE,
            OmsType::Netting,
            AccountId::from("COINBASE-001"),
            account_type,
            None,
            cache,
        );

        let config = CoinbaseExecutionClientConfig {
            api_key: Some("test-key".into()),
            api_secret: Some("test-secret".into()),
            account_type,
            ..Default::default()
        };

        let client = CoinbaseExecutionClient::new(core, config).unwrap();

        let instrument = if perpetual {
            let mut instrument = crypto_perpetual_ethusdt();
            instrument.id = InstrumentId::from("ETH-PERP.COINBASE");
            InstrumentAny::CryptoPerpetual(instrument)
        } else {
            let mut instrument =
                crypto_future_btcusdt(2, 6, Price::from("0.01"), Quantity::from("0.000001"));
            instrument.id = InstrumentId::from("BIP-20DEC30-CDE.COINBASE");
            InstrumentAny::CryptoFuture(instrument)
        };

        let instrument_id = instrument.id();

        if cached {
            client.instruments_cache.store(AHashMap::from([(
                instrument_id.symbol.as_str().to_owned(),
                instrument,
            )]));
        }

        assert_eq!(
            client.provides_bulk_position_coverage(instrument_id),
            expected
        );
        let foreign_id = InstrumentId::new(instrument_id.symbol, Venue::from("OTHER"));
        assert!(!client.provides_bulk_position_coverage(foreign_id));
        assert!(!client.provides_bulk_position_coverage(InstrumentId::from("BTC-USD.COINBASE")));
        assert!(!client.provides_bulk_position_coverage(InstrumentId::from("UNKNOWN.COINBASE")));
    }

    #[rstest]
    fn test_exec_submit_order_denies_unsupported_order_type() {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let (emitter, mut rx) = make_emitter();
        let trader_id = TraderId::from("TRADER-001");
        let client_id = ClientId::from("COINBASE-TEST");

        let core = ExecutionClientCore::new(
            trader_id,
            client_id,
            *COINBASE_VENUE,
            OmsType::Netting,
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
            Rc::clone(&cache),
        );

        let config = CoinbaseExecutionClientConfig {
            api_key: Some("test-key".into()),
            api_secret: Some("test-secret".into()),
            base_url_rest: Some("http://127.0.0.1:1".into()),
            ..Default::default()
        };

        let mut client = CoinbaseExecutionClient::new(core, config).unwrap();
        client.emitter = emitter;
        let instrument = test_instrument();
        let instrument_id = instrument.id();

        client
            .instruments_cache
            .insert(instrument_id.symbol.to_string(), instrument);

        let order = OrderTestBuilder::new(OrderType::MarketToLimit)
            .trader_id(trader_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-UNSUPPORTED-TYPE"))
            .quantity(Quantity::from("0.1"))
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), false)
            .unwrap();

        client
            .submit_order(SubmitOrder::from_order(
                &order,
                trader_id,
                Some(client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
            ))
            .unwrap();

        let event = rx.try_recv().expect("missing OrderDenied");

        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
            panic!("Expected OrderDenied, was {event:?}");
        };

        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.reason, "UNSUPPORTED_ORDER_TYPE: MARKET_TO_LIMIT");
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(client.pending_tasks.is_empty());
    }

    #[rstest]
    fn test_submit_local_command_failure_classification() {
        let err = anyhow::anyhow!("Unsupported Coinbase order configuration");

        assert!(is_coinbase_local_command_failure(&err));
        assert!(!is_coinbase_explicit_command_rejection(&err));
        assert!(!is_coinbase_ambiguous_command_failure(&err));
    }

    #[rstest]
    fn test_submit_http_exchange_failure_classification() {
        let err = anyhow::Error::new(CoinbaseHttpError::exchange("HTTP 500: unavailable"))
            .context("failed to submit order");

        assert!(!is_coinbase_local_command_failure(&err));
        assert!(!is_coinbase_explicit_command_rejection(&err));
        assert!(is_coinbase_ambiguous_command_failure(&err));
    }

    #[rstest]
    fn test_submit_http_bad_request_failure_classification() {
        let err = anyhow::Error::new(CoinbaseHttpError::bad_request("HTTP 400: bad request"))
            .context("failed to submit order");

        assert!(!is_coinbase_local_command_failure(&err));
        assert!(is_coinbase_explicit_command_rejection(&err));
        assert!(!is_coinbase_ambiguous_command_failure(&err));
    }

    #[rstest]
    #[case(401)]
    #[case(403)]
    fn test_submit_http_auth_failure_classification(#[case] status: u16) {
        let err = anyhow::Error::new(CoinbaseHttpError::auth(format!(
            "HTTP {status}: authentication failed"
        )))
        .context("failed to submit order");

        assert!(!is_coinbase_local_command_failure(&err));
        assert!(is_coinbase_explicit_command_rejection(&err));
        assert!(!is_coinbase_ambiguous_command_failure(&err));
    }

    #[rstest]
    fn test_submit_http_rate_limit_failure_classification() {
        let err = anyhow::Error::new(CoinbaseHttpError::rate_limit(None))
            .context("failed to submit order");

        assert!(!is_coinbase_local_command_failure(&err));
        assert!(!is_coinbase_explicit_command_rejection(&err));
        assert!(is_coinbase_ambiguous_submit_failure(&err));
        assert!(!is_coinbase_ambiguous_command_failure(&err));
    }

    #[rstest]
    #[case::transport(CoinbaseHttpError::transport("connection closed"))]
    #[case::timeout(CoinbaseHttpError::Timeout)]
    #[case::rate_limit(CoinbaseHttpError::rate_limit(Some(1_000)))]
    #[case::server_error(CoinbaseHttpError::exchange("HTTP 503: unavailable"))]
    #[case::malformed_ack(CoinbaseHttpError::Serde(
        serde_json::from_value::<CreateOrderResponse>(serde_json::Value::Null).unwrap_err()
    ))]
    fn test_ambiguous_submit_failure_retains_context(#[case] failure: CoinbaseHttpError) {
        let (emitter, mut rx) = make_emitter();
        let order_contexts = Arc::new(Mutex::new(AHashMap::new()));

        let context = OrderContext {
            price: Some(Price::from("100.00")),
            trigger_price: Some(Price::from("99.00")),
            trigger_type: Some(TriggerType::LastPrice),
            expire_time: Some(UnixNanos::from(1)),
            post_only: true,
            submitted_product_id: Some(Ustr::from("BTC-USDC")),
        };
        order_contexts
            .lock()
            .insert("client-1".to_string(), context.clone());
        let err = anyhow::Error::new(failure).context("failed to submit order");

        handle_coinbase_submit_failure(
            &err,
            &order_contexts,
            &emitter,
            StrategyId::from("S-001"),
            InstrumentId::from("BTC-USD.COINBASE"),
            ClientOrderId::from("client-1"),
            UnixNanos::default(),
            None,
        );

        assert!(rx.try_recv().is_err());
        {
            let map = order_contexts.lock();
            let retained = map.get("client-1").expect("submit context retained");
            assert_eq!(retained.price, context.price);
            assert_eq!(retained.trigger_price, context.trigger_price);
            assert_eq!(retained.trigger_type, context.trigger_type);
            assert_eq!(retained.expire_time, context.expire_time);
            assert_eq!(retained.post_only, context.post_only);
            assert_eq!(retained.submitted_product_id, context.submitted_product_id);
        }
    }

    #[rstest]
    #[case(None)]
    #[case(Some(400))]
    #[case(Some(401))]
    #[case(Some(403))]
    fn test_definitive_submit_failure_rejects_and_removes_context(#[case] status: Option<u16>) {
        let (emitter, mut rx) = make_emitter();
        let order_contexts = Mutex::new(AHashMap::from_iter([(
            "client-rejected".to_string(),
            make_limit_context(),
        )]));
        let (err, reason) = match status {
            None => (
                anyhow::anyhow!("Unsupported Coinbase order configuration"),
                "submit-order-error: Unsupported Coinbase order configuration".to_string(),
            ),
            Some(400) => (
                anyhow::Error::new(CoinbaseHttpError::bad_request("HTTP 400: refused")),
                "submit-order-rejected: bad request: HTTP 400: refused".to_string(),
            ),
            Some(status @ (401 | 403)) => (
                anyhow::Error::new(CoinbaseHttpError::auth(format!("HTTP {status}: refused"))),
                format!("submit-order-rejected: auth error: HTTP {status}: refused"),
            ),
            Some(status) => panic!("unsupported status {status}"),
        };

        handle_coinbase_submit_failure(
            &err,
            &order_contexts,
            &emitter,
            StrategyId::from("S-REJECT"),
            InstrumentId::from("BTC-USD.COINBASE"),
            ClientOrderId::from("client-rejected"),
            UnixNanos::from(42_u64),
            None,
        );

        assert!(order_contexts.lock().is_empty());
        let event = rx.try_recv().expect("order rejection emitted");
        let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event else {
            panic!("expected OrderRejected event, was {event:?}");
        };
        assert_eq!(rejected.trader_id, TraderId::from("TRADER-001"));
        assert_eq!(rejected.strategy_id, StrategyId::from("S-REJECT"));
        assert_eq!(
            rejected.instrument_id,
            InstrumentId::from("BTC-USD.COINBASE")
        );
        assert_eq!(
            rejected.client_order_id,
            ClientOrderId::from("client-rejected")
        );
        assert_eq!(rejected.account_id, AccountId::from("COINBASE-001"));
        assert_eq!(rejected.reason, reason);
        assert_eq!(rejected.ts_event, UnixNanos::from(42_u64));
        assert!(!rejected.reconciliation);
        assert!(!rejected.due_post_only);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_submit_unmapped_http_4xx_failure_classification() {
        let err = anyhow::Error::new(CoinbaseHttpError::http(409, "conflict"))
            .context("failed to submit order");

        assert!(!is_coinbase_local_command_failure(&err));
        assert!(!is_coinbase_explicit_command_rejection(&err));
        assert!(!is_coinbase_ambiguous_command_failure(&err));
    }

    #[rstest]
    fn test_submit_local_auth_failure_classification() {
        let err = anyhow::Error::new(CoinbaseHttpError::auth("No credentials configured"))
            .context("failed to submit order");

        assert!(is_coinbase_local_command_failure(&err));
        assert!(!is_coinbase_explicit_command_rejection(&err));
        assert!(!is_coinbase_ambiguous_command_failure(&err));
    }

    #[rstest]
    fn test_instrument_subscription_follows_replacement_user_websocket() {
        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            ClientId::from("COINBASE"),
            *COINBASE_VENUE,
            OmsType::Netting,
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
            Rc::new(RefCell::new(Cache::default())),
        );

        let config = CoinbaseExecutionClientConfig {
            api_key: Some("test-key".into()),
            api_secret: Some("test-secret".into()),
            ..Default::default()
        };

        let replacement =
            CoinbaseWebSocketClient::new(&config.ws_url(), config.transport_backend, None);
        let mut client = CoinbaseExecutionClient::new(core, config).unwrap();
        let old_instruments = Arc::clone(client.ws_user.instruments());
        client.subscribe_instruments();
        client.replace_user_websocket(replacement);
        let instrument = test_instrument();
        let id = instrument.id();
        publish_instrument(get_instrument_topic(id), &instrument);

        assert_eq!(
            client.ws_user.instruments().get_cloned(&id),
            Some(instrument),
        );
        assert!(!old_instruments.contains_key(&id));
    }

    fn test_instrument() -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new("BTC-USD"), *COINBASE_VENUE);
        InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("BTC-USD"))
                .base_currency(Currency::get_or_create_crypto("BTC"))
                .quote_currency(Currency::get_or_create_crypto("USD"))
                .price_precision(2)
                .size_precision(8)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.00000001"))
                .min_quantity(Quantity::from("0.00000001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn make_emitter() -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut emitter = ExecutionEventEmitter::new(
            get_atomic_clock_realtime(),
            TraderId::from("TRADER-001"),
            AccountId::new("COINBASE-001"),
            AccountType::Cash,
            None,
        );
        emitter.set_sender(tx);
        (emitter, rx)
    }

    fn make_user_order_update(
        cumulative: &str,
        leaves: &str,
        avg_price: &str,
        total_fees: &str,
        status: CbStatus,
    ) -> WsOrderUpdate {
        WsOrderUpdate {
            order_id: "venue-1".to_string(),
            client_order_id: "client-1".to_string(),
            contract_expiry_type: CoinbaseContractExpiryType::Unknown,
            cumulative_quantity: cumulative.to_string(),
            leaves_quantity: leaves.to_string(),
            avg_price: avg_price.to_string(),
            total_fees: total_fees.to_string(),
            status,
            product_id: Ustr::from("BTC-USD"),
            product_type: CbProductType::Spot,
            creation_time: String::new(),
            order_side: CbSide::Buy,
            order_type: CbType::Limit,
            risk_managed_by: CoinbaseRiskManagedBy::Unknown,
            time_in_force: CbTif::GoodUntilCancelled,
            trigger_status: CoinbaseTriggerStatus::InvalidOrderType,
            cancel_reason: String::new(),
            reject_reason: String::new(),
            total_value_after_fees: String::new(),
            limit_price: None,
        }
    }

    fn make_carrier(update: WsOrderUpdate) -> UserOrderUpdate {
        make_carrier_with_kind(update, false)
    }

    fn make_limit_context() -> OrderContext {
        OrderContext {
            price: Some(Price::from("100.00")),
            ..OrderContext::default()
        }
    }

    fn make_carrier_with_kind(update: WsOrderUpdate, is_snapshot: bool) -> UserOrderUpdate {
        make_carrier_with_instrument(update, test_instrument(), is_snapshot)
    }

    fn make_carrier_with_instrument(
        update: WsOrderUpdate,
        instrument: InstrumentAny,
        is_snapshot: bool,
    ) -> UserOrderUpdate {
        let report = crate::websocket::parse::parse_ws_user_event_to_order_status_report(
            &update,
            &instrument,
            AccountId::new("COINBASE-001"),
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        UserOrderUpdate {
            report: Box::new(report),
            update: Box::new(update),
            instrument,
            is_snapshot,
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        }
    }

    struct RecoverySpec {
        recovery: UserOrderRecovery,
        rx: tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        state: Arc<Mutex<RecoveryResponses>>,
        server: tokio::task::JoinHandle<()>,
        client: Option<CoinbaseExecutionClient>,
    }

    struct RecoveryResponses {
        order: serde_json::Value,
        submit_status: StatusCode,
        submit_requests: Vec<Value>,
        cancel_requests: Vec<Value>,
        cancel_responses: VecDeque<Value>,
        fills: serde_json::Value,
        fills_discovery_pages: AHashMap<String, (StatusCode, Value)>,
        fills_targeted: Option<serde_json::Value>,
        fail_fills: bool,
        fail_order: bool,
        fail_history: bool,
        orders: AHashMap<String, serde_json::Value>,
        discover_orders: bool,
        on_discovery: Option<Box<dyn FnOnce() + Send>>,
        requests: Vec<String>,
        on_order: Option<Box<dyn FnOnce() + Send>>,
        discovery_gate: Option<Arc<ReadGate>>,
        history_gate: Option<Arc<ReadGate>>,
        order_gate: Option<Arc<ReadGate>>,
    }

    #[derive(Default)]
    struct ReadGate {
        started: tokio::sync::Notify,
        released: tokio::sync::Notify,
    }

    impl RecoverySpec {
        async fn new() -> Self {
            let mut order: serde_json::Value =
                serde_json::from_str(include_str!("../test_data/http_order.json")).unwrap();
            order["order"]["order_id"] = "venue-1".into();
            order["order"]["client_order_id"] = "client-1".into();
            order["order"]["order_configuration"]["limit_limit_gtc"]["base_size"] = "1.0".into();
            order["order"]["status"] = "FILLED".into();
            order["order"]["filled_size"] = "1.0".into();
            order["order"]["average_filled_price"] = "112.00".into();
            order["order"]["created_time"] = "2024-01-15T09:59:00Z".into();
            order["order"]["last_fill_time"] = "2024-01-15T10:31:00Z".into();
            let fixture: serde_json::Value =
                serde_json::from_str(include_str!("../test_data/http_fills.json")).unwrap();
            let mut first = fixture["fills"][0].clone();
            first["order_id"] = "venue-1".into();
            first["trade_id"] = "trade-alpha".into();
            first["size"] = "0.4".into();
            first["price"] = "100.00".into();
            first["commission"] = "0.04".into();
            let mut second = first.clone();
            second["trade_id"] = "trade-beta".into();
            second["size"] = "0.6".into();
            second["price"] = "120.00".into();
            second["commission"] = "0.06".into();
            second["trade_time"] = "2024-01-15T10:31:00Z".into();
            second["liquidity_indicator"] = "TAKER".into();

            let state = Arc::new(Mutex::new(RecoveryResponses {
                order,
                submit_status: StatusCode::OK,
                submit_requests: Vec::new(),
                cancel_requests: Vec::new(),
                cancel_responses: VecDeque::new(),
                fills: serde_json::json!({"fills": [second, first], "cursor": ""}),
                fills_discovery_pages: AHashMap::new(),
                fills_targeted: None,
                fail_fills: false,
                fail_order: false,
                fail_history: false,
                orders: AHashMap::new(),
                discover_orders: true,
                on_discovery: None,
                requests: Vec::new(),
                on_order: None,
                discovery_gate: None,
                history_gate: None,
                order_gate: None,
            }));

            let router = axum::Router::new().fallback(axum::routing::any({
                let state = Arc::clone(&state);
                move |uri: axum::http::Uri| {
                    let state = Arc::clone(&state);

                    async move {
                        let gate = {
                            let mut state = state.lock();
                            if uri.path().ends_with("/fills") {
                                state.discovery_gate.take()
                            } else if uri.path().ends_with("/batch") {
                                state.history_gate.take()
                            } else {
                                state.order_gate.take()
                            }
                        };

                        if let Some(gate) = gate {
                            gate.started.notify_one();
                            gate.released.notified().await;
                        }

                        let (status, value) = state.lock().response(&uri);
                        (status, axum::Json(value))
                    }
                }
            }));

            let submit = post({
                let state = Arc::clone(&state);
                move |uri: axum::http::Uri, Json(body): Json<Value>| async move {
                    let gate = state.lock().order_gate.take();
                    if let Some(gate) = gate {
                        gate.started.notify_one();
                        gate.released.notified().await;
                    }

                    let mut state = state.lock();
                    state.submit_requests.push(body);
                    let (status, value) = state.response(&uri);
                    (status, Json(value))
                }
            });

            let cancel = post({
                let state = Arc::clone(&state);
                move |Json(body): Json<Value>| async move {
                    let mut state = state.lock();
                    state.requests.push(CANCEL_ORDERS.to_string());
                    state.cancel_requests.push(body);
                    let response = state.cancel_responses.pop_front().unwrap();
                    Json(response)
                }
            });

            let router = router
                .route(CREATE_ORDER, submit)
                .route(CANCEL_ORDERS, cancel);

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let rng = aws_lc_rs::rand::SystemRandom::new();
            let key = aws_lc_rs::signature::EcdsaKeyPair::generate_pkcs8(
                &aws_lc_rs::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
                &rng,
            )
            .unwrap();
            let pem = pem::encode(&pem::Pem::new("PRIVATE KEY", key.as_ref().to_vec()));
            let credential = CoinbaseCredential::new("test-key".into(), pem);

            let http_client = CoinbaseHttpClient::with_credentials(
                credential,
                crate::common::enums::CoinbaseEnvironment::Live,
                5,
                None,
                Some(RetryConfig {
                    max_retries: 0,
                    ..Default::default()
                }),
            )
            .unwrap();

            http_client.set_base_url(format!("http://{addr}"));
            let instrument = test_instrument();
            http_client.cache_instrument(&instrument);
            let (emitter, rx) = make_emitter();

            let recovery = UserOrderRecovery {
                http_client,
                emitter,
                instruments: Arc::new(AtomicMap::from(AHashMap::from([(
                    "BTC-USD".into(),
                    instrument,
                )]))),
                observed: Arc::new(Mutex::new(AHashMap::new())),
                pending: Arc::new(Mutex::new(AHashMap::new())),
                published: Arc::new(tokio::sync::Mutex::new(AHashMap::new())),
                ts_closed: Arc::new(Mutex::new(AHashMap::new())),
                order_contexts: Arc::new(Mutex::new(AHashMap::new())),
                external_order_contexts: Arc::new(Mutex::new(AHashMap::new())),
                lifecycle: Arc::new(Mutex::new(RecoveryLifecycle::new(
                    TraderId::from("TRADER-001"),
                    AccountId::from("COINBASE-001"),
                    AccountType::Cash,
                ))),
                start: crate::http::parse::parse_rfc3339_timestamp("2024-01-01T00:00:00Z").unwrap(),
            };

            Self {
                recovery,
                rx,
                state,
                server,
                client: None,
            }
        }

        fn cache_usdc_instrument(&self) -> InstrumentAny {
            let InstrumentAny::CurrencyPair(mut pair) = test_instrument() else {
                unreachable!()
            };

            pair.id = InstrumentId::from("BTC-USDC.COINBASE");
            pair.raw_symbol = Symbol::from("BTC-USDC");
            pair.quote_currency = Currency::USDC();
            let instrument = InstrumentAny::CurrencyPair(pair);
            self.recovery.http_client.cache_instrument(&instrument);
            self.recovery
                .instruments
                .store(AHashMap::from([("BTC-USDC".into(), instrument.clone())]));

            instrument
        }

        async fn open_external(&mut self, size: &str) -> LiveNode {
            self.open_external_for(StrategyId::external(), size).await
        }

        async fn open_external_for(&mut self, strategy_id: StrategyId, size: &str) -> LiveNode {
            let node = recovery_node();
            if !strategy_id.is_external() {
                node.kernel()
                    .cache
                    .borrow_mut()
                    .register_external_order_claims(
                        strategy_id,
                        &[InstrumentId::from("BTC-USD.COINBASE")],
                    )
                    .unwrap();
            }

            self.attach(&node);
            let initial = make_user_order_update("0", size, "0", "0", CbStatus::Open);
            Box::pin(self.receive(make_carrier(initial))).await;
            self.apply(&node);
            node
        }

        fn set_partial(&self, status: &str) {
            let mut state = self.state.lock();
            state.order["order"]["status"] = status.into();
            state.order["order"]["filled_size"] = "0.4".into();
            state.order["order"]["average_filled_price"] = "100.00".into();
            state.fills["fills"].as_array_mut().unwrap().remove(0);
        }

        async fn apply_partial_correction(&mut self, node: &LiveNode) {
            {
                let mut state = self.state.lock();
                let order = &mut state.order["order"];
                order["last_fill_time"] = "2024-01-15T10:30:00Z".into();
                order["edit_history"] =
                    json!([{"replace_accept_timestamp":"2024-01-15T10:20:00Z"}]);
                order["order_configuration"]["limit_limit_gtc"]["base_size"] = "0.8".into();
            }

            self.recovery.retry().await;
            process_event(node, self.rx.try_recv().unwrap());
        }

        fn add_partial_trade(&self, status: &str, amended: &str, edit_time: &str) {
            let mut state = self.state.lock();
            let order = &mut state.order["order"];
            order["status"] = status.into();
            order["filled_size"] = "0.6".into();
            order["edit_history"] = json!([{"replace_accept_timestamp": edit_time}]);
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = amended.into();
            order["last_fill_time"] = "2024-01-15T10:31:00Z".into();
            let mut fill = state.fills["fills"][0].clone();
            fill["trade_id"] = "trade-middle".into();
            fill["size"] = "0.2".into();
            fill["commission"] = "0.02".into();
            fill["trade_time"] = "2024-01-15T10:31:00Z".into();
            state.fills["fills"].as_array_mut().unwrap().push(fill);
        }

        fn add_canceled_order(&self) {
            let mut state = self.state.lock();
            let mut order = state.order.clone();
            order["order"]["order_id"] = "venue-2".into();
            order["order"]["client_order_id"] = "client-2".into();
            order["order"]["status"] = "CANCELLED".into();
            order["order"]["filled_size"] = "0.4".into();
            order["order"]["average_filled_price"] = "100.00".into();
            state.orders.insert("venue-2".into(), order);
            let fills = state.fills["fills"].as_array_mut().unwrap();
            let mut fill = fills.last().unwrap().clone();
            fill["order_id"] = "venue-2".into();
            fill["trade_id"] = "trade-gamma".into();
            fills.push(fill);
        }

        fn attach(&mut self, node: &LiveNode) {
            let core = ExecutionClientCore::new(
                TraderId::from("TRADER-001"),
                ClientId::from("COINBASE-TEST"),
                *COINBASE_VENUE,
                OmsType::Netting,
                AccountId::from("COINBASE-001"),
                AccountType::Cash,
                None,
                node.kernel().cache.clone(),
            );

            let config = CoinbaseExecutionClientConfig {
                api_key: Some("test-key".into()),
                api_secret: Some("test-secret".into()),
                ..Default::default()
            };

            let mut client = CoinbaseExecutionClient::new(core, config).unwrap();
            client.emitter = self.recovery.emitter.clone();
            client.lifecycle = Arc::clone(&self.recovery.lifecycle);
            client.http_client = self.recovery.http_client.clone();
            client.instruments_cache = Arc::clone(&self.recovery.instruments);
            client.fills_observed = Arc::clone(&self.recovery.observed);
            client.fills_pending = Arc::clone(&self.recovery.pending);
            client.fills_published = Arc::clone(&self.recovery.published);
            client.ts_closed = Arc::clone(&self.recovery.ts_closed);
            client.order_contexts = Arc::clone(&self.recovery.order_contexts);
            client.external_order_contexts = Arc::clone(&self.recovery.external_order_contexts);
            client.fills_start = Some(self.recovery.start);
            client.subscribe_order_events();
            self.client = Some(client);
        }

        async fn receive(&self, carrier: UserOrderUpdate) {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let (tx_received, mut received) = tokio::sync::mpsc::unbounded_channel();
            tx.send(NautilusWsMessage::UserOrder(Box::new(carrier)))
                .unwrap();
            drop(tx);
            self.recovery
                .receive(self.recovery.order_stream(rx, tx_received))
                .await;

            while let Some(NautilusWsMessage::UserOrder(carrier)) = received.recv().await {
                self.recovery.handle_update(*carrier).await;
            }
        }

        async fn reconcile_startup(&self, node: &LiveNode) {
            let account_id = AccountId::from("COINBASE-001");
            let id = Some(VenueOrderId::from(
                self.state.lock().order["order"]["order_id"]
                    .as_str()
                    .unwrap(),
            ));
            let client = &self.recovery.http_client;
            let report = client
                .request_order_status_report(account_id, None, id)
                .await
                .unwrap();
            let fills = client
                .request_fill_reports(account_id, None, id, None, None, None)
                .await
                .unwrap();
            node.kernel()
                .exec_engine
                .borrow_mut()
                .reconcile_order_with_fills(&report, &fills);
        }

        fn apply(&mut self, node: &LiveNode) {
            while let Ok(event) = self.rx.try_recv() {
                process_event(node, event);
            }
        }

        fn reports(&mut self) -> Vec<ExecutionReport> {
            let mut reports = Vec::new();

            while let Ok(event) = self.rx.try_recv() {
                let ExecutionEvent::Report(report) = event else {
                    panic!("expected execution report, was {event:?}");
                };

                reports.push(report);
            }

            reports
        }

        fn bundle(&mut self) -> (OrderStatusReport, Vec<FillReport>) {
            let mut order = None;
            let mut fills = Vec::new();

            for report in self.reports() {
                match report {
                    ExecutionReport::Order(report) => order = Some(*report),
                    ExecutionReport::Fill(fill) => fills.push(*fill),
                    other => panic!("unexpected recovery report: {other:?}"),
                }
            }

            (order.expect("final order report emitted"), fills)
        }

        fn assert_recovered_trades(&mut self) {
            let trades: Vec<_> = self
                .reports()
                .into_iter()
                .filter_map(|report| match report {
                    ExecutionReport::Fill(fill) => Some(fill.trade_id),
                    _ => None,
                })
                .collect();

            assert_eq!(
                trades,
                [TradeId::from("trade-alpha"), TradeId::from("trade-beta")]
            );
        }
    }

    impl RecoveryResponses {
        fn response(
            &mut self,
            uri: &axum::http::Uri,
        ) -> (axum::http::StatusCode, serde_json::Value) {
            self.requests.push(uri.to_string());
            let value = if uri.path().ends_with("/fills") {
                return self.response_fills(uri);
            } else if uri.path().ends_with("/orders/historical/batch") && !self.fail_history {
                self.response_orders()
            } else if self.fail_history || self.fail_order {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::Value::Null,
                );
            } else {
                if let Some(action) = self.on_order.take() {
                    action();
                }

                let order_id = uri.path().rsplit('/').next().unwrap();
                self.orders.get(order_id).unwrap_or(&self.order).clone()
            };

            let status = if uri.path() == CREATE_ORDER {
                self.submit_status
            } else {
                StatusCode::OK
            };

            (status, value)
        }

        fn response_fills(
            &mut self,
            uri: &axum::http::Uri,
        ) -> (axum::http::StatusCode, serde_json::Value) {
            if self.fail_fills {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::Value::Null,
                );
            }

            let params: AHashMap<_, _> =
                url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()).collect();

            if let Some(order_id) = params.get("order_ids") {
                let mut fills = self.fills_targeted.as_ref().unwrap_or(&self.fills).clone();
                fills["fills"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|fill| fill["order_id"] == order_id.as_ref());

                return (StatusCode::OK, fills);
            }

            if let Some(action) = self.on_discovery.take() {
                action();
            }

            let cursor = params.get("cursor").map_or("", |value| value.as_ref());
            if let Some(response) = self.fills_discovery_pages.get(cursor) {
                return response.clone();
            }

            let mut fills = self.fills.clone();
            let page_size = params
                .get("limit")
                .map_or(100, |value| value.parse().unwrap());
            Self::paginate_discovery_fills(&mut fills, cursor, page_size);
            (StatusCode::OK, fills)
        }

        fn paginate_discovery_fills(fills: &mut Value, cursor: &str, page_size: usize) {
            if fills["cursor"] != "" {
                return;
            }

            let start = cursor
                .strip_prefix("page+")
                .map_or(0, |index| index.parse().unwrap());

            let Some(rows) = fills["fills"].as_array_mut() else {
                return;
            };

            if start == 0 && rows.len() < page_size {
                return;
            }

            let end = (start + page_size).min(rows.len());
            let page: Vec<_> = rows.drain(start..end).collect();
            if page.len() == page_size {
                fills["cursor"] = format!("page+{end}").into();
            }

            fills["fills"] = Value::Array(page);
        }

        fn response_orders(&self) -> serde_json::Value {
            let orders: Vec<_> = if self.discover_orders {
                std::iter::once(self.order["order"].clone())
                    .chain(self.orders.values().map(|order| order["order"].clone()))
                    .collect()
            } else {
                Vec::new()
            };

            serde_json::json!({"orders": orders, "has_next": false, "cursor": ""})
        }
    }

    impl Drop for RecoverySpec {
        fn drop(&mut self) {
            if let Some(client) = &mut self.client
                && let Some(handler) = client.order_event_handler.take()
            {
                msgbus::unsubscribe_order_events("events.order.*".into(), &handler);
            }

            self.server.abort();
        }
    }

    #[tokio::test]
    async fn test_user_fill_update_preserves_distinct_rest_trades() {
        let mut spec = RecoverySpec::new().await;
        let update = make_user_order_update("1.0", "0", "112.00", "0.10", CbStatus::Filled);

        spec.recovery.handle_update(make_carrier(update)).await;
        let (report, fills) = spec.bundle();
        let rest = spec
            .recovery
            .http_client
            .request_fill_reports(
                report.account_id,
                None,
                Some(report.venue_order_id),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let mut expected = prepare_order_fills(&report, rest).unwrap();
        for (expected, actual) in expected.iter_mut().zip(&fills) {
            expected.report_id = actual.report_id;
            expected.ts_init = actual.ts_init;
        }

        assert_eq!(fills, expected);
        assert_eq!(report.quantity, Quantity::from("1.00000000"));
        assert_eq!(report.filled_qty, Quantity::from("1.00000000"));
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(fills.len(), 2);
        assert_eq!(fills[0].trade_id.as_str(), "trade-alpha");
        assert_eq!(fills[0].last_qty, Quantity::from("0.40000000"));
        assert_eq!(fills[0].last_px, Price::from("100.00"));
        assert_eq!(fills[0].commission.to_string(), "0.04 USD");
        assert_eq!(fills[1].trade_id.as_str(), "trade-beta");
        assert_eq!(fills[1].last_qty, Quantity::from("0.60000000"));
        assert_eq!(fills[1].last_px, Price::from("120.00"));
        assert_eq!(fills[1].commission.to_string(), "0.06 USD");
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[rstest]
    #[case::missing_fill(false)]
    #[case::request_failure(true)]
    #[tokio::test]
    async fn test_terminal_fill_retries_without_another_user_update(#[case] request_failure: bool) {
        let mut spec = RecoverySpec::new().await;
        spec.recovery
            .order_contexts
            .lock()
            .insert("client-1".into(), make_limit_context());
        let complete = spec.state.lock().fills.clone();
        {
            let mut state = spec.state.lock();
            state.fail_fills = request_failure;
            state.fills["fills"].as_array_mut().unwrap().pop();
        }

        let update = make_user_order_update("1.0", "0", "112.00", "0.10", CbStatus::Filled);
        spec.recovery.handle_update(make_carrier(update)).await;

        assert!(spec.rx.try_recv().is_err());
        assert_eq!(spec.recovery.pending.lock().len(), 1);
        assert_eq!(spec.recovery.order_contexts.lock().len(), 1);

        {
            let mut state = spec.state.lock();
            state.fail_fills = false;
            state.fills = complete;
        }

        spec.recovery.retry().await;
        let (report, fills) = spec.bundle();

        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(fills.len(), 2);
        assert!(spec.recovery.pending.lock().is_empty());
        assert!(spec.recovery.order_contexts.lock().is_empty());
    }

    #[rstest]
    #[case::discovery(true)]
    #[case::per_order(false)]
    #[tokio::test]
    async fn test_fill_recovery_retries_after_repeated_cursor(#[case] discovery: bool) {
        const ORDERS: &str = "/api/v3/brokerage/orders/historical/batch";
        const ORDER: &str = "/api/v3/brokerage/orders/historical/venue-1";
        const FILLS: &str = "/api/v3/brokerage/orders/historical/fills?order_ids=venue-1";

        let mut spec = RecoverySpec::new().await;
        let complete = spec.state.lock().fills.clone();
        let mut repeated = complete.clone();
        repeated["cursor"] = "next".into();

        if discovery {
            spec.state.lock().fills = repeated;
        } else {
            spec.state.lock().fills_targeted = Some(repeated);
        }

        let update = make_user_order_update("1.0", "0", "112.00", "0.10", CbStatus::Filled);
        tokio::time::timeout(
            Duration::from_secs(5),
            spec.recovery.handle_update(make_carrier(update)),
        )
        .await
        .expect("fill recovery pagination terminates");

        assert!(spec.reports().is_empty());
        assert_eq!(spec.recovery.pending.lock().len(), 1);

        {
            let mut state = spec.state.lock();

            let expected = if discovery {
                vec![
                    DISCOVERY_FILLS.to_owned(),
                    format!("{DISCOVERY_FILLS}&cursor=next"),
                ]
            } else {
                vec![
                    DISCOVERY_FILLS.to_owned(),
                    ORDERS.to_owned(),
                    ORDER.to_owned(),
                    FILLS.to_owned(),
                    format!("{FILLS}&cursor=next"),
                ]
            };

            assert_eq!(state.requests, expected);
            state.requests.clear();
            state.fills = complete;
            state.fills_targeted = None;
        }

        spec.recovery.retry().await;
        let (report, fills) = spec.bundle();

        assert_eq!(report.venue_order_id, VenueOrderId::from("venue-1"));
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.filled_qty, Quantity::from("1.00000000"));
        let trade_ids: Vec<_> = fills.iter().map(|fill| fill.trade_id.as_str()).collect();
        assert_eq!(trade_ids, ["trade-alpha", "trade-beta"]);
        assert!(spec.recovery.pending.lock().is_empty());
        assert_eq!(
            spec.state.lock().requests,
            [DISCOVERY_FILLS, ORDERS, ORDER, FILLS]
        );
    }

    #[tokio::test]
    async fn test_reconnect_discovers_closed_order_and_fetches_full_history() {
        let mut spec = RecoverySpec::new().await;
        let all = spec.state.lock().fills.clone();
        // Discovery sees only the later fill; the targeted request must recover the earlier partial too
        spec.state.lock().fills["fills"]
            .as_array_mut()
            .unwrap()
            .pop();
        spec.recovery.discover().await.unwrap();
        spec.state.lock().fills = all;
        spec.recovery.retry().await;
        let (report, fills) = spec.bundle();
        let requests = &spec.state.lock().requests;
        let discovery = url::Url::parse(&format!("http://localhost{}", requests[0])).unwrap();
        let target =
            url::Url::parse(&format!("http://localhost{}", requests.last().unwrap())).unwrap();

        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(fills.len(), 2);
        assert!(
            discovery
                .query_pairs()
                .any(|(key, value)| key == "start_sequence_timestamp"
                    && value == "2024-01-01T00:00:00+00:00")
        );
        assert!(
            target
                .query_pairs()
                .any(|(key, value)| key == "order_ids" && value == "venue-1")
        );
        assert!(
            !target
                .query_pairs()
                .any(|(key, _)| key == "start_sequence_timestamp")
        );
    }

    #[tokio::test]
    async fn test_snapshot_and_replay_keep_rest_identity() {
        let mut spec = RecoverySpec::new().await;
        let update = make_user_order_update("1.0", "0", "112.00", "0.10", CbStatus::Filled);
        spec.recovery
            .handle_update(make_carrier_with_kind(update.clone(), true))
            .await;
        let (_, first) = spec.bundle();
        spec.recovery.handle_update(make_carrier(update)).await;
        let (_, replay) = spec.bundle();

        assert_eq!(first.len(), replay.len());

        for (first, mut replay) in first.iter().zip(replay) {
            replay.report_id = first.report_id;
            replay.ts_init = first.ts_init;
            assert_eq!(*first, replay);
        }

        assert_eq!(
            first
                .iter()
                .map(|fill| fill.trade_id.as_str())
                .collect::<Vec<_>>(),
            vec!["trade-alpha", "trade-beta"]
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_prepare_user_order_report_requires_snapshot_context(#[case] snapshot: bool) {
        let update = make_user_order_update("0", "1.0", "0", "0", CbStatus::Open);
        let carrier = make_carrier_with_kind(update, snapshot);
        let mut context = make_limit_context();
        context.post_only = true;
        context.submitted_product_id = Some(Ustr::from("BTC-USDC"));

        let report = prepare_user_order_report(carrier.clone(), Some(context)).unwrap();
        let unknown = prepare_user_order_report(carrier, None);

        assert_eq!(report.price, Some(Price::from("100.00")));
        assert_eq!(
            report.instrument_id,
            InstrumentId::from("BTC-USDC.COINBASE")
        );
        assert_eq!(report.quantity, Quantity::from("1.00000000"));
        assert!(report.post_only);
        assert!(unknown.is_none());
    }

    #[rstest]
    #[case(CbType::Limit, false)]
    #[case(CbType::StopLimit, false)]
    #[case(CbType::Market, true)]
    fn test_prepare_user_order_report_preserves_safety_gate(
        #[case] order_type: CbType,
        #[case] safe: bool,
    ) {
        let mut update = make_user_order_update("0", "1.0", "0", "0", CbStatus::Open);
        update.order_type = order_type;
        let report = prepare_user_order_report(make_carrier(update), None);
        assert_eq!(report.is_some(), safe);
    }

    #[rstest]
    #[case::startup_first(true)]
    #[case::live_first(false)]
    #[tokio::test]
    async fn test_startup_and_reconnect_overlap_apply_each_fill_once(#[case] startup_first: bool) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let kernel = node.kernel();
        let account_id = AccountId::from("COINBASE-001");
        let client_id = ClientId::from("COINBASE-TEST");

        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            client_id,
            *COINBASE_VENUE,
            OmsType::Netting,
            account_id,
            AccountType::Cash,
            None,
            kernel.cache.clone(),
        );

        let config = CoinbaseExecutionClientConfig {
            api_key: Some("test-key".into()),
            api_secret: Some("test-secret".into()),
            ..Default::default()
        };

        let mut client = CoinbaseExecutionClient::new(core, config).unwrap();
        client.instruments_cache = Arc::clone(&spec.recovery.instruments);
        kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager = ExecutionManager::new(
            kernel.clock.clone(),
            kernel.cache.clone(),
            ExecutionManagerConfig::default(),
        )
        .unwrap();
        let full_order = spec.state.lock().order.clone();
        let full_fills = spec.state.lock().fills.clone();
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "OPEN".into();
            state.order["order"]["filled_size"] = "0.4".into();
            state.order["order"]["average_filled_price"] = "100.00".into();
            state.fills["fills"].as_array_mut().unwrap().remove(0);
        }

        let report = spec
            .recovery
            .http_client
            .request_order_status_report(account_id, None, Some(VenueOrderId::from("venue-1")))
            .await
            .unwrap();
        let fills = spec
            .recovery
            .http_client
            .request_fill_reports(
                account_id,
                None,
                Some(report.venue_order_id),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let mut mass = ExecutionMassStatus::new(
            client_id,
            account_id,
            *COINBASE_VENUE,
            UnixNanos::default(),
            None,
        );
        mass.add_order_reports(vec![report.clone()]);
        mass.add_fill_reports(fills.clone());
        if startup_first {
            manager.reconcile_execution_mass_status(&mass, &kernel.exec_engine);
        }

        let update = make_user_order_update("0.4", "0.6", "100.00", "0.04", CbStatus::Open);
        spec.recovery.handle_update(make_carrier(update)).await;
        let live_reports = spec.reports();
        apply_recovery_reports(&node, &live_reports);

        if !startup_first {
            manager.reconcile_execution_mass_status(&mass, &kernel.exec_engine);
        }

        {
            let mut state = spec.state.lock();
            state.order = full_order;
            state.fills = full_fills;
        }

        spec.recovery.retry().await;
        let reports = spec.reports();
        apply_recovery_reports(&node, &reports);
        let event_count = kernel
            .cache
            .borrow()
            .order(&ClientOrderId::from("client-1"))
            .unwrap()
            .event_count();
        apply_recovery_reports(&node, &reports);

        let cache = kernel.cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        let positions = cache.positions_refs(None, None, None, None, None);
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty(), Quantity::from("1.00000000"));
        assert_eq!(order.event_count(), event_count);
        assert_eq!(
            order
                .trade_ids()
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>(),
            vec!["trade-alpha", "trade-beta"]
        );
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.00000000"));
        assert_eq!(positions[0].avg_px_open, rust_decimal_macros::dec!(112));
        assert_eq!(positions[0].commissions(), vec![Money::from("0.10 USD")]);
        assert_eq!(positions[0].event_count(), 2);
    }

    #[rstest]
    fn test_prepare_user_order_report_retains_trigger_metadata() {
        let mut update = make_user_order_update("0", "1", "0", "0", CbStatus::Open);
        update.order_type = CbType::StopLimit;

        let context = OrderContext {
            price: Some(Price::from("100.50")),
            trigger_price: Some(Price::from("99.00")),
            trigger_type: Some(TriggerType::LastPrice),
            expire_time: Some(UnixNanos::from(1)),
            post_only: true,
            submitted_product_id: Some(Ustr::from("BTC-USDC")),
        };

        let report = prepare_user_order_report(make_carrier(update), Some(context)).unwrap();
        assert_eq!(report.price, Some(Price::from("100.50")));
        assert_eq!(report.trigger_price, Some(Price::from("99.00")));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
        assert_eq!(
            report.instrument_id,
            InstrumentId::from("BTC-USDC.COINBASE")
        );
        assert!(report.post_only);
    }

    #[rstest]
    #[case::partial_cancel("0.4", CbStatus::Cancelled, "CANCELLED")]
    #[case::empty_cancel("0", CbStatus::Cancelled, "CANCELLED")]
    #[case::empty_expire("0", CbStatus::Expired, "EXPIRED")]
    #[tokio::test]
    async fn test_terminal_recovery_retains_original_qty(
        #[case] cumulative: &str,
        #[case] status: CbStatus,
        #[case] rest_status: &str,
    ) {
        let mut spec = RecoverySpec::new().await;
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = rest_status.into();
            state.order["order"]["filled_size"] = cumulative.into();
            let fills = state.fills["fills"].as_array_mut().unwrap();
            if cumulative == "0" {
                fills.clear();
            } else {
                fills.remove(0);
            }
        }

        let update = make_user_order_update(cumulative, "0", "100", "0.04", status);
        spec.recovery.handle_update(make_carrier(update)).await;
        let (report, fills) = spec.bundle();
        assert_eq!(report.quantity, Quantity::from("1.00000000"));
        assert_eq!(
            report.filled_qty.as_decimal(),
            cumulative.parse::<Decimal>().unwrap()
        );
        assert_eq!(fills.len(), usize::from(cumulative != "0"));
    }

    #[tokio::test]
    async fn test_recovery_uses_rest_alias_and_fee_currency_after_context_removal() {
        let mut spec = RecoverySpec::new().await;

        spec.cache_usdc_instrument();

        {
            let mut state = spec.state.lock();
            state.order["order"]["product_id"] = "BTC-USDC".into();
            for fill in state.fills["fills"].as_array_mut().unwrap() {
                fill["product_id"] = "BTC-USDC".into();
            }
        }

        let update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled);
        spec.recovery
            .handle_update(make_carrier(update.clone()))
            .await;
        let (first_order, first_fills) = spec.bundle();
        spec.recovery.handle_update(make_carrier(update)).await;
        let (replay_order, replay_fills) = spec.bundle();

        assert_eq!(
            first_order.instrument_id,
            InstrumentId::from("BTC-USDC.COINBASE")
        );
        assert_eq!(replay_order.instrument_id, first_order.instrument_id);
        assert_eq!(first_fills.len(), 2);
        assert_eq!(replay_fills.len(), 2);

        for (first, replay) in first_fills.iter().zip(&replay_fills) {
            assert_eq!(first.instrument_id, first_order.instrument_id);
            assert_eq!(replay.instrument_id, first.instrument_id);
            assert_eq!(first.commission.currency, Currency::USDC());
            assert_eq!(replay.commission, first.commission);
            assert_eq!(replay.trade_id, first.trade_id);
        }
    }

    #[tokio::test]
    async fn test_recovery_deduplicates_rest_rows_before_coverage() {
        let mut spec = RecoverySpec::new().await;
        {
            let mut state = spec.state.lock();
            let duplicate = state.fills["fills"][1].clone();
            state.fills["fills"].as_array_mut().unwrap().push(duplicate);
        }

        let update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled);
        spec.recovery.handle_update(make_carrier(update)).await;
        let (_, fills) = spec.bundle();
        assert_eq!(fills.len(), 2);
        assert_eq!(
            fills
                .iter()
                .map(|fill| fill.last_qty.as_decimal())
                .sum::<Decimal>(),
            rust_decimal_macros::dec!(1)
        );
    }

    #[tokio::test]
    async fn test_discovery_does_not_hide_an_unparsable_fill() {
        let mut spec = RecoverySpec::new().await;
        spec.state.lock().fills["fills"][0]["size"] = "invalid".into();
        spec.recovery.retry().await;
        assert_eq!(spec.recovery.pending.lock().len(), 1);
        assert!(spec.rx.try_recv().is_err());

        spec.state.lock().fills["fills"][0]["size"] = "0.6".into();
        spec.recovery.retry().await;
        let (_, fills) = spec.bundle();
        assert_eq!(fills.len(), 2);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn test_pending_terminal_is_not_replaced_by_stale_update() {
        let spec = RecoverySpec::new().await;
        let terminal = make_carrier(make_user_order_update(
            "1",
            "0",
            "112",
            "0.10",
            CbStatus::Filled,
        ));
        let stale = make_carrier(make_user_order_update(
            "0.4",
            "0.6",
            "100",
            "0.04",
            CbStatus::Open,
        ));
        spec.recovery.queue(*terminal.report.clone());
        spec.recovery.queue(*stale.report);
        let pending = spec.recovery.pending.lock();
        assert_eq!(pending[&VenueOrderId::from("venue-1")], *terminal.report);
    }

    #[tokio::test]
    async fn test_recovery_timer_publishes_pending_terminal_without_user_message() {
        let mut spec = RecoverySpec::new().await;
        let carrier = make_carrier(make_user_order_update(
            "1",
            "0",
            "112",
            "0.10",
            CbStatus::Filled,
        ));
        spec.recovery.queue(*carrier.report);
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let reports = {
            let run = spec.recovery.clone().run(
                rx,
                Duration::from_millis(1),
                get_atomic_clock_realtime(),
                false,
            );
            tokio::pin!(run);

            let collect = async {
                let mut reports = Vec::new();

                loop {
                    let ExecutionEvent::Report(report) = spec.rx.recv().await.unwrap() else {
                        panic!("expected execution report");
                    };

                    let complete = matches!(&report, ExecutionReport::Fill(fill) if fill.trade_id.as_str() == "trade-beta");
                    reports.push(report);
                    if complete {
                        return reports;
                    }
                }
            };

            tokio::select! {
                () = &mut run => panic!("recovery loop stopped while the input channel is open"),
                result = tokio::time::timeout(Duration::from_secs(2), collect) => result.unwrap(),
            }
        };

        assert_eq!(reports.len(), 3);

        let trade_ids: Vec<_> = reports
            .iter()
            .filter_map(|report| match report {
                ExecutionReport::Fill(fill) => Some(fill.trade_id.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(trade_ids, vec!["trade-alpha", "trade-beta"]);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn test_recovery_preserves_new_target_queued_during_request() {
        let mut spec = RecoverySpec::new().await;
        let full_order = spec.state.lock().order.clone();
        let full_fills = spec.state.lock().fills.clone();
        let partial = make_carrier(make_user_order_update(
            "0.4",
            "0.6",
            "100",
            "0.04",
            CbStatus::Open,
        ));
        let terminal = make_carrier(make_user_order_update(
            "1",
            "0",
            "112",
            "0.10",
            CbStatus::Filled,
        ));
        spec.recovery.queue(*partial.report);
        let pending = Arc::clone(&spec.recovery.pending);
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "OPEN".into();
            state.order["order"]["filled_size"] = "0.4".into();
            state.fills["fills"].as_array_mut().unwrap().remove(0);
            state.on_order = Some(Box::new(move || {
                pending
                    .lock()
                    .insert(terminal.report.venue_order_id, *terminal.report);
            }));
        }

        let error = spec.recovery.recover(&AHashMap::new()).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "recovery target changed while reading REST"
        );
        assert!(spec.rx.try_recv().is_err());
        assert_eq!(
            spec.recovery.pending.lock()[&VenueOrderId::from("venue-1")].filled_qty,
            Quantity::from("1.00000000")
        );

        {
            let mut state = spec.state.lock();
            state.order = full_order;
            state.fills = full_fills;
        }

        spec.recovery.retry().await;
        let (terminal, fills) = spec.bundle();
        assert_eq!(terminal.order_status, OrderStatus::Filled);
        assert_eq!(fills.len(), 2);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn test_recovery_retains_pending_on_closed_event_receiver() {
        let mut spec = RecoverySpec::new().await;
        spec.rx.close();
        let carrier = make_carrier(make_user_order_update(
            "1",
            "0",
            "112",
            "0.10",
            CbStatus::Filled,
        ));
        spec.recovery.handle_update(carrier).await;
        assert_eq!(spec.recovery.pending.lock().len(), 1);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        spec.recovery.emitter.set_sender(tx);
        spec.rx = rx;
        spec.recovery.retry().await;
        let (terminal, fills) = spec.bundle();
        assert_eq!(terminal.order_status, OrderStatus::Filled);
        assert_eq!(fills.len(), 2);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn test_server_time_uses_venue_timestamp_and_rejects_missing_field() {
        let spec = RecoverySpec::new().await;
        spec.state.lock().order["iso"] = "2024-01-02T03:04:05.123Z".into();
        let time = spec
            .recovery
            .http_client
            .request_server_time()
            .await
            .unwrap();
        assert_eq!(
            time,
            crate::http::parse::parse_rfc3339_timestamp("2024-01-02T03:04:05.123Z").unwrap()
        );

        spec.state.lock().order["iso"] = serde_json::Value::Null;
        let error = spec
            .recovery
            .http_client
            .request_server_time()
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "server time response is missing iso");
    }

    #[rstest]
    #[case::older_partial("1", CbStatus::Filled)]
    #[case::active_before_cancel("0.4", CbStatus::Cancelled)]
    #[tokio::test]
    async fn test_recovery_waits_for_rest_to_reach_user_state(
        #[case] expected_qty: &str,
        #[case] status: CbStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "OPEN".into();
            state.order["order"]["filled_size"] = "0.4".into();
            state.fills["fills"].as_array_mut().unwrap().remove(0);
        }

        let carrier = make_carrier(make_user_order_update(
            expected_qty,
            "0",
            "112",
            "0.10",
            status,
        ));
        spec.recovery.queue(*carrier.report);
        let error = spec.recovery.recover(&AHashMap::new()).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "REST order state has not reached the user-channel update"
        );
        assert_eq!(spec.recovery.pending.lock().len(), 1);
        assert!(spec.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_query_order_uses_ordered_rest_recovery() {
        let mut spec = RecoverySpec::new().await;
        let cache = Rc::new(RefCell::new(Cache::default()));

        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            ClientId::from("COINBASE-TEST"),
            *COINBASE_VENUE,
            OmsType::Netting,
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
            cache,
        );

        let config = CoinbaseExecutionClientConfig {
            api_key: Some("test-key".into()),
            api_secret: Some("test-secret".into()),
            ..Default::default()
        };

        let mut client = CoinbaseExecutionClient::new(core, config).unwrap();
        client.http_client = spec.recovery.http_client.clone();
        client.emitter = spec.recovery.emitter.clone();
        client.instruments_cache = Arc::clone(&spec.recovery.instruments);

        let command = QueryOrder::new(
            TraderId::from("TRADER-001"),
            None,
            StrategyId::from("S-001"),
            InstrumentId::from("BTC-USD.COINBASE"),
            ClientOrderId::from("client-1"),
            Some(VenueOrderId::from("venue-1")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );
        client.query_order(command).unwrap();
        tokio::time::timeout(Duration::from_secs(2), client.await_pending_tasks())
            .await
            .unwrap()
            .unwrap();
        let (report, fills) = spec.bundle();

        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(
            fills
                .iter()
                .map(|fill| fill.trade_id.as_str())
                .collect::<Vec<_>>(),
            vec!["trade-alpha", "trade-beta"]
        );
        client.await_pending_tasks().await.unwrap();
    }

    #[rstest]
    #[case::visible(false)]
    #[case::delayed_closing_fill(true)]
    #[tokio::test]
    async fn test_recovery_orders_interleaved_fills_across_orders(#[case] delayed: bool) {
        let mut spec = RecoverySpec::new().await;
        {
            let mut state = spec.state.lock();
            let mut closing = state.order.clone();
            closing["order"]["order_id"] = "venue-2".into();
            closing["order"]["client_order_id"] = "client-2".into();
            closing["order"]["side"] = "SELL".into();
            closing["order"]["filled_size"] = "0.4".into();
            closing["order"]["average_filled_price"] = "110.00".into();
            closing["order"]["last_fill_time"] = "2024-01-15T10:01:00Z".into();
            closing["order"]["order_configuration"]["limit_limit_gtc"]["base_size"] = "0.4".into();
            state.orders.insert("venue-2".into(), closing);
            state.order["order"]["last_fill_time"] = "2024-01-15T10:02:00Z".into();
            state.fills["fills"][1]["trade_time"] = "2024-01-15T10:00:00Z".into();
            state.fills["fills"][0]["trade_time"] = "2024-01-15T10:02:00Z".into();
            let mut fill = state.fills["fills"][1].clone();
            fill["order_id"] = "venue-2".into();
            fill["trade_id"] = "trade-gamma".into();
            fill["side"] = "SELL".into();
            fill["price"] = "110.00".into();
            fill["commission"] = "0.08".into();
            fill["trade_time"] = "2024-01-15T10:01:00Z".into();
            state.fills["fills"].as_array_mut().unwrap().insert(0, fill);
        }

        let node = recovery_node();

        if delayed {
            let closing = spec.state.lock().fills["fills"]
                .as_array_mut()
                .unwrap()
                .remove(0);
            spec.recovery.retry().await;
            assert!(spec.rx.try_recv().is_err());
            assert_eq!(spec.recovery.pending.lock().len(), 2);
            spec.state.lock().fills["fills"]
                .as_array_mut()
                .unwrap()
                .push(closing);
        }

        spec.recovery.retry().await;
        let reports = spec.reports();

        let trades: Vec<_> = reports
            .iter()
            .filter_map(|report| match report {
                ExecutionReport::Fill(fill) => Some(fill.trade_id.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(trades, vec!["trade-alpha", "trade-gamma", "trade-beta"]);
        apply_recovery_reports(&node, &reports);
        let events_before: Vec<_> = ["client-1", "client-2"]
            .iter()
            .map(|id| {
                node.kernel()
                    .cache
                    .borrow()
                    .order(&ClientOrderId::from(*id))
                    .unwrap()
                    .event_count()
            })
            .collect();

        spec.recovery.retry().await;
        apply_recovery_reports(&node, &spec.reports());
        let cache = node.kernel().cache.borrow();
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("0.600000"));
        assert_eq!(positions[0].avg_px_open, rust_decimal_macros::dec!(120));

        for (id, events) in ["client-1", "client-2"].iter().zip(events_before) {
            let order = cache.order(&ClientOrderId::from(*id)).unwrap();
            assert_eq!(order.status(), OrderStatus::Filled);
            assert_eq!(order.event_count(), events);
            assert_eq!(
                order
                    .events()
                    .iter()
                    .filter(|event| matches!(event, OrderEventAny::FillVoided(_)))
                    .count(),
                0
            );
        }
    }

    #[rstest]
    #[case::already_published(true)]
    #[case::startup_only(false)]
    #[tokio::test]
    async fn test_stale_recovery_cannot_void_newer_fills(#[case] published: bool) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.recovery.retry().await;
        apply_recovery_reports(&node, &spec.reports());
        if !published {
            spec.recovery.published.lock().await.clear();
        }

        let before = node
            .kernel()
            .cache
            .borrow()
            .order(&ClientOrderId::from("client-1"))
            .unwrap()
            .event_count();
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "OPEN".into();
            state.order["order"]["filled_size"] = "0.4".into();
            state.order["order"]["average_filled_price"] = "100.00".into();
            state.fills["fills"].as_array_mut().unwrap().remove(0);
        }

        let partial = make_carrier(make_user_order_update(
            "0.4",
            "0.6",
            "100",
            "0.04",
            CbStatus::Open,
        ));
        spec.recovery.queue(*partial.report);
        let result = spec.recovery.recover(&AHashMap::new()).await;

        if published {
            assert_eq!(
                result.unwrap_err().to_string(),
                "REST order state precedes published recovery"
            );
            assert!(spec.rx.try_recv().is_err());
        } else {
            result.unwrap();
            apply_recovery_reports(&node, &spec.reports());
        }

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(order.filled_qty(), Quantity::from("1.000000"));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.event_count(), before);
        assert_eq!(
            order
                .events()
                .iter()
                .filter(|event| matches!(event, OrderEventAny::FillVoided(_)))
                .count(),
            0
        );
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.000000"));
        assert_eq!(positions[0].avg_px_open, rust_decimal_macros::dec!(112));
    }

    #[rstest]
    #[case::before_cutoff("2024-01-15T10:29:59Z", "2024-01-15T10:30:00Z", false)]
    #[case::at_cutoff("2024-01-15T10:30:00Z", "2024-01-15T10:30:00Z", true)]
    #[case::missing_fill_time("", "2024-01-15T10:30:00Z", false)]
    #[case::created_at_cutoff("", "2024-01-15T09:59:00Z", true)]
    #[tokio::test]
    async fn test_discovery_uses_fill_time_after_edit(
        #[case] last_fill: &str,
        #[case] cutoff: &str,
        #[case] included: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        spec.set_partial("OPEN");
        spec.recovery.start = timestamp_ns(cutoff);
        let edit = "2024-01-15T10:31:00Z";

        {
            let mut state = spec.state.lock();
            state.fills["fills"] = serde_json::json!([]);
            state.order["order"]["last_fill_time"] = last_fill.into();
            state.order["order"]["edit_history"] =
                serde_json::json!([{"replace_accept_timestamp": edit}]);
        }

        spec.recovery.discover().await.unwrap();

        let pending = spec.recovery.pending.lock();
        let report = pending.get(&VenueOrderId::from("venue-1"));
        assert_eq!(
            report.map(|r| r.ts_last),
            included.then(|| timestamp_ns(edit))
        );
    }

    #[rstest]
    #[case::closed_order(false)]
    #[case::query_pending(true)]
    #[tokio::test]
    async fn test_idle_recovery_discovers_fills_visible_after_empty_scan(
        #[case] query_pending: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let complete = spec.state.lock().fills.clone();
        let scanned = Arc::new(tokio::sync::Notify::new());
        {
            let scanned = Arc::clone(&scanned);
            let mut state = spec.state.lock();
            state.fills["fills"] = serde_json::Value::Array(Vec::new());
            state.discover_orders = false;
            state.on_discovery = Some(Box::new(move || scanned.notify_one()));
        }

        let state = Arc::clone(&spec.state);
        let pending = Arc::clone(&spec.recovery.pending);
        let target = make_carrier(make_user_order_update(
            "1",
            "0",
            "112",
            "0.10",
            CbStatus::Filled,
        ));

        let make_visible = async move {
            scanned.notified().await;
            state.lock().fills = complete;

            if query_pending {
                pending
                    .lock()
                    .insert(target.report.venue_order_id, *target.report);
            }
        };

        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let run = spec.recovery.clone().run(
            rx,
            Duration::from_millis(1),
            get_atomic_clock_realtime(),
            false,
        );

        let collect = async {
            make_visible.await;
            let mut trades = Vec::new();

            loop {
                let ExecutionEvent::Report(report) = spec.rx.recv().await.unwrap() else {
                    panic!("expected execution report");
                };

                match report {
                    ExecutionReport::Fill(fill) => {
                        trades.push(fill.trade_id);
                        if trades.len() == 2 {
                            return trades;
                        }
                    }
                    ExecutionReport::Order(_) => {}
                    other => panic!("unexpected recovery report: {other:?}"),
                }
            }
        };

        tokio::pin!(run);
        let trades = tokio::select! {
            () = &mut run => panic!("recovery loop stopped"),
            result = tokio::time::timeout(Duration::from_secs(2), collect) => result.unwrap(),
        };
        assert_eq!(
            trades.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
            vec!["trade-alpha", "trade-beta"]
        );
    }

    struct RecoveryLogCapture {
        messages: Mutex<Vec<String>>,
    }

    static RECOVERY_LOG_CAPTURE: RecoveryLogCapture = RecoveryLogCapture {
        messages: Mutex::new(Vec::new()),
    };

    impl log::Log for RecoveryLogCapture {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() == log::Level::Warn
                && metadata.target() == "nautilus_coinbase::http::client"
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                self.messages.lock().push(record.args().to_string());
            }
        }

        fn flush(&self) {}
    }

    #[rstest]
    #[case::order_id(
        "order_id",
        "BTC-USD",
        "Fill \"trade-invalid\" of order \"é\\n\" cannot be recovered: failed to parse order_id"
    )]
    #[case::unloaded_product(
        "trade_id",
        "ETH-USD",
        "Fill \"é\\n\" of order \"venue-invalid\" cannot be recovered: failed to parse trade_id"
    )]
    #[tokio::test]
    async fn test_recovery_continues_past_fill_with_invalid_id(
        #[case] field: &str,
        #[case] product_id: &str,
        #[case] warning: &str,
    ) {
        static LOG_INSTALL: std::sync::Once = std::sync::Once::new();
        LOG_INSTALL.call_once(|| {
            log::set_logger(&RECOVERY_LOG_CAPTURE).expect("test logger already installed");
            log::set_max_level(log::LevelFilter::Warn);
        });

        let mut spec = RecoverySpec::new().await;

        {
            let mut state = spec.state.lock();
            let fills = state.fills["fills"].as_array_mut().unwrap();
            let mut invalid = fills[0].clone();
            invalid["order_id"] = "venue-invalid".into();
            invalid["trade_id"] = "trade-invalid".into();
            invalid["product_id"] = product_id.into();
            invalid[field] = "é\n".into();
            fills.insert(0, invalid);
        }

        spec.recovery.retry().await;
        let (report, fills) = spec.bundle();

        let trade_ids: Vec<_> = fills.iter().map(|fill| fill.trade_id.as_str()).collect();
        let warnings = RECOVERY_LOG_CAPTURE.messages.lock().clone();
        assert_eq!(report.venue_order_id, VenueOrderId::from("venue-1"));
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(trade_ids, ["trade-alpha", "trade-beta"]);
        assert!(spec.recovery.observed.lock().is_empty());
        assert!(spec.recovery.pending.lock().is_empty());
        assert!(
            warnings.iter().any(|message| message == warning),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn test_recovery_holds_orders_while_reported_fill_has_invalid_trade_id() {
        let mut spec = RecoverySpec::new().await;
        spec.add_canceled_order();
        let complete = spec.state.lock().fills.clone();
        spec.state.lock().fills["fills"][2]["trade_id"] = "".into();

        spec.recovery.retry().await;
        let held = spec.reports();
        let mut pending: Vec<_> = spec.recovery.pending.lock().keys().copied().collect();
        spec.state.lock().fills = complete;
        spec.recovery.retry().await;
        let recovered = spec.reports();

        pending.sort();

        let trade_ids: Vec<_> = recovered
            .iter()
            .filter_map(|report| match report {
                ExecutionReport::Fill(fill) => Some(fill.trade_id.as_str()),
                _ => None,
            })
            .collect();

        assert!(held.is_empty(), "{held:?}");
        assert_eq!(
            pending,
            [VenueOrderId::from("venue-1"), VenueOrderId::from("venue-2")]
        );
        assert_eq!(trade_ids, ["trade-alpha", "trade-gamma", "trade-beta"]);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[rstest]
    #[case::whitespace(" ")]
    #[case::non_ascii("client-é")]
    #[tokio::test]
    async fn test_user_fill_with_invalid_client_order_id_recovers_as_external(
        #[case] client_order_id: &str,
    ) {
        let mut spec = RecoverySpec::new().await;
        spec.state.lock().order["order"]["client_order_id"] = client_order_id.into();
        let mut update = make_user_order_update("1.0", "0", "112.00", "0.10", CbStatus::Filled);
        update.client_order_id = client_order_id.to_string();

        spec.recovery.handle_update(make_carrier(update)).await;
        let (report, fills) = spec.bundle();

        let fill_ids: Vec<_> = fills
            .iter()
            .map(|fill| (fill.trade_id.as_str(), fill.client_order_id))
            .collect();
        assert_eq!(report.venue_order_id, VenueOrderId::from("venue-1"));
        assert_eq!(report.client_order_id, None);
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.quantity, Quantity::from("1.00000000"));
        assert_eq!(report.filled_qty, Quantity::from("1.00000000"));
        assert_eq!(fill_ids, [("trade-alpha", None), ("trade-beta", None)]);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[rstest]
    #[case::zero_total("0", false)]
    #[case::partial_total("0.4", true)]
    #[case::empty_targeted_history("0", true)]
    #[tokio::test]
    async fn test_discovered_trades_survive_stale_totals_and_later_empty_scans(
        #[case] filled_qty: &str,
        #[case] targeted: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let complete = spec.state.lock().fills.clone();
        let order = spec.state.lock().order.clone();
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "OPEN".into();
            state.order["order"]["filled_size"] = filled_qty.into();

            if targeted {
                let mut fills = complete.clone();
                fills["fills"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|fill| filled_qty == "0.4" && fill["trade_id"] == "trade-alpha");
                state.fills_targeted = Some(fills);
            }
        }

        spec.recovery.retry().await;
        assert!(spec.rx.try_recv().is_err());
        assert_eq!(
            spec.recovery.observed.lock()[&VenueOrderId::from("venue-1")].len(),
            2
        );
        spec.state.lock().fills["fills"] = serde_json::Value::Array(Vec::new());
        spec.recovery.retry().await;
        assert!(spec.rx.try_recv().is_err());
        assert_eq!(
            spec.recovery.observed.lock()[&VenueOrderId::from("venue-1")].len(),
            2
        );
        {
            let mut state = spec.state.lock();
            state.order = order;
            state.fills = complete;
            state.fills_targeted = None;
        }

        spec.recovery.retry().await;
        let (report, fills) = spec.bundle();
        assert_eq!(report.filled_qty, Quantity::from("1.00000000"));
        assert_eq!(
            fills
                .iter()
                .map(|fill| fill.trade_id.as_str())
                .collect::<Vec<_>>(),
            vec!["trade-alpha", "trade-beta"]
        );
        assert!(spec.recovery.observed.lock().is_empty());
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn test_applied_closed_orders_add_no_recovery_reads() {
        const ORDERS: &str = "/api/v3/brokerage/orders/historical/batch";

        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);

        let (order, fill) = {
            let mut state = spec.state.lock();
            let order = state.order.clone();
            let fill = state.fills["fills"][0].clone();
            state.fills["fills"] = serde_json::json!([]);
            state.order["order"]["status"] = "OPEN".into();
            state.order["order"]["filled_size"] = "0".into();
            (order, fill)
        };

        let mut replays = Vec::new();

        for index in 2..=6 {
            let order_id = format!("venue-{index}");
            let client_order_id = format!("client-{index}");
            let trade_id = format!("trade-{index}");

            {
                let mut state = spec.state.lock();
                let mut order = order.clone();
                order["order"]["order_id"] = order_id.clone().into();
                order["order"]["client_order_id"] = client_order_id.clone().into();
                state.orders.insert(order_id.clone(), order);
                let mut fill = fill.clone();
                fill["order_id"] = order_id.clone().into();
                fill["trade_id"] = trade_id.clone().into();
                fill["size"] = "1.0".into();
                state.fills["fills"].as_array_mut().unwrap().push(fill);
            }

            let mut update = make_user_order_update("1.0", "0", "112.00", "0.10", CbStatus::Filled);
            update.order_id = order_id.clone();
            update.client_order_id = client_order_id.clone();
            let carrier = make_carrier(update);
            replays.push(carrier.clone());
            spec.recovery.handle_update(carrier).await;
            spec.apply(&node);
            let update_requests = std::mem::take(&mut spec.state.lock().requests);

            spec.recovery.retry().await;
            let poll_requests = std::mem::take(&mut spec.state.lock().requests);

            assert_applied(&node, &client_order_id, "1", &[&trade_id]);
            assert_eq!(
                update_requests,
                [
                    DISCOVERY_FILLS.to_owned(),
                    ORDERS.to_owned(),
                    format!("/api/v3/brokerage/orders/historical/{order_id}"),
                    format!("/api/v3/brokerage/orders/historical/fills?order_ids={order_id}"),
                ]
            );
            assert_eq!(poll_requests, [DISCOVERY_FILLS, ORDERS]);
            assert!(spec.rx.try_recv().is_err());
        }

        let gate = Arc::new(ReadGate::default());

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "CANCELLED".into();
            state.order["order"]["average_filled_price"] = "0".into();
            state.discovery_gate = Some(Arc::clone(&gate));
        }

        let update = make_user_order_update("0", "0", "0", "0", CbStatus::Cancelled);
        let cancel = with_frame_time(&make_carrier(update), "2024-01-15T11:00:00Z");
        let ts_closed = cancel.ts_event;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let burst = async {
            gate.started.notified().await;

            for carrier in replays {
                for _ in 0..3 {
                    tx.send(NautilusWsMessage::UserOrder(Box::new(carrier.clone())))
                        .unwrap();
                }
            }

            tx.send(NautilusWsMessage::UserOrder(Box::new(cancel)))
                .unwrap();
            drop(tx);
            gate.released.notify_one();
        };

        Box::pin(run_until_closed(&spec.recovery, rx, burst)).await;

        let reports = spec.reports();

        let [ExecutionReport::Order(first), ExecutionReport::Order(last)] = reports.as_slice()
        else {
            panic!("expected only acceptance and cancellation, was {reports:?}");
        };

        assert_eq!(first.venue_order_id, VenueOrderId::from("venue-1"));
        assert_eq!(first.order_status, OrderStatus::Accepted);
        assert_eq!(last.venue_order_id, first.venue_order_id);
        assert_eq!(last.order_status, OrderStatus::Canceled);
        assert_eq!(last.filled_qty, Quantity::zero(8));
        assert_eq!(last.ts_last, ts_closed);
        assert_eq!(
            spec.state.lock().requests,
            [
                DISCOVERY_FILLS,
                ORDERS,
                DISCOVERY_FILLS,
                ORDERS,
                "/api/v3/brokerage/orders/historical/venue-1",
            ]
        );
    }

    #[tokio::test]
    async fn test_terminal_replay_after_trade_id_eviction_preserves_poll_cost() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.retry().await;
        spec.apply(&node);
        spec.state.lock().requests.clear();

        {
            let mut lifecycle = spec.recovery.lifecycle.lock();
            for index in 0..lifecycle.recovered_trades.capacity() {
                let id = VenueOrderId::new(format!("other-{index}"));
                lifecycle.recovered_trades.insert(id, AHashSet::new());
            }
        }

        spec.recovery.retry().await;
        assert_eq!(spec.state.lock().requests.len(), 2);
        assert!(spec.rx.try_recv().is_err());

        let update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled);
        let carrier = make_carrier(update);
        spec.state.lock().requests.clear();
        spec.receive(carrier.clone()).await;
        spec.assert_recovered_trades();
        assert_eq!(spec.state.lock().requests.len(), 4);

        spec.state.lock().requests.clear();
        spec.receive(carrier).await;
        assert!(spec.state.lock().requests.is_empty());
    }

    #[rstest]
    #[case::quantity("1", "100", CbStatus::Cancelled)]
    #[case::price("0.4", "112", CbStatus::Cancelled)]
    #[case::status("0.4", "100", CbStatus::Filled)]
    #[tokio::test]
    async fn test_terminal_update_recovers_changed_order_before_discovery(
        #[case] quantity: &str,
        #[case] price: &str,
        #[case] status: CbStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        let complete = spec.state.lock().fills.clone();
        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        {
            let mut state = spec.state.lock();
            state.discover_orders = false;
            state.fills["fills"] = serde_json::json!([]);
            state.fills_targeted = Some(complete);
            state.order["order"]["filled_size"] = "1".into();
            state.order["order"]["average_filled_price"] = "112".into();
        }

        let update = make_user_order_update(quantity, "0", price, "0.10", status);
        spec.receive(make_carrier(update)).await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
    }

    #[rstest]
    #[case::dropped(None)]
    #[case::partly_voided(Some("0.10000000"))]
    #[case::voided(Some("0.60000000"))]
    #[tokio::test]
    async fn test_terminal_replay_recovers_missing_fills(#[case] voided_qty: Option<&str>) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.retry().await;

        if let Some(qty) = voided_qty {
            spec.apply(&node);
            void_fill(&node, qty);
        } else {
            assert_eq!(spec.bundle().1.len(), 2);
        }

        spec.state.lock().requests.clear();
        let update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled);
        spec.receive(make_carrier(update)).await;

        spec.assert_recovered_trades();
        assert_eq!(spec.state.lock().requests.len(), 4);
    }

    #[rstest]
    #[tokio::test]
    async fn test_terminal_replay_retries_pending_close_after_overlapping_read() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_canceled_order(&spec, &node);
        spec.attach(&node);
        spec.receive(close.clone()).await;
        spec.apply(&node);

        let published = spec.recovery.published.lock().await;
        spec.state.lock().fail_order = true;
        tokio::join!(biased; spec.receive(close.clone()), async { drop(published) });
        assert!(spec.rx.try_recv().is_err());

        {
            let mut state = spec.state.lock();
            state.requests.clear();
            state.fail_order = false;
        }

        spec.receive(close).await;
        assert_eq!(spec.state.lock().requests.len(), 3);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[rstest]
    #[case::failed_order(false, false)]
    #[case::failed_scan(true, false)]
    #[case::failed_scan_during_query(true, true)]
    #[tokio::test]
    async fn test_terminal_replay_retries_failed_recovery(
        #[case] failed_scan: bool,
        #[case] query: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.retry().await;
        spec.apply(&node);
        let update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled);
        let carrier = make_carrier(update);
        let gate = Arc::new(ReadGate::default());

        if query {
            // The query has already read the trades and sees stale order history
            let client = spec.client.as_ref().unwrap();
            spec.state.lock().history_gate = Some(Arc::clone(&gate));
            client.query_order(make_query(&carrier)).unwrap();
            tokio::time::timeout(Duration::from_secs(30), gate.started.notified())
                .await
                .unwrap();
        }

        spec.add_canceled_order();

        {
            let mut state = spec.state.lock();
            state.fail_fills = failed_scan;
            state.fail_order = !failed_scan;
        }

        spec.recovery.retry().await;
        assert!(spec.rx.try_recv().is_err());

        if query {
            spec.state.lock().discover_orders = false;
            spec.state.lock().fail_fills = false;
            gate.released.notify_one();
            spec.client
                .as_ref()
                .unwrap()
                .await_pending_tasks()
                .await
                .unwrap();
            spec.assert_recovered_trades();
        }

        {
            let mut state = spec.state.lock();
            state.requests.clear();
            state.fail_fills = false;
            state.fail_order = false;
            state.discover_orders = true;
        }

        spec.receive(carrier.clone()).await;
        assert_eq!(spec.state.lock().requests.len(), 4);
        let (order, fills) = spec.bundle();

        assert_eq!(order.venue_order_id, VenueOrderId::from("venue-2"));
        assert_eq!(order.order_status, OrderStatus::Canceled);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].trade_id, TradeId::from("trade-gamma"));

        spec.state.lock().requests.clear();
        spec.receive(carrier).await;
        assert!(spec.state.lock().requests.is_empty());
    }

    #[rstest]
    #[case::not_applied(false, "CANCELLED", "CANCELLED", "0.4", true, 4)]
    #[case::applied_open(true, "OPEN", "OPEN", "0.4", true, 4)]
    #[case::applied_closed(true, "CANCELLED", "CANCELLED", "0.4", true, 2)]
    #[case::applied_closed_then_stale(true, "CANCELLED", "OPEN", "0.2", true, 2)]
    #[case::applied_closed_then_omitted(true, "CANCELLED", "CANCELLED", "0.4", false, 3)]
    #[tokio::test]
    async fn test_poll_reads_published_order_until_applied_and_closed(
        #[case] applied: bool,
        #[case] status: &str,
        #[case] scanned_status: &str,
        #[case] scanned_qty: &str,
        #[case] listed: bool,
        #[case] expected_requests: usize,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.set_partial(status);
        spec.recovery.retry().await;

        if applied {
            spec.apply(&node);
            assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);
        } else {
            assert_eq!(spec.bundle().1.len(), 1);
        }

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = scanned_status.into();
            state.order["order"]["filled_size"] = scanned_qty.into();
            state.discover_orders = listed;
            state.requests.clear();
        }

        spec.recovery.retry().await;

        assert_eq!(spec.state.lock().requests.len(), expected_requests);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[rstest]
    #[case::trade(true)]
    #[case::filled_qty(false)]
    #[tokio::test]
    async fn test_recovery_applies_late_trade_to_applied_order(#[case] discovered: bool) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        let complete = spec.state.lock().fills.clone();
        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        if discovered {
            // The trade alone must queue the order while its REST total lags
            spec.state.lock().fills = complete.clone();
            spec.recovery.retry().await;
            assert!(spec.rx.try_recv().is_err());
            assert_eq!(spec.recovery.pending.lock().len(), 1);
        }

        {
            let mut state = spec.state.lock();
            state.order["order"]["filled_size"] = "1.0".into();
            state.fills_targeted = Some(complete);
        }

        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);

        spec.state.lock().requests.clear();
        spec.recovery.retry().await;
        assert_eq!(spec.state.lock().requests.len(), 2);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[rstest]
    #[case::http(StatusCode::SERVICE_UNAVAILABLE, Value::Null)]
    #[case::proof_token(StatusCode::OK, serde_json::json!({"proof_token_required": true}))]
    #[case::malformed(StatusCode::OK, serde_json::json!({"fills": "invalid"}))]
    #[case::repeated_cursor(StatusCode::OK, serde_json::json!({"fills": [], "cursor": "page+500"}))]
    #[tokio::test]
    async fn test_discovery_recovers_late_trade_after_later_page_failure(
        #[case] status: StatusCode,
        #[case] failed_page: Value,
    ) {
        const ORDERS: &str = "/api/v3/brokerage/orders/historical/batch";
        const ORDER: &str = "/api/v3/brokerage/orders/historical/venue-1";
        const TARGETED: &str = "/api/v3/brokerage/orders/historical/fills?order_ids=venue-1";

        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        let complete = spec.state.lock().fills.clone();
        let late = complete["fills"][0].clone();
        let first = complete["fills"][1].clone();
        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        {
            let mut state = spec.state.lock();
            let mut rows = discovery_fills_outside_scope(&late, 499);
            rows.extend([first, late.clone()]);
            state.fills["fills"] = Value::Array(rows);
            state.order["order"]["filled_size"] = "1.0".into();
            state.discover_orders = false;
            state
                .fills_discovery_pages
                .insert("page+500".into(), (status, failed_page));
            state.requests.clear();
        }

        let second = format!("{DISCOVERY_FILLS}&cursor=page%2B500");
        spec.recovery.retry().await;
        assert_eq!(
            spec.state.lock().requests,
            [DISCOVERY_FILLS, second.as_str()]
        );
        assert!(spec.recovery.lifecycle.lock().ts_discovery_failed.is_some());
        assert!(spec.recovery.observed.lock().is_empty());
        assert!(spec.rx.try_recv().is_err());

        {
            let mut state = spec.state.lock();
            state.fills_discovery_pages = AHashMap::from([
                (
                    "page+500".into(),
                    (
                        StatusCode::OK,
                        serde_json::json!({"fills": [], "cursor": "next/="}),
                    ),
                ),
                (
                    "next/=".into(),
                    (
                        StatusCode::OK,
                        serde_json::json!({"fills": [late], "cursor": "end+page"}),
                    ),
                ),
                (
                    "end+page".into(),
                    (
                        StatusCode::OK,
                        serde_json::json!({"fills": [], "cursor": ""}),
                    ),
                ),
            ]);
            state.fills_targeted =
                Some(serde_json::json!({"fills": [], "proof_token_required": true}));
            state.requests.clear();
        }

        spec.recovery.retry().await;

        let third = format!("{DISCOVERY_FILLS}&cursor=next%2F%3D");
        let fourth = format!("{DISCOVERY_FILLS}&cursor=end%2Bpage");
        assert_eq!(
            spec.state.lock().requests,
            [
                DISCOVERY_FILLS,
                second.as_str(),
                third.as_str(),
                fourth.as_str(),
                ORDERS,
                ORDER,
                ORDER,
                TARGETED
            ]
        );
        let order_id = VenueOrderId::from("venue-1");
        assert_eq!(
            spec.recovery.observed.lock()[&order_id],
            AHashSet::from([TradeId::from("trade-alpha"), TradeId::from("trade-beta")])
        );
        assert_eq!(spec.recovery.pending.lock().len(), 1);
        assert!(spec.rx.try_recv().is_err());

        {
            let mut state = spec.state.lock();
            state.fills_discovery_pages.clear();
            state.fills_targeted = Some(complete);
            state.requests.clear();
        }

        spec.recovery.retry().await;
        spec.apply(&node);

        assert_eq!(
            spec.state.lock().requests,
            [
                DISCOVERY_FILLS,
                second.as_str(),
                ORDERS,
                ORDER,
                ORDER,
                TARGETED
            ]
        );
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        assert!(spec.recovery.pending.lock().is_empty());

        spec.state.lock().requests.clear();
        spec.recovery.retry().await;
        assert_eq!(
            spec.state.lock().requests,
            [DISCOVERY_FILLS, second.as_str(), ORDERS, ORDER]
        );
        assert!(spec.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_recovery_applies_order_after_missing_instrument_arrives() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node_without_instrument();
        spec.attach(&node);
        spec.recovery.retry().await;
        spec.apply(&node);
        assert!(
            node.kernel()
                .cache
                .borrow()
                .order(&ClientOrderId::from("client-1"))
                .is_none()
        );

        node.kernel()
            .cache
            .borrow_mut()
            .add_instrument(test_instrument())
            .unwrap();
        spec.recovery.retry().await;
        spec.apply(&node);

        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
    }

    #[tokio::test]
    async fn test_poll_skips_applied_order_with_different_client_order_id() {
        let mut spec = RecoverySpec::new().await;
        spec.state.lock().order["order"]["client_order_id"] = "".into();
        let node = recovery_node();
        let mut external = spec
            .recovery
            .http_client
            .request_order_status_report(
                AccountId::from("COINBASE-001"),
                None,
                Some(VenueOrderId::from("venue-1")),
            )
            .await
            .unwrap();
        external.client_order_id = Some(ClientOrderId::from("external-1"));
        external.order_status = OrderStatus::Accepted;
        external.filled_qty = Quantity::from("0.00000000");
        external.avg_px = None;
        node.kernel()
            .exec_engine
            .borrow_mut()
            .reconcile_order_status_report(&external);
        spec.attach(&node);

        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "external-1", "1", &["trade-alpha", "trade-beta"]);
        spec.state.lock().requests.clear();
        spec.recovery.retry().await;
        assert_eq!(spec.state.lock().requests.len(), 2);
    }

    #[tokio::test]
    async fn test_poll_reads_closed_order_with_inferred_fill() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        let report = spec
            .recovery
            .http_client
            .request_order_status_report(
                AccountId::from("COINBASE-001"),
                None,
                Some(VenueOrderId::from("venue-1")),
            )
            .await
            .unwrap();
        node.kernel()
            .exec_engine
            .borrow_mut()
            .reconcile_order_status_report(&report);

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
            assert_eq!(order.status(), OrderStatus::Filled);
            assert_eq!(order.trade_ids().len(), 1);
        }

        let listed = spec.state.lock().fills.clone();

        {
            let mut state = spec.state.lock();
            state.fills_targeted = Some(listed.clone());
            state.fills["fills"] = serde_json::json!([]);
        }

        for (fills, expected) in [(None, 4), (None, 2), (Some(listed), 4), (None, 4)] {
            {
                let mut state = spec.state.lock();
                state.requests.clear();
                state.fills = fills.unwrap_or_else(|| state.fills.clone());
            }

            spec.recovery.retry().await;
            spec.apply(&node);
            assert_eq!(spec.state.lock().requests.len(), expected);
        }

        {
            let mut state = spec.state.lock();
            state.requests.clear();
            state.fills["fills"] = serde_json::json!([]);
        }

        let update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled);
        spec.receive(make_carrier(update)).await;
        assert_eq!(spec.state.lock().requests.len(), 4);
    }

    #[tokio::test]
    async fn test_poll_reads_order_until_engine_closes_it() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.set_partial("OPEN");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);
        spec.state.lock().order["order"]["status"] = "CANCELLED".into();
        spec.recovery.retry().await;

        for expected in [4, 2] {
            spec.state.lock().requests.clear();
            spec.recovery.retry().await;
            assert_eq!(spec.state.lock().requests.len(), expected);
            spec.apply(&node);
        }
    }

    #[tokio::test]
    async fn test_poll_reads_order_closed_at_startup_once() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.set_partial("CANCELLED");
        spec.reconcile_startup(&node).await;
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        for expected in [4, 2, 2] {
            spec.state.lock().requests.clear();
            spec.recovery.retry().await;
            spec.apply(&node);
            assert_eq!(spec.state.lock().requests.len(), expected);
        }

        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);
    }

    #[tokio::test]
    async fn test_stale_target_holds_batch_for_order_closed_at_startup() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        let complete = spec.state.lock().fills["fills"].clone();
        spec.set_partial("CANCELLED");
        spec.reconcile_startup(&node).await;
        spec.recovery.retry().await;
        spec.apply(&node);

        {
            let mut state = spec.state.lock();
            let mut sell = state.order.clone();
            sell["order"]["order_id"] = "venue-2".into();
            sell["order"]["client_order_id"] = "client-2".into();
            sell["order"]["side"] = "SELL".into();
            state.orders.insert("venue-2".into(), sell);
            let mut fill = state.fills["fills"][0].clone();
            fill["order_id"] = "venue-2".into();
            fill["trade_id"] = "trade-gamma".into();
            fill["side"] = "SELL".into();
            fill["trade_time"] = "2024-01-15T10:32:00Z".into();
            state.fills["fills"].as_array_mut().unwrap().push(fill);
            state.order["order"]["status"] = "OPEN".into();
        }

        let update = make_user_order_update("0.4", "0.6", "100", "0.04", CbStatus::Open);
        spec.recovery.queue(*make_carrier(update).report);
        spec.recovery.retry().await;
        assert!(spec.reports().is_empty());
        assert_eq!(spec.recovery.pending.lock().len(), 2);

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "CANCELLED".into();
            state.order["order"]["filled_size"] = "1.0".into();
            state.order["order"]["average_filled_price"] = "112.00".into();
            let fills = state.fills["fills"].as_array_mut().unwrap();
            fills.insert(0, complete[0].clone());
        }

        spec.recovery.retry().await;
        let reports = spec.reports();

        let trades: Vec<_> = reports
            .iter()
            .filter_map(|report| match report {
                ExecutionReport::Fill(fill) => Some(fill.trade_id.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(trades, ["trade-alpha", "trade-beta", "trade-gamma"]);
        assert!(spec.recovery.pending.lock().is_empty());

        apply_recovery_reports(&node, &reports);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        assert_applied(&node, "client-2", "0.4", &["trade-gamma"]);
    }

    #[tokio::test]
    async fn test_poll_reads_order_after_engine_voids_fill() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        spec.recovery.retry().await;
        assert!(spec.recovery.observed.lock().is_empty());

        void_fill(&node, "0.60000000");
        spec.state.lock().requests.clear();
        spec.recovery.retry().await;
        assert_eq!(spec.state.lock().requests.len(), 4);
        assert!(spec.recovery.observed.lock().is_empty());
    }

    #[rstest]
    #[case::voided_fill(Some("0.60000000"), true)]
    #[case::partly_voided_fill(Some("0.10000000"), true)]
    #[case::partly_voided_fill_in_order_history_only(Some("0.10000000"), false)]
    #[case::new_trade(None, true)]
    #[tokio::test]
    async fn test_poll_reads_order_changed_between_skip_and_batch_check(
        #[case] voided_qty: Option<&str>,
        #[case] recorded: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);

        let complete = {
            let state = spec.state.lock();
            (state.order.clone(), state.fills.clone())
        };

        let trades = if voided_qty.is_some() {
            vec![TradeId::from("trade-alpha"), TradeId::from("trade-beta")]
        } else {
            spec.set_partial("CANCELLED");
            vec![TradeId::from("trade-alpha")]
        };

        spec.recovery.retry().await;
        spec.apply(&node);
        spec.add_canceled_order();

        if !recorded {
            let mut state = spec.state.lock();
            state.fills_targeted = Some(state.fills.clone());
            state.fills["fills"]
                .as_array_mut()
                .unwrap()
                .retain(|fill| fill["order_id"] == "venue-2");
        }

        let (skipped, _) = spec.recovery.discover().await.unwrap();
        assert_eq!(
            skipped,
            AHashMap::from([(VenueOrderId::from("venue-1"), trades.into_iter().collect())])
        );

        if let Some(voided_qty) = voided_qty {
            void_fill(&node, voided_qty);
        } else {
            let mut state = spec.state.lock();
            state.order = complete.0;
            let fill = complete.1["fills"][0].clone();
            state.fills["fills"].as_array_mut().unwrap().push(fill);
            spec.recovery
                .observed
                .lock()
                .get_mut(&VenueOrderId::from("venue-1"))
                .unwrap()
                .insert(TradeId::from("trade-beta"));
        }

        let result = spec.recovery.recover(&skipped).await;
        let expected_requests = if voided_qty.is_some() {
            result.unwrap();
            spec.apply(&node);
            assert_applied(&node, "client-2", "0.4", &["trade-gamma"]);
            4
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "REST fills have not reached discovered trades"
            );
            assert!(spec.reports().is_empty());
            6
        };

        spec.state.lock().requests.clear();
        spec.recovery.retry().await;

        {
            let state = spec.state.lock();
            assert_eq!(state.requests.len(), expected_requests);
            assert!(
                state
                    .requests
                    .iter()
                    .any(|request| request.ends_with("/venue-1"))
            );
        }

        assert!(spec.recovery.pending.lock().is_empty());
        assert!(spec.recovery.observed.lock().is_empty());

        spec.apply(&node);
        assert_applied(&node, "client-2", "0.4", &["trade-gamma"]);

        if voided_qty.is_none() {
            assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        }

        for (id, trade_ids) in [
            ("client-1", vec!["trade-alpha", "trade-beta"]),
            ("client-2", vec!["trade-gamma"]),
        ] {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&ClientOrderId::from(id)).unwrap();

            let filled: Vec<_> = order
                .events()
                .into_iter()
                .filter_map(|event| match event {
                    OrderEventAny::Filled(fill) => Some(fill.trade_id.to_string()),
                    _ => None,
                })
                .collect();

            assert_eq!(filled, trade_ids);
        }
    }

    #[tokio::test]
    async fn test_overlapping_scans_use_their_own_skipped_orders() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        let first_fills = spec.state.lock().fills.clone();
        spec.add_canceled_order();
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);
        assert_applied(&node, "client-2", "0.4", &["trade-gamma"]);

        let gate = Arc::new(ReadGate::default());

        let second = {
            let mut state = spec.state.lock();
            state.fills = first_fills;
            state.history_gate = Some(Arc::clone(&gate));
            state.orders.remove("venue-2").unwrap()
        };

        let query = async {
            gate.started.notified().await;
            let (skipped, _) = spec.recovery.discover().await.unwrap();
            spec.state.lock().orders.insert("venue-2".into(), second);
            gate.released.notify_one();
            skipped
        };

        let scan = Box::pin(async { tokio::join!(spec.recovery.discover(), query) });
        let (poll_skipped, query_skipped) = tokio::time::timeout(Duration::from_secs(30), scan)
            .await
            .expect("scan completes after the query");
        let (poll_skipped, _) = poll_skipped.unwrap();
        let first = VenueOrderId::from("venue-1");
        let second = VenueOrderId::from("venue-2");
        let first_trades = AHashSet::from([TradeId::from("trade-alpha")]);
        let second_trades = AHashSet::from([TradeId::from("trade-gamma")]);
        assert_eq!(
            query_skipped,
            AHashMap::from([(first, first_trades.clone())])
        );
        assert_eq!(
            poll_skipped,
            AHashMap::from([(first, first_trades), (second, second_trades.clone())])
        );

        spec.recovery.observed.lock().insert(second, second_trades);

        let error = spec.recovery.recover(&query_skipped).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "REST fills have not reached discovered trades"
        );
        assert_eq!(spec.recovery.observed.lock().len(), 2);

        spec.recovery.recover(&poll_skipped).await.unwrap();
        assert!(spec.recovery.observed.lock().is_empty());
        assert!(spec.reports().is_empty());
    }

    #[tokio::test]
    async fn test_recovery_forgets_skipped_trades_without_targets() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        spec.state.lock().requests.clear();

        let (skipped, _) = spec.recovery.discover().await.unwrap();
        let trades = ["trade-alpha", "trade-beta"].map(TradeId::from);
        assert_eq!(
            skipped,
            AHashMap::from([(VenueOrderId::from("venue-1"), AHashSet::from(trades))])
        );
        assert!(spec.recovery.pending.lock().is_empty());
        assert_eq!(spec.recovery.observed.lock().len(), 1);

        spec.recovery.recover(&skipped).await.unwrap();
        assert!(spec.recovery.observed.lock().is_empty());
        assert_eq!(spec.state.lock().requests.len(), 2);
        assert!(spec.reports().is_empty());
    }

    #[rstest]
    fn test_lifecycle_applied_requires_current_venue_order_id() {
        let factory = OrderEventFactory::new(
            TraderId::from("TRADER-001"),
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
        );

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .instrument_id(InstrumentId::from("BTC-USD.COINBASE"))
            .client_order_id(ClientOrderId::from("client-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("100.00"))
            .build();

        let mut lifecycle = RecoveryLifecycle::new(
            TraderId::from("TRADER-001"),
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
        );

        let accepted = factory.generate_order_accepted(
            &order,
            VenueOrderId::from("venue-1"),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );
        order.apply(accepted).unwrap();
        lifecycle.track(order.clone());

        let updated = factory.generate_order_updated(
            &order,
            VenueOrderId::from("venue-2"),
            Quantity::from("1.00000000"),
            Some(Price::from("101.00")),
            None,
            None,
            UnixNanos::from(2),
            UnixNanos::from(2),
            None,
        );
        order.apply(updated).unwrap();

        let canceled = factory.generate_order_canceled(
            &order,
            None,
            UnixNanos::from(3),
            UnixNanos::from(3),
            None,
        );
        order.apply(canceled).unwrap();
        lifecycle.track(order);

        let previous = VenueOrderId::from("venue-1");
        let current = VenueOrderId::from("venue-2");
        assert!(
            lifecycle
                .applied_trades(&current, Quantity::default())
                .is_none()
        );
        lifecycle.closed.extend([previous, current]);
        assert!(
            lifecycle
                .applied_trades(&previous, Quantity::default())
                .is_none()
        );
        assert!(
            lifecycle
                .applied_trades(&current, Quantity::default())
                .is_some()
        );
    }

    #[tokio::test]
    async fn test_scan_keeps_target_queued_for_applied_order() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);

        let update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled);
        let target = *make_carrier(update).report;
        let pending = Arc::clone(&spec.recovery.pending);

        {
            let target = target.clone();
            let mut state = spec.state.lock();
            state.requests.clear();
            state.on_discovery = Some(Box::new(move || {
                pending.lock().insert(target.venue_order_id, target);
            }));
        }

        let (skipped, _) = spec.recovery.discover().await.unwrap();
        assert!(skipped.is_empty());
        assert_eq!(
            spec.recovery.pending.lock()[&VenueOrderId::from("venue-1")],
            target
        );

        spec.recovery.recover(&skipped).await.unwrap();
        assert_eq!(spec.state.lock().requests.len(), 4);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn test_scan_updates_target_queued_for_applied_order() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        let update = make_user_order_update("0.4", "0.6", "100", "0.04", CbStatus::Open);
        let target = *make_carrier(update).report;
        assert!(!target.order_status.is_closed());
        spec.recovery.queue(target);
        spec.recovery.discover().await.unwrap();

        let pending = spec.recovery.pending.lock();
        let target = &pending[&VenueOrderId::from("venue-1")];
        assert_eq!(target.order_status, OrderStatus::Canceled);
        assert_eq!(target.filled_qty, Quantity::from("0.4"));
    }

    #[rstest]
    #[case::skipped("CANCELLED", &["trade-alpha"], true, true)]
    #[case::skipped_with_new_trade("CANCELLED", &["trade-alpha", "trade-beta"], true, false)]
    #[case::not_skipped("CANCELLED", &["trade-alpha"], false, false)]
    #[case::open("OPEN", &["trade-alpha"], false, false)]
    #[tokio::test]
    async fn test_recovery_checks_recorded_trades_without_target(
        #[case] status: &str,
        #[case] recorded: &[&str],
        #[case] skipped: bool,
        #[case] completes: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.set_partial(status);
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        {
            let mut state = spec.state.lock();
            let mut order = state.order.clone();
            order["order"]["order_id"] = "venue-2".into();
            order["order"]["client_order_id"] = "client-2".into();
            order["order"]["status"] = "FILLED".into();
            state.orders.insert("venue-2".into(), order);
            let mut fill = state.fills["fills"][0].clone();
            fill["order_id"] = "venue-2".into();
            fill["trade_id"] = "trade-gamma".into();
            state.fills["fills"].as_array_mut().unwrap().push(fill);
        }

        let mut update = make_user_order_update("0.4", "0", "100", "0.04", CbStatus::Filled);
        update.order_id = "venue-2".into();
        update.client_order_id = "client-2".into();
        spec.recovery.queue(*make_carrier(update).report);
        let recorded: AHashSet<_> = recorded.iter().map(|id| TradeId::from(*id)).collect();
        spec.recovery
            .observed
            .lock()
            .insert(VenueOrderId::from("venue-1"), recorded.clone());

        let skipped = skipped.then(|| {
            let trades = AHashSet::from([TradeId::from("trade-alpha")]);
            (VenueOrderId::from("venue-1"), trades)
        });

        let result = spec.recovery.recover(&skipped.into_iter().collect()).await;
        if completes {
            result.unwrap();
            let (report, fills) = spec.bundle();
            assert_eq!(report.venue_order_id, VenueOrderId::from("venue-2"));
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].trade_id, TradeId::from("trade-gamma"));
            assert!(spec.recovery.pending.lock().is_empty());
            assert!(spec.recovery.observed.lock().is_empty());
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "REST fills have not reached discovered trades"
            );
            assert!(spec.reports().is_empty());
            assert_eq!(spec.recovery.pending.lock().len(), 1);

            let observed = spec.recovery.observed.lock();
            assert_eq!(observed.len(), 1);
            assert_eq!(observed[&VenueOrderId::from("venue-1")], recorded);
        }
    }

    #[rstest]
    #[case::new_trade(true)]
    #[case::earlier_trade(false)]
    #[tokio::test]
    async fn test_scan_keeps_recorded_trades_when_recovery_clears_observed(#[case] listed: bool) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        let complete = spec.state.lock().fills.clone();
        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        let gate = Arc::new(ReadGate::default());
        let stale = spec.state.lock().order.clone();

        {
            let mut state = spec.state.lock();
            state.requests.clear();
            state.history_gate = Some(Arc::clone(&gate));

            if listed {
                state.fills = complete;
            } else {
                state.fills_targeted = Some(complete);
                spec.recovery
                    .observed
                    .lock()
                    .entry(VenueOrderId::from("venue-1"))
                    .or_default()
                    .insert(TradeId::from("trade-beta"));
            }
        }

        let query = async {
            gate.started.notified().await;

            spec.state.lock().order["order"]["filled_size"] = "1.0".into();
            let update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Cancelled);
            spec.recovery.queue(*make_carrier(update).report);
            spec.recovery.recover(&AHashMap::new()).await.unwrap();
            assert!(spec.recovery.observed.lock().is_empty());
            spec.state.lock().order = stale;
            gate.released.notify_one();
        };

        let scan = Box::pin(async { tokio::join!(spec.recovery.discover(), query) });
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), scan)
            .await
            .expect("scan completes after the recovery");
        result.unwrap();

        assert!(
            spec.recovery
                .pending
                .lock()
                .contains_key(&VenueOrderId::from("venue-1"))
        );
    }

    #[tokio::test]
    async fn test_scan_keeps_trade_recorded_during_order_history_request() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        let gate = Arc::new(ReadGate::default());
        spec.state.lock().history_gate = Some(Arc::clone(&gate));

        let venue_order_id = VenueOrderId::from("venue-1");
        let trade_id = TradeId::from("trade-beta");

        let record = async {
            gate.started.notified().await;
            let mut observed = spec.recovery.observed.lock();
            observed.get_mut(&venue_order_id).unwrap().insert(trade_id);
            gate.released.notify_one();
        };

        let scan = Box::pin(async { tokio::join!(spec.recovery.discover(), record) });
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), scan)
            .await
            .expect("scan completes after the trade is recorded");
        result.unwrap();

        assert!(spec.recovery.pending.lock().contains_key(&venue_order_id));
        assert!(spec.recovery.observed.lock()[&venue_order_id].contains(&trade_id));
    }

    #[rstest]
    #[tokio::test]
    async fn test_scan_does_not_look_up_order_applied_before_start_moved(
        #[values(false, true)] missing_created_time: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        if missing_created_time {
            spec.state.lock().order["order"]["created_time"] = "".into();
        }

        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.start = UnixNanos::default();
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        spec.recovery.retry().await;

        spec.recovery.start = timestamp_ns("2024-01-16T00:00:00Z");

        {
            let mut state = spec.state.lock();
            state.fills_targeted = Some(state.fills.clone());
            state.fills["fills"] = serde_json::json!([]);
            state.requests.clear();
        }

        spec.recovery.retry().await;
        assert_eq!(spec.state.lock().requests.len(), 2);

        spec.state.lock().requests.clear();
        let update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled);
        spec.receive(make_carrier(update)).await;
        spec.assert_recovered_trades();
        assert_eq!(spec.state.lock().requests.len(), 4);
    }

    #[rstest]
    #[tokio::test]
    async fn test_scan_looks_up_skipped_order_until_overlapping_query_succeeds(
        #[values(false, true)] query_fails: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        let gate = Arc::new(ReadGate::default());
        spec.state.lock().history_gate = Some(Arc::clone(&gate));

        let query = async {
            gate.started.notified().await;

            spec.add_canceled_order();

            if query_fails {
                spec.state.lock().fills_targeted =
                    Some(serde_json::json!({"fills": [], "cursor": ""}));
            }

            let (skipped, _) = spec.recovery.discover().await.unwrap();
            assert!(skipped.contains_key(&VenueOrderId::from("venue-1")));
            assert_eq!(spec.recovery.recover(&skipped).await.is_err(), query_fails);

            let mut state = spec.state.lock();
            state.discover_orders = false;
            state.requests.clear();
            gate.released.notify_one();
        };

        let scan = Box::pin(async { tokio::join!(spec.recovery.discover(), query) });
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), scan)
            .await
            .expect("scan completes after the recovery");
        result.unwrap();

        let state = spec.state.lock();
        let lookups = state
            .requests
            .iter()
            .filter(|request| request.ends_with("/venue-1"))
            .count();
        assert_eq!(lookups, usize::from(query_fails));
    }

    #[tokio::test]
    async fn test_late_fill_recovered_once_after_overlapping_query_succeeds() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);

        let complete = {
            let state = spec.state.lock();
            (state.order.clone(), state.fills["fills"][0].clone())
        };

        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        let gate = Arc::new(ReadGate::default());

        {
            let mut state = spec.state.lock();
            state.requests.clear();
            state.history_gate = Some(Arc::clone(&gate));
        }

        let query = async {
            gate.started.notified().await;
            spec.add_canceled_order();
            let (skipped, _) = spec.recovery.discover().await.unwrap();
            assert!(skipped.contains_key(&VenueOrderId::from("venue-1")));
            spec.state.lock().order = complete.0;
            spec.recovery.recover(&skipped).await.unwrap();
            spec.state.lock().discover_orders = false;
            gate.released.notify_one();
        };

        let poll = Box::pin(async { tokio::join!(spec.recovery.retry(), query) });
        tokio::time::timeout(Duration::from_secs(30), poll)
            .await
            .expect("poll completes after the query");
        let overlap_requests = std::mem::take(&mut spec.state.lock().requests);
        assert!(
            !overlap_requests
                .iter()
                .any(|request| request.ends_with("/venue-1"))
        );
        assert!(spec.recovery.observed.lock().is_empty());
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);
        assert_applied(&node, "client-2", "0.4", &["trade-gamma"]);

        spec.state.lock().fills["fills"]
            .as_array_mut()
            .unwrap()
            .push(complete.1);
        spec.recovery.retry().await;
        assert_eq!(spec.state.lock().requests[0], overlap_requests[0]);

        let reports = spec.reports();

        let late: Vec<_> = reports
            .iter()
            .filter_map(|report| match report {
                ExecutionReport::Fill(fill) if fill.trade_id.as_str() == "trade-beta" => Some(fill),
                _ => None,
            })
            .collect();

        assert_eq!(late.len(), 1);
        assert_eq!(late[0].last_qty, Quantity::from("0.60000000"));
        assert!(late[0].ts_event >= spec.recovery.start);

        apply_recovery_reports(&node, &reports);
        spec.recovery.retry().await;
        assert!(spec.reports().is_empty());
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        assert_applied(&node, "client-2", "0.4", &["trade-gamma"]);
    }

    #[tokio::test]
    async fn test_late_fill_recovered_after_failed_batch_and_later_start() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.start = UnixNanos::default();
        let complete = spec.state.lock().fills.clone();
        spec.set_partial("CANCELLED");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        {
            let mut state = spec.state.lock();
            let mut order = state.order.clone();
            order["order"]["order_id"] = "venue-2".into();
            order["order"]["client_order_id"] = "client-2".into();
            state.orders.insert("venue-2".into(), order);
        }

        let mut update = make_user_order_update("0.4", "0", "100", "0.04", CbStatus::Cancelled);
        update.order_id = "venue-2".into();
        update.client_order_id = "client-2".into();
        spec.recovery.queue(*make_carrier(update).report);
        spec.recovery.retry().await;
        assert_eq!(spec.recovery.pending.lock().len(), 1);

        spec.recovery.start = timestamp_ns("2024-01-16T00:00:00Z");

        {
            let mut state = spec.state.lock();
            state.order["order"]["filled_size"] = "1.0".into();
            state.order["order"]["average_filled_price"] = "112.00".into();
            let mut targeted = complete;
            let mut fill = targeted["fills"][1].clone();
            fill["order_id"] = "venue-2".into();
            fill["trade_id"] = "trade-gamma".into();
            targeted["fills"].as_array_mut().unwrap().push(fill);
            state.fills_targeted = Some(targeted);
            state.fills["fills"] = serde_json::json!([]);
        }

        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        assert_applied(&node, "client-2", "0.4", &["trade-gamma"]);
    }

    #[tokio::test]
    async fn test_poll_skips_applied_quote_market_order_canceled_with_fills() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        spec.set_partial("CANCELLED");

        {
            let mut state = spec.state.lock();
            state.order["order"]["order_type"] = "MARKET".into();
            state.order["order"]["time_in_force"] = "IMMEDIATE_OR_CANCEL".into();
            state.order["order"]["order_configuration"] =
                serde_json::json!({"market_market_ioc": {"quote_size": "112"}});
            state.order["order"]["size_in_quote"] = true.into();
            state.fills["fills"][0]["size_in_quote"] = true.into();
            state.fills["fills"][0]["size"] = "40".into();
        }

        let mut order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRATEGY-007"))
            .instrument_id(InstrumentId::from("BTC-USD.COINBASE"))
            .client_order_id(ClientOrderId::from("client-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("112.00"))
            .quote_quantity(true)
            .time_in_force(TimeInForce::Ioc)
            .build();

        let factory = OrderEventFactory::new(
            TraderId::from("TRADER-001"),
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
        );

        let accepted = factory.generate_order_accepted(
            &order,
            VenueOrderId::from("venue-1"),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );
        order.apply(accepted).unwrap();
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        spec.attach(&node);

        let mut update = make_user_order_update("0.4", "0", "100", "0.04", CbStatus::Cancelled);
        update.order_type = CbType::Market;
        spec.recovery.handle_update(make_carrier(update)).await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);
        assert!(
            node.kernel()
                .cache
                .borrow()
                .order(&ClientOrderId::from("client-1"))
                .unwrap()
                .is_closed()
        );

        spec.state.lock().requests.clear();
        spec.recovery.retry().await;
        assert_eq!(spec.state.lock().requests.len(), 2);
        assert!(spec.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_recovery_preserves_newer_cached_amendment() {
        let mut spec = RecoverySpec::new().await;
        spec.set_partial("OPEN");
        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.retry().await;
        apply_recovery_reports(&node, &spec.reports());
        let edit = "2024-01-15T10:31:00.000000001Z";

        let original = {
            let mut state = spec.state.lock();
            let original = state.order.clone();
            let order = &mut state.order["order"];
            order["edit_history"] = serde_json::json!([{"replace_accept_timestamp": edit}]);
            let limit = &mut order["order_configuration"]["limit_limit_gtc"];
            limit["base_size"] = "2.00000000".into();
            limit["limit_price"] = "10100.00".into();
            original
        };

        let amended = spec
            .recovery
            .http_client
            .request_order_status_report(
                AccountId::from("COINBASE-001"),
                None,
                Some(VenueOrderId::from("venue-1")),
            )
            .await
            .unwrap();
        spec.state.lock().order = original;
        node.kernel()
            .exec_engine
            .borrow_mut()
            .reconcile_order_status_report(&amended);

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&ClientOrderId::from("client-1")).unwrap();

            let OrderEventAny::Updated(event) = order.last_event() else {
                panic!("expected a reconciled amendment");
            };

            assert!(event.reconciliation);
            assert_eq!(event.ts_event, timestamp_ns(edit));
            assert_eq!(order.quantity(), Quantity::from("2.00000000"));
            assert_eq!(order.price(), Some(Price::from("10100.00")));
        }

        spec.recovery.retry().await;
        apply_recovery_reports(&node, &spec.reports());
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.quantity(), amended.quantity);
        assert_eq!(order.price(), amended.price);
        assert_eq!(order.filled_qty(), Quantity::from("0.40000000"));
    }

    #[tokio::test]
    async fn test_external_recovery_emits_order_status_before_real_fills() {
        let mut spec = RecoverySpec::new().await;
        spec.recovery.retry().await;
        let reports = spec.reports();

        let ExecutionReport::Order(accepted) = &reports[0] else {
            panic!("order status must precede external fills")
        };

        let ExecutionReport::Order(terminal) = &reports[3] else {
            panic!("final order status must follow external fills")
        };

        let fills: Vec<_> = reports[1..3]
            .iter()
            .map(|report| {
                let ExecutionReport::Fill(fill) = report else {
                    panic!("expected canonical fill report")
                };

                assert_eq!(fill.account_id, accepted.account_id);
                assert_eq!(fill.instrument_id, accepted.instrument_id);
                assert_eq!(fill.venue_order_id, accepted.venue_order_id);
                fill.trade_id
            })
            .collect();

        assert_eq!(reports.len(), 4);
        assert_eq!(accepted.order_status, OrderStatus::Accepted);
        assert_eq!(accepted.quantity, terminal.quantity);
        assert_eq!(accepted.price, terminal.price);
        assert_eq!(accepted.filled_qty, Quantity::from("0.00000000"));
        assert_eq!(accepted.avg_px, None);
        assert_eq!(accepted.ts_last, accepted.ts_accepted);
        assert_eq!(terminal.order_status, OrderStatus::Filled);
        assert_eq!(terminal.filled_qty, Quantity::from("1.00000000"));
        assert_eq!(
            fills,
            vec![TradeId::from("trade-alpha"), TradeId::from("trade-beta")]
        );
        let node = recovery_node();
        apply_recovery_reports(&node, &reports);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty(), terminal.filled_qty);
        assert_eq!(
            order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
            fills
        );
    }

    #[rstest]
    #[case::partial_cancel("CANCELLED", OrderStatus::Canceled, "0.4")]
    #[case::partial_expire("EXPIRED", OrderStatus::Expired, "0.4")]
    #[case::empty_cancel("CANCELLED", OrderStatus::Canceled, "0")]
    #[case::empty_expire("EXPIRED", OrderStatus::Expired, "0")]
    #[tokio::test]
    async fn test_unknown_recovery_applies_native_terminal_after_fills(
        #[case] status: &str,
        #[case] expected: OrderStatus,
        #[case] filled: &str,
        #[values(false, true)] known: bool,
        #[values(false, true)] missing_client_id: bool,
    ) {
        let mut spec = RecoverySpec::new().await;

        let client_order_id = ClientOrderId::from(if missing_client_id {
            "venue-1"
        } else {
            "client-1"
        });

        if missing_client_id {
            spec.state.lock().order["order"]["client_order_id"] = "".into();
        }

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = status.into();
            state.order["order"]["filled_size"] = filled.into();
            state.order["order"]["average_filled_price"] = "100".into();
            let fills = state.fills["fills"].as_array_mut().unwrap();
            fills.remove(0);
            if filled == "0" {
                fills.clear();
            }
        }

        let node = recovery_node();

        if known {
            let mut report = spec
                .recovery
                .http_client
                .request_order_status_report(
                    AccountId::from("COINBASE-001"),
                    None,
                    Some(VenueOrderId::from("venue-1")),
                )
                .await
                .unwrap();
            report.quantity = Quantity::from("2.00000000");
            report.price = Some(Price::from("10100.00"));
            report.filled_qty = Quantity::from("0.00000000");
            report.avg_px = None;
            report.order_status = OrderStatus::Accepted;
            node.kernel()
                .exec_engine
                .borrow_mut()
                .reconcile_order_status_report(&report);
        }

        spec.attach(&node);

        let status = if expected == OrderStatus::Canceled {
            CbStatus::Cancelled
        } else {
            CbStatus::Expired
        };

        let mut update = make_user_order_update(filled, "0", "100", "0.04", status);
        if missing_client_id {
            update.client_order_id.clear();
        }

        let carrier = make_carrier(update);
        spec.recovery.handle_update(carrier).await;
        spec.apply(&node);
        let before = node
            .kernel()
            .cache
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .event_count();
        spec.recovery.retry().await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.status(), expected);
        assert_eq!(
            order.quantity(),
            Quantity::from(if known { "2.00000000" } else { "1.00000000" })
        );
        assert_eq!(
            order.price(),
            Some(Price::from(if known { "10100.00" } else { "10000.00" }))
        );
        assert_eq!(
            order.filled_qty().as_decimal(),
            filled.parse::<Decimal>().unwrap()
        );
        assert_eq!(order.event_count(), before);
        assert_eq!(order.trade_ids().len(), usize::from(filled != "0"));
        assert!(spec.recovery.lifecycle.lock().pending.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_accepts_cached_submitted_order_without_replacing_terms(
        #[values(false, true)] fills_lag: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "OPEN".into();
            state.order["order"]["filled_size"] = if fills_lag { "0.4" } else { "0" }.into();
            if fills_lag {
                state.fills["fills"].as_array_mut().unwrap().remove(0);
                state.fail_fills = true;
            } else {
                state.fills["fills"].as_array_mut().unwrap().clear();
            }
        }

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRATEGY-007"))
            .instrument_id(InstrumentId::from("BTC-USD.COINBASE"))
            .client_order_id(ClientOrderId::from("client-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("2.00000000"))
            .price(Price::from("10100.00"))
            .build();

        let factory = OrderEventFactory::new(
            TraderId::from("TRADER-001"),
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
        );

        let submitted = factory.generate_order_submitted(&order, UnixNanos::from(10), None);
        order.apply(submitted).unwrap();
        let node = recovery_node();
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        spec.attach(&node);
        let carrier = make_carrier(make_user_order_update(
            if fills_lag { "0.4" } else { "0" },
            if fills_lag { "0.6" } else { "1" },
            "100",
            "0.04",
            CbStatus::Open,
        ));
        spec.recovery.handle_update(carrier).await;
        spec.apply(&node);
        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
            assert_eq!(order.status(), OrderStatus::Accepted);
            assert_eq!(order.quantity(), Quantity::from("2.00000000"));
            assert_eq!(order.price(), Some(Price::from("10100.00")));
            assert_eq!(order.filled_qty(), Quantity::from("0.00000000"));
        }

        if fills_lag {
            assert_eq!(spec.recovery.pending.lock().len(), 1);
        } else {
            assert!(spec.recovery.pending.lock().is_empty());
        }
    }

    #[rstest]
    #[case::cancel(OrderStatus::PendingCancel)]
    #[case::update(OrderStatus::PendingUpdate)]
    #[tokio::test]
    async fn test_recovery_preserves_pending_command_on_unchanged_open_report(
        #[case] expected_status: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "OPEN".into();
            state.order["order"]["filled_size"] = "0".into();
            state.fills["fills"].as_array_mut().unwrap().clear();
        }

        let report = spec
            .recovery
            .http_client
            .request_order_status_report(
                AccountId::from("COINBASE-001"),
                None,
                Some(VenueOrderId::from("venue-1")),
            )
            .await
            .unwrap();
        let node = recovery_node();
        node.kernel()
            .exec_engine
            .borrow_mut()
            .reconcile_order_status_report(&report);
        let order = node
            .kernel()
            .cache
            .borrow()
            .order(&ClientOrderId::from("client-1"))
            .unwrap()
            .clone();
        let ts = UnixNanos::from(report.ts_last.as_u64() + 1);

        let pending = match expected_status {
            OrderStatus::PendingCancel => OrderEventAny::PendingCancel(OrderPendingCancel::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                order.account_id(),
                UUID4::new(),
                ts,
                ts,
                false,
                order.venue_order_id(),
                None,
            )),
            OrderStatus::PendingUpdate => OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                order.account_id(),
                UUID4::new(),
                ts,
                ts,
                false,
                order.venue_order_id(),
                None,
                None,
            )),
            _ => unreachable!(),
        };

        node.kernel().exec_engine.borrow_mut().process(&pending);
        let before = node
            .kernel()
            .cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .event_count();
        node.kernel()
            .exec_engine
            .borrow_mut()
            .reconcile_order_status_report(&report);
        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&order.client_order_id()).unwrap();
            assert_eq!(order.status(), expected_status);
            assert_eq!(order.event_count(), before);
        }

        spec.attach(&node);
        spec.recovery.queue(report);
        spec.recovery.retry().await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(order.status(), expected_status);
        assert_eq!(order.event_count(), before);
        assert_eq!(order.quantity(), Quantity::from("1.00000000"));
        assert_eq!(order.price(), Some(Price::from("10000.00")));
        assert_eq!(order.filled_qty(), Quantity::from("0.00000000"));
        assert!(order.trade_ids().is_empty());
        assert!(
            cache
                .positions_refs(None, None, None, None, None)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn test_partial_user_amendment_survives_snapshot_and_rest_replay() {
        let mut spec = RecoverySpec::new().await;
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "OPEN".into();
            state.order["order"]["filled_size"] = "0.4".into();
            state.order["order"]["average_filled_price"] = "100".into();
            state.fills["fills"].as_array_mut().unwrap().remove(0);
        }

        let node = recovery_node();
        spec.attach(&node);
        spec.recovery.retry().await;
        spec.apply(&node);

        let context = OrderContext {
            price: Some(Price::from("10100.00")),
            ..Default::default()
        };

        spec.recovery
            .order_contexts
            .lock()
            .insert("client-1".into(), context);
        let update = make_user_order_update("0.4", "1.6", "100", "0.04", CbStatus::Open);
        spec.recovery.handle_update(make_carrier(update)).await;
        spec.apply(&node);
        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
            assert_eq!(order.quantity(), Quantity::from("2.00000000"));
            assert_eq!(order.price(), Some(Price::from("10100.00")));
        }

        let stale = make_user_order_update("0.4", "0.6", "100", "0.04", CbStatus::Open);
        spec.recovery
            .handle_update(make_carrier_with_kind(stale, true))
            .await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.quantity(), Quantity::from("2.00000000"));
        assert_eq!(order.price(), Some(Price::from("10100.00")));
        assert_eq!(order.filled_qty(), Quantity::from("0.40000000"));
        assert_eq!(
            order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
            vec![TradeId::from("trade-alpha")]
        );
    }

    #[rstest]
    #[case::partial("OPEN", "2", "0.5", OrderStatus::PartiallyFilled)]
    #[case::filled_increase("FILLED", "1", "0.5", OrderStatus::Filled)]
    #[case::filled_decrease("FILLED", "1", "2", OrderStatus::Filled)]
    #[tokio::test]
    async fn test_recovery_updates_missed_quantity_amendment_before_fills(
        #[case] status: &str,
        #[case] quantity: &str,
        #[case] cached_quantity: &str,
        #[case] expected_status: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = status.into();
            state.order["order"]["order_configuration"]["limit_limit_gtc"]["base_size"] =
                quantity.into();
        }

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRATEGY-007"))
            .instrument_id(InstrumentId::from("BTC-USD.COINBASE"))
            .client_order_id(ClientOrderId::from("client-1"))
            .side(OrderSide::Buy)
            .quantity(cached_quantity.parse().unwrap())
            .price(Price::from("10100.00"))
            .build();

        let factory = OrderEventFactory::new(
            TraderId::from("TRADER-001"),
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
        );
        let accepted = factory.generate_order_accepted(
            &order,
            VenueOrderId::from("venue-1"),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );
        order.apply(accepted).unwrap();
        let before = order.event_count();
        let node = recovery_node();
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        spec.attach(&node);
        spec.recovery.retry().await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        let events = order.events();
        let update_index = events
            .iter()
            .position(|event| matches!(event, OrderEventAny::Updated(_)))
            .unwrap();
        let fill_index = events
            .iter()
            .position(|event| matches!(event, OrderEventAny::Filled(_)))
            .unwrap();
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert!(update_index < fill_index);
        assert_eq!(order.status(), expected_status);
        assert_eq!(
            order.quantity().as_decimal(),
            quantity.parse::<Decimal>().unwrap()
        );
        assert_eq!(order.price(), Some(Price::from("10100.00")));
        assert_eq!(order.filled_qty(), Quantity::from("1.00000000"));
        assert_eq!(order.event_count(), before + 3);
        assert_eq!(
            order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
            vec![TradeId::from("trade-alpha"), TradeId::from("trade-beta")]
        );
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.00000000"));
        assert_eq!(positions[0].avg_px_open, Decimal::from(112));
        assert_eq!(positions[0].commissions(), vec![Money::from("0.10 USD")]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_partial_fill_matches_previous_size(
        #[values(false, true)] snapshot: bool,
        #[values(false, true)] canceled: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        let id = ClientOrderId::from("client-1");
        let complete = spec.state.lock().fills.clone();
        spec.set_partial("OPEN");

        {
            let mut state = spec.state.lock();
            state.order["order"]["edit_history"] =
                json!([{"replace_accept_timestamp": "2024-01-15T10:20:00Z"}]);
            state.order["order"]["last_fill_time"] = "2024-01-15T10:30:00Z".into();
            state.order["order"]["number_of_fills"] = "1".into();
            state.order["order"]["order_configuration"]["limit_limit_gtc"]["limit_price"] =
                "9999.00".into();
            state.fail_order = true;
        }

        let update = make_user_order_update("0.4", "0.6", "100", "0.04", CbStatus::Open);
        spec.receive(make_carrier_with_kind(update, snapshot)).await;
        spec.apply(&node);

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&id).unwrap();
            assert_eq!(order.status(), OrderStatus::Accepted);
            assert_eq!(order.quantity(), Quantity::from("0.40000000"));
            assert_eq!(order.event_count(), 2);
            assert_eq!(spec.recovery.pending.lock().len(), 1);
        }

        spec.state.lock().fail_order = false;
        spec.recovery.retry().await;
        let report_id =
            spec.recovery.published.lock().await[&VenueOrderId::from("venue-1")].report_id;
        spec.apply(&node);

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&id).unwrap();
            assert_eq!(order.status(), OrderStatus::PartiallyFilled);
            assert_eq!(order.quantity(), Quantity::from("1.00000000"));
            assert_eq!(order.filled_qty(), Quantity::from("0.40000000"));
            assert_eq!(order.leaves_qty(), Quantity::from("0.60000000"));

            let [
                _,
                _,
                OrderEventAny::Updated(update),
                OrderEventAny::Filled(fill),
            ] = order.events_ref()
            else {
                panic!("expected a quantity correction before the first trade");
            };

            assert_eq!(update.quantity, order.quantity());
            assert_eq!(update.price, None);
            assert_eq!(order.price(), Some(Price::from("10000.00")));
            assert_eq!(update.causation_id, Some(report_id));
            assert_eq!(update.ts_event, timestamp_ns("2024-01-15T10:30:00Z"));
            assert!(update.reconciliation);
            assert_eq!(fill.trade_id, TradeId::from("trade-alpha"));
            assert_eq!(fill.last_qty, Quantity::from("0.40000000"));
            let positions = cache.positions_open_refs(None, None, None, None, None);
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].quantity, Quantity::from("0.40000000"));
        }

        let terminal = if canceled {
            spec.state.lock().order["order"]["status"] = "CANCELLED".into();
            make_user_order_update("0.4", "0", "100", "0.04", CbStatus::Cancelled)
        } else {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "FILLED".into();
            state.order["order"]["filled_size"] = "1".into();
            state.order["order"]["number_of_fills"] = "2".into();
            state.order["order"]["average_filled_price"] = "112".into();
            state.order["order"]["last_fill_time"] = "2024-01-15T10:31:00Z".into();
            state.fills = complete;
            make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled)
        };

        for _ in 0..2 {
            spec.receive(make_carrier(terminal.clone())).await;
            spec.apply(&node);
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&id).unwrap();
            assert_eq!(order.quantity(), Quantity::from("1.00000000"));
            assert_eq!(order.event_count(), 5);

            if canceled {
                assert_eq!(order.status(), OrderStatus::Canceled);
                assert_eq!(order.filled_qty(), Quantity::from("0.40000000"));
                assert!(matches!(order.last_event(), OrderEventAny::Canceled(_)));
            } else {
                assert_eq!(order.status(), OrderStatus::Filled);
                assert_eq!(order.filled_qty(), Quantity::from("1.00000000"));

                let OrderEventAny::Filled(fill) = order.last_event() else {
                    panic!("expected the second trade");
                };

                assert_eq!(fill.trade_id, TradeId::from("trade-beta"));
                assert_eq!(fill.last_qty, Quantity::from("0.60000000"));
            }

            let positions = cache.positions_open_refs(None, None, None, None, None);
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].quantity, order.filled_qty());
        }
    }

    #[rstest]
    #[case::older(Some("2024-01-15T10:29:59Z"), None, false, "0.4", OrderStatus::Filled)]
    #[case::receipt_only(None, None, false, "0.4", OrderStatus::Filled)]
    #[case::older_edit(
        Some("2024-01-15T10:31:00Z"),
        Some("2024-01-15T10:20:00Z"),
        false,
        "0.4",
        OrderStatus::Filled
    )]
    #[case::older_reconciled_edit(
        Some("2024-01-15T10:31:00Z"),
        Some("2024-01-15T10:20:00Z"),
        true,
        "0.4",
        OrderStatus::Filled
    )]
    #[case::equal(Some("2024-01-15T10:30:00Z"), None, false, "1", OrderStatus::Canceled)]
    #[tokio::test]
    async fn test_recovery_partial_fill_checks_amendment_before_close(
        #[case] last_fill: Option<&str>,
        #[case] accepted_edit: Option<&str>,
        #[case] reconciled: bool,
        #[case] quantity: &str,
        #[case] status: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("1").await;
        let edit = make_user_order_update("0", "0.4", "0", "0", CbStatus::Open);
        let edit = with_frame_time(&make_carrier(edit), "2024-01-15T10:30:00Z");

        if reconciled {
            node.kernel()
                .exec_engine
                .borrow_mut()
                .reconcile_order_status_report(&edit.report);
        } else {
            spec.recovery
                .lifecycle
                .lock()
                .update(&edit.report, None, &spec.recovery.emitter)
                .unwrap();
            spec.apply(&node);
        }

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&ClientOrderId::from("client-1")).unwrap();

            let OrderEventAny::Updated(update) = order.last_event() else {
                panic!("expected the size reduction");
            };

            assert_eq!(update.reconciliation, reconciled);
            assert_eq!(update.quantity, Quantity::from("0.4"));
        }

        spec.set_partial("CANCELLED");

        {
            let mut state = spec.state.lock();
            state.order["order"]["created_time"] = "".into();
            state.order["order"]["last_fill_time"] = last_fill.into();
            state.order["order"]["edit_history"] = accepted_edit
                .map(|time| json!([{"replace_accept_timestamp": time}]))
                .into();

            if let Some(time) = last_fill {
                state.fills["fills"][0]["trade_time"] = time.into();
            }
        }

        let close = make_user_order_update("0.4", "0", "100", "0.04", CbStatus::Cancelled);
        let time = "2024-01-15T10:32:00Z";
        spec.receive(with_frame_time(&make_carrier(close), time))
            .await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), status);
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.filled_qty(), Quantity::from("0.40000000"));
        assert_eq!(order.price(), Some(Price::from("10000.00")));

        if status == OrderStatus::Canceled {
            let OrderEventAny::Updated(update) = &order.events_ref()[3] else {
                panic!("expected a size increase before the fill");
            };

            assert_eq!(update.ts_event, timestamp_ns(time));
            assert_eq!(order.ts_last(), timestamp_ns(time));
        } else {
            assert_eq!(order.event_count(), 4);
        }
    }

    #[rstest]
    #[case::first_unedited(&[2, 0], "0.8")]
    #[case::second_unedited(&[0, 2], "0.8")]
    #[case::first_missing_fill(&[1, 2], "0.9")]
    #[case::second_missing_fill(&[2, 1], "0.9")]
    #[case::later_edit(&[0, 1], "1.0")]
    #[case::earlier_edit(&[1, 0], "1.0")]
    #[case(&[0, 1, 2], "1.0")]
    #[case(&[0, 2, 1], "1.0")]
    #[case(&[1, 0, 2], "1.0")]
    #[case(&[1, 2, 0], "1.0")]
    #[case(&[2, 0, 1], "1.0")]
    #[case(&[2, 1, 0], "1.0")]
    #[tokio::test]
    async fn test_recovery_partial_fill_queued_amendments(
        #[case] sequence: &[usize],
        #[case] quantity: &str,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        spec.set_partial("OPEN");
        let fill_time = "2024-01-15T10:30:00Z";

        let rows = [
            ("0.8", Some("2024-01-15T10:10:00Z"), Some(fill_time)),
            ("1.0", Some("2024-01-15T10:20:00Z"), None),
            ("0.9", None, Some(fill_time)),
        ];

        for &index in sequence.iter().chain(sequence) {
            let (size, edit, fill) = rows[index];

            {
                let mut state = spec.state.lock();
                let order = &mut state.order["order"];
                order["last_fill_time"] = fill.into();
                order["edit_history"] = edit
                    .map(|time| json!([{"replace_accept_timestamp": time}]))
                    .into();
                order["order_configuration"]["limit_limit_gtc"]["base_size"] = size.into();
            }

            spec.recovery.retry().await;
        }

        let stale = make_user_order_update("0", "0.4", "0", "0", CbStatus::Open);
        spec.receive(make_carrier(stale)).await;
        spec.state.lock().order["order"]["status"] = "CANCELLED".into();
        let time = "2024-01-15T10:33:00Z";
        let close = make_user_order_update("0.4", "0", "100", "0.04", CbStatus::Cancelled);
        spec.receive(with_frame_time(&make_carrier(close), time))
            .await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.ts_last(), timestamp_ns(time));
        assert_eq!(order.filled_qty(), Quantity::from("0.40000000"));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("trade-alpha")]);
    }

    #[rstest]
    #[case::newer("2024-01-15T10:32:00Z", "1", false, false)]
    #[case::newer_before_fill("2024-01-15T10:25:00Z", "1", false, false)]
    #[case::older("2024-01-15T10:15:00Z", "0.8", false, false)]
    #[case::back_to_cache("2024-01-15T10:33:00Z", "0.8", true, false)]
    #[case::prior_correction("2024-01-15T10:22:00Z", "1", false, true)]
    #[tokio::test]
    async fn test_recovery_partial_fill_amendment_before_queued_trade(
        #[case] edit_time: &str,
        #[case] quantity: &str,
        #[case] back_to_cache: bool,
        #[case] prior_correction: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec
            .open_external(if prior_correction { "0.2" } else { "0.4" })
            .await;
        spec.set_partial("OPEN");

        if prior_correction {
            {
                let mut state = spec.state.lock();
                let order = &mut state.order["order"];
                order["last_fill_time"] = "2024-01-15T10:25:00Z".into();
                order["filled_size"] = "0.2".into();
                order["edit_history"] =
                    json!([{"replace_accept_timestamp":"2024-01-15T10:18:00Z"}]);
                order["order_configuration"]["limit_limit_gtc"]["base_size"] = "0.4".into();
                let fill = &mut state.fills["fills"][0];
                fill["trade_time"] = "2024-01-15T10:25:00Z".into();
                fill["size"] = "0.2".into();
                fill["commission"] = "0.02".into();
            }

            spec.recovery.retry().await;
            spec.apply(&node);
            assert_applied(&node, "client-1", "0.2", &["trade-alpha"]);

            let mut state = spec.state.lock();
            let mut fill = state.fills["fills"][0].clone();
            fill["trade_time"] = "2024-01-15T10:30:00Z".into();
            fill["trade_id"] = "trade-middle".into();
            state.fills["fills"].as_array_mut().unwrap().push(fill);
            state.order["order"]["filled_size"] = "0.4".into();
        }

        spec.apply_partial_correction(&node).await;
        let id = ClientOrderId::from("client-1");
        assert_eq!(
            node.kernel().cache.borrow().order(&id).unwrap().quantity(),
            Quantity::from("0.8")
        );

        if back_to_cache {
            {
                let mut state = spec.state.lock();
                let order = &mut state.order["order"];
                order["edit_history"] =
                    json!([{"replace_accept_timestamp":"2024-01-15T10:32:00Z"}]);
                order["order_configuration"]["limit_limit_gtc"]["base_size"] = "1".into();
            }

            spec.recovery.retry().await;
            spec.state.lock().order["order"]["status"] = "EDIT_QUEUED".into();
            spec.recovery.retry().await;
        }

        {
            let mut state = spec.state.lock();
            let order = &mut state.order["order"];
            order["status"] = "CANCELLED".into();
            order["edit_history"] = json!([{"replace_accept_timestamp": edit_time}]);
            order["order_configuration"]["limit_limit_gtc"]["base_size"] =
                if back_to_cache { "0.8" } else { "1" }.into();
        }

        let close = make_user_order_update("0.4", "0", "100", "0.04", CbStatus::Cancelled);
        spec.receive(with_frame_time(
            &make_carrier(close),
            "2024-01-15T10:33:00Z",
        ))
        .await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.filled_qty(), Quantity::from("0.40000000"));
        let mut trades = vec![TradeId::from("trade-alpha")];
        if prior_correction {
            trades.push(TradeId::from("trade-middle"));
        }

        assert_eq!(
            order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
            trades
        );
    }

    #[rstest]
    #[case::newer("0.4", false, "1", "2024-01-15T10:32:00Z", "1")]
    #[case::reduced("0.4", false, "0.7", "2024-01-15T10:32:00Z", "0.7")]
    #[case::older("0.4", false, "1", "2024-01-15T10:19:00Z", "0.8")]
    #[case::already_applied("0.4", true, "1", "2024-01-15T10:32:00Z", "0.8")]
    #[case::exceeded("0.3", false, "1", "2024-01-15T10:32:00Z", "0.8")]
    #[tokio::test]
    async fn test_recovery_partial_fill_while_correction_pending(
        #[case] initial: &str,
        #[case] applied: bool,
        #[case] amended: &str,
        #[case] edit_time: &str,
        #[case] quantity: &str,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external(initial).await;
        spec.set_partial("OPEN");

        spec.apply_partial_correction(&node).await;

        if applied {
            spec.apply(&node);
        }

        spec.add_partial_trade("CANCELLED", amended, edit_time);

        let close = make_user_order_update("0.6", "0", "100", "0.06", CbStatus::Cancelled);
        spec.receive(with_frame_time(
            &make_carrier(close),
            "2024-01-15T10:33:00Z",
        ))
        .await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.filled_qty(), Quantity::from("0.60000000"));
        assert_eq!(
            order.trade_ids(),
            vec![
                &TradeId::from("trade-alpha"),
                &TradeId::from("trade-middle")
            ]
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_partial_fill_exceeds_pending_correction(
        #[values("0.3", "0.4")] initial: &str,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external(initial).await;
        let fills = spec.state.lock().fills.clone();
        spec.set_partial("OPEN");
        spec.apply_partial_correction(&node).await;

        {
            let mut state = spec.state.lock();
            let order = &mut state.order["order"];
            order["status"] = "EDIT_QUEUED".into();
            order["filled_size"] = "1".into();
            order["last_fill_time"] = "2024-01-15T10:31:00Z".into();
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = "1.2".into();
            state.fills = fills;
        }

        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        let id = ClientOrderId::from("client-1");
        let report_id =
            spec.recovery.published.lock().await[&VenueOrderId::from("venue-1")].report_id;

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&id).unwrap();
            assert_eq!(order.quantity(), Quantity::from("1.2"));
            assert_eq!(order.status(), OrderStatus::PartiallyFilled);

            let causes: Vec<_> = order
                .events_ref()
                .iter()
                .filter_map(|event| match event {
                    OrderEventAny::Updated(update) if update.quantity == Quantity::from("1.2") => {
                        Some(update.causation_id)
                    }
                    _ => None,
                })
                .collect();

            assert_eq!(causes, [Some(report_id); 2]);
        }

        {
            let mut state = spec.state.lock();
            let order = &mut state.order["order"];
            order["status"] = "OPEN".into();
            order["filled_size"] = "1.2".into();
            order["edit_history"] = json!([{"replace_accept_timestamp":"2024-01-15T10:29:00Z"}]);
            order["last_fill_time"] = "2024-01-15T10:32:00Z".into();
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = "1.4".into();
            let mut fill = state.fills["fills"][0].clone();
            fill["trade_id"] = "trade-final".into();
            fill["size"] = "0.2".into();
            fill["commission"] = "0.02".into();
            fill["trade_time"] = "2024-01-15T10:32:00Z".into();
            state.fills["fills"].as_array_mut().unwrap().push(fill);
        }

        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(
            &node,
            "client-1",
            "1.2",
            &["trade-alpha", "trade-beta", "trade-final"],
        );
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("1.4"));
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    }

    #[rstest]
    #[case::cached(false, false, "0.8")]
    #[case::restarted(false, true, "0.8")]
    #[case::queued(true, false, "1.0")]
    #[tokio::test]
    async fn test_recovery_partial_fill_after_reduction(
        #[case] queued: bool,
        #[case] restart: bool,
        #[case] size: &str,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        spec.set_partial("OPEN");

        if restart {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            spec.rx = rx;
            replace_exec_event_sender(tx);
            let client = spec.client.as_mut().unwrap();
            client.start().unwrap();
            client.stop().unwrap();
        }

        spec.apply_partial_correction(&node).await;

        if queued {
            {
                let mut state = spec.state.lock();
                let order = &mut state.order["order"];
                order["edit_history"] =
                    json!([{"replace_accept_timestamp":"2024-01-15T10:31:00Z"}]);
                order["order_configuration"]["limit_limit_gtc"]["base_size"] = "0.6".into();
            }

            spec.recovery.retry().await;
            process_event(&node, spec.rx.try_recv().unwrap());
            assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);
        } else {
            let reduction = make_user_order_update("0", "0.6", "0", "0", CbStatus::Open);
            let mut edit = with_frame_time(&make_carrier(reduction), "2024-01-15T10:32:00Z");
            edit.report.price = None;
            node.kernel()
                .exec_engine
                .borrow_mut()
                .reconcile_order_status_report(&edit.report);
        }

        let id = ClientOrderId::from("client-1");
        assert_eq!(
            node.kernel().cache.borrow().order(&id).unwrap().quantity(),
            Quantity::from(if queued { "0.8" } else { "0.6" })
        );

        if restart {
            spec.client.as_mut().unwrap().start().unwrap();
        }

        spec.add_partial_trade("OPEN", size, "2024-01-15T10:33:00Z");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.6", &["trade-alpha", "trade-middle"]);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from(size));
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    }

    #[rstest]
    #[case::applied(false, None, "2024-01-15T10:15:00Z", "1", OrderStatus::Filled)]
    #[case::same_size(true, None, "2024-01-15T10:15:00Z", "1", OrderStatus::Filled)]
    #[case::confirmed(false, Some("1"), "2024-01-15T10:22:00Z", "1", OrderStatus::Filled)]
    #[case::larger(
        false,
        Some("1.1"),
        "2024-01-15T10:22:00Z",
        "1.1",
        OrderStatus::PartiallyFilled
    )]
    #[tokio::test]
    async fn test_recovery_partial_fill_keeps_applied_edit(
        #[case] same_size: bool,
        #[case] confirmation: Option<&str>,
        #[case] edit: &str,
        #[case] quantity: &str,
        #[case] status: OrderStatus,
        #[values("0.3", "0.4")] initial: &str,
        #[values(None, Some("2024-01-15T10:31:00Z"))] last_fill_time: Option<&str>,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external(initial).await;
        let fills = spec.state.lock().fills.clone();
        spec.set_partial("OPEN");
        spec.state.lock().order["order"]["edit_history"] =
            json!([{"replace_accept_timestamp":"2024-01-15T10:20:00Z"}]);
        spec.recovery.retry().await;

        if same_size {
            spec.state.lock().order["order"]["edit_history"] = Value::Null;
            spec.recovery.retry().await;
        }

        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);
        let id = ClientOrderId::from("client-1");
        assert_eq!(
            node.kernel().cache.borrow().order(&id).unwrap().quantity(),
            Quantity::from("1")
        );

        if let Some(size) = confirmation {
            {
                let mut state = spec.state.lock();
                let order = &mut state.order["order"];
                order["edit_history"] =
                    json!([{"replace_accept_timestamp":"2024-01-15T10:24:00Z"}]);
                order["order_configuration"]["limit_limit_gtc"]["base_size"] = size.into();
            }

            spec.recovery.retry().await;
            spec.apply(&node);
            assert_eq!(
                node.kernel().cache.borrow().order(&id).unwrap().quantity(),
                Quantity::from("1")
            );
        }

        {
            let mut state = spec.state.lock();
            let order = &mut state.order["order"];
            order["filled_size"] = "1".into();
            order["last_fill_time"] = last_fill_time.into();
            order["edit_history"] = json!([{"replace_accept_timestamp":edit}]);
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = "1.2".into();
            state.fills = fills;
        }

        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.status(), status);
        assert_eq!(
            spec.recovery.lifecycle.lock().amendments.len(),
            usize::from(status.is_open())
        );
    }

    #[rstest]
    #[case::stale(
        "OPEN",
        Some("2024-01-15T10:22:00Z"),
        "1.1",
        OrderStatus::PartiallyFilled
    )]
    #[case::same("OPEN", Some("2024-01-15T10:32:00Z"), "1", OrderStatus::Filled)]
    #[case::newer("OPEN", Some("2024-01-15T10:33:00Z"), "1", OrderStatus::Filled)]
    #[case::missing("OPEN", None, "1", OrderStatus::Filled)]
    #[case::queued("QUEUED", Some("2024-01-15T10:22:00Z"), "1", OrderStatus::Filled)]
    #[case::terminal("FILLED", Some("2024-01-15T10:22:00Z"), "1", OrderStatus::Filled)]
    #[tokio::test]
    async fn test_recovery_partial_fill_reaches_stale_total(
        #[case] reported: &str,
        #[case] edit: Option<&str>,
        #[case] quantity: &str,
        #[case] status: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        let fills = spec.state.lock().fills.clone();
        spec.set_partial("OPEN");
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);

        {
            let mut state = spec.state.lock();
            let order = &mut state.order["order"];
            order["edit_history"] = json!([{"replace_accept_timestamp":"2024-01-15T10:32:00Z"}]);
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = "1.1".into();
        }

        spec.recovery.retry().await;
        let source = spec.recovery.published.lock().await[&VenueOrderId::from("venue-1")].report_id;
        spec.apply(&node);
        let id = ClientOrderId::from("client-1");
        assert_eq!(
            node.kernel().cache.borrow().order(&id).unwrap().quantity(),
            Quantity::from("1")
        );

        {
            let mut state = spec.state.lock();
            let order = &mut state.order["order"];
            order["status"] = reported.into();
            order["filled_size"] = "1".into();
            order["last_fill_time"] = "2024-01-15T10:31:00Z".into();
            order["edit_history"] = edit
                .map(|time| json!([{"replace_accept_timestamp":time}]))
                .into();
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = "1".into();
            state.fills = fills;
        }

        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.status(), status);

        if status == OrderStatus::PartiallyFilled {
            let OrderEventAny::Updated(update) = &order.events_ref()[4] else {
                panic!("expected the retained increase before the last trade");
            };

            assert_eq!(update.causation_id, Some(source));
            assert_eq!(update.ts_event, timestamp_ns("2024-01-15T10:32:00Z"));
        }
    }

    #[rstest]
    #[case::stale("2024-01-15T10:15:00Z", "1", OrderStatus::Filled)]
    #[case::newer("2024-01-15T10:32:00Z", "1.2", OrderStatus::PartiallyFilled)]
    #[tokio::test]
    async fn test_recovery_partial_fill_restores_order(
        #[case] edit: &str,
        #[case] size: &str,
        #[case] status: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        spec.set_partial("OPEN");
        spec.state.lock().order["order"]["edit_history"] =
            json!([{"replace_accept_timestamp":"2024-01-15T10:20:00Z"}]);
        spec.recovery.retry().await;
        spec.apply(&node);
        assert_applied(&node, "client-1", "0.4", &["trade-alpha"]);
        drop(spec);

        let mut restored = RecoverySpec::new().await;
        restored.attach(&node);

        {
            let mut state = restored.state.lock();
            let order = &mut state.order["order"];
            order["status"] = "OPEN".into();
            order["edit_history"] = json!([{"replace_accept_timestamp":edit}]);
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = "1.2".into();
        }

        restored.recovery.retry().await;
        restored.apply(&node);
        assert_applied(&node, "client-1", "1", &["trade-alpha", "trade-beta"]);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.quantity(), Quantity::from(size));
        assert_eq!(order.status(), status);
    }

    #[tokio::test]
    async fn test_recovery_partial_fill_preserves_unpriced_amendment() {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        spec.set_partial("OPEN");
        spec.apply_partial_correction(&node).await;
        let reduction = make_user_order_update("0", "0.7", "0", "0", CbStatus::Open);
        let mut edit = with_frame_time(&make_carrier(reduction), "2024-01-15T10:32:00Z");
        edit.report.price = None;
        node.kernel()
            .exec_engine
            .borrow_mut()
            .reconcile_order_status_report(&edit.report);
        let id = ClientOrderId::from("client-1");

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&id).unwrap();

            let OrderEventAny::Updated(update) = order.last_event() else {
                panic!("expected an unpriced reconciliation update");
            };

            assert_eq!(update.price, None);
            assert_eq!(update.quantity, Quantity::from("0.7"));
            assert_eq!(update.causation_id, None);
        }

        {
            let mut state = spec.state.lock();
            let order = &mut state.order["order"];
            order["status"] = "CANCELLED".into();
            order["edit_history"] = json!([{"replace_accept_timestamp": "2024-01-15T10:31:00Z"}]);
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = "1".into();
        }

        spec.recovery.retry().await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("0.7"));
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.trade_ids(), vec![&TradeId::from("trade-alpha")]);
    }

    #[rstest]
    #[case::prior_report(None, "0.8", "1.0")]
    #[case::prior_edit(Some("0.8"), "0.9", "1.0")]
    #[case::newer_edit(Some("1.2"), "0.8", "1.2")]
    #[case::newer_edit_eligible_report(Some("1.2"), "0.9", "1.2")]
    #[tokio::test]
    async fn test_recovery_partial_fill_second_threshold(
        #[case] previous_edit: Option<&str>,
        #[case] interim: &str,
        #[case] expected: &str,
        #[values(false, true)] last_fill_time: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        spec.set_partial("OPEN");

        {
            let mut state = spec.state.lock();
            state.order["order"]["last_fill_time"] = Value::Null;
            state.order["order"]["edit_history"] =
                json!([{"replace_accept_timestamp":"2024-01-15T10:26:00Z"}]);
            state.order["order"]["order_configuration"]["limit_limit_gtc"]["base_size"] =
                previous_edit.unwrap_or(interim).into();
            let mut fill = state.fills["fills"][0].clone();
            fill["size"] = "0.2".into();
            fill["commission"] = "0.02".into();
            state.fills["fills"][0] = fill.clone();
            fill["trade_id"] = "trade-beta".into();
            state.fills["fills"].as_array_mut().unwrap().push(fill);
        }

        let first_report = if previous_edit.is_some() {
            spec.recovery.retry().await;
            Some(spec.recovery.published.lock().await[&VenueOrderId::from("venue-1")].report_id)
        } else {
            None
        };

        {
            let mut state = spec.state.lock();
            let order = &mut state.order["order"];
            order["last_fill_time"] = "2024-01-15T10:30:00Z".into();
            order["edit_history"] = Value::Null;
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = interim.into();
        }

        spec.recovery.retry().await;

        for _ in 0..2 {
            process_event(&node, spec.rx.try_recv().unwrap());
        }

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
            assert_eq!(
                order.quantity(),
                Quantity::from(previous_edit.unwrap_or(interim))
            );
            assert_eq!(order.filled_qty(), Quantity::from("0.2"));
        }

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "CANCELLED".into();
            state.order["order"]["filled_size"] = "0.8".into();
            state.order["order"]["edit_history"] =
                json!([{"replace_accept_timestamp":"2024-01-15T10:25:00Z"}]);
            state.order["order"]["order_configuration"]["limit_limit_gtc"]["base_size"] =
                "1".into();

            state.order["order"]["last_fill_time"] = if last_fill_time {
                "2024-01-15T10:31:00Z".into()
            } else {
                Value::Null
            };

            let mut fill = state.fills["fills"][0].clone();
            fill["size"] = "0.4".into();
            fill["commission"] = "0.04".into();
            fill["trade_time"] = "2024-01-15T10:31:00Z".into();
            fill["trade_id"] = "trade-gamma".into();
            state.fills["fills"].as_array_mut().unwrap().push(fill);
        }

        let close = make_user_order_update("0.8", "0", "100", "0.08", CbStatus::Cancelled);
        spec.receive(with_frame_time(
            &make_carrier(close),
            "2024-01-15T10:33:00Z",
        ))
        .await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.quantity(), Quantity::from(expected));

        if previous_edit == Some(expected) {
            let update = order
                .events_ref()
                .iter()
                .rev()
                .find_map(|event| match event {
                    OrderEventAny::Updated(update) => Some(update),
                    _ => None,
                })
                .unwrap();

            assert_eq!(update.causation_id, first_report);
        }

        assert_eq!(order.filled_qty(), Quantity::from("0.80000000"));
        assert_eq!(
            order.trade_ids(),
            vec![
                &TradeId::from("trade-alpha"),
                &TradeId::from("trade-beta"),
                &TradeId::from("trade-gamma")
            ]
        );
    }

    #[tokio::test]
    async fn test_recovery_partial_fill_retries_failed_correction() {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        spec.set_partial("OPEN");
        spec.rx.close();
        spec.recovery.retry().await;
        assert_eq!(spec.recovery.pending.lock().len(), 1);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        spec.recovery.emitter.set_sender(tx);
        spec.rx = rx;
        spec.recovery.retry().await;
        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(order.quantity(), Quantity::from("1.00000000"));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("trade-alpha")]);
        assert!(spec.recovery.pending.lock().is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_partial_fill_restarts_with_execution_queue(
        #[values(false, true)] applied: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        spec.set_partial("OPEN");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        spec.rx = rx;
        replace_exec_event_sender(tx);
        spec.client.as_mut().unwrap().start().unwrap();
        spec.recovery.retry().await;

        if applied {
            process_event(&node, spec.rx.try_recv().unwrap());
        }

        spec.client.as_mut().unwrap().stop().unwrap();

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        spec.rx = rx;
        replace_exec_event_sender(tx);
        spec.client.as_mut().unwrap().start().unwrap();
        spec.recovery.retry().await;
        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(order.quantity(), Quantity::from("1.00000000"));
        assert_eq!(order.event_count(), 4);
        assert_eq!(order.trade_ids(), vec![&TradeId::from("trade-alpha")]);
    }

    #[tokio::test]
    async fn test_recovery_partial_fill_time_across_orders() {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        let initial = make_user_order_update("0", "0.4", "0", "0", CbStatus::Open);
        let initial = add_canceled_order(&spec, &make_carrier(initial), 2);
        spec.receive(with_frame_time(&initial, "2024-01-15T10:15:00Z"))
            .await;
        spec.apply(&node);

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&ClientOrderId::from("client-2")).unwrap();
            assert_eq!(order.status(), OrderStatus::Accepted);
            assert_eq!(order.quantity(), Quantity::from("0.40000000"));
        }

        spec.set_partial("OPEN");

        {
            let mut state = spec.state.lock();
            state.order["order"]["last_fill_time"] = Value::Null;
            state.order["order"]["edit_history"] =
                json!([{"replace_accept_timestamp":"2024-01-15T10:20:00Z"}]);
        }

        spec.add_canceled_order();
        spec.state.lock().orders.get_mut("venue-2").unwrap()["order"]["status"] = "OPEN".into();

        spec.recovery.retry().await;
        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        for (client, trade) in [("client-1", "trade-alpha"), ("client-2", "trade-gamma")] {
            let order = cache.order(&ClientOrderId::from(client)).unwrap();
            assert_eq!(order.status(), OrderStatus::PartiallyFilled);
            assert_eq!(order.quantity(), Quantity::from("1.00000000"));
            assert_eq!(order.trade_ids(), vec![&TradeId::from(trade)]);
            assert_eq!(order.ts_last(), timestamp_ns("2024-01-15T10:30:00Z"));
            assert_eq!(order.event_count(), 4);
        }
    }

    #[rstest]
    #[case::edit_queued("EDIT_QUEUED", "1", false, OrderStatus::Filled)]
    #[case::unchanged("FILLED", "0.4", false, OrderStatus::Filled)]
    #[case::pending_increase("OPEN", "1", true, OrderStatus::PendingUpdate)]
    #[case::pending_price("OPEN", "1", false, OrderStatus::Filled)]
    #[tokio::test]
    async fn test_recovery_partial_fill_needs_no_correction(
        #[case] status: &str,
        #[case] quantity: &str,
        #[case] increase: bool,
        #[case] expected: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        let id = ClientOrderId::from("client-1");
        if status == "OPEN" {
            let order = node.kernel().cache.borrow().order_owned(&id).unwrap();
            let ts = timestamp_ns("2024-01-15T10:20:00Z");

            let pending = OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                id,
                order.account_id(),
                UUID4::new(),
                ts,
                ts,
                false,
                order.venue_order_id(),
                increase.then(|| Quantity::from(quantity)),
                None,
            );

            node.kernel()
                .exec_engine
                .borrow_mut()
                .process(&OrderEventAny::PendingUpdate(pending));
        }

        spec.set_partial(status);
        spec.state.lock().order["order"]["order_configuration"]["limit_limit_gtc"]["base_size"] =
            quantity.into();
        spec.recovery.retry().await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.status(), expected);
        assert_eq!(order.quantity(), Quantity::from("0.40000000"));
        assert_eq!(order.filled_qty(), Quantity::from("0.40000000"));
        assert!(
            !order
                .events_ref()
                .iter()
                .any(|event| matches!(event, OrderEventAny::Updated(_)))
        );
    }

    #[rstest]
    #[case::working("OPEN", false, None, false, true)]
    #[case::submitted("OPEN", false, None, true, false)]
    #[case::pending_cancel("OPEN", false, Some(OrderStatus::PendingCancel), false, false)]
    #[case::pending_update("OPEN", false, Some(OrderStatus::PendingUpdate), false, false)]
    #[case::terminal("CANCELLED", false, None, false, false)]
    #[case::cancel_queued("CANCEL_QUEUED", true, None, false, true)]
    #[case::cancel_missing_edit("CANCEL_QUEUED", false, None, false, false)]
    #[case::cancel_pending("CANCEL_QUEUED", true, Some(OrderStatus::PendingCancel), false, false)]
    #[case::queued("EDIT_QUEUED", true, None, false, true)]
    #[case::queued_missing_edit("EDIT_QUEUED", false, None, false, false)]
    #[case::queued_submitted("EDIT_QUEUED", true, None, true, false)]
    #[case::queued_pending("EDIT_QUEUED", true, Some(OrderStatus::PendingUpdate), false, false)]
    #[tokio::test]
    async fn test_recovery_partial_fill_correction_source(
        #[case] status: &str,
        #[case] edited: bool,
        #[case] pending: Option<OrderStatus>,
        #[case] submitted: bool,
        #[case] correlated: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.3").await;
        let id = ClientOrderId::from("client-1");

        if submitted {
            spec.recovery
                .order_contexts
                .lock()
                .insert("client-1".into(), OrderContext::default());
        }

        if let Some(status) = pending {
            let order = node.kernel().cache.borrow().order_owned(&id).unwrap();
            let ts = timestamp_ns("2024-01-15T10:20:00Z");
            let command_id = Some(UUID4::new());

            let event = match status {
                OrderStatus::PendingCancel => {
                    OrderEventAny::PendingCancel(OrderPendingCancel::new(
                        order.trader_id(),
                        order.strategy_id(),
                        order.instrument_id(),
                        id,
                        order.account_id(),
                        UUID4::new(),
                        ts,
                        ts,
                        false,
                        order.venue_order_id(),
                        command_id,
                    ))
                }
                OrderStatus::PendingUpdate => {
                    OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                        order.trader_id(),
                        order.strategy_id(),
                        order.instrument_id(),
                        id,
                        order.account_id(),
                        UUID4::new(),
                        ts,
                        ts,
                        false,
                        order.venue_order_id(),
                        Some(Quantity::from("1")),
                        command_id,
                    ))
                }
                _ => unreachable!(),
            };

            node.kernel().exec_engine.borrow_mut().process(&event);
            assert_eq!(
                node.kernel().cache.borrow().order(&id).unwrap().status(),
                status
            );
        }

        if edited {
            spec.state.lock().order["order"]["edit_history"] =
                json!([{"replace_accept_timestamp":"2024-01-15T10:20:00Z"}]);
        }

        spec.set_partial(status);
        spec.recovery.retry().await;
        let report_id =
            spec.recovery.published.lock().await[&VenueOrderId::from("venue-1")].report_id;

        let ExecutionEvent::Order(OrderEventAny::Updated(update)) = spec.rx.try_recv().unwrap()
        else {
            panic!("expected a pre-fill increase");
        };

        assert_eq!(update.quantity, Quantity::from("1"));
        assert_eq!(update.causation_id, correlated.then_some(report_id));
        assert!(update.reconciliation);
    }

    #[tokio::test]
    async fn test_recovery_partial_fill_after_void_preserves_correction_semantics() {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.6").await;
        let fills = spec.state.lock().fills.clone();
        spec.set_partial("OPEN");
        spec.recovery.retry().await;
        spec.apply(&node);
        let id = ClientOrderId::from("client-1");
        let order = node.kernel().cache.borrow().order_owned(&id).unwrap();

        let OrderEventAny::Filled(fill) = order.last_event() else {
            panic!("expected the first trade");
        };

        let voided = OrderFillVoidedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(id)
            .venue_order_id(order.venue_order_id().unwrap())
            .account_id(order.account_id().unwrap())
            .trade_id(fill.trade_id)
            .voided_qty(Quantity::from("0.1"))
            .order_side(order.order_side())
            .order_type(order.order_type())
            .last_px(fill.last_px)
            .currency(fill.currency)
            .liquidity_side(fill.liquidity_side)
            .maybe_position_id(fill.position_id)
            .build();
        node.kernel()
            .exec_engine
            .borrow_mut()
            .process(&OrderEventAny::FillVoided(voided));

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&id).unwrap();
            assert_eq!(order.non_reopened_voided_qty(), Quantity::from("0.1"));
            assert_eq!(order.filled_qty(), Quantity::from("0.3"));
        }

        {
            let mut state = spec.state.lock();
            state.fills = fills;
            let order = &mut state.order["order"];
            order["filled_size"] = "1".into();
            order["order_configuration"]["limit_limit_gtc"]["base_size"] = "1.2".into();
        }

        spec.recovery.retry().await;

        let ExecutionEvent::Order(OrderEventAny::Updated(update)) = spec.rx.try_recv().unwrap()
        else {
            panic!("expected a pre-fill increase");
        };

        assert_eq!(update.quantity, Quantity::from("1.2"));
        assert_eq!(update.causation_id, None);
    }

    #[tokio::test]
    async fn test_recovery_partial_fill_conflicting_client_id() {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        spec.set_partial("OPEN");
        spec.state.lock().order["order"]["client_order_id"] = "different".into();
        spec.recovery.retry().await;
        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.quantity(), Quantity::from("0.4"));
        assert_eq!(order.filled_qty(), Quantity::from("0"));
        assert!(
            cache
                .positions_open_refs(None, None, None, None, None)
                .is_empty()
        );
    }

    #[rstest]
    #[case::quote(true, false, false, "0.4", OrderStatus::Filled)]
    #[case::claimed(false, true, false, "1", OrderStatus::PartiallyFilled)]
    #[case::restored(false, false, false, "1", OrderStatus::PartiallyFilled)]
    #[case::submitted(false, false, true, "2", OrderStatus::Canceled)]
    #[tokio::test]
    async fn test_recovery_partial_fill_checks_submission_context(
        #[case] quote: bool,
        #[case] claimed: bool,
        #[case] submitted: bool,
        #[case] quantity: &str,
        #[case] status: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;

        let strategy_id = if quote {
            StrategyId::external()
        } else {
            StrategyId::from("STRATEGY-007")
        };

        let id = ClientOrderId::from("client-1");

        let node = if claimed || quote {
            spec.open_external_for(strategy_id, "0.4").await
        } else {
            let node = recovery_node();
            let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("0.40000000"))
                .price(Price::from("10000.00"))
                .build();
            accept_order(
                &mut order,
                VenueOrderId::from("venue-1"),
                timestamp_ns("2024-01-15T10:10:00Z"),
            );
            node.kernel()
                .cache
                .borrow_mut()
                .add_order(order, None, None, false)
                .unwrap();
            spec.attach(&node);
            node
        };

        spec.set_partial("OPEN");

        {
            let mut state = spec.state.lock();
            let order = &mut state.order["order"];
            order["size_in_quote"] = quote.into();
            order["edit_history"] = json!([{"replace_accept_timestamp": "2024-01-15T10:20:00Z"}]);
            order["last_fill_time"] = "2024-01-15T10:30:00Z".into();
        }

        if submitted {
            spec.recovery.order_contexts.lock().insert(
                "client-1".into(),
                OrderContext {
                    price: Some(Price::from("10100.00")),
                    ..Default::default()
                },
            );

            let update = make_user_order_update("0.4", "1.6", "100", "0.04", CbStatus::Open);
            spec.receive(with_frame_time(
                &make_carrier(update),
                "2024-01-15T10:31:00Z",
            ))
            .await;
            spec.state.lock().order["order"]["status"] = "CANCELLED".into();
            let close = make_user_order_update("0.4", "0", "100", "0.04", CbStatus::Cancelled);
            spec.receive(make_carrier_with_kind(close, true)).await;
            assert!(spec.recovery.order_contexts.lock().is_empty());
            spec.recovery.retry().await;
        } else {
            let update = make_user_order_update("0.4", "0.6", "100", "0.04", CbStatus::Open);
            spec.receive(make_carrier_with_kind(update, true)).await;
        }

        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.strategy_id(), strategy_id);
        assert_eq!(order.init_event().reconciliation, claimed || quote);
        assert_eq!(order.status(), status);
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("trade-alpha")]);
        assert_eq!(order.filled_qty(), Quantity::from("0.4"));
        assert_eq!(
            order
                .events_ref()
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Updated(_)))
                .count(),
            usize::from(!quote)
        );
    }

    #[tokio::test]
    async fn test_recovery_partial_fill_rejects_real_overfill() {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external("0.4").await;
        spec.state.lock().order["order"]["order_configuration"]["limit_limit_gtc"]["base_size"] =
            "0.4".into();

        for _ in 0..2 {
            spec.recovery.retry().await;
            spec.apply(&node);
        }

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), Quantity::from("0.4"));
        assert_eq!(order.filled_qty(), Quantity::from("0.4"));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("trade-alpha")]);
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("0.4"));
    }

    #[rstest]
    #[case::unclaimed(
        StrategyId::external(),
        "client-1",
        "1.00000000",
        OrderStatus::PartiallyFilled
    )]
    #[case::venue_only(StrategyId::external(), "", "1.00000000", OrderStatus::PartiallyFilled)]
    #[case::claimed(
        StrategyId::from("STRATEGY-007"),
        "client-1",
        "0.40000000",
        OrderStatus::Filled
    )]
    #[tokio::test]
    async fn test_recovery_partial_fill_without_rest_time(
        #[case] strategy_id: StrategyId,
        #[case] client_order_id: &str,
        #[case] quantity: &str,
        #[case] status: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external_for(strategy_id, "0.4").await;
        spec.set_partial("OPEN");

        {
            let mut state = spec.state.lock();
            state.order["order"]["created_time"] = "".into();
            state.order["order"]["client_order_id"] = client_order_id.into();
            state.order["order"]["last_fill_time"] = Value::Null;
        }

        let update = make_user_order_update("0.4", "0.6", "100", "0.04", CbStatus::Open);
        spec.receive(make_carrier_with_kind(update, true)).await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.strategy_id(), strategy_id);
        assert_eq!(order.status(), status);
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.filled_qty(), Quantity::from("0.40000000"));

        if strategy_id.is_external() {
            let OrderEventAny::Updated(update) = &order.events_ref()[2] else {
                panic!("expected an update dated by the recovered trade");
            };

            assert_eq!(update.ts_event, timestamp_ns("2024-01-15T10:30:00Z"));
        }
    }

    #[rstest]
    #[case::open("OPEN", "OPEN", OrderStatus::PartiallyFilled)]
    #[case::cancel("CANCEL_QUEUED", "CANCELLED", OrderStatus::Canceled)]
    #[tokio::test]
    async fn test_recovery_partial_fill_reaches_previous_correction(
        #[case] working: &str,
        #[case] latest: &str,
        #[case] expected: OrderStatus,
        #[values("0.3", "0.4")] initial: &str,
        #[values(false, true)] intermediate: bool,
        #[values(None, Some("2024-01-15T10:31:00Z"))] last_fill_time: Option<&str>,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = spec.open_external(initial).await;
        let mut fills = spec.state.lock().fills.clone();
        spec.set_partial(working);

        if working == "CANCEL_QUEUED" {
            spec.state.lock().order["order"]["edit_history"] =
                json!([{"replace_accept_timestamp":"2024-01-15T10:20:00Z"}]);
        }

        spec.state.lock().order["order"]["last_fill_time"] = "2024-01-15T10:30:00Z".into();
        spec.recovery.retry().await;
        spec.apply(&node);
        let id = ClientOrderId::from("client-1");
        assert_eq!(
            node.kernel().cache.borrow().order(&id).unwrap().quantity(),
            Quantity::from("1.00000000")
        );

        let mut trades = vec![TradeId::from("trade-alpha")];

        if intermediate {
            let mut fill = fills["fills"][0].clone();
            fill["trade_id"] = "trade-middle".into();
            fill["trade_time"] = "2024-01-15T10:30:30Z".into();
            fill["size"] = "0.2".into();
            fill["commission"] = "0.02".into();
            fills["fills"][0]["size"] = "0.4".into();
            fills["fills"][0]["commission"] = "0.04".into();
            fills["fills"].as_array_mut().unwrap().push(fill.clone());

            {
                let mut state = spec.state.lock();
                state.order["order"]["filled_size"] = "0.6".into();
                state.order["order"]["average_filled_price"] = "106.67".into();
                state.order["order"]["last_fill_time"] = fill["trade_time"].clone();
                state.fills["fills"].as_array_mut().unwrap().push(fill);
            }

            spec.recovery.retry().await;
            spec.apply(&node);
            assert_applied(&node, "client-1", "0.6", &["trade-alpha", "trade-middle"]);
            trades.push(TradeId::from("trade-middle"));
        }

        trades.push(TradeId::from("trade-beta"));

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = latest.into();
            state.order["order"]["filled_size"] = "1".into();
            state.order["order"]["average_filled_price"] = "112".into();
            state.order["order"]["last_fill_time"] = last_fill_time.into();
            state.order["order"]["edit_history"] =
                json!([{"replace_accept_timestamp": "2024-01-15T10:29:00Z"}]);
            state.order["order"]["order_configuration"]["limit_limit_gtc"]["base_size"] =
                "1.2".into();
            state.fills = fills;
        }

        spec.recovery.retry().await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.status(), expected);
        assert_eq!(order.quantity(), Quantity::from("1.20000000"));
        assert_eq!(order.filled_qty(), Quantity::from("1.00000000"));
        assert_eq!(
            order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
            trades
        );
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.00000000"));
    }

    #[rstest]
    #[case::perpetual(CFM_PRODUCT, "CANCEL_QUEUED")]
    #[case::dated("BIT-24APR26-CDE", "EXPIRED")]
    #[tokio::test]
    async fn test_recovery_partial_fill_matches_previous_contract_count(
        #[case] product_id: &str,
        #[case] status: &str,
    ) {
        let products: crate::http::models::ProductsResponse =
            serde_json::from_str(include_str!("../test_data/http_products_future.json")).unwrap();
        let product = products
            .products
            .iter()
            .find(|p| p.product_id == product_id)
            .unwrap();
        let instrument =
            crate::http::parse::parse_instrument(product, UnixNanos::default()).unwrap();
        let instrument_id = instrument.id();
        let mut detail = order(product_id, "FUTURE", status, ORDER_ID);
        detail["filled_size"] = "1".into();
        detail["average_filled_price"] = "50000".into();
        detail["number_of_fills"] = "1".into();
        detail["order_configuration"]["limit_limit_gtc"] =
            json!({"base_size":"3", "limit_price":"50000"});
        detail["edit_history"] = json!([{"replace_accept_timestamp":"2024-01-15T10:20:00Z"}]);
        detail["last_fill_time"] = "2024-01-15T10:30:00Z".into();
        let fills: Value =
            serde_json::from_str(include_str!("../test_data/http_fills.json")).unwrap();
        let mut fill = fills["fills"][0].clone();
        fill["order_id"] = ORDER_ID.into();
        fill["product_id"] = product_id.into();
        fill["size"] = "1".into();
        fill["price"] = "50000".into();

        let responses = [
            (
                "/orders/historical/fills",
                json!({"fills":[fill],"cursor":""}),
            ),
            (
                "/orders/historical/batch",
                json!({"orders":[detail],"has_next":false}),
            ),
            ("/orders/historical/venue-order-1", json!({"order":detail})),
        ];

        let mut venue = ReportsVenue::new(AccountType::Margin, responses).await;
        venue.client.on_instrument(instrument);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        venue.client.emitter.set_sender(tx);
        let original = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("client-order-1"))
            .strategy_id(StrategyId::external())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("50000"))
            .build();
        let mut init = original.init_event().clone();
        init.reconciliation = true;
        let mut order = OrderAny::try_from(init).unwrap();
        accept_order(&mut order, VenueOrderId::from(ORDER_ID), UnixNanos::from(1));
        venue.client.lifecycle.lock().track(order);
        venue.client.order_recovery().retry().await;

        let ExecutionEvent::Order(OrderEventAny::Updated(update)) = rx.try_recv().unwrap() else {
            panic!("expected a contract count correction before the fill");
        };

        let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = rx.try_recv().unwrap() else {
            panic!("expected the actual trade");
        };

        assert_eq!(update.instrument_id, instrument_id);
        assert_eq!(update.quantity, Quantity::from("3"));
        assert_eq!(update.ts_event, timestamp_ns("2024-01-15T10:30:00Z"));
        assert_eq!(fill.instrument_id, instrument_id);
        assert_eq!(fill.last_qty, Quantity::from("1"));
        assert_eq!(fill.trade_id, TradeId::from("1111-11111-111111"));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_quote_market_recovery_normalizes_base_units_after_terminal_totals(
        #[values(false, true)] known: bool,
        #[values(false, true)] snapshot: bool,
        #[values(false, true)] partial: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        setup_market_recovery(
            &mut spec,
            &node,
            true,
            known.then_some(OrderStatus::Accepted),
        );
        let final_order = spec.state.lock().order.clone();
        let final_fills = spec.state.lock().fills.clone();

        if partial {
            {
                let mut state = spec.state.lock();
                state.order["order"]["status"] = "OPEN".into();
                state.order["order"]["filled_size"] = "0.4".into();
                state.order["order"]["average_filled_price"] = "100".into();
                state.fills["fills"].as_array_mut().unwrap().remove(0);
            }

            let mut update = make_user_order_update("0.4", "0", "100", "0.04", CbStatus::Open);
            update.order_type = CbType::Market;
            spec.recovery.handle_update(make_carrier(update)).await;
            assert!(spec.rx.try_recv().is_err());
            assert_eq!(spec.recovery.pending.lock().len(), 1);
        }

        {
            let mut state = spec.state.lock();
            state.order = final_order;
            state.fills = final_fills;
        }

        let mut update = make_user_order_update("1", "0", "112", "0.10", CbStatus::Filled);
        update.order_type = CbType::Market;
        spec.recovery
            .handle_update(make_carrier_with_kind(update, snapshot))
            .await;
        spec.apply(&node);
        let before = node
            .kernel()
            .cache
            .borrow()
            .order(&ClientOrderId::from("client-1"))
            .unwrap()
            .event_count();
        spec.recovery.retry().await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        let positions = cache.positions_refs(None, None, None, None, None);
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), Quantity::from("1.00000000"));
        assert_eq!(order.filled_qty(), Quantity::from("1.00000000"));
        assert!(!order.is_quote_quantity());
        assert_eq!(
            order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
            vec![TradeId::from("trade-alpha"), TradeId::from("trade-beta")]
        );
        assert_eq!(order.event_count(), before);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.00000000"));
        assert_eq!(positions[0].avg_px_open, Decimal::from(112));
        assert_eq!(positions[0].commissions(), vec![Money::from("0.10 USD")]);
    }

    #[rstest]
    #[case::quote(true)]
    #[case::base(false)]
    #[tokio::test]
    async fn test_quote_market_recovery_late_update_before_cache_applies(
        #[case] quote_quantity: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        setup_market_recovery(
            &mut spec,
            &node,
            quote_quantity,
            Some(OrderStatus::Accepted),
        );

        let mut other = make_user_order_update("0", "1", "0", "0", CbStatus::Open);
        other.order_id = "venue-2".into();
        other.client_order_id = "client-2".into();
        other.order_type = CbType::Market;

        spec.recovery.retry().await;
        assert_eq!(spec.state.lock().requests.len(), 4);
        // This message dispatches the pending reports while the engine queue is still undrained.
        spec.receive(make_carrier(other.clone())).await;
        assert_eq!(spec.state.lock().requests.len(), 4);
        spec.apply(&node);

        let closed = market_recovery_update("1", "0", CbStatus::Filled);
        spec.receive(closed).await;
        spec.receive(make_carrier(other)).await;
        spec.apply(&node);

        assert_eq!(spec.state.lock().requests.len(), 4);
        assert_eq!(
            market_recovery_events(&node),
            expected_market_recovery_events(quote_quantity, false),
        );
        assert_market_recovery_qty(&node, "1", "1");
    }

    #[tokio::test]
    async fn test_quote_market_recovery_timer_discovers_submitted_order() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        setup_market_recovery(&mut spec, &node, true, Some(OrderStatus::Submitted));

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let process = spec.recovery.process(
            rx,
            Duration::from_secs(3_600),
            get_atomic_clock_realtime(),
            false,
        );

        let drain = async {
            let mut deliveries = Vec::new();
            for _ in 0..4 {
                deliveries.push(spec.rx.recv().await.unwrap());
            }

            for delivery in deliveries {
                process_event(&node, delivery);
            }

            drop(tx);
        };

        let recovery = Box::pin(async {
            tokio::join!(process, drain);
        });

        tokio::time::timeout(Duration::from_secs(10), recovery)
            .await
            .expect("timer discovery completes");

        spec.apply(&node);
        spec.receive(market_recovery_update("1", "0", CbStatus::Filled))
            .await;
        spec.apply(&node);

        assert_eq!(spec.state.lock().requests.len(), 4);
        assert_eq!(
            market_recovery_events(&node),
            expected_market_recovery_events(true, true),
        );
        assert_market_recovery_qty(&node, "1", "1");
    }

    #[tokio::test]
    async fn test_quote_market_recovery_retries_failed_conversion_send() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        setup_market_recovery(&mut spec, &node, true, Some(OrderStatus::Accepted));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        spec.recovery.emitter.set_sender(tx);

        spec.recovery.retry().await;
        assert_eq!(spec.recovery.pending.lock().len(), 1);
        assert_eq!(market_recovery_events(&node).len(), 2);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        spec.recovery.emitter.set_sender(tx);
        spec.rx = rx;
        spec.recovery.retry().await;
        spec.apply(&node);

        assert_eq!(
            market_recovery_events(&node),
            expected_market_recovery_events(true, false),
        );
        assert_market_recovery_qty(&node, "1", "1");
    }

    enum RestartQueue {
        Reuse,
        ReuseApplied,
        ReplaceDiscarded,
        ReplaceOpen,
        ReplaceApplied,
    }

    #[rstest]
    #[case::reuse(RestartQueue::Reuse)]
    #[case::reuse_applied(RestartQueue::ReuseApplied)]
    #[case::replace_discarded(RestartQueue::ReplaceDiscarded)]
    #[case::replace_open(RestartQueue::ReplaceOpen)]
    #[case::replace_applied(RestartQueue::ReplaceApplied)]
    #[tokio::test]
    async fn test_quote_market_recovery_restarts_with_execution_queue(#[case] queue: RestartQueue) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        setup_market_recovery(&mut spec, &node, true, Some(OrderStatus::Accepted));

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        spec.rx = rx;
        replace_exec_event_sender(tx);
        spec.client.as_mut().unwrap().start().unwrap();
        spec.recovery.retry().await;
        assert_eq!(spec.rx.len(), 3);
        spec.client.as_mut().unwrap().stop().unwrap();

        let applied = matches!(
            queue,
            RestartQueue::ReuseApplied | RestartQueue::ReplaceApplied
        );

        if applied {
            let event = spec.rx.try_recv().unwrap();
            assert!(matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::Updated(_))
            ));
            process_event(&node, event);
        }

        let previous_rx = if matches!(queue, RestartQueue::Reuse | RestartQueue::ReuseApplied) {
            None
        } else {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            replace_exec_event_sender(tx);

            let previous_rx = std::mem::replace(&mut spec.rx, rx);
            (!matches!(queue, RestartQueue::ReplaceDiscarded)).then_some(previous_rx)
        };

        spec.client.as_mut().unwrap().start().unwrap();
        spec.recovery.retry().await;
        spec.apply(&node);

        if let Some(previous_rx) = previous_rx {
            assert_eq!(previous_rx.len(), if applied { 2 } else { 3 });
        }

        assert_eq!(
            market_recovery_events(&node),
            expected_market_recovery_events(true, false),
        );
        assert_market_recovery_qty(&node, "1", "1");
    }

    #[rstest]
    #[case::unbound_response("")]
    #[case::identified_response("client-1")]
    #[tokio::test]
    async fn test_quote_market_recovery_corrects_qty_after_queued_fills_close(
        #[case] rest_client_id: &str,
        #[values(false, true)] fills_close_during_read: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        setup_market_recovery(&mut spec, &node, true, Some(OrderStatus::Accepted));
        spec.state.lock().order["order"]["client_order_id"] = rest_client_id.into();
        spec.recovery.retry().await;

        let gate = Arc::new(ReadGate::default());

        {
            let mut state = spec.state.lock();
            state.order_gate = Some(Arc::clone(&gate));
            state.order["order"]["filled_size"] = "1.5".into();
            let mut third = state.fills["fills"][0].clone();
            third["trade_id"] = "trade-gamma".into();
            third["size"] = "60".into();
            state.fills["fills"].as_array_mut().unwrap().push(third);
        }

        let recovery = &spec.recovery;
        let rx = &mut spec.rx;
        let carrier = market_recovery_update("1.5", "0", CbStatus::Filled);

        let release_read = async {
            gate.started.notified().await;

            if fills_close_during_read {
                for _ in 0..3 {
                    process_event(&node, rx.try_recv().unwrap());
                }

                assert_market_recovery_qty(&node, "1", "1");
            }

            gate.released.notify_one();
        };

        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(recovery.handle_update(carrier), release_read);
        })
        .await
        .expect("revised order read completes");

        let mut fills = Vec::new();

        while let Ok(event) = spec.rx.try_recv() {
            if let ExecutionEvent::Report(ExecutionReport::Fill(report)) = &event {
                if report.trade_id == TradeId::from("trade-gamma") {
                    assert_market_recovery_qty(&node, "1.5", "1");
                }

                fills.push((report.trade_id, report.last_qty, report.client_order_id));
            }

            process_event(&node, event);
        }

        let client_id = (!rest_client_id.is_empty()).then(|| ClientOrderId::from(rest_client_id));

        let first = (
            TradeId::from("trade-alpha"),
            Quantity::from("0.4"),
            client_id,
        );

        let second = (
            TradeId::from("trade-beta"),
            Quantity::from("0.6"),
            client_id,
        );

        let revised = (
            TradeId::from("trade-gamma"),
            Quantity::from("0.5"),
            client_id,
        );

        if fills_close_during_read {
            assert_eq!(fills, [first, second, revised]);
        } else {
            assert_eq!(fills, [first, second, first, second, revised]);
        }

        let mut expected = expected_market_recovery_events(true, false);
        expected.push((
            OrderEventType::Updated,
            Some(Quantity::from("1.5")),
            Some(false),
            None,
        ));
        assert_eq!(market_recovery_events(&node), expected);
        // The model already declines new trade IDs after a normal Filled transition.
        assert_market_recovery_qty(&node, "1.5", "1");
    }

    #[tokio::test]
    async fn test_quote_market_recovery_ignores_late_nonterminal_channel_qty() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        setup_market_recovery(&mut spec, &node, true, Some(OrderStatus::Accepted));
        spec.state.lock().order["order"]["client_order_id"] = "".into();
        spec.recovery.retry().await;
        process_event(&node, spec.rx.try_recv().unwrap());
        process_event(&node, spec.rx.try_recv().unwrap());

        spec.receive(market_recovery_update("0.4", "72", CbStatus::Open))
            .await;
        spec.apply(&node);

        assert_eq!(
            market_recovery_events(&node),
            expected_market_recovery_events(true, false),
        );
        assert_market_recovery_qty(&node, "1", "1");
    }

    #[rstest]
    #[case::venue_order_id("venue-2", "BTC-USD.COINBASE", OrderSide::Buy)]
    #[case::instrument("venue-1", "ETH-USD.COINBASE", OrderSide::Buy)]
    #[case::side("venue-1", "BTC-USD.COINBASE", OrderSide::Sell)]
    #[tokio::test]
    async fn test_quote_market_recovery_rejects_correction_for_different_identity(
        #[case] venue_order_id: &str,
        #[case] instrument_id: &str,
        #[case] side: OrderSide,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        setup_market_recovery(&mut spec, &node, true, Some(OrderStatus::Accepted));
        spec.recovery.retry().await;
        spec.apply(&node);

        let id = VenueOrderId::from("venue-1");
        let mut report = spec.recovery.published.lock().await[&id].clone();
        report.venue_order_id = VenueOrderId::from(venue_order_id);
        report.instrument_id = InstrumentId::from(instrument_id);
        report.order_side = Some(side);
        report.quantity = Quantity::from("1.5");
        report.filled_qty = Quantity::from("1.5");
        spec.recovery
            .lifecycle
            .lock()
            .closed
            .insert(report.venue_order_id);

        spec.recovery
            .publish(
                spec.recovery.lifecycle.lock(),
                &[RecoveryReport::status_only(report)],
            )
            .unwrap();
        assert!(spec.rx.try_recv().is_err());
        assert_market_recovery_qty(&node, "1", "1");
    }

    fn setup_market_recovery(
        spec: &mut RecoverySpec,
        node: &LiveNode,
        quote_quantity: bool,
        status: Option<OrderStatus>,
    ) {
        let quantity = if quote_quantity { "112" } else { "1" };

        let size = if quote_quantity {
            "quote_size"
        } else {
            "base_size"
        };

        {
            let mut state = spec.state.lock();
            state.order["order"]["order_type"] = "MARKET".into();
            state.order["order"]["time_in_force"] = "IMMEDIATE_OR_CANCEL".into();
            state.order["order"]["order_configuration"] =
                json!({"market_market_ioc": {size: quantity}});
            state.order["order"]["size_in_quote"] = quote_quantity.into();

            if quote_quantity {
                state.fills["fills"][0]["size_in_quote"] = true.into();
                state.fills["fills"][0]["size"] = "72".into();
                state.fills["fills"][1]["size_in_quote"] = true.into();
                state.fills["fills"][1]["size"] = "40".into();
            }
        }

        let Some(status) = status else {
            spec.attach(node);
            return;
        };

        let mut order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRATEGY-007"))
            .instrument_id(InstrumentId::from("BTC-USD.COINBASE"))
            .client_order_id(ClientOrderId::from("client-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(if quote_quantity {
                "112.00"
            } else {
                "1.00000000"
            }))
            .quote_quantity(quote_quantity)
            .time_in_force(TimeInForce::Ioc)
            .build();

        let ts = UnixNanos::from(1);

        let event = {
            let lifecycle = spec.recovery.lifecycle.lock();
            let factory = &lifecycle.factory;
            if status == OrderStatus::Submitted {
                factory.generate_order_submitted(&order, ts, None)
            } else {
                factory.generate_order_accepted(&order, VenueOrderId::from("venue-1"), ts, ts, None)
            }
        };

        order.apply(event).unwrap();
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        spec.recovery
            .order_contexts
            .lock()
            .insert("client-1".into(), OrderContext::default());
        spec.attach(node);
    }

    fn market_recovery_update(cumulative: &str, leaves: &str, status: CbStatus) -> UserOrderUpdate {
        let mut update = make_user_order_update(cumulative, leaves, "112", "0.10", status);
        update.order_type = CbType::Market;
        make_carrier(update)
    }

    type MarketRecoveryEvent = (
        OrderEventType,
        Option<Quantity>,
        Option<bool>,
        Option<TradeId>,
    );

    fn market_recovery_events(node: &LiveNode) -> Vec<MarketRecoveryEvent> {
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        order
            .events_ref()
            .iter()
            .map(|event| match event {
                OrderEventAny::Initialized(event) => (
                    OrderEventType::Initialized,
                    Some(event.quantity),
                    Some(event.quote_quantity),
                    None,
                ),
                OrderEventAny::Updated(event) => (
                    OrderEventType::Updated,
                    Some(event.quantity),
                    Some(event.is_quote_quantity),
                    None,
                ),
                OrderEventAny::Filled(event) => (
                    OrderEventType::Filled,
                    Some(event.last_qty),
                    None,
                    Some(event.trade_id),
                ),
                _ => (event.event_type(), None, None, None),
            })
            .collect()
    }

    fn expected_market_recovery_events(
        quote_quantity: bool,
        submitted: bool,
    ) -> Vec<MarketRecoveryEvent> {
        let quantity = if quote_quantity { "112" } else { "1" };
        let mut events = vec![(
            OrderEventType::Initialized,
            Some(Quantity::from(quantity)),
            Some(quote_quantity),
            None,
        )];

        if submitted {
            events.push((OrderEventType::Submitted, None, None, None));
        }

        events.push((OrderEventType::Accepted, None, None, None));
        if quote_quantity {
            events.push((
                OrderEventType::Updated,
                Some(Quantity::from("1")),
                Some(false),
                None,
            ));
        }

        events.extend([
            (
                OrderEventType::Filled,
                Some(Quantity::from("0.4")),
                None,
                Some(TradeId::from("trade-alpha")),
            ),
            (
                OrderEventType::Filled,
                Some(Quantity::from("0.6")),
                None,
                Some(TradeId::from("trade-beta")),
            ),
        ]);
        events
    }

    fn assert_market_recovery_qty(node: &LiveNode, qty: &str, filled: &str) {
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), Quantity::from(qty));
        assert_eq!(order.filled_qty(), Quantity::from(filled));
        assert!(!order.is_quote_quantity());
    }

    #[rstest]
    #[case::limit(GTD_LIMIT, "38052.16", None)]
    #[case::stop_limit(GTD_STOP_LIMIT, "60684.84", Some("60203.22"))]
    #[tokio::test]
    async fn test_external_gtd_update_caches_order_with_rest_expiry(
        #[case] payloads: (&str, &str, &str),
        #[case] price: &str,
        #[case] trigger_price: Option<&str>,
        #[values(false, true)] is_snapshot: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let (carrier, expire_time) = setup_external_gtd(&spec, &node, payloads, is_snapshot);

        spec.recovery.handle_update(carrier.clone()).await;
        let mut reports = spec.reports();
        apply_recovery_reports(&node, &reports);
        spec.recovery.handle_update(carrier.clone()).await;
        reports.extend(spec.reports());

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        assert_eq!(reports.len(), 4);

        for report in &reports {
            let ExecutionReport::Order(report) = report else {
                panic!("expected order report, was {report:?}");
            };

            assert_eq!(report.expire_time, Some(expire_time));
        }

        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.time_in_force(), TimeInForce::Gtd);
        assert_eq!(order.expire_time(), Some(expire_time));
        assert_eq!(order.order_type(), carrier.report.order_type);
        assert_eq!(order.quantity(), Quantity::from("0.00004000"));
        assert_eq!(order.price(), Some(Price::from(price)));
        assert_eq!(order.trigger_price(), trigger_price.map(Price::from));
        assert_eq!(spec.state.lock().requests.len(), 1);
    }

    // The REST parser returns no expiry for every case except the Unix epoch, which it returns as zero
    #[rstest]
    #[case::absent(None, None)]
    #[case::empty(Some(""), None)]
    #[case::invalid(Some("not-a-time"), None)]
    #[case::year_one(Some("0001-01-01T00:00:00Z"), None)]
    #[case::epoch(Some("1970-01-01T00:00:00Z"), Some(UnixNanos::default()))]
    #[tokio::test]
    async fn test_external_gtd_update_waits_for_usable_rest_expiry(
        #[case] end_time: Option<&str>,
        #[case] parsed: Option<UnixNanos>,
        #[values(GTD_LIMIT, GTD_STOP_LIMIT)] payloads: (&str, &str, &str),
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let (carrier, expire_time) = setup_external_gtd(&spec, &node, payloads, false);
        let usable = spec.state.lock().order.clone();

        {
            let mut state = spec.state.lock();
            let configuration = state.order["order"]["order_configuration"]
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap()
                .as_object_mut()
                .unwrap();

            match end_time {
                Some(end_time) => configuration.insert("end_time".into(), end_time.into()),
                None => configuration.remove("end_time"),
            };
        }

        let rest_report = spec
            .recovery
            .http_client
            .request_order_status_report(
                AccountId::from("COINBASE-001"),
                None,
                Some(carrier.report.venue_order_id),
            )
            .await
            .unwrap();
        spec.state.lock().requests.clear();

        spec.recovery.handle_update(carrier.clone()).await;
        let unusable = spec.reports();
        spec.state.lock().order = usable;
        spec.recovery.handle_update(carrier).await;
        apply_recovery_reports(&node, &spec.reports());

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        assert_eq!(rest_report.expire_time, parsed);
        assert!(unusable.is_empty());
        assert_eq!(order.expire_time(), Some(expire_time));
        assert_eq!(spec.state.lock().requests.len(), 2);
    }

    #[rstest]
    #[case::limit(GTD_LIMIT)]
    #[case::stop_limit(GTD_STOP_LIMIT)]
    #[tokio::test]
    async fn test_external_gtd_update_retries_failed_rest_read(
        #[case] payloads: (&str, &str, &str),
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let (carrier, expire_time) = setup_external_gtd(&spec, &node, payloads, false);

        spec.state.lock().fail_order = true;
        spec.recovery.handle_update(carrier.clone()).await;
        let failed = spec.reports();
        spec.state.lock().fail_order = false;
        spec.recovery.handle_update(carrier).await;
        apply_recovery_reports(&node, &spec.reports());

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        assert!(failed.is_empty());
        assert_eq!(order.expire_time(), Some(expire_time));
        assert_eq!(spec.state.lock().requests.len(), 2);
    }

    // An unknown channel time in force parses as GTC, so those updates publish GTC reports with no expiry
    #[rstest]
    #[tokio::test]
    async fn test_external_gtd_update_reads_rest_after_unknown_time_in_force(
        #[values(false, true)] rest_omits_time_in_force: bool,
        #[values(GTD_LIMIT, GTD_STOP_LIMIT)] payloads: (&str, &str, &str),
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let (carrier, expire_time) = setup_external_gtd(&spec, &node, payloads, false);
        let usable = spec.state.lock().order.clone();

        {
            let mut state = spec.state.lock();
            let order = state.order["order"].as_object_mut().unwrap();

            for configuration in order["order_configuration"]
                .as_object_mut()
                .unwrap()
                .values_mut()
            {
                configuration.as_object_mut().unwrap().remove("end_time");
            }

            if rest_omits_time_in_force {
                order.remove("time_in_force");
            }
        }

        let mut update = *carrier.update.clone();
        update.time_in_force = CbTif::Unknown;
        let unknown = make_carrier_with_instrument(update, carrier.instrument.clone(), false);
        let mut published = Vec::new();
        let mut requests = Vec::new();

        for (carrier, order) in [
            (unknown.clone(), None),
            (unknown, None),
            (carrier.clone(), None),
            (carrier, Some(usable)),
        ] {
            if let Some(order) = order {
                spec.state.lock().order = order;
            }

            spec.recovery.handle_update(carrier).await;
            published.push(
                spec.reports()
                    .into_iter()
                    .map(|report| match report {
                        ExecutionReport::Order(report) => {
                            (report.time_in_force, report.expire_time)
                        }
                        other => panic!("expected order report, was {other:?}"),
                    })
                    .collect::<Vec<_>>(),
            );
            requests.push(spec.state.lock().requests.len());
        }

        assert_eq!(
            published,
            vec![
                vec![(TimeInForce::Gtc, None); 2],
                vec![(TimeInForce::Gtc, None); 2],
                vec![],
                vec![(TimeInForce::Gtd, Some(expire_time)); 2],
            ]
        );
        assert_eq!(requests, vec![1, 1, 2, 3]);
    }

    #[rstest]
    #[case::gtc(CbTif::GoodUntilCancelled, None)]
    #[case::gtd(
        CbTif::GoodUntilDateTime,
        Some(UnixNanos::from(4_000_000_000_000_000_000))
    )]
    fn test_own_order_report_carries_expiry_for_gtd_only(
        #[case] time_in_force: CbTif,
        #[case] expire_time: Option<UnixNanos>,
    ) {
        let mut update = make_user_order_update("0", "1.0", "0", "0", CbStatus::Open);
        update.time_in_force = time_in_force;
        let carrier = make_carrier(update);
        let mut expected = *carrier.report.clone();
        expected.price = Some(Price::from("100.00"));
        expected.expire_time = expire_time;
        let context = OrderContext {
            expire_time: Some(UnixNanos::from(4_000_000_000_000_000_000)),
            ..make_limit_context()
        };

        let report = prepare_user_order_report(carrier, Some(context));

        assert_eq!(report, Some(expected));
    }

    #[tokio::test]
    async fn test_external_gtc_update_reads_rest_once() {
        let mut spec = RecoverySpec::new().await;
        let update = make_user_order_update("0", "1.0", "0", "0", CbStatus::Open);
        let mut expected = *make_carrier(update.clone()).report;
        expected.price = Some(Price::from("10000.00"));

        for _ in 0..2 {
            spec.recovery
                .handle_update(make_carrier(update.clone()))
                .await;
            let reports = spec.reports();

            assert_eq!(reports.len(), 2);

            for report in reports {
                let ExecutionReport::Order(report) = report else {
                    panic!("expected order report, was {report:?}");
                };

                expected.report_id = report.report_id;
                assert_eq!(*report, expected);
            }
        }

        assert_eq!(spec.state.lock().requests.len(), 1);
    }

    #[rstest]
    #[case::canceled(CANCELED, "CANCELLED", OrderStatus::Canceled, "User requested cancel")]
    #[case::expired(EXPIRED, "EXPIRED", OrderStatus::Expired, "Order expired")]
    #[case::rejected(CANCELED, "FAILED", OrderStatus::Rejected, "Order would be post-only")]
    #[tokio::test]
    async fn test_external_terminal_recovery_carries_venue_reason(
        #[case] (user_message, rest_order): (&str, &str),
        #[case] status: &str,
        #[case] expected: OrderStatus,
        #[case] reason: &str,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let carrier = setup_external_order(&spec, &node, user_message, rest_order, false);
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = status.into();
            if expected == OrderStatus::Rejected {
                state.order["order"]["reject_message"] = reason.into();
            }
            state.fills["fills"].as_array_mut().unwrap().clear();
        }

        spec.recovery.handle_update(carrier).await;
        let reports = spec.reports();
        apply_recovery_reports(&node, &reports);

        let [ExecutionReport::Order(first), ExecutionReport::Order(last)] = reports.as_slice()
        else {
            panic!("expected two order reports, was {reports:?}");
        };

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        let events = order.events();
        assert_eq!(last.order_status, expected);
        assert_eq!(last.cancel_reason.as_deref(), Some(reason));
        assert_eq!(order.status(), expected);

        if expected == OrderStatus::Rejected {
            assert_eq!(first.order_status, OrderStatus::Rejected);
            assert_eq!(first.cancel_reason.as_deref(), Some(reason));
        } else {
            assert_eq!(first.order_status, OrderStatus::Accepted);
            assert_eq!(first.cancel_reason, None);
        }

        match events.as_slice() {
            [
                OrderEventAny::Initialized(_),
                OrderEventAny::Accepted(_),
                OrderEventAny::Canceled(event),
            ] => assert_eq!(event.reason, Some(Ustr::from(reason))),
            [
                OrderEventAny::Initialized(_),
                OrderEventAny::Accepted(_),
                OrderEventAny::Expired(_),
            ] => assert_eq!(expected, OrderStatus::Expired),
            [
                OrderEventAny::Initialized(_),
                OrderEventAny::Rejected(event),
            ] => {
                assert_eq!(event.reason, Ustr::from(reason));
                assert!(event.due_post_only);
            }
            other => panic!("unexpected events: {other:?}"),
        }
    }

    #[rstest]
    #[case::canceled(
        CANCELED,
        OrderStatus::Canceled,
        "Canceled",
        "2026-12-28T11:56:46.280453Z",
        "2026-12-28T11:56:48.213607271Z"
    )]
    #[case::expired(
        EXPIRED,
        OrderStatus::Expired,
        "Expired",
        "2026-12-28T11:53:29.249842Z",
        "2026-12-28T11:54:44.143281111Z"
    )]
    #[tokio::test]
    async fn test_terminal_recovery_uses_first_channel_time(
        #[case] (user_message, rest_order): (&str, &str),
        #[case] status: OrderStatus,
        #[case] event_type: &str,
        #[case] ts_created: &str,
        #[case] ts_closed: &str,
        #[values(false, true)] tracked: bool,
        #[values(false, true)] rest_fails: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let first = setup_external_order(&spec, &node, user_message, rest_order, false);
        let repeated = with_frame_time(&first, "2026-12-28T11:59:00Z");
        spec.state.lock().fills["fills"] = serde_json::Value::Array(Vec::new());

        if tracked {
            track_order(&mut spec, &node, make_tracked_limit("0.00004000"));
        }

        spec.state.lock().fail_order = rest_fails;
        spec.receive(first).await;
        if rest_fails {
            spec.receive(repeated.clone()).await;
            assert_eq!(spec.recovery.pending.lock().len(), 1);
            spec.state.lock().fail_order = false;
            spec.recovery.retry().await;
        }

        let expected = vec![
            ("Accepted".to_string(), timestamp_ns(ts_created)),
            (event_type.to_string(), timestamp_ns(ts_closed)),
        ];

        for _ in 0..2 {
            if tracked {
                spec.apply(&node);
            } else {
                let reports = spec.reports();
                apply_recovery_reports(&node, &reports);
                assert_eq!(
                    terminal_times(&reports),
                    vec![(status, timestamp_ns(ts_closed))]
                );
            }

            assert_eq!(event_times(&node), expected);
            spec.receive(repeated.clone()).await;
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_partial_fill_cancel_keeps_channel_time_across_polls(
        #[values(false, true)] tracked: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let first = setup_partial_cancel(&spec, &node);
        let ts_closed = first.ts_event;

        if tracked {
            track_order(&mut spec, &node, make_tracked_limit("0.00004000"));
        }

        let mut partial = with_frame_time(&first, "2026-12-28T11:56:47.500Z");
        partial.report.order_status = OrderStatus::PartiallyFilled;
        partial.update.status = CbStatus::Open;
        let repeated = with_frame_time(&first, "2026-12-28T11:59:00Z");

        spec.state.lock().fail_order = true;
        spec.receive(partial).await;
        assert_eq!(spec.recovery.pending.lock().len(), 1);
        spec.state.lock().fail_order = false;

        // The repeated frame and the poll arrive before the engine applies the fills
        spec.receive(first).await;
        spec.receive(repeated).await;
        spec.recovery.retry().await;

        if tracked {
            spec.apply(&node);
        } else {
            let reports = spec.reports();
            apply_recovery_reports(&node, &reports);
            assert_eq!(
                terminal_times(&reports),
                vec![(OrderStatus::Canceled, ts_closed); 3]
            );
        }

        let expected = vec![
            (
                "Accepted".to_string(),
                timestamp_ns("2026-12-28T11:56:46.280453Z"),
            ),
            (
                "Filled".to_string(),
                timestamp_ns("2026-12-28T11:56:47.100Z"),
            ),
            ("Canceled".to_string(), ts_closed),
        ];
        assert_eq!(event_times(&node), expected);

        spec.recovery.retry().await;
        spec.apply(&node);
        assert_eq!(event_times(&node), expected);
    }

    #[rstest]
    #[tokio::test]
    async fn test_skipped_cancel_keeps_channel_time_for_late_fill(
        #[values(false, true)] tracked: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let first = setup_partial_cancel(&spec, &node);
        let venue_order_id = first.report.venue_order_id;
        let ts_closed = first.ts_event;
        let repeated = with_frame_time(&first, "2026-12-28T11:59:00Z");

        if tracked {
            track_order(&mut spec, &node, make_tracked_limit("0.00004000"));
        } else {
            spec.attach(&node);
        }

        spec.receive(first).await;
        spec.apply(&node);
        let mut expected = vec![
            (
                "Accepted".to_string(),
                timestamp_ns("2026-12-28T11:56:46.280453Z"),
            ),
            (
                "Filled".to_string(),
                timestamp_ns("2026-12-28T11:56:47.100Z"),
            ),
            ("Canceled".to_string(), ts_closed),
        ];
        assert_eq!(event_times(&node), expected);

        spec.state.lock().requests.clear();
        spec.recovery.retry().await;
        assert_eq!(spec.state.lock().requests.len(), 2);
        assert!(spec.rx.try_recv().is_err());

        spec.receive(repeated).await;
        spec.apply(&node);
        assert_eq!(event_times(&node), expected);
        assert_eq!(spec.state.lock().requests.len(), 2);

        set_rest_fills(
            &spec,
            &["2026-12-28T11:56:47.100Z", "2026-12-28T11:56:47.200Z"],
        );
        spec.recovery.retry().await;
        spec.apply(&node);
        expected.push((
            "Filled".to_string(),
            timestamp_ns("2026-12-28T11:56:47.200Z"),
        ));
        assert_eq!(event_times(&node), expected);

        let published = spec.recovery.published.lock().await;
        let report = &published[&venue_order_id];
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.filled_qty, Quantity::from("0.00002000"));
        assert_eq!(report.ts_last, ts_closed);
    }

    #[rstest]
    #[case::timer(None, "CANCELLED", OrderStatus::Canceled)]
    #[case::snapshot(Some(("CANCELLED", true, false)), "CANCELLED", OrderStatus::Canceled)]
    #[case::no_frame_time(Some(("CANCELLED", false, true)), "CANCELLED", OrderStatus::Canceled)]
    #[case::other_close(Some(("CANCELLED", false, false)), "EXPIRED", OrderStatus::Expired)]
    #[case::canceled_then_filled(Some(("CANCELLED", false, false)), "FILLED", OrderStatus::Filled)]
    #[case::filled(Some(("FILLED", false, false)), "FILLED", OrderStatus::Filled)]
    #[case::partial_then_canceled(Some(("OPEN", false, false)), "CANCELLED", OrderStatus::Canceled)]
    #[tokio::test]
    async fn test_terminal_recovery_keeps_rest_time(
        #[case] frame: Option<(&str, bool, bool)>,
        #[case] rest_status: &str,
        #[case] expected: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let mut carrier = setup_partial_cancel(&spec, &node);
        spec.state.lock().order["order"]["status"] = rest_status.into();

        if expected == OrderStatus::Filled {
            set_rest_fills(&spec, &["2026-12-28T11:56:47.100Z"; 4]);
        }

        if let Some((status, is_snapshot, is_local_time)) = frame {
            let mut update = *carrier.update.clone();
            update.status = serde_json::from_value(status.into()).unwrap();
            let ts_event = carrier.ts_event;
            carrier = make_carrier_with_instrument(update, carrier.instrument, is_snapshot);
            carrier.report.ts_last = ts_event;
            carrier.ts_event = ts_event;

            if is_local_time {
                carrier.ts_init = ts_event;
            }

            spec.receive(carrier).await;
        } else {
            spec.recovery.retry().await;
        }

        assert_eq!(
            terminal_times(&spec.reports()),
            vec![(expected, timestamp_ns("2026-12-28T11:56:47.100Z"))]
        );
    }

    #[tokio::test]
    async fn test_cancel_keeps_later_rest_fill_time() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let carrier = setup_partial_cancel(&spec, &node);
        set_rest_fills(
            &spec,
            &["2026-12-28T11:56:47.100Z", "2026-12-28T11:56:49.500Z"],
        );

        let repeated = with_frame_time(&carrier, "2026-12-28T11:56:49.700Z");
        spec.receive(carrier).await;
        spec.receive(repeated).await;

        assert_eq!(
            terminal_times(&spec.reports()),
            vec![
                (
                    OrderStatus::Canceled,
                    timestamp_ns("2026-12-28T11:56:49.500Z")
                );
                2
            ]
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_channel_time_survives_open_rest_target(#[values(false, true)] rest_open: bool) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let carrier = setup_partial_cancel(&spec, &node);
        let ts_closed = carrier.ts_event;
        set_rest_fills(
            &spec,
            &["2026-12-28T11:56:47.100Z", "2026-12-28T11:56:47.200Z"],
        );
        let mut open = (*carrier.report).clone();
        open.order_status = OrderStatus::PartiallyFilled;
        open.filled_qty = Quantity::from("0.00002000");

        if rest_open {
            spec.state.lock().order["order"]["status"] = "OPEN".into();
        }

        let pending = Arc::clone(&spec.recovery.pending);
        spec.state.lock().on_discovery = Some(Box::new(move || {
            pending.lock().insert(open.venue_order_id, open);
        }));

        spec.receive(carrier).await;
        spec.state.lock().order["order"]["status"] = "CANCELLED".into();
        spec.recovery.retry().await;

        let mut times = terminal_times(&spec.reports());
        times.dedup();
        assert_eq!(times, vec![(OrderStatus::Canceled, ts_closed)]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_waiting_cancel_keeps_channel_time_when_query_publishes(
        #[values(false, true)] tracked: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let last = setup_canceled_order(&spec, &node);
        let ts_closed = last.ts_event;
        let first = add_canceled_order(&spec, &last, 1);

        if tracked {
            track_order(&mut spec, &node, make_tracked_limit("0.00004000"));
        } else {
            spec.attach(&node);
        }

        let gate = Arc::new(ReadGate::default());
        spec.state.lock().discovery_gate = Some(Arc::clone(&gate));
        let client = spec.client.take().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for carrier in [first, last.clone()] {
            tx.send(NautilusWsMessage::UserOrder(Box::new(carrier)))
                .unwrap();
        }

        let mut published = Vec::new();

        let query = async {
            gate.started.notified().await;
            client.query_order(make_query(&last)).unwrap();
            client.await_pending_tasks().await.unwrap();

            while let Ok(event) = spec.rx.try_recv() {
                published.push(event);
            }

            gate.released.notify_one();
            drop(tx);
        };

        Box::pin(run_until_closed(&spec.recovery, rx, query)).await;

        if tracked {
            for event in published {
                process_event(&node, event);
            }

            spec.apply(&node);
            assert_eq!(
                event_times(&node),
                vec![
                    (
                        "Accepted".to_string(),
                        timestamp_ns("2026-12-28T11:56:46.280453Z")
                    ),
                    ("Canceled".to_string(), ts_closed),
                ]
            );
        } else {
            let times = close_times(published);
            assert_eq!(
                times.get(&last.report.venue_order_id),
                Some(&vec![(OrderStatus::Canceled, ts_closed)])
            );
        }
    }

    #[tokio::test]
    async fn test_waiting_cancel_keeps_channel_time_when_timer_publishes() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let carrier = setup_partial_cancel(&spec, &node);
        let ts_closed = carrier.ts_event;
        let gate = Arc::new(ReadGate::default());
        spec.state.lock().discovery_gate = Some(Arc::clone(&gate));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let send = async {
            gate.started.notified().await;
            assert!(spec.recovery.pending.lock().is_empty());
            tx.send(NautilusWsMessage::UserOrder(Box::new(carrier)))
                .unwrap();
            drop(tx);
            gate.released.notify_one();
        };

        Box::pin(run_until_closed(&spec.recovery, rx, send)).await;

        // The timer and the message each publish the close
        assert_eq!(
            terminal_times(&spec.reports()),
            vec![(OrderStatus::Canceled, ts_closed); 2]
        );
    }

    #[tokio::test]
    async fn test_cancel_burst_keeps_each_channel_time() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let last = setup_canceled_order(&spec, &node);
        let mut carriers: Vec<_> = (1..=4)
            .map(|index| add_canceled_order(&spec, &last, index))
            .collect();
        carriers.push(last);
        let expected: AHashMap<_, _> = carriers
            .iter()
            .map(|carrier| (carrier.report.venue_order_id, carrier.ts_event))
            .collect();

        spec.attach(&node);
        let gate = Arc::new(ReadGate::default());
        spec.state.lock().discovery_gate = Some(Arc::clone(&gate));
        let client = spec.client.take().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        for carrier in &carriers {
            let repeated = with_frame_time(carrier, "2026-12-28T11:59:00Z");
            for carrier in [carrier.clone(), repeated] {
                tx.send(NautilusWsMessage::UserOrder(Box::new(carrier)))
                    .unwrap();
            }
        }

        let query = async {
            gate.started.notified().await;

            for carrier in &carriers[1..] {
                client.query_order(make_query(carrier)).unwrap();
            }

            client.await_pending_tasks().await.unwrap();
            gate.released.notify_one();
            drop(tx);
        };

        Box::pin(run_until_closed(&spec.recovery, rx, query)).await;

        let mut events = Vec::new();
        while let Ok(event) = spec.rx.try_recv() {
            events.push(event);
        }

        let times = close_times(events);
        assert_eq!(times.len(), expected.len());

        for (venue_order_id, ts_closed) in expected {
            let mut times = times[&venue_order_id].clone();
            times.dedup();
            assert_eq!(times, vec![(OrderStatus::Canceled, ts_closed)]);
        }
    }

    #[rstest]
    #[case::canceled(
        CANCELED,
        OrderStatus::Canceled,
        "Canceled",
        "2026-12-28T11:56:46.280453Z"
    )]
    #[case::expired(
        EXPIRED,
        OrderStatus::Expired,
        "Expired",
        "2026-12-28T11:53:29.249842Z"
    )]
    #[tokio::test]
    async fn test_scan_recovers_missed_close(
        #[case] (user_message, rest_order): (&str, &str),
        #[case] status: OrderStatus,
        #[case] event_type: &str,
        #[case] ts_created: &str,
        #[values(false, true)] restored: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, user_message, rest_order, restored);
        let venue_order_id = close.report.venue_order_id;
        let order_id = venue_order_id.as_str();

        let expected = [
            ("Accepted".to_string(), timestamp_ns(ts_created)),
            (event_type.to_string(), timestamp_ns(ts_created)),
        ];

        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        assert!(spec.rx.try_recv().is_err());

        close_at_venue(&spec, rest_order);
        assert_eq!(run_scan(&spec).await, ["fills", "batch", order_id]);

        // The next scan runs before the engine applies the close
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        let events = take_order_events(&mut spec);
        assert_eq!(events.len(), 1);
        assert_eq!(event_times(&node), expected[..1]);

        for event in events {
            process_event(&node, ExecutionEvent::Order(event));
        }

        assert_eq!(event_times(&node), expected);
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);

        // The missed update arrives late, then a reconnect repeats it
        let mut repeated = with_frame_time(&close, "2026-12-28T11:59:00Z");
        repeated.is_snapshot = true;
        spec.receive(close).await;
        spec.receive(repeated).await;
        spec.apply(&node);
        assert_eq!(event_times(&node), expected);

        assert_recovered_close(&spec, &node, venue_order_id, status);
    }

    #[rstest]
    #[tokio::test]
    async fn test_close_received_before_disconnect_keeps_channel_time(
        #[values(false, true)] drained: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, false);
        let venue_order_id = close.report.venue_order_id;
        let ts_closed = close.ts_event;
        close_at_venue(&spec, CANCELED.1);

        let gate = Arc::new(ReadGate::default());
        spec.state.lock().discovery_gate = Some(Arc::clone(&gate));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let client = spec.client.as_mut().unwrap();
        let recovery = client.order_recovery();

        client
            .session_tasks
            .spawn(async move {
                recovery
                    .run(
                        rx,
                        Duration::from_secs(3600),
                        get_atomic_clock_realtime(),
                        false,
                    )
                    .await;
            })
            .unwrap();

        tokio::time::timeout(Duration::from_secs(30), gate.started.notified())
            .await
            .unwrap();
        tx.send(NautilusWsMessage::UserOrder(Box::new(close)))
            .unwrap();
        drop(tx);
        let ts_recorded = Arc::clone(&spec.recovery.ts_closed);
        wait_until_async(
            || {
                let recorded = !ts_recorded.lock().is_empty();
                async move { recorded }
            },
            Duration::from_secs(30),
        )
        .await;

        if drained {
            gate.released.notify_one();
        }

        spec.client.as_mut().unwrap().disconnect().await.unwrap();
        let drained_events = take_order_events(&mut spec);
        assert_eq!(drained_events.is_empty(), !drained);
        spec.state.lock().requests.clear();

        let mut expected_requests = vec!["fills", "batch"];
        if !drained {
            expected_requests.push(venue_order_id.as_str());
        }

        assert_eq!(run_scan(&spec).await, expected_requests);

        for event in drained_events {
            process_event(&node, ExecutionEvent::Order(event));
        }

        spec.apply(&node);
        assert_eq!(
            event_times(&node),
            [
                (
                    "Accepted".to_string(),
                    timestamp_ns("2026-12-28T11:56:46.280453Z")
                ),
                ("Canceled".to_string(), ts_closed),
            ]
        );
        assert_recovered_close(&spec, &node, venue_order_id, OrderStatus::Canceled);
    }

    #[rstest]
    #[case::history(true)]
    #[case::targeted(false)]
    #[tokio::test]
    async fn test_missed_close_waits_for_successful_read(#[case] history: bool) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, true);
        let venue_order_id = close.report.venue_order_id;

        // Only a snapshot without a creation time shows the order open
        let mut snapshot = make_open_snapshot(&close);
        snapshot.report.ts_accepted = timestamp_ns("2026-12-28T11:59:00Z");
        spec.state.lock().fail_history = true;
        spec.receive(snapshot).await;
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);

        close_at_venue(&spec, CANCELED.1);
        add_filled_order(&spec);

        {
            let mut state = spec.state.lock();
            state.fail_history = history;
            state.fail_order = !history;
        }

        let requests = run_scan(&spec).await;
        assert_eq!(requests[..2], ["fills", "batch"]);
        assert_eq!(requests.len(), if history { 2 } else { 3 });
        assert_eq!(
            spec.recovery.pending.lock().len(),
            if history { 0 } else { 2 }
        );
        assert_eq!(
            spec.recovery.lifecycle.lock().ts_discovery_failed.is_some(),
            history
        );
        assert!(spec.rx.try_recv().is_err());

        {
            let mut state = spec.state.lock();
            state.fail_history = false;
            state.fail_order = false;
        }

        let mut requests = run_scan(&spec).await;
        requests[2..].sort();
        assert_eq!(
            requests,
            [
                "fills",
                "batch",
                venue_order_id.as_str(),
                "fills",
                "venue-2"
            ]
        );
        spec.apply(&node);
        assert_applied(&node, "client-2", "0.00004", &["trade-gamma"]);
        assert_eq!(
            event_times(&node),
            [
                (
                    "Accepted".to_string(),
                    timestamp_ns("2026-12-28T11:56:46.280453Z")
                ),
                (
                    "Canceled".to_string(),
                    timestamp_ns("2026-12-28T11:56:46.280453Z")
                ),
            ]
        );
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        assert!(spec.recovery.pending.lock().is_empty());
        assert!(spec.recovery.lifecycle.lock().opened.is_empty());
    }

    #[rstest]
    #[case::before_targeted_read(CANCELED, OrderStatus::Canceled, OrderEventType::Canceled, false)]
    #[case::after_publication(CANCELED, OrderStatus::Canceled, OrderEventType::Canceled, true)]
    #[case::expired_after_publication(EXPIRED, OrderStatus::Expired, OrderEventType::Expired, true)]
    #[tokio::test]
    async fn test_late_close_update_does_not_repeat_missed_close(
        #[case] (user_message, rest_order): (&str, &str),
        #[case] status: OrderStatus,
        #[case] event_type: OrderEventType,
        #[case] published: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, user_message, rest_order, false);
        let venue_order_id = close.report.venue_order_id;
        let ts_channel = close.ts_event;
        close_at_venue(&spec, rest_order);
        let ts_created = close.report.ts_accepted;
        let mut ts_closed = ts_created;

        if published {
            // The engine has not applied the recovered close when the update arrives
            run_scan(&spec).await;
            spec.receive(close).await;
        } else {
            ts_closed = ts_channel;
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            spec.state.lock().on_order = Some(Box::new(move || {
                tx.send(NautilusWsMessage::UserOrder(Box::new(close)))
                    .unwrap();
            }));

            Box::pin(run_until_closed(&spec.recovery, rx, async {})).await;
        }

        let applied = Rc::new(RefCell::new(Vec::new()));

        let handler = TypedHandler::from({
            let applied = Rc::clone(&applied);
            move |event: &OrderEventAny| applied.borrow_mut().push(event.event_type())
        });

        msgbus::subscribe_order_events("events.order.*".into(), handler.clone(), None);
        let events = take_order_events(&mut spec);
        for event in &events {
            process_event(&node, ExecutionEvent::Order(event.clone()));
        }

        msgbus::unsubscribe_order_events("events.order.*".into(), &handler);

        assert_eq!(
            event_times(&node),
            [
                ("Accepted".to_string(), ts_created),
                (format!("{event_type:?}"), ts_closed),
            ]
        );

        assert_eq!(events.len(), 1);
        assert_eq!(applied.take(), [event_type]);
        assert_recovered_close(&spec, &node, venue_order_id, status);
    }

    #[rstest]
    #[case::missing(false, false)]
    #[case::delivered(true, false)]
    #[case::between_closes(true, true)]
    #[tokio::test]
    async fn test_scan_leaves_close_behind_waiting_amendment(
        #[case] close_delivered: bool,
        #[case] earlier_close: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let mut close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, false);
        let venue_order_id = close.report.venue_order_id;
        let order_id = venue_order_id.as_str();
        close_at_venue(&spec, CANCELED.1);

        let price = Price::from("38000.00");
        spec.recovery
            .order_contexts
            .lock()
            .get_mut("TEST-1")
            .unwrap()
            .price = Some(price);
        close.update.limit_price = Some(price.to_string());
        let mut amendment = make_open_snapshot(&close);
        amendment.is_snapshot = false;

        let (ts_closed, waiting) = if earlier_close {
            let mut first = close.clone();
            first.update.limit_price = Some("38089.47".to_string());
            let mut untimed = first.clone();
            untimed.ts_event = untimed.ts_init;
            amendment.report.quantity = Quantity::from("0.00005");
            amendment.update.leaves_quantity = "0.00005".into();
            close.report.quantity = Quantity::from("0.00006");
            close.update.leaves_quantity = "0.00006".into();
            let repeated = with_frame_time(&close, "2026-12-28T11:59:00Z");
            (first.ts_event, vec![untimed, first, amendment, repeated])
        } else if close_delivered {
            (close.ts_event, vec![amendment, close])
        } else {
            (close.report.ts_accepted, vec![amendment])
        };

        let gate = Arc::new(ReadGate::default());
        spec.state.lock().history_gate = Some(Arc::clone(&gate));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let send = async {
            gate.started.notified().await;

            for carrier in waiting {
                tx.send(NautilusWsMessage::UserOrder(Box::new(carrier)))
                    .unwrap();
            }

            drop(tx);
            gate.released.notify_one();
        };

        Box::pin(run_until_closed(&spec.recovery, rx, send)).await;

        if earlier_close {
            assert_eq!(
                take_request_paths(&spec),
                [
                    "fills", "batch", "fills", "batch", order_id, "fills", "batch", order_id,
                    "fills", "batch", order_id
                ]
            );
        }

        let mut expected_requests = vec!["fills", "batch"];
        if !close_delivered {
            expected_requests.push(order_id);
        }

        assert_eq!(run_scan(&spec).await, expected_requests);

        let events = take_order_events(&mut spec);
        let closes: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
            .map(|event| event.ts_event())
            .collect();
        assert_eq!(closes, [ts_closed]);

        for event in events {
            process_event(&node, ExecutionEvent::Order(event));
        }

        let types: Vec<_> = event_times(&node)
            .into_iter()
            .map(|(event_type, _)| event_type)
            .collect();

        if earlier_close {
            assert_eq!(types, ["Accepted", "Updated", "Updated", "Canceled"]);
        } else {
            assert_eq!(types, ["Accepted", "Updated", "Canceled"]);
        }

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
            assert_eq!(order.price(), Some(price));

            if earlier_close {
                let sizes: Vec<_> = order
                    .events_ref()
                    .iter()
                    .filter_map(|event| match event {
                        OrderEventAny::Updated(update) => Some(update.quantity),
                        _ => None,
                    })
                    .collect();

                assert_eq!(
                    sizes,
                    [Quantity::from("0.00005"), Quantity::from("0.00006")]
                );
            }
        }

        assert_recovered_close(&spec, &node, venue_order_id, OrderStatus::Canceled);
    }

    #[derive(Clone, Copy, Debug)]
    enum ScanSource {
        OtherQuery,
        SameQuery,
        Timer,
    }

    #[rstest]
    #[case::unread_other_query(false, false, ScanSource::OtherQuery)]
    #[case::counted_same_query(false, false, ScanSource::SameQuery)]
    #[case::counted_partial_timer(true, false, ScanSource::Timer)]
    #[case::equal_time(false, true, ScanSource::SameQuery)]
    #[tokio::test]
    async fn test_scan_applies_queued_amendment_before_close(
        #[case] partial: bool,
        #[case] equal_time: bool,
        #[case] source: ScanSource,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let mut close = if partial {
            let close = setup_partial_cancel(&spec, &node);
            reopen_at_venue(&spec);
            track_order(&mut spec, &node, make_tracked_limit("0.00004000"));
            spec.recovery.retry().await;
            spec.apply(&node);
            spec.state.lock().order["order"]["status"] = "CANCELLED".into();
            close
        } else {
            let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, false);
            close_at_venue(&spec, CANCELED.1);
            close
        };

        let id = close.report.venue_order_id;
        let price = Price::from("38000.00");
        let quantity = Quantity::from("0.00006000");
        spec.recovery
            .order_contexts
            .lock()
            .get_mut("TEST-1")
            .unwrap()
            .price = Some(price);
        close.update.limit_price = Some(price.to_string());
        close.update.leaves_quantity = if partial { "0.00005" } else { "0.00006" }.into();
        close.report.quantity = quantity;
        let mut raw = (*close.update).clone();
        raw.status = CbStatus::Open;
        raw.cancel_reason.clear();

        if equal_time {
            raw.leaves_quantity = "0.00005".into();
            close = with_frame_time(&close, "2026-12-28T11:56:47.500Z");
        }

        let amendment = with_frame_time(
            &make_carrier_with_instrument(raw, close.instrument.clone(), false),
            "2026-12-28T11:56:47.500Z",
        );

        let gate = Arc::new(ReadGate::default());

        {
            let mut state = spec.state.lock();
            state.requests.clear();
            state.discovery_gate = Some(Arc::clone(&gate));
            let config = &mut state.order["order"]["order_configuration"]["limit_limit_gtc"];
            config["base_size"] = "0.00006".into();
            config["limit_price"] = "38000.00".into();
        }

        tokio::time::timeout(
            Duration::from_secs(10),
            run_competing_scan(&spec, &gate, amendment.clone(), &close, source),
        )
        .await
        .unwrap();
        let mut trades = Vec::new();
        let mut expected = vec![("Accepted".to_string(), close.report.ts_accepted)];

        if partial {
            trades.push(TradeId::from("trade-0"));
            expected.push((
                "Filled".to_string(),
                timestamp_ns("2026-12-28T11:56:47.100Z"),
            ));
        }

        let mut sizes = vec![quantity];
        expected.push(("Updated".to_string(), amendment.ts_event));

        if equal_time {
            sizes.insert(0, Quantity::from("0.00005"));
            expected.push(("Updated".to_string(), close.ts_event));
        }

        let ts_close = if matches!(source, ScanSource::OtherQuery) {
            close.report.ts_accepted
        } else {
            close.ts_event
        };

        expected.push(("Canceled".to_string(), ts_close));

        spec.apply(&node);
        assert_eq!(event_times(&node), expected);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.quantity(), quantity);
        assert_eq!(order.price(), Some(price));
        assert_eq!(order.filled_qty(), close.report.filled_qty);

        let quantities: Vec<_> = order
            .events_ref()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Updated(update) => Some(update.quantity),
                _ => None,
            })
            .collect();

        assert_eq!(quantities, sizes);
        assert_eq!(
            order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
            trades
        );

        let mut requests = take_request_paths(&spec);
        let id = id.as_str();

        let expected_requests = match source {
            ScanSource::OtherQuery => {
                requests[3..5].sort();
                vec![
                    "venue-2", "fills", "batch", id, "venue-2", "fills", "batch", id, "fills",
                    "batch", id,
                ]
            }
            ScanSource::SameQuery => vec![
                id, "fills", "batch", id, "fills", "batch", id, "fills", "batch", id,
            ],
            ScanSource::Timer => vec![
                "fills", "batch", id, "fills", "fills", "batch", id, "fills", "fills", "batch", id,
                "fills",
            ],
        };

        assert_eq!(requests, expected_requests);
    }

    async fn run_competing_scan(
        spec: &RecoverySpec,
        gate: &ReadGate,
        amendment: UserOrderUpdate,
        close: &UserOrderUpdate,
        source: ScanSource,
    ) {
        let id = close.report.venue_order_id;
        let unread = matches!(source, ScanSource::OtherQuery);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut run = Box::pin(spec.recovery.clone().run(
            rx,
            Duration::from_secs(3600),
            get_atomic_clock_realtime(),
            false,
        ));

        tokio::select! {
            () = &mut run => panic!("recovery stopped before scan"),
            () = gate.started.notified() => {}
        }
        send_order_updates(&tx, [amendment]);

        if !unread {
            send_order_updates(&tx, [close.clone()]);
        }

        drop(tx);

        if !unread {
            tokio::select! {
                biased;
                () = &mut run => panic!("recovery stopped while scan blocked"),
                () = std::future::ready(()) => {}
            }
            assert_eq!(spec.recovery.lifecycle.lock().waiting[&id].pending, 2);
        }

        if !matches!(source, ScanSource::Timer) {
            let target = if unread {
                add_canceled_order(spec, close, 2)
            } else {
                close.clone()
            };

            let client = spec.client.as_ref().unwrap();
            client.query_order(make_query(&target)).unwrap();
            client.await_pending_tasks().await.unwrap();

            let count = if unread { 1 } else { 2 };
            assert_eq!(spec.recovery.lifecycle.lock().waiting[&id].pending, count);
        }

        gate.released.notify_one();
        run.await;
    }

    #[tokio::test]
    async fn test_scan_keeps_fill_order_while_a_close_waits() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_partial_cancel(&spec, &node);
        track_order(&mut spec, &node, make_tracked_limit("0.00004000"));
        let first = spec.state.lock().fills["fills"][0].clone();
        add_filled_order(&spec);
        let gate = Arc::new(ReadGate::default());

        {
            let mut state = spec.state.lock();
            state.fills["fills"].as_array_mut().unwrap().push(first);
            state.discovery_gate = Some(Arc::clone(&gate));
        }

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let send = async {
            gate.started.notified().await;
            let mut update = make_open_snapshot(&close);
            update.is_snapshot = false;
            send_order_updates(&tx, [update]);
            drop(tx);
            gate.released.notify_one();
        };

        Box::pin(run_until_closed(&spec.recovery, rx, send)).await;
        let mut trades = Vec::new();

        while let Ok(event) = spec.rx.try_recv() {
            if let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = &event {
                trades.push(fill.trade_id);
            }

            process_event(&node, event);
        }

        assert_eq!(
            trades,
            [TradeId::from("trade-0"), TradeId::from("trade-gamma")]
        );
        let mut paths = take_request_paths(&spec);
        for scan in paths.as_chunks_mut::<6>().0 {
            if scan[2] == "venue-2" {
                scan.swap(2, 4);
            }
        }

        let id = close.report.venue_order_id.as_str();
        assert_eq!(
            paths,
            ["fills", "batch", id, "fills", "venue-2", "fills"].repeat(2)
        );
        assert_eq!(
            event_times(&node),
            [
                ("Accepted".into(), close.report.ts_accepted),
                ("Filled".into(), timestamp_ns("2026-12-28T11:56:47.100Z")),
                ("Canceled".into(), timestamp_ns("2026-12-28T11:56:47.100Z")),
            ]
        );
    }

    #[tokio::test]
    async fn test_scan_leaves_close_until_every_update_is_handled() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, false);
        let venue_order_id = close.report.venue_order_id;
        close_at_venue(&spec, CANCELED.1);

        let mut update = make_open_snapshot(&close);
        update.is_snapshot = false;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (tx_received, _received) = tokio::sync::mpsc::unbounded_channel();

        for _ in 0..2 {
            tx.send(NautilusWsMessage::UserOrder(Box::new(update.clone())))
                .unwrap();
        }

        drop(tx);
        spec.recovery
            .receive(spec.recovery.order_stream(rx, tx_received))
            .await;
        let mut closes = Vec::new();

        for _ in 0..2 {
            spec.recovery.retry().await;
            closes.push(take_order_events(&mut spec).len());
            spec.recovery.lifecycle.lock().finish_update(venue_order_id);
        }

        spec.recovery.retry().await;
        closes.push(take_order_events(&mut spec).len());
        assert_eq!(closes, [0, 0, 1]);
    }

    async fn restore_partial(
        spec: &mut RecoverySpec,
        node: &LiveNode,
        inferred: bool,
    ) -> UserOrderUpdate {
        let close = setup_partial_cancel(spec, node);
        let id = close.report.venue_order_id;
        reopen_at_venue(spec);
        let mut order = make_tracked_limit("0.00004000");
        accept_order(&mut order, id, close.report.ts_accepted);
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        spec.recovery.start = timestamp_ns("2026-12-28T11:58:00Z");
        spec.attach(node);

        if inferred {
            reconcile_order(spec, node, id).await;
        } else {
            spec.reconcile_startup(node).await;
        }

        let mut state = spec.state.lock();
        state.fills_targeted = Some(state.fills.clone());
        state.fills["fills"] = json!([]);
        state.order["order"]["number_of_fills"] = "1".into();
        close
    }

    #[rstest]
    #[case::real(false, false, "CANCELLED")]
    #[case::inferred(true, false, "CANCELLED")]
    #[case::average(true, true, "CANCELLED")]
    #[case::cancel_queued(true, false, "CANCEL_QUEUED")]
    #[case::edit_queued(true, false, "EDIT_QUEUED")]
    #[case::completing(true, false, "OPEN")]
    #[case::filled(true, false, "FILLED")]
    #[tokio::test]
    async fn test_scan_recovers_partial_with_older_and_fresh_fills(
        #[case] inferred: bool,
        #[case] average: bool,
        #[case] status: &str,
        #[values(false, true)] discovered: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = restore_partial(&mut spec, &node, inferred).await;
        let id = close.report.venue_order_id;
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        let fresh = "2026-12-28T11:58:00Z";
        set_additional_fill(&spec, status, fresh, average, discovered);

        assert_eq!(
            run_scan(&spec).await,
            ["fills", "batch", id.as_str(), "fills"]
        );
        assert_partial_recovery(&mut spec, &node, &close, status, fresh).await;
    }

    #[rstest]
    #[case::canceled("CANCELLED", false)]
    #[case::corrected("CANCELLED", true)]
    #[case::filled("FILLED", false)]
    #[tokio::test]
    async fn test_query_order_recovers_additional_older_fill(
        #[case] status: &str,
        #[case] corrected: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = restore_partial(&mut spec, &node, true).await;
        let id = close.report.venue_order_id.as_str();
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        let next = "2026-12-28T11:57:00.100Z";

        set_additional_fill(&spec, status, next, false, false);

        for attempt in 0..2 {
            if attempt == 1 && corrected {
                spec.state.lock().fills_targeted.as_mut().unwrap()["fills"][1]["commission"] =
                    "0.07".into();
            }

            let client = spec.client.as_ref().unwrap();
            client.query_order(make_query(&close)).unwrap();
            wait_until_async(
                || async { client.pending_tasks.is_empty() },
                Duration::from_secs(10),
            )
            .await;
            assert_eq!(
                take_request_paths(&spec),
                [id, "fills", "batch", id, "fills"]
            );

            if attempt == 0 {
                assert_partial_recovery(&mut spec, &node, &close, status, next).await;
            }
        }

        if corrected {
            let event = spec.rx.try_recv().unwrap();

            let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = &event else {
                panic!("expected a correction, was {event:?}");
            };

            assert_eq!(fill.trade_id, TradeId::from("trade-1"));
            assert_eq!(fill.commission, Money::from("0.07 USDC"));
            assert_eq!(fill.ts_event, timestamp_ns(next));
            assert_eq!(fill.last_qty, Quantity::from("0.00001"));
            assert_eq!(fill.last_px, Price::from("38089.47"));
            let before = event_times(&node);
            process_event(&node, event);
            assert_eq!(event_times(&node), before);
        }

        assert!(spec.rx.try_recv().is_err());
    }

    fn set_additional_fill(
        spec: &RecoverySpec,
        status: &str,
        next: &str,
        average: bool,
        discovered: bool,
    ) {
        let old = "2026-12-28T11:56:47.100Z";

        {
            let mut state = spec.state.lock();
            state.fills = state.fills_targeted.take().unwrap();
        }

        set_rest_fills(spec, &[old, next]);
        let full = matches!(status, "OPEN" | "FILLED");
        let qty = if full { "0.00004" } else { "0.00002" };

        let next_qty = if full { "0.00003" } else { "0.00001" };

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = status.into();
            state.order["order"]["filled_size"] = qty.into();
            state.order["order"]["number_of_fills"] = if average { "3" } else { "2" }.into();
            let fills = state.fills["fills"].as_array_mut().unwrap();
            fills[1]["size"] = next_qty.into();
            let next = fills[1].clone();

            if average {
                fills[0]["size"] = "0.000005".into();
                let mut first = fills[0].clone();
                first["trade_id"] = "trade-earlier".into();
                first["trade_time"] = "2026-12-28T11:56:47.000Z".into();
                first["price"] = "38089.46".into();
                fills[0]["price"] = "38089.48".into();
                fills.insert(0, first);
            }

            state.fills_targeted = Some(state.fills.clone());

            state.fills["fills"] = if discovered { json!([next]) } else { json!([]) };
        }
    }

    async fn assert_partial_recovery(
        spec: &mut RecoverySpec,
        node: &LiveNode,
        close: &UserOrderUpdate,
        status: &str,
        next: &str,
    ) {
        let old = "2026-12-28T11:56:47.100Z";
        let full = matches!(status, "OPEN" | "FILLED");
        let qty = if full { "0.00004" } else { "0.00002" };

        let next_qty = if full { "0.00003" } else { "0.00001" };
        let event = spec.rx.try_recv().unwrap();

        let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = &event else {
            panic!("expected a fill, was {event:?}");
        };

        assert_eq!(fill.trade_id, TradeId::from("trade-1"));
        assert_eq!(fill.ts_event, timestamp_ns(next));
        assert_eq!(fill.last_qty, Quantity::from(next_qty));
        assert_eq!(fill.last_px, Price::from("38089.47"));
        assert_eq!(fill.commission, Money::from("0.06 USDC"));
        process_event(node, event);
        let mut expected = vec![
            ("Accepted".into(), close.report.ts_accepted),
            ("Filled".into(), timestamp_ns(old)),
            ("Filled".into(), timestamp_ns(next)),
        ];

        if status == "CANCELLED" {
            let close_event = spec.rx.try_recv().unwrap();
            assert!(matches!(
                close_event,
                ExecutionEvent::Order(OrderEventAny::Canceled(_))
            ));
            process_event(node, close_event);
            expected.push(("Canceled".into(), timestamp_ns(next)));
            assert_eq!(run_scan(spec).await, ["fills", "batch"]);
        }

        assert!(spec.rx.try_recv().is_err());
        assert_eq!(event_times(node), expected);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from(qty));
        assert_eq!(order.trade_ids()[1], &TradeId::from("trade-1"));
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from(qty));
    }

    #[rstest]
    #[case::canceled("CANCELLED", OrderStatus::Canceled)]
    #[case::expired("EXPIRED", OrderStatus::Expired)]
    #[tokio::test]
    async fn test_scan_closes_older_partial_without_replaying_fills(
        #[case] status: &str,
        #[case] expected: OrderStatus,
        #[values(false, true)] inferred: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let mut close = restore_partial(&mut spec, &node, inferred).await;
        let id = close.report.venue_order_id;
        let client_id = ClientOrderId::from("TEST-1");
        let ts_fill = timestamp_ns("2026-12-28T11:56:47.100Z");

        let trade_id = {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&client_id).unwrap();

            let [trade] = order.trade_ids()[..] else {
                panic!("expected a single startup fill")
            };

            assert_eq!(*trade == TradeId::from("trade-0"), !inferred);
            *trade
        };

        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        assert!(spec.rx.try_recv().is_err());
        spec.state.lock().order["order"]["status"] = status.into();
        assert_eq!(run_scan(&spec).await, ["fills", "batch", id.as_str()]);
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);

        close.report.order_status = expected;

        if expected == OrderStatus::Expired {
            close.update.status = CbStatus::Expired;
        }

        spec.receive(close.clone()).await;
        assert_eq!(
            take_request_paths(&spec),
            ["fills", "batch", id.as_str(), "fills"]
        );
        let events = take_order_events(&mut spec);
        assert_eq!(events.len(), 1);

        for event in events {
            process_event(&node, ExecutionEvent::Order(event));
        }

        let client = spec.client.as_ref().unwrap();
        client.query_order(make_query(&close)).unwrap();
        client.await_pending_tasks().await.unwrap();
        assert_eq!(
            take_request_paths(&spec),
            [id.as_str(), "fills", "batch", id.as_str(), "fills"]
        );
        assert!(spec.rx.try_recv().is_err());

        assert_eq!(
            event_times(&node),
            [
                ("Accepted".into(), close.report.ts_accepted),
                ("Filled".into(), ts_fill),
                (format!("{expected:?}"), ts_fill),
            ]
        );
        assert_applied(&node, "TEST-1", "0.00001", &[trade_id.as_str()]);
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&client_id).unwrap();
        assert_eq!(order.status(), expected);
        assert_eq!(order.quantity(), Quantity::from("0.00004000"));
        assert_eq!(order.price(), Some(Price::from("38089.47")));
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("0.00001000"));
    }

    #[rstest]
    #[case::no_open(false, "status", "CANCELLED")]
    #[case::other_side(true, "side", "SELL")]
    #[case::other_client(true, "client_order_id", "TEST-2")]
    #[case::more_filled(true, "filled_size", "0.00002")]
    #[tokio::test]
    async fn test_scan_requires_matching_older_partial(
        #[case] opened: bool,
        #[case] key: &str,
        #[case] value: &str,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = restore_partial(&mut spec, &node, true).await;

        if opened {
            assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        }

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "CANCELLED".into();
            state.order["order"][key] = value.into();
        }

        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        assert!(spec.rx.try_recv().is_err());
        assert_eq!(
            event_times(&node),
            [
                ("Accepted".into(), close.report.ts_accepted),
                ("Filled".into(), timestamp_ns("2026-12-28T11:56:47.100Z")),
            ]
        );
    }

    #[tokio::test]
    async fn test_scan_confirms_missing_fill_time_from_order_detail() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = restore_partial(&mut spec, &node, true).await;
        let id = close.report.venue_order_id;
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "CANCELLED".into();
            state.order["order"]
                .as_object_mut()
                .unwrap()
                .remove("last_fill_time");
        }

        assert_eq!(run_scan(&spec).await, ["fills", "batch", id.as_str()]);
        assert!(spec.rx.try_recv().is_err());

        let gate = Arc::new(ReadGate::default());
        spec.state.lock().order_gate = Some(Arc::clone(&gate));
        let time = "2026-12-28T11:56:47.100Z";

        let confirm = async {
            gate.started.notified().await;
            spec.state.lock().order["order"]["last_fill_time"] = time.into();
            gate.released.notify_one();
        };

        let requests = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run_scan(&spec), confirm).0
        })
        .await
        .unwrap();

        assert_eq!(requests, ["fills", "batch", id.as_str()]);
        assert!(
            matches!(&take_order_events(&mut spec)[..], [OrderEventAny::Canceled(event)]
            if event.venue_order_id == Some(id) && event.ts_event == timestamp_ns(time))
        );
    }

    #[rstest]
    #[case::reopened("status", "OPEN")]
    #[case::other_side("side", "SELL")]
    #[case::no_fill_time("last_fill_time", "1970-01-01T00:00:00Z")]
    #[tokio::test]
    async fn test_scan_retries_unconfirmed_older_partial(#[case] key: &str, #[case] value: &str) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = restore_partial(&mut spec, &node, true).await;
        let id = close.report.venue_order_id;
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        let gate = Arc::new(ReadGate::default());

        let original = {
            let mut state = spec.state.lock();
            state.order_gate = Some(Arc::clone(&gate));
            state.order["order"]["status"] = "CANCELLED".into();
            state.order["order"][key].clone()
        };

        let change = async {
            gate.started.notified().await;
            spec.state.lock().order["order"][key] = value.into();
            gate.released.notify_one();
        };

        let requests = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run_scan(&spec), change).0
        })
        .await
        .unwrap();

        assert_eq!(requests, ["fills", "batch", id.as_str()]);
        assert!(spec.rx.try_recv().is_err());
        spec.state.lock().order["order"][key] = original;
        assert_eq!(run_scan(&spec).await, ["fills", "batch", id.as_str()]);
        assert!(
            matches!(&take_order_events(&mut spec)[..], [OrderEventAny::Canceled(event)] if event.venue_order_id == Some(id))
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_scan_resends_close_only_on_replaced_queue(#[values(false, true)] replace: bool) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = restore_partial(&mut spec, &node, true).await;
        let id = close.report.venue_order_id;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        spec.rx = rx;
        replace_exec_event_sender(tx);
        spec.client.as_mut().unwrap().start().unwrap();
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        spec.state.lock().order["order"]["status"] = "CANCELLED".into();
        assert_eq!(run_scan(&spec).await, ["fills", "batch", id.as_str()]);
        assert_eq!(spec.rx.len(), 1);
        spec.client.as_mut().unwrap().stop().unwrap();

        let mut expected = vec!["fills", "batch"];

        if replace {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            spec.rx = rx;
            replace_exec_event_sender(tx);
            expected.push(id.as_str());
        }

        spec.client.as_mut().unwrap().start().unwrap();

        assert_eq!(run_scan(&spec).await, expected);
        assert_eq!(spec.rx.len(), 1);
        spec.apply(&node);
        let ts_fill = timestamp_ns("2026-12-28T11:56:47.100Z");
        assert_eq!(
            event_times(&node),
            [
                ("Accepted".into(), close.report.ts_accepted),
                ("Filled".into(), ts_fill),
                ("Canceled".into(), ts_fill),
            ]
        );
    }

    #[rstest]
    #[case::different_trade("trade_id", "other-trade")]
    #[case::price("price", "38080.12")]
    #[case::commission("commission", "0.07")]
    #[case::time("trade_time", "2026-12-28T11:56:47.200Z")]
    #[tokio::test]
    async fn test_scan_preserves_changed_execution(#[case] key: &str, #[case] value: &str) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = restore_partial(&mut spec, &node, false).await;
        let id = close.report.venue_order_id;
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = "CANCELLED".into();
            state.fills_targeted.as_mut().unwrap()["fills"][0][key] = value.into();
        }

        spec.receive(close).await;

        assert_eq!(
            take_request_paths(&spec),
            ["fills", "batch", id.as_str(), "fills"]
        );
        let events: Vec<_> = std::iter::from_fn(|| spec.rx.try_recv().ok()).collect();

        let [
            ExecutionEvent::Order(OrderEventAny::Canceled(_)),
            ExecutionEvent::Report(ExecutionReport::Fill(fill)),
        ] = &events[..]
        else {
            panic!("unexpected execution events {events:?}")
        };

        assert_eq!(
            fill.trade_id,
            TradeId::from(if key == "trade_id" { value } else { "trade-0" })
        );
        assert_eq!(
            fill.last_px,
            Price::from(if key == "price" { value } else { "38089.47" })
        );
        assert_eq!(
            fill.commission,
            Money::from(if key == "commission" {
                "0.07 USDC"
            } else {
                "0.06 USDC"
            })
        );
        assert_eq!(
            fill.ts_event,
            timestamp_ns(if key == "trade_time" {
                value
            } else {
                "2026-12-28T11:56:47.100Z"
            })
        );
    }

    #[rstest]
    #[case::canceled(CANCELED, OrderStatus::Canceled)]
    #[case::expired(EXPIRED, OrderStatus::Expired)]
    #[tokio::test]
    async fn test_scan_confirms_close_of_submitted_order(
        #[case] (message, detail): (&str, &str),
        #[case] expected: OrderStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_external_order(&spec, &node, message, detail, false);
        spec.state.lock().fills["fills"] = json!([]);
        let id = close.report.venue_order_id;
        let mut order = make_tracked_limit("0.00004");
        let command_id = UUID4::new();

        let factory = OrderEventFactory::new(
            order.trader_id(),
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
        );

        let submitted =
            factory.generate_order_submitted(&order, UnixNanos::from(10), Some(command_id));
        order.apply(submitted).unwrap();
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        spec.attach(&node);

        assert_eq!(run_scan(&spec).await, ["fills", "batch", id.as_str()]);
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        let events = take_order_events(&mut spec);

        let [OrderEventAny::Accepted(accepted), closed] = &events[..] else {
            panic!("expected native acceptance and close, was {events:?}");
        };

        assert_eq!(accepted.causation_id, Some(command_id));
        assert_eq!(accepted.venue_order_id, id);
        assert_eq!(closed.venue_order_id(), Some(id));

        for event in events {
            process_event(&node, ExecutionEvent::Order(event));
        }

        assert_eq!(
            event_times(&node),
            [
                ("Accepted".into(), close.report.ts_accepted),
                (format!("{expected:?}"), close.report.ts_accepted),
            ]
        );
        assert_recovered_close(&spec, &node, id, expected);
    }

    #[tokio::test]
    async fn test_scan_recovers_close_after_startup_observes_open_order() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, true);
        let id = close.report.venue_order_id;
        let client = spec.client.as_ref().unwrap();
        let startup = client
            .generate_startup_mass_status(None, &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            startup.order_reports()[&id].order_status,
            OrderStatus::Accepted
        );

        close_at_venue(&spec, CANCELED.1);
        assert_eq!(run_scan(&spec).await, ["fills", "batch", id.as_str()]);
        spec.apply(&node);
        assert_eq!(
            event_times(&node),
            [
                ("Accepted".into(), close.report.ts_accepted),
                ("Canceled".into(), close.report.ts_accepted),
            ]
        );
        assert_recovered_close(&spec, &node, id, OrderStatus::Canceled);
        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);
        assert!(spec.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_scan_recovers_missed_close_of_order_queried_open() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, true);
        let venue_order_id = close.report.venue_order_id;
        spec.state.lock().discover_orders = false;

        let client = spec.client.as_ref().unwrap();
        client.query_order(make_query(&close)).unwrap();
        client.await_pending_tasks().await.unwrap();

        spec.state.lock().discover_orders = true;
        close_at_venue(&spec, CANCELED.1);
        assert_eq!(
            run_scan(&spec).await,
            ["fills", "batch", venue_order_id.as_str()]
        );
        spec.apply(&node);
        assert_recovered_close(&spec, &node, venue_order_id, OrderStatus::Canceled);
    }

    #[tokio::test]
    async fn test_scan_keeps_filled_report_over_missed_close() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, false);
        close_at_venue(&spec, CANCELED.1);

        // History repeats the order, first with a fill and then without one
        {
            let mut state = spec.state.lock();
            let stale = state.order.clone();
            state.order["order"]["filled_size"] = "0.00001".into();
            state.order["order"]["average_filled_price"] = "38089.47".into();
            state.orders.insert("stale".into(), stale);
        }

        let (reports, _) = spec.recovery.discover_orders().await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[&close.report.venue_order_id].filled_qty,
            Quantity::from("0.00001")
        );
    }

    #[tokio::test]
    async fn test_overlapping_scans_publish_missed_close_once() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, false);
        close_at_venue(&spec, CANCELED.1);
        add_filled_order(&spec);

        // The first scan waits on a lookup of the filled order, which its history omits
        let gate = Arc::new(ReadGate::default());

        let unlisted = {
            let mut state = spec.state.lock();
            state.order_gate = Some(Arc::clone(&gate));
            std::mem::take(&mut state.orders)
        };

        let overlap = async {
            gate.started.notified().await;
            spec.state.lock().orders = unlisted;
            spec.recovery.retry().await;
            gate.released.notify_one();
        };

        let scans = Box::pin(async { tokio::join!(spec.recovery.retry(), overlap) });
        tokio::time::timeout(Duration::from_secs(30), scans)
            .await
            .expect("both scans complete");

        let mut closes = 0;

        while let Ok(event) = spec.rx.try_recv() {
            if matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_))) {
                closes += 1;
            }

            process_event(&node, event);
        }

        let order_id = close.report.venue_order_id.as_str();
        let state = spec.state.lock();
        let reads = state.requests.iter().filter(|r| r.ends_with(order_id));
        assert_eq!(reads.count(), 1);
        assert_eq!(closes, 1);
        assert_applied(&node, "client-2", "0.00004", &["trade-gamma"]);
        assert_eq!(event_times(&node).len(), 2);
    }

    #[rstest]
    #[case::closed_before_connection(true, true, "CANCELLED", false)]
    #[case::only_terminal_update(true, true, "CANCELLED", true)]
    #[case::absent_from_history(false, false, "CANCELLED", false)]
    #[case::queued_cancel(false, true, "CANCEL_QUEUED", false)]
    #[case::rejected(false, true, "FAILED", false)]
    #[tokio::test]
    async fn test_scan_leaves_order_without_missed_close(
        #[case] restored: bool,
        #[case] listed: bool,
        #[case] status: &str,
        #[case] received: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, restored);
        close_at_venue(&spec, CANCELED.1);

        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = status.into();
            state.discover_orders = listed;
        }

        if received {
            // The client stops before it processes the update
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let (tx_received, _received) = tokio::sync::mpsc::unbounded_channel();
            tx.send(NautilusWsMessage::UserOrder(Box::new(close)))
                .unwrap();
            drop(tx);
            spec.recovery
                .receive(spec.recovery.order_stream(rx, tx_received))
                .await;
        }

        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);

        assert!(spec.rx.try_recv().is_err());
        assert!(spec.recovery.pending.lock().is_empty());
        let lifecycle = spec.recovery.lifecycle.lock();
        assert_eq!(lifecycle.opened.is_empty(), status != "CANCEL_QUEUED");
        assert!(lifecycle.closed.is_empty());
        assert_eq!(event_times(&node).len(), 1);
    }

    #[tokio::test]
    async fn test_scan_ignores_untracked_close() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        setup_canceled_order(&spec, &node);
        spec.attach(&node);

        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);

        assert!(spec.rx.try_recv().is_err());
        assert!(spec.recovery.pending.lock().is_empty());
        assert!(spec.recovery.lifecycle.lock().closed.is_empty());
    }

    #[tokio::test]
    async fn test_scan_ignores_close_reconciled_by_engine() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_open_order(&mut spec, &node, CANCELED.0, CANCELED.1, false);
        close_at_venue(&spec, CANCELED.1);
        reconcile_order(&spec, &node, close.report.venue_order_id).await;

        assert_eq!(run_scan(&spec).await, ["fills", "batch"]);

        assert!(spec.rx.try_recv().is_err());
        assert_eq!(event_times(&node).len(), 2);
    }

    #[tokio::test]
    async fn test_scan_recovers_missed_close_of_order_tracked_after_snapshot() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let close = setup_canceled_order(&spec, &node);
        let venue_order_id = close.report.venue_order_id;
        spec.recovery.start = timestamp_ns("2026-12-28T11:58:00Z");
        spec.attach(&node);
        reopen_at_venue(&spec);

        // The snapshot arrives while the order is unknown and its details cannot be read
        spec.state.lock().fail_order = true;
        spec.receive(make_open_snapshot(&close)).await;
        assert!(spec.rx.try_recv().is_err());
        spec.state.lock().fail_order = false;

        reconcile_order(&spec, &node, venue_order_id).await;
        assert_eq!(event_times(&node).len(), 1);

        close_at_venue(&spec, CANCELED.1);
        assert_eq!(
            run_scan(&spec).await,
            ["fills", "batch", venue_order_id.as_str()]
        );
        spec.apply(&node);

        let ts_created = timestamp_ns("2026-12-28T11:56:46.280453Z");
        assert_eq!(
            event_times(&node),
            [
                ("Accepted".to_string(), ts_created),
                ("Canceled".to_string(), ts_created),
            ]
        );
        assert_recovered_close(&spec, &node, venue_order_id, OrderStatus::Canceled);
    }

    #[rstest]
    #[case::no_fill(0, CFM_PRODUCT, false)]
    #[case::perpetual(0, CFM_PRODUCT, true)]
    #[case::dated(1, "BIT-24APR26-CDE", true)]
    #[tokio::test]
    async fn test_scan_recovers_missed_close_for_margin_account(
        #[case] index: usize,
        #[case] product_id: &str,
        #[case] partial: bool,
    ) {
        let mut close = order(product_id, "FUTURE", "CANCELLED", ORDER_ID);
        let ts = timestamp_ns("2024-01-15T10:30:00Z");
        close["filled_size"] = if partial { "1" } else { "0" }.into();
        close["average_filled_price"] = if partial { "50000" } else { "0" }.into();

        close["last_fill_time"] = if partial {
            json!("2024-01-15T10:30:00Z")
        } else {
            Value::Null
        };

        close["order_configuration"]["limit_limit_gtc"]["base_size"] = "3".into();
        close["order_configuration"]["limit_limit_gtc"]["limit_price"] = "50000".into();

        let responses = [
            (
                "/orders/historical/fills",
                json!({"fills": [], "cursor": ""}),
            ),
            (
                "/orders/historical/batch",
                json!({"orders": [close], "has_next": false, "cursor": ""}),
            ),
            ("/orders/historical/venue-order-1", json!({"order": close})),
        ];

        let mut venue = ReportsVenue::new(AccountType::Margin, responses).await;
        let products: Value =
            serde_json::from_str(include_str!("../test_data/http_products_future.json")).unwrap();
        let product = serde_json::from_value(products["products"][index].clone()).unwrap();
        let instrument = parse_instrument(&product, UnixNanos::default()).unwrap();
        let instrument_id = instrument.id();
        assert_eq!(instrument_id.symbol.as_str(), product_id);
        venue.client.on_instrument(instrument);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        venue.client.emitter.set_sender(tx);
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("client-order-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("3"))
            .price(Price::from("50000"))
            .build();
        accept_order(&mut order, VenueOrderId::from(ORDER_ID), UnixNanos::from(1));

        if partial {
            let factory = OrderEventFactory::new(
                order.trader_id(),
                AccountId::from("COINBASE-001"),
                AccountType::Margin,
                None,
            );

            let fill = factory.generate_order_filled(
                &order,
                VenueOrderId::from(ORDER_ID),
                None,
                TradeId::from("trade-0"),
                Quantity::from("1"),
                Price::from("50000"),
                Currency::USD(),
                Some(Money::from("1 USD")),
                LiquiditySide::Taker,
                ts,
                ts,
                None,
            );
            order.apply(fill).unwrap();
        }

        venue.client.lifecycle.lock().track(order);
        let mut recovery = venue.client.order_recovery();
        if partial {
            recovery.start = timestamp_ns("2024-01-15T10:31:00Z");
            close["status"] = "OPEN".into();
            let (report, ..) = recovery
                .order_report(&serde_json::from_value(close).unwrap())
                .unwrap();
            recovery.lifecycle.lock().record_open(&report);
        }

        for expected in [3, 2] {
            venue.requests.lock().clear();
            let (tx, updates) = tokio::sync::mpsc::unbounded_channel();

            let stop = async {
                wait_until_async(
                    || {
                        let scanned = !venue.requests.lock().is_empty();
                        async move { scanned }
                    },
                    Duration::from_secs(10),
                )
                .await;

                drop(tx);
            };

            Box::pin(run_until_closed(&recovery, updates, stop)).await;
            let requests = venue.requests.lock();
            let paths: Vec<_> = requests
                .iter()
                .map(|uri| uri.split('?').next().unwrap())
                .collect();
            assert_eq!(
                paths,
                [
                    "/orders/historical/fills",
                    "/orders/historical/batch",
                    "/orders/historical/venue-order-1"
                ][..expected]
            );
        }

        let event = rx.try_recv().unwrap();
        assert!(
            matches!(
                &event,
                ExecutionEvent::Order(OrderEventAny::Canceled(event))
                    if event.venue_order_id == Some(VenueOrderId::from(ORDER_ID)) && event.instrument_id == instrument_id && (!partial || event.ts_event == ts)
            ),
            "expected cancellation, was {event:?}"
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::dated(1, "BIT-24APR26-CDE")]
    #[case::perpetual(0, "BIP-20DEC30-CDE")]
    #[tokio::test]
    async fn test_margin_native_replay(#[case] index: usize, #[case] product_id: &str) {
        let products: Value =
            serde_json::from_str(include_str!("../test_data/http_products_future.json")).unwrap();
        let product = serde_json::from_value(products["products"][index].clone()).unwrap();
        let instrument = parse_instrument(&product, UnixNanos::default()).unwrap();
        let instrument_id = instrument.id();
        assert_eq!(instrument_id.symbol.as_str(), product_id);
        let mut venue = ReportsVenue::new(AccountType::Margin, []).await;
        venue.client.on_instrument(instrument.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        venue.client.emitter.set_sender(tx);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("client-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("100"))
            .build();
        let recovery = venue.client.order_recovery();
        recovery.lifecycle.lock().track(order);
        recovery
            .order_contexts
            .lock()
            .insert("client-1".into(), make_limit_context());

        let mut update = make_user_order_update("0", "1", "0", "0", CbStatus::Open);
        update.product_id = Ustr::from(product_id);
        update.product_type = CbProductType::Future;
        update.contract_expiry_type = CoinbaseContractExpiryType::Expiring;
        update.risk_managed_by = CoinbaseRiskManagedBy::ManagedByFcm;
        update.limit_price = Some("100".into());
        let old = make_carrier_with_instrument(update.clone(), instrument.clone(), false);
        recovery.handle_update(old.clone()).await;
        recovery
            .order_contexts
            .lock()
            .get_mut("client-1")
            .unwrap()
            .price = Some(Price::from("105"));
        recovery.handle_update(old.clone()).await;
        assert_eq!(rx.len(), 1);
        update.limit_price = Some("105".into());
        let new = make_carrier_with_instrument(update, instrument, false);
        recovery.handle_update(new.clone()).await;
        recovery.handle_update(new).await;

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = rx.try_recv().unwrap()
        else {
            panic!("expected acceptance")
        };

        let ExecutionEvent::Order(OrderEventAny::Updated(edit)) = rx.try_recv().unwrap() else {
            panic!("expected amendment")
        };

        assert_eq!(accepted.instrument_id, instrument_id);
        assert_eq!(accepted.causation_id, Some(old.report.report_id));
        assert_eq!(edit.instrument_id, instrument_id);
        assert_eq!(edit.venue_order_id, Some(accepted.venue_order_id));
        assert_eq!(edit.quantity, Quantity::from("1"));
        assert_eq!(edit.price, Some(Price::from("105")));
        assert!(!edit.reconciliation);
        assert!(rx.is_empty());
        assert!(venue.requests.lock().is_empty());
    }

    #[rstest]
    #[case::dated(1, "BIT-24APR26-CDE", false)]
    #[case::perpetual(0, "BIP-20DEC30-CDE", true)]
    #[tokio::test]
    async fn test_margin_recovery_reads_fill_on_next_page(
        #[case] product_index: usize,
        #[case] product_id: &str,
        #[case] perpetual: bool,
    ) {
        const DISCOVERY: &str = "/orders/historical/fills?start_sequence_timestamp=1970-01-01T00%3A00%3A00%2B00%3A00&limit=500";
        const NEXT: &str = "/orders/historical/fills?start_sequence_timestamp=1970-01-01T00%3A00%3A00%2B00%3A00&limit=500&cursor=next";
        const ORDERS: &str = "/orders/historical/batch";
        const ORDER: &str = "/orders/historical/venue-order-1";
        const TARGETED: &str = "/orders/historical/fills?order_ids=venue-order-1";
        let ts_event = "2024-01-15T10:30:00Z";

        let mut closed = order(product_id, "FUTURE", "FILLED", ORDER_ID);
        closed["filled_size"] = "1".into();
        closed["average_filled_price"] = "38090".into();
        closed["last_fill_time"] = ts_event.into();
        closed["order_configuration"]["limit_limit_gtc"]["base_size"] = "1".into();

        let fixture: Value =
            serde_json::from_str(include_str!("../test_data/http_fills.json")).unwrap();
        let mut fill = fixture["fills"][0].clone();
        fill["product_id"] = product_id.into();
        fill["order_id"] = ORDER_ID.into();
        fill["trade_id"] = "trade-margin".into();
        fill["trade_time"] = ts_event.into();
        fill["size"] = "1".into();
        fill["price"] = "38090".into();
        fill["commission"] = "0.25".into();
        fill["liquidity_indicator"] = "TAKER".into();
        let first_page = discovery_fills_outside_scope(&fill, 500);
        let last_page = json!({"fills": [fill], "cursor": ""});

        let responses = [
            (DISCOVERY, json!({"fills": first_page, "cursor": "next"})),
            (NEXT, last_page.clone()),
            (
                ORDERS,
                json!({"orders": [closed], "has_next": false, "cursor": ""}),
            ),
            (ORDER, json!({"order": closed})),
            (TARGETED, last_page),
        ];

        let mut venue = ReportsVenue::new(AccountType::Margin, responses).await;
        let products: Value =
            serde_json::from_str(include_str!("../test_data/http_products_future.json")).unwrap();
        let product = serde_json::from_value(products["products"][product_index].clone()).unwrap();
        let instrument = parse_instrument(&product, UnixNanos::default()).unwrap();
        let instrument_id = instrument.id();
        assert_eq!(instrument_id.symbol.as_str(), product_id);
        assert_eq!(
            matches!(instrument, InstrumentAny::CryptoPerpetual(_)),
            perpetual
        );
        venue.client.on_instrument(instrument);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        venue.client.emitter.set_sender(tx);
        let recovery = venue.client.order_recovery();
        recovery.retry().await;
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

        let [
            ExecutionEvent::Report(ExecutionReport::Order(accepted)),
            ExecutionEvent::Report(ExecutionReport::Fill(trade)),
            ExecutionEvent::Report(ExecutionReport::Order(filled)),
        ] = events.as_slice()
        else {
            panic!("expected acceptance, fill and terminal status, was {events:?}");
        };

        assert_eq!(
            *venue.requests.lock(),
            [DISCOVERY, NEXT, ORDERS, ORDER, TARGETED]
        );
        assert_eq!(accepted.order_status, OrderStatus::Accepted);
        assert_eq!(filled.order_status, OrderStatus::Filled);
        assert_eq!(filled.filled_qty, Quantity::from("1"));
        assert_eq!(trade.instrument_id, instrument_id);
        assert_eq!(trade.venue_order_id, VenueOrderId::from(ORDER_ID));
        assert_eq!(trade.trade_id, TradeId::from("trade-margin"));
        assert_eq!(trade.last_qty, Quantity::from("1"));
        assert_eq!(trade.last_px, Price::from("38090"));
        assert_eq!(trade.commission.to_string(), "0.25 USD");
        assert_eq!(trade.liquidity_side, LiquiditySide::Taker);
        assert_eq!(trade.ts_event, timestamp_ns(ts_event));
    }

    fn setup_open_order(
        spec: &mut RecoverySpec,
        node: &LiveNode,
        user_message: &str,
        rest_order: &str,
        restored: bool,
    ) -> UserOrderUpdate {
        let close = setup_external_order(spec, node, user_message, rest_order, false);
        spec.state.lock().fills["fills"] = json!([]);
        reopen_at_venue(spec);
        let mut order = make_tracked_limit("0.00004000");
        accept_order(
            &mut order,
            close.report.venue_order_id,
            close.report.ts_accepted,
        );

        if restored {
            spec.recovery.start = timestamp_ns("2026-12-28T11:58:00Z");
        } else {
            let context = OrderContext {
                price: order.price(),
                ..OrderContext::default()
            };

            spec.recovery
                .order_contexts
                .lock()
                .insert("TEST-1".into(), context);
        }

        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        spec.attach(node);
        close
    }

    fn accept_order(order: &mut OrderAny, venue_order_id: VenueOrderId, ts_accepted: UnixNanos) {
        let factory = OrderEventFactory::new(
            order.trader_id(),
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
        );

        let submitted = factory.generate_order_submitted(order, ts_accepted, None);
        order.apply(submitted).unwrap();
        let accepted =
            factory.generate_order_accepted(order, venue_order_id, ts_accepted, ts_accepted, None);
        order.apply(accepted).unwrap();
    }

    async fn reconcile_order(spec: &RecoverySpec, node: &LiveNode, venue_order_id: VenueOrderId) {
        let report = spec
            .recovery
            .http_client
            .request_order_status_report(
                AccountId::from("COINBASE-001"),
                None,
                Some(venue_order_id),
            )
            .await
            .unwrap();
        node.kernel()
            .exec_engine
            .borrow_mut()
            .reconcile_order_with_fills(&report, &[]);
    }

    fn make_open_snapshot(close: &UserOrderUpdate) -> UserOrderUpdate {
        let mut snapshot = close.clone();
        snapshot.report.order_status = OrderStatus::Accepted;
        snapshot.report.cancel_reason = None;
        snapshot.update.status = CbStatus::Open;
        snapshot.update.cancel_reason.clear();
        snapshot.is_snapshot = true;
        snapshot
    }

    fn reopen_at_venue(spec: &RecoverySpec) {
        let mut state = spec.state.lock();
        state.order["order"]["status"] = "OPEN".into();
        state.order["order"]["cancel_message"] = "".into();
    }

    fn close_at_venue(spec: &RecoverySpec, rest_order: &str) {
        spec.state.lock().order = serde_json::from_str(rest_order).unwrap();
    }

    fn add_filled_order(spec: &RecoverySpec) {
        let fixture: Value =
            serde_json::from_str(include_str!("../test_data/http_fills.json")).unwrap();
        let mut fill = fixture["fills"][0].clone();
        fill["order_id"] = "venue-2".into();
        fill["trade_id"] = "trade-gamma".into();
        fill["product_id"] = "BTC-USDC".into();
        fill["size"] = "0.00004".into();
        fill["price"] = "38089.47".into();
        fill["trade_time"] = "2026-12-28T11:59:00Z".into();

        let mut state = spec.state.lock();
        let mut order = state.order.clone();
        order["order"]["order_id"] = "venue-2".into();
        order["order"]["client_order_id"] = "client-2".into();
        order["order"]["status"] = "FILLED".into();
        order["order"]["filled_size"] = "0.00004".into();
        order["order"]["average_filled_price"] = "38089.47".into();
        order["order"]["last_fill_time"] = "2026-12-28T11:59:00Z".into();
        state.orders.insert("venue-2".into(), order);
        state.fills["fills"] = json!([fill]);
    }

    // Runs the first scan of a new recovery loop and returns the last path segment of each request
    async fn run_scan(spec: &RecoverySpec) -> Vec<String> {
        spec.state.lock().requests.clear();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::clone(&spec.state);

        let close = async move {
            wait_until_async(
                || {
                    let scanned = !state.lock().requests.is_empty();
                    async move { scanned }
                },
                Duration::from_secs(10),
            )
            .await;

            drop(tx);
        };

        Box::pin(run_until_closed(&spec.recovery, rx, close)).await;

        take_request_paths(spec)
    }

    fn take_request_paths(spec: &RecoverySpec) -> Vec<String> {
        std::mem::take(&mut spec.state.lock().requests)
            .iter()
            .map(|request| {
                let path = request.split('?').next().unwrap();
                path.rsplit('/').next().unwrap().to_string()
            })
            .collect()
    }

    fn take_order_events(spec: &mut RecoverySpec) -> Vec<OrderEventAny> {
        let mut events = Vec::new();

        while let Ok(event) = spec.rx.try_recv() {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event, was {event:?}");
            };

            events.push(event);
        }

        events
    }

    fn assert_recovered_close(
        spec: &RecoverySpec,
        node: &LiveNode,
        venue_order_id: VenueOrderId,
        status: OrderStatus,
    ) {
        assert!(spec.recovery.pending.lock().is_empty());
        assert!(spec.recovery.observed.lock().is_empty());
        assert!(spec.recovery.order_contexts.lock().is_empty());
        assert!(spec.recovery.external_order_contexts.lock().is_empty());
        let published = spec.recovery.published.try_lock().unwrap();
        assert_eq!(published[&venue_order_id].order_status, status);

        {
            let lifecycle = spec.recovery.lifecycle.lock();
            assert!(lifecycle.pending.is_empty());
            assert!(lifecycle.opened.is_empty());
            assert!(lifecycle.waiting.is_empty());
            assert!(lifecycle.closed.contains(&venue_order_id));
        }

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        assert_eq!(order.status(), status);
        assert!(order.filled_qty().is_zero());
        assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
    }

    #[tokio::test]
    async fn test_run_processes_waiting_messages_after_channel_closes() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let last = setup_canceled_order(&spec, &node);
        let mut carriers: Vec<_> = (1..=3)
            .map(|index| add_canceled_order(&spec, &last, index))
            .collect();
        carriers.push(last);
        let expected: Vec<_> = carriers
            .iter()
            .map(|carrier| carrier.report.venue_order_id)
            .collect();
        let gate = Arc::new(ReadGate::default());
        spec.state.lock().discovery_gate = Some(Arc::clone(&gate));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for carrier in carriers {
            tx.send(NautilusWsMessage::UserOrder(Box::new(carrier)))
                .unwrap();
        }

        let close = async {
            gate.started.notified().await;
            drop(tx);
            gate.released.notify_one();
        };

        Box::pin(run_until_closed(&spec.recovery, rx, close)).await;

        let closed: Vec<_> = spec
            .reports()
            .iter()
            .filter_map(|report| match report {
                ExecutionReport::Order(report) if report.order_status.is_closed() => {
                    Some(report.venue_order_id)
                }
                _ => None,
            })
            .collect();

        assert_eq!(closed, expected);
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_burst_rechecks_each_restored_order(#[values(false, true)] repeats: bool) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let last = setup_canceled_order(&spec, &node);
        let mut carriers: Vec<_> = (1..=5)
            .map(|index| add_canceled_order(&spec, &last, index))
            .collect();
        carriers.push(last);
        spec.recovery.start = timestamp_ns("2026-12-28T11:58:00Z");
        spec.attach(&node);

        for carrier in &carriers {
            let mut open = make_open_snapshot(carrier);
            open.report.price = Some(Price::from("38089.47"));
            node.kernel()
                .exec_engine
                .borrow_mut()
                .reconcile_order_with_fills(&open.report, &[]);
        }

        let gate = Arc::new(ReadGate::default());
        spec.state.lock().history_gate = Some(Arc::clone(&gate));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let repeated = if repeats {
            &[4, 0, 2, 1, 5, 3][..]
        } else {
            &[]
        };

        let send = async {
            gate.started.notified().await;

            let pending = carriers.iter().map(|carrier| {
                let mut pending = make_open_snapshot(carrier);
                pending.is_snapshot = false;
                pending.report.order_status = OrderStatus::PendingCancel;
                pending.update.status = CbStatus::CancelQueued;
                pending
            });

            send_order_updates(&tx, pending);
            send_order_updates(&tx, carriers.iter().cloned());
            send_order_updates(
                &tx,
                repeated
                    .iter()
                    .map(|&i| with_frame_time(&carriers[i], "2026-12-28T11:59:00Z")),
            );
            gate.released.notify_one();
            drop(tx);
        };

        Box::pin(run_until_closed(&spec.recovery, rx, send)).await;
        let events = take_order_events(&mut spec);
        assert_eq!(events.len(), carriers.len());

        for event in events {
            process_event(&node, ExecutionEvent::Order(event));
        }

        let mut expected = vec!["fills", "batch"];
        expected.extend(carriers.iter().map(|c| c.report.venue_order_id.as_str()));
        for close in carriers
            .iter()
            .chain(repeated.iter().map(|&i| &carriers[i]))
        {
            expected.extend(["fills", "batch", close.report.venue_order_id.as_str()]);
        }

        assert_applied_cancels(&node, &carriers);
        assert_eq!(take_request_paths(&spec), expected);
    }

    #[rstest]
    #[case::empty_history(0, false, false)]
    #[case::warm_history(250, false, false)]
    #[case::applied_repeats(250, true, false)]
    #[case::delayed_repeats(250, true, true)]
    #[tokio::test]
    async fn test_cancel_burst_reads_each_discovery(
        #[case] fills_count: usize,
        #[case] repeats: bool,
        #[case] delay_application: bool,
    ) {
        const ORDERS: &str = "/api/v3/brokerage/orders/historical/batch";

        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let fill = spec.state.lock().fills["fills"][0].clone();
        let last = setup_canceled_order(&spec, &node);
        let mut carriers: Vec<_> = (1..=5)
            .map(|index| add_canceled_order(&spec, &last, index))
            .collect();
        carriers.push(last);
        spec.attach(&node);

        let gate = Arc::new(ReadGate::default());

        {
            let mut state = spec.state.lock();
            let rows = discovery_fills_outside_scope(&fill, fills_count);
            state.fills["fills"] = Value::Array(rows);
            state.history_gate = Some(Arc::clone(&gate));
        }

        let expected: Vec<_> = carriers
            .iter()
            .map(|carrier| (carrier.report.venue_order_id, carrier.ts_event))
            .collect();
        let mut closed = Vec::new();

        let mut apply = |event| {
            if let ExecutionEvent::Report(ExecutionReport::Order(report)) = &event
                && report.order_status == OrderStatus::Canceled
            {
                closed.push((report.venue_order_id, report.ts_last));
            }

            process_event(&node, event);
        };

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let executor_rx = &mut spec.rx;

        let send = async {
            gate.started.notified().await;
            send_order_updates(&tx, carriers.iter().cloned());
            gate.released.notify_one();

            if repeats && !delay_application {
                for _ in 0..carriers.len() * 2 {
                    apply(executor_rx.recv().await.unwrap());
                }
            }

            if repeats {
                let repeated = carriers
                    .iter()
                    .map(|carrier| with_frame_time(carrier, "2026-12-28T11:59:00Z"));
                send_order_updates(&tx, repeated);
            }

            drop(tx);
        };

        Box::pin(run_until_closed(&spec.recovery, rx, send)).await;

        while let Ok(event) = spec.rx.try_recv() {
            apply(event);
        }

        let mut expected_requests = vec![DISCOVERY_FILLS.to_owned(), ORDERS.to_owned()];
        for (id, _) in expected
            .iter()
            .cycle()
            .take(if delay_application { 12 } else { 6 })
        {
            expected_requests.extend([
                DISCOVERY_FILLS.to_owned(),
                ORDERS.to_owned(),
                format!("/api/v3/brokerage/orders/historical/{id}"),
            ]);
        }

        assert_eq!(spec.state.lock().requests, expected_requests);

        if delay_application {
            assert_eq!(closed, [expected.as_slice(), expected.as_slice()].concat());
        } else {
            assert_eq!(closed, expected);
        }

        assert_applied_cancels(&node, &carriers);
    }

    #[tokio::test]
    async fn test_receive_forwards_each_message_in_order() {
        let spec = RecoverySpec::new().await;
        let node = recovery_node();
        let last = setup_canceled_order(&spec, &node);
        let first = add_canceled_order(&spec, &last, 1);
        let summary: crate::websocket::messages::WsFcmBalanceSummary =
            serde_json::from_value(serde_json::json!({
                "futures_buying_power": "100.00",
                "total_usd_balance": "200.00",
                "cbi_usd_balance": "300.00",
                "cfm_usd_balance": "400.00",
                "total_open_orders_hold_amount": "25.00",
                "unrealized_pnl": "0.50",
                "daily_realized_pnl": "0.00",
                "initial_margin": "50.00",
                "available_margin": "150.00",
                "liquidation_threshold": "10.00",
                "liquidation_buffer_amount": "140.00",
                "liquidation_buffer_percentage": "93.33",
                "intraday_margin_window_measure": {
                    "margin_window_type": "FCM_MARGIN_WINDOW_TYPE_INTRADAY",
                    "margin_level": "MARGIN_LEVEL_TYPE_BASE",
                    "initial_margin": "50.00",
                    "maintenance_margin": "40.00",
                    "liquidation_buffer_percentage": "93.33",
                    "total_hold": "25.00",
                    "futures_buying_power": "100.00"
                },
                "overnight_margin_window_measure": {
                    "margin_window_type": "FCM_MARGIN_WINDOW_TYPE_OVERNIGHT",
                    "margin_level": "MARGIN_LEVEL_TYPE_BASE",
                    "initial_margin": "60.00",
                    "maintenance_margin": "50.00",
                    "liquidation_buffer_percentage": "80.00",
                    "total_hold": "25.00",
                    "futures_buying_power": "80.00"
                }
            }))
            .unwrap();

        let messages = [
            NautilusWsMessage::UserOrder(Box::new(first)),
            NautilusWsMessage::FuturesBalanceSummary(Box::new(summary)),
            NautilusWsMessage::UserOrder(Box::new(last)),
            NautilusWsMessage::Reconnected,
            NautilusWsMessage::Error("closed".to_string()),
        ];

        let expected: Vec<_> = messages.iter().map(|m| format!("{m:?}")).collect();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (tx_received, mut received) = tokio::sync::mpsc::unbounded_channel();

        for message in messages {
            tx.send(message).unwrap();
        }

        drop(tx);
        spec.recovery
            .receive(spec.recovery.order_stream(rx, tx_received))
            .await;

        let mut forwarded = Vec::new();
        while let Some(message) = received.recv().await {
            forwarded.push(format!("{message:?}"));
        }

        assert_eq!(forwarded, expected);
    }

    #[tokio::test]
    async fn test_close_published_before_message_keeps_rest_event_time() {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let carrier = setup_canceled_order(&spec, &node);
        track_order(&mut spec, &node, make_tracked_limit("0.00004000"));
        let ts_created = timestamp_ns("2026-12-28T11:56:46.280453Z");
        let client = spec.client.take().unwrap();
        client.query_order(make_query(&carrier)).unwrap();
        client.await_pending_tasks().await.unwrap();
        spec.apply(&node);
        spec.state.lock().requests.clear();
        spec.receive(carrier.clone()).await;
        spec.apply(&node);

        assert!(spec.state.lock().requests.is_empty());
        assert_eq!(
            event_times(&node),
            vec![
                ("Accepted".to_string(), ts_created),
                ("Canceled".to_string(), ts_created),
            ]
        );

        let mut update = *carrier.update;
        update.cumulative_quantity.clear();
        let unknown = make_carrier_with_instrument(update, carrier.instrument, false);
        spec.receive(unknown).await;
        assert_eq!(spec.state.lock().requests.len(), 3);
    }

    // A quote-sized order takes its filled quantity as its base quantity, so it closes as filled
    #[rstest]
    #[case::quote_market(true, OrderStatus::Filled, None)]
    #[case::limit_below_filled(
        false,
        OrderStatus::Canceled,
        Some("2026-12-28T11:56:48.213607271Z")
    )]
    #[tokio::test]
    async fn test_cancel_with_quantity_update_times_each_event(
        #[case] quote_market: bool,
        #[case] status: OrderStatus,
        #[case] ts_canceled: Option<&str>,
    ) {
        const FILL_TIMES: [&str; 2] = ["2026-12-28T11:56:47.100Z", "2026-12-28T11:56:47.200Z"];
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let mut carrier = setup_partial_cancel(&spec, &node);
        set_rest_fills(&spec, &FILL_TIMES);

        let order = if quote_market {
            let mut state = spec.state.lock();
            state.order["order"]["order_type"] = "MARKET".into();
            state.order["order"]["time_in_force"] = "IMMEDIATE_OR_CANCEL".into();
            state.order["order"]["order_configuration"] =
                serde_json::json!({"market_market_ioc": {"quote_size": "1.52"}});
            state.order["order"]["size_in_quote"] = true.into();
            carrier.report.order_type = OrderType::Market;
            carrier.update.order_type = CbType::Market;
            OrderTestBuilder::new(OrderType::Market)
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("STRATEGY-007"))
                .instrument_id(InstrumentId::from("BTC-USDC.COINBASE"))
                .client_order_id(ClientOrderId::from("TEST-1"))
                .side(OrderSide::Buy)
                .quantity(Quantity::from("1.52"))
                .quote_quantity(true)
                .time_in_force(TimeInForce::Ioc)
                .build()
        } else {
            // The channel update must match this quantity, so only recovery can correct it
            carrier.report.quantity = Quantity::from("0.00001000");
            make_tracked_limit("0.00001000")
        };

        track_order(&mut spec, &node, order);
        spec.receive(carrier).await;
        spec.apply(&node);

        let events = event_times(&node);
        let times = |event_type: &str| -> Vec<_> {
            events
                .iter()
                .filter(|(name, _)| name == event_type)
                .map(|(_, ts_event)| *ts_event)
                .collect()
        };

        let mut updated = times("Updated");
        updated.dedup();
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        assert_eq!(order.status(), status);
        assert_eq!(order.filled_qty(), Quantity::from("0.00002000"));
        assert_eq!(
            updated,
            vec![timestamp_ns("2026-12-28T11:56:48.213607271Z")]
        );
        assert_eq!(times("Filled"), FILL_TIMES.map(timestamp_ns).to_vec());
        assert_eq!(
            times("Canceled"),
            ts_canceled
                .map(timestamp_ns)
                .into_iter()
                .collect::<Vec<_>>()
        );
    }

    #[rstest]
    #[case::canceled("CANCELLED")]
    #[case::rejected("FAILED")]
    #[tokio::test]
    async fn test_channel_report_reconciles_with_venue_reason(#[case] status: &str) {
        let spec = RecoverySpec::new().await;
        let node = recovery_node();
        let (user_message, rest_order) = CANCELED;
        let mut payload: serde_json::Value = serde_json::from_str(user_message).unwrap();
        let fields = &mut payload["events"][0]["orders"][0];
        fields["status"] = status.into();
        fields["reject_Reason"] = "HOLD_FAILURE".into();
        let user_message = payload.to_string();
        let carrier = setup_external_order(&spec, &node, &user_message, rest_order, false);

        let report = prepare_user_order_report(carrier, Some(make_limit_context())).unwrap();
        node.kernel()
            .exec_engine
            .borrow_mut()
            .reconcile_order_status_report(&report);

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        match (status, order.events().last().unwrap()) {
            ("CANCELLED", OrderEventAny::Canceled(event)) => {
                assert_eq!(event.reason, Some(Ustr::from("User requested cancel")));
            }
            ("FAILED", OrderEventAny::Rejected(event)) => {
                assert_eq!(event.reason, Ustr::from("HOLD_FAILURE"));
                assert!(!event.due_post_only);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[rstest]
    #[case::canceled("CANCELLED", CbStatus::Cancelled)]
    #[case::rejected("FAILED", CbStatus::Failed)]
    #[tokio::test]
    async fn test_known_order_recovery_uses_reason_for_rejection_only(
        #[case] rest_status: &str,
        #[case] status: CbStatus,
    ) {
        let mut spec = RecoverySpec::new().await;
        {
            let mut state = spec.state.lock();
            state.order["order"]["status"] = rest_status.into();
            state.order["order"]["filled_size"] = "0".into();
            state.order["order"]["cancel_message"] = "User requested cancel".into();
            state.order["order"]["reject_message"] = "Hold failed".into();
            state.fills["fills"].as_array_mut().unwrap().clear();
        }

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRATEGY-007"))
            .instrument_id(InstrumentId::from("BTC-USD.COINBASE"))
            .client_order_id(ClientOrderId::from("client-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("10000.00"))
            .build();

        let factory = OrderEventFactory::new(
            TraderId::from("TRADER-001"),
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
        );

        let submitted = factory.generate_order_submitted(&order, UnixNanos::from(10), None);
        order.apply(submitted).unwrap();
        let node = recovery_node();
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        spec.attach(&node);

        let update = make_user_order_update("0", "1.0", "0", "0", status);
        spec.receive(make_carrier(update)).await;
        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        match (rest_status, order.events().last().unwrap()) {
            ("CANCELLED", OrderEventAny::Canceled(event)) => assert_eq!(event.reason, None),
            ("FAILED", OrderEventAny::Rejected(event)) => {
                assert_eq!(event.reason, Ustr::from("Hold failed"));
                assert!(!event.due_post_only);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    fn setup_limit_edit(
        spec: &mut RecoverySpec,
        side: OrderSide,
        trigger_price: Option<Price>,
    ) -> (LiveNode, OrderAny) {
        let node = recovery_node();

        let mut builder = OrderTestBuilder::new(if trigger_price.is_some() {
            OrderType::StopLimit
        } else {
            OrderType::Limit
        });

        if let Some(trigger) = trigger_price {
            builder
                .trigger_price(trigger)
                .trigger_type(TriggerType::LastPrice);
        }

        let mut order = builder
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRATEGY-007"))
            .instrument_id(test_instrument().id())
            .client_order_id(ClientOrderId::from("client-1"))
            .side(side)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("100.00"))
            .build();
        accept_order(
            &mut order,
            VenueOrderId::from("venue-1"),
            timestamp_ns("2024-01-15T09:59:00Z"),
        );
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        spec.recovery.order_contexts.lock().insert(
            "client-1".into(),
            OrderContext {
                trigger_price,
                trigger_type: order.trigger_type(),
                ..make_limit_context()
            },
        );

        spec.attach(&node);
        (node, order)
    }

    fn limit_edit_frame(order: &OrderAny, price: &str, ts: &str) -> UserOrderUpdate {
        let mut frame: Value =
            serde_json::from_str(include_str!("../test_data/ws_user.json")).unwrap();
        frame["events"][0]["type"] = "update".into();
        frame["timestamp"] = ts.into();
        let fields = &mut frame["events"][0]["orders"][0];
        fields["order_id"] = "venue-1".into();
        fields["client_order_id"] = "client-1".into();
        fields["order_side"] = order.order_side().to_string().into();

        if order.order_type() == OrderType::StopLimit {
            fields["order_type"] = "Stop Limit".into();
        }

        fields["leaves_quantity"] = "1".into();
        fields["limit_price"] = price.into();

        let CoinbaseWsMessage::User {
            mut events,
            timestamp,
            ..
        } = serde_json::from_value(frame).unwrap()
        else {
            panic!("expected user event")
        };

        let update = events[0].orders.remove(0);
        with_frame_time(&make_carrier(update), &timestamp)
    }

    fn submit_limit_edit(
        spec: &RecoverySpec,
        node: &LiveNode,
        order: &OrderAny,
        price: &str,
        quantity: Option<Quantity>,
        trigger_price: Option<Price>,
    ) -> UUID4 {
        let ts = timestamp_ns("2026-04-07T14:30:06Z");
        let command_id = UUID4::new();
        let pending = OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.account_id(),
            UUID4::new(),
            ts,
            ts,
            false,
            order.venue_order_id(),
            quantity,
            Some(command_id),
        ));
        node.kernel().exec_engine.borrow_mut().process(&pending);

        let edit = ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.venue_order_id(),
            quantity,
            Some(Price::from(price)),
            trigger_price,
            command_id,
            ts,
            None,
            None,
            None,
        );

        spec.client.as_ref().unwrap().modify_order(edit).unwrap();
        command_id
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum EditTiming {
        Queued,
        Drained,
        Applied,
        OldBeforeResponse,
        NewBeforeResponse,
        Reconciled,
        ReconciledBeforeResponse,
        Unpriced,
    }

    #[rstest]
    #[case::queued(EditTiming::Queued)]
    #[case::drained(EditTiming::Drained)]
    #[case::applied(EditTiming::Applied)]
    #[case::old_before_response(EditTiming::OldBeforeResponse)]
    #[case::new_before_response(EditTiming::NewBeforeResponse)]
    #[case::rest_first(EditTiming::Reconciled)]
    #[case::early_rest(EditTiming::ReconciledBeforeResponse)]
    #[case::unpriced(EditTiming::Unpriced)]
    #[tokio::test]
    async fn test_limit_edit_emits_one_update(
        #[case] timing: EditTiming,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    ) {
        let mut spec = RecoverySpec::new().await;
        let (node, order) = setup_limit_edit(&mut spec, side, None);

        let price = if side == OrderSide::Buy {
            "99.00"
        } else {
            "101.00"
        };

        let old = limit_edit_frame(&order, "100.00", "2026-04-07T14:30:07Z");
        let new = limit_edit_frame(&order, price, "2026-04-07T14:30:08Z");
        let gate = Arc::new(ReadGate::default());

        {
            let mut state = spec.state.lock();
            state.orders.insert("edit".into(), json!({"success":true}));
            state.order_gate = Some(Arc::clone(&gate));
        }

        let command_id = submit_limit_edit(&spec, &node, &order, price, None, None);
        tokio::time::timeout(Duration::from_secs(5), gate.started.notified())
            .await
            .unwrap();

        if timing == EditTiming::OldBeforeResponse {
            spec.receive(old.clone()).await;
            assert!(spec.rx.is_empty());
        } else if timing == EditTiming::NewBeforeResponse {
            spec.receive(new.clone()).await;
            let mut fallback = new.clone();
            fallback.update.limit_price = None;
            spec.receive(fallback).await;
            assert!(spec.rx.is_empty());
        }

        if timing != EditTiming::ReconciledBeforeResponse {
            gate.released.notify_one();
            wait_for_commands(spec.client.as_ref().unwrap()).await;
        }

        let reconciled = matches!(
            timing,
            EditTiming::Reconciled | EditTiming::ReconciledBeforeResponse
        );
        let ts_edit = "2026-04-07T14:30:07.500Z";

        if reconciled {
            {
                let mut state = spec.state.lock();
                let report = &mut state.order["order"];
                report["order_configuration"]["limit_limit_gtc"]["limit_price"] = price.into();
                report["side"] = side.to_string().into();
                report["status"] = "OPEN".into();
                report["filled_size"] = "0".into();
                report["edit_history"] = json!([{"replace_accept_timestamp": ts_edit}]);
            }

            reconcile_order(&spec, &node, order.venue_order_id().unwrap()).await;
        }

        if timing == EditTiming::Unpriced {
            let mut fallback = old.clone();
            fallback.update.limit_price = None;
            spec.receive(fallback).await;
        }

        if !matches!(
            timing,
            EditTiming::OldBeforeResponse | EditTiming::NewBeforeResponse
        ) {
            spec.receive(old.clone()).await;
            assert_eq!(spec.rx.len(), usize::from(timing == EditTiming::Unpriced));
        }

        if timing == EditTiming::ReconciledBeforeResponse {
            gate.released.notify_one();
            wait_for_commands(spec.client.as_ref().unwrap()).await;
        }

        spec.receive(new.clone()).await;

        let drained = match timing {
            EditTiming::Drained => Some(spec.rx.try_recv().unwrap()),
            EditTiming::Applied => {
                spec.apply(&node);
                None
            }
            _ => None,
        };

        spec.receive(new.clone()).await;

        if let Some(event) = drained {
            assert!(spec.rx.is_empty());
            process_event(&node, event);
        }

        spec.apply(&node);
        spec.receive(new.clone()).await;
        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        let applied = cache.order(&order.client_order_id()).unwrap();

        let [
            OrderEventAny::Initialized(_),
            OrderEventAny::Submitted(_),
            OrderEventAny::Accepted(_),
            OrderEventAny::PendingUpdate(pending),
            OrderEventAny::Updated(update),
        ] = applied.events_ref()
        else {
            panic!(
                "expected exactly one edit, found {:?}",
                applied.events_ref()
            )
        };

        assert_eq!(pending.causation_id, Some(command_id));
        assert_eq!(update.client_order_id, order.client_order_id());
        assert_eq!(update.venue_order_id, order.venue_order_id());
        assert_eq!(update.account_id, order.account_id());
        assert_eq!(update.instrument_id, order.instrument_id());
        assert_eq!(update.strategy_id, order.strategy_id());
        assert_eq!(update.trader_id, order.trader_id());
        assert_eq!(update.causation_id, None);
        assert_eq!(update.reconciliation, reconciled);
        assert_eq!(
            update.ts_event,
            match timing {
                EditTiming::Reconciled | EditTiming::ReconciledBeforeResponse =>
                    timestamp_ns(ts_edit),
                EditTiming::Unpriced => old.ts_event,
                _ => new.ts_event,
            }
        );
        assert_eq!(update.quantity, order.quantity());
        assert_eq!(update.price, Some(Price::from(price)));
        assert_eq!(update.trigger_price, None);
        assert_eq!(applied.status(), OrderStatus::Accepted);
        assert_eq!(applied.price(), update.price);
        assert_eq!(applied.quantity(), order.quantity());
        assert_eq!(applied.filled_qty(), Quantity::from("0"));
        assert!(applied.trade_ids().is_empty());
        assert_eq!(
            spec.state.lock().requests.len(),
            if reconciled { 2 } else { 1 }
        );
    }

    #[rstest]
    #[case::combined("105.00")]
    #[case::trigger_only("100.00")]
    #[tokio::test]
    async fn test_stop_limit_edit_keeps_prices_together(#[case] price: &str) {
        let mut spec = RecoverySpec::new().await;
        let (node, order) = setup_limit_edit(&mut spec, OrderSide::Buy, Some(Price::from("98.00")));
        spec.state
            .lock()
            .orders
            .insert("edit".into(), json!({"success":true}));

        let trigger = Some(Price::from("99.00"));
        let command_id = submit_limit_edit(&spec, &node, &order, price, None, trigger);
        wait_for_edit(&spec).await;
        let old = limit_edit_frame(&order, "100.00", "2026-04-07T14:30:07Z");
        let new = limit_edit_frame(&order, price, "2026-04-07T14:30:08Z");

        spec.receive(old.clone()).await;
        spec.apply(&node);
        spec.receive(new.clone()).await;
        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        let applied = cache.order(&order.client_order_id()).unwrap();

        let [
            OrderEventAny::Initialized(_),
            OrderEventAny::Submitted(_),
            OrderEventAny::Accepted(_),
            OrderEventAny::PendingUpdate(pending),
            OrderEventAny::Updated(edit),
        ] = applied.events_ref()
        else {
            panic!(
                "expected exactly one stop edit, found {:?}",
                applied.events_ref()
            )
        };

        assert_eq!(pending.causation_id, Some(command_id));
        assert_eq!(edit.price, Some(Price::from(price)));
        assert_eq!(edit.trigger_price, trigger);
        assert_eq!(edit.quantity, order.quantity());
        assert_eq!(
            edit.ts_event,
            if price == "100.00" {
                old.ts_event
            } else {
                new.ts_event
            }
        );
        assert!(!edit.reconciliation);
        assert_eq!(applied.price(), edit.price);
        assert_eq!(applied.trigger_price(), trigger);
        assert_eq!(applied.status(), OrderStatus::Accepted);
    }

    async fn wait_for_edit(spec: &RecoverySpec) {
        wait_until_async(
            || async { spec.client.as_ref().unwrap().pending_tasks.all_finished() },
            Duration::from_secs(5),
        )
        .await;
    }

    #[rstest]
    #[tokio::test]
    async fn test_two_native_limit_edits(
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
        #[values(false, true)] before_response: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let (node, order) = setup_limit_edit(&mut spec, side, None);
        spec.state
            .lock()
            .orders
            .insert("edit".into(), json!({"success":true}));

        let prices = if side == OrderSide::Buy {
            ["99.00", "98.00"]
        } else {
            ["101.00", "102.00"]
        };

        let times = ["2026-04-07T14:30:07Z", "2026-04-07T14:30:08Z"];
        for (price, ts) in prices.into_iter().zip(times) {
            let gate = Arc::new(ReadGate::default());
            spec.state.lock().order_gate = Some(Arc::clone(&gate));
            submit_limit_edit(&spec, &node, &order, price, None, None);
            tokio::time::timeout(Duration::from_secs(5), gate.started.notified())
                .await
                .unwrap();
            let frame = limit_edit_frame(&order, price, ts);

            if before_response {
                let queued = spec.rx.len();
                spec.receive(frame.clone()).await;
                assert_eq!(spec.rx.len(), queued);
            }

            gate.released.notify_one();
            wait_for_edit(&spec).await;

            spec.receive(frame.clone()).await;
            spec.receive(frame).await;
        }

        assert_eq!(spec.rx.len(), 2);
        process_event(&node, spec.rx.try_recv().unwrap());
        spec.receive(limit_edit_frame(&order, prices[1], times[1]))
            .await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let applied = cache.order(&order.client_order_id()).unwrap();

        let [
            _,
            _,
            _,
            OrderEventAny::PendingUpdate(_),
            OrderEventAny::PendingUpdate(_),
            OrderEventAny::Updated(first),
            OrderEventAny::Updated(second),
        ] = applied.events_ref()
        else {
            panic!("expected two edits")
        };

        assert_eq!(first.price, Some(Price::from(prices[0])));
        assert_eq!(second.price, Some(Price::from(prices[1])));
        assert_eq!(first.ts_event, timestamp_ns(times[0]));
        assert_eq!(second.ts_event, timestamp_ns(times[1]));
        assert_eq!(applied.price(), second.price);
        assert_eq!(applied.status(), OrderStatus::Accepted);
        assert_eq!(spec.state.lock().requests.len(), 2);
    }

    #[rstest]
    #[case::old_frame(false, "100.00", None)]
    #[case::unpriced(true, "98.00", None)]
    #[case::reversal(true, "100.00", Some(Quantity::from("2")))]
    #[tokio::test]
    async fn test_second_limit_edit_overlaps_reconciliation(
        #[case] http_first: bool,
        #[case] second_price: &str,
        #[case] quantity: Option<Quantity>,
    ) {
        let mut spec = RecoverySpec::new().await;
        let (node, order) = setup_limit_edit(&mut spec, OrderSide::Buy, None);

        let ts_edit = "2026-04-07T14:30:07.500Z";

        {
            let mut state = spec.state.lock();
            state.orders.insert("edit".into(), json!({"success":true}));
            let report = &mut state.order["order"];
            report["order_configuration"]["limit_limit_gtc"]["limit_price"] = "99".into();
            report["status"] = "OPEN".into();
            report["filled_size"] = "0".into();
            report["edit_history"] = json!([{"replace_accept_timestamp": ts_edit}]);
        }

        submit_limit_edit(&spec, &node, &order, "99.00", None, None);
        wait_for_edit(&spec).await;
        let cmd = GenerateOrderStatusReportBuilder::default()
            .venue_order_id(order.venue_order_id())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let report = spec
            .client
            .as_ref()
            .unwrap()
            .generate_order_status_report(&cmd)
            .await
            .unwrap()
            .unwrap();

        let reconcile = || {
            node.kernel()
                .exec_engine
                .borrow_mut()
                .reconcile_order_with_fills(&report, &[]);
        };

        let gate = Arc::new(ReadGate::default());

        if !http_first {
            reconcile();
            spec.state.lock().order_gate = Some(Arc::clone(&gate));
        }

        submit_limit_edit(&spec, &node, &order, second_price, quantity, None);
        let ts = "2026-04-07T14:30:08Z";
        let mut next = limit_edit_frame(&order, second_price, ts);

        if http_first {
            wait_for_edit(&spec).await;
            reconcile();

            if let Some(quantity) = quantity {
                next.update.leaves_quantity = quantity.to_string();
                next = with_frame_time(&make_carrier(*next.update), ts);
            } else {
                next.update.limit_price = None;
            }
        } else {
            tokio::time::timeout(Duration::from_secs(5), gate.started.notified())
                .await
                .unwrap();
            spec.receive(limit_edit_frame(&order, "100.00", "2026-04-07T14:30:07Z"))
                .await;
            assert!(spec.rx.is_empty(), "older frame consumed pending edit");
            gate.released.notify_one();
            wait_for_edit(&spec).await;
        }

        spec.receive(next.clone()).await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let applied = cache.order(&order.client_order_id()).unwrap();

        let updates: Vec<_> = applied
            .events_ref()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Updated(edit) => {
                    Some((edit.price, edit.ts_event, edit.reconciliation))
                }
                _ => None,
            })
            .collect();

        assert_eq!(
            updates,
            [
                (Some(Price::from("99.00")), timestamp_ns(ts_edit), true),
                (Some(Price::from(second_price)), next.ts_event, false),
            ]
        );
        assert_eq!(applied.status(), OrderStatus::Accepted);
        assert_eq!(applied.price(), Some(Price::from(second_price)));
        assert_eq!(applied.quantity(), quantity.unwrap_or(order.quantity()));
        assert_eq!(spec.state.lock().requests.len(), 3);
    }

    #[rstest]
    #[case::equal("2024-01-15T10:00:00Z", false, true)]
    #[case::older("2024-01-15T09:59:59Z", false, false)]
    #[case::receipt("2024-01-15T09:59:59Z", true, true)]
    #[tokio::test]
    async fn test_native_quantity_reversal(
        #[case] ts: &str,
        #[case] receipt: bool,
        #[case] reversed: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let (node, order) = setup_limit_edit(&mut spec, OrderSide::Buy, None);
        let mut first = with_frame_time(
            &make_carrier(make_user_order_update("0", "2", "0", "0", CbStatus::Open)),
            "2024-01-15T10:00:00Z",
        );

        if receipt {
            first.ts_init = first.ts_event;
            first.report.ts_init = first.ts_init;
        }

        let second = with_frame_time(
            &make_carrier(make_user_order_update("0", "1", "0", "0", CbStatus::Open)),
            ts,
        );

        spec.receive(first.clone()).await;
        spec.receive(second.clone()).await;
        spec.receive(second.clone()).await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let applied = cache.order(&order.client_order_id()).unwrap();

        let updates: Vec<_> = applied
            .events_ref()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Updated(edit) => Some((edit.quantity, edit.ts_event)),
                _ => None,
            })
            .collect();

        let mut expected = vec![(Quantity::from("2"), first.ts_event)];
        if reversed {
            expected.push((Quantity::from("1"), second.ts_event));
        }

        assert_eq!(updates, expected);
        assert_eq!(applied.quantity(), expected.last().unwrap().0);
    }

    #[rstest]
    #[tokio::test]
    async fn test_native_replay_after_failed_delivery_and_restart(
        #[values(false, true)] replace_queue: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let node = recovery_node();
        let order = make_tracked_limit("1");
        let id = order.client_order_id();
        track_order(&mut spec, &node, order);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        spec.rx = rx;
        replace_exec_event_sender(tx.clone());
        spec.client.as_mut().unwrap().start().unwrap();
        let mut update = make_user_order_update("0", "1", "0", "0", CbStatus::Open);
        update.client_order_id = id.to_string();
        let first = make_carrier(update.clone());
        update.leaves_quantity = "2".into();
        let amended = make_carrier(update);
        for frame in [first.clone(), amended.clone()] {
            let (closed, rx) = tokio::sync::mpsc::unbounded_channel();
            drop(rx);
            spec.recovery.emitter.set_sender(closed);
            spec.receive(frame.clone()).await;
            spec.recovery.emitter.set_sender(tx.clone());
            spec.receive(frame).await;
        }

        assert_eq!(spec.rx.len(), 2);
        spec.client.as_mut().unwrap().stop().unwrap();

        if replace_queue {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            spec.rx = rx;
            replace_exec_event_sender(tx);
        }

        spec.client.as_mut().unwrap().start().unwrap();
        spec.receive(amended.clone()).await;
        assert_eq!(spec.rx.len(), 2);
        spec.apply(&node);
        spec.receive(amended.clone()).await;
        let cache = node.kernel().cache.borrow();
        let applied = cache.order(&id).unwrap();

        let [
            _,
            _,
            OrderEventAny::Accepted(accepted),
            OrderEventAny::Updated(update),
        ] = applied.events_ref()
        else {
            panic!("expected one acceptance before one amendment")
        };

        assert_eq!(
            accepted.causation_id,
            Some(if replace_queue {
                amended.report.report_id
            } else {
                first.report.report_id
            })
        );
        assert_eq!(accepted.venue_order_id, amended.report.venue_order_id);
        assert_eq!(update.quantity, Quantity::from("2"));
        assert_eq!(applied.quantity(), update.quantity);
        assert!(spec.rx.is_empty());
    }

    #[rstest]
    #[case::open(CbStatus::Open, "OPEN", "1", OrderStatus::PartiallyFilled, false)]
    #[case::lagging(CbStatus::Open, "OPEN", "1", OrderStatus::PartiallyFilled, true)]
    #[case::cancel_leaves(CbStatus::Cancelled, "CANCELLED", "1", OrderStatus::Canceled, false)]
    #[case::expiry_leaves(CbStatus::Expired, "EXPIRED", "1", OrderStatus::Expired, false)]
    #[case::canceled(CbStatus::Cancelled, "CANCELLED", "0", OrderStatus::Canceled, false)]
    #[case::expired(CbStatus::Expired, "EXPIRED", "0", OrderStatus::Expired, false)]
    #[tokio::test]
    async fn test_queued_size_increase_before_fill(
        #[case] status: CbStatus,
        #[case] rest_status: &str,
        #[case] leaves: &str,
        #[case] expected: OrderStatus,
        #[case] lagging: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let (node, order) = setup_limit_edit(&mut spec, OrderSide::Buy, None);

        if status == CbStatus::Open || leaves == "0" {
            let increase = make_user_order_update("0", "2", "0", "0", CbStatus::Open);
            spec.receive(make_carrier(increase)).await;
        }

        spec.set_partial(rest_status);

        {
            let mut state = spec.state.lock();
            let report = &mut state.order["order"];
            report["filled_size"] = "1".into();
            report["order_configuration"]["limit_limit_gtc"]["base_size"] = "2".into();
            report["order_configuration"]["limit_limit_gtc"]["limit_price"] = "100".into();
            state.fills["fills"][0]["size"] = "1".into();
            state.fills["fills"][0]["commission"] = "0.10".into();
            state.fail_order = lagging;
        }

        let update = make_user_order_update("1", leaves, "100", "0.10", status);
        spec.receive(make_carrier(update)).await;

        if status == CbStatus::Open {
            let snapshot = make_user_order_update("0", "1", "0", "0", CbStatus::Open);
            spec.receive(make_carrier_with_kind(snapshot, true)).await;
            let replay = make_user_order_update("0", "1", "0", "0", CbStatus::Open);
            spec.receive(make_carrier(replay)).await;
        }

        if lagging {
            spec.state.lock().fail_order = false;
            spec.recovery.retry().await;
        }

        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let applied = cache.order(&order.client_order_id()).unwrap();

        let [
            _,
            _,
            _,
            OrderEventAny::Updated(edit),
            OrderEventAny::Filled(fill),
            terminal @ ..,
        ] = applied.events_ref()
        else {
            panic!("expected an increase followed by the first trade")
        };

        assert_eq!(edit.quantity, Quantity::from("2"));
        assert_eq!(edit.price, order.price());
        assert!(!edit.reconciliation);
        assert_eq!(fill.trade_id, TradeId::from("trade-alpha"));
        assert_eq!(fill.last_qty, Quantity::from("1"));
        assert_eq!(terminal.len(), usize::from(status.is_terminal()));
        assert_eq!(applied.status(), expected);
        assert_eq!(applied.quantity(), edit.quantity);
        assert_eq!(applied.filled_qty(), fill.last_qty);
    }

    #[rstest]
    #[tokio::test]
    async fn test_stale_native_edit_after_queued_recovery(
        #[values(false, true)] reduction_applied: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let (node, order) = setup_limit_edit(&mut spec, OrderSide::Buy, None);

        let frame = |qty, ts| {
            let update = make_user_order_update("0", qty, "0", "0", CbStatus::Open);
            with_frame_time(&make_carrier(update), ts)
        };

        let old = frame("4", "2024-01-15T10:00:00Z");
        spec.receive(old.clone()).await;
        spec.apply(&node);
        spec.receive(frame("2", "2024-01-15T10:01:00Z")).await;

        if reduction_applied {
            spec.apply(&node);
        }

        spec.set_partial("OPEN");

        {
            let mut state = spec.state.lock();
            let report = &mut state.order["order"];
            report["filled_size"] = "2.5".into();
            report["order_configuration"]["limit_limit_gtc"]["base_size"] = "3".into();
            report["order_configuration"]["limit_limit_gtc"]["limit_price"] = "100".into();
            state.fills["fills"][0]["size"] = "2.5".into();
            state.fills["fills"][0]["commission"] = "0.25".into();
        }

        spec.recovery.retry().await;
        spec.receive(old.clone()).await;
        spec.receive(frame("4", "2024-01-15T10:31:00Z")).await;
        let reads = spec.state.lock().requests.clone();
        let partial = make_user_order_update("2.5", "0.5", "100", "0.25", CbStatus::Open);
        spec.receive(make_carrier(partial)).await;
        assert_eq!(spec.state.lock().requests, [reads.clone(), reads].concat());
        spec.apply(&node);
        spec.receive(old).await;
        spec.apply(&node);
        let cache = node.kernel().cache.borrow();
        let applied = cache.order(&order.client_order_id()).unwrap();

        let updates: Vec<_> = applied
            .events_ref()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Updated(edit) => Some((edit.quantity, edit.reconciliation)),
                _ => None,
            })
            .collect();

        assert_eq!(applied.filled_qty(), Quantity::from("2.50000000"));
        assert_eq!(applied.quantity(), Quantity::from("3.00000000"));
        assert_eq!(applied.trade_ids(), vec![&TradeId::from("trade-alpha")]);
        assert_eq!(
            updates,
            [
                (Quantity::from("4"), false),
                (Quantity::from("2"), false),
                (Quantity::from("3"), true)
            ]
        );
    }

    #[rstest]
    #[case::gtc(TimeInForce::Gtc, CbTif::GoodUntilCancelled, None)]
    #[case::gtd(TimeInForce::Gtd, CbTif::GoodUntilDateTime, None)]
    #[case::zero_price(TimeInForce::Gtc, CbTif::GoodUntilCancelled, Some("0"))]
    #[tokio::test]
    async fn test_own_order_amendments_keep_native_events_without_rest_reads(
        #[case] time_in_force: TimeInForce,
        #[case] channel_time_in_force: CbTif,
        #[case] limit_price: Option<&str>,
    ) {
        let mut spec = RecoverySpec::new().await;

        {
            let mut state = spec.state.lock();
            state.orders.insert(
                "orders".into(),
                serde_json::json!({
                    "success": true,
                    "success_response": {
                        "order_id": "venue-1",
                        "product_id": "BTC-USD",
                        "side": "BUY",
                        "client_order_id": "client-1",
                    },
                }),
            );
            state
                .orders
                .insert("edit".into(), serde_json::json!({"success": true}));
        }

        let expire_time = UnixNanos::from(4_000_000_000_000_000_000);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRATEGY-007"))
            .instrument_id(InstrumentId::from("BTC-USD.COINBASE"))
            .client_order_id(ClientOrderId::from("client-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("100.00"))
            .time_in_force(time_in_force)
            .expire_time(expire_time)
            .build();
        let node = recovery_node();
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        spec.attach(&node);

        {
            let client = spec.client.as_mut().unwrap();
            client.http_client = spec.recovery.http_client.clone();
            client.instruments_cache = Arc::clone(&spec.recovery.instruments);
            client.order_contexts = Arc::clone(&spec.recovery.order_contexts);
            client
                .submit_order(SubmitOrder::from_order(
                    &order,
                    order.trader_id(),
                    None,
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                ))
                .unwrap();
        }

        spec.apply(&node);
        let accepted = tokio::time::timeout(Duration::from_secs(5), spec.rx.recv())
            .await
            .expect("OrderAccepted deadline")
            .unwrap();

        let ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) = accepted else {
            panic!("expected OrderAccepted, was {accepted:?}");
        };

        node.kernel().exec_engine.borrow_mut().process(&event);

        let mut update = make_user_order_update("0", "1.0", "0", "0", CbStatus::Open);
        update.time_in_force = channel_time_in_force;
        spec.recovery
            .handle_update(make_carrier(update.clone()))
            .await;
        assert!(spec.rx.try_recv().is_err());

        let modify = ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            Some(VenueOrderId::from("venue-1")),
            Some(Quantity::from("2.00000000")),
            Some(Price::from("101.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        spec.client.as_ref().unwrap().modify_order(modify).unwrap();
        let order_contexts = Arc::clone(&spec.recovery.order_contexts);
        wait_until_async(
            || {
                let amended = order_contexts
                    .lock()
                    .get("client-1")
                    .is_some_and(|context| context.price == Some(Price::from("101.00")));
                async move { amended }
            },
            Duration::from_secs(5),
        )
        .await;

        update.leaves_quantity = "2.0".into();
        update.limit_price = limit_price.map(str::to_string);
        spec.receive(make_carrier(update)).await;
        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("client-1")).unwrap();
        let events = order.events();
        let requests = spec.state.lock().requests.clone();
        assert!(matches!(
            events.as_slice(),
            [
                OrderEventAny::Initialized(_),
                OrderEventAny::Submitted(_),
                OrderEventAny::Accepted(_),
                OrderEventAny::Updated(_),
            ]
        ));
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.quantity(), Quantity::from("2.00000000"));
        assert_eq!(order.price(), Some(Price::from("101.00")));
        assert_eq!(order.expire_time(), Some(expire_time));
        assert_eq!(
            requests,
            vec![
                "/api/v3/brokerage/orders".to_string(),
                "/api/v3/brokerage/orders/edit".to_string(),
            ]
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_submit_and_user_channel_accept_once(
        #[values(false, true)] stream_first: bool,
        #[values(false, true)] applied: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        let gate = Arc::new(ReadGate::default());
        spec.state.lock().order_gate = Some(Arc::clone(&gate));
        let mut response: Value = serde_json::from_str(CREATE_SUCCESS).unwrap();
        response["success_response"]["order_id"] = "venue-1".into();
        let (order, node, command_id) =
            start_limit_order(&mut spec, response, TimeInForce::Gtc, false);
        tokio::time::timeout(Duration::from_secs(5), gate.started.notified())
            .await
            .unwrap();
        spec.apply(&node);
        let update = make_user_order_update("0", "1", "0", "0", CbStatus::Pending);
        let mut pending = make_carrier(update);
        let ts = timestamp_ns("2026-04-07T14:30:07Z");
        pending.report.ts_accepted = ts;

        let cause = if stream_first {
            spec.receive(pending.clone()).await;
            pending.report.report_id
        } else {
            gate.released.notify_one();
            wait_for_commands(spec.client.as_ref().unwrap()).await;
            command_id
        };

        assert_eq!(spec.rx.len(), 1);

        if applied {
            spec.apply(&node);
        }

        if stream_first {
            gate.released.notify_one();
            wait_for_commands(spec.client.as_ref().unwrap()).await;
        } else {
            spec.receive(pending.clone()).await;
        }

        pending.is_snapshot = true;
        spec.receive(pending.clone()).await;
        assert_eq!(spec.rx.len(), usize::from(!applied));
        spec.apply(&node);
        spec.receive(pending).await;

        let cache = node.kernel().cache.borrow();
        let result = cache.order(&order.client_order_id()).unwrap();

        let [
            OrderEventAny::Initialized(_),
            OrderEventAny::Submitted(submitted),
            OrderEventAny::Accepted(accepted),
        ] = result.events_ref()
        else {
            panic!("expected one submission and one acceptance")
        };

        assert_eq!(submitted.causation_id, Some(command_id));
        assert_eq!(accepted.client_order_id, order.client_order_id());
        assert_eq!(accepted.venue_order_id, VenueOrderId::from("venue-1"));
        assert_eq!(accepted.instrument_id, order.instrument_id());
        assert_eq!(accepted.trader_id, order.trader_id());
        assert_eq!(accepted.strategy_id, order.strategy_id());
        assert_eq!(accepted.account_id, AccountId::from("COINBASE-001"));
        assert_eq!(accepted.causation_id, Some(cause));
        assert!(!accepted.reconciliation);

        if stream_first {
            assert_eq!(accepted.ts_event, ts);
        }

        assert_eq!(result.status(), OrderStatus::Accepted);
        assert!(spec.rx.is_empty());
        assert_submit_request(&spec);
    }

    #[rstest]
    #[case::absent(None)]
    #[case::empty(Some(""))]
    #[case::matching(Some("venue:A_1.2-3"))]
    #[tokio::test]
    async fn test_submit_success_accepts_matching_identity(#[case] order_id: Option<&str>) {
        let mut spec = RecoverySpec::new().await;
        let mut response: Value = serde_json::from_str(CREATE_SUCCESS).unwrap();
        if let Some(id) = order_id {
            response["order_id"] = id.into();
        }

        let (order, _node, command_id) =
            submit_limit_order(&mut spec, response, TimeInForce::Gtc, true).await;
        let submitted = spec.rx.try_recv().unwrap();
        let accepted = spec.rx.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Submitted(submitted)) = submitted else {
            panic!("expected OrderSubmitted, was {submitted:?}");
        };

        let ExecutionEvent::Order(OrderEventAny::Accepted(event)) = accepted else {
            panic!("expected OrderAccepted, was {accepted:?}");
        };

        let expected = OrderAccepted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            VenueOrderId::from("venue:A_1.2-3"),
            AccountId::from("COINBASE-001"),
            event.event_id,
            event.ts_event,
            event.ts_init,
            false,
            Some(command_id),
        );

        assert_eq!(submitted.client_order_id, order.client_order_id());
        assert_eq!(event, expected);
        assert!(submitted.ts_event <= event.ts_event);
        assert!(event.ts_event <= event.ts_init);
        assert!(spec.rx.try_recv().is_err());
        assert_submit_request(&spec);
    }

    #[rstest]
    #[case::client_order_id("client_order_id", "client-2")]
    #[case::empty_client_order_id("client_order_id", "")]
    #[case::product_id("product_id", "ETH-USDC")]
    #[case::websocket_alias("product_id", "BTC-USD")]
    #[case::empty_product_id("product_id", "")]
    #[case::side("side", "SELL")]
    #[case::unknown_side("side", "UNKNOWN_ORDER_SIDE")]
    #[case::empty("order_id", "")]
    #[case::blank("order_id", "   ")]
    #[case::non_ascii("order_id", "vénue")]
    #[case::space("order_id", "venue 1")]
    #[case::control("order_id", "venue\0")]
    #[case::path_separator("order_id", "venue/1")]
    #[case::query("order_id", "venue?1")]
    #[case::fragment("order_id", "venue#1")]
    #[case::encoded("order_id", "venue%2F1")]
    #[case::current_segment("order_id", ".")]
    #[case::parent_segment("order_id", "..")]
    #[case::list_orders("order_id", "batch")]
    #[case::list_fills("order_id", "fills")]
    #[tokio::test]
    async fn test_submit_success_with_invalid_identity(#[case] field: &str, #[case] value: &str) {
        let mut response: Value = serde_json::from_str(CREATE_SUCCESS).unwrap();
        response["success_response"][field] = value.into();

        Box::pin(assert_submit_pending(StatusCode::OK, response)).await;
    }

    #[rstest]
    #[case::missing_details(false, "")]
    #[case::top_level_only(false, "venue-2")]
    #[case::conflicting_ids(true, "venue-2")]
    #[case::blank_top_level_id(true, " ")]
    #[tokio::test]
    async fn test_submit_success_without_definitive_order_id(
        #[case] details: bool,
        #[case] order_id: &str,
    ) {
        let mut response: Value = serde_json::from_str(CREATE_SUCCESS).unwrap();
        response["order_id"] = order_id.into();

        if !details {
            response.as_object_mut().unwrap().remove("success_response");
        }

        Box::pin(assert_submit_pending(StatusCode::OK, response)).await;
    }

    #[rstest]
    #[case::redirect(StatusCode::TEMPORARY_REDIRECT)]
    #[case::timeout(StatusCode::REQUEST_TIMEOUT)]
    #[case::conflict(StatusCode::CONFLICT)]
    #[case::unprocessable(StatusCode::UNPROCESSABLE_ENTITY)]
    #[tokio::test]
    async fn test_submit_http_error_keeps_order_pending(#[case] status: StatusCode) {
        Box::pin(assert_submit_pending(status, Value::Null)).await;
    }

    #[rstest]
    #[case::bad_request(StatusCode::BAD_REQUEST)]
    #[case::unauthorized(StatusCode::UNAUTHORIZED)]
    #[case::forbidden(StatusCode::FORBIDDEN)]
    #[tokio::test]
    async fn test_submit_http_refusal_rejects_order(#[case] status: StatusCode) {
        assert_submit_rejected(
            status,
            Value::Null,
            TimeInForce::Gtc,
            true,
            "failed to submit order",
            false,
        )
        .await;
    }

    fn assert_submit_request(spec: &RecoverySpec) {
        let state = spec.state.lock();
        assert_eq!(state.requests, [CREATE_ORDER]);
        assert_eq!(state.submit_requests.len(), 1);
        assert_eq!(state.submit_requests[0]["product_id"], "BTC-USDC");
        assert_eq!(state.submit_requests[0]["client_order_id"], "client-1");
        assert_eq!(state.submit_requests[0]["side"], "BUY");
    }

    async fn assert_submit_pending(status: StatusCode, response: Value) {
        let mut spec = RecoverySpec::new().await;
        spec.state.lock().submit_status = status;
        let (order, node, _command_id) =
            submit_limit_order(&mut spec, response, TimeInForce::Gtc, true).await;
        let submitted = spec.rx.try_recv().unwrap();
        assert!(matches!(
            submitted,
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));
        process_event(&node, submitted);
        assert!(spec.rx.try_recv().is_err());

        let id = order.client_order_id();

        {
            let contexts = spec.recovery.order_contexts.lock();
            let context = &contexts[id.as_str()];
            assert_eq!(context.price, order.price());
            assert_eq!(
                context.submitted_product_id,
                Some(order.instrument_id().symbol.inner())
            );
            assert!(context.post_only);
        }

        let update = make_user_order_update("0", "1.0", "0", "0", CbStatus::Open);
        spec.receive(make_carrier(update)).await;
        spec.apply(&node);

        let cache = node.kernel().cache.borrow();
        let recovered = cache.order(&id).unwrap();
        assert!(matches!(
            recovered.events().as_slice(),
            [
                OrderEventAny::Initialized(_),
                OrderEventAny::Submitted(_),
                OrderEventAny::Accepted(_),
            ]
        ));
        assert_eq!(
            recovered.venue_order_id(),
            Some(VenueOrderId::from("venue-1"))
        );
        assert_submit_request(&spec);
    }

    #[rstest]
    #[case::fok_unfilled(CREATE_FOK_UNFILLED, TimeInForce::Fok, false)]
    #[case::post_only_cross(CREATE_POST_ONLY_CROSS, TimeInForce::Gtc, true)]
    #[tokio::test]
    async fn test_submit_rejection_sets_due_post_only_for_post_only_order(
        #[case] response: &str,
        #[case] time_in_force: TimeInForce,
        #[case] post_only: bool,
    ) {
        let response = serde_json::from_str(response).unwrap();
        let reason = "INVALID_LIMIT_PRICE_POST_ONLY: Invalid limit price for post-only order";

        assert_submit_rejected(
            StatusCode::OK,
            response,
            time_in_force,
            post_only,
            reason,
            post_only,
        )
        .await;
    }

    #[rstest]
    #[case::error("error", "INVALID_LIMIT_PRICE_POST_ONLY", true)]
    #[case::message("message", "Refused: INVALID_LIMIT_PRICE_POST_ONLY", true)]
    #[case::preview(
        "preview_failure_reason",
        "PREVIEW_INVALID_LIMIT_PRICE_POST_ONLY",
        true
    )]
    #[case::new_order("new_order_failure_reason", "INVALID_LIMIT_PRICE_POST_ONLY", true)]
    #[case::other_error("error", "POST_ONLY_NOT_ALLOWED_WITH_FOK", false)]
    #[case::other_message("message", "Invalid limit price for post-only order", false)]
    #[case::other_preview("preview_failure_reason", "PREVIEW_INVALID_LIMIT_PRICE", false)]
    #[case::other_new_order("new_order_failure_reason", "INVALID_LIMIT_PRICE", false)]
    #[tokio::test]
    async fn test_submit_rejection_reads_post_only_code_from_error_response(
        #[case] field: &str,
        #[case] value: &str,
        #[case] is_post_only_code: bool,
        #[values(false, true)] post_only: bool,
    ) {
        let mut response = serde_json::json!({
            "success": false,
            "error_response": {
                "error": "UNKNOWN_FAILURE_REASON",
                "message": "Order refused",
                "error_details": "",
                "preview_failure_reason": "UNKNOWN_PREVIEW_FAILURE_REASON",
                "new_order_failure_reason": "UNKNOWN_FAILURE_REASON",
            },
        });
        let fields = &mut response["error_response"];
        fields[field] = value.into();
        let reason = format!(
            "{}: {}",
            fields["error"].as_str().unwrap(),
            fields["message"].as_str().unwrap()
        );
        let due_post_only = post_only && is_post_only_code;

        assert_submit_rejected(
            StatusCode::OK,
            response,
            TimeInForce::Gtc,
            post_only,
            &reason,
            due_post_only,
        )
        .await;
    }

    #[rstest]
    #[case::stop_below_last_trade(
        serde_json::json!({
            "error": "UNKNOWN_FAILURE_REASON",
            "message": "",
            "error_details": "",
            "preview_failure_reason": "PREVIEW_STOP_PRICE_BELOW_LAST_TRADE_PRICE",
        }),
        "PREVIEW_STOP_PRICE_BELOW_LAST_TRADE_PRICE",
    )]
    #[case::error(serde_json::json!({"error": "INVALID_PRICE_PRECISION"}), "INVALID_PRICE_PRECISION")]
    #[case::message(serde_json::json!({"message": "Order refused"}), "Order refused")]
    #[case::details(serde_json::json!({"error_details": "Size too small"}), "Size too small")]
    #[case::multiline_details(
        serde_json::json!({"error_details": "Size\n\ttoo\u{0}small\n"}),
        "Size too small",
    )]
    #[case::markup_details(
        serde_json::json!({"error_details": "<b>Price</b> must be < 100\u{202e} and > 5"}),
        "Price must be < 100 and > 5",
    )]
    #[case::comparison_details(
        serde_json::json!({"error_details": "<b title='> 4'>Size</b> must be >= 5"}),
        "Size must be >= 5",
    )]
    #[case::placeholder_message(
        serde_json::json!({"message": "UNKNOWN_FAILURE_REASON", "error_details": "Size too small"}),
        "Size too small",
    )]
    #[case::invisible_message(
        serde_json::json!({"message": "\u{200b}<br/>\u{2066}", "error_details": "Invalid size"}),
        "Invalid size",
    )]
    #[case::invisible_message_with_error(
        serde_json::json!({
            "error": "UNKNOWN_FAILURE_REASON",
            "message": "\u{200b}<br/>\u{2066}",
            "new_order_failure_reason": "\u{0}",
            "preview_failure_reason": "PREVIEW_INVALID_LIMIT_PRICE",
        }),
        "PREVIEW_INVALID_LIMIT_PRICE",
    )]
    #[case::placeholder_pair(
        serde_json::json!({
            "error": "UNKNOWN_FAILURE_REASON",
            "message": "UNKNOWN_FAILURE_REASON",
            "error_details": "Size too small",
        }),
        "Size too small",
    )]
    #[case::clean_pair(
        serde_json::json!({"error": "INSUFFICIENT_FUND", "message": "  Insufficient  funds "}),
        "INSUFFICIENT_FUND:   Insufficient  funds ",
    )]
    #[case::multiline_pair(
        serde_json::json!({"error": "<b>INSUFFICIENT_FUND</b>", "message": "Insufficient\nfunds"}),
        "INSUFFICIENT_FUND: Insufficient funds",
    )]
    #[case::long_details(
        serde_json::json!({"error_details": "é".repeat(257)}),
        &"é".repeat(256),
    )]
    #[case::empty_details(serde_json::json!({"error_details": "\u{0}"}), "UNKNOWN_FAILURE_REASON")]
    #[case::preview(
        serde_json::json!({"preview_failure_reason": "PREVIEW_INVALID_LIMIT_PRICE"}),
        "PREVIEW_INVALID_LIMIT_PRICE",
    )]
    #[case::new_order(
        serde_json::json!({"new_order_failure_reason": "INSUFFICIENT_FUND"}),
        "INSUFFICIENT_FUND",
    )]
    #[case::missing_error(
        serde_json::json!({
            "message": "Order refused",
            "error_details": "Size too small",
            "preview_failure_reason": "PREVIEW_INVALID_LIMIT_PRICE",
            "new_order_failure_reason": "INVALID_LIMIT_PRICE",
        }),
        "INVALID_LIMIT_PRICE: Order refused",
    )]
    #[case::missing_message(
        serde_json::json!({
            "error": "UNKNOWN_FAILURE_REASON",
            "error_details": "Size too small",
            "preview_failure_reason": "UNKNOWN_PREVIEW_FAILURE_REASON",
            "new_order_failure_reason": "UNKNOWN_FAILURE_REASON",
        }),
        "Size too small",
    )]
    #[case::missing_details(
        serde_json::json!({
            "error": "UNKNOWN_FAILURE_REASON",
            "message": "Order refused",
            "preview_failure_reason": "PREVIEW_INVALID_LIMIT_PRICE",
            "new_order_failure_reason": "INVALID_LIMIT_PRICE",
        }),
        "UNKNOWN_FAILURE_REASON: Order refused",
    )]
    #[case::missing_preview(
        serde_json::json!({
            "error": "UNKNOWN_FAILURE_REASON",
            "message": " ",
            "error_details": "Price out of range",
            "new_order_failure_reason": "INVALID_LIMIT_PRICE",
        }),
        "INVALID_LIMIT_PRICE",
    )]
    #[case::missing_new_order(
        serde_json::json!({
            "error": "UNKNOWN_FAILURE_REASON",
            "message": "",
            "error_details": "Price out of range",
            "preview_failure_reason": "PREVIEW_INVALID_LIMIT_PRICE",
        }),
        "PREVIEW_INVALID_LIMIT_PRICE",
    )]
    #[case::empty(serde_json::json!({}), "UNKNOWN_FAILURE_REASON")]
    #[tokio::test]
    async fn test_submit_rejection_uses_available_reason(
        #[case] error: serde_json::Value,
        #[case] reason: &str,
    ) {
        let response = serde_json::json!({"success": false, "error_response": error});

        assert_submit_rejected(
            StatusCode::OK,
            response,
            TimeInForce::Gtc,
            false,
            reason,
            false,
        )
        .await;
    }

    #[rstest]
    #[case::empty(serde_json::json!({}), "INVALID_LIMIT_PRICE_POST_ONLY")]
    #[case::message(
        serde_json::json!({"message": "Order refused"}),
        "INVALID_LIMIT_PRICE_POST_ONLY: Order refused",
    )]
    #[tokio::test]
    async fn test_submit_rejection_falls_back_to_failure_reason_without_changing_post_only_flag(
        #[case] error: serde_json::Value,
        #[case] reason: &str,
    ) {
        let response = serde_json::json!({
            "success": false,
            "failure_reason": "INVALID_LIMIT_PRICE_POST_ONLY",
            "error_response": error,
        });

        assert_submit_rejected(
            StatusCode::OK,
            response,
            TimeInForce::Gtc,
            true,
            reason,
            false,
        )
        .await;
    }

    #[rstest]
    #[case::post_only("INVALID_LIMIT_PRICE_POST_ONLY", true)]
    #[case::other("INSUFFICIENT_FUND", false)]
    #[tokio::test]
    async fn test_submit_rejection_reads_failure_reason_without_error_response(
        #[case] failure_reason: &str,
        #[case] is_post_only_code: bool,
        #[values(false, true)] post_only: bool,
    ) {
        let response = serde_json::json!({"success": false, "failure_reason": failure_reason});
        let due_post_only = post_only && is_post_only_code;

        assert_submit_rejected(
            StatusCode::OK,
            response,
            TimeInForce::Gtc,
            post_only,
            failure_reason,
            due_post_only,
        )
        .await;
    }

    #[rstest]
    #[case::transport(true, &[])]
    #[case::decode(false, &["/api/v3/brokerage/orders"])]
    #[tokio::test]
    async fn test_submit_failure_without_venue_outcome_emits_no_rejection(
        #[case] fail_transport: bool,
        #[case] requests: &[&str],
    ) {
        let mut response: serde_json::Value = serde_json::from_str(CREATE_POST_ONLY_CROSS).unwrap();
        response.as_object_mut().unwrap().remove("success");
        let mut spec = RecoverySpec::new().await;
        if fail_transport {
            spec.server.abort();
            assert!((&mut spec.server).await.unwrap_err().is_cancelled());
        }

        let (order, _node, _command_id) =
            submit_limit_order(&mut spec, response, TimeInForce::Gtc, true).await;
        let submitted = spec.rx.try_recv().unwrap();

        assert!(matches!(
            submitted,
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));
        assert!(spec.rx.try_recv().is_err());
        assert_eq!(spec.state.lock().requests, requests);
        assert!(
            spec.recovery
                .order_contexts
                .lock()
                .contains_key(order.client_order_id().as_str())
        );
    }

    const CREATE_SUCCESS: &str = include_str!("../test_data/http_create_order_success.json");

    const CREATE_FOK_UNFILLED: &str =
        include_str!("../test_data/http_create_order_fok_unfilled.json");

    const CREATE_POST_ONLY_CROSS: &str =
        include_str!("../test_data/http_create_order_post_only_cross.json");

    async fn assert_submit_rejected(
        status: StatusCode,
        response: serde_json::Value,
        time_in_force: TimeInForce,
        post_only: bool,
        reason: &str,
        due_post_only: bool,
    ) {
        let mut spec = RecoverySpec::new().await;
        spec.state.lock().submit_status = status;
        let started = get_atomic_clock_realtime().get_time_ns();

        let (order, _node, command_id) =
            submit_limit_order(&mut spec, response, time_in_force, post_only).await;
        let submitted = spec.rx.try_recv().unwrap();
        let rejected = spec.rx.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Rejected(event)) = rejected else {
            panic!("expected OrderRejected, was {rejected:?}");
        };

        let expected = OrderRejected::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            AccountId::from("COINBASE-001"),
            Ustr::from(&format!("submit-order-rejected: {reason}")),
            event.event_id,
            event.ts_event,
            event.ts_init,
            false,
            due_post_only,
            Some(command_id),
        );

        assert!(matches!(
            submitted,
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));
        assert_eq!(event, expected);
        assert!(started <= event.ts_event);
        assert!(event.ts_event <= event.ts_init);
        assert!(spec.rx.try_recv().is_err());
        assert_submit_request(&spec);
        assert!(spec.recovery.order_contexts.lock().is_empty());
    }

    async fn submit_limit_order(
        spec: &mut RecoverySpec,
        response: serde_json::Value,
        time_in_force: TimeInForce,
        post_only: bool,
    ) -> (OrderAny, LiveNode, UUID4) {
        let submitted = start_limit_order(spec, response, time_in_force, post_only);
        wait_for_commands(spec.client.as_ref().unwrap()).await;
        submitted
    }

    fn start_limit_order(
        spec: &mut RecoverySpec,
        response: Value,
        time_in_force: TimeInForce,
        post_only: bool,
    ) -> (OrderAny, LiveNode, UUID4) {
        spec.state.lock().orders.insert("orders".into(), response);
        let instrument = spec.cache_usdc_instrument();
        spec.recovery
            .http_client
            .cache_product_aliases([("BTC-USDC".into(), "BTC-USD".into())].into_iter());
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRATEGY-007"))
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("client-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("100.00"))
            .time_in_force(time_in_force)
            .post_only(post_only)
            .build();
        let node = recovery_node_without_instrument();
        node.kernel()
            .cache
            .borrow_mut()
            .add_instrument(instrument)
            .unwrap();
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        spec.attach(&node);

        let command_id = UUID4::new();
        let client = spec.client.as_mut().unwrap();
        client.http_client = spec.recovery.http_client.clone();
        client.instruments_cache = Arc::clone(&spec.recovery.instruments);
        client.order_contexts = Arc::clone(&spec.recovery.order_contexts);
        client
            .submit_order(SubmitOrder::from_order(
                &order,
                order.trader_id(),
                None,
                None,
                command_id,
                UnixNanos::default(),
            ))
            .unwrap();
        (order, node, command_id)
    }

    async fn wait_for_commands(client: &CoinbaseExecutionClient) {
        wait_until_async(
            || {
                let finished = client.pending_tasks.all_finished();
                async move { finished }
            },
            Duration::from_secs(5),
        )
        .await;

        client.await_pending_tasks().await.unwrap();
    }

    const CANCELED: (&str, &str) = (
        include_str!("../test_data/ws_user_canceled.json"),
        include_str!("../test_data/http_order_canceled.json"),
    );

    const EXPIRED: (&str, &str) = (
        include_str!("../test_data/ws_user_expired.json"),
        include_str!("../test_data/http_order_expired.json"),
    );

    const GTD_LIMIT: (&str, &str, &str) = (
        include_str!("../test_data/ws_user_gtd_limit.json"),
        include_str!("../test_data/http_order_gtd_limit.json"),
        "2026-12-28T11:54:44.024Z",
    );

    const GTD_STOP_LIMIT: (&str, &str, &str) = (
        include_str!("../test_data/ws_user_gtd_stop_limit.json"),
        include_str!("../test_data/http_order_gtd_stop_limit.json"),
        "2026-12-28T11:54:45.053Z",
    );

    fn setup_external_gtd(
        spec: &RecoverySpec,
        node: &LiveNode,
        (user_message, rest_order, end_time): (&str, &str, &str),
        is_snapshot: bool,
    ) -> (UserOrderUpdate, UnixNanos) {
        let carrier = setup_external_order(spec, node, user_message, rest_order, is_snapshot);
        let expire_time = crate::http::parse::parse_rfc3339_timestamp(end_time).unwrap();
        (carrier, expire_time)
    }

    fn setup_external_order(
        spec: &RecoverySpec,
        node: &LiveNode,
        user_message: &str,
        rest_order: &str,
        is_snapshot: bool,
    ) -> UserOrderUpdate {
        let InstrumentAny::CurrencyPair(mut pair) = test_instrument() else {
            unreachable!()
        };

        pair.id = InstrumentId::from("BTC-USDC.COINBASE");
        pair.raw_symbol = Symbol::from("BTC-USDC");
        pair.quote_currency = Currency::USDC();
        let instrument = InstrumentAny::CurrencyPair(pair);
        spec.recovery.http_client.cache_instrument(&instrument);
        spec.recovery
            .instruments
            .insert("BTC-USDC".into(), instrument.clone());
        node.kernel()
            .cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        spec.state.lock().order = serde_json::from_str(rest_order).unwrap();

        let CoinbaseWsMessage::User {
            mut events,
            timestamp,
            ..
        } = serde_json::from_str(user_message).unwrap()
        else {
            panic!("expected user channel message");
        };

        let update = events.remove(0).orders.remove(0);
        let carrier = make_carrier_with_instrument(update, instrument, is_snapshot);
        with_frame_time(&carrier, &timestamp)
    }

    fn with_frame_time(carrier: &UserOrderUpdate, timestamp: &str) -> UserOrderUpdate {
        let mut carrier = carrier.clone();
        carrier.ts_event = timestamp_ns(timestamp);
        carrier.report.ts_last = carrier.ts_event;
        carrier
    }

    fn timestamp_ns(timestamp: &str) -> UnixNanos {
        crate::http::parse::parse_rfc3339_timestamp(timestamp).unwrap()
    }

    fn setup_partial_cancel(spec: &RecoverySpec, node: &LiveNode) -> UserOrderUpdate {
        let mut payload: serde_json::Value = serde_json::from_str(CANCELED.0).unwrap();
        let fields = &mut payload["events"][0]["orders"][0];
        fields["cumulative_quantity"] = "0.00001".into();
        fields["leaves_quantity"] = "0.00003".into();
        fields["avg_price"] = "38089.47".into();
        let carrier = setup_external_order(spec, node, &payload.to_string(), CANCELED.1, false);
        set_rest_fills(spec, &["2026-12-28T11:56:47.100Z"]);
        carrier
    }

    fn set_rest_fills(spec: &RecoverySpec, times: &[&str]) {
        let mut state = spec.state.lock();
        let quantity = Decimal::new(times.len() as i64, 5);
        state.order["order"]["filled_size"] = quantity.to_string().into();
        state.order["order"]["average_filled_price"] = "38089.47".into();
        state.order["order"]["last_fill_time"] = (*times.last().unwrap()).into();
        let order_id = state.order["order"]["order_id"].clone();
        let row = state.fills["fills"][0].clone();
        let fills: Vec<_> = times
            .iter()
            .enumerate()
            .map(|(i, time)| {
                let mut fill = row.clone();
                fill["order_id"] = order_id.clone();
                fill["product_id"] = "BTC-USDC".into();
                fill["trade_id"] = format!("trade-{i}").into();
                fill["size"] = "0.00001".into();
                fill["price"] = "38089.47".into();
                fill["trade_time"] = (*time).into();
                fill
            })
            .collect();

        state.fills = serde_json::json!({"fills": fills, "cursor": ""});
    }

    fn discovery_fills_outside_scope(fill: &Value, count: usize) -> Vec<Value> {
        (0..count)
            .map(|index| {
                let mut row = fill.clone();
                row["product_id"] = "ETH-USD".into();
                row["trade_id"] = format!("prior-trade-{index}").into();
                row
            })
            .collect()
    }

    fn track_order(spec: &mut RecoverySpec, node: &LiveNode, mut order: OrderAny) {
        let context = OrderContext {
            price: order.price(),
            ..OrderContext::default()
        };

        let factory = OrderEventFactory::new(
            order.trader_id(),
            AccountId::from("COINBASE-001"),
            AccountType::Cash,
            None,
        );

        let submitted = factory.generate_order_submitted(&order, UnixNanos::from(10), None);
        order.apply(submitted).unwrap();
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        spec.recovery
            .order_contexts
            .lock()
            .insert("TEST-1".into(), context);
        spec.attach(node);
    }

    fn make_tracked_limit(quantity: &str) -> OrderAny {
        OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRATEGY-007"))
            .instrument_id(InstrumentId::from("BTC-USDC.COINBASE"))
            .client_order_id(ClientOrderId::from("TEST-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(quantity))
            .price(Price::from("38089.47"))
            .build()
    }

    async fn run_until_closed(
        recovery: &UserOrderRecovery,
        rx: tokio::sync::mpsc::UnboundedReceiver<NautilusWsMessage>,
        action: impl Future<Output = ()>,
    ) {
        let run = recovery.clone().run(
            rx,
            Duration::from_secs(3600),
            get_atomic_clock_realtime(),
            false,
        );
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, action) })
            .await
            .unwrap();
    }

    fn send_order_updates(
        tx: &tokio::sync::mpsc::UnboundedSender<NautilusWsMessage>,
        updates: impl IntoIterator<Item = UserOrderUpdate>,
    ) {
        for update in updates {
            tx.send(NautilusWsMessage::UserOrder(Box::new(update)))
                .unwrap();
        }
    }

    fn assert_applied_cancels(node: &LiveNode, carriers: &[UserOrderUpdate]) {
        let cache = node.kernel().cache.borrow();

        for carrier in carriers {
            let client_order_id = carrier.report.client_order_id.unwrap();
            let order = cache.order(&client_order_id).unwrap();

            let canceled: Vec<_> = order
                .events()
                .iter()
                .filter_map(|event| match event {
                    OrderEventAny::Canceled(event) => Some((event.venue_order_id, event.ts_event)),
                    _ => None,
                })
                .collect();

            assert_eq!(
                canceled,
                [(Some(carrier.report.venue_order_id), carrier.ts_event)]
            );
        }
    }

    fn setup_canceled_order(spec: &RecoverySpec, node: &LiveNode) -> UserOrderUpdate {
        let carrier = setup_external_order(spec, node, CANCELED.0, CANCELED.1, false);
        spec.state.lock().fills["fills"] = serde_json::Value::Array(Vec::new());
        carrier
    }

    fn add_canceled_order(
        spec: &RecoverySpec,
        carrier: &UserOrderUpdate,
        index: u32,
    ) -> UserOrderUpdate {
        let order_id = format!("venue-{index}");
        let client_order_id = format!("client-{index}");
        let mut state = spec.state.lock();
        let mut order = state.order.clone();
        order["order"]["order_id"] = order_id.clone().into();
        order["order"]["client_order_id"] = client_order_id.clone().into();
        state.orders.insert(order_id.clone(), order);

        let mut carrier = with_frame_time(carrier, &format!("2026-12-28T11:56:5{index}Z"));
        carrier.report.venue_order_id = VenueOrderId::from(order_id.as_str());
        carrier.report.client_order_id = Some(ClientOrderId::from(client_order_id.as_str()));
        carrier.update.order_id = order_id;
        carrier.update.client_order_id = client_order_id;
        carrier
    }

    fn make_query(carrier: &UserOrderUpdate) -> QueryOrder {
        QueryOrder::new(
            TraderId::from("TRADER-001"),
            None,
            StrategyId::from("STRATEGY-007"),
            carrier.report.instrument_id,
            carrier.report.client_order_id.unwrap(),
            Some(carrier.report.venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    }

    fn close_times(
        events: Vec<ExecutionEvent>,
    ) -> AHashMap<VenueOrderId, Vec<(OrderStatus, UnixNanos)>> {
        let mut times: AHashMap<_, Vec<_>> = AHashMap::new();

        for event in events {
            if let ExecutionEvent::Report(ExecutionReport::Order(report)) = event
                && report.order_status.is_closed()
            {
                times
                    .entry(report.venue_order_id)
                    .or_default()
                    .push((report.order_status, report.ts_last));
            }
        }

        times
    }

    fn process_event(node: &LiveNode, event: ExecutionEvent) {
        let mut engine = node.kernel().exec_engine.borrow_mut();
        match event {
            ExecutionEvent::Report(report) => engine.reconcile_execution_report(&report),
            ExecutionEvent::Order(event) => engine.process(&event),
            other => panic!("unexpected recovery event: {other:?}"),
        }
    }

    fn event_times(node: &LiveNode) -> Vec<(String, UnixNanos)> {
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from("TEST-1")).unwrap();
        order
            .events()
            .iter()
            .filter(|event| {
                !matches!(
                    event,
                    OrderEventAny::Initialized(_) | OrderEventAny::Submitted(_)
                )
            })
            .map(|event| (format!("{:?}", event.event_type()), event.ts_event()))
            .collect()
    }

    fn terminal_times(reports: &[ExecutionReport]) -> Vec<(OrderStatus, UnixNanos)> {
        reports
            .iter()
            .filter_map(|report| match report {
                ExecutionReport::Order(report) if report.order_status.is_closed() => {
                    Some((report.order_status, report.ts_last))
                }
                _ => None,
            })
            .collect()
    }

    fn apply_recovery_reports(node: &LiveNode, reports: &[ExecutionReport]) {
        for report in reports {
            node.kernel()
                .exec_engine
                .borrow_mut()
                .reconcile_execution_report(report);
        }
    }

    fn assert_applied(node: &LiveNode, id: &str, filled_qty: &str, trade_ids: &[&str]) {
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&ClientOrderId::from(id)).unwrap();
        let applied: Vec<_> = order.trade_ids().iter().map(|id| id.as_str()).collect();
        assert_eq!(
            order.filled_qty().as_decimal(),
            filled_qty.parse::<Decimal>().unwrap()
        );
        assert_eq!(applied, trade_ids);
    }

    fn void_fill(node: &LiveNode, voided_qty: &str) {
        let order = node
            .kernel()
            .cache
            .borrow()
            .order(&ClientOrderId::from("client-1"))
            .unwrap()
            .clone();
        let voided = OrderFillVoidedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(VenueOrderId::from("venue-1"))
            .account_id(AccountId::from("COINBASE-001"))
            .trade_id(TradeId::from("trade-beta"))
            .voided_qty(Quantity::from(voided_qty))
            .order_side(order.order_side())
            .order_type(order.order_type())
            .last_px(Price::from("120.00"))
            .maybe_position_id(order.position_id())
            .build();
        node.kernel()
            .exec_engine
            .borrow_mut()
            .process(&OrderEventAny::FillVoided(voided));

        {
            let cache = node.kernel().cache.borrow();
            let order = cache.order(&order.client_order_id()).unwrap();
            assert!(order.is_closed());
            assert_eq!(
                order.filled_qty(),
                Quantity::from("1.00000000") - Quantity::from(voided_qty)
            );
        }
    }

    fn recovery_node() -> LiveNode {
        let node = recovery_node_without_instrument();
        node.kernel()
            .cache
            .borrow_mut()
            .add_instrument(test_instrument())
            .unwrap();
        node
    }

    fn recovery_node_without_instrument() -> LiveNode {
        let node = LiveNode::builder(TraderId::from("TRADER-001"), Environment::Live)
            .unwrap()
            .build()
            .unwrap();
        let kernel = node.kernel();
        let account_id = AccountId::from("COINBASE-001");

        let state = AccountState::new(
            account_id,
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("100000 USD"),
                Money::from("0 USD"),
                Money::from("100000 USD"),
            )],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );
        kernel
            .cache
            .borrow_mut()
            .add_account(AccountAny::Cash(CashAccount::new(state, true, false)))
            .unwrap();
        node
    }

    #[rstest]
    #[tokio::test]
    async fn test_bulk_order_reports_prefer_latest_edit(#[values(true, false)] edited_first: bool) {
        let mut original = order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID);
        original["filled_size"] = serde_json::json!("0.0002");
        let mut edited = original.clone();
        let edit = "2021-05-31T10:31:00Z";
        edited["edit_history"] = serde_json::json!([{"replace_accept_timestamp": edit}]);
        edited["order_configuration"]["limit_limit_gtc"]["limit_price"] =
            serde_json::json!("10001.00");
        let mut orders = [original, edited];
        if edited_first {
            orders.reverse();
        }

        let pages = active_order_pages(serde_json::json!({"orders": orders}));
        let mut venue = ReportsVenue::new(AccountType::Cash, pages).await;
        venue.load_spot();
        let cmd = GenerateOrderStatusReportsBuilder::default()
            .open_only(true)
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();

        let reports = venue
            .client
            .generate_order_status_reports(&cmd)
            .await
            .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].ts_last, timestamp_ns(edit));
        assert_eq!(reports[0].price, Some(Price::from("10001.00")));
        assert_eq!(reports[0].filled_qty, Quantity::from("0.0002"));
    }

    #[rstest]
    #[case::missing_fill(true, Some(31), Some(31), None, OrderStatus::PartiallyFilled, 31)]
    #[case::equal_fill(true, Some(31), Some(31), Some(30), OrderStatus::PendingUpdate, 31)]
    #[case::newer_edit(true, Some(31), Some(32), None, OrderStatus::PendingUpdate, 32)]
    #[case::missing_creation(false, Some(32), Some(31), Some(30), OrderStatus::PartiallyFilled, 32)]
    #[case::later_fill(false, Some(32), Some(31), Some(33), OrderStatus::PendingUpdate, 33)]
    #[case::no_edit(false, None, None, Some(29), OrderStatus::PendingUpdate, 29)]
    #[case::first_edit(false, Some(31), None, Some(30), OrderStatus::PartiallyFilled, 31)]
    #[tokio::test]
    async fn test_bulk_order_reports_prefer_latest_update(
        #[case] has_creation: bool,
        #[case] open_edit: Option<u8>,
        #[case] queued_edit: Option<u8>,
        #[case] queued_fill: Option<u8>,
        #[case] expected: OrderStatus,
        #[case] expected_minute: u8,
        #[values(true, false)] queued_first: bool,
    ) {
        let timestamp = |minute: u8| format!("2021-05-31T10:{minute:02}:00Z");
        let mut open = order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID);
        open["filled_size"] = serde_json::json!("0.0002");

        if !has_creation {
            open.as_object_mut().unwrap().remove("created_time");
        }

        let mut queued = open.clone();
        queued["status"] = serde_json::json!("EDIT_QUEUED");
        queued["last_fill_time"] = serde_json::json!(queued_fill.map(timestamp));

        for (row, edit) in [(&mut open, open_edit), (&mut queued, queued_edit)] {
            if let Some(edit) = edit {
                row["edit_history"] =
                    serde_json::json!([{"replace_accept_timestamp": timestamp(edit)}]);
            }
        }

        let mut pages = active_order_pages(serde_json::json!({"orders": [open]}));
        pages[4].1 = serde_json::json!({"orders": [queued]});

        let history = if queued_first { queued } else { open };

        let history = [(
            "/orders/historical/batch?start_date=2021-01-01T00%3A00%3A00%2B00%3A00",
            serde_json::json!({"orders": [history]}),
        )];

        let mut venue =
            ReportsVenue::new(AccountType::Cash, pages.into_iter().chain(history)).await;
        venue.load_spot();
        let start = timestamp_ns("2021-01-01T00:00:00Z");
        let cmd = GenerateOrderStatusReportsBuilder::default()
            .open_only(false)
            .start(Some(start))
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();

        let reports = venue
            .client
            .generate_order_status_reports(&cmd)
            .await
            .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[0].ts_last,
            timestamp_ns(&timestamp(expected_minute))
        );
        assert_eq!(reports[0].filled_qty, Quantity::from("0.0002"));
        assert_eq!(reports[0].order_status, expected);
    }
}
