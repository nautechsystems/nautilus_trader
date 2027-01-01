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

//! Live execution client implementation for the AX Exchange adapter.

use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use dashmap::DashMap;
use futures_util::{StreamExt, pin_mut};
use nautilus_common::{
    cache::Cache,
    clients::{ExecutionClient, ExecutionReportTask},
    enums::LogLevel,
    live::{runner::get_exec_event_sender, sender::EventSender},
    logging::map_log_level_to_filter,
    messages::{
        ExecutionEvent,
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
    string::secret::SecretString,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControl,
    execution::{failure::CommandFailure, reports::retain_order_status_reports},
    task::{TaskGroup, TaskGroupGuard},
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{
        AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce,
    },
    events::{
        OrderAccepted, OrderCancelRejected, OrderCanceled, OrderDeniedReason, OrderEventAny,
        OrderExpired, OrderFilled, OrderInitialized, OrderRejected, OrderUpdated,
    },
    fees::MakerTakerFeeRates,
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        auth::run_auth_token_refresh,
        consts::{
            AX_ACCOUNT_REGISTRATION_TIMEOUT_SECS, AX_AUTH_TOKEN_TTL_SECS, AX_FILL_ORDER_PREFIX,
            AX_FILLS_MAX_LOOKBACK_DAYS, AX_POST_ONLY_REJECT, AX_VENUE,
        },
        credential::Credential,
        enums::{
            AxCancelRejectionReason, AxOrderSide, AxOrderStatus, AxSelfTradeBehavior, AxTimeInForce,
        },
        parse::{
            ax_timestamp_stn_to_unix_nanos, cid_to_client_order_id, client_order_id_to_cid,
            quantity_to_contracts,
        },
    },
    config::AxExecutionClientConfig,
    http::{
        client::AxHttpClient,
        error::AxHttpError,
        models::{
            AxOrderRejectReason, AxOrderStatusDetail, PreviewAggressiveLimitOrderRequest,
            ReplaceOrderRequest,
        },
        parse::update_order_report_timestamps,
    },
    websocket::{
        AxOrdersWsMessage, AxWsOrderEvent,
        messages::{AxWsOrder, AxWsTradeExecution, OrderMetadata},
        orders::{
            AxOrdersWebSocketClient, AxOrdersWsClientError, OrdersCaches,
            client::{CancelTracking, reserve_cid_mapping},
        },
    },
};

/// Live execution client for the AX Exchange.
#[derive(Debug)]
pub struct AxExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    config: AxExecutionClientConfig,
    emitter: ExecutionEventEmitter,
    http_client: AxHttpClient,
    ws_orders: AxOrdersWebSocketClient,
    instrument_subscription: Option<InstrumentSubscription>,
    order_event_handler: Option<TypedHandler<OrderEventAny>>,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
}

impl AxExecutionClient {
    /// Creates a new [`AxExecutionClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if the client fails to initialize.
    pub fn new(core: ExecutionClientCore, config: AxExecutionClientConfig) -> anyhow::Result<Self> {
        config
            .validate_proxy_url()
            .context("Invalid AX proxy URL")?;

        let http_client = AxHttpClient::with_credentials(
            config
                .api_key
                .clone()
                .map_or_default(|value| value.into_inner()),
            config
                .api_secret
                .clone()
                .map_or_default(|value| value.into_inner()),
            Some(config.http_base_url()),
            Some(config.orders_base_url()),
            config.http_timeout_secs,
            config.max_retries,
            config.retry_delay_initial_ms,
            config.retry_delay_max_ms,
            config
                .proxy_url
                .as_ref()
                .map(|url| url.expose_secret().to_owned()),
        )?;

        let clock = get_atomic_clock_realtime();
        let trader_id = core.trader_id;
        let account_id = core.account_id;
        let emitter =
            ExecutionEventEmitter::new(clock, trader_id, account_id, AccountType::Margin, None);
        let ws_orders = AxOrdersWebSocketClient::new(
            config.ws_private_url(),
            account_id,
            trader_id,
            config.heartbeat_interval_secs,
            config.transport_backend,
            config
                .proxy_url
                .as_ref()
                .map(|url| url.expose_secret().to_owned()),
        )
        .with_cancel_on_disconnect(config.cancel_on_disconnect)?
        .with_socket_control(SocketControl::new(
            core.client_id,
            Some(*AX_VENUE),
            "architect-ax-user-streams",
        ));

        let session_tasks = TaskGroup::new();
        let pending_tasks = TaskGroup::new();

        Ok(Self {
            core,
            clock,
            config,
            emitter,
            http_client,
            ws_orders,
            instrument_subscription: None,
            order_event_handler: None,
            session_tasks,
            pending_tasks,
            shutdown_errors: Vec::new(),
        })
    }

    pub(crate) fn set_event_sender(&mut self, sender: EventSender<ExecutionEvent>) {
        self.emitter.set_sender(sender);
    }

    fn ensure_order_event_subscription(&mut self) {
        if self.order_event_handler.is_some() {
            return;
        }

        let caches = self.ws_orders.caches().clone();
        let account_id = self.core.account_id;
        let ws_orders = self.ws_orders.clone();
        let cancel_tasks = self.pending_tasks.spawner().ok();

        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            let OrderEventAny::Accepted(accepted) = event else {
                return;
            };

            if accepted.account_id != account_id {
                return;
            }

            let Some(mut metadata) = caches.orders_metadata.get_mut(&accepted.client_order_id)
            else {
                return;
            };

            if metadata.trader_id != accepted.trader_id
                || metadata.strategy_id != accepted.strategy_id
                || metadata.instrument_id != accepted.instrument_id
            {
                return;
            }

            metadata.is_accepted = true;
            if metadata.venue_order_id.is_none() {
                metadata.venue_order_id = Some(accepted.venue_order_id);
                drop(metadata);
                caches
                    .venue_to_client_id
                    .insert(accepted.venue_order_id, accepted.client_order_id);

                if let Some(tasks) = &cancel_tasks {
                    let ws_orders = ws_orders.clone();
                    let _ = tasks.spawn(async move { ws_orders.send_pending_cancels(None).await });
                }
            }
        });

        msgbus::subscribe_order_events("events.order.*".into(), handler.clone(), Some(10));
        self.order_event_handler = Some(handler);
    }

    fn clear_order_event_subscription(&mut self) {
        if let Some(handler) = self.order_event_handler.take() {
            msgbus::unsubscribe_order_events("events.order.*".into(), &handler);
        }
    }

    async fn authenticate(&self, credential: &Credential) -> anyhow::Result<SecretString> {
        self.http_client
            .authenticate(
                credential.api_key(),
                credential.api_secret(),
                AX_AUTH_TOKEN_TTL_SECS,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Authentication failed: {e}"))
    }

    fn update_account_state(&self) {
        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let emitter = self.emitter.clone();
        let clock = self.clock;

        self.spawn_task("query_account", async move {
            let account_state = http_client
                .request_account_state(account_id)
                .await
                .context("failed to request AX account state")?;
            let ts_event = clock.get_time_ns();
            emitter.emit_account_state(
                account_state.balances.clone(),
                account_state.margins.clone(),
                account_state.is_reported,
                ts_event,
                account_state.info,
            );
            Ok(())
        });
    }

    fn submit_order_internal(
        &self,
        cmd: &SubmitOrder,
        self_trade: Option<AxSelfTradeBehavior>,
    ) -> anyhow::Result<()> {
        let (
            order_for_task,
            client_order_id,
            instrument_id,
            order_side,
            order_type,
            quantity,
            time_in_force,
            is_post_only,
            limit_price,
        ) = {
            let cache = self.core.cache();
            let order = cache.try_order(&cmd.client_order_id)?;
            (
                order.clone(),
                order.client_order_id(),
                order.instrument_id(),
                order.order_side(),
                order.order_type(),
                order.quantity(),
                order.time_in_force(),
                order.is_post_only(),
                order.price(),
            )
        };

        let order_init = cmd.order_init.clone();
        let command_id = cmd.command_id;
        let ws_orders = self.ws_orders.clone();
        let caches = ws_orders.caches().clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;

        let http_client = self.http_client.clone();
        caches
            .cancel_tracking
            .lock()
            .submissions
            .insert(client_order_id);

        let task_caches = caches.clone();
        let spawned = self.spawn_task("submit_order", async move {
            let caches = task_caches;

            // AX emulates market orders with preview-priced IOC limits, so book moves
            // between preview and submission can produce partial fills.
            let (price, submit_time_in_force, submit_post_only) = if order_type
                == OrderType::Market
            {
                let preview_result: anyhow::Result<Price> = async {
                    let symbol = instrument_id.symbol.inner();
                    let ax_side = AxOrderSide::from(order_side);
                    let qty_contracts = quantity_to_contracts(quantity)?;

                    let instrument = http_client.get_instrument(&symbol).ok_or_else(|| {
                        anyhow::anyhow!("Instrument {instrument_id} not found in cache")
                    })?;

                    let request =
                        PreviewAggressiveLimitOrderRequest::new(symbol, qty_contracts, ax_side);
                    let response = http_client
                        .inner
                        .preview_aggressive_limit_order(&request)
                        .await
                        .map_err(|e| {
                            anyhow::anyhow!("Failed to preview aggressive limit order: {e}")
                        })?;

                    if response.remaining_quantity > 0 {
                        log::warn!(
                            "Market order book depth insufficient: \
                             filled_qty={} remaining_qty={} for {instrument_id}",
                            response.filled_quantity,
                            response.remaining_quantity,
                        );
                    }

                    let limit_price_decimal = response.limit_price.ok_or_else(|| {
                        anyhow::anyhow!(
                            "No liquidity available for market order on {instrument_id}"
                        )
                    })?;

                    let price =
                        Price::from_decimal_dp(limit_price_decimal, instrument.price_precision())
                            .with_context(|| {
                                format!(
                                    "Failed to convert AX take-through price {limit_price_decimal} for {instrument_id}"
                                )
                            })?;
                    log::debug!("Market order take-through price: {price} for {instrument_id}",);
                    Ok(price)
                }
                .await;

                let price = match preview_result {
                    Ok(price) => price,
                    Err(e) => {
                        let reason = e.to_string();
                        discard_pending_cancels(&caches, client_order_id);
                        log::warn!(
                            "AX market order preview failed for {client_order_id}: {reason}"
                        );
                        emitter.emit_order_rejected(
                            &order_for_task,
                            &reason,
                            clock.get_time_ns(),
                            false,
                            Some(command_id),
                        );
                        return Ok(());
                    }
                };

                (price, TimeInForce::Ioc, false)
            } else {
                let Some(price) = limit_price else {
                    discard_pending_cancels(&caches, client_order_id);
                    anyhow::bail!("AX limit order is missing a price");
                };

                (price, time_in_force, is_post_only)
            };

            let result = ws_orders
                .submit_order(
                    &order_init,
                    quantity,
                    submit_time_in_force,
                    price,
                    submit_post_only,
                    self_trade,
                    Some(command_id),
                )
                .await;
            caches.cancel_tracking.lock().submissions.remove(&client_order_id);

            if let Err(e) = result {
                match classify_ax_ws_failure(&e) {
                    // AX classifies no send failure as a venue rejection (see
                    // `classify_ax_ws_failure`); both terminal-valid classes reject the same way.
                    CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                        log::warn!("AX submit failed for {client_order_id}: {reason}");
                        emitter.emit_order_rejected(
                            &order_for_task,
                            &reason,
                            clock.get_time_ns(),
                            false,
                            Some(command_id),
                        );

                        discard_pending_cancels(&caches, client_order_id);
                        let cid = client_order_id_to_cid(&client_order_id);
                        let owns_tracking = caches.orders_metadata.contains_key(&client_order_id)
                            && caches
                                .cid_to_client_order_id
                                .get(&cid)
                                .is_some_and(|owner| *owner == client_order_id);

                        if owns_tracking {
                            cleanup_terminal_order_tracking_ids(
                                &caches,
                                None,
                                Some(cid),
                                Some(client_order_id),
                            );
                        }
                    }
                    CommandFailure::Ambiguous(reason) => {
                        log::warn!(
                            "Ambiguous AX submit failure for {client_order_id}, awaiting reconciliation: {reason}"
                        );
                    }
                }
            }

            Ok(())
        });

        if !spawned {
            discard_pending_cancels(&caches, client_order_id);
        }

        Ok(())
    }

    fn cancel_order_internal(&self, cmd: &CancelOrder) {
        let ws_orders = self.ws_orders.clone();
        let client_order_id = cmd.client_order_id;
        let venue_order_id = cmd.venue_order_id;

        let emitter = self.emitter.clone();
        let clock = self.clock;
        let strategy_id = cmd.strategy_id;
        let instrument_id = cmd.instrument_id;
        let command_id = cmd.command_id;

        self.spawn_task("cancel_order", async move {
            if let Err(e) = ws_orders
                .cancel_order_with_command_id(client_order_id, venue_order_id, Some(command_id))
                .await
            {
                match classify_ax_ws_failure(&e) {
                    CommandFailure::NotSent(reason) => {
                        emitter.emit_order_cancel_denied_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            venue_order_id,
                            &reason,
                            clock.get_time_ns(),
                            Some(command_id),
                        );
                    }
                    CommandFailure::VenueRejected(reason) => {
                        log::warn!("Cancel command failed for {client_order_id}: {reason}");
                    }
                    CommandFailure::Ambiguous(reason) => {
                        log::warn!(
                            "Ambiguous AX cancel failure for {client_order_id}, awaiting reconciliation: {reason}"
                        );
                    }
                }
            }

            Ok(())
        });
    }

    fn spawn_task<F>(&self, description: &'static str, fut: F) -> bool
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let future = async move {
            if let Err(e) = fut.await {
                log::warn!("{description} failed: {e}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            log::warn!("Skipping AX {description} after shutdown began: {e}");
            return false;
        }

        true
    }

    fn abort_pending_tasks(&self) {
        self.pending_tasks.begin_shutdown();
    }

    fn abort_session_tasks(&self) {
        self.session_tasks.begin_shutdown();
        self.ws_orders.begin_shutdown();
    }

    async fn await_pending_tasks(&self) -> anyhow::Result<()> {
        self.pending_tasks.begin_shutdown();
        self.pending_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate AX execution tasks: {e}"))?;
        Ok(())
    }

    async fn await_session_tasks(&self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.session_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate AX execution session tasks: {e}"))?;
        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.clear_order_event_subscription();
        self.abort_session_tasks();
        self.abort_pending_tasks();
        self.http_client.cancel_all_requests();

        if let Err(e) = self.ws_orders.close().await {
            self.shutdown_errors
                .push(format!("AX orders WebSocket shutdown failed: {e}"));
        }

        let (session_result, pending_result) =
            tokio::join!(self.await_session_tasks(), self.await_pending_tasks());
        cleanup_deferred_order_tracking(self.ws_orders.caches());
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

    /// Polls the cache until the account is registered or timeout is reached.
    async fn await_account_registered(&self, timeout_secs: f64) -> anyhow::Result<()> {
        let account_id = self.core.account_id;

        if self.core.cache().account(&account_id).is_some() {
            log::info!("Account {account_id} registered");
            return Ok(());
        }

        let start = Instant::now();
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

impl AxExecutionClient {
    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let http_client = self.http_client.clone();
        let ws_orders = self.ws_orders.clone();
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                Self::apply_instrument(&http_client, &ws_orders, instrument.clone());
            }),
        ));
    }

    fn apply_instrument(
        http_client: &AxHttpClient,
        ws_orders: &AxOrdersWebSocketClient,
        instrument: InstrumentAny,
    ) {
        if instrument.id().venue == *AX_VENUE
            && http_client
                .get_instrument(&instrument.raw_symbol().inner())
                .is_none_or(|cached| cached.ts_init() <= instrument.ts_init())
        {
            http_client.cache_instrument(instrument.clone());
            ws_orders.cache_instrument(instrument);
        }
    }

    fn cache_startup_instruments(&self, instruments: &[InstrumentAny]) {
        let accepted = self.http_client.cache_fresh_instruments(instruments);
        if !accepted.is_empty() {
            self.ws_orders.cache_instruments(&accepted);
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for AxExecutionClient {
    fn is_connected(&self) -> bool {
        self.core.session_established()
            && self.ws_orders.is_active()
            && self.ws_orders.is_authenticated()
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        *AX_VENUE
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        Self::apply_instrument(&self.http_client, &self.ws_orders, instrument);
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.is_connected() && self.pending_tasks.is_open() && self.session_tasks.is_open() {
            return Ok(());
        }

        if self.core.session_established()
            || !self.pending_tasks.is_open()
            || !self.session_tasks.is_open()
        {
            self.teardown_partial_connect().await?;
            self.pending_tasks.start_generation().map_err(|e| {
                anyhow::anyhow!("Failed to start AX execution task generation: {e}")
            })?;
            self.session_tasks.start_generation().map_err(|e| {
                anyhow::anyhow!("Failed to start AX execution session generation: {e}")
            })?;
        }
        let http_client = self.http_client.clone();
        let ws_orders = self.ws_orders.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                http_client.cancel_all_requests();
                ws_orders.begin_shutdown();
            });

        // Reset so requests work after a previous disconnect
        self.http_client.reset_cancellation_token();

        let credential = Credential::resolve(
            self.config.api_key.clone().map(|value| value.into_inner()),
            self.config
                .api_secret
                .clone()
                .map(|value| value.into_inner()),
        )
        .context("API credentials not configured")?;
        let token = self.authenticate(&credential).await?;

        self.http_client
            .request_account_fees()
            .await
            .context("failed to resolve AX account fee rates")?;

        if !self.core.instruments_initialized() {
            let instruments = self
                .http_client
                .request_instruments()
                .await
                .context("failed to request AX instruments")?;

            if instruments.is_empty() {
                log::warn!("No instruments returned from AX");
            } else {
                log::debug!("Loaded {} instruments", instruments.len());

                self.cache_startup_instruments(&instruments);
                self.core.set_instruments_initialized();
            }
        }

        let orders = {
            let cache = self.core.cache();
            let mut orders = cache.orders_refs(Some(&AX_VENUE), None, None, None, None);
            orders.retain(|order| {
                (order.is_open() || order.is_inflight())
                    && order.trader_id() == self.core.trader_id
                    && order
                        .account_id()
                        .is_none_or(|account_id| account_id == self.core.account_id)
                    && cache
                        .client_id(&order.client_order_id())
                        .is_none_or(|client_id| *client_id == self.core.client_id)
            });

            orders
                .into_iter()
                .map(|order| order.cloned())
                .collect::<Vec<_>>()
        };

        for order in orders {
            let symbol = order.instrument_id().symbol.inner();
            let needs_instrument = self.http_client.get_instrument(&symbol).is_none()
                && self
                    .core
                    .cache()
                    .instrument(&order.instrument_id())
                    .is_none();

            if needs_instrument {
                let instrument = self
                    .http_client
                    .request_instrument(symbol)
                    .await
                    .with_context(|| format!("failed to restore AX instrument {symbol}"))?;
                self.http_client.cache_instrument(instrument);
            }

            self.restore_order_tracking(&order, None)?;
        }

        self.ensure_order_event_subscription();
        self.ws_orders.connect(token.expose_secret()).await?;
        log::debug!("Connected to orders WebSocket");

        let stream = self.ws_orders.stream();
        let ws_orders = self.ws_orders.clone();
        let emitter = self.emitter.clone();
        let caches = self.ws_orders.caches().clone();
        let account_id = self.core.account_id;
        let instruments_cache = self.ws_orders.instruments_cache();
        let account_fee_rates = self.http_client.account_fee_rates.clone();
        let clock = self.clock;

        if let Err(e) = self.session_tasks.spawn(async move {
            pin_mut!(stream);
            while let Some(message) = stream.next().await {
                dispatch_ws_message(
                    message,
                    &emitter,
                    &caches,
                    account_id,
                    &instruments_cache,
                    &account_fee_rates,
                    clock,
                );
                ws_orders.send_pending_cancels(None).await;
            }
        }) {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(anyhow::Error::new(e).context(format!(
                    "AX execution startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e.into());
        }

        let session_result = async {
            let account_state = self
                .http_client
                .request_account_state(self.core.account_id)
                .await
                .context("failed to request AX account state")?;

            if !account_state.balances.is_empty() {
                log::debug!(
                    "Received account state with {} balance(s)",
                    account_state.balances.len()
                );
            }
            self.emitter.send_account_state(account_state);

            self.await_account_registered(AX_ACCOUNT_REGISTRATION_TIMEOUT_SECS)
                .await?;

            let ws_orders = self.ws_orders.clone();
            self.session_tasks.spawn(run_auth_token_refresh(
                self.http_client.clone(),
                credential,
                move |token| ws_orders.update_auth_token(token.expose_secret()),
            ))?;
            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "AX execution startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        self.core.set_session_established();
        setup_guard.disarm();
        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.clear_order_event_subscription();
        self.abort_session_tasks();
        self.abort_pending_tasks();
        self.http_client.cancel_all_requests();

        let ws_result = self.ws_orders.close().await;
        let (session_result, pending_result) =
            tokio::join!(self.await_session_tasks(), self.await_pending_tasks());

        let caches = self.ws_orders.caches();

        let mut unresolved: Vec<_> = {
            let mut tracking = caches.cancel_tracking.lock();
            tracking.submissions.clear();
            tracking.direct_cancels.clear();
            tracking.ambiguous_cancel_rejections.clear();
            tracking.intents.values().copied().collect()
        };

        unresolved.sort_unstable();
        cleanup_deferred_order_tracking(caches);
        self.core.clear_session_established();
        ws_result?;
        session_result?;
        pending_result?;

        if !unresolved.is_empty() {
            log::error!(
                "AX cancellations unresolved at disconnect (client order ID, attempted venue ID): {unresolved:?}"
            );
            anyhow::bail!("AX cancellations unresolved at disconnect: {unresolved:?}");
        }

        log::info!("Disconnected: client_id={}", self.core.client_id);
        Ok(())
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        self.update_account_state();
        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let client_order_id = cmd.client_order_id;
        let venue_order_id = self
            .ws_orders
            .orders_metadata()
            .get(&client_order_id)
            .and_then(|metadata| metadata.venue_order_id)
            .or(cmd.venue_order_id);
        let instrument_id = cmd.instrument_id;
        let emitter = self.emitter.clone();
        let ws_orders = self.ws_orders.clone();
        let caches = self.ws_orders.caches().clone();

        // Read immutable order fields from cache before spawning
        let (order_side, order_type, time_in_force) = {
            let cache = self.core.cache();
            match cache.order(&client_order_id) {
                Some(order) => (
                    Some(order.order_side()),
                    order.order_type(),
                    order.time_in_force(),
                ),
                None => (None, OrderType::Limit, TimeInForce::Gtc),
            }
        };

        self.spawn_task("query_order", async move {
            match http_client
                .request_order_status_with_detail(
                    account_id,
                    instrument_id,
                    Some(client_order_id),
                    venue_order_id,
                    order_side,
                    order_type,
                    time_in_force,
                )
                .await
            {
                Ok((report, detail)) => {
                    verify_cancel_query_identity(
                        &caches,
                        client_order_id,
                        venue_order_id,
                        &detail,
                    )?;

                    if let Some(report) =
                        resolve_order_status_report(&http_client, &caches, client_order_id, report)
                            .await?
                    {
                        let confirmed_parent = resolve_cancel_status(
                            &caches,
                            client_order_id,
                            report.venue_order_id,
                            &detail,
                        );
                        cleanup_resolved_order_status_report(&report, &caches);
                        emitter.send_order_status_report(report);
                        ws_orders.send_pending_cancels(confirmed_parent).await;
                    }
                }
                Err(e) => log::warn!("AX query order failed: {e}"),
            }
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

    fn start(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        self.ensure_order_event_subscription();

        if self.core.is_started() {
            return Ok(());
        }

        self.emitter.set_sender(get_exec_event_sender());
        self.core.set_started();
        log::info!(
            "Started: client_id={}, account_id={}, environment={}",
            self.core.client_id,
            self.core.account_id,
            self.config.environment,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        self.clear_order_event_subscription();

        if self.core.is_stopped() {
            return Ok(());
        }

        self.core.set_stopped();
        self.core.clear_session_established();

        self.abort_session_tasks();
        self.abort_pending_tasks();
        cleanup_deferred_order_tracking(self.ws_orders.caches());
        log::info!("Stopped: client_id={}", self.core.client_id);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        self.clear_order_event_subscription();
        self.abort_session_tasks();
        self.abort_pending_tasks();
        let caches = self.ws_orders.caches();
        cleanup_deferred_order_tracking(caches);
        *caches.cancel_tracking.lock() = CancelTracking::default();
        self.core.clear_session_established();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        self.clear_order_event_subscription();
        self.abort_session_tasks();
        self.abort_pending_tasks();
        cleanup_deferred_order_tracking(self.ws_orders.caches());
        self.core.clear_session_established();
        Ok(())
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let self_trade = {
            let cache = self.core.cache();
            let order = cache.try_order(&cmd.client_order_id)?;

            if order.is_closed() {
                log::warn!("Cannot submit closed order {}", order.client_order_id());
                return Ok(());
            }

            let self_trade = match validate_order_for_ax_submit(&order)
                .and_then(|()| validate_order_init_instructions(&cmd.order_init))
                .and_then(|()| self_trade_from_params(cmd.params.as_ref()))
            {
                Ok(self_trade) => self_trade,
                Err(e) => {
                    self.emitter
                        .emit_order_denied(&order, &e.to_string(), Some(cmd.command_id));
                    return Ok(());
                }
            };

            log::debug!("OrderSubmitted client_order_id={}", order.client_order_id());
            self.emitter
                .emit_order_submitted(&order, Some(cmd.command_id));

            self_trade
        };

        self.submit_order_internal(&cmd, self_trade)
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        for (client_order_id, order_init) in cmd
            .order_list
            .client_order_ids
            .iter()
            .zip(cmd.order_inits.iter())
        {
            let submit_cmd = SubmitOrder::new(
                cmd.trader_id,
                cmd.client_id,
                cmd.strategy_id,
                cmd.instrument_id,
                *client_order_id,
                order_init.clone(),
                cmd.exec_algorithm_id,
                cmd.position_id,
                cmd.params.clone(),
                cmd.command_id,
                cmd.ts_init,
                cmd.correlation_id,
                None,
            );
            self.submit_order(submit_cmd)?;
        }
        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        if cmd.trigger_price.is_some() {
            emit_ax_modify_denied(
                &self.emitter,
                self.clock,
                cmd.strategy_id,
                cmd.instrument_id,
                cmd.client_order_id,
                cmd.venue_order_id,
                "AX does not support venue-native trigger prices",
                cmd.command_id,
            );
            return Ok(());
        }

        let tracked_venue_order_id = self
            .ws_orders
            .orders_metadata()
            .get(&cmd.client_order_id)
            .and_then(|metadata| metadata.venue_order_id);

        let venue_order_id = match tracked_venue_order_id.or(cmd.venue_order_id) {
            Some(voi) => voi,
            None => {
                emit_ax_modify_denied(
                    &self.emitter,
                    self.clock,
                    cmd.strategy_id,
                    cmd.instrument_id,
                    cmd.client_order_id,
                    None,
                    "missing venue_order_id",
                    cmd.command_id,
                );
                return Ok(());
            }
        };

        let quantity = match cmd.quantity {
            Some(quantity) => match quantity_to_contracts(quantity) {
                Ok(contracts) => Some(contracts),
                Err(e) => {
                    emit_ax_modify_denied(
                        &self.emitter,
                        self.clock,
                        cmd.strategy_id,
                        cmd.instrument_id,
                        cmd.client_order_id,
                        Some(venue_order_id),
                        &e.to_string(),
                        cmd.command_id,
                    );
                    return Ok(());
                }
            },
            None => None,
        };

        if !self.core.session_established() {
            emit_ax_modify_denied(
                &self.emitter,
                self.clock,
                cmd.strategy_id,
                cmd.instrument_id,
                cmd.client_order_id,
                Some(venue_order_id),
                "AX execution client is not connected",
                cmd.command_id,
            );
            return Ok(());
        }

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let strategy_id = cmd.strategy_id;
        let instrument_id = cmd.instrument_id;
        let ws_orders = self.ws_orders.clone();
        let caches = self.ws_orders.caches().clone();
        let client_order_id = cmd.client_order_id;
        let price = cmd.price;

        caches
            .pending_modifies
            .entry(venue_order_id)
            .and_modify(|(_, count, _)| *count += 1)
            .or_insert((client_order_id, 1, false));

        self.spawn_task("modify_order", async move {
            let mut request = ReplaceOrderRequest::new(venue_order_id.as_str());

            if let Some(price) = price {
                request = request.with_price(price.as_decimal());
            }

            if let Some(contracts) = quantity {
                request = request.with_quantity(contracts);
            }

            match http_client.inner.replace_order(&request).await {
                Ok(resp) => {
                    let new_venue_order_id = match VenueOrderId::new_checked(&resp.oid) {
                        Ok(venue_order_id) => venue_order_id,
                        Err(e) => {
                            log::warn!(
                                "AX replace returned invalid venue order ID for {client_order_id}, awaiting reconciliation: {e}"
                            );
                            mark_ambiguous_replace(&ws_orders, &http_client, &emitter, client_order_id, venue_order_id).await;
                            return Ok(());
                        }
                    };

                    record_replacement_proposal(&caches, client_order_id, venue_order_id, new_venue_order_id);
                    log::debug!(
                        "AX replace received: old={} proposed={new_venue_order_id}",
                        request.oid,
                    );
                }
                // No replace failure is an unambiguous rejection (see
                // `classify_ax_http_failure`); leave the order pending.
                Err(e) => match classify_ax_http_failure(&e) {
                    CommandFailure::NotSent(reason) => {
                        complete_pending_modify(&caches, venue_order_id);
                        emit_ax_modify_denied(
                            &emitter,
                            clock,
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            Some(venue_order_id),
                            &reason,
                            cmd.command_id,
                        );
                        ws_orders.send_pending_cancels(None).await;
                    }
                    CommandFailure::VenueRejected(reason) => {
                        complete_pending_modify(&caches, venue_order_id);
                        emit_ax_modify_rejected(
                            &emitter,
                            clock,
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            Some(venue_order_id),
                            &reason,
                            Some(cmd.command_id),
                        );
                        ws_orders.send_pending_cancels(None).await;
                    }
                    CommandFailure::Ambiguous(reason) => {
                        log::warn!(
                            "Ambiguous AX modify failure for {client_order_id}, awaiting reconciliation: {reason}"
                        );
                        mark_ambiguous_replace(&ws_orders, &http_client, &emitter, client_order_id, venue_order_id).await;
                    }
                },
            }

            Ok(())
        });

        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        let caches = self.ws_orders.caches();
        if defer_cancel(caches, &cmd) {
            let ws_orders = self.ws_orders.clone();
            let http_client = self.http_client.clone();
            let emitter = self.emitter.clone();
            let client_order_id = cmd.client_order_id;
            self.spawn_task("send_pending_cancels", async move {
                ws_orders.send_pending_cancels(None).await;
                recover_ambiguous_cancel(&ws_orders, &http_client, &emitter, client_order_id)
                    .await?;
                Ok(())
            });
        } else {
            self.cancel_order_internal(&cmd);
        }

        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        let cancel_all_command_id = cmd.causation_id.unwrap_or(cmd.command_id);

        if cmd.order_side.is_some() {
            // AX cancel-all has no side parameter, so select matching open
            // orders and cancel their explicit IDs through the batch path.
            let cancels: Vec<CancelOrder> = {
                let cache = self.core.cache();
                cache
                    .orders_open(None, Some(&cmd.instrument_id), None, None, cmd.order_side)
                    .iter()
                    .map(|order| CancelOrder {
                        trader_id: order.trader_id(),
                        client_id: cmd.client_id,
                        strategy_id: order.strategy_id(),
                        instrument_id: order.instrument_id(),
                        client_order_id: order.client_order_id(),
                        venue_order_id: order.venue_order_id(),
                        command_id: cancel_all_command_id,
                        ts_init: cmd.ts_init,
                        params: cmd.params.clone(),
                        correlation_id: cmd.correlation_id,
                        causation_id: cmd.causation_id,
                    })
                    .collect()
            };

            if cancels.is_empty() {
                log::debug!("No open orders to cancel for {}", cmd.instrument_id);
                return Ok(());
            }

            return self.batch_cancel_orders(BatchCancelOrders {
                trader_id: cmd.trader_id,
                client_id: cmd.client_id,
                strategy_id: cmd.strategy_id,
                instrument_id: cmd.instrument_id,
                cancels,
                command_id: cmd.command_id,
                ts_init: cmd.ts_init,
                params: cmd.params,
                correlation_id: cmd.correlation_id,
                causation_id: cmd.causation_id,
            });
        }

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let instrument_id = cmd.instrument_id;
        let command_id = cancel_all_command_id;
        let account_id = self.core.account_id;
        let trader_id = self.core.trader_id;

        // Snapshot open orders so we can emit cancel events after the HTTP request
        let open_orders: Vec<(ClientOrderId, Option<VenueOrderId>, StrategyId)> = {
            let cache = self.core.cache();
            cache
                .orders_open(None, Some(&instrument_id), None, None, None)
                .iter()
                .map(|o| (o.client_order_id(), o.venue_order_id(), o.strategy_id()))
                .collect()
        };

        let caches = self.ws_orders.caches().clone();

        self.spawn_task("cancel_all_orders", async move {
            match http_client.cancel_all_orders(instrument_id).await {
                Ok(()) => {
                    log::debug!("Canceled all orders for {instrument_id}");

                    // AX does not push WS cancel confirmations for HTTP-initiated
                    // cancels, so emit OrderCanceled events locally and clean up
                    // tracking state to prevent duplicates if WS events arrive
                    let ts_event = clock.get_time_ns();

                    for (client_order_id, venue_order_id, strategy_id) in &open_orders {
                        let event = OrderCanceled::new(
                            trader_id,
                            *strategy_id,
                            instrument_id,
                            *client_order_id,
                            UUID4::new(),
                            ts_event,
                            clock.get_time_ns(),
                            false,
                            *venue_order_id,
                            Some(account_id),
                            None,
                            Some(command_id),
                        );
                        emitter.send_order_event(OrderEventAny::Canceled(event));

                        cleanup_terminal_order_tracking_ids(
                            &caches,
                            None,
                            None,
                            Some(*client_order_id),
                        );
                    }
                }
                // A whole-request failure has no per-order venue results and
                // must not fan out per-order rejections.
                Err(e) => match classify_ax_http_failure(&e) {
                    CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                        log::warn!("Cancel-all for {instrument_id} failed: {reason}");
                    }
                    CommandFailure::Ambiguous(reason) => {
                        log::warn!(
                            "Ambiguous AX cancel-all failure for {instrument_id}, awaiting reconciliation: {reason}"
                        );
                    }
                },
            }
            Ok(())
        });

        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        for cancel in &cmd.cancels {
            self.cancel_order_internal(cancel);
        }
        Ok(())
    }

    fn generate_order_status_report_task(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        let core = self.core.clone();
        let caches = self.ws_orders.caches().clone();
        Some(ExecutionReportTask::new(
            async move { client.generate_order_status_report(&command).await },
            move |report| {
                let cache = core.cache();
                report
                    .map(|(report, status)| {
                        finalize_targeted_order_status_report(report, status, &cache, &caches)
                    })
                    .transpose()
            },
        ))
    }

    fn generate_order_status_reports_task(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        let core = self.core.clone();
        let caches = self.ws_orders.caches().clone();
        Some(ExecutionReportTask::new(
            async move { client.generate_order_status_reports(&command).await },
            move |(mut reports, replaced)| {
                finalize_order_status_reports(&mut reports, &replaced, true, &core, &caches);
                Ok(reports)
            },
        ))
    }

    fn generate_fill_reports_task(
        &self,
        cmd: &GenerateFillReports,
    ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { client.generate_fill_reports(command).await },
            Ok,
        ))
    }

    fn generate_position_status_reports_task(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> Option<ExecutionReportTask<Vec<PositionStatusReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { client.generate_position_status_reports(&command).await },
            Ok,
        ))
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let Some((report, status)) = self
            .report_client()
            .generate_order_status_report(cmd)
            .await?
        else {
            return Ok(None);
        };

        let cache = self.core.cache();
        let report =
            finalize_targeted_order_status_report(report, status, &cache, self.ws_orders.caches())?;
        Ok(Some(report))
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let (mut reports, replaced) = self
            .report_client()
            .generate_order_status_reports(cmd)
            .await?;

        finalize_order_status_reports(
            &mut reports,
            &replaced,
            true,
            &self.core,
            self.ws_orders.caches(),
        );
        Ok(reports)
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        self.report_client().generate_fill_reports(cmd).await
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        self.report_client()
            .generate_position_status_reports(cmd)
            .await
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        log::info!("Generating ExecutionMassStatus (lookback_mins={lookback_mins:?})");

        let ts_now = self.clock.get_time_ns();

        let positions_cached = self
            .core
            .cache()
            .positions_open(
                Some(&AX_VENUE),
                None,
                None,
                Some(&self.core.account_id),
                None,
            )
            .into_iter()
            .map(|position| (position.instrument_id, position.quantity.precision))
            .collect();

        let start = lookback_mins
            .map(DurationNanos::try_from_mins)
            .transpose()?
            .map(|lookback| ts_now.saturating_sub(lookback));

        // Floor the declared window at the /fills span cap so it does not overstate coverage
        let fills_span = DurationNanos::try_from_days(u64::try_from(AX_FILLS_MAX_LOOKBACK_DAYS)?)?;
        let fills_floor = ts_now.saturating_sub(fills_span);

        // AX rejects zero-width fill windows, including a zero-minute lookback
        let fills_latest_start = ts_now.saturating_sub(DurationNanos::new(1));
        let declared_start = Some(
            start
                .unwrap_or(fills_floor)
                .max(fills_floor)
                .min(fills_latest_start),
        );

        let order_cmd = GenerateOrderStatusReports::new(
            UUID4::new(),
            ts_now,
            false, // open_only
            None,  // instrument_id
            start,
            None, // end
            None, // params
            None, // correlation_id
            None, // causation_id
        );

        let mut fill_cmd = GenerateFillReports::new(
            UUID4::new(),
            ts_now,
            None, // instrument_id
            None, // venue_order_id
            declared_start,
            Some(ts_now), // end
            None,         // params
            None,         // correlation_id
            None,         // causation_id
        );

        fill_cmd.log_receipt_level = LogLevel::Off;

        let mut position_cmd = GeneratePositionStatusReports::new(
            UUID4::new(),
            ts_now,
            None, // instrument_id
            start,
            None, // end
            None, // params
            None, // correlation_id
            None, // causation_id
        );

        position_cmd.log_receipt_level = LogLevel::Off;

        let (mut order_reports, fill_reports, mut position_reports) = tokio::try_join!(
            async {
                let cid_resolver = |cid| {
                    self.ws_orders
                        .caches()
                        .cid_to_client_order_id
                        .get(&cid)
                        .map(|v| *v)
                };
                let (history, mut replaced) = self
                    .http_client
                    .request_order_history(self.core.account_id, start, None, Some(&cid_resolver))
                    .await?;
                let active = self
                    .http_client
                    .request_order_status_reports(self.core.account_id, Some(&cid_resolver))
                    .await?;
                let mut reports = merge_active_order_reports(history, active, &mut replaced);
                retain_order_status_reports(&mut reports, &order_cmd);
                finalize_order_status_reports(
                    &mut reports,
                    &replaced,
                    false,
                    &self.core,
                    self.ws_orders.caches(),
                );

                Ok::<_, anyhow::Error>(reports)
            },
            self.generate_fill_reports(fill_cmd),
            self.generate_position_status_reports(&position_cmd),
        )?;

        self.add_flat_position_reports(positions_cached, &mut position_reports, ts_now);

        log::info!("Received {} OrderStatusReports", order_reports.len());
        log::info!("Received {} FillReports", fill_reports.len());
        log::info!("Received {} PositionReports", position_reports.len());

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            *AX_VENUE,
            ts_now,
            None,
        );

        // Declare the window so these fills are bounded history, not live fills
        mass_status.set_report_window(declared_start, true);

        update_order_report_timestamps(&mut order_reports, &fill_reports);
        add_special_fill_order_reports(&mut order_reports, &fill_reports);

        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        Ok(Some(mass_status))
    }

    fn register_external_order(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        instrument_id: InstrumentId,
        strategy_id: StrategyId,
        _ts_init: UnixNanos,
    ) {
        let order = self.core.cache().order_owned(&client_order_id);
        if let Some(order) = order {
            if let Err(e) = self.restore_order_tracking(&order, Some(venue_order_id)) {
                log::warn!("Cannot restore AX order {client_order_id}: {e}");
            }

            return;
        }

        self.ws_orders.register_external_order(
            client_order_id,
            venue_order_id,
            instrument_id,
            strategy_id,
        );
    }
}

impl AxExecutionClient {
    fn restore_order_tracking(
        &self,
        order: &OrderAny,
        venue_order_id: Option<VenueOrderId>,
    ) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id();
        let caches = self.ws_orders.caches();

        let instrument = self
            .http_client
            .get_instrument(&order.instrument_id().symbol.inner())
            .or_else(|| {
                self.core
                    .cache()
                    .instrument(&order.instrument_id())
                    .cloned()
            })
            .context("cannot restore AX order without its instrument")?;

        self.http_client.cache_instrument(instrument.clone());
        self.ws_orders.cache_instrument(instrument.clone());
        let cid = client_order_id_to_cid(&client_order_id);
        let cid_owner = caches.cid_to_client_order_id.get(&cid).map(|entry| *entry);
        if cid_owner != Some(client_order_id) {
            reserve_cid_mapping(caches, cid, client_order_id)?;
        }

        let metadata = OrderMetadata {
            trader_id: order.trader_id(),
            strategy_id: order.strategy_id(),
            instrument_id: order.instrument_id(),
            client_order_id,
            order_init: order
                .events()
                .into_iter()
                .rev()
                .find_map(|event| match event {
                    OrderEventAny::Initialized(init) => Some(init.clone()),
                    _ => None,
                }),
            is_accepted: order.status() != OrderStatus::Submitted,
            venue_order_id: order.venue_order_id().or(venue_order_id),
            ts_init: order.init_event().ts_init,
            size_precision: instrument.size_precision(),
            price_precision: instrument.price_precision(),
            quote_currency: instrument.quote_currency(),
        };

        let venue_order_id = caches
            .orders_metadata
            .entry(client_order_id)
            .or_insert(metadata)
            .venue_order_id;

        if let Some(venue_order_id) = venue_order_id {
            caches
                .venue_to_client_id
                .insert(venue_order_id, client_order_id);
        }

        Ok(())
    }

    fn report_client(&self) -> AxReportClient {
        AxReportClient {
            http_client: self.http_client.clone(),
            account_id: self.core.account_id,
            cid_to_client_order_id: self.ws_orders.caches().cid_to_client_order_id.clone(),
        }
    }

    fn add_flat_position_reports(
        &self,
        mut positions_expected: AHashMap<InstrumentId, u8>,
        position_reports: &mut Vec<PositionStatusReport>,
        ts_init: UnixNanos,
    ) {
        for report in position_reports.iter() {
            positions_expected.remove(&report.instrument_id);
        }

        let mut positions_expected: Vec<_> = positions_expected.into_iter().collect();
        positions_expected.sort_unstable_by_key(|(instrument_id, _)| *instrument_id);

        // The successful complete AX positions snapshot establishes absent instruments as flat
        for (instrument_id, precision) in positions_expected {
            position_reports.push(PositionStatusReport::new(
                self.core.account_id,
                instrument_id,
                PositionSide::Flat,
                Quantity::zero(precision),
                ts_init,
                ts_init,
                None,
                None,
                None,
            ));
        }
    }
}

struct AxReportClient {
    http_client: AxHttpClient,
    account_id: AccountId,
    cid_to_client_order_id: Arc<DashMap<u64, ClientOrderId>>,
}

impl AxReportClient {
    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<(OrderStatusReport, AxOrderStatus)>> {
        let cid_map = self.cid_to_client_order_id.clone();
        let cid_resolver = move |cid: u64| cid_map.get(&cid).map(|v| *v);

        let Some((report, status)) = self
            .http_client
            .request_order_report(
                self.account_id,
                cmd.client_order_id,
                cmd.venue_order_id,
                Some(cid_resolver),
            )
            .await?
        else {
            return Ok(None);
        };

        anyhow::ensure!(
            cmd.instrument_id
                .is_none_or(|id| report.instrument_id == id),
            "AX order report instrument does not match requested instrument"
        );
        anyhow::ensure!(
            cmd.venue_order_id
                .is_none_or(|id| report.venue_order_id == id),
            "AX order report venue identity does not match requested order"
        );

        // A CID lookup can span a replacement, so a retired leg cannot resolve the lookup
        anyhow::ensure!(
            cmd.venue_order_id.is_some() || status != AxOrderStatus::Replaced,
            "AX client order ID resolved to replaced venue order {}",
            report.venue_order_id,
        );
        Ok(Some((report, status)))
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<(Vec<OrderStatusReport>, AHashSet<VenueOrderId>)> {
        let cid_map = self.cid_to_client_order_id.clone();
        let cid_resolver = move |cid: u64| cid_map.get(&cid).map(|v| *v);

        let (mut reports, replaced) = if cmd.open_only {
            let active = self
                .http_client
                .request_order_status_reports(self.account_id, Some(&cid_resolver))
                .await?;
            (active, AHashSet::new())
        } else {
            let (reports, mut replaced) = self
                .http_client
                .request_order_history_with_fill_timestamps(
                    self.account_id,
                    cmd.start,
                    cmd.end,
                    Some(&cid_resolver),
                )
                .await?;
            let active = self
                .http_client
                .request_order_status_reports(self.account_id, Some(&cid_resolver))
                .await?;

            (
                merge_active_order_reports(reports, active, &mut replaced),
                replaced,
            )
        };

        if let Some(instrument_id) = cmd.instrument_id {
            reports.retain(|report| report.instrument_id == instrument_id);
        }

        retain_order_status_reports(&mut reports, cmd);
        log_report_receipt(reports.len(), "OrderStatusReport", cmd.log_receipt_level);

        Ok((reports, replaced))
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let log_level = cmd.log_receipt_level;
        let mut reports = self
            .http_client
            .request_fill_reports(self.account_id, cmd.start, cmd.end)
            .await?;

        if let Some(instrument_id) = cmd.instrument_id {
            reports.retain(|report| report.instrument_id == instrument_id);
        }

        if let Some(venue_order_id) = cmd.venue_order_id {
            reports.retain(|report| report.venue_order_id.as_str() == venue_order_id.as_str());
        }

        log_report_receipt(reports.len(), "FillReport", log_level);
        Ok(reports)
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let mut reports = self
            .http_client
            .request_position_reports(self.account_id)
            .await?;

        if let Some(instrument_id) = cmd.instrument_id {
            reports.retain(|report| report.instrument_id == instrument_id);
        }

        log_report_receipt(reports.len(), "PositionStatusReport", cmd.log_receipt_level);
        Ok(reports)
    }
}

fn merge_active_order_reports(
    mut reports: Vec<OrderStatusReport>,
    active: Vec<OrderStatusReport>,
    replaced: &mut AHashSet<VenueOrderId>,
) -> Vec<OrderStatusReport> {
    let active_ids: AHashSet<_> = active.iter().map(|report| report.venue_order_id).collect();
    reports.retain(|report| !active_ids.contains(&report.venue_order_id));
    replaced.retain(|id| !active_ids.contains(id));
    reports.extend(active);
    reports
}

fn log_report_receipt(count: usize, report_type: &str, level: LogLevel) {
    if let Some(level) = map_log_level_to_filter(level).to_level() {
        log::log!(level, "Received {count} {report_type} reports");
    }
}

fn add_special_fill_order_reports(
    order_reports: &mut Vec<OrderStatusReport>,
    fill_reports: &[FillReport],
) {
    for fill in fill_reports {
        if fill
            .venue_order_id
            .as_str()
            .strip_prefix(AX_FILL_ORDER_PREFIX)
            != Some(fill.trade_id.as_str())
        {
            continue;
        }

        let report = OrderStatusReport::new(
            fill.account_id,
            fill.instrument_id,
            fill.client_order_id,
            fill.venue_order_id,
            Some(fill.order_side),
            OrderType::Market,
            TimeInForce::Gtc,
            OrderStatus::Filled,
            fill.last_qty,
            fill.last_qty,
            fill.ts_event,
            fill.ts_event,
            fill.ts_init,
            None,
        )
        .with_avg_px(fill.last_px.as_decimal());
        order_reports.push(report);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Failure emission retains order identity and command correlation"
)]
fn emit_ax_modify_denied(
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    reason: &str,
    causation_id: UUID4,
) {
    log::warn!("AX modify denied for {client_order_id}: {reason}");
    emitter.emit_order_modify_denied_event(
        strategy_id,
        instrument_id,
        client_order_id,
        venue_order_id,
        reason,
        clock.get_time_ns(),
        Some(causation_id),
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "Failure emission retains order identity and command correlation"
)]
fn emit_ax_modify_rejected(
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    reason: &str,
    causation_id: Option<UUID4>,
) {
    log::warn!("AX modify rejected for {client_order_id}: {reason}");
    emitter.emit_order_modify_rejected_event(
        strategy_id,
        instrument_id,
        client_order_id,
        venue_order_id,
        reason,
        clock.get_time_ns(),
        causation_id,
    );
}

/// Dispatches a WebSocket message using the event emitter.
fn dispatch_ws_message(
    message: AxOrdersWsMessage,
    emitter: &ExecutionEventEmitter,
    caches: &OrdersCaches,
    account_id: AccountId,
    instruments: &AtomicMap<Ustr, InstrumentAny>,
    account_fee_rates: &AtomicMap<Option<Ustr>, MakerTakerFeeRates>,
    clock: &'static AtomicTime,
) {
    match message {
        AxOrdersWsMessage::Event(event) => {
            dispatch_order_event(
                *event,
                emitter,
                caches,
                account_id,
                instruments,
                account_fee_rates,
                clock,
            );
        }
        AxOrdersWsMessage::PlaceOrderResponse(resp) => {
            log::debug!(
                "Place order response: rid={} oid={}",
                resp.rid,
                resp.res.oid
            );
        }
        AxOrdersWsMessage::CancelOrderResponse(resp) => {
            log::debug!(
                "Cancel order response: rid={} accepted={}",
                resp.rid,
                resp.res.cxl_rx
            );
        }
        AxOrdersWsMessage::OpenOrdersResponse(resp) => {
            log::debug!("Open orders response: {} orders", resp.res.orders.len());
        }
        AxOrdersWsMessage::PlaceOrderError {
            client_order_id,
            reason,
            command_id,
        } => {
            let Some(metadata) = caches.orders_metadata.get(&client_order_id) else {
                log::error!("Cannot emit rejection for uncached order {client_order_id}");
                return;
            };

            let ts_event = clock.get_time_ns();

            let event = OrderRejected::new(
                metadata.trader_id,
                metadata.strategy_id,
                metadata.instrument_id,
                client_order_id,
                account_id,
                reason.into(),
                UUID4::new(),
                ts_event,
                ts_event,
                false,
                false,
                command_id,
            );
            emitter.send_order_event(OrderEventAny::Rejected(event));
            drop(metadata);
            cleanup_terminal_order_tracking_ids(
                caches,
                None,
                Some(client_order_id_to_cid(&client_order_id)),
                Some(client_order_id),
            );
        }
        AxOrdersWsMessage::CancelOrderError {
            client_order_id,
            reason,
            command_id,
        } => {
            let Some((command_id, attempted_id)) = consume_cancel_denial(caches, command_id) else {
                return;
            };

            let Some(metadata) = caches.orders_metadata.get(&client_order_id) else {
                log::error!("Cannot emit cancel denial for uncached order {client_order_id}");
                return;
            };

            emitter.emit_order_cancel_denied_event(
                metadata.strategy_id,
                metadata.instrument_id,
                client_order_id,
                attempted_id.or(metadata.venue_order_id),
                &reason,
                clock.get_time_ns(),
                command_id,
            );
        }
        AxOrdersWsMessage::Error(err) => {
            log::debug!("WebSocket error: {}", err.message);
        }
        AxOrdersWsMessage::Reconnected => {
            log::info!("WebSocket reconnected");
        }
        AxOrdersWsMessage::Authenticated => {
            log::debug!("WebSocket authenticated");
        }
    }
}

fn dispatch_order_event(
    event: AxWsOrderEvent,
    emitter: &ExecutionEventEmitter,
    caches: &OrdersCaches,
    account_id: AccountId,
    instruments: &AtomicMap<Ustr, InstrumentAny>,
    account_fee_rates: &AtomicMap<Option<Ustr>, MakerTakerFeeRates>,
    clock: &'static AtomicTime,
) {
    let (order, replacement_id) = match &event {
        AxWsOrderEvent::Acknowledged(msg) => (Some(&msg.o), None),
        AxWsOrderEvent::PartiallyFilled(msg) => (Some(&msg.o), None),
        AxWsOrderEvent::Filled(msg) => (Some(&msg.o), None),
        AxWsOrderEvent::Canceled(msg) => (Some(&msg.o), None),
        AxWsOrderEvent::Rejected(msg) => (Some(&msg.o), None),
        AxWsOrderEvent::Expired(msg) => (Some(&msg.o), None),
        AxWsOrderEvent::Replaced(msg) => {
            (Some(msg.ro.as_ref()), replacement_venue_order_id(msg).ok())
        }
        AxWsOrderEvent::DoneForDay(msg) => (Some(&msg.o), None),
        AxWsOrderEvent::Heartbeat | AxWsOrderEvent::CancelRejected(_) => (None, None),
    };

    let allow_previous = matches!(
        &event,
        AxWsOrderEvent::PartiallyFilled(_) | AxWsOrderEvent::Filled(_)
    );

    if let Some(order) = order
        && !is_valid_order_update(order, caches, replacement_id, allow_previous)
    {
        log::warn!(
            "Deferring stale or malformed AX order update, order_id={}",
            order.oid
        );
        return;
    }

    match event {
        AxWsOrderEvent::Heartbeat => {}
        AxWsOrderEvent::Acknowledged(msg) => {
            if let Some(event) =
                create_order_accepted(&msg.o, msg.ts, msg.tn, caches, account_id, clock)
            {
                emitter.send_order_event(OrderEventAny::Accepted(event));
            } else if let Some(report) = create_order_status_report(
                &msg.o,
                OrderStatus::Accepted,
                msg.ts,
                msg.tn,
                caches,
                account_id,
                instruments,
                clock,
            ) {
                emitter.send_order_status_report(report);
            }
        }
        AxWsOrderEvent::PartiallyFilled(msg) => {
            dispatch_fill_event(
                &msg.o,
                &msg.xs,
                msg.ts,
                msg.tn,
                emitter,
                caches,
                account_id,
                instruments,
                account_fee_rates,
                false,
                clock,
            );
        }
        AxWsOrderEvent::Filled(msg) => {
            dispatch_fill_event(
                &msg.o,
                &msg.xs,
                msg.ts,
                msg.tn,
                emitter,
                caches,
                account_id,
                instruments,
                account_fee_rates,
                true,
                clock,
            );
        }
        AxWsOrderEvent::Canceled(msg) => {
            if let Some(event) =
                create_order_canceled(&msg.o, msg.ts, msg.tn, caches, account_id, clock)
            {
                emitter.send_order_event(OrderEventAny::Canceled(event));
            } else if let Some(report) = create_order_status_report(
                &msg.o,
                OrderStatus::Canceled,
                msg.ts,
                msg.tn,
                caches,
                account_id,
                instruments,
                clock,
            ) {
                emitter.send_order_status_report(report);
            } else {
                return;
            }

            cleanup_canceled_order_tracking(&msg.o, caches);
        }
        AxWsOrderEvent::Rejected(msg) => {
            let reason = AxOrderRejectReason::reason_str(msg.r, msg.txt.as_deref())
                .unwrap_or_else(|| "UNKNOWN".to_string());

            if let Some(event) =
                create_order_rejected(&msg.o, &reason, msg.ts, msg.tn, caches, account_id, clock)
            {
                emitter.send_order_event(OrderEventAny::Rejected(event));
            } else {
                return;
            }
            cleanup_terminal_order_tracking(&msg.o, caches);
        }
        AxWsOrderEvent::Expired(msg) => {
            // AX reports an unfilled IOC/FOK as EXPIRED; Nautilus models those as canceled
            let as_canceled = matches!(msg.o.tif, AxTimeInForce::Ioc | AxTimeInForce::Fok);
            let event = if as_canceled {
                create_order_canceled(&msg.o, msg.ts, msg.tn, caches, account_id, clock)
                    .map(OrderEventAny::Canceled)
            } else {
                create_order_expired(&msg.o, msg.ts, msg.tn, caches, account_id, clock)
                    .map(OrderEventAny::Expired)
            };

            if let Some(event) = event {
                emitter.send_order_event(event);
            } else if let Some(report) = create_order_status_report(
                &msg.o,
                if as_canceled {
                    OrderStatus::Canceled
                } else {
                    OrderStatus::Expired
                },
                msg.ts,
                msg.tn,
                caches,
                account_id,
                instruments,
                clock,
            ) {
                emitter.send_order_status_report(report);
            } else {
                return;
            }
            cleanup_terminal_order_tracking(&msg.o, caches);
        }
        AxWsOrderEvent::Replaced(msg) => {
            let replacement_venue_order_id = match replacement_venue_order_id(&msg) {
                Ok(venue_order_id) => venue_order_id,
                Err(e) => {
                    log::warn!("Invalid AX replace event, awaiting reconciliation: {e}");
                    return;
                }
            };

            let order = msg.no.as_deref().unwrap_or(&msg.ro);

            if let Some(event) = create_order_updated(
                order,
                &msg.ro,
                replacement_venue_order_id,
                (msg.ts, msg.tn),
                caches,
                account_id,
                clock,
            ) {
                emitter.send_order_event(OrderEventAny::Updated(event));
            } else if lookup_order_metadata(&msg.ro, caches).is_none()
                && let Some(report) = create_order_status_report(
                    order,
                    OrderStatus::Accepted,
                    msg.ts,
                    msg.tn,
                    caches,
                    account_id,
                    instruments,
                    clock,
                )
            {
                emitter.send_order_status_report(report);
            }
        }
        AxWsOrderEvent::DoneForDay(msg) => {
            if let Some(event) =
                create_order_expired(&msg.o, msg.ts, msg.tn, caches, account_id, clock)
            {
                emitter.send_order_event(OrderEventAny::Expired(event));
            } else if let Some(report) = create_order_status_report(
                &msg.o,
                OrderStatus::Expired,
                msg.ts,
                msg.tn,
                caches,
                account_id,
                instruments,
                clock,
            ) {
                emitter.send_order_status_report(report);
            } else {
                return;
            }
            cleanup_terminal_order_tracking(&msg.o, caches);
        }
        AxWsOrderEvent::CancelRejected(msg) => {
            let Ok(venue_order_id) = VenueOrderId::new_checked(&msg.oid) else {
                log::warn!("Invalid AX cancel rejection order ID");
                return;
            };

            let reason = match msg.r {
                AxCancelRejectionReason::Unknown => msg
                    .txt
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or(msg.r.as_ref()),
                _ => msg.r.as_ref(),
            };

            let modify_rejected = reason == AX_POST_ONLY_REJECT;

            let client_order_id = caches
                .venue_to_client_id
                .get(&venue_order_id)
                .map(|entry| *entry)
                .or_else(|| {
                    modify_rejected
                        .then(|| {
                            caches
                                .pending_modifies
                                .get(&venue_order_id)
                                .map(|entry| entry.0)
                        })
                        .flatten()
                });

            if let Some(client_order_id) = client_order_id
                && let Some(metadata) = caches.orders_metadata.get(&client_order_id)
                && (modify_rejected
                    || metadata
                        .venue_order_id
                        .is_none_or(|current| current == venue_order_id))
            {
                let strategy_id = metadata.strategy_id;
                let instrument_id = metadata.instrument_id;
                if modify_rejected {
                    let active_venue_order_id = metadata.venue_order_id.unwrap_or(venue_order_id);
                    drop(metadata);
                    complete_pending_modify(caches, venue_order_id);
                    emit_ax_modify_rejected(
                        emitter,
                        clock,
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        Some(active_venue_order_id),
                        reason,
                        None,
                    );

                    if let Some(order) = &msg.o
                        && matches!(
                            order.o,
                            AxOrderStatus::Filled
                                | AxOrderStatus::Canceled
                                | AxOrderStatus::Expired
                        )
                    {
                        cleanup_terminal_order_tracking(order, caches);
                    }
                } else {
                    let trader_id = metadata.trader_id;
                    let ts_init = metadata.ts_init;
                    drop(metadata);

                    let event = OrderCancelRejected::new(
                        trader_id,
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        Ustr::from(reason),
                        UUID4::new(),
                        clock.get_time_ns(),
                        ts_init,
                        false,
                        Some(venue_order_id),
                        Some(account_id),
                        resolve_cancel_rejection_causation_id(
                            caches,
                            client_order_id,
                            venue_order_id,
                        ),
                    );
                    emitter.send_order_event(OrderEventAny::CancelRejected(event));
                }
            } else {
                log::debug!(
                    "Could not find metadata for cancel rejected order {}",
                    msg.oid
                );
            }
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn dispatch_fill_event(
    order: &AxWsOrder,
    execution: &AxWsTradeExecution,
    ts: i64,
    tn: i64,
    emitter: &ExecutionEventEmitter,
    caches: &OrdersCaches,
    account_id: AccountId,
    instruments: &AtomicMap<Ustr, InstrumentAny>,
    account_fee_rates: &AtomicMap<Option<Ustr>, MakerTakerFeeRates>,
    complete: bool,
    clock: &'static AtomicTime,
) {
    if order.o == AxOrderStatus::Unknown || order.tif == AxTimeInForce::Unknown {
        log::warn!(
            "Unknown AX order classification in fill, order_id={}, instrument={}, trade_id={}, state={}, time_in_force={}",
            order.oid,
            order.s,
            execution.tid,
            order.o,
            order.tif,
        );
    }

    if execution.s != order.s {
        log::warn!("Deferring inconsistent AX fill, trade_id={}", execution.tid);
        return;
    }

    let commission =
        match calculate_fill_commission(order, execution, instruments, account_fee_rates) {
            Ok(commission) => commission,
            Err(e) => {
                log::warn!(
                    "Cannot calculate AX commission for trade_id={}: {e}",
                    execution.tid
                );
                return;
            }
        };

    if let Some(event) = create_order_filled(
        order, execution, ts, tn, caches, account_id, commission, clock,
    ) {
        let current = caches
            .orders_metadata
            .get(&event.client_order_id)
            .and_then(|metadata| metadata.venue_order_id);

        if let Some(parent) = current
            && parent != event.venue_order_id
            && caches.pending_modifies.contains_key(&parent)
            && !caches.pending_modifies.contains_key(&event.venue_order_id)
        {
            record_replacement_venue_id(
                caches,
                event.client_order_id,
                parent,
                event.venue_order_id,
                false,
            );
        }

        let needs_acceptance =
            lookup_order_metadata(order, caches).is_some_and(|metadata| !metadata.is_accepted);

        if needs_acceptance
            && let Some(accepted) = create_order_accepted(order, ts, tn, caches, account_id, clock)
        {
            emitter.send_order_event(OrderEventAny::Accepted(accepted));
        }

        emitter.send_order_event(OrderEventAny::Filled(event));
    } else if let Some(report) = create_fill_report(
        order,
        execution,
        ts,
        tn,
        caches,
        account_id,
        instruments,
        commission,
        clock,
    ) {
        emitter.send_fill_report(report);
    } else {
        return;
    }

    if complete {
        cleanup_terminal_order_tracking(order, caches);
    }
}

fn calculate_fill_commission(
    order: &AxWsOrder,
    execution: &AxWsTradeExecution,
    instruments: &AtomicMap<Ustr, InstrumentAny>,
    account_fee_rates: &AtomicMap<Option<Ustr>, MakerTakerFeeRates>,
) -> anyhow::Result<Money> {
    let instruments = instruments.load();
    let instrument = instruments
        .get(&order.s)
        .context("AX fill instrument is not cached")?;
    let rates = account_fee_rates.load();
    let rates = rates
        .get(&execution.aid.or(order.aid))
        .context("AX fill account fee rates are not cached")?;

    let liquidity_side = if execution.agg {
        LiquiditySide::Taker
    } else {
        LiquiditySide::Maker
    };

    let rate = rates.rate_for(liquidity_side)?;

    // Keep notional in Decimal so sub-cent rounding happens only after applying the rate
    let commission = Decimal::from(execution.q)
        .checked_mul(execution.p.abs())
        .and_then(|notional| notional.checked_mul(instrument.multiplier().as_decimal()))
        .and_then(|notional| notional.checked_mul(rate))
        .context("AX fill commission calculation overflow")?;

    Money::from_decimal(commission, Currency::USD())
        .context("failed to convert AX fill commission to Money")
}

pub(crate) fn lookup_order_metadata<'a>(
    order: &AxWsOrder,
    caches: &'a OrdersCaches,
) -> Option<dashmap::mapref::one::Ref<'a, ClientOrderId, OrderMetadata>> {
    let client_order_id = VenueOrderId::new_checked(&order.oid)
        .ok()
        .and_then(|venue_order_id| {
            caches
                .venue_to_client_id
                .get(&venue_order_id)
                .map(|entry| *entry)
        });

    if let Some(client_order_id) = client_order_id
        && let Some(metadata) = caches.orders_metadata.get(&client_order_id)
    {
        return Some(metadata);
    }

    if let Some(cid) = order.cid
        && let Some(client_order_id) = caches.cid_to_client_order_id.get(&cid).map(|entry| *entry)
        && let Some(metadata) = caches.orders_metadata.get(&client_order_id)
    {
        return Some(metadata);
    }

    None
}

fn is_valid_order_update(
    order: &AxWsOrder,
    caches: &OrdersCaches,
    replacement_id: Option<VenueOrderId>,
    allow_previous: bool,
) -> bool {
    let Ok(venue_order_id) = VenueOrderId::new_checked(&order.oid) else {
        return false;
    };

    let Some(metadata) = lookup_order_metadata(order, caches) else {
        return true;
    };

    if metadata.instrument_id.symbol.inner() != order.s {
        return false;
    }

    if let Some(order_init) = &metadata.order_init
        && order_init.order_side != OrderSide::from(order.d)
    {
        return false;
    }

    let is_current = metadata
        .venue_order_id
        .is_none_or(|current| current == venue_order_id || replacement_id == Some(current));
    let client_order_id = metadata.client_order_id;
    drop(metadata);

    is_current
        || (allow_previous
            && caches
                .venue_to_client_id
                .get(&venue_order_id)
                .is_some_and(|mapped| *mapped == client_order_id))
}

pub(crate) fn replacement_venue_order_id(
    message: &crate::websocket::messages::AxWsOrderReplaced,
) -> anyhow::Result<VenueOrderId> {
    match (&message.noid, &message.no) {
        (Some(noid), Some(order)) if noid == &order.oid => {
            VenueOrderId::new_checked(noid).map_err(anyhow::Error::from)
        }
        (None, None) => VenueOrderId::new_checked(&message.ro.oid).map_err(anyhow::Error::from),
        _ => anyhow::bail!("Inconsistent AX replacement order identity"),
    }
}

pub(crate) fn create_order_accepted(
    order: &AxWsOrder,
    event_ts: i64,
    event_tn: i64,
    caches: &OrdersCaches,
    account_id: AccountId,
    clock: &'static AtomicTime,
) -> Option<OrderAccepted> {
    if !is_valid_order_update(order, caches, None, false) {
        return None;
    }

    let ts_event = ax_timestamp_stn_to_unix_nanos(event_ts, event_tn)
        .map_err(|e| log::error!("{e}"))
        .ok()?;
    let venue_order_id = VenueOrderId::new_checked(&order.oid).ok()?;
    let metadata = lookup_order_metadata(order, caches)?;

    if metadata.is_accepted {
        return None;
    }

    let client_order_id = metadata.client_order_id;
    let trader_id = metadata.trader_id;
    let strategy_id = metadata.strategy_id;
    let instrument_id = metadata.instrument_id;
    drop(metadata);

    let mut entry = caches.orders_metadata.get_mut(&client_order_id)?;
    if entry.is_accepted
        || entry
            .venue_order_id
            .is_some_and(|current| current != venue_order_id)
    {
        return None;
    }

    entry.venue_order_id = Some(venue_order_id);
    entry.is_accepted = true;
    drop(entry);
    caches
        .venue_to_client_id
        .insert(venue_order_id, client_order_id);

    Some(OrderAccepted::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        venue_order_id,
        account_id,
        UUID4::new(),
        ts_event,
        clock.get_time_ns(),
        false,
        None,
    ))
}

pub(crate) fn create_order_updated(
    order: &AxWsOrder,
    replaced_order: &AxWsOrder,
    replacement_venue_order_id: VenueOrderId,
    event_timestamp: (i64, i64),
    caches: &OrdersCaches,
    account_id: AccountId,
    clock: &'static AtomicTime,
) -> Option<OrderUpdated> {
    let metadata = lookup_order_metadata(order, caches)
        .or_else(|| lookup_order_metadata(replaced_order, caches))?;

    if metadata.instrument_id.symbol.inner() != order.s
        || metadata
            .order_init
            .as_ref()
            .is_some_and(|order_init| order_init.order_side != OrderSide::from(order.d))
    {
        log::warn!(
            "Deferring inconsistent AX replacement, order_id={}",
            order.oid
        );
        return None;
    }

    let client_order_id = metadata.client_order_id;
    let trader_id = metadata.trader_id;
    let strategy_id = metadata.strategy_id;
    let instrument_id = metadata.instrument_id;
    let price_precision = metadata.price_precision;
    let size_precision = metadata.size_precision;
    drop(metadata);

    let ts_event = ax_timestamp_stn_to_unix_nanos(event_timestamp.0, event_timestamp.1)
        .map_err(|e| log::error!("{e}"))
        .ok()?;

    let quantity = Quantity::from_decimal_dp(Decimal::from(order.q), size_precision).ok()?;
    let price = Some(Price::from_decimal_dp(order.p, price_precision).ok()?);
    let previous_venue_order_id = VenueOrderId::new_checked(&replaced_order.oid).ok()?;

    if !record_replacement_venue_id(
        caches,
        client_order_id,
        previous_venue_order_id,
        replacement_venue_order_id,
        true,
    ) {
        return None;
    }

    complete_pending_modify(caches, previous_venue_order_id);

    Some(OrderUpdated::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        quantity,
        UUID4::new(),
        ts_event,
        clock.get_time_ns(),
        false,
        Some(replacement_venue_order_id),
        Some(account_id),
        price,
        None, // trigger_price
        None, // protection_price
        false,
        None,
    ))
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn create_order_filled(
    order: &AxWsOrder,
    execution: &AxWsTradeExecution,
    event_ts: i64,
    event_tn: i64,
    caches: &OrdersCaches,
    account_id: AccountId,
    commission: Money,
    clock: &'static AtomicTime,
) -> Option<OrderFilled> {
    let venue_order_id = VenueOrderId::new_checked(&order.oid).ok()?;
    let metadata = lookup_order_metadata(order, caches)?;

    let ts_event = ax_timestamp_stn_to_unix_nanos(event_ts, event_tn)
        .map_err(|e| log::error!("{e}"))
        .ok()?;

    let last_qty =
        Quantity::from_decimal_dp(Decimal::from(execution.q), metadata.size_precision).ok()?;
    let last_px = Price::from_decimal_dp(execution.p, metadata.price_precision).ok()?;

    let order_side = metadata.order_init.as_ref().map_or_else(
        || OrderSide::from(order.d),
        |order_init| order_init.order_side,
    );
    let order_type = metadata
        .order_init
        .as_ref()
        .map_or(OrderType::Limit, |order_init| order_init.order_type);
    let trade_id = TradeId::new_checked(&execution.tid).ok()?;

    let liquidity_side = if execution.agg {
        LiquiditySide::Taker
    } else {
        LiquiditySide::Maker
    };

    Some(OrderFilled::new(
        metadata.trader_id,
        metadata.strategy_id,
        metadata.instrument_id,
        metadata.client_order_id,
        venue_order_id,
        account_id,
        trade_id,
        order_side,
        order_type,
        last_qty,
        last_px,
        metadata.quote_currency,
        liquidity_side,
        UUID4::new(),
        ts_event,
        clock.get_time_ns(),
        false,
        None,
        Some(commission),
        None,
        None,
    ))
}

pub(crate) fn create_order_canceled(
    order: &AxWsOrder,
    event_ts: i64,
    event_tn: i64,
    caches: &OrdersCaches,
    account_id: AccountId,
    clock: &'static AtomicTime,
) -> Option<OrderCanceled> {
    let venue_order_id = VenueOrderId::new_checked(&order.oid).ok()?;
    let metadata = lookup_order_metadata(order, caches)?;

    let ts_event = ax_timestamp_stn_to_unix_nanos(event_ts, event_tn)
        .map_err(|e| log::error!("{e}"))
        .ok()?;

    Some(OrderCanceled::new(
        metadata.trader_id,
        metadata.strategy_id,
        metadata.instrument_id,
        metadata.client_order_id,
        UUID4::new(),
        ts_event,
        clock.get_time_ns(),
        false,
        Some(venue_order_id),
        Some(account_id),
        None,
        None,
    ))
}

pub(crate) fn create_order_expired(
    order: &AxWsOrder,
    event_ts: i64,
    event_tn: i64,
    caches: &OrdersCaches,
    account_id: AccountId,
    clock: &'static AtomicTime,
) -> Option<OrderExpired> {
    let venue_order_id = VenueOrderId::new_checked(&order.oid).ok()?;
    let metadata = lookup_order_metadata(order, caches)?;

    let ts_event = ax_timestamp_stn_to_unix_nanos(event_ts, event_tn)
        .map_err(|e| log::error!("{e}"))
        .ok()?;

    Some(OrderExpired::new(
        metadata.trader_id,
        metadata.strategy_id,
        metadata.instrument_id,
        metadata.client_order_id,
        UUID4::new(),
        ts_event,
        clock.get_time_ns(),
        false,
        Some(venue_order_id),
        Some(account_id),
        None,
    ))
}

pub(crate) fn create_order_rejected(
    order: &AxWsOrder,
    reason: &str,
    event_ts: i64,
    event_tn: i64,
    caches: &OrdersCaches,
    account_id: AccountId,
    clock: &'static AtomicTime,
) -> Option<OrderRejected> {
    let metadata = lookup_order_metadata(order, caches)?;

    let ts_event = ax_timestamp_stn_to_unix_nanos(event_ts, event_tn)
        .map_err(|e| log::error!("{e}"))
        .ok()?;
    let due_post_only = reason.contains(AX_POST_ONLY_REJECT);

    Some(OrderRejected::new(
        metadata.trader_id,
        metadata.strategy_id,
        metadata.instrument_id,
        metadata.client_order_id,
        account_id,
        Ustr::from(reason),
        UUID4::new(),
        ts_event,
        clock.get_time_ns(),
        false,
        due_post_only,
        None,
    ))
}

fn cleanup_closed_order_status_report(report: &OrderStatusReport, caches: &OrdersCaches) {
    if caches.pending_modifies.contains_key(&report.venue_order_id) {
        return;
    }

    cleanup_resolved_order_status_report(report, caches);
}

fn finalize_order_status_reports(
    reports: &mut [OrderStatusReport],
    replaced: &AHashSet<VenueOrderId>,
    live_check: bool,
    core: &ExecutionClientCore,
    caches: &OrdersCaches,
) {
    let cache = core.cache();

    for report in reports {
        let venue_order_id = report.venue_order_id;
        let owner = cache.client_order_id(&venue_order_id).copied().or_else(|| {
            let owner = *caches.venue_to_client_id.get(&venue_order_id)?;
            let current = caches.orders_metadata.get(&owner)?.venue_order_id;

            // A pending replace on the core's venue ID links the adapter's confirmed ID
            let core_venue_order_id = cache.order(&owner)?.venue_order_id()?;
            let pending = caches.pending_modifies.get(&core_venue_order_id)?;
            (current == Some(venue_order_id) && pending.0 == owner).then_some(owner)
        });

        if let Some(owner) = owner {
            report.client_order_id = Some(owner);
        } else if let Some(client_order_id) = report.client_order_id
            && let Some(cached_venue_order_id) = cache
                .order(&client_order_id)
                .and_then(|order| order.venue_order_id())
            && cached_venue_order_id != venue_order_id
        {
            log::debug!(
                "AX order {} reuses client order ID {client_order_id} of cached order {cached_venue_order_id}; reconciling by venue order ID",
                report.venue_order_id,
            );
            report.client_order_id = None;
        }

        finalize_order_status_report(
            report,
            replaced.contains(&venue_order_id),
            live_check,
            &cache,
            caches,
        );
    }
}

fn finalize_targeted_order_status_report(
    mut report: OrderStatusReport,
    status: AxOrderStatus,
    cache: &Cache,
    caches: &OrdersCaches,
) -> anyhow::Result<OrderStatusReport> {
    if !report.order_status.is_closed() {
        let client_order_id = cache
            .client_order_id(&report.venue_order_id)
            .copied()
            .or(report.client_order_id);

        if let Some(client_order_id) = client_order_id {
            report.client_order_id = Some(client_order_id);
            let current = caches
                .orders_metadata
                .get(&client_order_id)
                .and_then(|metadata| metadata.venue_order_id)
                .or_else(|| {
                    cache
                        .order(&client_order_id)
                        .and_then(|order| order.venue_order_id())
                });

            if let Some(current) = current {
                let unapplied_venue_id = cache.order(&client_order_id).is_none_or(|order| {
                    order
                        .events_ref()
                        .iter()
                        .all(|event| event.venue_order_id() != Some(report.venue_order_id))
                });
                let pending_proposal = unapplied_venue_id
                    && caches
                        .venue_to_client_id
                        .get(&report.venue_order_id)
                        .is_some_and(|owner| *owner == client_order_id)
                    && caches
                        .pending_modifies
                        .get(&current)
                        .is_some_and(|pending| pending.0 == client_order_id);

                anyhow::ensure!(
                    report.venue_order_id == current || pending_proposal,
                    "AX open order status report for prior venue order {} raced with current venue order {current}",
                    report.venue_order_id,
                );
            }
        }
    }

    finalize_order_status_report(
        &mut report,
        status == AxOrderStatus::Replaced,
        true,
        cache,
        caches,
    );
    Ok(report)
}

fn finalize_order_status_report(
    report: &mut OrderStatusReport,
    replaced: bool,
    live_check: bool,
    cache: &Cache,
    caches: &OrdersCaches,
) {
    if !report.order_status.is_closed() {
        return;
    }

    let owner = report.client_order_id.or_else(|| {
        caches
            .venue_to_client_id
            .get(&report.venue_order_id)
            .map(|owner| *owner)
    });

    if let Some(owner) = owner
        && let Some(order) = cache.order(&owner)
    {
        if replaced && order.venue_order_id().is_none() && order.is_inflight() {
            // A retired venue ID cannot establish the first acknowledgement of a live order
            if live_check {
                report.client_order_id = None;
            }

            return;
        }

        if let Some(current) = order.venue_order_id()
            && ((live_check && order.has_pending_update_command())
                || caches
                    .pending_modifies
                    .get(&current)
                    .is_some_and(|pending| pending.0 == owner))
        {
            // AX retires the venue ID before the core confirms the logical order's amendment
            if live_check
                && replaced
                && report.client_order_id == Some(owner)
                && (current == report.venue_order_id
                    || !order.venue_order_ids().contains(&&report.venue_order_id))
            {
                report.order_status = OrderStatus::PendingUpdate;
            }

            return;
        }
    }

    cleanup_closed_order_status_report(report, caches);
}

fn cleanup_resolved_order_status_report(report: &OrderStatusReport, caches: &OrdersCaches) {
    if !report.order_status.is_closed() {
        return;
    }

    let client_order_id = report.client_order_id.or_else(|| {
        caches
            .venue_to_client_id
            .get(&report.venue_order_id)
            .map(|entry| *entry)
    });

    if let Some(client_order_id) = client_order_id
        && let Some(metadata) = caches.orders_metadata.get(&client_order_id)
        && metadata
            .venue_order_id
            .is_some_and(|current| current != report.venue_order_id)
    {
        return;
    }

    cleanup_terminal_order_tracking_ids(
        caches,
        Some(&report.venue_order_id),
        report.client_order_id.as_ref().map(client_order_id_to_cid),
        report.client_order_id,
    );
}

pub(crate) fn cleanup_terminal_order_tracking(order: &AxWsOrder, caches: &OrdersCaches) {
    if !is_valid_order_update(order, caches, None, false) {
        return;
    }

    let Ok(venue_order_id) = VenueOrderId::new_checked(&order.oid) else {
        return;
    };

    cleanup_terminal_order_tracking_ids(caches, Some(&venue_order_id), order.cid, None);
}

fn cleanup_canceled_order_tracking(order: &AxWsOrder, caches: &OrdersCaches) {
    if order.o == AxOrderStatus::Canceled
        && let Ok(id) = VenueOrderId::new_checked(&order.oid)
        && cancel_attempted_after_ambiguous_replace(caches, id)
    {
        caches.pending_modifies.remove(&id);
    }

    cleanup_terminal_order_tracking(order, caches);
}

fn cleanup_terminal_order_tracking_ids(
    caches: &OrdersCaches,
    venue_order_id: Option<&VenueOrderId>,
    cid: Option<u64>,
    known_client_order_id: Option<ClientOrderId>,
) {
    // A terminal parent can precede the replacement result on the stream
    if let Some(id) = venue_order_id
        && let Some(mut pending) = caches.pending_modifies.get_mut(id)
    {
        pending.2 = true;
        return;
    }

    let client_order_id = venue_order_id
        .and_then(|venue_order_id| {
            caches
                .venue_to_client_id
                .remove(venue_order_id)
                .map(|(_, v)| v)
        })
        .or_else(|| cid.and_then(|cid| caches.cid_to_client_order_id.remove(&cid).map(|(_, v)| v)))
        .or(known_client_order_id);

    if let Some(client_order_id) = client_order_id {
        caches.orders_metadata.remove(&client_order_id);
        discard_pending_cancels(caches, client_order_id);
        caches
            .pending_modifies
            .retain(|_, (owner, _, _)| *owner != client_order_id);
        caches
            .venue_to_client_id
            .retain(|_, mapped_client_order_id| *mapped_client_order_id != client_order_id);
        caches
            .cid_to_client_order_id
            .retain(|_, mapped_client_order_id| *mapped_client_order_id != client_order_id);
    }

    if let Some(venue_order_id) = venue_order_id {
        caches
            .cancel_tracking
            .lock()
            .ambiguous_replaces
            .remove(venue_order_id);
    }

    if let Some(cid) = cid {
        caches.cid_to_client_order_id.remove(&cid);
    }
}

fn defer_cancel(caches: &OrdersCaches, cmd: &CancelOrder) -> bool {
    let mut tracking = caches.cancel_tracking.lock();
    let metadata = caches.orders_metadata.get(&cmd.client_order_id);
    let active = metadata
        .as_ref()
        .and_then(|metadata| metadata.venue_order_id)
        .or(cmd.venue_order_id);

    let deferrable = match active {
        Some(active) => metadata.is_some() && caches.pending_modifies.contains_key(&active),
        None => metadata.is_some() || tracking.submissions.contains(&cmd.client_order_id),
    };

    if deferrable {
        tracking
            .intents
            .entry(cmd.command_id)
            .or_insert((cmd.client_order_id, None));
    }

    deferrable
}

async fn mark_ambiguous_replace(
    ws_orders: &AxOrdersWebSocketClient,
    http_client: &AxHttpClient,
    emitter: &ExecutionEventEmitter,
    client_order_id: ClientOrderId,
    parent: VenueOrderId,
) {
    let caches = ws_orders.caches();
    if caches.pending_modifies.contains_key(&parent) {
        caches
            .cancel_tracking
            .lock()
            .ambiguous_replaces
            .insert(parent);
    }

    if let Err(e) = recover_ambiguous_cancel(ws_orders, http_client, emitter, client_order_id).await
    {
        log::warn!("AX cancellation recovery failed for {client_order_id}: {e}");
    }
}

async fn recover_ambiguous_cancel(
    ws_orders: &AxOrdersWebSocketClient,
    http_client: &AxHttpClient,
    emitter: &ExecutionEventEmitter,
    client_order_id: ClientOrderId,
) -> anyhow::Result<()> {
    let caches = ws_orders.caches();

    let Some((parent, instrument_id)) =
        caches
            .orders_metadata
            .get(&client_order_id)
            .and_then(|metadata| {
                metadata
                    .venue_order_id
                    .map(|id| (id, metadata.instrument_id))
            })
    else {
        return Ok(());
    };

    let should_query = {
        let tracking = caches.cancel_tracking.lock();
        tracking.ambiguous_replaces.contains(&parent)
            && tracking
                .intents
                .values()
                .any(|(owner, attempted)| *owner == client_order_id && *attempted != Some(parent))
    };

    if !should_query {
        return Ok(());
    }

    let status = http_client
        .inner
        .get_order_status_by_id(parent.as_str())
        .await?
        .status;
    anyhow::ensure!(
        status.order_id == parent.as_str() && status.symbol == instrument_id.symbol.inner(),
        "AX cancellation recovery returned an unexpected order identity",
    );

    if cancel_status_terminal(status.state) {
        if status.filled_quantity != Some(0) {
            log::warn!(
                "AX terminal order {parent} needs fill reconciliation before cancel recovery"
            );
            return Ok(());
        }

        let (report, _) = http_client
            .request_order_report(
                emitter.account_id(),
                Some(client_order_id),
                Some(parent),
                None::<fn(u64) -> Option<ClientOrderId>>,
            )
            .await?
            .context("AX terminal order history unavailable during cancellation recovery")?;
        anyhow::ensure!(
            report.venue_order_id == parent
                && report.instrument_id == instrument_id
                && report.order_status.is_closed()
                && report.order_status != OrderStatus::Filled
                && report.filled_qty.is_zero(),
            "AX cancellation recovery did not confirm an unfilled terminal parent",
        );
        emitter.send_order_status_report(report);
    }

    let confirmed_parent = resolve_cancel_status(caches, client_order_id, parent, &status);
    ws_orders.send_pending_cancels(confirmed_parent).await;

    Ok(())
}

fn verify_cancel_query_identity(
    caches: &OrdersCaches,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    status: &AxOrderStatusDetail,
) -> anyhow::Result<()> {
    let tracking = caches.cancel_tracking.lock();
    if let Some(metadata) = caches.orders_metadata.get(&client_order_id)
        && tracking
            .intents
            .values()
            .any(|(owner, _)| *owner == client_order_id)
    {
        let matches_id = match venue_order_id {
            Some(id) => status.order_id == id.as_str(),
            None => status.clord_id == Some(client_order_id_to_cid(&client_order_id)),
        };

        anyhow::ensure!(
            matches_id && status.symbol == metadata.instrument_id.symbol.inner(),
            "AX query returned an unexpected identity for deferred cancel {client_order_id}",
        );
    }

    Ok(())
}

fn resolve_cancel_status(
    caches: &OrdersCaches,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    status: &AxOrderStatusDetail,
) -> Option<VenueOrderId> {
    let ambiguous_parent = {
        let tracking = caches.cancel_tracking.lock();
        if !tracking
            .intents
            .values()
            .any(|(owner, _)| *owner == client_order_id)
        {
            return None;
        }

        tracking.ambiguous_replaces.contains(&venue_order_id)
    };

    let mut metadata = caches.orders_metadata.get_mut(&client_order_id)?;

    if status.order_id != venue_order_id.as_str()
        || status.symbol != metadata.instrument_id.symbol.inner()
    {
        return None;
    }

    if matches!(
        status.state,
        AxOrderStatus::Accepted | AxOrderStatus::PartiallyFilled
    ) {
        if metadata.venue_order_id.is_none()
            && status.clord_id == Some(client_order_id_to_cid(&client_order_id))
        {
            metadata.venue_order_id = Some(venue_order_id);
            caches
                .venue_to_client_id
                .insert(venue_order_id, client_order_id);
        }

        return (ambiguous_parent && metadata.venue_order_id == Some(venue_order_id))
            .then_some(venue_order_id);
    }

    if ambiguous_parent
        && metadata.venue_order_id == Some(venue_order_id)
        && cancel_status_terminal(status.state)
        && status.filled_quantity == Some(0)
    {
        drop(metadata);
        caches.pending_modifies.remove(&venue_order_id);
        cleanup_terminal_order_tracking_ids(
            caches,
            Some(&venue_order_id),
            None,
            Some(client_order_id),
        );
    }

    None
}

fn cancel_status_terminal(status: AxOrderStatus) -> bool {
    matches!(
        status,
        AxOrderStatus::Canceled
            | AxOrderStatus::Rejected
            | AxOrderStatus::Expired
            | AxOrderStatus::DoneForDay
            | AxOrderStatus::Out
            | AxOrderStatus::ReconciledOut
    )
}

fn consume_cancel_denial(
    caches: &OrdersCaches,
    command_id: Option<UUID4>,
) -> Option<(Option<UUID4>, Option<VenueOrderId>)> {
    let Some(attempt_id) = command_id else {
        return Some((None, None));
    };

    let mut tracking = caches.cancel_tracking.lock();

    let Some((original, _, venue_order_id)) = tracking.attempts.remove(&attempt_id) else {
        return Some((command_id, None));
    };

    if tracking.intents.get(&original).and_then(|(_, id)| *id) != Some(venue_order_id) {
        return None;
    }

    tracking.intents.remove(&original);
    Some((Some(original), Some(venue_order_id)))
}

fn cancel_attempted_after_ambiguous_replace(caches: &OrdersCaches, parent: VenueOrderId) -> bool {
    let tracking = caches.cancel_tracking.lock();
    tracking.ambiguous_replaces.contains(&parent)
        && tracking
            .intents
            .values()
            .any(|(_, attempted)| *attempted == Some(parent))
}

fn resolve_cancel_rejection_causation_id(
    caches: &OrdersCaches,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) -> Option<UUID4> {
    let mut tracking = caches.cancel_tracking.lock();
    let mut unique_command_id: Option<UUID4> = None;
    let mut ambiguous = tracking
        .ambiguous_cancel_rejections
        .contains(&(client_order_id, venue_order_id));
    let mut matched_direct_index: Option<usize> = None;
    let mut matched_direct_count = 0_usize;

    if let Some(entries) = tracking.direct_cancels.get(&client_order_id) {
        for (index, &(id, command_id)) in entries.iter().enumerate() {
            if id == venue_order_id {
                matched_direct_count += 1;

                if matched_direct_index.is_none() {
                    matched_direct_index = Some(index);
                }

                match unique_command_id {
                    None => unique_command_id = Some(command_id),
                    Some(existing) if existing == command_id => {}
                    Some(_) => ambiguous = true,
                }
            }
        }
    }

    for (&command_id, &(owner, attempted)) in &tracking.intents {
        if owner == client_order_id && attempted == Some(venue_order_id) {
            match unique_command_id {
                None => unique_command_id = Some(command_id),
                Some(existing) if existing == command_id => {}
                Some(_) => ambiguous = true,
            }
        }
    }

    for &(command_id, owner, attempted) in tracking.attempts.values() {
        if owner == client_order_id && attempted == venue_order_id {
            match unique_command_id {
                None => unique_command_id = Some(command_id),
                Some(existing) if existing == command_id => {}
                Some(_) => ambiguous = true,
            }
        }
    }

    if ambiguous {
        tracking
            .ambiguous_cancel_rejections
            .insert((client_order_id, venue_order_id));
    }

    if matched_direct_count > 0
        && let Some(entries) = tracking.direct_cancels.get_mut(&client_order_id)
    {
        if !ambiguous
            && matched_direct_count == 1
            && let Some(index) = matched_direct_index
        {
            entries.remove(index);
        } else {
            entries.retain(|(id, _)| *id != venue_order_id);
        }

        if entries.is_empty() {
            tracking.direct_cancels.remove(&client_order_id);
        }
    }

    (!ambiguous).then_some(unique_command_id).flatten()
}

fn discard_pending_cancels(caches: &OrdersCaches, client_order_id: ClientOrderId) {
    let mut tracking = caches.cancel_tracking.lock();
    tracking.submissions.remove(&client_order_id);
    tracking.direct_cancels.remove(&client_order_id);
    tracking
        .ambiguous_cancel_rejections
        .retain(|(owner, _)| *owner != client_order_id);
    tracking
        .attempts
        .retain(|_, (_, owner, _)| *owner != client_order_id);
    tracking
        .intents
        .retain(|_, (owner, _)| *owner != client_order_id);
}

fn cleanup_deferred_order_tracking(caches: &OrdersCaches) {
    let terminal: Vec<_> = caches
        .pending_modifies
        .iter()
        .filter_map(|entry| entry.2.then_some((*entry.key(), entry.0)))
        .collect();

    for (venue_order_id, client_order_id) in terminal {
        cleanup_deferred_order_tracking_ids(caches, venue_order_id, client_order_id);
    }
}

fn complete_pending_modify(caches: &OrdersCaches, venue_order_id: VenueOrderId) {
    let completed = caches
        .pending_modifies
        .remove_if_mut(&venue_order_id, |_, (_, count, _)| {
            *count -= 1;
            *count == 0
        });

    if let Some((_, (client_order_id, _, terminal))) = completed {
        caches
            .cancel_tracking
            .lock()
            .ambiguous_replaces
            .remove(&venue_order_id);

        if !caches
            .pending_modifies
            .iter()
            .any(|entry| entry.0 == client_order_id)
        {
            let current = caches
                .orders_metadata
                .get(&client_order_id)
                .and_then(|metadata| metadata.venue_order_id);
            caches
                .venue_to_client_id
                .retain(|venue_id, owner| *owner != client_order_id || Some(*venue_id) == current);
        }

        if terminal {
            cleanup_deferred_order_tracking_ids(caches, venue_order_id, client_order_id);
        }
    }
}

fn cleanup_deferred_order_tracking_ids(
    caches: &OrdersCaches,
    venue_order_id: VenueOrderId,
    client_order_id: ClientOrderId,
) {
    let is_current = caches
        .orders_metadata
        .get(&client_order_id)
        .is_some_and(|metadata| metadata.venue_order_id == Some(venue_order_id));
    if is_current {
        caches.pending_modifies.remove(&venue_order_id);
        cleanup_terminal_order_tracking_ids(
            caches,
            Some(&venue_order_id),
            None,
            Some(client_order_id),
        );
    }
}

async fn resolve_order_status_report(
    http_client: &AxHttpClient,
    caches: &OrdersCaches,
    client_order_id: ClientOrderId,
    report: OrderStatusReport,
) -> anyhow::Result<Option<OrderStatusReport>> {
    let parent = report.venue_order_id;
    let stale = caches
        .orders_metadata
        .get(&client_order_id)
        .and_then(|metadata| metadata.venue_order_id)
        .is_some_and(|current| current != parent);

    if stale {
        return Ok(None);
    }

    if !report.order_status.is_closed() {
        return Ok(Some(report));
    }

    let candidates: Vec<_> = caches
        .venue_to_client_id
        .iter()
        .filter_map(|entry| {
            (*entry.value() == client_order_id && *entry.key() != parent).then_some(*entry.key())
        })
        .collect();

    if candidates.is_empty() && !caches.pending_modifies.contains_key(&parent) {
        return Ok(Some(report));
    }

    let status = http_client
        .inner
        .get_order_status_by_id(parent.as_str())
        .await?;

    if status.status.state != AxOrderStatus::Replaced {
        return Ok(Some(report));
    }

    for candidate in candidates {
        let Some((candidate_report, _)) = http_client
            .request_order_report(
                report.account_id,
                Some(client_order_id),
                Some(candidate),
                None::<fn(u64) -> Option<ClientOrderId>>,
            )
            .await?
        else {
            continue;
        };

        anyhow::ensure!(
            candidate_report.venue_order_id == candidate
                && candidate_report.instrument_id == report.instrument_id,
            "AX replacement report identity does not match the tracked order"
        );

        if candidate_report.order_status == OrderStatus::Rejected {
            continue;
        }

        if candidate_report.order_status == OrderStatus::Canceled {
            let status = http_client
                .inner
                .get_order_status_by_id(candidate.as_str())
                .await?;

            if status.status.state == AxOrderStatus::Replaced {
                continue;
            }
        }

        if record_replacement_venue_id(caches, client_order_id, parent, candidate, false) {
            return Ok(Some(candidate_report));
        }

        return Ok(None);
    }

    log::warn!(
        "AX replaced parent {parent} has no confirmed working replacement, awaiting reconciliation"
    );
    Ok(None)
}

fn record_replacement_proposal(
    caches: &OrdersCaches,
    client_order_id: ClientOrderId,
    parent: VenueOrderId,
    proposed: VenueOrderId,
) {
    let Some(pending) = caches.pending_modifies.get(&parent) else {
        return;
    };

    let current = caches
        .orders_metadata
        .get(&client_order_id)
        .and_then(|metadata| metadata.venue_order_id);

    if pending.0 == client_order_id && current == Some(parent) {
        caches.venue_to_client_id.insert(proposed, client_order_id);
    }
}

fn record_replacement_venue_id(
    caches: &OrdersCaches,
    client_order_id: ClientOrderId,
    previous_venue_order_id: VenueOrderId,
    venue_order_id: VenueOrderId,
    remove_previous_venue_ids: bool,
) -> bool {
    let Some(mut entry) = caches.orders_metadata.get_mut(&client_order_id) else {
        return false;
    };

    if entry
        .venue_order_id
        .is_some_and(|current| current != previous_venue_order_id && current != venue_order_id)
    {
        log::warn!("Deferring stale AX replacement for {client_order_id}");
        return false;
    }

    entry.venue_order_id = Some(venue_order_id);
    drop(entry);
    caches
        .venue_to_client_id
        .insert(venue_order_id, client_order_id);

    if remove_previous_venue_ids {
        caches
            .venue_to_client_id
            .retain(|mapped_venue_order_id, mapped_client_order_id| {
                *mapped_client_order_id != client_order_id
                    || *mapped_venue_order_id == venue_order_id
            });
    }

    true
}

#[expect(clippy::too_many_arguments)]
fn create_order_status_report(
    order: &AxWsOrder,
    order_status: OrderStatus,
    event_ts: i64,
    event_tn: i64,
    caches: &OrdersCaches,
    account_id: AccountId,
    instruments: &AtomicMap<Ustr, InstrumentAny>,
    clock: &'static AtomicTime,
) -> Option<OrderStatusReport> {
    if lookup_order_metadata(order, caches).is_some() {
        return None;
    }

    let instruments_snap = instruments.load();
    let instrument = instruments_snap.get(&order.s)?;
    let venue_order_id = VenueOrderId::new_checked(&order.oid).ok()?;
    let instrument_id = instrument.id();
    let order_side = OrderSide::from(order.d);

    let time_in_force = TimeInForce::try_from(order.tif)
        .map_err(|e| {
            log::warn!(
                "Cannot map AX order time in force, order_id={}, instrument={}, error={e}",
                order.oid,
                order.s
            );
        })
        .ok()?;

    let quantity =
        Quantity::from_decimal_dp(Decimal::from(order.q), instrument.size_precision()).ok()?;
    let filled_qty =
        Quantity::from_decimal_dp(Decimal::from(order.xq), instrument.size_precision()).ok()?;

    let ts_event = ax_timestamp_stn_to_unix_nanos(event_ts, event_tn)
        .map_err(|e| log::error!("{e}"))
        .ok()?;
    let ts_init = clock.get_time_ns();

    let client_order_id = order.cid.map(|cid| {
        caches
            .cid_to_client_order_id
            .get(&cid)
            .map_or_else(|| cid_to_client_order_id(cid), |v| *v)
    });

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        client_order_id,
        venue_order_id,
        order_side.into(),
        OrderType::Limit,
        time_in_force,
        order_status,
        quantity,
        filled_qty,
        ts_event,
        ts_event,
        ts_init,
        Some(UUID4::new()),
    );

    if let Ok(price) = Price::from_decimal_dp(order.p, instrument.price_precision()) {
        report = report.with_price(price);
    }

    report = report.with_post_only(order.po);

    Some(report)
}

#[expect(clippy::too_many_arguments)]
fn create_fill_report(
    order: &AxWsOrder,
    execution: &AxWsTradeExecution,
    event_ts: i64,
    event_tn: i64,
    caches: &OrdersCaches,
    account_id: AccountId,
    instruments: &AtomicMap<Ustr, InstrumentAny>,
    commission: Money,
    clock: &'static AtomicTime,
) -> Option<FillReport> {
    if lookup_order_metadata(order, caches).is_some() {
        return None;
    }

    let instruments_snap = instruments.load();
    let instrument = instruments_snap.get(&order.s)?;
    let venue_order_id = VenueOrderId::new_checked(&order.oid).ok()?;
    let instrument_id = instrument.id();
    let order_side = order.d.into();

    let last_qty =
        Quantity::from_decimal_dp(Decimal::from(execution.q), instrument.size_precision()).ok()?;
    let last_px = Price::from_decimal_dp(execution.p, instrument.price_precision()).ok()?;

    let liquidity_side = if execution.agg {
        LiquiditySide::Taker
    } else {
        LiquiditySide::Maker
    };

    let ts_event = ax_timestamp_stn_to_unix_nanos(event_ts, event_tn)
        .map_err(|e| log::error!("{e}"))
        .ok()?;
    let ts_init = clock.get_time_ns();

    let client_order_id = order.cid.map(|cid| {
        caches
            .cid_to_client_order_id
            .get(&cid)
            .map_or_else(|| cid_to_client_order_id(cid), |v| *v)
    });

    Some(FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        TradeId::new(&execution.tid),
        order_side,
        last_qty,
        last_px,
        commission,
        liquidity_side,
        client_order_id,
        None,
        ts_event,
        ts_init,
        Some(UUID4::new()),
    ))
}

const AX_SUPPORTED_ORDER_TYPES: &[OrderType] = &[OrderType::Market, OrderType::Limit];

fn validate_order_for_ax_submit(order: &OrderAny) -> anyhow::Result<()> {
    let order_type = order.order_type();
    anyhow::ensure!(
        AX_SUPPORTED_ORDER_TYPES.contains(&order_type),
        OrderDeniedReason::UnsupportedOrderType { order_type }
    );

    // AX accepts only GTC, IOC, and DAY; deny others locally to avoid an opaque venue error
    if !matches!(
        order.time_in_force(),
        TimeInForce::Gtc | TimeInForce::Ioc | TimeInForce::Day
    ) {
        anyhow::bail!(
            "Unsupported time in force: {:?}, AX supports GTC, IOC, and DAY",
            order.time_in_force(),
        );
    }

    validate_order_instructions(
        order.is_reduce_only(),
        order.is_quote_quantity(),
        order.display_qty().is_some(),
    )?;

    quantity_to_contracts(order.quantity())?;

    Ok(())
}

fn validate_order_init_instructions(order_init: &OrderInitialized) -> anyhow::Result<()> {
    validate_order_instructions(
        order_init.reduce_only,
        order_init.quote_quantity,
        order_init.display_qty.is_some(),
    )
}

fn validate_order_instructions(
    reduce_only: bool,
    quote_quantity: bool,
    has_display_qty: bool,
) -> anyhow::Result<()> {
    if reduce_only {
        anyhow::bail!("AX does not support reduce-only orders");
    }

    if quote_quantity {
        anyhow::bail!(OrderDeniedReason::unsupported_quote_quantity());
    }

    if has_display_qty {
        anyhow::bail!("Architect AX adapter cannot encode display_qty iceberg instructions");
    }

    Ok(())
}

// Maps the optional strategy `st` order param onto the venue's self-trade behavior.
// Unknown keys are ignored; an invalid value is denied by the caller before submission.
fn self_trade_from_params(params: Option<&Params>) -> anyhow::Result<Option<AxSelfTradeBehavior>> {
    let Some(value) = params.and_then(|params| params.get("st")) else {
        return Ok(None);
    };

    let value = value
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid self-trade behavior value: expected a string"))?;

    AxSelfTradeBehavior::parse_wire(value).map(Some)
}

// The AX HTTP API documents only a bare 400 with no error schema, so no venue
// failure can be allowlisted as an unambiguous rejection; those arrive via the
// orders WS `Rejected` and `CancelRejected` events instead. AX therefore never
// classifies a send failure as `CommandFailure::VenueRejected`.
fn classify_ax_http_failure(error: &AxHttpError) -> CommandFailure {
    let message = error.to_string();
    match error {
        AxHttpError::MissingCredentials
        | AxHttpError::MissingSessionToken
        | AxHttpError::ValidationError(_)
        | AxHttpError::BuildError(_) => CommandFailure::NotSent(message),
        AxHttpError::ApiError { .. }
        | AxHttpError::JsonError(_)
        | AxHttpError::Canceled(_)
        | AxHttpError::NetworkError(_)
        | AxHttpError::UnexpectedStatus { .. } => CommandFailure::Ambiguous(message),
    }
}

fn classify_ax_ws_failure(error: &AxOrdersWsClientError) -> CommandFailure {
    match error {
        AxOrdersWsClientError::ClientError(message) => CommandFailure::NotSent(message.clone()),
        AxOrdersWsClientError::ChannelError(message) => CommandFailure::NotSent(message.clone()),
        AxOrdersWsClientError::Transport(_) | AxOrdersWsClientError::AuthenticationError(_) => {
            CommandFailure::Ambiguous(error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    use dashmap::DashMap;
    use nautilus_common::{
        cache::Cache,
        messages::{ExecutionEvent, ExecutionReport},
    };
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_model::{
        enums::AssetClass,
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, StrategyId, Symbol, TraderId, VenueOrderId,
        },
        instruments::{InstrumentAny, PerpetualContract},
        orders::{builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Currency, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::{
            consts::{AX_CLIENT_ID, AX_VENUE},
            enums::{AxOrderSide, AxOrderStatus, AxTimeInForce},
        },
        http::{error::AxBuildError, models::AxInstrumentsResponse, parse::parse_instrument},
        websocket::{
            messages::{AxWsOrderExpired, AxWsOrderFilled, AxWsTradeExecution, OrderMetadata},
            orders::OrdersCaches,
        },
    };

    #[rstest]
    fn test_cache_startup_instruments_preserves_latest_definitions_in_both_caches() {
        let fixture = include_str!("../test_data/http_get_instruments.json");
        let response: AxInstrumentsResponse = serde_json::from_str(fixture).unwrap();
        let mut definition = response.instruments[0].clone();
        let initial = parse_instrument(&definition, 1.into(), 1.into()).unwrap();
        definition.tick_size = dec!(0.0002);
        let update = parse_instrument(&definition, 2.into(), 2.into()).unwrap();
        definition.tick_size = dec!(0.0003);
        let stale = parse_instrument(&definition, 1.into(), 1.into()).unwrap();
        let added = parse_instrument(&response.instruments[1], 2.into(), 2.into()).unwrap();

        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            *AX_CLIENT_ID,
            *AX_VENUE,
            OmsType::Netting,
            AccountId::from("AX-001"),
            AccountType::Margin,
            None,
            Rc::new(RefCell::new(Cache::default())),
        );

        let client = AxExecutionClient::new(core, AxExecutionClientConfig::default()).unwrap();
        AxExecutionClient::apply_instrument(&client.http_client, &client.ws_orders, initial);
        client.cache_startup_instruments(&[update.clone(), stale, added.clone()]);
        for expected in [update, added] {
            let symbol = expected.raw_symbol().inner();
            let http = client.http_client.get_instrument(&symbol).unwrap();
            let ws = client.ws_orders.get_cached_instrument(&symbol).unwrap();
            assert!(http.same_definition(&expected));
            assert_eq!(http.ts_init(), expected.ts_init());
            assert!(ws.same_definition(&expected));
            assert_eq!(ws.ts_init(), expected.ts_init());
        }
    }

    #[rstest]
    fn test_gate_errors_emit_domain_rejections() {
        let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cache = Rc::new(RefCell::new(Cache::default()));
        let client_order_id = ClientOrderId::from("CID-GATE");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(InstrumentId::from("EURUSD-PERP.AX"))
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100"))
            .price(Price::from("1.1000"))
            .build();
        cache
            .borrow_mut()
            .add_order(order, None, Some(*AX_CLIENT_ID), false)
            .unwrap();

        let mut emitter = ExecutionEventEmitter::new(
            get_atomic_clock_realtime(),
            TraderId::from("TESTER-001"),
            AccountId::from("AX-001"),
            AccountType::Margin,
            None,
        );
        emitter.set_sender(sender);
        let caches = test_caches();
        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX")),
        );
        let cid = client_order_id_to_cid(&client_order_id);
        caches.cid_to_client_order_id.insert(cid, client_order_id);
        let instruments = AtomicMap::new();
        let fee_rates = AtomicMap::new();
        let clock = get_atomic_clock_realtime();
        let reason = "Orders WebSocket session login pending";
        let command_id = UUID4::new();

        dispatch_ws_message(
            AxOrdersWsMessage::PlaceOrderError {
                client_order_id,
                reason: reason.to_string(),
                command_id: Some(command_id),
            },
            &emitter,
            &caches,
            AccountId::from("AX-001"),
            &instruments,
            &fee_rates,
            clock,
        );

        assert!(!caches.orders_metadata.contains_key(&client_order_id));
        assert!(!caches.cid_to_client_order_id.contains_key(&cid));
        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX")),
        );

        let other_cancel_id = UUID4::new();
        let parent = VenueOrderId::from("OID-UNSENT-PARENT");
        let child = VenueOrderId::from("OID-UNSENT-CHILD");
        let parent_attempt = UUID4::new();
        let child_attempt = UUID4::new();

        {
            let mut tracking = caches.cancel_tracking.lock();
            tracking.intents.extend([
                (command_id, (client_order_id, Some(child))),
                (other_cancel_id, (client_order_id, None)),
            ]);
            tracking.attempts.extend([
                (parent_attempt, (command_id, client_order_id, parent)),
                (child_attempt, (command_id, client_order_id, child)),
            ]);
        }

        for attempt_id in [parent_attempt, child_attempt] {
            dispatch_ws_message(
                AxOrdersWsMessage::CancelOrderError {
                    client_order_id,
                    reason: reason.to_string(),
                    command_id: Some(attempt_id),
                },
                &emitter,
                &caches,
                AccountId::from("AX-001"),
                &instruments,
                &fee_rates,
                clock,
            );
        }

        let rejected = rx.try_recv().unwrap();
        assert!(matches!(
            rejected,
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == client_order_id
                    && event.reason == reason
                    && event.ts_init == event.ts_event
                    && event.causation_id == Some(command_id)
        ));
        let denied = rx.try_recv().unwrap();
        assert!(matches!(
            denied,
            ExecutionEvent::Order(OrderEventAny::CancelDenied(event))
                if event.client_order_id == client_order_id
                    && event.reason == reason
                    && event.causation_id == Some(command_id)
                    && event.venue_order_id == Some(child)
        ));
        assert!(rx.try_recv().is_err());
        assert_eq!(
            caches.cancel_tracking.lock().intents,
            AHashMap::from_iter([(other_cancel_id, (client_order_id, None))]),
        );
    }

    #[rstest]
    fn test_direct_cancel_queue_clears_on_reconnect_and_falls_back_when_ambiguous() {
        let emitter = ExecutionEventEmitter::new(
            get_atomic_clock_realtime(),
            TraderId::from("TESTER-001"),
            AccountId::from("AX-001"),
            AccountType::Margin,
            None,
        );

        let caches = test_caches();
        let instruments = AtomicMap::new();
        let fee_rates = AtomicMap::new();
        let clock = get_atomic_clock_realtime();
        let cid = ClientOrderId::from("O-AX-CANCEL-STALE");
        let voi = VenueOrderId::from("OID-AX-CANCEL-STALE");
        let stale_cmd = UUID4::new();
        let retry_cmd = UUID4::new();

        // A fresh cancel tracked after reconnect must survive execution-task Reconnected handling
        caches
            .cancel_tracking
            .lock()
            .direct_cancels
            .entry(cid)
            .or_default()
            .push_back((voi, retry_cmd));

        dispatch_ws_message(
            AxOrdersWsMessage::Reconnected,
            &emitter,
            &caches,
            AccountId::from("AX-001"),
            &instruments,
            &fee_rates,
            clock,
        );
        assert_eq!(
            resolve_cancel_rejection_causation_id(&caches, cid, voi),
            Some(retry_cmd),
        );

        // Removing one ambiguous cancel must leave sibling queued cancels intact
        {
            let mut tracking = caches.cancel_tracking.lock();
            let entries = tracking.direct_cancels.entry(cid).or_default();
            entries.push_back((voi, stale_cmd));
            entries.push_back((voi, retry_cmd));
            tracking.remove_direct_cancel(cid, stale_cmd);
        }

        assert_eq!(
            resolve_cancel_rejection_causation_id(&caches, cid, voi),
            Some(retry_cmd),
        );

        {
            let mut tracking = caches.cancel_tracking.lock();
            let entries = tracking.direct_cancels.entry(cid).or_default();
            entries.push_back((voi, stale_cmd));
            entries.push_back((voi, retry_cmd));
        }

        assert_eq!(
            resolve_cancel_rejection_causation_id(&caches, cid, voi),
            None,
        );
        assert!(caches.cancel_tracking.lock().direct_cancels.is_empty());

        // A direct cancel and a deferred intent targeting the same venue order stay ambiguous
        // across both rejection deliveries while preserving the deferred intent for retries
        let mixed_cid = ClientOrderId::from("O-AX-CANCEL-MIXED");
        let mixed_voi = VenueOrderId::from("OID-AX-CANCEL-MIXED");

        {
            let mut tracking = caches.cancel_tracking.lock();
            tracking
                .direct_cancels
                .entry(mixed_cid)
                .or_default()
                .push_back((mixed_voi, retry_cmd));
            tracking
                .intents
                .insert(stale_cmd, (mixed_cid, Some(mixed_voi)));
        }

        assert_eq!(
            resolve_cancel_rejection_causation_id(&caches, mixed_cid, mixed_voi),
            None,
        );
        assert!(caches.cancel_tracking.lock().direct_cancels.is_empty());
        assert!(
            caches
                .cancel_tracking
                .lock()
                .intents
                .contains_key(&stale_cmd)
        );
        assert_eq!(
            resolve_cancel_rejection_causation_id(&caches, mixed_cid, mixed_voi),
            None,
        );
        discard_pending_cancels(&caches, mixed_cid);
        assert!(caches.cancel_tracking.lock().intents.is_empty());
        assert!(
            !caches
                .cancel_tracking
                .lock()
                .ambiguous_cancel_rejections
                .contains(&(mixed_cid, mixed_voi))
        );
        discard_pending_cancels(&caches, cid);
        assert!(
            caches
                .cancel_tracking
                .lock()
                .ambiguous_cancel_rejections
                .is_empty()
        );

        // Direct denial of one side-filtered cancel-all order must preserve sibling tracking
        let cancel_all_cmd = UUID4::new();
        let sibling_cid = ClientOrderId::from("O-AX-CANCEL-SIBLING");
        let sibling_voi = VenueOrderId::from("OID-AX-CANCEL-SIBLING");

        {
            let mut tracking = caches.cancel_tracking.lock();
            tracking
                .direct_cancels
                .entry(sibling_cid)
                .or_default()
                .push_back((sibling_voi, cancel_all_cmd));
        }

        assert_eq!(
            consume_cancel_denial(&caches, Some(cancel_all_cmd)),
            Some((Some(cancel_all_cmd), None)),
        );
        assert_eq!(
            resolve_cancel_rejection_causation_id(&caches, sibling_cid, sibling_voi),
            Some(cancel_all_cmd),
        );
    }

    #[tokio::test]
    async fn test_channel_submit_failure_rejects_and_cleans_tracking() {
        let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cache = Rc::new(RefCell::new(Cache::default()));

        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            *AX_CLIENT_ID,
            *AX_VENUE,
            OmsType::Netting,
            AccountId::from("AX-001"),
            AccountType::Margin,
            None,
            cache.clone(),
        );
        let mut client = AxExecutionClient::new(core, AxExecutionClientConfig::default()).unwrap();
        client.emitter.set_sender(sender);
        client
            .ws_orders
            .cache_instrument(test_perp_instrument("EURUSD-PERP"));
        let client_order_id = ClientOrderId::from("CID-CHANNEL-CLOSED");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(InstrumentId::from("EURUSD-PERP.AX"))
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100"))
            .price(Price::from("1.1000"))
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*AX_CLIENT_ID), false)
            .unwrap();
        let cmd = SubmitOrder::from_order(
            &order,
            TraderId::from("TESTER-001"),
            Some(*AX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );

        client.submit_order(cmd).unwrap();

        let submitted = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            submitted,
            ExecutionEvent::Order(OrderEventAny::Submitted(event))
                if event.client_order_id == client_order_id
        ));
        let rejected = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            rejected,
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == client_order_id
                    && event.reason.as_str().contains("channel closed")
        ));
        // Rejection wakes the receiver before the submission task finishes cleanup
        client.await_pending_tasks().await.unwrap();
        let cid = client_order_id_to_cid(&client_order_id);
        assert!(
            !client
                .ws_orders
                .caches()
                .orders_metadata
                .contains_key(&client_order_id)
        );
        assert_eq!(client.ws_orders.resolve_cid(cid), None);
    }

    fn test_caches() -> OrdersCaches {
        OrdersCaches {
            orders_metadata: Arc::new(DashMap::new()),
            venue_to_client_id: Arc::new(DashMap::new()),
            cid_to_client_order_id: Arc::new(DashMap::new()),
            pending_modifies: Arc::new(DashMap::new()),
            ..OrdersCaches::default()
        }
    }

    fn test_ws_order(oid: &str, price: Decimal, qty: u64) -> AxWsOrder {
        AxWsOrder {
            aid: None,
            po: false,
            rb: None,
            r: None,
            oid: oid.to_string(),
            u: Ustr::from("user"),
            s: Ustr::from("BTC-PERP"),
            p: price,
            q: qty,
            xq: 0,
            rq: qty,
            o: AxOrderStatus::Accepted,
            d: AxOrderSide::Buy,
            tif: AxTimeInForce::Gtc,
            ts: 1_609_459_200,
            tn: 0,
            cid: None,
            tag: None,
            txt: None,
        }
    }

    #[rstest]
    fn test_create_order_updated_uses_ws_replacement_id_before_http_response() {
        let caches = test_caches();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-WS-FIRST");
        let old_venue_order_id = VenueOrderId::new("OLD-OID");
        let new_venue_order_id = VenueOrderId::new("NEW-OID");

        let mut metadata = test_metadata(client_order_id, InstrumentId::from("BTC-PERP.AX"));
        metadata.venue_order_id = Some(old_venue_order_id);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches
            .venue_to_client_id
            .insert(old_venue_order_id, client_order_id);

        let old_order = test_ws_order(old_venue_order_id.as_str(), dec!(50000.00), 100);
        let new_order = test_ws_order(new_venue_order_id.as_str(), dec!(50001.00), 100);
        let event = create_order_updated(
            &new_order,
            &old_order,
            new_venue_order_id,
            (1_609_459_200, 0),
            &caches,
            account_id,
            clock,
        )
        .expect("should produce OrderUpdated");

        assert_eq!(event.venue_order_id, Some(new_venue_order_id));
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(new_venue_order_id),
        );
        assert!(!caches.venue_to_client_id.contains_key(&old_venue_order_id));
        assert_eq!(
            *caches.venue_to_client_id.get(&new_venue_order_id).unwrap(),
            client_order_id,
        );
    }

    #[rstest]
    fn test_pending_replacement_retains_parent_until_ws_event() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-HTTP-FIRST");
        let old_venue_order_id = VenueOrderId::new("OLD-OID");
        let new_venue_order_id = VenueOrderId::new("NEW-OID");
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("BTC-PERP.AX"));
        metadata.venue_order_id = Some(old_venue_order_id);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches
            .venue_to_client_id
            .insert(old_venue_order_id, client_order_id);

        caches
            .pending_modifies
            .insert(old_venue_order_id, (client_order_id, 1, false));
        let mut parent = test_ws_order(old_venue_order_id.as_str(), dec!(50000), 100);
        parent.o = AxOrderStatus::Filled;
        parent.xq = 100;
        parent.rq = 0;
        cleanup_terminal_order_tracking(&parent, &caches);

        assert!(caches.venue_to_client_id.contains_key(&old_venue_order_id));
        assert!(!caches.venue_to_client_id.contains_key(&new_venue_order_id));
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(old_venue_order_id),
        );

        record_replacement_venue_id(
            &caches,
            client_order_id,
            old_venue_order_id,
            new_venue_order_id,
            true,
        );

        assert!(!caches.venue_to_client_id.contains_key(&old_venue_order_id));
        assert!(caches.venue_to_client_id.contains_key(&new_venue_order_id));
    }

    #[rstest]
    fn test_targeted_report_accepts_proposed_replacement_before_stream_confirmation() {
        let cache = Cache::default();
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-PROPOSED-REPLACEMENT");
        let parent = VenueOrderId::from("OID-PROPOSED-PARENT");
        let child = VenueOrderId::from("OID-PROPOSED-CHILD");
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("BTC-PERP.AX"));
        metadata.venue_order_id = Some(parent);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches
            .pending_modifies
            .insert(parent, (client_order_id, 1, false));
        record_replacement_proposal(&caches, client_order_id, parent, child);
        let report = test_status_report(Some(client_order_id), child, OrderStatus::Accepted);

        let report =
            finalize_targeted_order_status_report(report, AxOrderStatus::Accepted, &cache, &caches)
                .unwrap();

        assert_eq!(report.client_order_id, Some(client_order_id));
        assert_eq!(report.venue_order_id, child);
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(parent)
        );
    }

    #[rstest]
    fn test_targeted_report_rejects_historical_alias_during_next_modify() {
        let mut cache = Cache::default();
        let caches = test_caches();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-SECOND-MODIFY");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        let parent = VenueOrderId::from("OID-FIRST-PARENT");
        let stale = VenueOrderId::from("OID-FIRST-CHILD");
        let current = VenueOrderId::from("OID-SECOND-CHILD");
        let price = Price::from("50001.00");
        let instrument = test_perp_instrument("BTC-PERP");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(3))
            .price(price)
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(&order, account_id, parent))
            .unwrap();
        let mut first_fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("T-FIRST-CHILD")),
            None,
            Some(price),
            Some(Quantity::from(1)),
            Some(LiquiditySide::Taker),
            None,
            None,
            Some(account_id),
        );
        let OrderEventAny::Filled(fill_event) = &mut first_fill else {
            unreachable!()
        };
        fill_event.venue_order_id = stale;
        order.apply(first_fill).unwrap();
        let mut second_fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("T-SECOND-CHILD")),
            None,
            Some(price),
            Some(Quantity::from(1)),
            Some(LiquiditySide::Taker),
            None,
            None,
            Some(account_id),
        );
        let OrderEventAny::Filled(fill_event) = &mut second_fill else {
            unreachable!()
        };
        fill_event.venue_order_id = current;
        order.apply(second_fill).unwrap();
        assert_eq!(order.venue_order_id(), Some(current));
        assert!(!order.venue_order_ids().contains(&&stale));
        cache
            .add_order(order, None, Some(*AX_CLIENT_ID), false)
            .unwrap();

        let mut metadata = test_metadata(client_order_id, instrument_id);
        metadata.venue_order_id = Some(current);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches.venue_to_client_id.insert(stale, client_order_id);
        caches.venue_to_client_id.insert(current, client_order_id);
        caches
            .pending_modifies
            .insert(current, (client_order_id, 1, false));
        let report = test_status_report(Some(client_order_id), stale, OrderStatus::Accepted);

        let error =
            finalize_targeted_order_status_report(report, AxOrderStatus::Accepted, &cache, &caches)
                .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "AX open order status report for prior venue order {stale} raced with current venue order {current}"
            )
        );
    }

    #[rstest]
    fn test_late_replacement_cannot_regress_active_leg() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-CHAIN");
        let parent = VenueOrderId::from("OID-A");
        let child = VenueOrderId::from("OID-B");
        let current = VenueOrderId::from("OID-C");
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("BTC-PERP.AX"));
        metadata.venue_order_id = Some(parent);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches.venue_to_client_id.insert(parent, client_order_id);
        assert!(record_replacement_venue_id(
            &caches,
            client_order_id,
            parent,
            child,
            true
        ));
        assert!(record_replacement_venue_id(
            &caches,
            client_order_id,
            child,
            current,
            true
        ));
        let late_replacement =
            record_replacement_venue_id(&caches, client_order_id, parent, child, true);
        let old_order = test_ws_order(parent.as_str(), dec!(50000), 100);
        let new_order = test_ws_order(child.as_str(), dec!(50001), 100);
        caches.cid_to_client_order_id.insert(127, client_order_id);
        let mut old_order = old_order;
        old_order.cid = Some(127);
        let late_event = create_order_updated(
            &new_order,
            &old_order,
            child,
            (1_609_459_200, 0),
            &caches,
            AccountId::from("AX-001"),
            get_atomic_clock_realtime(),
        );

        assert!(!late_replacement);
        assert!(late_event.is_none());
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(current)
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&current).unwrap(),
            client_order_id
        );
        assert_eq!(caches.venue_to_client_id.len(), 1);
    }

    #[rstest]
    #[case::timestamp(0)]
    #[case::price(1)]
    #[case::instrument(2)]
    #[case::side(3)]
    fn test_malformed_replacement_does_not_promote(#[case] invalid: u8) {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-BAD-REPLACE");
        let parent = VenueOrderId::from("OID-PARENT");
        let child = VenueOrderId::from("OID-CHILD");
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("BTC-PERP.AX"));
        metadata.venue_order_id = Some(parent);
        let submitted = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC-PERP.AX"))
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100"))
            .price(Price::from("50000.00"))
            .build();
        metadata.order_init = Some(submitted.init_event().clone());
        caches.orders_metadata.insert(client_order_id, metadata);
        caches.venue_to_client_id.insert(parent, client_order_id);
        let old_order = test_ws_order(parent.as_str(), dec!(50000), 100);

        let mut new_order = test_ws_order(
            child.as_str(),
            if invalid == 1 {
                Decimal::MAX
            } else {
                dec!(50001)
            },
            101,
        );

        if invalid == 2 {
            new_order.s = Ustr::from("WRONG-PERP");
        }

        if invalid == 3 {
            new_order.d = AxOrderSide::Sell;
        }

        let event = create_order_updated(
            &new_order,
            &old_order,
            child,
            (if invalid == 0 { -1 } else { 1_609_459_200 }, 0),
            &caches,
            AccountId::from("AX-001"),
            get_atomic_clock_realtime(),
        );

        let mut message: crate::websocket::messages::AxWsOrderReplaced =
            serde_json::from_str(include_str!("../test_data/ws_order_replaced_live.json")).unwrap();
        message.ro = Box::new(old_order);
        message.no = Some(Box::new(new_order));
        message.noid = Some(child.to_string());
        if invalid == 0 {
            message.ts = -1;
        }

        let instruments = AtomicMap::new();
        instruments.insert(Ustr::from("BTC-PERP"), test_perp_instrument("BTC-PERP"));
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        dispatch_order_event(
            AxWsOrderEvent::Replaced(message),
            &emitter,
            &caches,
            account_id,
            &instruments,
            &AtomicMap::new(),
            clock,
        );

        assert!(rx.try_recv().is_err());
        assert!(event.is_none());
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(parent)
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&parent).unwrap(),
            client_order_id
        );
        assert_eq!(caches.venue_to_client_id.len(), 1);
    }

    fn test_metadata(client_order_id: ClientOrderId, instrument_id: InstrumentId) -> OrderMetadata {
        OrderMetadata {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("S-001"),
            instrument_id,
            client_order_id,
            order_init: None,
            is_accepted: true,
            venue_order_id: None,
            ts_init: 0.into(),
            size_precision: 0,
            price_precision: 2,
            quote_currency: Currency::USD(),
        }
    }

    fn test_execution(tid: &str, price: Decimal, qty: u64, agg: bool) -> AxWsTradeExecution {
        AxWsTradeExecution {
            aid: None,
            tid: tid.to_string(),
            s: Ustr::from("BTC-PERP"),
            q: qty,
            p: price,
            d: AxOrderSide::Buy,
            agg,
        }
    }

    fn seed_terminal_tracking(
        caches: &OrdersCaches,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        stale_venue_order_id: VenueOrderId,
        cid_value: u64,
    ) {
        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, InstrumentId::from("BTC-PERP.AX")),
        );
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);
        caches
            .venue_to_client_id
            .insert(stale_venue_order_id, client_order_id);
        caches
            .cid_to_client_order_id
            .insert(cid_value, client_order_id);
    }

    fn test_perp_instrument(symbol: &str) -> InstrumentAny {
        let symbol = Symbol::new(symbol);
        let instrument = PerpetualContract::builder()
            .instrument_id(InstrumentId::new(symbol, *AX_VENUE))
            .raw_symbol(symbol)
            .underlying(Ustr::from("BTC"))
            .asset_class(AssetClass::Cryptocurrency)
            .quote_currency(Currency::USD())
            .settlement_currency(Currency::USD())
            .is_inverse(false)
            .price_precision(2)
            .size_precision(0)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("1"))
            .margin_init(Decimal::new(1, 2))
            .margin_maint(Decimal::new(5, 3))
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap();
        InstrumentAny::PerpetualContract(instrument)
    }

    fn test_status_report(
        client_order_id: Option<ClientOrderId>,
        venue_order_id: VenueOrderId,
        order_status: OrderStatus,
    ) -> OrderStatusReport {
        OrderStatusReport::new(
            AccountId::from("AX-001"),
            InstrumentId::from("BTC-PERP.AX"),
            client_order_id,
            venue_order_id,
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            order_status,
            Quantity::from("1"),
            Quantity::from("1"),
            0.into(),
            0.into(),
            0.into(),
            None,
        )
    }

    #[rstest]
    fn test_create_order_accepted_populates_cache_and_event() {
        let caches = test_caches();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-ACK");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        let venue_order_id = VenueOrderId::new("OID-ACK");

        let mut metadata = test_metadata(client_order_id, instrument_id);
        metadata.is_accepted = false;
        caches.orders_metadata.insert(client_order_id, metadata);
        let cid_value = 7_u64;
        caches
            .cid_to_client_order_id
            .insert(cid_value, client_order_id);

        let mut ws_order = test_ws_order(venue_order_id.as_str(), dec!(50500.00), 100);
        ws_order.cid = Some(cid_value);

        let event =
            create_order_accepted(&ws_order, 1_609_459_200, 500, &caches, account_id, clock)
                .expect("should produce OrderAccepted");

        assert_eq!(event.venue_order_id, venue_order_id);
        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(event.account_id, account_id);
        assert_eq!(event.instrument_id, instrument_id);
        assert_eq!(event.trader_id, TraderId::from("TRADER-001"));
        assert_eq!(event.strategy_id, StrategyId::from("S-001"));
        assert_eq!(
            event.ts_event,
            UnixNanos::from(1_609_459_200_000_000_500_u64)
        );

        // Side effects on caches
        assert_eq!(
            *caches.venue_to_client_id.get(&venue_order_id).unwrap(),
            client_order_id,
        );
        let meta = caches.orders_metadata.get(&client_order_id).unwrap();
        assert_eq!(meta.venue_order_id, Some(venue_order_id));
    }

    #[rstest]
    #[case::unbound_partial(false, false)]
    #[case::response_before_partial(true, false)]
    #[case::unbound_complete(false, true)]
    #[case::response_before_complete(true, true)]
    fn test_market_fill_before_acknowledgement(#[case] bound: bool, #[case] complete: bool) {
        let raw = if complete {
            include_str!("../test_data/ws_order_filled.json")
        } else {
            include_str!("../test_data/ws_order_partially_filled.json")
        };

        let mut event: AxWsOrderEvent = serde_json::from_str(raw).unwrap();

        let order = match &mut event {
            AxWsOrderEvent::Filled(msg) => &mut msg.o,
            AxWsOrderEvent::PartiallyFilled(msg) => &mut msg.o,
            _ => unreachable!(),
        };

        order.cid = Some(117);
        let venue_order_id = VenueOrderId::from(order.oid.as_str());
        let client_order_id = ClientOrderId::from("O-ORIGINAL-MARKET");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let local_order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        let mut metadata = test_metadata(client_order_id, instrument_id);
        metadata.is_accepted = false;
        metadata.order_init = Some(local_order.init_event().clone());
        metadata.venue_order_id = bound.then_some(venue_order_id);
        let caches = test_caches();
        caches.orders_metadata.insert(client_order_id, metadata);
        caches.cid_to_client_order_id.insert(117, client_order_id);
        if bound {
            caches
                .venue_to_client_id
                .insert(venue_order_id, client_order_id);
        }

        let instruments = AtomicMap::new();
        instruments.insert(
            Ustr::from("EURUSD-PERP"),
            test_perp_instrument("EURUSD-PERP"),
        );
        let rates = AtomicMap::new();
        rates.insert(
            Some(Ustr::from("fixture-account")),
            MakerTakerFeeRates::new(dec!(0.0002), dec!(0.0025)),
        );
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &instruments,
            &rates,
            clock,
        );

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = rx.try_recv().unwrap()
        else {
            panic!("expected acceptance before fill");
        };

        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = rx.try_recv().unwrap() else {
            panic!("expected tracked fill");
        };

        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(accepted.venue_order_id, venue_order_id);
        assert_eq!(accepted.instrument_id, instrument_id);
        assert_eq!(fill.client_order_id, client_order_id);
        assert_eq!(fill.trader_id, local_order.trader_id());
        assert_eq!(fill.strategy_id, local_order.strategy_id());
        assert_eq!(fill.instrument_id, instrument_id);
        assert_eq!(fill.account_id, account_id);
        assert_eq!(fill.venue_order_id, venue_order_id);
        assert_eq!(fill.order_type, OrderType::Market);
        assert_eq!(fill.order_side, OrderSide::Buy);
        assert_eq!(
            fill.last_qty.as_decimal(),
            if complete { dec!(100) } else { dec!(50) }
        );
        assert_eq!(fill.last_px.as_decimal(), dec!(50000));
        assert_eq!(
            fill.commission,
            Some(Money::from(if complete {
                "1000.00 USD"
            } else {
                "500.00 USD"
            }))
        );
        assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
        assert!(rx.try_recv().is_err());

        if complete {
            assert!(caches.orders_metadata.is_empty());
            assert!(caches.cid_to_client_order_id.is_empty());
        } else {
            let metadata = caches.orders_metadata.get(&client_order_id).unwrap();
            assert_eq!(metadata.venue_order_id, Some(venue_order_id));
            assert!(metadata.is_accepted);
            assert_eq!(metadata.order_init.as_ref(), Some(local_order.init_event()));
        }
    }

    #[rstest]
    #[case::partial_first(false, false)]
    #[case::complete_first(true, false)]
    #[case::partial_second(false, true)]
    #[case::complete_second(true, true)]
    fn test_parent_fill_before_stream_replacement(#[case] complete: bool, #[case] second: bool) {
        let mut event: AxWsOrderEvent = serde_json::from_str(if complete {
            include_str!("../test_data/ws_order_filled.json")
        } else {
            include_str!("../test_data/ws_order_partially_filled.json")
        })
        .unwrap();

        let order = match &mut event {
            AxWsOrderEvent::Filled(msg) => &mut msg.o,
            AxWsOrderEvent::PartiallyFilled(msg) => &mut msg.o,
            _ => unreachable!(),
        };

        order.cid = Some(131);
        let first_id = VenueOrderId::from("OID-FIRST");
        let parent_id = VenueOrderId::from(order.oid.as_str());
        let child_id = VenueOrderId::from("OID-REPLACEMENT");
        let client_order_id = ClientOrderId::from("O-PARENT-FILL");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let caches = test_caches();
        let mut metadata = test_metadata(client_order_id, instrument_id);
        metadata.venue_order_id = Some(if second { first_id } else { parent_id });
        caches.orders_metadata.insert(client_order_id, metadata);
        caches.cid_to_client_order_id.insert(131, client_order_id);
        if second {
            caches.venue_to_client_id.insert(first_id, client_order_id);
            assert!(record_replacement_venue_id(
                &caches,
                client_order_id,
                first_id,
                parent_id,
                true
            ));
        }

        caches.venue_to_client_id.insert(parent_id, client_order_id);
        caches
            .pending_modifies
            .insert(parent_id, (client_order_id, 1, false));
        record_replacement_proposal(&caches, client_order_id, parent_id, child_id);
        let parent_order = order.clone();
        let mut child_order = parent_order.clone();
        child_order.oid = child_id.to_string();
        child_order.p = dec!(50001);
        let instruments = AtomicMap::new();
        instruments.insert(
            Ustr::from("EURUSD-PERP"),
            test_perp_instrument("EURUSD-PERP"),
        );
        let rates = AtomicMap::new();
        rates.insert(
            Some(Ustr::from("fixture-account")),
            MakerTakerFeeRates::new(dec!(0.0002), dec!(0.0025)),
        );
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        dispatch_order_event(
            event.clone(),
            &emitter,
            &caches,
            account_id,
            &instruments,
            &rates,
            clock,
        );

        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = rx.try_recv().unwrap() else {
            panic!("expected tracked parent fill");
        };

        assert_eq!(fill.client_order_id, client_order_id);
        assert_eq!(fill.trader_id, TraderId::from("TRADER-001"));
        assert_eq!(fill.strategy_id, StrategyId::from("S-001"));
        assert_eq!(fill.instrument_id, instrument_id);
        assert_eq!(fill.account_id, account_id);
        assert_eq!(fill.venue_order_id, parent_id);
        assert_eq!(fill.order_type, OrderType::Limit);
        assert_eq!(fill.order_side, OrderSide::Buy);
        assert_eq!(
            fill.last_qty.as_decimal(),
            if complete { dec!(100) } else { dec!(50) }
        );
        assert_eq!(fill.last_px.as_decimal(), dec!(50000));
        assert_eq!(
            fill.commission,
            Some(Money::from(if complete {
                "1000.00 USD"
            } else {
                "500.00 USD"
            }))
        );
        assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
        assert_eq!(
            fill.ts_event,
            UnixNanos::from(1_609_459_200_123_456_789_u64)
        );
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(parent_id)
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&parent_id).unwrap(),
            client_order_id
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&child_id).unwrap(),
            client_order_id
        );
        assert_eq!(
            *caches.cid_to_client_order_id.get(&131).unwrap(),
            client_order_id
        );

        let updated = create_order_updated(
            &child_order,
            &parent_order,
            child_id,
            (1_609_459_201, 0),
            &caches,
            account_id,
            clock,
        )
        .unwrap();
        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &instruments,
            &rates,
            clock,
        );
        assert_eq!(updated.venue_order_id, Some(child_id));
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(!caches.venue_to_client_id.contains_key(&parent_id));
        assert_eq!(caches.venue_to_client_id.len(), 1);
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(child_id)
        );
    }

    #[rstest]
    #[case::acknowledgement(false, false)]
    #[case::terminal_parent(true, false)]
    #[case::pending_acknowledgement(false, true)]
    #[case::pending_terminal_parent(true, true)]
    fn test_stale_parent_preserves_replacement(#[case] terminal: bool, #[case] mapped: bool) {
        let mut event: AxWsOrderEvent = serde_json::from_str(if terminal {
            include_str!("../test_data/ws_order_canceled.json")
        } else {
            include_str!("../test_data/ws_order_acknowledged.json")
        })
        .unwrap();

        let order = match &mut event {
            AxWsOrderEvent::Acknowledged(msg) => &mut msg.o,
            AxWsOrderEvent::Canceled(msg) => &mut msg.o,
            _ => unreachable!(),
        };

        order.cid = Some(119);
        let parent_id = VenueOrderId::from(order.oid.as_str());
        let child_id = VenueOrderId::from("OID-ACTIVE-CHILD");
        let client_order_id = ClientOrderId::from("O-STALE-PARENT");
        let caches = test_caches();
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX"));
        metadata.venue_order_id = Some(child_id);
        metadata.is_accepted = true;
        caches.orders_metadata.insert(client_order_id, metadata);
        caches.cid_to_client_order_id.insert(119, client_order_id);
        caches.venue_to_client_id.insert(child_id, client_order_id);
        if mapped {
            caches.venue_to_client_id.insert(parent_id, client_order_id);
        }

        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        let instruments = AtomicMap::new();
        instruments.insert(
            Ustr::from("EURUSD-PERP"),
            test_perp_instrument("EURUSD-PERP"),
        );
        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &instruments,
            &AtomicMap::new(),
            clock,
        );
        let report = test_status_report(Some(client_order_id), parent_id, OrderStatus::Canceled);
        cleanup_closed_order_status_report(&report, &caches);

        assert!(rx.try_recv().is_err());
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(child_id)
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&child_id).unwrap(),
            client_order_id
        );
        assert_eq!(
            *caches.cid_to_client_order_id.get(&119).unwrap(),
            client_order_id
        );
        assert_eq!(caches.venue_to_client_id.len(), if mapped { 2 } else { 1 });
    }

    #[rstest]
    #[case::cancel(false)]
    #[case::modify(true)]
    fn test_stale_parent_rejection_preserves_active_leg(#[case] modify: bool) {
        let mut event: AxWsOrderEvent =
            serde_json::from_str(include_str!("../test_data/ws_cancel_rejected.json")).unwrap();

        if modify {
            let AxWsOrderEvent::CancelRejected(msg) = &mut event else {
                unreachable!()
            };

            msg.r = AxCancelRejectionReason::Unknown;
            msg.txt = Some("post-only order would cross the book".to_string());
        }

        let parent = VenueOrderId::from("O-01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let child = VenueOrderId::from("OID-CHILD");
        let client_order_id = ClientOrderId::from("O-STALE-CANCEL");
        let caches = test_caches();
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX"));
        metadata.venue_order_id = Some(child);
        caches.orders_metadata.insert(client_order_id, metadata);
        if !modify {
            caches.venue_to_client_id.insert(parent, client_order_id);
        }

        caches
            .pending_modifies
            .insert(parent, (client_order_id, 1, false));
        caches.venue_to_client_id.insert(child, client_order_id);
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &AtomicMap::new(),
            &AtomicMap::new(),
            clock,
        );

        if modify {
            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected)) =
                rx.try_recv().unwrap()
            else {
                panic!("expected stale parent modify rejection");
            };

            assert_eq!(rejected.client_order_id, client_order_id);
            assert_eq!(rejected.venue_order_id, Some(child));
            assert_eq!(rejected.reason, "post-only order would cross the book");
        }

        assert!(rx.try_recv().is_err());
        assert_eq!(caches.pending_modifies.contains_key(&parent), !modify);
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(child)
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&child).unwrap(),
            client_order_id
        );
    }

    #[rstest]
    #[case::trade_id(0)]
    #[case::timestamp(1)]
    #[case::venue_id(2)]
    #[case::instrument(3)]
    fn test_malformed_tracked_fill_preserves_context(#[case] invalid: u8) {
        let mut fill: AxWsOrderFilled =
            serde_json::from_str(include_str!("../test_data/ws_order_filled.json")).unwrap();
        fill.o.cid = Some(121);
        let venue_order_id = VenueOrderId::from(fill.o.oid.as_str());
        let client_order_id = ClientOrderId::from("O-MALFORMED");
        let caches = test_caches();
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX"));
        metadata.venue_order_id = Some(venue_order_id);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches.cid_to_client_order_id.insert(121, client_order_id);
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);

        match invalid {
            0 => fill.xs.tid.clear(),
            1 => fill.ts = -1,
            2 => fill.o.oid.clear(),
            3 => fill.o.s = Ustr::from("WRONG-PERP"),
            _ => unreachable!(),
        }

        let instruments = AtomicMap::new();
        instruments.insert(
            Ustr::from("EURUSD-PERP"),
            test_perp_instrument("EURUSD-PERP"),
        );
        let rates = AtomicMap::new();
        rates.insert(
            Some(Ustr::from("fixture-account")),
            MakerTakerFeeRates::new(dec!(0.0002), dec!(0.0025)),
        );
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        dispatch_order_event(
            AxWsOrderEvent::Filled(fill),
            &emitter,
            &caches,
            account_id,
            &instruments,
            &rates,
            clock,
        );

        assert!(rx.try_recv().is_err());
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(venue_order_id)
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&venue_order_id).unwrap(),
            client_order_id
        );
        assert_eq!(
            *caches.cid_to_client_order_id.get(&121).unwrap(),
            client_order_id
        );
    }

    #[rstest]
    fn test_create_order_accepted_returns_none_without_metadata() {
        let caches = test_caches();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let ws_order = test_ws_order("OID-UNKNOWN", dec!(100.00), 10);

        let result = create_order_accepted(&ws_order, 1_609_459_200, 0, &caches, account_id, clock);
        assert!(result.is_none());
        assert!(caches.venue_to_client_id.is_empty());
    }

    #[rstest]
    fn test_lookup_order_metadata_cid_fallback() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-CID");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, instrument_id),
        );
        caches.cid_to_client_order_id.insert(99, client_order_id);

        let mut ws_order = test_ws_order("UNKNOWN-OID", dec!(0), 0);
        ws_order.cid = Some(99);

        let found = lookup_order_metadata(&ws_order, &caches).expect("cid fallback should find");
        assert_eq!(found.client_order_id, client_order_id);
    }

    #[rstest]
    #[case(true, LiquiditySide::Taker)]
    #[case(false, LiquiditySide::Maker)]
    fn test_create_order_filled_maps_liquidity_side(
        #[case] agg: bool,
        #[case] expected: LiquiditySide,
    ) {
        let caches = test_caches();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-FILL");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        let venue_order_id = VenueOrderId::new("OID-FILL");

        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, instrument_id),
        );
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);

        let order = test_ws_order(venue_order_id.as_str(), dec!(50500.00), 100);
        let execution = test_execution("TID-1", dec!(50500.00), 25, agg);

        let event = create_order_filled(
            &order,
            &execution,
            1_609_459_200,
            0,
            &caches,
            account_id,
            Money::from("12.34 USD"),
            clock,
        )
        .expect("should produce OrderFilled");

        assert_eq!(event.venue_order_id, venue_order_id);
        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(event.trade_id, TradeId::new("TID-1"));
        assert_eq!(event.last_qty, Quantity::new(25.0, 0));
        assert_eq!(event.last_px, Price::from("50500.00"));
        assert_eq!(event.liquidity_side, expected);
        assert_eq!(event.commission, Some(Money::from("12.34 USD")));
    }

    #[rstest]
    #[case::maker(false, dec!(0.0002), dec!(0.0025), dec!(100.25), 20, dec!(2.5), "1.00 USD")]
    #[case::taker(true, dec!(0.0002), dec!(0.0025), dec!(100.25), 20, dec!(2.5), "12.53 USD")]
    #[case::zero(false, dec!(0), dec!(0.0025), dec!(100.25), 20, dec!(2.5), "0.00 USD")]
    #[case::rebate(false, dec!(-0.0002), dec!(0.0025), dec!(100.25), 20, dec!(2.5), "-1.00 USD")]
    #[case::negative_price(false, dec!(0.0002), dec!(0.0025), dec!(-100.25), 20, dec!(2.5), "1.00 USD")]
    #[case::sub_cent_notional(false, dec!(0.0002), dec!(0.0025), dec!(0.007499), 10_001, dec!(1), "0.01 USD")]
    fn test_calculate_fill_commission(
        #[case] agg: bool,
        #[case] maker: Decimal,
        #[case] taker: Decimal,
        #[case] price: Decimal,
        #[case] quantity: u64,
        #[case] multiplier: Decimal,
        #[case] expected: &str,
    ) {
        let mut instrument = test_perp_instrument("BTC-PERP");
        if let InstrumentAny::PerpetualContract(ref mut instrument) = instrument {
            instrument.multiplier = Quantity::from_decimal(multiplier).unwrap();
        }

        let instruments = AtomicMap::new();
        instruments.insert(Ustr::from("BTC-PERP"), instrument);
        let rates = AtomicMap::new();
        rates.insert(None, MakerTakerFeeRates::new(maker, taker));
        let order = test_ws_order("OID-FILL", price, quantity);
        let execution = test_execution("TID-FILL", price, quantity, agg);

        let commission =
            calculate_fill_commission(&order, &execution, &instruments, &rates).unwrap();

        assert_eq!(commission, Money::from(expected));
    }

    #[rstest]
    #[case::default(None, None, "0.05 USD")]
    #[case::order_account(Some("order-account"), None, "0.10 USD")]
    #[case::execution_account(None, Some("execution-account"), "0.15 USD")]
    #[case::execution_account_precedence(
        Some("order-account"),
        Some("execution-account"),
        "0.15 USD"
    )]
    fn test_calculate_fill_commission_resolves_account(
        #[case] order_account: Option<&str>,
        #[case] execution_account: Option<&str>,
        #[case] expected: &str,
    ) {
        let instruments = AtomicMap::new();
        instruments.insert(Ustr::from("BTC-PERP"), test_perp_instrument("BTC-PERP"));
        let rates = AtomicMap::new();
        rates.insert(None, MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0002)));
        rates.insert(
            Some(Ustr::from("order-account")),
            MakerTakerFeeRates::new(dec!(0.0003), dec!(0.0004)),
        );
        rates.insert(
            Some(Ustr::from("execution-account")),
            MakerTakerFeeRates::new(dec!(0.0005), dec!(0.0006)),
        );
        let mut order = test_ws_order("OID-FILL", dec!(10), 25);
        order.aid = order_account.map(Ustr::from);
        let mut execution = test_execution("TID-FILL", dec!(10), 25, true);
        execution.aid = execution_account.map(Ustr::from);

        let commission =
            calculate_fill_commission(&order, &execution, &instruments, &rates).unwrap();

        assert_eq!(commission, Money::from(expected));
    }

    #[rstest]
    #[case::tracked_partial(true, false, "500.00 USD")]
    #[case::tracked_full(true, true, "1000.00 USD")]
    #[case::untracked_partial(false, false, "500.00 USD")]
    #[case::untracked_full(false, true, "1000.00 USD")]
    fn test_dispatch_stream_fill_carries_commission(
        #[case] tracked: bool,
        #[case] complete: bool,
        #[case] expected: &str,
    ) {
        let raw = if complete {
            include_str!("../test_data/ws_order_filled.json")
        } else {
            include_str!("../test_data/ws_order_partially_filled.json")
        };

        let event: AxWsOrderEvent = serde_json::from_str(raw).unwrap();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-FILL");
        let venue_order_id = VenueOrderId::new("O-01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let caches = test_caches();
        if tracked {
            caches.orders_metadata.insert(
                client_order_id,
                test_metadata(client_order_id, instrument_id),
            );
            caches
                .venue_to_client_id
                .insert(venue_order_id, client_order_id);
        }

        let instruments = AtomicMap::new();
        instruments.insert(
            Ustr::from("EURUSD-PERP"),
            test_perp_instrument("EURUSD-PERP"),
        );
        let rates = AtomicMap::new();
        rates.insert(
            Some(Ustr::from("fixture-account")),
            MakerTakerFeeRates::new(dec!(0.0002), dec!(0.0025)),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);

        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &instruments,
            &rates,
            clock,
        );

        let expected_qty = if complete { dec!(100) } else { dec!(50) };

        match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
                assert!(tracked);
                assert_eq!(fill.commission, Some(Money::from(expected)));
                assert_eq!(fill.client_order_id, client_order_id);
                assert_eq!(fill.venue_order_id, venue_order_id);
                assert_eq!(fill.trade_id.as_str(), "T-01ARZ3NDEKTSV4RRFFQ69G5FAV");
                assert_eq!(fill.last_qty.as_decimal(), expected_qty);
                assert_eq!(fill.last_px.as_decimal(), dec!(50000));
                assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
            }
            ExecutionEvent::Report(report) => {
                let ExecutionReport::Fill(fill) = report else {
                    panic!("expected fill report");
                };

                assert!(!tracked);
                assert_eq!(fill.commission, Money::from(expected));
                assert_eq!(fill.instrument_id, instrument_id);
                assert_eq!(fill.venue_order_id, venue_order_id);
                assert_eq!(fill.last_qty.as_decimal(), expected_qty);
                assert_eq!(fill.last_px.as_decimal(), dec!(50000));
                assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
            }
            other => panic!("unexpected fill event: {other:?}"),
        }

        assert!(rx.try_recv().is_err());
        assert_eq!(
            caches.orders_metadata.len(),
            usize::from(tracked && !complete)
        );
        assert_eq!(
            caches.venue_to_client_id.len(),
            usize::from(tracked && !complete)
        );
    }

    #[rstest]
    #[case::missing_account(Some("unknown"), dec!(100), "AX fill account fee rates are not cached")]
    #[case::overflow(None, Decimal::MAX, "AX fill commission calculation overflow")]
    fn test_dispatch_fill_fee_error_retains_tracking(
        #[case] account: Option<&str>,
        #[case] price: Decimal,
        #[case] expected: &str,
    ) {
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-FILL");
        let venue_order_id = VenueOrderId::new("OID-FILL");
        let caches = test_caches();
        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, InstrumentId::from("BTC-PERP.AX")),
        );
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);
        let instruments = AtomicMap::new();
        instruments.insert(Ustr::from("BTC-PERP"), test_perp_instrument("BTC-PERP"));
        let rates = AtomicMap::new();
        rates.insert(None, MakerTakerFeeRates::new(dec!(0.0002), dec!(0.0025)));
        let mut order = test_ws_order("OID-FILL", dec!(100), 25);
        order.aid = account.map(Ustr::from);
        let execution = test_execution("TID-FILL", price, 25, true);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);

        let event = AxWsOrderEvent::Filled(AxWsOrderFilled {
            ts: 1_609_459_200,
            tn: 0,
            eid: "E-FILL".to_owned(),
            o: order.clone(),
            xs: execution.clone(),
        });

        let error =
            calculate_fill_commission(&order, &execution, &instruments, &rates).unwrap_err();
        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &instruments,
            &rates,
            clock,
        );

        assert_eq!(error.to_string(), expected);
        assert!(rx.try_recv().is_err());
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .client_order_id,
            client_order_id
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&venue_order_id).unwrap(),
            client_order_id
        );
    }

    #[rstest]
    fn test_create_order_canceled_populates_identifiers() {
        let caches = test_caches();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-CXL");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        let venue_order_id = VenueOrderId::new("OID-CXL");

        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, instrument_id),
        );
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);

        let order = test_ws_order(venue_order_id.as_str(), dec!(100.00), 10);
        let event = create_order_canceled(&order, 1_609_459_200, 0, &caches, account_id, clock)
            .expect("should produce OrderCanceled");

        assert_eq!(event.venue_order_id, Some(venue_order_id));
        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(event.account_id, Some(account_id));
        assert_eq!(event.instrument_id, instrument_id);
    }

    #[rstest]
    fn test_create_order_expired_populates_identifiers() {
        let caches = test_caches();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-EXP");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        let venue_order_id = VenueOrderId::new("OID-EXP");

        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, instrument_id),
        );
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);

        let order = test_ws_order(venue_order_id.as_str(), dec!(100.00), 10);
        let event = create_order_expired(&order, 1_609_459_200, 0, &caches, account_id, clock)
            .expect("should produce OrderExpired");

        assert_eq!(event.venue_order_id, Some(venue_order_id));
        assert_eq!(event.client_order_id, client_order_id);
    }

    #[rstest]
    #[case(AxTimeInForce::Ioc, true)]
    #[case(AxTimeInForce::Fok, true)]
    #[case(AxTimeInForce::Day, false)]
    #[case(AxTimeInForce::Gtc, false)]
    fn test_dispatch_expired_maps_ioc_fok_to_canceled(
        #[case] tif: AxTimeInForce,
        #[case] expect_canceled: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);

        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-EXP");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, instrument_id),
        );
        caches
            .venue_to_client_id
            .insert(VenueOrderId::new("OID-EXP"), client_order_id);

        let mut order = test_ws_order("OID-EXP", dec!(100.00), 10);
        order.tif = tif;
        let event = AxWsOrderEvent::Expired(AxWsOrderExpired {
            ts: 1_609_459_200,
            tn: 0,
            eid: "E-EXP".to_string(),
            o: order,
        });

        let instruments: AtomicMap<Ustr, InstrumentAny> = AtomicMap::new();
        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &instruments,
            &AtomicMap::new(),
            clock,
        );

        match rx.try_recv().expect("an order event should be emitted") {
            ExecutionEvent::Order(OrderEventAny::Canceled(_)) => assert!(expect_canceled),
            ExecutionEvent::Order(OrderEventAny::Expired(_)) => assert!(!expect_canceled),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[rstest]
    fn test_create_order_rejected_sets_due_post_only_when_reason_matches() {
        let caches = test_caches();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-REJ");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");

        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, instrument_id),
        );
        caches
            .venue_to_client_id
            .insert(VenueOrderId::new("OID-REJ"), client_order_id);

        let order = test_ws_order("OID-REJ", dec!(100.00), 10);
        // Use the literal venue reason text so this guards the AX_POST_ONLY_REJECT constant
        let reason = "post-only order would cross the book";
        let event =
            create_order_rejected(&order, reason, 1_609_459_200, 0, &caches, account_id, clock)
                .expect("should produce OrderRejected");

        assert!(event.due_post_only, "post-only reason should set flag");
        assert_eq!(event.reason, Ustr::from(reason));
    }

    #[rstest]
    fn test_create_order_rejected_clears_due_post_only_for_other_reasons() {
        let caches = test_caches();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-REJ-2");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");

        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, instrument_id),
        );
        caches
            .venue_to_client_id
            .insert(VenueOrderId::new("OID-REJ-2"), client_order_id);

        let order = test_ws_order("OID-REJ-2", dec!(100.00), 10);
        let event = create_order_rejected(
            &order,
            "INSUFFICIENT_MARGIN",
            1_609_459_200,
            0,
            &caches,
            account_id,
            clock,
        )
        .expect("should produce OrderRejected");

        assert!(!event.due_post_only);
        assert_eq!(event.reason, Ustr::from("INSUFFICIENT_MARGIN"));
    }

    #[rstest]
    fn test_cleanup_terminal_order_tracking_removes_all_caches() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-CLEAN");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        let venue_order_id = VenueOrderId::new("OID-CLEAN");
        let stale_venue_order_id = VenueOrderId::new("OID-CLEAN-OLD");
        let cid_value = 123_u64;

        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, instrument_id),
        );
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);
        caches
            .venue_to_client_id
            .insert(stale_venue_order_id, client_order_id);
        caches
            .cid_to_client_order_id
            .insert(cid_value, client_order_id);

        let mut order = test_ws_order(venue_order_id.as_str(), dec!(100.00), 10);
        order.cid = Some(cid_value);

        cleanup_terminal_order_tracking(&order, &caches);

        assert!(caches.orders_metadata.is_empty());
        assert!(caches.venue_to_client_id.is_empty());
        assert!(caches.cid_to_client_order_id.is_empty());
    }

    #[rstest]
    fn test_cleanup_terminal_order_tracking_via_cid_when_venue_missing() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-CLEAN-CID");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        let cid_value = 321_u64;

        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, instrument_id),
        );
        caches
            .cid_to_client_order_id
            .insert(cid_value, client_order_id);

        // Venue id missing from cache
        let mut order = test_ws_order("OID-UNKNOWN", dec!(100.00), 10);
        order.cid = Some(cid_value);

        cleanup_terminal_order_tracking(&order, &caches);

        assert!(caches.orders_metadata.is_empty());
        assert!(caches.cid_to_client_order_id.is_empty());
    }

    #[rstest]
    fn test_cleanup_terminal_order_tracking_noop_when_unknown() {
        let caches = test_caches();
        let other = ClientOrderId::from("OTHER");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        caches
            .orders_metadata
            .insert(other, test_metadata(other, instrument_id));

        let order = test_ws_order("OID-NOT-TRACKED", dec!(100.00), 10);
        cleanup_terminal_order_tracking(&order, &caches);

        // Unrelated metadata still present
        assert_eq!(caches.orders_metadata.len(), 1);
    }

    #[rstest]
    fn test_cleanup_terminal_order_tracking_by_client_clears_pending_replacements() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-CANCEL-ALL");
        let parent = VenueOrderId::from("OID-CANCEL-ALL-PARENT");
        let child = VenueOrderId::from("OID-CANCEL-ALL-CHILD");
        seed_terminal_tracking(&caches, client_order_id, parent, child, 891);
        caches
            .pending_modifies
            .insert(parent, (client_order_id, 2, false));
        caches
            .pending_modifies
            .insert(child, (client_order_id, 1, true));

        cleanup_terminal_order_tracking_ids(&caches, None, None, Some(client_order_id));

        assert!(caches.pending_modifies.is_empty());
        assert!(caches.orders_metadata.is_empty());
        assert!(caches.venue_to_client_id.is_empty());
        assert!(caches.cid_to_client_order_id.is_empty());
    }

    #[rstest]
    fn test_cleanup_closed_order_status_report_removes_all_caches() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-RECON-FILL");
        let venue_order_id = VenueOrderId::new("OID-RECON-FILL");
        let stale_venue_order_id = VenueOrderId::new("OID-RECON-FILL-OLD");
        let cid_value = client_order_id_to_cid(&client_order_id);

        seed_terminal_tracking(
            &caches,
            client_order_id,
            venue_order_id,
            stale_venue_order_id,
            cid_value,
        );

        let report = test_status_report(Some(client_order_id), venue_order_id, OrderStatus::Filled);
        cleanup_closed_order_status_report(&report, &caches);

        assert!(caches.orders_metadata.is_empty());
        assert!(caches.venue_to_client_id.is_empty());
        assert!(caches.cid_to_client_order_id.is_empty());
    }

    #[rstest]
    #[case::confirmed(true, true, Some("OID-BULK-PARENT"))]
    #[case::proposed(false, true, Some("OID-BULK-PARENT"))]
    #[case::confirmed_replaced(true, false, Some("OID-BULK-PARENT"))]
    #[case::proposed_replaced(false, false, Some("OID-BULK-PARENT"))]
    #[case::replaced_before_acknowledgement(true, false, None)]
    #[case::stale_adapter_venue_id(true, false, Some("OID-BULK-WORKING"))]
    fn test_bulk_reports_preserve_only_confirmed_replacement(
        #[case] confirmed: bool,
        #[case] has_report_cid: bool,
        #[case] core_venue_id: Option<&str>,
    ) {
        let caches = test_caches();
        let cache = Rc::new(RefCell::new(Cache::default()));
        let account_id = AccountId::from("AX-001");
        let instrument_id = InstrumentId::from("BTC-PERP.AX");
        let trader_id = TraderId::from("TESTER-001");
        let client_order_id = ClientOrderId::from("O-BULK-REPLACE");
        let parent = VenueOrderId::from("OID-BULK-PARENT");
        let child = VenueOrderId::from("OID-BULK-CHILD");

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(2))
            .price(Price::from("50000.00"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        if let Some(core_venue_id) = core_venue_id {
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    VenueOrderId::from(core_venue_id),
                ))
                .unwrap();
        }

        cache
            .borrow_mut()
            .add_order(order, None, Some(*AX_CLIENT_ID), false)
            .unwrap();

        let core = ExecutionClientCore::new(
            trader_id,
            *AX_CLIENT_ID,
            *AX_VENUE,
            OmsType::Netting,
            account_id,
            AccountType::Margin,
            None,
            cache,
        );

        let mut metadata = test_metadata(client_order_id, instrument_id);
        metadata.venue_order_id = Some(parent);
        caches.orders_metadata.insert(client_order_id, metadata);
        let cid = client_order_id_to_cid(&client_order_id);
        caches.cid_to_client_order_id.insert(cid, client_order_id);
        caches
            .pending_modifies
            .insert(parent, (client_order_id, 1, false));
        record_replacement_proposal(&caches, client_order_id, parent, child);

        if confirmed {
            assert!(record_replacement_venue_id(
                &caches,
                client_order_id,
                parent,
                child,
                false
            ));
        }

        let mut reports = [test_status_report(
            has_report_cid.then_some(client_order_id),
            child,
            OrderStatus::Canceled,
        )];

        reports[0].quantity = Quantity::from(2);

        let replaced = if has_report_cid {
            AHashSet::new()
        } else {
            AHashSet::from([child])
        };

        let mut retry = reports.clone();
        finalize_order_status_reports(&mut reports, &replaced, true, &core, &caches);
        finalize_order_status_reports(&mut retry, &replaced, true, &core, &caches);

        let owned = confirmed && core_venue_id == Some(parent.as_str());
        let expected_status = if owned && !has_report_cid {
            OrderStatus::PendingUpdate
        } else {
            OrderStatus::Canceled
        };

        assert_eq!(reports[0].client_order_id, owned.then_some(client_order_id));
        assert_eq!(reports[0].order_status, expected_status);
        assert_eq!(reports[0].venue_order_id, child);
        assert_eq!(reports[0].filled_qty, Quantity::from(1));
        assert_eq!(retry, reports);

        if core_venue_id.is_none() {
            assert_eq!(
                caches.cid_to_client_order_id.get(&cid).map(|owner| *owner),
                Some(client_order_id)
            );
            assert_eq!(
                caches
                    .orders_metadata
                    .get(&client_order_id)
                    .unwrap()
                    .venue_order_id,
                Some(child)
            );
            assert_eq!(
                caches
                    .pending_modifies
                    .get(&parent)
                    .map(|pending| pending.0),
                Some(client_order_id)
            );
        }
    }

    #[rstest]
    fn test_cleanup_closed_order_status_report_via_venue_when_client_id_absent() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-RECON-CANCEL");
        let venue_order_id = VenueOrderId::new("OID-RECON-CANCEL");
        let stale_venue_order_id = VenueOrderId::new("OID-RECON-CANCEL-OLD");
        let cid_value = 654_u64;

        seed_terminal_tracking(
            &caches,
            client_order_id,
            venue_order_id,
            stale_venue_order_id,
            cid_value,
        );

        let report = test_status_report(None, venue_order_id, OrderStatus::Canceled);
        cleanup_closed_order_status_report(&report, &caches);

        assert!(caches.orders_metadata.is_empty());
        assert!(caches.venue_to_client_id.is_empty());
        assert!(caches.cid_to_client_order_id.is_empty());
    }

    #[rstest]
    fn test_cleanup_closed_order_status_report_prefers_venue_identity() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-EXT-RECON");
        let venue_order_id = VenueOrderId::new("OID-EXT-RECON");
        let stale_venue_order_id = VenueOrderId::new("OID-EXT-RECON-OLD");

        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, InstrumentId::from("BTC-PERP.AX")),
        );
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);
        caches
            .venue_to_client_id
            .insert(stale_venue_order_id, client_order_id);

        let report = test_status_report(
            Some(cid_to_client_order_id(99)),
            venue_order_id,
            OrderStatus::Filled,
        );
        cleanup_closed_order_status_report(&report, &caches);

        assert!(caches.orders_metadata.is_empty());
        assert!(caches.venue_to_client_id.is_empty());
        assert!(caches.cid_to_client_order_id.is_empty());
    }

    #[rstest]
    fn test_cleanup_open_order_status_report_retains_caches() {
        let caches = test_caches();
        let client_order_id = ClientOrderId::from("O-RECON-OPEN");
        let venue_order_id = VenueOrderId::new("OID-RECON-OPEN");
        let stale_venue_order_id = VenueOrderId::new("OID-RECON-OPEN-OLD");
        let cid_value = client_order_id_to_cid(&client_order_id);

        seed_terminal_tracking(
            &caches,
            client_order_id,
            venue_order_id,
            stale_venue_order_id,
            cid_value,
        );

        let report =
            test_status_report(Some(client_order_id), venue_order_id, OrderStatus::Accepted);
        cleanup_closed_order_status_report(&report, &caches);

        assert!(caches.orders_metadata.contains_key(&client_order_id));
        assert_eq!(
            *caches.venue_to_client_id.get(&venue_order_id).unwrap(),
            client_order_id
        );
        assert_eq!(
            *caches.cid_to_client_order_id.get(&cid_value).unwrap(),
            client_order_id
        );
    }

    fn limit_order_for_validation(quantity: Quantity) -> OrderAny {
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("EURUSD-PERP.AX"))
            .side(OrderSide::Buy)
            .quantity(quantity)
            .price(Price::from("1.10"))
            .build()
    }

    #[rstest]
    fn test_self_trade_from_params_parses_wire_alias() {
        let params = Params::new([("st".to_string(), serde_json::json!("xb"))].into());

        assert_eq!(
            self_trade_from_params(Some(&params)).unwrap(),
            Some(AxSelfTradeBehavior::CancelBoth)
        );
    }

    #[rstest]
    fn test_self_trade_from_params_ignores_unknown_keys() {
        let params = Params::new(
            [
                (
                    "execution_instruction".to_string(),
                    serde_json::json!("anything"),
                ),
                ("tag".to_string(), serde_json::json!("ignored")),
            ]
            .into(),
        );

        assert_eq!(self_trade_from_params(Some(&params)).unwrap(), None);
    }

    #[rstest]
    fn test_self_trade_from_params_rejects_unknown_value() {
        let params = Params::new([("st".to_string(), serde_json::json!("cancel"))].into());

        let err = self_trade_from_params(Some(&params)).unwrap_err();

        assert!(
            err.to_string()
                .starts_with("Unsupported self-trade behavior")
        );
    }

    #[rstest]
    fn test_self_trade_from_params_rejects_non_string_value() {
        let params = Params::new([("st".to_string(), serde_json::json!(1))].into());

        let err = self_trade_from_params(Some(&params)).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Invalid self-trade behavior value: expected a string"
        );
    }

    #[rstest]
    fn test_validate_order_for_ax_submit_accepts_supported_limit_order() {
        let order = limit_order_for_validation(Quantity::from("10"));

        assert!(validate_order_for_ax_submit(&order).is_ok());
    }

    #[rstest]
    fn test_validate_order_for_ax_submit_denies_unsupported_order_type() {
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(InstrumentId::from("EURUSD-PERP.AX"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10"))
            .trigger_price(Price::from("1.10"))
            .build();

        let err = validate_order_for_ax_submit(&order).unwrap_err();

        assert_eq!(err.to_string(), "UNSUPPORTED_ORDER_TYPE: STOP_MARKET");
    }

    #[rstest]
    fn test_validate_order_for_ax_submit_denies_gtd_time_in_force() {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("EURUSD-PERP.AX"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10"))
            .price(Price::from("1.10"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(UnixNanos::from(2_000_000_000_000_000_000_u64))
            .build();

        let err = validate_order_for_ax_submit(&order).unwrap_err();

        assert!(err.to_string().contains("Unsupported time in force"));
    }

    #[rstest]
    fn test_validate_order_for_ax_submit_denies_stop_limit_order() {
        let order = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(InstrumentId::from("EURUSD-PERP.AX"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10"))
            .price(Price::from("1.11"))
            .trigger_price(Price::from("1.10"))
            .build();

        let err = validate_order_for_ax_submit(&order).unwrap_err();

        assert_eq!(err.to_string(), "UNSUPPORTED_ORDER_TYPE: STOP_LIMIT");
    }

    #[rstest]
    fn test_validate_order_for_ax_submit_denies_fok_time_in_force() {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("EURUSD-PERP.AX"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10"))
            .price(Price::from("1.10"))
            .time_in_force(TimeInForce::Fok)
            .build();

        let err = validate_order_for_ax_submit(&order).unwrap_err();

        assert!(err.to_string().contains("Unsupported time in force"));
    }

    #[rstest]
    fn test_validate_order_for_ax_submit_denies_fractional_quantity() {
        let order = limit_order_for_validation(Quantity::from("10.5"));

        let err = validate_order_for_ax_submit(&order).unwrap_err();

        assert!(err.to_string().contains("whole contract"));
    }

    #[rstest]
    fn test_validate_order_for_ax_submit_denies_quote_quantity() {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(InstrumentId::from("EURUSD-PERP.AX"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10"))
            .time_in_force(TimeInForce::Ioc)
            .quote_quantity(true)
            .build();

        let err = validate_order_for_ax_submit(&order).unwrap_err();

        assert_eq!(err.to_string(), "UNSUPPORTED_QUOTE_QUANTITY");
    }

    #[rstest]
    fn test_validate_order_for_ax_submit_denies_display_quantity() {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("EURUSD-PERP.AX"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10"))
            .price(Price::from("1.10"))
            .display_qty(Quantity::from("5"))
            .build();

        let err = validate_order_for_ax_submit(&order).unwrap_err();

        assert!(err.to_string().contains("display_qty"));
    }

    #[rstest]
    #[case(AxHttpError::MissingCredentials, true)]
    #[case(AxHttpError::MissingSessionToken, true)]
    #[case(AxHttpError::ValidationError("bad param".to_string()), true)]
    #[case(AxHttpError::BuildError(AxBuildError::MissingOrderId), true)]
    #[case(AxHttpError::ApiError { message: "invalid modification".to_string() }, false)]
    #[case(AxHttpError::JsonError("parse failure".to_string()), false)]
    #[case(AxHttpError::Canceled("shutdown".to_string()), false)]
    #[case(AxHttpError::NetworkError("timeout".to_string()), false)]
    #[case(AxHttpError::UnexpectedStatus { status: 400, body: "invalid".to_string() }, false)]
    #[case(AxHttpError::UnexpectedStatus { status: 503, body: String::new() }, false)]
    fn test_classify_ax_http_failure(#[case] error: AxHttpError, #[case] expect_not_sent: bool) {
        // Asserting the exact variant also pins that AX never classifies a venue rejection
        let expected = if expect_not_sent {
            CommandFailure::NotSent(error.to_string())
        } else {
            CommandFailure::Ambiguous(error.to_string())
        };

        assert_eq!(classify_ax_http_failure(&error), expected);
    }

    #[rstest]
    #[case(
        AxOrdersWsClientError::ClientError("missing venue_order_id".to_string()),
        Some("missing venue_order_id")
    )]
    #[case(AxOrdersWsClientError::ChannelError("handler closed".to_string()), Some("handler closed"))]
    #[case(AxOrdersWsClientError::Transport("connection reset".to_string()), None)]
    #[case(AxOrdersWsClientError::AuthenticationError("token expired".to_string()), None)]
    fn test_classify_ax_ws_failure(
        #[case] error: AxOrdersWsClientError,
        #[case] not_sent_reason: Option<&str>,
    ) {
        // Asserting the exact variant also pins that AX never classifies a venue rejection
        let expected = match not_sent_reason {
            Some(reason) => CommandFailure::NotSent(reason.to_string()),
            None => CommandFailure::Ambiguous(error.to_string()),
        };

        assert_eq!(classify_ax_ws_failure(&error), expected);
    }

    #[rstest]
    #[case(include_str!("../test_data/ws_order_filled_unknown_state.json"))]
    #[case(include_str!("../test_data/ws_order_filled_unknown_tif.json"))]
    fn test_dispatch_fill_with_unknown_sibling_classification(#[case] raw: &str) {
        let event: AxWsOrderEvent = serde_json::from_str(raw).unwrap();
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let client_order_id = ClientOrderId::from("O-UNKNOWN-STATE");
        let venue_order_id = VenueOrderId::new("O-01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let caches = test_caches();
        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX")),
        );
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        let instruments = AtomicMap::new();
        instruments.insert(
            Ustr::from("EURUSD-PERP"),
            test_perp_instrument("EURUSD-PERP"),
        );
        let account_fee_rates = AtomicMap::new();
        account_fee_rates.insert(
            Some(Ustr::from("fixture-account")),
            MakerTakerFeeRates::new(dec!(0.0002), dec!(0.0025)),
        );

        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &instruments,
            &account_fee_rates,
            clock,
        );

        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = rx.try_recv().unwrap() else {
            panic!("expected fill")
        };

        assert_eq!(fill.venue_order_id, venue_order_id);
        assert_eq!(fill.client_order_id, client_order_id);
        assert_eq!(fill.trade_id.as_str(), "T-01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(fill.last_qty.as_decimal(), dec!(100));
        assert_eq!(fill.last_px.as_decimal(), dec!(50000));
        assert_eq!(fill.ts_event, UnixNanos::from(1_609_459_200_123_456_789));
        assert!(rx.try_recv().is_err());
        assert!(caches.orders_metadata.is_empty());
        assert!(caches.venue_to_client_id.is_empty());
    }

    #[rstest]
    fn test_amendment_keeps_venue_identity_and_updates_quantity() {
        let message: crate::websocket::messages::AxWsOrderReplaced =
            serde_json::from_str(include_str!("../test_data/ws_order_amended.json")).unwrap();
        let venue_order_id = VenueOrderId::new(&message.ro.oid);
        let client_order_id = ClientOrderId::from("O-AMEND");
        let caches = test_caches();
        caches.orders_metadata.insert(
            client_order_id,
            test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX")),
        );
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        let instruments = AtomicMap::new();

        dispatch_order_event(
            AxWsOrderEvent::Replaced(message),
            &emitter,
            &caches,
            account_id,
            &instruments,
            &AtomicMap::new(),
            clock,
        );

        let ExecutionEvent::Order(OrderEventAny::Updated(update)) = rx.try_recv().unwrap() else {
            panic!("expected update")
        };

        assert_eq!(update.venue_order_id, Some(venue_order_id));
        assert_eq!(update.client_order_id, client_order_id);
        assert_eq!(update.quantity.as_decimal(), dec!(150));
        assert_eq!(
            *caches.venue_to_client_id.get(&venue_order_id).unwrap(),
            client_order_id
        );
        assert_eq!(caches.venue_to_client_id.len(), 1);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case(true, false)]
    #[case(false, true)]
    #[case(true, true)]
    fn test_replacement_rejects_inconsistent_identity(
        #[case] has_id: bool,
        #[case] has_order: bool,
    ) {
        let mut message: crate::websocket::messages::AxWsOrderReplaced =
            serde_json::from_str(include_str!("../test_data/ws_order_replaced_live.json")).unwrap();
        message.noid = has_id.then(|| "MISMATCHED".to_owned());

        if !has_order {
            message.no = None;
        }

        assert_eq!(
            replacement_venue_order_id(&message)
                .unwrap_err()
                .to_string(),
            "Inconsistent AX replacement order identity"
        );
    }

    #[rstest]
    #[case::known(
        AxCancelRejectionReason::OrderNotFound,
        Some("ignored"),
        "ORDER_NOT_FOUND",
        false
    )]
    #[case::unknown(
        AxCancelRejectionReason::Unknown,
        Some("cancel denied by venue"),
        "cancel denied by venue",
        false
    )]
    #[case::empty(AxCancelRejectionReason::Unknown, Some("  "), "UNKNOWN", false)]
    #[case::post_only(
        AxCancelRejectionReason::Unknown,
        Some("post-only order would cross the book"),
        "post-only order would cross the book",
        true
    )]
    fn test_pending_modify_does_not_misclassify_cancel_rejection(
        #[case] reason: AxCancelRejectionReason,
        #[case] text: Option<&str>,
        #[case] expected_reason: &str,
        #[case] modify: bool,
    ) {
        let mut event: AxWsOrderEvent =
            serde_json::from_str(include_str!("../test_data/ws_cancel_rejected.json")).unwrap();

        let AxWsOrderEvent::CancelRejected(msg) = &mut event else {
            unreachable!()
        };

        msg.r = reason;
        msg.txt = text.map(str::to_owned);
        let venue_order_id = VenueOrderId::from(msg.oid.as_str());
        let client_order_id = ClientOrderId::from("O-PENDING-MODIFY");
        let caches = test_caches();
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX"));
        metadata.venue_order_id = Some(venue_order_id);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);
        caches
            .pending_modifies
            .insert(venue_order_id, (client_order_id, 1, false));
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &AtomicMap::new(),
            &AtomicMap::new(),
            clock,
        );

        let ExecutionEvent::Order(event) = rx.try_recv().unwrap() else {
            panic!("expected order event")
        };

        let actual_reason = match &event {
            OrderEventAny::ModifyRejected(rejected) if modify => rejected.reason,
            OrderEventAny::CancelRejected(rejected) if !modify => rejected.reason,
            _ => panic!("unexpected event {event:?}"),
        };

        assert_eq!(actual_reason.as_str(), expected_reason);
        assert_eq!(event.client_order_id(), client_order_id);
        assert_eq!(event.venue_order_id(), Some(venue_order_id));
        assert_eq!(
            caches.pending_modifies.contains_key(&venue_order_id),
            !modify
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_pending_modify_completes_deferred_terminal_cleanup() {
        let caches = test_caches();
        let venue_order_id = VenueOrderId::from("OID-DEFERRED");
        let client_order_id = ClientOrderId::from("O-DEFERRED");
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX"));
        metadata.venue_order_id = Some(venue_order_id);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches
            .venue_to_client_id
            .insert(venue_order_id, client_order_id);
        caches.cid_to_client_order_id.insert(765, client_order_id);
        caches
            .pending_modifies
            .insert(venue_order_id, (client_order_id, 2, false));
        cleanup_terminal_order_tracking_ids(&caches, Some(&venue_order_id), Some(765), None);
        complete_pending_modify(&caches, venue_order_id);
        assert_eq!(
            *caches.pending_modifies.get(&venue_order_id).unwrap(),
            (client_order_id, 1, true)
        );
        assert_eq!(caches.orders_metadata.len(), 1);
        complete_pending_modify(&caches, venue_order_id);
        assert!(caches.pending_modifies.is_empty());
        assert!(caches.orders_metadata.is_empty());
        assert!(caches.venue_to_client_id.is_empty());
        assert!(caches.cid_to_client_order_id.is_empty());
    }

    #[rstest]
    #[case::without_stream_terminal(false, false)]
    #[case::after_stream_terminal(true, false)]
    #[case::resolved_terminal(false, true)]
    #[case::resolved_after_stream_terminal(true, true)]
    fn test_closed_parent_report_retains_pending_replacement(
        #[case] terminal: bool,
        #[case] resolved: bool,
    ) {
        let caches = test_caches();
        let venue_order_id = VenueOrderId::from("OID-AMBIGUOUS");
        let client_order_id = ClientOrderId::from("O-AMBIGUOUS");
        let old_venue_order_id = VenueOrderId::from("OID-AMBIGUOUS-OLD");
        seed_terminal_tracking(
            &caches,
            client_order_id,
            venue_order_id,
            old_venue_order_id,
            987,
        );
        caches
            .orders_metadata
            .get_mut(&client_order_id)
            .unwrap()
            .venue_order_id = Some(venue_order_id);
        caches
            .pending_modifies
            .insert(venue_order_id, (client_order_id, 1, terminal));
        let report =
            test_status_report(Some(client_order_id), venue_order_id, OrderStatus::Canceled);

        if resolved {
            cleanup_resolved_order_status_report(&report, &caches);
        } else {
            cleanup_closed_order_status_report(&report, &caches);
        }

        let terminal = terminal || resolved;
        assert_eq!(
            *caches.pending_modifies.get(&venue_order_id).unwrap(),
            (client_order_id, 1, terminal)
        );
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(venue_order_id)
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&venue_order_id).unwrap(),
            client_order_id
        );
        assert_eq!(
            *caches.cid_to_client_order_id.get(&987).unwrap(),
            client_order_id
        );
        cleanup_deferred_order_tracking(&caches);
        assert_eq!(
            caches.orders_metadata.contains_key(&client_order_id),
            !terminal
        );
        assert_eq!(
            caches.pending_modifies.contains_key(&venue_order_id),
            !terminal
        );
        assert_eq!(
            caches.venue_to_client_id.contains_key(&venue_order_id),
            !terminal
        );
        assert_eq!(caches.cid_to_client_order_id.contains_key(&987), !terminal);
    }

    #[rstest]
    #[case::terminal(true, false)]
    #[case::working(false, false)]
    #[case::replaced(true, true)]
    fn test_cleanup_deferred_order_tracking_preserves_working_legs(
        #[case] terminal: bool,
        #[case] replaced: bool,
    ) {
        let caches = test_caches();
        let parent = VenueOrderId::from("OID-TEARDOWN-PARENT");
        let child = VenueOrderId::from("OID-TEARDOWN-CHILD");
        let client_order_id = ClientOrderId::from("O-TEARDOWN");

        let active = if replaced { child } else { parent };
        let mut metadata = test_metadata(client_order_id, InstrumentId::from("EURUSD-PERP.AX"));
        metadata.venue_order_id = Some(active);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches.venue_to_client_id.insert(active, client_order_id);
        caches.cid_to_client_order_id.insert(678, client_order_id);
        caches
            .pending_modifies
            .insert(parent, (client_order_id, 1, terminal));
        if !terminal {
            record_replacement_proposal(&caches, client_order_id, parent, child);
        }

        cleanup_deferred_order_tracking(&caches);
        let cleared = terminal && !replaced;
        assert_eq!(caches.pending_modifies.contains_key(&parent), !cleared);

        if !cleared {
            assert_eq!(
                *caches.pending_modifies.get(&parent).unwrap(),
                (client_order_id, 1, terminal)
            );
        }

        if cleared {
            assert!(caches.orders_metadata.is_empty());
            assert!(caches.venue_to_client_id.is_empty());
            assert!(caches.cid_to_client_order_id.is_empty());
        } else {
            assert_eq!(
                caches
                    .orders_metadata
                    .get(&client_order_id)
                    .unwrap()
                    .venue_order_id,
                Some(active)
            );
            assert_eq!(
                *caches.venue_to_client_id.get(&active).unwrap(),
                client_order_id
            );
            assert_eq!(
                *caches.cid_to_client_order_id.get(&678).unwrap(),
                client_order_id
            );
            assert_eq!(caches.orders_metadata.len(), 1);
            assert_eq!(
                caches.venue_to_client_id.len(),
                if terminal { 1 } else { 2 }
            );

            if !terminal {
                assert_eq!(
                    *caches.venue_to_client_id.get(&child).unwrap(),
                    client_order_id
                );
            }

            assert_eq!(caches.cid_to_client_order_id.len(), 1);
        }
    }

    #[rstest]
    #[case::child(true, false)]
    #[case::child_after_reconnect(true, true)]
    #[case::parent(false, false)]
    #[case::parent_after_reconnect(false, true)]
    fn test_fill_confirms_child_without_regressing_parent(
        #[case] child_fill: bool,
        #[case] reconnect: bool,
    ) {
        let mut event: AxWsOrderEvent =
            serde_json::from_str(include_str!("../test_data/ws_order_partially_filled.json"))
                .unwrap();

        let AxWsOrderEvent::PartiallyFilled(msg) = &mut event else {
            unreachable!()
        };

        let parent = VenueOrderId::from(msg.o.oid.as_str());
        let child = VenueOrderId::from("OID-FILLED-CHILD");
        let client_order_id = ClientOrderId::from("O-FILL-CONFIRMATION");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let caches = test_caches();
        let mut metadata = test_metadata(client_order_id, instrument_id);
        metadata.venue_order_id = Some(parent);
        caches.orders_metadata.insert(client_order_id, metadata);
        caches.venue_to_client_id.insert(parent, client_order_id);
        caches
            .pending_modifies
            .insert(parent, (client_order_id, 1, false));
        record_replacement_proposal(&caches, client_order_id, parent, child);
        if child_fill {
            msg.o.oid = child.to_string();
        } else {
            assert!(record_replacement_venue_id(
                &caches,
                client_order_id,
                parent,
                child,
                false
            ));
            caches
                .pending_modifies
                .insert(child, (client_order_id, 1, false));
        }

        if reconnect {
            cleanup_deferred_order_tracking(&caches);
        }

        let instruments = AtomicMap::new();
        instruments.insert(
            Ustr::from("EURUSD-PERP"),
            test_perp_instrument("EURUSD-PERP"),
        );
        let rates = AtomicMap::new();
        rates.insert(
            Some(Ustr::from("fixture-account")),
            MakerTakerFeeRates::new(dec!(0.0002), dec!(0.0025)),
        );
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("AX-001");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            account_id,
            AccountType::Margin,
            None,
        );
        emitter.set_sender(tx);
        dispatch_order_event(
            event,
            &emitter,
            &caches,
            account_id,
            &instruments,
            &rates,
            clock,
        );

        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = rx.try_recv().unwrap() else {
            panic!("expected correlated fill")
        };

        assert_eq!(fill.client_order_id, client_order_id);
        assert_eq!(fill.account_id, account_id);
        assert_eq!(fill.instrument_id, instrument_id);
        assert_eq!(fill.venue_order_id, if child_fill { child } else { parent });
        assert_eq!(fill.last_qty, Quantity::from("50"));
        assert_eq!(fill.last_px, Price::from("50000"));
        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(child)
        );
        assert_eq!(
            *caches.venue_to_client_id.get(&child).unwrap(),
            client_order_id
        );
        assert_eq!(
            *caches.pending_modifies.get(&parent).unwrap(),
            (client_order_id, 1, false)
        );
        assert!(rx.try_recv().is_err());
    }
}

#[cfg(test)]
#[path = "../tests/integration"]
mod integration_tests {
    mod common;

    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{Arc, atomic::Ordering},
        time::Duration,
    };

    use common::{
        execution::{
            add_open_order_to_cache, add_test_account_to_cache, collect_order_events,
            create_test_execution_client, drain_rx, make_submit_order_cmd,
        },
        server::{TestServerState, load_test_data, start_test_server},
    };
    use futures_util::StreamExt;
    use nautilus_common::{
        clients::ExecutionClient,
        clock::VirtualClock,
        messages::{
            ExecutionEvent, ExecutionReport,
            execution::{
                CancelAllOrders, CancelOrder, GenerateOrderStatusReport, ModifyOrder, QueryOrder,
            },
        },
        testing::wait_until_async,
    };
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_live::manager::{ExecutionManager, ExecutionManagerConfig};
    use nautilus_model::{
        enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
        events::{
            OrderCanceled, OrderEventAny, OrderPendingCancel, OrderPendingUpdate, OrderSubmitted,
            OrderUpdated,
        },
        identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, TraderId, VenueOrderId},
        orders::{Order, builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        reports::OrderStatusReport,
        types::{Price, Quantity},
    };
    use rstest::rstest;

    use super::{AxExecutionClient, record_replacement_venue_id};
    // The shared modules under `common` refer to this crate as `adapter`
    use crate as adapter;
    use crate::{
        common::{consts::AX_CLIENT_ID, parse::client_order_id_to_cid},
        websocket::messages::AxOrdersWsMessage,
    };

    #[rstest]
    #[case::awaiting_venue_confirmation(false, false)]
    #[case::overlapping_cancel(true, false)]
    #[case::outside_history_window(false, true)]
    #[tokio::test]
    async fn test_full_history_check_keeps_order_open_during_ax_replacement(
        #[case] core_pending: bool,
        #[case] bounded: bool,
    ) {
        let (addr, state) = start_test_server().await.unwrap();
        let mut capture = load_test_data("ws_order_replaced_live.json");
        let account_id = AccountId::from("AX-001");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-PERIODIC-REPLACEMENT");
        let parent = VenueOrderId::from(capture["ro"]["oid"].as_str().unwrap());
        let child = VenueOrderId::from(capture["no"]["oid"].as_str().unwrap());
        let cid = client_order_id_to_cid(&client_order_id);
        let check_time =
            UnixNanos::from((capture["ro"]["ts"].as_u64().unwrap() + 120) * 1_000_000_000);
        capture["ro"]["cid"] = cid.into();
        capture["no"]["cid"] = cid.into();
        *state.orders_payload.lock().await = Some(serde_json::json!({ "orders": [capture["ro"]] }));
        *state.open_orders_payload.lock().await =
            Some(serde_json::json!({ "orders": [capture["no"]] }));

        if bounded {
            let mut status = load_test_data("captured/order-status-replaced.json");
            status["status"]["order_id"] = parent.as_str().into();
            state
                .order_status_responses
                .lock()
                .await
                .push((parent.to_string(), 200, status));
        }

        let (mut client, _rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, account_id);
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .price(Price::from("1.0925"))
            .quantity(Quantity::from(100))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(&order, account_id, parent))
            .unwrap();

        if core_pending || bounded {
            order
                .apply(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument_id,
                    client_order_id,
                    Some(account_id),
                    UUID4::new(),
                    check_time,
                    check_time,
                    false,
                    Some(parent),
                    None,
                    None,
                )))
                .unwrap();
        }

        if core_pending {
            order
                .apply(OrderEventAny::PendingCancel(OrderPendingCancel::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument_id,
                    client_order_id,
                    Some(account_id),
                    UUID4::new(),
                    check_time,
                    check_time,
                    false,
                    Some(parent),
                    None,
                )))
                .unwrap();
        }

        cache
            .borrow_mut()
            .add_order(order, None, Some(*AX_CLIENT_ID), false)
            .unwrap();
        client.start().unwrap();
        client.connect().await.unwrap();

        let caches = client.ws_orders.caches();
        if !core_pending {
            caches
                .pending_modifies
                .insert(parent, (client_order_id, 1, false));
        }

        if bounded {
            super::record_replacement_proposal(caches, client_order_id, parent, child);
        } else {
            assert!(super::record_replacement_venue_id(
                caches,
                client_order_id,
                parent,
                child,
                false
            ));
        }

        let mut clock = VirtualClock::new();
        clock.advance_time(check_time, true);

        let mut manager = ExecutionManager::new(
            Rc::new(RefCell::new(clock)),
            cache,
            ExecutionManagerConfig {
                open_check_open_only: false,
                open_check_lookback_mins: bounded.then_some(1),
                open_check_missing_retries: 1,
                ..Default::default()
            },
        )
        .unwrap();

        let events = manager.check_open_orders(&[&client]).await;
        let retry = manager.check_open_orders(&[&client]).await;
        client.disconnect().await.unwrap();

        assert!(
            events
                .iter()
                .chain(&retry)
                .all(|event| !matches!(event, OrderEventAny::Canceled(_)))
        );
        assert_eq!(
            state.orders_queries.lock().await.len(),
            if bounded { 4 } else { 2 }
        );
        assert_eq!(
            state.order_status_queries.lock().await.len(),
            if bounded { 2 } else { 0 }
        );
    }

    #[rstest]
    #[case::submitted(false, false)]
    #[case::pending_update(true, false)]
    #[case::replacement_update_during_lookup(true, true)]
    #[tokio::test]
    async fn test_cid_only_fallback_ignores_replaced_leg_before_acknowledgement(
        #[case] pending_update: bool,
        #[case] update_during_lookup: bool,
    ) {
        let (addr, state) = start_test_server().await.unwrap();
        let mut capture = load_test_data("ws_order_replaced_live.json");
        let account_id = AccountId::from("AX-001");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-FIRST-ACK-REPLACEMENT");
        let parent = VenueOrderId::from(capture["ro"]["oid"].as_str().unwrap());
        let child = VenueOrderId::from(capture["no"]["oid"].as_str().unwrap());
        let cid = client_order_id_to_cid(&client_order_id);
        let check_time =
            UnixNanos::from((capture["ro"]["ts"].as_u64().unwrap() + 120) * 1_000_000_000);
        capture["ro"]["cid"] = cid.into();
        capture["no"]["cid"] = cid.into();
        *state.orders_payload.lock().await =
            Some(serde_json::json!({ "orders": [capture["ro"], capture["no"]] }));
        *state.open_orders_payload.lock().await = Some(serde_json::json!({ "orders": [] }));

        // The CID snapshot still sees the parent working, but its detail shows the replacement
        let mut status = load_test_data("captured/order-status-replaced.json");
        status["status"]["order_id"] = parent.as_str().into();
        status["status"]["clord_id"] = cid.into();
        status["status"]["state"] = "ACCEPTED".into();
        status["status"]["remaining_quantity"] = 100.into();
        *state.order_status_response.lock().await = Some((200, status.clone()));

        let (mut client, _rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, account_id);
        let price = Price::from("1.0926");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .price(price)
            .quantity(Quantity::from(100))
            .build();
        order
            .apply(OrderEventAny::Submitted(OrderSubmitted::new(
                order.trader_id(),
                order.strategy_id(),
                instrument_id,
                client_order_id,
                account_id,
                UUID4::new(),
                check_time,
                check_time,
                None,
            )))
            .unwrap();

        if pending_update {
            order
                .apply(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument_id,
                    client_order_id,
                    Some(account_id),
                    UUID4::new(),
                    check_time,
                    check_time,
                    false,
                    None,
                    None,
                    None,
                )))
                .unwrap();
        }

        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*AX_CLIENT_ID), false)
            .unwrap();
        client.start().unwrap();
        client.connect().await.unwrap();

        let mut clock = VirtualClock::new();
        clock.advance_time(check_time, true);

        let mut manager = ExecutionManager::new(
            Rc::new(RefCell::new(clock)),
            cache.clone(),
            ExecutionManagerConfig {
                open_check_open_only: false,
                open_check_lookback_mins: Some(1),
                open_check_missing_retries: 1,
                single_order_query_delay_ms: 0,
                ..Default::default()
            },
        )
        .unwrap();

        let events = if update_during_lookup {
            let apply_replacement = async {
                // Let the bulk history and open-order reads finish before pausing the detail read
                for _ in 0..2 {
                    state.order_report_response_entered.notified().await;
                    state
                        .order_report_response_delay
                        .store(true, Ordering::Relaxed);
                    state.order_report_response_release.notify_one();
                }

                state.order_report_response_entered.notified().await;
                assert_eq!(state.order_status_queries.lock().await.len(), 1);
                let event = OrderEventAny::Updated(OrderUpdated::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument_id,
                    client_order_id,
                    order.quantity(),
                    UUID4::new(),
                    check_time,
                    check_time,
                    false,
                    Some(child),
                    Some(account_id),
                    Some(price),
                    None,
                    None,
                    false,
                    None,
                ));
                order = cache.borrow_mut().update_order(&event).unwrap();
                state.order_report_response_release.notify_one();
            };

            state
                .order_report_response_delay
                .store(true, Ordering::Relaxed);
            let clients: [&dyn ExecutionClient; 1] = [&client];

            let (events, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(manager.check_open_orders(&clients), apply_replacement)
            })
            .await
            .unwrap();

            assert_eq!(order.venue_order_ids(), vec![&child]);
            assert!(!order.has_pending_update_command());
            events
        } else {
            manager.check_open_orders(&[&client]).await
        };

        status["status"]["order_id"] = child.as_str().into();
        *state.order_status_response.lock().await = Some((200, status));
        let recovered = manager.check_open_orders(&[&client]).await;
        client.disconnect().await.unwrap();

        let status_queries = state.order_status_queries.lock().await;
        let order_queries = state.orders_queries.lock().await;
        assert_eq!(status_queries.len(), 2);

        assert_eq!(status_queries[0].order_id, None);
        assert_eq!(status_queries[0].client_order_id, Some(cid));
        assert_eq!(
            status_queries[1].order_id.as_deref(),
            update_during_lookup.then_some(child.as_str())
        );
        assert_eq!(
            status_queries[1].client_order_id,
            (!update_during_lookup).then_some(cid)
        );

        assert_eq!(order_queries.len(), 4);
        assert_eq!(order_queries[1].order_id.as_deref(), Some(parent.as_str()));
        assert_eq!(order_queries[3].order_id.as_deref(), Some(child.as_str()));
        assert!(events.is_empty(), "retired AX leg produced {events:?}");

        let [OrderEventAny::Accepted(accepted)] = recovered.as_slice() else {
            panic!("expected first acknowledgement from replacement, received {recovered:?}");
        };

        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(accepted.venue_order_id, child);
        assert_eq!(accepted.account_id, account_id);
        assert!(accepted.reconciliation);
        order.apply(recovered[0].clone()).unwrap();
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.venue_order_id(), Some(child));
    }

    #[rstest]
    #[case::client_id(false, false, false)]
    #[case::venue_id(true, false, false)]
    #[case::queued_replacement(true, true, false)]
    #[case::venue_id_without_client_id(true, false, true)]
    #[tokio::test]
    async fn test_stale_accepted_report_does_not_revert_confirmed_replacement(
        #[case] by_venue_id: bool,
        #[case] replacement_queued: bool,
        #[case] omit_client_order_id: bool,
    ) {
        let (addr, state) = start_test_server().await.unwrap();
        let mut capture = load_test_data("ws_order_replaced_live.json");
        let account_id = AccountId::from("AX-001");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-STALE-ACCEPTED-REPLACEMENT");
        let parent = VenueOrderId::from(capture["ro"]["oid"].as_str().unwrap());
        let child = VenueOrderId::from(capture["no"]["oid"].as_str().unwrap());
        let cid = client_order_id_to_cid(&client_order_id);
        let check_time =
            UnixNanos::from((capture["ro"]["ts"].as_u64().unwrap() + 120) * 1_000_000_000);
        capture["ro"]["cid"] = if omit_client_order_id {
            serde_json::Value::Null
        } else {
            cid.into()
        };
        capture["ro"]["o"] = "ACCEPTED".into();
        capture["ro"]["rq"] = 100.into();
        *state.orders_payload.lock().await =
            Some(serde_json::json!({ "orders": [capture["ro"].clone()] }));

        let mut status = load_test_data("captured/order-status-replaced.json");
        status["status"]["order_id"] = parent.as_str().into();
        status["status"]["clord_id"] = cid.into();
        status["status"]["state"] = "ACCEPTED".into();
        status["status"]["remaining_quantity"] = 100.into();
        if omit_client_order_id {
            status["status"].as_object_mut().unwrap().remove("clord_id");
        }
        *state.order_status_response.lock().await = Some((200, status));

        let (mut client, _rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, account_id);
        let current_price = Price::from("1.0926");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .price(current_price)
            .quantity(Quantity::from(100))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        if by_venue_id {
            order
                .apply(TestOrderEventStubs::accepted(&order, account_id, parent))
                .unwrap();
        }

        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*AX_CLIENT_ID), false)
            .unwrap();
        client.start().unwrap();
        client.connect().await.unwrap();
        let caches = client.ws_orders.caches().clone();

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            check_time,
            Some(instrument_id),
            (!omit_client_order_id).then_some(client_order_id),
            by_venue_id.then_some(parent),
            None,
            None,
            None,
        );

        state
            .order_report_response_delay
            .store(true, Ordering::Relaxed);

        let apply_replacement = async {
            state.order_report_response_entered.notified().await;

            assert!(record_replacement_venue_id(
                &caches,
                client_order_id,
                parent,
                child,
                true,
            ));

            if !replacement_queued {
                let event = if by_venue_id {
                    OrderEventAny::Updated(OrderUpdated::new(
                        order.trader_id(),
                        order.strategy_id(),
                        instrument_id,
                        client_order_id,
                        order.quantity(),
                        UUID4::new(),
                        check_time,
                        check_time,
                        false,
                        Some(child),
                        Some(account_id),
                        Some(current_price),
                        None,
                        None,
                        false,
                        None,
                    ))
                } else {
                    TestOrderEventStubs::accepted(&order, account_id, child)
                };

                cache.borrow_mut().update_order(&event).unwrap();
            }
            state.order_report_response_release.notify_one();
        };

        let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                client.generate_order_status_report(&command),
                apply_replacement
            )
        })
        .await
        .unwrap();

        client.disconnect().await.unwrap();

        let error = report.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "AX open order status report for prior venue order {parent} raced with current venue order {child}"
            )
        );

        {
            let cache = cache.borrow();
            let current = cache.order(&client_order_id).unwrap();
            assert_eq!(current.status(), OrderStatus::Accepted);
            assert_eq!(
                current.venue_order_id(),
                Some(if replacement_queued { parent } else { child })
            );
            assert_eq!(current.price(), Some(current_price));
        }

        assert_eq!(
            caches
                .orders_metadata
                .get(&client_order_id)
                .unwrap()
                .venue_order_id,
            Some(child)
        );

        let queries = state.order_status_queries.lock().await;
        assert_eq!(queries.len(), 1);
        assert_eq!(
            queries[0].order_id.as_deref(),
            by_venue_id.then_some(parent.as_str())
        );
        assert_eq!(queries[0].client_order_id, (!by_venue_id).then_some(cid));
    }

    async fn wait_for_pending_tasks(client: &AxExecutionClient) {
        wait_until_async(
            || async { client.pending_tasks.all_finished() },
            Duration::from_secs(5),
        )
        .await;
    }

    async fn wait_for_order_commands(client: &AxExecutionClient, state: &TestServerState) {
        wait_for_pending_tasks(client).await;
        let request_id = client.ws_orders.get_open_orders().await.unwrap();
        wait_until_async(
            || async {
                state.get_messages().await.iter().any(|message| {
                    message["t"] == "o" && message["rid"].as_i64() == Some(request_id)
                })
            },
            Duration::from_secs(5),
        )
        .await;
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_all_orders_uses_http_endpoint() {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, mut rx, cache) = create_test_execution_client(addr);

        add_test_account_to_cache(&cache, AccountId::from("AX-001"));

        client.start().expect("Failed to start");
        client.connect().await.expect("Failed to connect");

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        add_open_order_to_cache(
            &cache,
            "O-001",
            "VOI-001",
            instrument_id,
            OrderSide::Buy,
            "S-001",
        );
        add_open_order_to_cache(
            &cache,
            "O-002",
            "VOI-002",
            instrument_id,
            OrderSide::Buy,
            "S-001",
        );

        let cmd = CancelAllOrders {
            trader_id: TraderId::from("TESTER-001"),
            client_id: Some(*AX_CLIENT_ID),
            strategy_id: StrategyId::from("S-001"),
            instrument_id,
            order_side: None,
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            params: None,
            correlation_id: None,
            causation_id: None,
        };

        client
            .cancel_all_orders(cmd)
            .expect("cancel_all_orders should not error");

        let canceled = tokio::time::timeout(Duration::from_secs(5), async {
            let mut canceled = Vec::new();
            while canceled.len() < 2 {
                let event = rx.recv().await.expect("execution event channel open");
                if let ExecutionEvent::Order(OrderEventAny::Canceled(event)) = event {
                    canceled.push(event.client_order_id);
                }
            }

            canceled.sort();
            canceled
        })
        .await
        .expect("cancel-all should emit both cancellations");

        assert_eq!(
            canceled,
            vec![ClientOrderId::from("O-001"), ClientOrderId::from("O-002")]
        );

        assert_eq!(
            state
                .cancel_all_count
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "Expected HTTP cancel_all_orders endpoint to be called once"
        );

        wait_for_order_commands(&client, &state).await;
        let messages = state.get_messages().await;
        let ws_cancel_count = messages
            .iter()
            .filter(|m| m.get("t").and_then(|v| v.as_str()) == Some("x"))
            .count();
        assert_eq!(ws_cancel_count, 0);

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[case::buy(OrderSide::Buy, vec!["VOI-BUY-1", "VOI-BUY-2"])]
    #[case::sell(OrderSide::Sell, vec!["VOI-SELL-1"])]
    #[tokio::test]
    async fn test_cancel_all_orders_with_side_cancels_matching_side_via_batch(
        #[case] order_side: OrderSide,
        #[case] expected_venue_order_ids: Vec<&str>,
    ) {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, _rx, cache) = create_test_execution_client(addr);

        add_test_account_to_cache(&cache, AccountId::from("AX-001"));

        client.start().expect("Failed to start");
        client.connect().await.expect("Failed to connect");

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let other_instrument_id = InstrumentId::from("BTC-PERP.AX");

        add_open_order_to_cache(
            &cache,
            "O-BUY-1",
            "VOI-BUY-1",
            instrument_id,
            OrderSide::Buy,
            "S-001",
        );
        add_open_order_to_cache(
            &cache,
            "O-BUY-2",
            "VOI-BUY-2",
            instrument_id,
            OrderSide::Buy,
            "S-002",
        );
        add_open_order_to_cache(
            &cache,
            "O-SELL-1",
            "VOI-SELL-1",
            instrument_id,
            OrderSide::Sell,
            "S-001",
        );
        add_open_order_to_cache(
            &cache,
            "O-OTHER",
            "VOI-OTHER",
            other_instrument_id,
            OrderSide::Buy,
            "S-001",
        );

        let cmd = CancelAllOrders {
            trader_id: TraderId::from("TESTER-001"),
            client_id: Some(*AX_CLIENT_ID),
            strategy_id: StrategyId::from("S-001"),
            instrument_id,
            order_side: Some(order_side),
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            params: None,
            correlation_id: None,
            causation_id: None,
        };

        client
            .cancel_all_orders(cmd)
            .expect("cancel_all_orders should not error");

        wait_for_order_commands(&client, &state).await;

        assert_eq!(
            state
                .cancel_all_count
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "Sided cancel-all must not hit the venue-wide HTTP cancel-all endpoint"
        );

        let messages = state.get_messages().await;
        let mut canceled_oids: Vec<String> = messages
            .iter()
            .filter(|m| m.get("t").and_then(|v| v.as_str()) == Some("x"))
            .filter_map(|m| m.get("oid").and_then(|v| v.as_str()))
            .map(str::to_string)
            .collect();

        canceled_oids.sort();
        let mut expected_oids: Vec<String> = expected_venue_order_ids
            .into_iter()
            .map(str::to_string)
            .collect();
        expected_oids.sort();

        assert_eq!(
            canceled_oids, expected_oids,
            "Only matching-side open orders on the instrument should be canceled"
        );

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_all_orders_with_side_and_empty_cache_sends_nothing() {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, _rx, cache) = create_test_execution_client(addr);

        add_test_account_to_cache(&cache, AccountId::from("AX-001"));

        client.start().expect("Failed to start");
        client.connect().await.expect("Failed to connect");

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        // Open order on another instrument only; the sided cancel-all for
        // `instrument_id` must not touch it.
        let other_instrument_id = InstrumentId::from("BTC-PERP.AX");
        add_open_order_to_cache(
            &cache,
            "O-OTHER",
            "VOI-OTHER",
            other_instrument_id,
            OrderSide::Buy,
            "S-001",
        );

        let cmd = CancelAllOrders {
            trader_id: TraderId::from("TESTER-001"),
            client_id: Some(*AX_CLIENT_ID),
            strategy_id: StrategyId::from("S-001"),
            instrument_id,
            order_side: Some(OrderSide::Buy),
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            params: None,
            correlation_id: None,
            causation_id: None,
        };

        client
            .cancel_all_orders(cmd)
            .expect("cancel_all_orders should not error");
        wait_for_order_commands(&client, &state).await;

        assert_eq!(
            state
                .cancel_all_count
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "Empty sided cancel-all must not hit the HTTP cancel-all endpoint"
        );

        let messages = state.get_messages().await;
        let ws_cancel_count = messages
            .iter()
            .filter(|m| m.get("t").and_then(|v| v.as_str()) == Some("x"))
            .count();
        assert_eq!(ws_cancel_count, 0, "No WS cancels should be sent");

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[tokio::test]
    async fn test_submit_transport_failure_emits_no_order_rejected() {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().expect("Failed to start");
        client
            .ws_orders
            .cache_instrument(common::server::create_test_instrument("EURUSD-PERP"));
        client.ws_orders.connect("test-token").await.unwrap();
        let stream = client.ws_orders.stream();
        futures_util::pin_mut!(stream);
        drain_rx(&mut rx);

        state.order_upgrade_reject.store(true, Ordering::Relaxed);
        state
            .disconnect_trigger
            .store(true, std::sync::atomic::Ordering::Relaxed);
        wait_until_async(
            || async { *state.connection_count.lock().await == 0 && !client.ws_orders.is_active() },
            Duration::from_secs(5),
        )
        .await;
        let places_before = state
            .get_messages()
            .await
            .iter()
            .filter(|message| message.get("t").and_then(|value| value.as_str()) == Some("p"))
            .count();

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-SUBMIT-TRANSPORT");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("1.00"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*AX_CLIENT_ID), false)
            .unwrap();

        client
            .submit_order(make_submit_order_cmd(&order))
            .expect("submit_order should not error");

        // The transport waits for its five-second connect deadline before failing a queued send
        let message = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let message = stream.next().await.expect("orders stream open");
                match message {
                    AxOrdersWsMessage::Error(_) => break message,
                    AxOrdersWsMessage::PlaceOrderError { .. } => {
                        panic!("transport failure must not reject the order: {message:?}");
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("transport send should report its failure");

        let AxOrdersWsMessage::Error(error) = &message else {
            unreachable!();
        };

        assert!(
            error.message.contains("Failed to send place order"),
            "unexpected transport error: {error:?}"
        );
        super::dispatch_ws_message(
            message,
            &client.emitter,
            client.ws_orders.caches(),
            client.core.account_id,
            &client.ws_orders.instruments_cache(),
            &client.http_client.account_fee_rates,
            client.clock,
        );
        wait_for_pending_tasks(&client).await;
        let submitted = rx.try_recv().unwrap();
        assert!(
            matches!(submitted, ExecutionEvent::Order(OrderEventAny::Submitted(event))
            if event.client_order_id == client_order_id)
        );
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(
            client
                .ws_orders
                .orders_metadata()
                .contains_key(&client_order_id)
        );
        let places_after = state
            .get_messages()
            .await
            .iter()
            .filter(|message| message.get("t").and_then(|value| value.as_str()) == Some("p"))
            .count();
        assert_eq!(
            places_after, places_before,
            "place must not reach the dropped socket, before {places_before}, after {places_after}"
        );

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_transport_failure_emits_no_cancel_event() {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().expect("Failed to start");
        client
            .http_client
            .cache_instrument(common::server::create_test_instrument("EURUSD-PERP"));
        client.ws_orders.connect("test-token").await.unwrap();
        let stream = client.ws_orders.stream();
        futures_util::pin_mut!(stream);
        drain_rx(&mut rx);

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-CANCEL-TRANSPORT");
        let venue_order_id = VenueOrderId::new("OID-CANCEL-TRANSPORT");
        add_open_order_to_cache(
            &cache,
            client_order_id.as_str(),
            venue_order_id.as_str(),
            instrument_id,
            OrderSide::Buy,
            "S-001",
        );
        client.register_external_order(
            client_order_id,
            venue_order_id,
            instrument_id,
            StrategyId::from("S-001"),
            UnixNanos::default(),
        );

        state.order_upgrade_reject.store(true, Ordering::Relaxed);
        state.disconnect_trigger.store(true, Ordering::Relaxed);
        wait_until_async(
            || async { *state.connection_count.lock().await == 0 && !client.ws_orders.is_active() },
            Duration::from_secs(5),
        )
        .await;
        let cancels_before = state
            .get_messages()
            .await
            .iter()
            .filter(|message| message.get("t").and_then(|value| value.as_str()) == Some("x"))
            .count();

        client
            .cancel_order(CancelOrder::new(
                TraderId::from("TESTER-001"),
                Some(*AX_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                client_order_id,
                Some(venue_order_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .expect("cancel_order should not error");

        // The transport waits for its five-second connect deadline before failing a queued send
        let message = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let message = stream.next().await.expect("orders stream open");
                match message {
                    AxOrdersWsMessage::Error(_) => break message,
                    AxOrdersWsMessage::CancelOrderError { .. } => {
                        panic!("transport failure must not deny the cancel: {message:?}");
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("transport send should report its failure");

        let AxOrdersWsMessage::Error(error) = &message else {
            unreachable!();
        };

        assert!(
            error
                .message
                .contains("Failed to send cancel for order OID-CANCEL-TRANSPORT"),
            "unexpected transport error: {error:?}"
        );
        super::dispatch_ws_message(
            message,
            &client.emitter,
            client.ws_orders.caches(),
            client.core.account_id,
            &client.ws_orders.instruments_cache(),
            &client.http_client.account_fee_rates,
            client.clock,
        );
        wait_for_pending_tasks(&client).await;
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(
            client
                .ws_orders
                .orders_metadata()
                .contains_key(&client_order_id)
        );
        let cancels_after = state
            .get_messages()
            .await
            .iter()
            .filter(|message| message.get("t").and_then(|value| value.as_str()) == Some("x"))
            .count();
        assert_eq!(
            cancels_after, cancels_before,
            "cancel must not reach the dropped socket, before {cancels_before}, after {cancels_after}"
        );

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_already_terminal_order_is_forwarded() {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().expect("Failed to start");
        client.connect().await.expect("Failed to connect");
        drain_rx(&mut rx);

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-CANCEL-TWICE");
        let venue_order_id = VenueOrderId::new("OID-CANCEL-TWICE");
        client.register_external_order(
            client_order_id,
            venue_order_id,
            instrument_id,
            StrategyId::from("S-001"),
            UnixNanos::default(),
        );
        add_open_order_to_cache(
            &cache,
            client_order_id.as_str(),
            venue_order_id.as_str(),
            instrument_id,
            OrderSide::Buy,
            "S-001",
        );
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(OrderCanceled::new(
                TraderId::from("TESTER-001"),
                StrategyId::from("S-001"),
                instrument_id,
                client_order_id,
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                false,
                Some(venue_order_id),
                Some(AccountId::from("AX-001")),
                None,
                None,
            )))
            .expect("mark order canceled");

        let cancel = || {
            CancelOrder::new(
                TraderId::from("TESTER-001"),
                Some(*AX_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                client_order_id,
                Some(venue_order_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        };

        client
            .cancel_order(cancel())
            .expect("first cancel should not error");
        client
            .cancel_order(cancel())
            .expect("second cancel should not error");

        wait_until_async(
            || async {
                state
                    .get_messages()
                    .await
                    .iter()
                    .filter(|message| {
                        message.get("t").and_then(|value| value.as_str()) == Some("x")
                    })
                    .count()
                    >= 2
            },
            std::time::Duration::from_secs(5),
        )
        .await;

        wait_for_order_commands(&client, &state).await;
        let events = collect_order_events(&client, &state, &mut rx).await;
        assert!(events.is_empty(), "forwarded cancels emitted {events:?}");

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[case::current(false)]
    #[case::stale_caller(true)]
    #[tokio::test]
    async fn test_modify_order_success_emits_no_rejection(#[case] stale: bool) {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().expect("Failed to start");
        client.connect().await.expect("Failed to connect");
        drain_rx(&mut rx);

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-MOD-OK");
        let old_venue_order_id = VenueOrderId::new("OLD-OID");

        // Register the order metadata in the WS orders cache so the modify
        // success path finds it when updating venue_to_client_id and metadata.
        client.register_external_order(
            client_order_id,
            old_venue_order_id,
            instrument_id,
            StrategyId::from("S-001"),
            UnixNanos::default(),
        );

        let cmd = ModifyOrder::new(
            TraderId::from("TESTER-001"),
            Some(*AX_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            client_order_id,
            Some(if stale {
                VenueOrderId::from("STALE-CALLER-ID")
            } else {
                old_venue_order_id
            }),
            Some(Quantity::from("5")),
            Some(Price::from("50001.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None, // correlation_id
            None, // causation_id
        );

        client
            .modify_order(cmd)
            .expect("modify_order should not error");

        wait_until_async(
            || async {
                state
                    .replace_order_count
                    .load(std::sync::atomic::Ordering::Relaxed)
                    > 0
            },
            std::time::Duration::from_secs(5),
        )
        .await;

        let requests = state.replace_order_requests.lock().await.clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]["oid"],
            serde_json::json!(old_venue_order_id.as_str())
        );
        assert_eq!(requests[0]["p"], serde_json::json!("50001.00"));
        assert_eq!(requests[0]["q"], serde_json::json!(5));

        // No rejection event expected on success path
        wait_for_pending_tasks(&client).await;
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[tokio::test]
    async fn test_modify_order_http_error_emits_no_rejection() {
        let (addr, state) = start_test_server().await.unwrap();
        state
            .replace_order_fail
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().expect("Failed to start");
        client.connect().await.expect("Failed to connect");
        drain_rx(&mut rx);

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-MOD-ERR");
        let venue_order_id = VenueOrderId::new("OLD-OID-ERR");
        client.register_external_order(
            client_order_id,
            venue_order_id,
            instrument_id,
            StrategyId::from("S-001"),
            UnixNanos::default(),
        );

        let cmd = ModifyOrder::new(
            TraderId::from("TESTER-001"),
            Some(*AX_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            Some(Quantity::from("5")),
            Some(Price::from("50001.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None, // correlation_id
            None, // causation_id
        );

        client
            .modify_order(cmd)
            .expect("modify_order should not error");

        wait_until_async(
            || async {
                state
                    .replace_order_count
                    .load(std::sync::atomic::Ordering::Relaxed)
                    > 0
            },
            std::time::Duration::from_secs(5),
        )
        .await;

        // Ambiguous HTTP failure: no rejection event, outcome left to reconciliation
        wait_for_pending_tasks(&client).await;
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[tokio::test]
    async fn test_modify_order_invalid_replacement_id_does_not_panic_or_reject() {
        let (addr, state) = start_test_server().await.unwrap();
        *state.replace_order_oid.lock().await = Some(" \n".to_string());

        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().expect("Failed to start");
        client.connect().await.expect("Failed to connect");
        drain_rx(&mut rx);

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-MOD-BAD-OID");
        let venue_order_id = VenueOrderId::new("OLD-OID-BAD-OID");
        client.register_external_order(
            client_order_id,
            venue_order_id,
            instrument_id,
            StrategyId::from("S-001"),
            UnixNanos::default(),
        );

        let cmd = ModifyOrder::new(
            TraderId::from("TESTER-001"),
            Some(*AX_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            Some(Quantity::from("5")),
            Some(Price::from("50001.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client
            .modify_order(cmd)
            .expect("modify_order should not error");
        wait_until_async(
            || async {
                state
                    .replace_order_count
                    .load(std::sync::atomic::Ordering::Relaxed)
                    > 0
            },
            std::time::Duration::from_secs(5),
        )
        .await;

        wait_for_pending_tasks(&client).await;
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_all_orders_http_failure_emits_no_cancel_rejected() {
        let (addr, state) = start_test_server().await.unwrap();
        state
            .cancel_all_fail
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().expect("Failed to start");
        client.connect().await.expect("Failed to connect");
        drain_rx(&mut rx);

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        add_open_order_to_cache(
            &cache,
            "O-CA-1",
            "VOI-CA-1",
            instrument_id,
            OrderSide::Buy,
            "S-001",
        );
        add_open_order_to_cache(
            &cache,
            "O-CA-2",
            "VOI-CA-2",
            instrument_id,
            OrderSide::Buy,
            "S-001",
        );

        let cmd = CancelAllOrders {
            trader_id: TraderId::from("TESTER-001"),
            client_id: Some(*AX_CLIENT_ID),
            strategy_id: StrategyId::from("S-001"),
            instrument_id,
            order_side: None,
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            params: None,
            correlation_id: None,
            causation_id: None,
        };

        client
            .cancel_all_orders(cmd)
            .expect("cancel_all_orders should not return an error");

        wait_until_async(
            || async {
                state
                    .cancel_all_count
                    .load(std::sync::atomic::Ordering::Relaxed)
                    > 0
            },
            std::time::Duration::from_secs(5),
        )
        .await;

        // A whole-request failure must not become one rejection per order
        wait_for_pending_tasks(&client).await;
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[case::canceled(true, false)]
    #[case::receipt_only(false, false)]
    #[case::queried_partial_fill(true, true)]
    #[tokio::test]
    async fn test_cancel_before_place_response(#[case] canceled: bool, #[case] via_query: bool) {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().unwrap();
        client.connect().await.unwrap();
        drain_rx(&mut rx);

        let release = Arc::new(tokio::sync::Notify::new());
        *state.place_order_response_release.lock().await = Some(release.clone());
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-CANCEL-BEFORE-ACK");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .price(Price::from("1.09"))
            .quantity(Quantity::from("100"))
            .build();

        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*AX_CLIENT_ID), false)
            .unwrap();
        client.submit_order(make_submit_order_cmd(&order)).unwrap();
        let submitted = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap();

        let Some(ExecutionEvent::Order(event @ OrderEventAny::Submitted(_))) = submitted else {
            panic!("expected a submitted order, received {submitted:?}");
        };

        cache.borrow_mut().update_order(&event).unwrap();

        client
            .cancel_order(CancelOrder::new(
                order.trader_id(),
                Some(*AX_CLIENT_ID),
                order.strategy_id(),
                instrument_id,
                client_order_id,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_pending_tasks(&client).await;
        assert!(rx.try_recv().is_err());

        let queried_order_id = VenueOrderId::from("OID-QUERY-CANCEL");

        if via_query {
            state
                .omit_place_order_response
                .store(true, Ordering::Relaxed);
            let mut status = load_test_data("http_get_order_status.json");
            status["status"]["order_id"] = queried_order_id.as_str().into();
            status["status"]["clord_id"] = client_order_id_to_cid(&client_order_id).into();
            status["status"]["filled_quantity"] = 30.into();
            status["status"]["remaining_quantity"] = 70.into();

            let query = QueryOrder::new(
                order.trader_id(),
                Some(*AX_CLIENT_ID),
                order.strategy_id(),
                instrument_id,
                client_order_id,
                None,
                UUID4::new(),
                0.into(),
                None,
                None,
                None,
            );

            for (key, value) in [("clord_id", 0.into()), ("symbol", "GBPUSD-PERP".into())] {
                let mut mismatched = status.clone();
                mismatched["status"][key] = value;
                *state.order_status_response.lock().await = Some((200, mismatched));
                client.query_order(query.clone()).unwrap();
                wait_for_pending_tasks(&client).await;
                assert!(rx.try_recv().is_err());
            }

            *state.order_status_response.lock().await = Some((200, status));
            client.query_order(query).unwrap();
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap();

            let Some(ExecutionEvent::Report(ExecutionReport::Order(report))) = event else {
                panic!("expected a query report, received {event:?}");
            };

            assert_eq!(report.venue_order_id, queried_order_id);
            assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
            assert_eq!(report.filled_qty, Quantity::from("30"));
        }

        release.notify_one();
        wait_until_async(
            || async {
                state
                    .get_messages()
                    .await
                    .iter()
                    .any(|message| message["t"] == "x")
            },
            Duration::from_secs(5),
        )
        .await;

        let messages = state.get_messages().await;
        let placement = messages.iter().find(|message| message["t"] == "p").unwrap();

        let venue_order_id = if via_query {
            queried_order_id.to_string()
        } else {
            format!("order-{}", placement["rid"].as_i64().unwrap())
        };

        let cancels: Vec<_> = messages
            .iter()
            .filter(|message| message["t"] == "x")
            .collect();
        assert_eq!(cancels.len(), 1);
        assert_eq!(cancels[0]["oid"], venue_order_id);

        let mut acknowledged = load_test_data("ws_order_acknowledged.json");
        acknowledged["o"]["oid"] = venue_order_id.as_str().into();
        acknowledged["o"]["cid"] = placement["cid"].clone();
        state.order_injected_events.lock().await.push(acknowledged);
        let next = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap();

        let Some(ExecutionEvent::Order(OrderEventAny::Accepted(event))) = next else {
            panic!("expected an accepted order after the cancel receipt, received {next:?}");
        };

        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(event.venue_order_id.as_str(), venue_order_id);

        if canceled {
            let mut cancel = load_test_data("ws_order_canceled.json");
            cancel["o"]["oid"] = venue_order_id.as_str().into();
            cancel["o"]["cid"] = placement["cid"].clone();
            state.order_injected_events.lock().await.push(cancel);
            let next = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap();

            let Some(ExecutionEvent::Order(OrderEventAny::Canceled(event))) = next else {
                panic!("expected a canceled order, received {next:?}");
            };

            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(
                event.venue_order_id,
                Some(VenueOrderId::from(venue_order_id.as_str()))
            );
            client.disconnect().await.unwrap();
        } else {
            let error = client.disconnect().await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("AX cancellations unresolved at disconnect")
            );
            assert!(!client.is_connected());
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_query_order_uses_venue_id_from_place_response() {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, mut rx, cache) = create_test_execution_client(addr);

        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().expect("Failed to start");
        client.connect().await.expect("Failed to connect");
        drain_rx(&mut rx);

        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let client_order_id = ClientOrderId::from("O-QUERY-CACHED-OID");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .price(Price::from("50000.00"))
            .quantity(Quantity::from("100"))
            .time_in_force(TimeInForce::Gtc)
            .build();

        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*AX_CLIENT_ID), false)
            .unwrap();
        client
            .submit_order(make_submit_order_cmd(&order))
            .expect("submit_order should not error");

        wait_until_async(
            || async {
                state
                    .get_messages()
                    .await
                    .iter()
                    .any(|message| message.get("t").and_then(|value| value.as_str()) == Some("p"))
            },
            std::time::Duration::from_secs(5),
        )
        .await;

        let request_id = state
            .get_messages()
            .await
            .into_iter()
            .find(|message| message.get("t").and_then(|value| value.as_str()) == Some("p"))
            .and_then(|message| message.get("rid").and_then(|value| value.as_i64()))
            .expect("place request should contain rid");
        let expected_venue_order_id = format!("order-{request_id}");

        wait_until_async(
            || async {
                client
                    .ws_orders
                    .orders_metadata()
                    .get(&client_order_id)
                    .is_some_and(|metadata| {
                        metadata.venue_order_id
                            == Some(VenueOrderId::from(expected_venue_order_id.as_str()))
                    })
            },
            Duration::from_secs(5),
        )
        .await;

        client
            .query_order(QueryOrder::new(
                TraderId::from("TESTER-001"),
                Some(*AX_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                client_order_id,
                Some(VenueOrderId::from("STALE-CALLER-ID")),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_pending_tasks(&client).await;
        let queries = state.order_status_queries.lock().await;
        assert_eq!(queries.len(), 1);
        let venue_query = &queries[0];
        assert_eq!(
            venue_query.order_id.as_deref(),
            Some(expected_venue_order_id.as_str())
        );
        assert_eq!(venue_query.client_order_id, None);
        drop(queries);

        client.disconnect().await.expect("Failed to disconnect");
    }

    #[rstest]
    #[case::http_first(false, 1)]
    #[case::stream_first(true, 1)]
    #[case::overlapping_modifies(true, 2)]
    #[tokio::test]
    async fn test_post_only_replace_rejection_preserves_parent(
        #[case] stream_first: bool,
        #[case] attempts: usize,
    ) {
        let (addr, state) = start_test_server().await.unwrap();
        state
            .replace_order_response_delay
            .store(stream_first, std::sync::atomic::Ordering::Relaxed);
        *state.replace_order_oid.lock().await = Some("PROPOSED-OID".to_string());
        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().unwrap();
        client.connect().await.unwrap();
        drain_rx(&mut rx);
        let client_order_id = ClientOrderId::from("O-POST-ONLY-MOD");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let strategy_id = StrategyId::from("S-001");
        let parent = VenueOrderId::from("PARENT-OID");
        client.register_external_order(
            client_order_id,
            parent,
            instrument_id,
            strategy_id,
            UnixNanos::default(),
        );
        let mut local_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100"))
            .price(Price::from("1.1230"))
            .time_in_force(TimeInForce::Gtc)
            .post_only(true)
            .build();
        let submitted = TestOrderEventStubs::submitted(&local_order, AccountId::from("AX-001"));
        local_order.apply(submitted).unwrap();
        let accepted =
            TestOrderEventStubs::accepted(&local_order, AccountId::from("AX-001"), parent);
        local_order.apply(accepted).unwrap();
        local_order
            .apply(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                TraderId::from("TESTER-001"),
                strategy_id,
                instrument_id,
                client_order_id,
                Some(AccountId::from("AX-001")),
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                false,
                Some(parent),
                None,
                None,
            )))
            .unwrap();
        let capture = load_test_data("captured/post-only-replace-rejected.json");

        for _ in 0..attempts {
            client
                .modify_order(ModifyOrder::new(
                    TraderId::from("TESTER-001"),
                    Some(*AX_CLIENT_ID),
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Some(parent),
                    None,
                    Some(Price::from("1.1252")),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
        }

        wait_until_async(
            || async {
                state
                    .replace_order_count
                    .load(std::sync::atomic::Ordering::Relaxed)
                    == attempts
            },
            Duration::from_secs(5),
        )
        .await;

        if !stream_first {
            state.replace_order_response_sent.notified().await;
        }

        for _ in 0..attempts {
            state
                .order_injected_events
                .lock()
                .await
                .push(capture["events"][1].clone());
        }

        for _ in 0..attempts {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();

            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected)) = event else {
                panic!("expected modify rejection, was {event:?}");
            };

            assert_eq!(rejected.trader_id, TraderId::from("TESTER-001"));
            assert_eq!(rejected.strategy_id, strategy_id);
            assert_eq!(rejected.instrument_id, instrument_id);
            assert_eq!(rejected.client_order_id, client_order_id);
            assert_eq!(rejected.venue_order_id, Some(parent));
            assert_eq!(rejected.account_id, Some(AccountId::from("AX-001")));
            assert_eq!(rejected.reason, "post-only order would cross the book");
            assert!(!rejected.reconciliation);
            local_order
                .apply(OrderEventAny::ModifyRejected(rejected))
                .unwrap();
            assert_eq!(local_order.status(), OrderStatus::Accepted);
            assert_eq!(local_order.venue_order_id(), Some(parent));
            assert_eq!(local_order.price(), Some(Price::from("1.1230")));
        }

        if stream_first {
            for _ in 0..attempts {
                state.replace_order_response_release.notify_one();
                state.replace_order_response_sent.notified().await;
            }
        }

        // A late HTTP receipt must not redirect the next query or cancel
        wait_for_pending_tasks(&client).await;
        let events = collect_order_events(&client, &state, &mut rx).await;
        assert!(events.is_empty(), "late receipt emitted {events:?}");
        client
            .query_order(QueryOrder::new(
                TraderId::from("TESTER-001"),
                Some(*AX_CLIENT_ID),
                strategy_id,
                instrument_id,
                client_order_id,
                Some(parent),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        client
            .cancel_order(CancelOrder::new(
                TraderId::from("TESTER-001"),
                Some(*AX_CLIENT_ID),
                strategy_id,
                instrument_id,
                client_order_id,
                Some(parent),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async {
                !state.order_status_queries.lock().await.is_empty()
                    && state
                        .get_messages()
                        .await
                        .iter()
                        .any(|message| message["t"] == "x")
            },
            Duration::from_secs(5),
        )
        .await;

        let queries = state.order_status_queries.lock().await.clone();
        let messages = state.get_messages().await;
        let cancels: Vec<_> = messages
            .iter()
            .filter(|message| message["t"] == "x")
            .collect();
        client.disconnect().await.unwrap();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].order_id.as_deref(), Some("PARENT-OID"));
        assert_eq!(cancels.len(), 1);
        assert_eq!(cancels[0]["oid"], "PARENT-OID");
    }

    #[rstest]
    #[case::missing_stream(true, false, false, "ACCEPTED", Some(OrderStatus::Accepted), false)]
    #[case::late_stream(true, true, false, "ACCEPTED", Some(OrderStatus::Accepted), false)]
    #[case::missing_child(false, true, false, "ACCEPTED", None, false)]
    #[case::parent_changes_during_query(
        true,
        false,
        true,
        "ACCEPTED",
        Some(OrderStatus::Accepted),
        false
    )]
    #[case::filled(true, false, false, "FILLED", Some(OrderStatus::Filled), false)]
    #[case::canceled(true, false, false, "CANCELED", Some(OrderStatus::Canceled), false)]
    #[case::expired(true, false, false, "EXPIRED", Some(OrderStatus::Expired), false)]
    #[case::rejected_proposal(true, true, false, "REJECTED", None, false)]
    #[case::retired_proposal(true, true, false, "REPLACED", None, false)]
    #[case::report_then_reconnect(
        true,
        false,
        false,
        "ACCEPTED",
        Some(OrderStatus::Accepted),
        true
    )]
    #[tokio::test]
    async fn test_replacement_resolution_preserves_child(
        #[case] child_found: bool,
        #[case] late_stream: bool,
        #[case] changing_parent: bool,
        #[case] candidate_state: &str,
        #[case] expected: Option<OrderStatus>,
        #[case] reconnect: bool,
    ) {
        let (addr, state) = start_test_server().await.unwrap();
        let mut replacement = load_test_data("ws_order_replaced_live.json");
        let parent = VenueOrderId::from("OID-QUERY-PARENT");
        let proposed = VenueOrderId::from("OID-QUERY-PROPOSAL");
        replacement["ro"]["oid"] = parent.to_string().into();
        replacement["noid"] = proposed.to_string().into();
        replacement["no"]["oid"] = proposed.to_string().into();
        let mut candidate_order = replacement["no"].clone();

        let filled = if expected == Some(OrderStatus::Filled) {
            100
        } else {
            0
        };

        let remaining = if candidate_state == "ACCEPTED" {
            100
        } else {
            0
        };

        candidate_order["o"] = candidate_state.into();
        candidate_order["xq"] = filled.into();
        candidate_order["rq"] = remaining.into();

        if child_found && expected.is_none() {
            replacement["noid"] = "OID-ACTUAL-CHILD".into();
            replacement["no"]["oid"] = "OID-ACTUAL-CHILD".into();
            replacement["no"]["p"] = "1.0927".into();
        }

        let child = VenueOrderId::from(replacement["noid"].as_str().unwrap());
        let expected_price = Price::from(replacement["no"]["p"].as_str().unwrap());
        *state.replace_order_oid.lock().await = Some(proposed.to_string());
        let mut parent_status = load_test_data("captured/order-status-replaced.json");
        parent_status["status"]["order_id"] = parent.to_string().into();
        let mut child_status = load_test_data("http_get_order_status.json");
        child_status["status"]["order_id"] = proposed.to_string().into();
        child_status["status"]["state"] = candidate_state.into();
        child_status["status"]["filled_quantity"] = filled.into();
        child_status["status"]["remaining_quantity"] = remaining.into();
        if changing_parent {
            let mut accepted = child_status.clone();
            accepted["status"]["order_id"] = parent.to_string().into();
            state
                .order_status_responses
                .lock()
                .await
                .push((parent.to_string(), 200, accepted));
        }

        state.order_status_responses.lock().await.extend(vec![
            (parent.to_string(), 200, parent_status),
            (
                proposed.to_string(),
                if child_found && !reconnect { 200 } else { 404 },
                if child_found && !reconnect {
                    child_status.clone()
                } else {
                    serde_json::json!({"error":"no matching orders"})
                },
            ),
        ]);
        *state.orders_payload.lock().await =
            Some(serde_json::json!({"orders":[replacement["ro"].clone(), candidate_order]}));
        *state.fills_payload.lock().await = Some(serde_json::json!({"fills":[]}));
        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().unwrap();
        client.connect().await.unwrap();
        drain_rx(&mut rx);
        let client_order_id = ClientOrderId::from("O-QUERY-REPLACE");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        let strategy_id = StrategyId::from("S-001");
        client.register_external_order(
            client_order_id,
            parent,
            instrument_id,
            strategy_id,
            UnixNanos::default(),
        );
        client
            .modify_order(ModifyOrder::new(
                TraderId::from("TESTER-001"),
                Some(*AX_CLIENT_ID),
                strategy_id,
                instrument_id,
                client_order_id,
                Some(parent),
                None,
                Some(Price::from("1.0926")),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_pending_tasks(&client).await;
        assert_eq!(
            state
                .replace_order_count
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );

        let query_command = QueryOrder::new(
            TraderId::from("TESTER-001"),
            Some(*AX_CLIENT_ID),
            strategy_id,
            instrument_id,
            client_order_id,
            Some(parent),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        if reconnect {
            query_order_candidate(&client, &query_command, &state, proposed).await;
            assert_eq!(
                rx.try_recv().unwrap_err(),
                tokio::sync::mpsc::error::TryRecvError::Empty
            );

            let command = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(instrument_id),
                Some(client_order_id),
                Some(parent),
                None,
                None,
                None,
            );

            let report = client
                .generate_order_status_report(&command)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(report.venue_order_id, parent);
            assert_eq!(report.order_status, OrderStatus::Canceled);
            client.disconnect().await.unwrap();
            state
                .order_status_responses
                .lock()
                .await
                .retain(|(order_id, _, _)| order_id != proposed.as_str());
            state.order_status_responses.lock().await.push((
                proposed.to_string(),
                200,
                child_status,
            ));
            client.connect().await.unwrap();
            drain_rx(&mut rx);
        }

        if changing_parent {
            let report = query_order_report(&client, &query_command, &mut rx).await;
            assert_eq!(report.venue_order_id, parent);
            assert_eq!(report.order_status, OrderStatus::Accepted);
        }

        if let Some(expected) = expected {
            let report = query_order_report(&client, &query_command, &mut rx).await;

            assert_eq!(report.account_id, AccountId::from("AX-001"));
            assert_eq!(report.client_order_id, Some(client_order_id));
            assert_eq!(report.venue_order_id, child);
            assert_eq!(report.instrument_id, instrument_id);
            assert_eq!(report.order_status, expected);
            assert_eq!(report.price, Some(expected_price));
            assert_eq!(report.quantity, Quantity::from("100"));
            assert_eq!(
                report.filled_qty,
                Quantity::from(filled.to_string().as_str())
            );
        } else {
            query_order_candidate(&client, &query_command, &state, proposed).await;
            assert_eq!(
                rx.try_recv().unwrap_err(),
                tokio::sync::mpsc::error::TryRecvError::Empty
            );
        }

        assert!(
            state
                .order_status_queries
                .lock()
                .await
                .iter()
                .any(|query| query.order_id.as_deref() == Some(proposed.as_str()))
        );

        if late_stream {
            state.order_injected_events.lock().await.push(replacement);

            let update = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let event = rx.recv().await.unwrap();
                    match event {
                        ExecutionEvent::Order(OrderEventAny::Updated(update)) => break update,
                        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
                            assert_eq!(report.order_status, OrderStatus::Accepted);
                        }
                        other => panic!("unexpected event {other:?}"),
                    }
                }
            })
            .await
            .unwrap();

            assert_eq!(update.client_order_id, client_order_id);
            assert_eq!(update.venue_order_id, Some(child));
            assert_eq!(update.price, Some(expected_price));
            assert_eq!(update.quantity, Quantity::from("100"));
        }

        let closed = expected.is_some_and(OrderStatus::is_closed);
        if !closed {
            client
                .cancel_order(CancelOrder::new(
                    TraderId::from("TESTER-001"),
                    Some(*AX_CLIENT_ID),
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Some(parent),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
            wait_until_async(
                || async {
                    state
                        .get_messages()
                        .await
                        .iter()
                        .any(|message| message["t"] == "x")
                },
                Duration::from_secs(5),
            )
            .await;
        }

        let messages = state.get_messages().await;
        client.disconnect().await.unwrap();
        let cancels: Vec<_> = messages
            .iter()
            .filter(|message| message["t"] == "x")
            .collect();
        assert_eq!(cancels.len(), usize::from(!closed));

        if !closed {
            assert_eq!(cancels[0]["oid"], child.as_str());
        }

        while let Ok(event) = rx.try_recv() {
            if let ExecutionEvent::Report(ExecutionReport::Order(report)) = event {
                if report.venue_order_id == child {
                    assert_eq!(
                        report.order_status,
                        expected.unwrap_or(OrderStatus::Accepted)
                    );
                } else {
                    assert!(closed);
                    assert_eq!(report.venue_order_id, parent);
                    assert_eq!(report.order_status, OrderStatus::Canceled);
                }
            } else {
                panic!("unexpected event {event:?}");
            }
        }
    }

    #[rstest]
    #[case::confirmed_child(false, false, None)]
    #[case::ambiguous_replace(true, false, None)]
    #[case::ambiguous_replace_queried(true, true, None)]
    #[case::ambiguous_replace_unfilled_terminal(true, false, Some(0))]
    #[case::ambiguous_replace_partial_terminal(true, false, Some(40))]
    #[tokio::test]
    async fn test_cancel_before_replacement_promotion(
        #[case] ambiguous: bool,
        #[case] later_query: bool,
        #[case] terminal_filled_qty: Option<u64>,
    ) {
        let (addr, state) = start_test_server().await.unwrap();
        let parent = VenueOrderId::from("OID-CANCEL-PARENT");
        let child = VenueOrderId::from("OID-CANCEL-CHILD");
        *state.replace_order_oid.lock().await = Some(child.to_string());

        let mut replacement = load_test_data("ws_order_replaced_live.json");
        replacement["ro"]["oid"] = parent.as_str().into();
        replacement["no"]["oid"] = child.as_str().into();
        if let Some(filled_qty) = terminal_filled_qty {
            replacement["ro"]["o"] = "CANCELED".into();
            replacement["ro"]["xq"] = filled_qty.into();
            replacement["ro"]["rq"] = 0.into();
            *state.fills_payload.lock().await = Some(serde_json::json!({"fills": []}));
        }

        *state.orders_payload.lock().await =
            Some(serde_json::json!({"orders": [replacement["ro"], replacement["no"]]}));

        let mut parent_status = load_test_data("captured/order-status-replaced.json");
        parent_status["status"]["order_id"] = parent.as_str().into();

        if ambiguous {
            state
                .replace_order_fail
                .store(true, std::sync::atomic::Ordering::Relaxed);
            parent_status["status"]["state"] = "ACCEPTED".into();
            parent_status["status"]["remaining_quantity"] = 100.into();
        }

        if let Some(filled_qty) = terminal_filled_qty {
            parent_status["status"]["state"] = "CANCELED".into();
            parent_status["status"]["filled_quantity"] = filled_qty.into();
            parent_status["status"]["remaining_quantity"] = 0.into();
        }

        let mut child_status = load_test_data("http_get_order_status.json");
        child_status["status"]["order_id"] = child.as_str().into();
        child_status["status"]["state"] = "ACCEPTED".into();
        child_status["status"]["filled_quantity"] = 0.into();
        child_status["status"]["remaining_quantity"] = 100.into();
        let mut status_responses = state.order_status_responses.lock().await;
        if later_query {
            status_responses.push((
                parent.to_string(),
                400,
                serde_json::json!({"error": "status unavailable"}),
            ));
        }

        status_responses.extend([
            (parent.to_string(), 200, parent_status.clone()),
            (child.to_string(), 200, child_status),
        ]);
        drop(status_responses);

        let (mut client, mut rx, cache) = create_test_execution_client(addr);
        add_test_account_to_cache(&cache, AccountId::from("AX-001"));
        client.start().unwrap();
        client.connect().await.unwrap();
        drain_rx(&mut rx);

        let trader_id = TraderId::from("TESTER-001");
        let strategy_id = StrategyId::from("S-001");
        let client_order_id = ClientOrderId::from("O-CANCEL-REPLACE");
        let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
        client.register_external_order(
            client_order_id,
            parent,
            instrument_id,
            strategy_id,
            0.into(),
        );

        let mut modify = ModifyOrder::new(
            trader_id,
            Some(*AX_CLIENT_ID),
            strategy_id,
            instrument_id,
            client_order_id,
            Some(parent),
            None,
            Some(Price::from("1.0926")),
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        );

        client.modify_order(modify.clone()).unwrap();
        wait_for_pending_tasks(&client).await;

        if later_query {
            state
                .replace_order_fail
                .store(false, std::sync::atomic::Ordering::Relaxed);
            modify.command_id = UUID4::new();
            client.modify_order(modify).unwrap();
            wait_for_pending_tasks(&client).await;
            let mut rejected =
                load_test_data("captured/post-only-replace-rejected.json")["events"][1].clone();
            rejected["oid"] = parent.as_str().into();
            state.order_injected_events.lock().await.push(rejected);
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap();
            assert!(
                matches!(event, Some(ExecutionEvent::Order(OrderEventAny::ModifyRejected(event))) if event.venue_order_id == Some(parent))
            );
        }

        client
            .cancel_order(CancelOrder::new(
                trader_id,
                Some(*AX_CLIENT_ID),
                strategy_id,
                instrument_id,
                client_order_id,
                Some(parent),
                UUID4::new(),
                0.into(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_pending_tasks(&client).await;

        if let Some(filled_qty) = terminal_filled_qty {
            assert!(
                state
                    .get_messages()
                    .await
                    .iter()
                    .all(|message| message["t"] != "x")
            );
            assert_terminal_recovery(&mut client, &mut rx, parent, filled_qty).await;
            return;
        }

        let query = QueryOrder::new(
            trader_id,
            Some(*AX_CLIENT_ID),
            strategy_id,
            instrument_id,
            client_order_id,
            Some(parent),
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        );

        let canceled_id = if ambiguous { parent } else { child };
        if !ambiguous || later_query {
            assert!(
                state
                    .get_messages()
                    .await
                    .iter()
                    .all(|message| message["t"] != "x")
            );

            let report = query_order_report(&client, &query, &mut rx).await;
            assert_eq!(report.venue_order_id, canceled_id);
            assert_eq!(report.order_status, OrderStatus::Accepted);
        }

        wait_until_async(
            || async {
                state
                    .get_messages()
                    .await
                    .iter()
                    .any(|message| message["t"] == "x")
            },
            Duration::from_secs(5),
        )
        .await;

        let messages = state.get_messages().await;
        let cancels: Vec<_> = messages
            .iter()
            .filter(|message| message["t"] == "x")
            .collect();
        assert_eq!(cancels.len(), 1);

        assert_eq!(cancels[0]["oid"], canceled_id.as_str());

        if later_query {
            parent_status["status"]["state"] = "CANCELED".into();
            parent_status["status"]["remaining_quantity"] = 0.into();
            state
                .order_status_responses
                .lock()
                .await
                .retain(|(id, _, _)| id != parent.as_str());
            state.order_status_responses.lock().await.push((
                parent.to_string(),
                200,
                parent_status,
            ));
            let canceled = query_order_report(&client, &query, &mut rx).await;
            assert_eq!(canceled.venue_order_id, parent);
            assert_eq!(canceled.order_status, OrderStatus::Canceled);
            client.disconnect().await.unwrap();
        } else if ambiguous {
            let queries = state.order_status_queries.lock().await;
            assert_eq!(queries.len(), 1);
            assert_eq!(queries[0].order_id.as_deref(), Some(parent.as_str()));
            drop(queries);

            let mut event = load_test_data("ws_order_canceled.json");
            event["xr"] = "".into();
            event["o"]["oid"] = parent.as_str().into();
            state.order_injected_events.lock().await.push(event);
            let next = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap();

            let Some(ExecutionEvent::Order(OrderEventAny::Canceled(event))) = next else {
                panic!("expected terminal cancellation, received {next:?}");
            };

            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(parent));
            client.disconnect().await.unwrap();
        } else {
            let error = client.disconnect().await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("AX cancellations unresolved at disconnect")
            );
        }
    }

    async fn assert_terminal_recovery(
        client: &mut AxExecutionClient,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        parent: VenueOrderId,
        filled_qty: u64,
    ) {
        if filled_qty == 0 {
            let event = rx.try_recv().unwrap();

            let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
                panic!("expected a terminal order report, received {event:?}");
            };

            assert_eq!(report.venue_order_id, parent);
            assert_eq!(report.order_status, OrderStatus::Canceled);
            assert_eq!(report.filled_qty, Quantity::from("0"));
            client.disconnect().await.unwrap();
        } else {
            assert!(rx.try_recv().is_err());
            let error = client.disconnect().await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("AX cancellations unresolved at disconnect")
            );
        }
    }

    async fn query_order_report(
        client: &AxExecutionClient,
        command: &QueryOrder,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) -> OrderStatusReport {
        client.query_order(command.clone()).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("order report should arrive")
            .expect("execution event channel open");

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            panic!("unexpected event while querying order: {event:?}");
        };

        wait_for_pending_tasks(client).await;
        *report
    }

    async fn query_order_candidate(
        client: &AxExecutionClient,
        command: &QueryOrder,
        state: &TestServerState,
        candidate: VenueOrderId,
    ) {
        client.query_order(command.clone()).unwrap();
        wait_for_pending_tasks(client).await;
        assert!(
            state
                .order_status_queries
                .lock()
                .await
                .iter()
                .any(|query| query.order_id.as_deref() == Some(candidate.as_str()))
        );
    }
}
